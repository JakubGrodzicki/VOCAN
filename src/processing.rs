use anyhow::{anyhow, Context, Result};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::audio_effects;
use crate::ffmpeg::{
    extract_normalization_type, ffmpeg_cmd, get_file_stats, get_file_stats_padded,
    loudnorm_pass2_filter, measure_peak_dbfs, probe_input, LOUDNORM_TP, RESTAMP_FILTER,
};
use crate::memory;
use crate::ogg::{self, Timestamps};
use crate::proc::{self, output_supervised};
use crate::types::{
    AppMsg, LoudnormStats, NormResult, OggMode, OutputFormat, ProcessingOptions, SilencePad,
    SilenceThreshold,
};
use crate::vad;
use crate::verify;

// ---------------------------------------------------------------------------
// Automixer filter chains
// ---------------------------------------------------------------------------

/// Returns **only** the de-esser filter (used in the new pipeline).
fn deesser_only_filter() -> String {
    "deesser=i=0.4:m=0.5:f=0.5:s=o".to_string()
}

/// Headroom for everything [`post_deesser_filters`] can add to a quiet signal:
/// 4 dB of compressor makeup, 1.7 dB of EQ, and a few dB for peaks that the
/// high-pass filters reshape.
const POST_FILTER_GAIN_MARGIN_DB: f32 = 10.0;

/// The high pass set in the options, if it is on.
///
/// A 2-pole Q=1 section and a 1-pole section at one cutoff are exactly a
/// 3rd-order Butterworth: 18 dB/oct, -3 dB at the cutoff.
///
/// `r=f64` because FFmpeg otherwise filters in the format of the source, and in
/// 16 bits the rounding of a filter this low leaves a DC offset behind.
fn high_pass_filter(opts: &ProcessingOptions) -> Option<String> {
    opts.high_pass_hz.map(|hz| {
        format!(
            "highpass=f={hz}:poles=2:width_type=q:width=1.0:r=f64,\
             highpass=f={hz}:poles=1:r=f64"
        )
    })
}

/// The low pass set in the options, if it is on.
///
/// 2nd-order Butterworth, 12 dB/oct, and not the high pass's 3rd-order pair:
/// this close to the Nyquist frequency the 1-pole section is no longer the
/// shape that pair relies on, and it dulls the treble far below the cutoff
/// (0.25 dB at 8 kHz with a 20 kHz cutoff). A source whose sample rate cannot
/// hold the cutoff passes through unchanged.
fn low_pass_filter(opts: &ProcessingOptions) -> Option<String> {
    opts.low_pass_hz
        .map(|hz| format!("lowpass=f={hz}:poles=2:width_type=q:width=0.707:r=f64"))
}

/// Returns filters after the de-esser: HPF, EQ, compressor (no de-esser), and
/// the low pass if one is set.
///
/// A high pass set in the options replaces the fixed one, so that the cutoff
/// is the one the user asked for even when it is below 40 Hz.
fn post_deesser_filters(opts: &ProcessingOptions) -> String {
    // These filters read the scratch WAV, which hound labels as front left when
    // it has one channel. Left alone, that label reaches the output: players use
    // the left ear only, and encoders without that layout (ADPCM) go stereo. This
    // only relabels the channel; the samples pass through untouched.
    let mono = "pan=mono|c0=c0";

    // Few, very wide filters on purpose: this runs on every file with no
    // knowledge of the recording, and for a voice tool keeping the phase natural
    // comes first. A 2-pole Q=1 section and a 1-pole section at one cutoff are
    // exactly a 3rd-order Butterworth: 18 dB/oct.
    let hpf = high_pass_filter(opts).unwrap_or_else(|| {
        "highpass=f=40:poles=2:width_type=q:width=1.0,highpass=f=40:poles=1".to_owned()
    });
    let eq_310 = "equalizer=f=310:width_type=q:width=0.339:g=-2.5";
    let eq_2970 = "equalizer=f=2970:width_type=q:width=0.271:g=1.7";
    // `makeup` is a linear factor (1..64), not dB: 1.585 = 10^(4/20) = +4 dB.
    // `makeup=4` would be +12 dB, which clips anything near full scale when no
    // normalization follows. Threshold 0.251 = -12 dBFS, so a 0 dBFS peak
    // leaves at -12 + 12/4 + 4 = -5 dBFS.
    let comp = "acompressor=threshold=0.251:ratio=4:attack=5:release=80:makeup=1.585";

    let chain = format!("{},{},{},{},{}", mono, hpf, eq_310, eq_2970, comp);
    match low_pass_filter(opts) {
        Some(lpf) => format!("{chain},{lpf}"),
        None => chain,
    }
}

// ---------------------------------------------------------------------------
// Silence trimming
// ---------------------------------------------------------------------------

/// One `silenceremove`, configured to trim silence off the **head** of
/// whatever stream reaches it. [`trim_silence_chain`] gets the tail by running
/// it a second time over a reversed stream.
///
/// `start_duration=0.05` is the detection window: 50 ms of sound has to arrive
/// before the filter accepts that the take has begun, so a single click above
/// the threshold does not anchor the trim. `start_silence` is what hands that
/// window back -- without it the filter *consumes* the audio it used to make
/// the decision, and every take loses the first 50 ms of its own onset, which
/// on a plosive is the whole plosive. So the floor is 0.05, matching the
/// detection window; whatever [`SilencePad`] asks for is kept on top of it, and
/// `SilencePad::Tight` (0.0) is therefore an exact cut rather than a 50 ms bite.
///
/// `detection=peak` makes the threshold mean the loudest sample of the filter's
/// 20 ms window. FFmpeg's default is the RMS of that window, which for speech
/// lies some 10 dB lower: the same preset then ate the tails of words, and left
/// nothing at all of a quiet take. The price is that noise counts by its peaks
/// too, so a noisy room needs a higher preset. That is the side to err on: dead
/// air left in is quick to cut, and speech cut away is gone.
fn trim_head_filter(threshold: SilenceThreshold, pad: SilencePad) -> String {
    // One literal on one line, deliberately: a `\` line continuation here is
    // one careless reformat away from becoming real whitespace in the middle
    // of the filter string, which ffmpeg rejects. `trim_chain_is_a_single_
    // ffmpeg_argument` catches that, and this is the shape that never trips it.
    format!(
        "silenceremove=start_periods=1:start_duration={:.2}:start_threshold={:.0}dB:start_silence={:.2}:detection=peak",
        DETECTION_WINDOW_SECS,
        threshold.db(),
        DETECTION_WINDOW_SECS + pad.secs(),
    )
}

/// The `start_duration` above, in seconds, and so also the `start_silence`
/// floor that cancels it out.
const DETECTION_WINDOW_SECS: f32 = 0.05;

/// Trims the silence in front of a take and behind it, and nothing in between.
///
/// The obvious way to write this is one `silenceremove` with both a start and a
/// stop section -- the recipe that circulates for exactly this job:
///
/// ```text
/// silenceremove=start_periods=1:start_duration=0.05:start_threshold=-45dB:
///               stop_periods=1:stop_duration=0.35:stop_threshold=-45dB
/// ```
///
/// It does not do this job. A positive `stop_periods` does not mean "trim the
/// tail"; it means "stop copying at the Nth silence", and FFmpeg then drops
/// everything after it. Measured on a 3.5 s fixture -- 1 s lead, 0.5 s tone,
/// a 0.5 s pause, 0.5 s tone, 1 s tail -- that recipe returns 0.82 s: it cut
/// the take at the pause and threw the second half away. Any voice-over line
/// with a beat in the middle of it comes back mutilated, and nothing in the
/// output says so.
///
/// So the tail is trimmed the way the head is, on a reversed stream, and
/// reversed back. Both ends get identical treatment, pauses inside the line are
/// untouched by construction (neither pass ever looks past the first sound it
/// finds), and the same 3.5 s fixture returns 1.5 s -- the two words and the
/// beat between them.
///
/// `areverse` buffers the whole stream inside FFmpeg, which is the cost of
/// doing this in one pass instead of two. For the takes this tool batches that
/// is nothing; it is worth knowing before pointing VOCAN at hour-long files.
fn trim_silence_chain(threshold: SilenceThreshold, pad: SilencePad) -> String {
    let head = trim_head_filter(threshold, pad);
    format!("{head},areverse,{head},areverse")
}

/// The trim chain for these options, or `None` when the option is off.
///
/// `None` has to mean "not in the command line at all" rather than "a no-op
/// filter": with the trim switched off, VOCAN must produce exactly the ffmpeg
/// invocation it produced before this option existed.
///
/// This is the **threshold** trim only. With Silero VAD selected it returns
/// `None` as well: that mode has no filter of its own to name before the file
/// has been looked at, and [`vad_trim_chain`] is what answers for it.
fn trim_chain_for(opts: &ProcessingOptions) -> Option<String> {
    (opts.trim_silence && !opts.trim_silence_vad)
        .then(|| trim_silence_chain(opts.trim_silence_threshold, opts.trim_silence_pad))
}

/// Which trim a file gets, settled before any work is done on it.
enum Trim {
    Off,
    /// `silenceremove` chain. A pure function of the options; it goes in front
    /// of the loudness normalization (see [`trim_chain_for`]).
    Threshold(String),
    /// Silero VAD, with the model to use. Needs the file looked at, and runs
    /// **after** loudness normalization: the normalization chain is decided
    /// first, the model then listens to the take as that chain delivers it, and
    /// the resulting cut is appended behind the chain (see [`vad_trim_chain`]).
    /// A quiet voice-over is brought up to level before the model hears it
    /// instead of being cut into because it was quiet.
    Vad(std::path::PathBuf),
}

/// Picks the trim for these options.
///
/// For Silero VAD this is where a missing engine or model is reported, so the
/// file stops before any real work has been done rather than after the DSP has
/// run; the detection itself comes later.
fn plan_trim(opts: &ProcessingOptions) -> Result<Trim> {
    if !opts.trim_silence {
        return Ok(Trim::Off);
    }
    if !opts.trim_silence_vad {
        return Ok(trim_chain_for(opts).map_or(Trim::Off, Trim::Threshold));
    }

    if !vad::ENGINE_AVAILABLE {
        return Err(anyhow!(
            "Silero VAD is not available on this platform. Switch it off to trim by level."
        ));
    }
    let model = vad::model_path().ok_or_else(|| {
        anyhow!(
            "Silero VAD model not found (looked for {} next to VOCAN, in a models folder \
             there, and at the path in the {} environment variable). Re-run the \
             installer, or switch Silero VAD off.",
            vad::MODEL_FILE,
            vad::MODEL_ENV
        )
    })?;
    Ok(Trim::Vad(model))
}

/// The Silero VAD trim chain for a take.
///
/// `detect_input` is what the model reads and `normalization` is the filter
/// chain the encode will apply to it before the trim (loudness normalization,
/// plus whatever clean-up chain precedes it). The model is fed the output of
/// that chain, so its timestamps are on the timeline the trim is cut from. The
/// caller must put the returned chain directly behind the same `normalization`
/// string in the encode, or the cut lands in the wrong place.
///
/// A take with no speech in it yields `None`: the file passes through exactly
/// as it would with the trim off, and the log says why. That is deliberately
/// different from the threshold trim, which reports a fully silent file as an
/// error -- here "nothing found" is a legitimate answer about the recording,
/// not a failure of the settings.
///
/// `source` only names the file in the log; with the Automixer on, `detect_input`
/// is a scratch file.
fn vad_trim_chain(
    source: &Path,
    detect_input: &Path,
    model: &Path,
    normalization: Option<&str>,
    ffmpeg: &Path,
    opts: &ProcessingOptions,
) -> Result<Option<String>> {
    let log = |msg: String| {
        if let Some(tx) = &opts.log {
            let _ = tx.send(AppMsg::Log(msg));
        }
    };
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let detection = vad::detect_speech_filtered(detect_input, ffmpeg, model, normalization)?;
    let Some(span) = detection.span else {
        log(format!(
            "{name}: Silero VAD found no speech, file left untouched"
        ));
        return Ok(None);
    };

    let plan = vad::plan_trim(
        span,
        detection.total_secs,
        opts.vad_fade_in,
        opts.vad_fade_out,
    );
    log(format!(
        "{name}: speech {:.2}-{:.2} s of {:.2} s, keeping {:.2}-{:.2} s",
        span.start, span.end, detection.total_secs, plan.start, plan.end
    ));
    Ok(vad::trim_filter(&plan, detection.total_secs))
}

/// The sample rate `opts` writes for a source at `source_sr`.
fn output_rate(opts: &ProcessingOptions, source_sr: u32) -> u32 {
    match opts.output_format {
        OutputFormat::Opus => 48_000,
        _ => opts.output_sample_rate.hz().unwrap_or(source_sr),
    }
}

/// The true-peak limiter, or `None` when the option is off. Goes behind the
/// normalization and in front of the Silero VAD cut and the added silence.
///
/// `alimiter` holds the highest *sample* at the limit. At 192 kHz that is the true
/// peak as well, so it runs there. The stream is brought to the output rate
/// `out_rate` first: whatever that conversion takes away would otherwise go after
/// the limiter and let peaks grow back past the ceiling.
///
/// `attack=1` is the fastest that works. At the filter's minimum, 0.1 ms, the
/// gain moves so abruptly that converting back to the output rate overshoots, and
/// speech came out 0.6 to 0.8 dB over the ceiling; at 1 ms it is on it. The filter
/// looks ahead by the attack time, so nothing gets through before it reacts.
/// `level=false` switches off its make-up gain, which is on by default.
///
/// The look-ahead delays the signal by [`LIMITER_DELAY`] samples. It is taken out
/// by hand because the filter's own `latency` option is missing from older
/// FFmpeg versions.
fn limiter_filter(opts: &ProcessingOptions, out_rate: u32) -> Option<String> {
    // `+ 0.0` turns a negative zero into a positive one.
    let limit = opts.limiter_dbtp? + 0.0;
    Some(format!(
        "aresample={out_rate},aresample=192000,apad=pad_len={LIMITER_DELAY},alimiter=limit={limit:.1}dB:attack=1:release=50:level=false,atrim=start_sample={LIMITER_DELAY},asetpts=PTS-STARTPTS,aresample={out_rate}"
    ))
}

/// Delay of `alimiter` with a 1 ms attack at 192 kHz, in samples.
const LIMITER_DELAY: u32 = 191;

/// Name of the sample counter in [`added_silence_filter`], as FFmpeg prints it.
const TAKE_COUNTER: &str = "astats@take";

/// Adds the chosen silence to both ends, or `None` when the option is off.
///
/// Has to be the very last filter: behind the trim, so that the trim does not
/// remove it again, and behind the normalization, so that it is not measured.
///
/// `adelay` and `apad` produce their silence even when no audio reaches them, so
/// a take that the trim cut down to nothing would come out as a valid file of
/// pure silence. The `astats` in front of them passes the audio through
/// untouched and reports how much there was; [`nothing_encoded`] reads that.
fn added_silence_filter(opts: &ProcessingOptions) -> Option<String> {
    let ms = opts.added_silence?.ms();
    Some(format!(
        "{TAKE_COUNTER}=measure_perchannel=none:measure_overall=Number_of_samples,adelay={ms}:all=1,apad=pad_dur={ms}ms"
    ))
}

/// Everything that follows the normalization, in order: the limiter, the Silero
/// VAD cut, the added silence. The limiter does not move the audio in time, so a
/// cut detected in front of it still lands in the right place.
///
/// OGG and Opus files store the timestamps they are given, and the source can
/// bring faulty ones along (see [`crate::ogg`]), so those formats end with
/// [`RESTAMP_FILTER`].
fn tail_filters(
    opts: &ProcessingOptions,
    source_sr: u32,
    vad_cut: Option<String>,
) -> Option<String> {
    let limiter = limiter_filter(opts, output_rate(opts, source_sr));
    let tail = join_filters(join_filters(limiter, vad_cut), added_silence_filter(opts));
    let stores_timestamps = matches!(opts.output_format, OutputFormat::Ogg | OutputFormat::Opus);
    join_filters(tail, stores_timestamps.then(|| RESTAMP_FILTER.to_owned()))
}

/// `chain` with `tail` appended behind it, comma-joined; either may be absent.
fn join_filters(chain: Option<String>, tail: Option<String>) -> Option<String> {
    match (chain, tail) {
        (Some(c), Some(t)) => Some(format!("{c},{t}")),
        (c, t) => c.or(t),
    }
}

// ---------------------------------------------------------------------------
// Loudness normalization decision logic
// ---------------------------------------------------------------------------

/// Which loudness-normalization strategy to use, carrying whatever measured
/// data is needed to actually apply it.
///
/// Kept separate from [`NormResult`] (the logging-facing summary) because this
/// type also carries the measured [`LoudnormStats`]/gain needed by
/// [`apply_norm_decision`] to build the FFmpeg filter args.
#[derive(Debug, PartialEq)]
pub(crate) enum NormDecision {
    /// Standard 2-pass EBU R128 stats (duration >= 3.0s, first pass succeeded).
    /// Pass 2 is usually `loudnorm`'s dynamic mode; see [`loudnorm_pass2_filter`].
    Standard(LoudnormStats),
    /// 2-pass EBU R128 stats measured on a silence-padded copy of the input.
    Padded(LoudnormStats),
    /// One constant gain to the LUFS target, for a file under 3 s with the
    /// limiter on; see [`leave_peaks_to_limiter`].
    Gain { gain_db: f32 },
    /// Peak-normalization fallback with the computed gain.
    Peak { gain_db: f32 },
    /// No normalization applied.
    Skipped,
}

/// Pure decision: given already-measured (or not-yet-attempted) data, decide
/// which normalization strategy applies. No I/O, no ffmpeg invocation.
///
/// `standard_stats` is only consulted when `duration >= 3.0` -- below that
/// threshold the standard (unpadded) pass is never attempted by the caller,
/// mirroring the real measurement flow (see [`measure_loudness`]).
fn decide_normalization(
    duration: f32,
    standard_stats: Option<&LoudnormStats>,
    padded_stats: Option<&LoudnormStats>,
    peak_dbfs: Option<f32>,
    target_peak_dbfs: f32,
) -> NormDecision {
    if duration >= 3.0 {
        if let Some(stats) = standard_stats {
            return NormDecision::Standard(stats.clone());
        }
    }
    if let Some(stats) = padded_stats {
        return NormDecision::Padded(stats.clone());
    }
    match peak_dbfs {
        Some(peak) if peak.is_finite() => {
            let gain_db = target_peak_dbfs - peak;
            if gain_db <= 40.0 {
                NormDecision::Peak { gain_db }
            } else {
                NormDecision::Skipped
            }
        }
        _ => NormDecision::Skipped,
    }
}

/// Replaces `loudnorm` with a plain gain for a file under 3 s when the limiter
/// is on.
///
/// `loudnorm` gives such a file one constant gain and has no limiter there: when
/// the gain would push a peak over the true-peak target it uses less of it, and
/// the file ends up quieter than asked. With a limiter behind it the full gain can
/// be applied. Longer files keep `loudnorm`, which rides their level.
///
/// Padded statistics only exist for a file under 3 s, or one the trim made too
/// short to measure. The length in standard statistics is the one after a
/// threshold trim, which can also be under 3 s.
fn leave_peaks_to_limiter(decision: NormDecision, target_lufs: f32) -> NormDecision {
    let stats = match &decision {
        NormDecision::Padded(stats) => stats,
        NormDecision::Standard(stats) if stats.secs.is_some_and(|s| s < 3.0) => stats,
        _ => return decision,
    };
    match stats.input_i.parse::<f32>() {
        Ok(measured) => NormDecision::Gain {
            gain_db: target_lufs - measured,
        },
        Err(_) => decision,
    }
}

/// [`measure_loudness`], adjusted to the limiter if it is on: `loudnorm` then
/// aims at the limiter's ceiling instead of its own, so the two do not disagree.
fn measure_and_decide_normalization(
    input: &Path,
    ffmpeg: &Path,
    target_lufs: f32,
    duration: f32,
    prefix: Option<&str>,
    opts: &ProcessingOptions,
) -> NormDecision {
    let target_tp = opts.limiter_dbtp.unwrap_or(LOUDNORM_TP);
    let decision = measure_loudness(
        input,
        ffmpeg,
        (target_lufs, target_tp),
        duration,
        prefix,
        opts.target_peak_dbfs,
        opts.log.as_ref(),
    );
    match opts.limiter_dbtp {
        Some(_) => leave_peaks_to_limiter(decision, target_lufs),
        None => decision,
    }
}

/// Measures whatever is needed (standard -> padded -> peak, stopping as soon
/// as one succeeds) and returns the resulting [`NormDecision`]. This is the
/// only place that shells out to ffmpeg for normalization measurement;
/// `decide_normalization` itself stays pure and independently testable.
fn measure_loudness(
    input: &Path,
    ffmpeg: &Path,
    (target_lufs, target_tp): (f32, f32),
    duration: f32,
    prefix: Option<&str>,
    target_peak_dbfs: f32,
    log: Option<&std::sync::mpsc::Sender<AppMsg>>,
) -> NormDecision {
    /// A measurement that fails is not a file that fails.
    ///
    /// There are two more strategies behind each of these passes (padded
    /// loudnorm, then peak normalization), and the peak pass was already
    /// softened with `.ok()`. The EBU R128 passes were not: an unparseable
    /// pass-1 output -- FFmpeg refusing the file, or a build whose loudnorm
    /// prints something unexpected -- propagated straight out with `?` and
    /// killed the file, even though the very next strategy would have produced
    /// a perfectly good result. Note this cannot mask a missing FFmpeg: the
    /// final encoding pass still reports that, with its own stderr attached.
    fn soften(
        result: Result<Option<LoudnormStats>>,
        pass: &str,
        log: Option<&std::sync::mpsc::Sender<AppMsg>>,
    ) -> Option<LoudnormStats> {
        match result {
            Ok(stats) => stats,
            Err(e) => {
                if let Some(tx) = log {
                    let _ = tx.send(AppMsg::Log(format!(
                        "{pass} loudness measurement unavailable ({e}); \
                         falling back to the next strategy."
                    )));
                }
                None
            }
        }
    }

    let standard_stats = if duration >= 3.0 {
        soften(
            get_file_stats(input, ffmpeg, target_lufs, target_tp, prefix),
            "Standard",
            log,
        )
    } else {
        None
    };
    // `decide_normalization` stays the single source of truth for the
    // precedence rules; taking the stats back out of the decision (rather than
    // unwrapping the Option alongside it) keeps that from depending on an
    // unstated invariant about when Standard can be returned.
    if let NormDecision::Standard(stats) = decide_normalization(
        duration,
        standard_stats.as_ref(),
        None,
        None,
        target_peak_dbfs,
    ) {
        return NormDecision::Standard(stats);
    }

    let pad_secs = f32::max(5.0, duration + 1.0);
    let padded_stats = soften(
        get_file_stats_padded(input, ffmpeg, target_lufs, target_tp, pad_secs, prefix),
        "Padded",
        log,
    );
    if let NormDecision::Padded(stats) = decide_normalization(
        duration,
        standard_stats.as_ref(),
        padded_stats.as_ref(),
        None,
        target_peak_dbfs,
    ) {
        return NormDecision::Padded(stats);
    }

    let peak_dbfs = measure_peak_dbfs(input, ffmpeg, prefix)
        .ok()
        .filter(|p| p.is_finite());
    decide_normalization(
        duration,
        standard_stats.as_ref(),
        padded_stats.as_ref(),
        peak_dbfs,
        target_peak_dbfs,
    )
}

/// [`apply_norm_decision_then`] without a tail.
#[cfg(test)]
fn apply_norm_decision(
    cmd: &mut Command,
    decision: &NormDecision,
    target_lufs: f32,
    source_sr: u32,
    prefix: Option<&str>,
) -> NormResult {
    apply_norm_decision_then(cmd, decision, target_lufs, source_sr, prefix, None)
}

/// Applies a [`NormDecision`] to the FFmpeg command (pass-2 filter args), with
/// `tail` appended behind the normalization filter, and returns the
/// corresponding [`NormResult`] for logging.
///
/// `tail` is what [`tail_filters`] returns: everything that has to act on the
/// normalized signal.
///
/// Every branch explicitly sets `-ar source_sr`, even when the caller's own
/// pipeline never resampled the signal (in which case this is a no-op, since
/// FFmpeg would already output at `source_sr`). This matters for the Rust-DSP
/// (Automixer) pipeline, which runs at 48 kHz whenever nnnoiseless or
/// DeepFilterNet3 is on (and at the source rate otherwise): the Peak/Skipped
/// fallbacks used to omit `-ar` entirely, silently leaving the exported file at
/// 48 kHz instead of the original sample rate whenever loudness normalization
/// fell back past the Standard/Padded EBU R128 passes. `loudnorm` itself
/// resamples to 192 kHz internally in its dynamic mode, so the Standard/Padded
/// branches need it too.
fn apply_norm_decision_then(
    cmd: &mut Command,
    decision: &NormDecision,
    target_lufs: f32,
    source_sr: u32,
    prefix: Option<&str>,
    tail: Option<String>,
) -> NormResult {
    let chain = join_filters(norm_filter(decision, target_lufs, prefix), tail);
    if let Some(f) = chain {
        cmd.args(["-af", &f]);
    }
    cmd.args(["-ar", &source_sr.to_string()]);
    norm_result(decision)
}

/// The `-af` value that applies `decision` behind `prefix`, or `None` when
/// there is nothing to apply (normalization skipped and no prefix).
///
/// Exposed as a string, and not only through the command, because the Silero
/// VAD pass has to hear exactly this chain.
fn norm_filter(decision: &NormDecision, target_lufs: f32, prefix: Option<&str>) -> Option<String> {
    match decision {
        NormDecision::Standard(stats) | NormDecision::Padded(stats) => {
            Some(loudnorm_pass2_filter(target_lufs, stats, prefix))
        }
        NormDecision::Gain { gain_db } | NormDecision::Peak { gain_db } => {
            let vol_filter = format!("volume={:.4}dB", gain_db);
            Some(match prefix {
                Some(p) => format!("{},{}", p, vol_filter),
                None => vol_filter,
            })
        }
        NormDecision::Skipped => prefix.map(str::to_owned),
    }
}

/// The log summary of `decision`. The `loudnorm` mode is not known until the
/// encode has run; [`with_reported_mode`] fills it in from its stderr.
fn norm_result(decision: &NormDecision) -> NormResult {
    match decision {
        NormDecision::Standard(_) => NormResult::Standard { mode: None },
        NormDecision::Padded(_) => NormResult::Padded { mode: None },
        NormDecision::Gain { gain_db } => NormResult::Gain { gain_db: *gain_db },
        NormDecision::Peak { gain_db } => NormResult::Peak { gain_db: *gain_db },
        NormDecision::Skipped => NormResult::Skipped,
    }
}

/// `result` with the mode `loudnorm` reported in the encode's `stderr`, for the
/// two results that ran it.
fn with_reported_mode(result: NormResult, encode_stderr: &str) -> NormResult {
    let mode = extract_normalization_type(encode_stderr);
    match result {
        NormResult::Standard { .. } => NormResult::Standard { mode },
        NormResult::Padded { .. } => NormResult::Padded { mode },
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Output format helpers
// ---------------------------------------------------------------------------

/// Adds codec, bitrate and forced sample rate arguments to the FFmpeg command
/// based on the output format.
///
/// The forced rate goes behind any `-ar <source rate>` the pipeline has already
/// appended; the last one wins. FFmpeg converts after the whole `-af` chain, so
/// the filters, the loudness and the trim are the same at every output rate.
fn add_format_args(cmd: &mut std::process::Command, opts: &ProcessingOptions) {
    let format = opts.output_format;
    cmd.args(["-c:a", format.ffmpeg_codec()]);
    if format == OutputFormat::Opus {
        add_opus_args(cmd, opts.bitrate_kbps);
    } else if format == OutputFormat::Ogg {
        match opts.ogg_mode {
            OggMode::Variable => add_vorbis_vbr_args(cmd, opts.ogg_quality),
            OggMode::Constant => add_vorbis_cbr_args(cmd, opts.bitrate_kbps),
        }
        if opts.writes_ogg_as_wav() {
            // Named, or FFmpeg would go by the extension and write a real WAV.
            cmd.args(["-f", "ogg"]);
        }
    } else if format.needs_bitrate() {
        cmd.args(["-b:a", &format!("{}k", opts.bitrate_kbps)]);
    }
    // Opus has set its own rate above.
    if format != OutputFormat::Opus {
        if let Some(hz) = opts.output_sample_rate.hz() {
            cmd.args(["-ar", &hz.to_string()]);
        }
    }
    if opts.strip_metadata || format == OutputFormat::Opus {
        add_strip_metadata_args(cmd);
    }
}

/// Drops the input's tags and chapters, and with bitexact muxing the FFmpeg
/// version the muxer and encoder would write themselves. The audio is the same
/// either way.
///
/// The encoder's bare name can stay behind in MP3 and OGG: a Vorbis file has to
/// name its encoder, and MP3's LAME header also holds the encoder delay that
/// players need.
fn add_strip_metadata_args(cmd: &mut std::process::Command) {
    cmd.args([
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-fflags",
        "+bitexact",
        "-flags:a",
        "+bitexact",
    ]);
}

/// Vorbis VBR at a quality level: no rate management at all, so pauses cost
/// next to nothing and the speech gets what it needs. The size is not known
/// in advance; the batch log reports what came out (see [`ogg_bitrate_kbps`]).
///
/// Only levels from 0 up: FFmpeg treats a negative `-q:a` as unset, and
/// libvorbis then falls back to its default quality 3.
fn add_vorbis_vbr_args(cmd: &mut std::process::Command, quality: u8) {
    cmd.args(["-q:a", &quality.to_string()]);
}

/// Vorbis with hard rate management: average, minimum and maximum all at the
/// selected bitrate, so the file comes out at what the UI says (the way MP3's
/// CBR does). A bare `-b:a` would be libvorbis's average-only mode, which on
/// speech with pauses undershoots by about a quarter (36k gave ~27 kbps).
fn add_vorbis_cbr_args(cmd: &mut std::process::Command, bitrate_kbps: u32) {
    let rate = format!("{}k", bitrate_kbps);
    cmd.args(["-b:a", &rate, "-minrate", &rate, "-maxrate", &rate]);
}

/// The highest sample rate at which libvorbis does rate management at all.
/// Above it every OGG Constant bitrate is refused (measured: 50 000 Hz
/// encodes, 50 001, 56 000, 64 000, 88 200, 96 000 and 192 000 Hz do not);
/// Variable (`-q:a`) still encodes there.
pub(crate) const OGG_CONSTANT_MAX_RATE_HZ: u32 = 50_000;

/// The highest OGG Constant bitrate (kbps) libvorbis accepts for one channel at
/// `sample_rate`, or `None` when every offered option encodes. Only meaningful
/// up to [`OGG_CONSTANT_MAX_RATE_HZ`].
///
/// Measured with hard rate management (`-b:a`/`-minrate`/`-maxrate`, see
/// [`add_vorbis_cbr_args`]) on mono at 8, 11.025, 16, 22.05, 24, 32, 44.1 and
/// 48 kHz; the value is the highest that encoded among 16, 24, 32, 36, 48, 64,
/// 80, 90, 96, 100, 112 and 128. From 32 to 48 kHz all of 36-128 encode.
pub(crate) fn ogg_constant_max_kbps(sample_rate: u32) -> Option<u32> {
    match sample_rate {
        0..=11_024 => Some(36),
        11_025..=15_999 => Some(48),
        16_000..=22_049 => Some(100),
        22_050..=31_999 => Some(90),
        _ => None,
    }
}

/// A readable replacement for a failed encode that libvorbis refused because
/// the OGG Constant bitrate is above its limit at this sample rate, or because
/// the rate is above [`OGG_CONSTANT_MAX_RATE_HZ`].
///
/// FFmpeg reports that only as a failure to initialise the encoder. The file
/// is not changed to fit (a lower bitrate or another sample rate would not be
/// what was asked for), so it fails, saying what to pick instead. `None` when
/// the failure is anything else.
///
/// `source_rate` only counts when no output rate is forced.
fn ogg_constant_refusal(
    opts: &ProcessingOptions,
    source_rate: Option<u32>,
) -> Option<anyhow::Error> {
    if opts.output_format != OutputFormat::Ogg || opts.ogg_mode != OggMode::Constant {
        return None;
    }
    let sr = opts.output_sample_rate.hz().or(source_rate)?;
    if sr > OGG_CONSTANT_MAX_RATE_HZ {
        return Some(anyhow!(
            "OGG Constant cannot be encoded at this file's {} Hz: libvorbis has no constant \
             bitrate above {} Hz. Use the Variable mode, or set Sample rate to 48 kHz.",
            sr,
            OGG_CONSTANT_MAX_RATE_HZ
        ));
    }
    let max = ogg_constant_max_kbps(sr)?;
    (opts.bitrate_kbps > max).then(|| {
        anyhow!(
            "OGG Constant {} kbps cannot be encoded at this file's {} Hz: libvorbis allows at \
             most {} kbps for mono at that rate. Pick {} kbps or less, the Variable mode, or a \
             higher Sample rate.",
            opts.bitrate_kbps,
            sr,
            max,
            max
        )
    })
}

/// Average audio bitrate of an Ogg Vorbis file in kbps: the bytes of its audio
/// pages over its length.
///
/// The header pages are left out. Vorbis carries its codebooks in a setup
/// header of a few KB in every file, which on a 1.5 s line alone would add
/// ~19 kbps and make short lines look far more expensive than long ones --
/// and the Constant labels state the audio rate, so this is the comparable
/// number.
///
/// The length comes from the file itself -- the granule position of the last
/// page over the sample rate in the identification header -- so it costs no
/// FFmpeg process, and it is the length of the *output*, which a silence trim
/// makes shorter than the source. `None` when the file is not Ogg Vorbis or
/// has no audio.
pub fn ogg_bitrate_kbps(path: &Path) -> Option<f64> {
    let bytes = std::fs::read(path).ok()?;
    let (audio_bytes, secs) = ogg_vorbis_audio(&bytes)?;
    (secs > 0.0).then(|| audio_bytes as f64 * 8.0 / secs / 1000.0)
}

/// Bytes of the audio pages and the length in seconds of an Ogg Vorbis file.
fn ogg_vorbis_audio(bytes: &[u8]) -> Option<(usize, f64)> {
    const CAPTURE: &[u8] = b"OggS";
    if !bytes.starts_with(CAPTURE) {
        return None;
    }
    // First page: 27-byte header, then the segment table, then the
    // identification packet: 0x01 "vorbis", version (u32), channels (u8),
    // sample rate (u32 LE).
    let segments = *bytes.get(26)? as usize;
    let packet = 27 + segments;
    if bytes.get(packet..packet + 7)? != b"\x01vorbis" {
        return None;
    }
    let rate = u32::from_le_bytes(bytes.get(packet + 12..packet + 16)?.try_into().ok()?);
    if rate == 0 {
        return None;
    }
    // Walk the pages by their headers (rather than searching backwards for
    // "OggS", which can also occur inside audio data) and keep the granule
    // position of the last complete one. Every page before the first one with
    // a positive granule holds the three header packets.
    let mut pos = 0;
    let mut granule = 0i64;
    let mut header_bytes = 0;
    while bytes.get(pos..pos + 4) == Some(CAPTURE) {
        let segments = *bytes.get(pos + 26)? as usize;
        let table = bytes.get(pos + 27..pos + 27 + segments)?;
        let len = 27 + segments + table.iter().map(|&s| s as usize).sum::<usize>();
        if pos + len > bytes.len() {
            break;
        }
        let page_granule = i64::from_le_bytes(bytes.get(pos + 6..pos + 14)?.try_into().ok()?);
        if granule <= 0 && page_granule <= 0 {
            header_bytes += len;
        }
        // -1 marks a page on which no packet ends.
        if page_granule >= 0 {
            granule = page_granule;
        }
        pos += len;
    }
    (granule > 0).then(|| (pos - header_bytes, granule as f64 / rate as f64))
}

/// The log line for a Variable-mode OGG batch: the lowest and highest file
/// bitrates, widened to whole kbps so the range brackets the real values.
pub fn ogg_bitrate_range_line(min_kbps: f64, max_kbps: f64, files: usize) -> String {
    let lo = min_kbps.floor() as u64;
    let hi = max_kbps.ceil() as u64;
    let range = if lo == hi {
        format!("{lo} kbps")
    } else {
        format!("{lo}-{hi} kbps")
    };
    let noun = if files == 1 { "file" } else { "files" };
    format!("OGG Variable bitrate: {range} ({files} {noun})")
}

/// Opus is encoded with `-application voip` up to this bitrate and `audio`
/// above it. Provisional: `voip` biases libopus towards SILK/hybrid, which
/// should suit speech at low rates, but that is to be confirmed by ear. Flip
/// `OPUS_LOW_RATE_APPLICATION` to "audio" if it does not sound more natural.
const OPUS_VOIP_MAX_KBPS: u32 = 48;
const OPUS_LOW_RATE_APPLICATION: &str = "voip";

/// Filter that turns whatever the source has into one channel, for every
/// output format. It belongs in the filter prefix that the loudness
/// measurement also sees, so that normalization corrects whatever level the
/// downmix produces (a bare `-ac 1` at encode time would run after the loudnorm
/// and peak limiting). A recording with the voice on one channel only comes out
/// 6 dB down; normalization restores that, without it the file stays quieter.
/// `aformat` rather than `pan=mono|...c1`, which fails on mono sources.
const MONO_DOWNMIX_FILTER: &str = "aformat=channel_layouts=mono";

/// Flags that make the smallest Opus file that still sounds natural for speech.
///
/// - `-vbr on`: full VBR, the best quality per byte.
/// - `-frame_duration 60` at low rates: fewer packets, so less TOC/Ogg overhead.
/// - `-compression_level 10`: maximum encoder effort; the files are short.
/// - `-ac 1`: safety net; the mono conversion itself is in the filter prefix.
/// - `-ar 48000`: libopus rejects anything but 8/12/16/24/48 kHz, and the
///   pipeline has already appended `-ar <source rate>` (the last `-ar` wins).
///
/// The metadata is always dropped as well, see [`add_strip_metadata_args`].
fn add_opus_args(cmd: &mut std::process::Command, bitrate_kbps: u32) {
    let low_rate = bitrate_kbps <= OPUS_VOIP_MAX_KBPS;
    cmd.args(["-b:a", &format!("{}k", bitrate_kbps)]);
    cmd.args(["-vbr", "on", "-compression_level", "10"]);
    cmd.args([
        "-application",
        if low_rate {
            OPUS_LOW_RATE_APPLICATION
        } else {
            "audio"
        },
    ]);
    if low_rate {
        cmd.args(["-frame_duration", "60"]);
    }
    cmd.args(["-ac", "1", "-ar", "48000"]);
}

/// The scratch name the encoder writes to before the result is committed.
///
/// The extension is preserved (`line1.wav` -> `line1.vocan-partial.wav`)
/// because FFmpeg picks its muxer from it.
fn partial_path(output: &Path) -> std::path::PathBuf {
    let mut name = output.file_stem().unwrap_or_default().to_os_string();
    name.push(".vocan-partial.");
    name.push(output.extension().unwrap_or_default());
    output.with_file_name(name)
}

/// Whether a successful FFmpeg run encoded no audio, read from its stderr so
/// that it costs no process.
///
/// FFmpeg says so itself ("Output file is empty"), but not for every codec:
/// FLAC writes a closing packet even for an empty stream, and that silences the
/// warning. The summary still shows it, as no audio bytes and an end time of
/// zero. A real file of a few milliseconds looks the same, so the summary only
/// counts after a level trim, which never leaves less than its 50 ms window.
///
/// With `silence_added` the file is never empty, so what counts is whether any
/// audio got as far as the silence: FFmpeg prints no sample count when none did.
/// See [`added_silence_filter`].
fn nothing_encoded(stderr: &str, level_trimmed: bool, silence_added: bool) -> bool {
    if silence_added {
        return !stderr
            .lines()
            .any(|l| l.contains(TAKE_COUNTER) && l.contains("Number of samples:"));
    }
    if stderr.contains("Output file is empty") {
        return true;
    }
    let no_bytes = stderr.contains("audio:0KiB") || stderr.contains("audio:0kB");
    // The last progress line is the final one. "N/A" and a negative time both
    // mean that no packet was timed.
    let ends_at_zero = stderr.rsplit_once("time=").is_some_and(|(_, rest)| {
        let time = rest.split_whitespace().next().unwrap_or("");
        time.starts_with('-') || !time.contains(|c: char| ('1'..='9').contains(&c))
    });
    level_trimmed && no_bytes && ends_at_zero
}

/// The error for a file the level-based trim would leave, or has left, empty.
/// `peak_db` is the loudest sample, where it is known.
fn trimmed_to_nothing(threshold: SilenceThreshold, peak_db: Option<f32>) -> anyhow::Error {
    let loudest = match peak_db {
        Some(db) if db.is_finite() => format!(" Its loudest moment is {db:.1} dB."),
        Some(_) => " Its loudest moment is digital silence.".to_owned(),
        None => String::new(),
    };
    anyhow!(
        "nothing in this file stays above the Trim silence threshold ({:.0} dB) long enough \
         to count as sound, so trimming would leave an empty file.{loudest} Lower the \
         threshold, or check the take.",
        threshold.db()
    )
}

/// The threshold of the level-based trim, or `None` when that trim is not used.
fn level_trim(opts: &ProcessingOptions) -> Option<SilenceThreshold> {
    (opts.trim_silence && !opts.trim_silence_vad).then_some(opts.trim_silence_threshold)
}

/// Runs the final encoding pass, publishing its result only if it completed.
///
/// FFmpeg writes straight to the path it is given, so an interrupted run leaves
/// a truncated file sitting at the destination looking exactly like a finished
/// conversion -- and a half-written voice-over line is worse than a missing one,
/// because nothing downstream can tell. That was survivable while Stop only took
/// effect between files; now that it terminates children mid-encode (and closing
/// the window does too), it is a live hazard.
///
/// So: encode to a sibling scratch name and rename on success. Rename within one
/// directory is atomic on both Windows and POSIX, and `std::fs::rename` replaces
/// an existing destination on both.
///
/// An encode that produced no audio is a failure too. FFmpeg exits with 0 for
/// it, and the file it leaves behind is valid and empty. The level-based trim,
/// if one was in the chain, is the usual reason nothing is left, and the error
/// names its threshold.
///
/// An OGG file also has its timestamps checked before it is published, see
/// [`check_ogg_timestamps`].
///
/// Returns FFmpeg's stderr, where `loudnorm` reports the mode it used.
fn run_encode(cmd: &mut Command, output: &Path, opts: &ProcessingOptions) -> Result<String> {
    let level_trim = level_trim(opts);
    let partial = partial_path(output);
    cmd.arg(&partial);

    let result = output_supervised(cmd).context("Failed to run FFmpeg (Conversion)");
    let cleanup = || {
        let _ = std::fs::remove_file(&partial);
    };

    let final_output = match result {
        Ok(out) => out,
        Err(e) => {
            cleanup();
            return Err(e);
        }
    };
    if !final_output.status.success() {
        cleanup();
        return Err(crate::ffmpeg::ffmpeg_failed(
            "conversion",
            &String::from_utf8_lossy(&final_output.stderr),
        ));
    }
    let stderr = String::from_utf8_lossy(&final_output.stderr);
    let silence_added = filter_arg(cmd).is_some_and(|f| f.contains(TAKE_COUNTER));
    if nothing_encoded(&stderr, level_trim.is_some(), silence_added) {
        cleanup();
        return Err(match level_trim {
            Some(threshold) => trimmed_to_nothing(threshold, None),
            None => anyhow!("the file came out with no audio at all"),
        });
    }

    if opts.output_format == OutputFormat::Ogg {
        check_ogg_timestamps(&partial, output, opts).inspect_err(|_| cleanup())?;
    }

    std::fs::rename(&partial, output).map_err(|e| {
        cleanup();
        anyhow!(
            "encoded {} but could not move it into place: {}",
            partial.display(),
            e
        )
    })?;
    Ok(String::from_utf8_lossy(&final_output.stderr).into_owned())
}

/// Checks the timestamps of the OGG file just encoded to `partial`, and corrects
/// them in place when they are off by a constant. `output` only names the file
/// in the log.
///
/// [`RESTAMP_FILTER`] should leave nothing to correct. This is for the FFmpeg
/// that does it wrong all the same: VOCAN runs whichever one is installed.
fn check_ogg_timestamps(partial: &Path, output: &Path, opts: &ProcessingOptions) -> Result<()> {
    let bytes = std::fs::read(partial).context("cannot read the encoded file back")?;
    let message = match ogg::check(&bytes)? {
        Timestamps::Correct => return Ok(()),
        Timestamps::Repaired { off_by, file } => {
            std::fs::write(partial, file).context("cannot write the corrected file")?;
            format!(
                "the encoder's timestamps were off by {} samples; corrected, the audio is \
                 unchanged",
                off_by.abs()
            )
        }
        Timestamps::Unknown => {
            "[WARNING] the timestamps of the OGG file could not be checked".into()
        }
    };
    if let Some(tx) = &opts.log {
        let name = output.file_name().unwrap_or_default().to_string_lossy();
        let _ = tx.send(AppMsg::Log(format!("{name}: {message}")));
    }
    Ok(())
}

/// The `-af` value of a built command.
fn filter_arg(cmd: &Command) -> Option<String> {
    cmd.get_args()
        .skip_while(|a| *a != "-af")
        .nth(1)
        .map(|a| a.to_string_lossy().into_owned())
}

/// Checks the file `encode` has just written, if the option is on, and reports
/// to the log.
///
/// `encode_input` is what the encode read: the source itself, or the scratch
/// WAV with the Automixer on. The filter chain is taken from the command that
/// ran rather than put together again, so the two cannot differ. `source` only
/// names the file.
///
/// Never an error: the file is complete and in place, and whether a warning
/// matters is the user's call.
fn verify_encode(
    source: &Path,
    encode_input: &Path,
    encode: &Command,
    output: &Path,
    opts: &ProcessingOptions,
    ffmpeg: &Path,
) {
    if !opts.verify_output {
        return;
    }
    let result = verify::measure(encode_input, filter_arg(encode).as_deref(), output, ffmpeg);
    let name = source.file_name().unwrap_or_default().to_string_lossy();
    let (line, flagged) = match result {
        Ok(m) => {
            let problems = m.problems(opts.output_format);
            if problems.is_empty() {
                (format!("{name}: verified, {}", m.summary()), false)
            } else {
                let problems = problems.join("; ");
                (
                    format!("[WARNING] {name}: {problems} ({})", m.summary()),
                    true,
                )
            }
        }
        // Stopped by the user: the check was killed, not failed.
        Err(_) if proc::is_terminating() => return,
        Err(e) => (
            format!("[WARNING] {name}: the written file could not be verified: {e}"),
            true,
        ),
    };
    if let Some(tx) = &opts.log {
        let _ = tx.send(AppMsg::Verified { line, flagged });
    }
}

/// Reads a raw little-endian f32 stream directly into a `Vec<f32>`.
///
/// Buffering the whole stream into a `Vec<u8>` and converting afterwards would
/// keep a second full-length copy of the signal alive (115 MB for a 10-minute
/// mono 48kHz file) for the remainder of the pipeline. `Read::read` makes no
/// promise about landing on a 4-byte boundary, so a 0-3 byte remainder is
/// carried across iterations.
fn read_f32le_stream(reader: &mut impl Read) -> Result<Vec<f32>> {
    /// `Vec::try_reserve` with a message a user can act on.
    ///
    /// This is the one allocation in the pipeline whose size is not known in
    /// advance, so it is the one that has to grow fallibly: an infallible
    /// `extend` that cannot get memory **aborts the process**, which
    /// `catch_unwind` in the batch worker never sees -- one oversized file
    /// would take the whole run down rather than being skipped with an error.
    ///
    /// `try_reserve` (not `try_reserve_exact`) because it keeps `Vec`'s
    /// geometric growth; reserving exactly per chunk would make this O(n^2).
    fn grow(samples: &mut Vec<f32>, extra: usize) -> Result<()> {
        samples.try_reserve(extra).map_err(|_| {
            anyhow!(
                "ran out of memory decoding this file ({:.2} GB of samples read so far). \
                 Process it without Automixer, or split it into shorter takes.",
                (samples.len() as f64 * 4.0) / (1024.0 * 1024.0 * 1024.0)
            )
        })
    }

    let mut samples: Vec<f32> = Vec::new();
    grow(&mut samples, 1 << 18)?;
    let mut buf = vec![0u8; 1 << 16];
    let mut rem = [0u8; 4];
    let mut rem_len = 0usize;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let mut chunk = &buf[..n];

        // Finish the sample straddling the previous read, if any.
        if rem_len > 0 {
            let take = (4 - rem_len).min(chunk.len());
            rem[rem_len..rem_len + take].copy_from_slice(&chunk[..take]);
            rem_len += take;
            chunk = &chunk[take..];
            if rem_len == 4 {
                grow(&mut samples, 1)?;
                samples.push(f32::from_le_bytes(rem));
                rem_len = 0;
            }
        }

        let usable = chunk.len() - chunk.len() % 4;
        grow(&mut samples, usable / 4)?;
        samples.extend(
            chunk[..usable]
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        );

        // Only overwrite the remainder when this read actually left one --
        // `chunk` can be empty here after topping up a previous remainder.
        let tail = &chunk[usable..];
        if !tail.is_empty() {
            rem[..tail.len()].copy_from_slice(tail);
            rem_len = tail.len();
        }
    }

    Ok(samples)
}

// ---------------------------------------------------------------------------
// New pipeline with Rust DSP (when automixer + new modules are active)
// ---------------------------------------------------------------------------

/// Processes the file using Rust DSP (SG/NN + adaptive EQ) between the de-esser and the rest of the chain.
///
/// **Loudnorm correctness:** All loudness/peak measurements (pass-1 stats) are
/// performed on the DSP-processed audio (written to a temp WAV file), not the
/// original input. This ensures the normalization in pass-2 (linear or dynamic,
/// whichever `loudnorm` picks; see [`loudnorm_pass2_filter`]) operates on the
/// same signal that was measured, producing correct target loudness.
///
/// `trim` is the silence trim picked for this file (see [`plan_trim`]). A
/// threshold trim is appended behind the clean-up chain and in front of the
/// normalization in step 6; Silero VAD is run on the normalized result and its
/// cut goes behind the normalization.
fn process_with_rust_dsp(
    input: &Path,
    output: &Path,
    opts: &ProcessingOptions,
    ffmpeg: &Path,
    trim: Trim,
) -> Result<NormResult> {
    // 1. Get original sample rate (to restore later).
    //
    // `probe_input` rather than `get_sample_rate`: both spawn exactly one
    // ffmpeg process and parse the same stderr, but this one also returns the
    // duration, which the memory gate below needs to size its request. The
    // per-file process count is unchanged.
    let (probed_sr, probed_duration) = probe_input(input, ffmpeg);
    let source_sr = probed_sr.unwrap_or(44100);

    // Only nnnoiseless (RNNoise) and DeepFilterNet3 hard-require 48kHz; every
    // other stage takes the rate as a parameter and is correct at any of them.
    // When neither is enabled we run the DSP at the source rate, which drops
    // two sample-rate conversions per file (source -> 48k on decode, 48k ->
    // source on encode) along with the quality loss they carry.
    let needs_48k = opts.automixer_dfn3_dereverb || opts.automixer_nn_dereverb;
    let dsp_sr: u32 = if needs_48k { 48_000 } else { source_sr };

    // Admission gate for the in-memory stages below. Weighted by this file's
    // own estimated footprint, so a batch of short voice-over lines never
    // contends and pays only one uncontended mutex acquisition per file. It
    // exists for the collective case -- `cores - 1` files that each fit but
    // together do not -- where the alternative is a failed allocation, which in
    // Rust aborts the process and loses the entire run.
    //
    // `probed_duration` is the untrimmed length even when the silence trim is
    // on, so the request is an overestimate for trimmed files -- which is the
    // direction a reservation is allowed to be wrong in.
    let memory_permit = memory::gate().acquire(
        memory::estimated_dsp_bytes(probed_duration, dsp_sr, opts.automixer_dfn3_dereverb),
        |msg| {
            if let Some(tx) = &opts.log {
                let _ = tx.send(AppMsg::Log(msg));
            }
        },
    );

    // 2+3. FFmpeg de-esser → stdout (f32le) → memory (no temp file)
    //
    // No silence trim here: with the Automixer on, the trim runs at the *end*
    // of the chain instead (see step 6). Trimming first would be cheaper --
    // every stage below would see a shorter signal -- but it would ask the
    // threshold to tell speech from silence on the noisiest version of the
    // audio that exists, before dereverb, the expander and the gate have taken
    // the noise out. On an untreated room that is exactly when the trim finds
    // no silence at all and does nothing.
    let mut child = ffmpeg_cmd(ffmpeg)
        .args(["-y", "-hide_banner", "-i"])
        .arg(input)
        .args(["-vn", "-af", &deesser_only_filter()])
        .args(["-ac", "1", "-ar", &dsp_sr.to_string()])
        .args(["-f", "f32le", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("FFmpeg spawn failed (de-esser pass)")?;

    // Registered so Stop / closing the window can terminate this pass mid-file
    // instead of only between files. Declared after `child` so it drops first;
    // see `proc::register` for why that ordering is load-bearing.
    let _child_guard = proc::register(&child);

    // Read stderr in a separate thread to avoid blocking FFmpeg
    // when there is large diagnostic output.
    let mut stderr_pipe = child.stderr.take().expect("stderr piped");
    let stderr_handle = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr_pipe.read_to_string(&mut s);
        s
    });

    // `Child::drop` neither kills nor reaps. Propagating a read error with `?`
    // straight out of this scope therefore used to leak a live ffmpeg process
    // *and* the stderr thread above, permanently blocked in `read_to_string` --
    // once per failing file, for the rest of the session. So: take the result,
    // tear the child down unconditionally, and only then propagate.
    let read_result = match child.stdout.as_mut() {
        Some(stdout) => read_f32le_stream(stdout),
        None => Err(anyhow!("FFmpeg stdout not piped")),
    };
    // Close our read end before waiting. If the read above bailed out early,
    // ffmpeg is still producing output, and leaving the pipe open would block it
    // as soon as the buffer filled -- deadlocking the `wait()` below.
    drop(child.stdout.take());
    let status = child.wait();
    let stderr_text = stderr_handle.join().unwrap_or_default();

    let samples = read_result.context("reading FFmpeg de-esser output")?;
    let status = status.context("FFmpeg de-esser wait failed")?;
    if !status.success() {
        return Err(anyhow!("FFmpeg de-esser pass failed: {}", stderr_text));
    }

    // Nothing came back. Every stage below tolerates an empty buffer, so
    // without this the run would succeed and publish a valid, entirely empty
    // audio file -- indistinguishable from a real conversion until something
    // downstream plays it. Failing the file instead puts the reason in the log
    // and leaves the destination untouched, which is the same bargain
    // `run_encode` strikes with its scratch file.
    if samples.is_empty() {
        return Err(anyhow!("the file decoded to no audio at all"));
    }

    // 4. Rust DSP
    let mut processed = samples;

    // --- Noise floor estimation (BEFORE dereverb) ---
    // The spec requires analysis on the raw/pre-dereverb signal — denoising
    // distorts the floor characteristic and biases the estimate.
    // We run it on the post-de-esser samples (the earliest point in Rust memory);
    // the de-esser is a subtle HF filter that won't materially affect broadband
    // RMS noise-floor estimation.
    //
    // The expander's threshold sits above this floor, so it is only trusted
    // when the take has real pauses: the floor well under the voice. On a take
    // without them the "floor" is quiet speech, and the stage is left out.
    let log_line = |msg: String| {
        if let Some(tx) = &opts.log {
            let name = input.file_name().unwrap_or_default().to_string_lossy();
            let _ = tx.send(AppMsg::Log(format!("{name}: {msg}")));
        }
    };
    let expander_noise_floor = if opts.automixer_expander {
        match audio_effects::estimate_floor_and_voice_db(&processed, dsp_sr) {
            Some((floor, voice)) if voice - floor >= audio_effects::EXPANDER_MIN_SPREAD_DB => {
                log_line(format!(
                    "expander: room at {floor:.1} dBFS, turning down what stays under {:.1} dBFS",
                    audio_effects::expander_threshold_db(floor, opts.automixer_expander_safety_pct)
                ));
                Some(floor)
            }
            Some(_) => {
                log_line(
                    "expander left out: no pauses quiet enough to tell the room from the voice"
                        .to_owned(),
                );
                None
            }
            None => {
                log_line("expander left out: too short to measure the room".to_owned());
                None
            }
        }
    } else {
        None
    };

    // Dereverb FIRST — reverb tails would otherwise confuse the gate
    // and smear bands that the EQ would later emphasize.
    if opts.automixer_dfn3_dereverb {
        let params = audio_effects::DereverbParams {
            mix: opts.automixer_dfn3_mix / 100.0,
            attenuation_limit: 30.0,
            post_filter: opts.automixer_dfn3_postfilter,
        };
        // Look for the deep-filter binary in the models folder next to our exe.
        let dfn_path = audio_effects::dfn3_binary_path(ffmpeg)
            .ok_or_else(|| anyhow!("cannot locate {}", audio_effects::DFN3_BINARY))?;
        let (wet, dry_tail) =
            audio_effects::apply_dereverb_dfn3_reporting(&processed, &params, &dfn_path, ffmpeg)?;
        processed = wet;
        if dry_tail > 0 {
            log_line(format!(
                "DeepFilterNet3 returned {dry_tail} samples ({:.0} ms) short; the end of the take \
                 was left unprocessed",
                dry_tail as f32 * 1000.0 / dsp_sr as f32
            ));
        }
    }

    // --- Downward Expander (after dereverb, before spectral gate / nnnoise) ---
    // Uses the noise floor estimated on the pre-dereverb signal. When that
    // estimate was not usable the stage is bypassed for this file, and the log
    // above says why.
    if opts.automixer_expander {
        if let Some(noise_floor_db) = expander_noise_floor {
            let params = audio_effects::ExpanderParams {
                safety_pct: opts.automixer_expander_safety_pct,
                reduction_profile: opts.automixer_expander_reduction_profile,
                ..Default::default()
            };
            audio_effects::apply_expander_inplace(
                &mut processed,
                dsp_sr,
                1,
                &params,
                noise_floor_db,
            );
        }
    }

    // Denoise: spectral gate OR nnnoise (mutually exclusive)
    if opts.automixer_spectral_gate {
        processed = audio_effects::apply_spectral_gate(
            &processed,
            dsp_sr,
            1,
            &audio_effects::SpectralGateParams::default(),
        )?;
    } else if opts.automixer_nn_dereverb {
        processed =
            audio_effects::apply_nnnoise(&processed, &audio_effects::NnnoiseParams::default())?;
    }

    // Adaptive EQ — LAST in the chain (in-place). It measures here, on the
    // cleaned-up signal, so noise does not count as part of the voice's tone. The
    // fixed EQ in `post_deesser_filters()` comes after it and is not measured.
    if opts.automixer_adaptive_eq {
        let description = match audio_effects::measure_voice_bands(&processed, dsp_sr) {
            Some(bands) => {
                let plan = audio_effects::plan_adaptive_eq(&bands, dsp_sr);
                audio_effects::apply_adaptive_eq_inplace(&mut processed, dsp_sr, 1, &plan.gains_db);
                plan.describe()
            }
            None => "adaptive EQ left out, nothing to measure".to_owned(),
        };
        log_line(description);
    }

    // The trim runs in step 6, downstream of this buffer, and a take entirely
    // below the threshold would be cut down to nothing there. `run_encode`
    // reports that whenever it happens; this check catches the clear cases
    // before the measurement and encoding passes are spent on them, and can
    // still say how loud the take was.
    //
    // The check is deliberately one-sided. `post_deesser_filters()` sits
    // between this buffer and the trim and makes a low-level signal louder, so
    // the margin below has to cover all of that gain. Too small a margin rejects
    // a file that had a perfectly good take in it; too large a one only leaves
    // the file to `run_encode`.
    //
    // Threshold trim only. Silero VAD never empties a file: when it finds no
    // speech it leaves the file alone, so there is nothing to guard against.
    if let Some(threshold) = level_trim(opts) {
        let peak = processed.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        let peak_db = if peak > 0.0 {
            20.0 * peak.log10()
        } else {
            f32::NEG_INFINITY
        };
        if peak_db + POST_FILTER_GAIN_MARGIN_DB < threshold.db() {
            return Err(trimmed_to_nothing(threshold, Some(peak_db)));
        }
    }

    // 5. Write processed samples to a temp WAV file using hound.
    //    This file is used for BOTH loudnorm pass-1 measurement AND as the
    //    input to the final FFmpeg encoding pass, ensuring the signal measured
    //    is the same signal that gets normalized and encoded.
    let mut temp_builder = tempfile::Builder::new();
    temp_builder.suffix(".wav");
    let temp_wav = match proc::scratch_dir() {
        Some(dir) => temp_builder.tempfile_in(dir),
        None => temp_builder.tempfile(),
    }
    .context("cannot create temp wav for DSP output")?;
    let temp_wav_path = temp_wav.path().to_path_buf();
    let processed_len = processed.len();
    {
        let spec = hound::WavSpec {
            sample_rate: dsp_sr,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
            channels: 1,
        };
        let mut writer =
            hound::WavWriter::create(&temp_wav_path, spec).context("cannot write temp wav")?;
        for &s in &processed {
            writer.write_sample(s)?;
        }
        writer.finalize()?;
    }
    // The signal now lives on disk and is only ever read back through FFmpeg;
    // holding the in-memory copy through the measurement and encoding passes
    // below would pin a full-length buffer for no reason.
    drop(processed);
    // The signal lives on disk from here on and the remaining passes stream it
    // through ffmpeg, so the reservation goes back to the pool now rather than
    // at the end of the function.
    drop(memory_permit);

    // 6. Second FFmpeg call: temp WAV → filters (HPF, EQ, compressor) → normalization → encoding
    let mut cmd = ffmpeg_cmd(ffmpeg);
    cmd.args(["-y", "-hide_banner", "-i"])
        .arg(&temp_wav_path)
        .arg("-vn");

    // The silence trim goes last, behind the whole clean-up chain, so the
    // threshold judges the signal after dereverb, the expander and the gate
    // have taken the noise out of it -- the version where quiet actually means
    // quiet. Appending it to `post_filters` rather than to any one command is
    // what keeps that honest: this one string is what the pass-1 measurement
    // reads, what pass 2 encodes, and what the un-normalized branch below
    // uses, so all three see the same trimmed audio by construction (a
    // threshold trim; the Silero VAD cut is appended after them).
    //
    // Silero VAD is the exception, and deliberately: it is not a level gate, so
    // it does not need the noise taken out first, but it does need the voice at
    // a usable level, which only the normalization provides. Its cut is
    // detected on the normalized stream and appended behind the normalization
    // below, so the measurements here see the whole, untrimmed take.
    let post_filters = match &trim {
        Trim::Threshold(chain) => format!("{},{}", post_deesser_filters(opts), chain),
        Trim::Off | Trim::Vad(_) => post_deesser_filters(opts),
    };

    // Normalization and encoding — stats measured on the PROCESSED temp WAV.
    let norm_result = if let Some(lufs) = opts.target_lufs {
        // We wrote this WAV ourselves one step above, so its duration is known
        // exactly -- shelling out to FFmpeg just to re-measure it would be a
        // whole extra process per file. It is the length *before* the trim,
        // which only picks which measurement is attempted first; see the same
        // note on the non-Automixer path for why that errs safely.
        let duration = processed_len as f32 / dsp_sr as f32;
        let decision = measure_and_decide_normalization(
            &temp_wav_path,
            ffmpeg,
            lufs,
            duration,
            Some(&post_filters),
            opts,
        );
        // The normalization chain is a string before it is a command, because
        // the speech detection reads the output of exactly this chain.
        let chain = norm_filter(&decision, lufs, Some(&post_filters));
        let vad_cut = match &trim {
            Trim::Vad(model) => {
                vad_trim_chain(input, &temp_wav_path, model, chain.as_deref(), ffmpeg, opts)?
            }
            Trim::Off | Trim::Threshold(_) => None,
        };
        apply_norm_decision_then(
            &mut cmd,
            &decision,
            lufs,
            source_sr,
            Some(&post_filters),
            tail_filters(opts, source_sr, vad_cut),
        )
    } else {
        // No normalization requested at all -- still must restore the
        // original sample rate: with nnnoiseless or DeepFilterNet3 on, the DSP
        // stage above ran at 48 kHz and the temp WAV we're now reading is
        // 48 kHz too (otherwise `-ar` is a no-op).
        //
        // With nothing to normalize, the clean-up chain is all the model can be
        // given to hear.
        let vad_cut = match &trim {
            Trim::Vad(model) => vad_trim_chain(
                input,
                &temp_wav_path,
                model,
                Some(&post_filters),
                ffmpeg,
                opts,
            )?,
            Trim::Off | Trim::Threshold(_) => None,
        };
        let filter = match tail_filters(opts, source_sr, vad_cut) {
            Some(tail) => format!("{post_filters},{tail}"),
            None => post_filters,
        };
        cmd.args(["-af", &filter, "-ar", &source_sr.to_string()]);
        NormResult::Off
    };

    add_format_args(&mut cmd, opts);
    let stderr = run_encode(&mut cmd, output, opts)
        .map_err(|e| ogg_constant_refusal(opts, Some(source_sr)).unwrap_or(e))?;
    verify_encode(input, &temp_wav_path, &cmd, output, opts, ffmpeg);

    Ok(with_reported_mode(norm_result, &stderr))
}

// ---------------------------------------------------------------------------
// Main file processing function
// ---------------------------------------------------------------------------

/// Where the processed version of `input` will be written.
///
/// Exposed so the batch scanner can detect two inputs that map to the same
/// output *before* processing starts, rather than letting two ffmpeg processes
/// write the same file at once. Both callers going through one function is what
/// makes that check agree with reality by construction.
pub fn output_path_for(
    input: &Path,
    input_base: &Path,
    output_base: &Path,
    opts: &ProcessingOptions,
) -> Result<std::path::PathBuf> {
    let rel_path = input.strip_prefix(input_base)?;
    Ok(output_base
        .join(rel_path)
        .with_extension(opts.output_extension()))
}

pub fn process_single_file(
    input: &Path,
    input_base: &Path,
    output_base: &Path,
    opts: &ProcessingOptions,
    ffmpeg: &Path,
) -> Result<NormResult> {
    let output = output_path_for(input, input_base, output_base, opts)?;

    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Settled once per file, before either pipeline, so that a Silero VAD
    // setup failure (no engine, no model) stops the file before any real work
    // has been done. The detection itself happens later, behind the
    // normalization, inside each pipeline.
    let trim = plan_trim(opts)?;

    // If automixer is enabled, use the new pipeline with Rust DSP.
    // Otherwise, use old logic (no additional modules).
    if opts.automixer {
        return process_with_rust_dsp(input, &output, opts, ffmpeg, trim);
    }

    // Old pipeline (without automixer)
    let mut cmd = ffmpeg_cmd(ffmpeg);
    cmd.args(["-y", "-hide_banner", "-i"]).arg(input).arg("-vn");

    // This path has no clean-up chain, so the prefix -- the one every
    // measurement pass and the encode already take -- is the downmix, the high
    // and low pass if they are on, and the trim. The filters go in front of the
    // trim so that rumble does not pass for sound.
    // Passing it there rather than bolting it onto the encode alone is what
    // keeps pass 1 and pass 2 looking at the same signal: measure the trimmed
    // take, normalize the trimmed take.
    //
    // There is no clean-up chain here for the trim to sit behind, so the
    // threshold meets the raw recording. That is the case the presets exist
    // for: on an untreated room, Recommended can find no silence at all and
    // Hard is the answer.
    //
    // Silero VAD is not part of the prefix: it is cut from the *normalized*
    // take, so it follows the normalization instead (see below), and the
    // measurements see the whole take.
    //
    // Every output is mono -- VOCAN is for dubbing takes, which are mono by
    // nature, and a stereo stream would split a low bitrate between two
    // channels (and push libvorbis's Constant minimum from 32 to 45 kbps at
    // 44.1/48 kHz). The downmix leads the prefix for the same reason as the
    // trim: every measurement and the encode must hear the mono signal. (The
    // Automixer path is mono from its first pass.)
    let filters = join_filters(high_pass_filter(opts), low_pass_filter(opts));
    let mono = join_filters(Some(MONO_DOWNMIX_FILTER.to_string()), filters.clone());
    let prefix_owned = join_filters(
        mono.clone(),
        match &trim {
            Trim::Threshold(chain) => Some(chain.clone()),
            Trim::Off | Trim::Vad(_) => None,
        },
    );
    let trim_prefix = prefix_owned.as_deref();

    let norm_result = if let Some(lufs) = opts.target_lufs {
        // One probe process yields both values; they come from the same stderr.
        let (probed_sr, probed_duration) = probe_input(input, ffmpeg);
        let source_sr = probed_sr.unwrap_or(44100);
        // The *untrimmed* duration, which is all a probe can report without a
        // process of its own. It only picks which measurement is attempted
        // first, and it errs the safe way: a take that falls under 3s once
        // trimmed still gets the standard pass tried on it, and if that pass
        // comes back -inf or unparseable -- which is exactly what too-short
        // material produces -- the padded pass behind it catches the file.
        let duration = probed_duration.unwrap_or(0.0);
        let decision =
            measure_and_decide_normalization(input, ffmpeg, lufs, duration, trim_prefix, opts);
        // The chain as a string first: the speech detection reads its output.
        let chain = norm_filter(&decision, lufs, trim_prefix);
        let vad_cut = match &trim {
            Trim::Vad(model) => {
                vad_trim_chain(input, input, model, chain.as_deref(), ffmpeg, opts)?
            }
            Trim::Off | Trim::Threshold(_) => None,
        };
        let tail = tail_filters(opts, source_sr, vad_cut);
        apply_norm_decision_then(&mut cmd, &decision, lufs, source_sr, trim_prefix, tail)
    } else {
        // No normalization to hang the filter off, so the trim is the only
        // thing in `-af`. Still no `-ar`: this path never resampled, so there
        // is no source rate to restore.
        //
        // Nothing is normalized, so the model hears the file as it is, or as
        // the high and low pass leave it.
        let vad_cut = match &trim {
            Trim::Vad(model) => vad_trim_chain(
                input,
                input,
                model,
                filters.as_ref().and(mono.as_deref()),
                ffmpeg,
                opts,
            )?,
            Trim::Off | Trim::Threshold(_) => None,
        };
        // Only the limiter has to know the source rate here, so only it pays
        // for the probe, and not when the output rate is fixed anyway.
        let rate_is_fixed =
            opts.output_format == OutputFormat::Opus || opts.output_sample_rate.hz().is_some();
        let source_sr = if opts.limiter_dbtp.is_some() && !rate_is_fixed {
            probe_input(input, ffmpeg).0.unwrap_or(44100)
        } else {
            44100
        };
        let tail = tail_filters(opts, source_sr, vad_cut);
        if let Some(chain) = join_filters(prefix_owned.clone(), tail) {
            cmd.args(["-af", &chain]);
        }
        NormResult::Off
    };

    add_format_args(&mut cmd, opts);
    // The source rate is only probed when normalization needed it; on a failed
    // OGG Constant encode it is probed here, to tell a libvorbis limit apart
    // from any other failure (a failure path, so the process costs nothing on
    // a run that works).
    let stderr = run_encode(&mut cmd, &output, opts).map_err(|e| {
        let ogg_constant =
            opts.output_format == OutputFormat::Ogg && opts.ogg_mode == OggMode::Constant;
        let needs_probe = ogg_constant && opts.output_sample_rate.hz().is_none();
        let sr = needs_probe.then(|| probe_input(input, ffmpeg).0).flatten();
        ogg_constant_refusal(opts, sr).unwrap_or(e)
    })?;
    verify_encode(input, input, &cmd, &output, opts, ffmpeg);

    Ok(with_reported_mode(norm_result, &stderr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OutputSampleRate;

    fn stats() -> LoudnormStats {
        LoudnormStats {
            input_i: "-23.5".to_string(),
            input_tp: "-6.0".to_string(),
            input_lra: "5.0".to_string(),
            input_thresh: "-33.5".to_string(),
            target_offset: "0.5".to_string(),
            target_tp: LOUDNORM_TP,
            secs: Some(5.0),
        }
    }

    // -----------------------------------------------------------------------
    // decide_normalization: boundary-duration table.
    //
    // This pins down the exact behavior introduced by the "Changed padding
    // logic" refactor (commit 8122883): the 1.0s threshold no longer exists
    // (short files always try padded loudnorm first, never jump straight to
    // peak normalization), and the 3.0s threshold gates whether the standard
    // (unpadded) pass is even attempted.
    // -----------------------------------------------------------------------

    #[test]
    fn short_file_with_valid_padded_stats_uses_padded_at_0_9s() {
        let decision = decide_normalization(0.9, None, Some(&stats()), None, -3.0);
        assert_eq!(decision, NormDecision::Padded(stats()));
    }

    #[test]
    fn short_file_with_valid_padded_stats_uses_padded_at_1_0s() {
        // Proves the old 1.0s threshold has no effect anymore: at exactly
        // 1.0s (which used to be the padding/peak boundary) the result is
        // still Padded, purely because padded_stats succeeded.
        let decision = decide_normalization(1.0, None, Some(&stats()), None, -3.0);
        assert_eq!(decision, NormDecision::Padded(stats()));
    }

    #[test]
    fn short_file_with_valid_padded_stats_uses_padded_at_2_9s() {
        let decision = decide_normalization(2.9, None, Some(&stats()), None, -3.0);
        assert_eq!(decision, NormDecision::Padded(stats()));
    }

    #[test]
    fn file_at_3_0s_with_valid_standard_stats_uses_standard() {
        // Boundary is inclusive: duration >= 3.0 attempts standard.
        let decision = decide_normalization(3.0, Some(&stats()), None, None, -3.0);
        assert_eq!(decision, NormDecision::Standard(stats()));
    }

    #[test]
    fn file_at_3_1s_with_valid_standard_stats_uses_standard() {
        let decision = decide_normalization(3.1, Some(&stats()), None, None, -3.0);
        assert_eq!(decision, NormDecision::Standard(stats()));
    }

    #[test]
    fn file_at_3_1s_falls_back_to_padded_when_standard_measurement_failed() {
        let decision = decide_normalization(3.1, None, Some(&stats()), None, -3.0);
        assert_eq!(decision, NormDecision::Padded(stats()));
    }

    #[test]
    fn falls_back_to_peak_when_both_standard_and_padded_fail() {
        let decision = decide_normalization(5.0, None, None, Some(-6.0), -3.0);
        assert_eq!(decision, NormDecision::Peak { gain_db: 3.0 });
    }

    #[test]
    fn peak_gain_exceeding_40db_cap_is_skipped() {
        // target=-3.0, peak=-50.0 => gain_db = 47.0 > 40.0 cap.
        let decision = decide_normalization(5.0, None, None, Some(-50.0), -3.0);
        assert_eq!(decision, NormDecision::Skipped);
    }

    #[test]
    fn missing_peak_measurement_is_skipped() {
        let decision = decide_normalization(5.0, None, None, None, -3.0);
        assert_eq!(decision, NormDecision::Skipped);
    }

    #[test]
    fn extremely_short_file_still_prefers_padded_over_peak_when_padded_succeeds() {
        // The exact case that changed in the refactor: pre-refactor code
        // never attempted padded loudnorm below 1.0s. Post-refactor, padded
        // is tried unconditionally for any duration < 3.0s.
        let decision = decide_normalization(0.1, None, Some(&stats()), Some(-1.0), -3.0);
        assert_eq!(decision, NormDecision::Padded(stats()));
    }

    // -----------------------------------------------------------------------
    // apply_norm_decision: Peak/Skipped build the expected -af filter args
    // (Standard/Padded delegate filter-building to loudnorm_pass2_filter,
    // covered separately in ffmpeg.rs).
    // -----------------------------------------------------------------------

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// Format args at a bitrate (OGG in Constant mode).
    fn format_args_of(format: OutputFormat, kbps: u32) -> Vec<String> {
        let mut cmd = Command::new("ffmpeg");
        add_format_args(&mut cmd, &bitrate_opts(format, kbps));
        args_of(&cmd)
    }

    fn bitrate_opts(format: OutputFormat, kbps: u32) -> ProcessingOptions {
        ProcessingOptions {
            output_format: format,
            bitrate_kbps: kbps,
            ogg_mode: OggMode::Constant,
            ..Default::default()
        }
    }

    fn ogg_vbr_args_of(quality: u8) -> Vec<String> {
        let mut cmd = Command::new("ffmpeg");
        add_format_args(
            &mut cmd,
            &ProcessingOptions {
                output_format: OutputFormat::Ogg,
                ogg_mode: OggMode::Variable,
                ogg_quality: quality,
                ..Default::default()
            },
        );
        args_of(&cmd)
    }

    fn has_pair(args: &[String], key: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == key && w[1] == value)
    }

    #[test]
    fn metadata_is_stripped_on_request_and_always_for_opus() {
        for &format in OutputFormat::all() {
            for strip_metadata in [false, true] {
                let mut cmd = Command::new("ffmpeg");
                add_format_args(
                    &mut cmd,
                    &ProcessingOptions {
                        output_format: format,
                        strip_metadata,
                        ..Default::default()
                    },
                );
                let a = args_of(&cmd);
                let expected = usize::from(strip_metadata || format == OutputFormat::Opus);
                for flag in ["-map_metadata", "-map_chapters", "-fflags", "-flags:a"] {
                    let count = a.iter().filter(|x| *x == flag).count();
                    assert_eq!(count, expected, "{format:?} {flag}: {a:?}");
                }
            }
        }
    }

    #[test]
    fn opus_at_a_low_bitrate_uses_voip_long_frames_mono_and_48khz() {
        let a = format_args_of(OutputFormat::Opus, 16);
        assert!(has_pair(&a, "-c:a", "libopus"), "{a:?}");
        assert!(has_pair(&a, "-b:a", "16k"), "{a:?}");
        assert!(has_pair(&a, "-vbr", "on"), "{a:?}");
        assert!(has_pair(&a, "-compression_level", "10"), "{a:?}");
        assert!(
            has_pair(&a, "-application", OPUS_LOW_RATE_APPLICATION),
            "{a:?}"
        );
        assert!(has_pair(&a, "-frame_duration", "60"), "{a:?}");
        assert!(has_pair(&a, "-ac", "1"), "{a:?}");
        assert!(has_pair(&a, "-ar", "48000"), "{a:?}");
        assert!(has_pair(&a, "-map_metadata", "-1"), "{a:?}");
        assert!(has_pair(&a, "-fflags", "+bitexact"), "{a:?}");
    }

    #[test]
    fn opus_at_a_high_bitrate_uses_audio_and_default_frames() {
        let a = format_args_of(OutputFormat::Opus, 128);
        assert!(has_pair(&a, "-b:a", "128k"), "{a:?}");
        assert!(has_pair(&a, "-application", "audio"), "{a:?}");
        assert!(!a.contains(&"-frame_duration".to_string()), "{a:?}");
        // The sample rate is forced at every bitrate: libopus rejects 44.1 kHz.
        assert!(has_pair(&a, "-ar", "48000"), "{a:?}");
    }

    #[test]
    fn opus_forces_the_sample_rate_after_the_one_the_pipeline_appended() {
        // The last `-ar` wins in FFmpeg, so ours must come after the source rate.
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-ar", "44100"]);
        add_format_args(&mut cmd, &bitrate_opts(OutputFormat::Opus, 24));
        let a = args_of(&cmd);
        let last_ar = a.iter().rposition(|x| x == "-ar").unwrap();
        assert_eq!(a[last_ar + 1], "48000", "{a:?}");
    }

    #[test]
    fn a_forced_sample_rate_comes_last_and_never_reaches_opus() {
        for &format in OutputFormat::all() {
            for &rate in OutputSampleRate::all() {
                let mut cmd = Command::new("ffmpeg");
                cmd.args(["-ar", "22050"]);
                add_format_args(
                    &mut cmd,
                    &ProcessingOptions {
                        output_format: format,
                        output_sample_rate: rate,
                        ..Default::default()
                    },
                );
                let a = args_of(&cmd);
                let last_ar = a.iter().rposition(|x| x == "-ar").unwrap();
                let expected = match format {
                    OutputFormat::Opus => 48_000,
                    _ => rate.hz().unwrap_or(22_050),
                };
                assert_eq!(a[last_ar + 1], expected.to_string(), "{format:?} {rate:?}");
            }
        }
    }

    #[test]
    fn mp3_format_args_are_a_plain_bitrate() {
        assert_eq!(
            format_args_of(OutputFormat::Mp3, 64),
            ["-c:a", "libmp3lame", "-b:a", "64k"]
        );
    }

    #[test]
    fn ogg_pins_average_min_and_max_rate_to_the_selected_bitrate() {
        for &kbps in OutputFormat::Ogg.bitrate_options() {
            let rate = format!("{kbps}k");
            assert_eq!(
                format_args_of(OutputFormat::Ogg, kbps),
                [
                    "-c:a",
                    "libvorbis",
                    "-b:a",
                    &rate,
                    "-minrate",
                    &rate,
                    "-maxrate",
                    &rate
                ],
                "{kbps}"
            );
        }
    }

    #[test]
    fn every_ogg_constant_option_is_within_the_libvorbis_limit_from_32_to_48_khz() {
        for sr in [32_000, 44_100, 48_000] {
            assert_eq!(ogg_constant_max_kbps(sr), None, "{sr}");
        }
        // Below that the top options are refused (measured).
        assert_eq!(ogg_constant_max_kbps(16_000), Some(100));
        assert_eq!(ogg_constant_max_kbps(22_050), Some(90));
        assert_eq!(ogg_constant_max_kbps(8_000), Some(36));
    }

    #[test]
    fn ogg_constant_refusal_names_only_a_bitrate_over_the_limit() {
        let mut opts = ProcessingOptions {
            output_format: OutputFormat::Ogg,
            ogg_mode: OggMode::Constant,
            bitrate_kbps: 128,
            ..Default::default()
        };
        assert!(ogg_constant_refusal(&opts, Some(16_000)).is_some());
        assert!(ogg_constant_refusal(&opts, Some(48_000)).is_none());
        // No rate management at all above 50 kHz, at any bitrate.
        opts.bitrate_kbps = 36;
        assert!(ogg_constant_refusal(&opts, Some(96_000)).is_some());
        assert!(ogg_constant_refusal(&opts, Some(50_000)).is_none());
        opts.bitrate_kbps = 128;
        assert!(ogg_constant_refusal(&opts, None).is_none());
        opts.bitrate_kbps = 64;
        assert!(ogg_constant_refusal(&opts, Some(16_000)).is_none());
        opts.ogg_mode = OggMode::Variable;
        opts.bitrate_kbps = 128;
        assert!(ogg_constant_refusal(&opts, Some(16_000)).is_none());
        // A forced rate is the one the encoder runs at, whatever the source has.
        opts.ogg_mode = OggMode::Constant;
        opts.output_sample_rate = OutputSampleRate::Hz48000;
        assert!(ogg_constant_refusal(&opts, Some(16_000)).is_none());
        assert!(ogg_constant_refusal(&opts, Some(96_000)).is_none());
    }

    #[test]
    fn ogg_constant_never_uses_a_quality_scale() {
        for &kbps in OutputFormat::Ogg.bitrate_options() {
            let a = format_args_of(OutputFormat::Ogg, kbps);
            assert!(!a.iter().any(|x| x == "-q:a"), "{kbps}: {a:?}");
        }
    }

    #[test]
    fn ogg_variable_is_a_bare_non_negative_quality() {
        // A negative `-q:a` is ignored by FFmpeg, so libvorbis falls back to
        // quality 3 -- the bug that once made the "36 kbps" file the larger one.
        for &q in OggMode::quality_options() {
            assert_eq!(
                ogg_vbr_args_of(q),
                ["-c:a", "libvorbis", "-q:a", &q.to_string()],
                "q{q}"
            );
        }
    }

    #[test]
    fn ogg_bitrate_range_brackets_the_measured_values() {
        assert_eq!(
            ogg_bitrate_range_line(48.2, 48.9, 12),
            "OGG Variable bitrate: 48-49 kbps (12 files)"
        );
        assert_eq!(
            ogg_bitrate_range_line(41.0, 41.0, 1),
            "OGG Variable bitrate: 41 kbps (1 file)"
        );
    }

    #[test]
    fn ogg_duration_rejects_what_is_not_ogg_vorbis() {
        assert_eq!(ogg_vorbis_audio(b""), None);
        assert_eq!(ogg_vorbis_audio(b"RIFF....WAVEfmt "), None);
    }

    #[test]
    fn apply_peak_decision_adds_volume_filter_with_prefix() {
        let mut cmd = Command::new("ffmpeg");
        let result = apply_norm_decision(
            &mut cmd,
            &NormDecision::Peak { gain_db: 2.5 },
            -16.0,
            44100,
            Some("highpass=f=70"),
        );
        assert_eq!(result, NormResult::Peak { gain_db: 2.5 });
        let args = args_of(&cmd);
        assert_eq!(
            args,
            vec!["-af", "highpass=f=70,volume=2.5000dB", "-ar", "44100"]
        );
    }

    #[test]
    fn apply_peak_decision_adds_volume_filter_without_prefix() {
        let mut cmd = Command::new("ffmpeg");
        apply_norm_decision(
            &mut cmd,
            &NormDecision::Peak { gain_db: -1.0 },
            -16.0,
            44100,
            None,
        );
        assert_eq!(
            args_of(&cmd),
            vec!["-af", "volume=-1.0000dB", "-ar", "44100"]
        );
    }

    #[test]
    fn apply_peak_decision_restores_source_sample_rate_even_when_it_differs_from_44100() {
        // Regression test: the Rust-DSP (Automixer) pipeline measures and
        // encodes at 48 kHz whenever nnnoiseless or DeepFilterNet3 is on, so
        // `apply_norm_decision` must
        // restore whatever `source_sr` the *original* input actually had --
        // previously this branch never set `-ar` at all, silently leaving
        // Automixer output stuck at 48kHz whenever normalization fell back
        // to Peak.
        let mut cmd = Command::new("ffmpeg");
        apply_norm_decision(
            &mut cmd,
            &NormDecision::Peak { gain_db: 1.0 },
            -16.0,
            22050,
            None,
        );
        assert_eq!(
            args_of(&cmd),
            vec!["-af", "volume=1.0000dB", "-ar", "22050"]
        );
    }

    #[test]
    fn apply_skipped_decision_keeps_prefix_filters_only() {
        let mut cmd = Command::new("ffmpeg");
        let result = apply_norm_decision(
            &mut cmd,
            &NormDecision::Skipped,
            -16.0,
            44100,
            Some("highpass=f=70"),
        );
        assert_eq!(result, NormResult::Skipped);
        assert_eq!(args_of(&cmd), vec!["-af", "highpass=f=70", "-ar", "44100"]);
    }

    // -----------------------------------------------------------------------
    // Silence trim
    // -----------------------------------------------------------------------

    fn default_chain() -> String {
        trim_silence_chain(SilenceThreshold::Recommended, SilencePad::Tight)
    }

    #[test]
    fn trim_chain_never_uses_stop_periods() {
        // The reason this feature is a reversed pair of head trims rather than
        // the one-filter recipe everybody reaches for. A positive
        // `stop_periods` truncates the take at its first internal pause; a
        // negative one deletes the pauses. Neither is "trim the ends", and
        // both destroy a voice-over line's timing. If this assertion ever
        // starts failing, the chain has been rewritten into one of them.
        for &t in SilenceThreshold::all() {
            for &p in SilencePad::all() {
                let chain = trim_silence_chain(t, p);
                assert!(!chain.contains("stop_periods"), "{t:?}/{p:?}: {chain}");
            }
        }
    }

    #[test]
    fn trim_chain_trims_both_ends_symmetrically() {
        // Two head trims around a reversal, then reversed back: the tail is
        // trimmed by exactly the code path that trims the head, so the two
        // ends cannot drift apart in behaviour.
        let head = trim_head_filter(SilenceThreshold::Recommended, SilencePad::Tight);
        let chain = default_chain();
        assert_eq!(chain.matches(head.as_str()).count(), 2, "{chain}");
        assert_eq!(chain.matches("areverse").count(), 2, "{chain}");
        assert_eq!(chain, format!("{head},areverse,{head},areverse"));
    }

    #[test]
    fn every_threshold_preset_reaches_the_filter() {
        let cases = [
            (SilenceThreshold::Safe, "start_threshold=-60dB"),
            (SilenceThreshold::Recommended, "start_threshold=-45dB"),
            (SilenceThreshold::Hard, "start_threshold=-32dB"),
            (SilenceThreshold::Max, "start_threshold=-21dB"),
        ];
        for (threshold, expected) in cases {
            let filter = trim_head_filter(threshold, SilencePad::Tight);
            assert!(filter.contains(expected), "{threshold:?}: {filter}");
        }
    }

    #[test]
    fn the_threshold_is_compared_with_the_peak_and_not_the_rms() {
        for &t in SilenceThreshold::all() {
            let chain = trim_silence_chain(t, SilencePad::Tight);
            assert_eq!(chain.matches(":detection=peak").count(), 2, "{chain}");
        }
    }

    #[test]
    fn every_pad_preset_lands_on_top_of_the_detection_window() {
        // `start_silence` is the detection window plus whatever the preset
        // asks to keep. Tight is therefore 0.05 and not 0.0: it cancels the
        // window out to an exact cut, rather than biting 50 ms off the onset.
        let cases = [
            (SilencePad::Tight, "start_silence=0.05"),
            (SilencePad::Short, "start_silence=0.30"),
            (SilencePad::Medium, "start_silence=0.55"),
            (SilencePad::Long, "start_silence=1.05"),
        ];
        for (pad, expected) in cases {
            let filter = trim_head_filter(SilenceThreshold::Recommended, pad);
            assert!(filter.contains(expected), "{pad:?}: {filter}");
        }
    }

    #[test]
    fn trim_chain_is_a_single_ffmpeg_argument() {
        // It is handed to ffmpeg as one `-af` value and spliced into
        // comma-joined chains. A newline surviving from the line continuation
        // in the builder would make ffmpeg reject the whole chain.
        for &t in SilenceThreshold::all() {
            for &p in SilencePad::all() {
                let chain = trim_silence_chain(t, p);
                assert!(!chain.chars().any(char::is_whitespace), "{chain}");
            }
        }
    }

    #[test]
    fn an_empty_encode_is_recognized_from_what_ffmpeg_prints() {
        let warned = "[out#0/wav] video:0KiB audio:0KiB\n[out#0/wav] Output file is empty, \
                      nothing was encoded\nsize=0KiB time=N/A bitrate=N/A";
        // FLAC: no warning, only the summary.
        let flac = "[out#0/flac] video:0KiB audio:0KiB\nsize=8KiB time=00:00:00.00 speed=0x";
        let old = "size=0kB time=-577014:32:22.77\nvideo:0kB audio:0kB subtitle:0kB";
        for s in [warned, flac, old] {
            assert!(nothing_encoded(s, true, false), "{s}");
        }
        // Without the trim a zero end time can be a real file of a few
        // milliseconds; the warning cannot.
        assert!(nothing_encoded(warned, false, false));
        assert!(!nothing_encoded(flac, false, false));

        // 50 ms of Vorbis rounds down to 0 KiB and is still audio.
        let short = "video:0KiB audio:0KiB\nsize=4KiB time=00:00:00.05 bitrate=585";
        assert!(!nothing_encoded(short, true, false));
        // Progress starts at zero; only the last line counts.
        let long =
            "size=0KiB time=00:00:00.00\rvideo:0KiB audio:94KiB\nsize=94KiB time=00:00:10.00";
        assert!(!nothing_encoded(long, true, false));
        assert!(!nothing_encoded("", true, false));
    }

    #[test]
    fn a_file_of_nothing_but_added_silence_counts_as_empty() {
        let silence_only = "size=      22KiB time=00:00:00.25 bitrate= 708.1kbits/s";
        let with_take = "[astats@take @ 0001] Overall\n\
                         [astats@take @ 0001] Number of samples: 88200\n\
                         size=     194KiB time=00:00:02.25 bitrate= 708.1kbits/s";
        for level_trimmed in [false, true] {
            assert!(nothing_encoded(silence_only, level_trimmed, true));
            assert!(!nothing_encoded(with_take, level_trimmed, true));
        }
    }

    #[test]
    fn the_tail_runs_limiter_then_cut_then_silence() {
        let none = ProcessingOptions::default();
        assert_eq!(tail_filters(&none, 48_000, None), None);
        let opts = ProcessingOptions {
            limiter_dbtp: Some(-0.7),
            added_silence: Some(crate::types::AddedSilence::Ms50),
            ..Default::default()
        };
        let tail = tail_filters(&opts, 44_100, Some("CUT".to_owned())).unwrap();
        assert!(!tail.contains(char::is_whitespace), "{tail}");
        assert!(tail.starts_with("aresample=44100,aresample=192000,"));
        let at = |s: &str| tail.find(s).unwrap_or_else(|| panic!("no {s} in {tail}"));
        assert!(at("alimiter=limit=-0.7dB:") < at("CUT") && at("CUT") < at("adelay"));
    }

    #[test]
    fn the_limiter_runs_at_the_rate_that_is_written() {
        let mut opts = ProcessingOptions {
            limiter_dbtp: Some(-0.0),
            output_sample_rate: OutputSampleRate::Hz32000,
            ..Default::default()
        };
        let filter = limiter_filter(&opts, output_rate(&opts, 44_100)).unwrap();
        assert!(filter.ends_with(",aresample=32000"), "{filter}");
        assert!(filter.contains("limit=0.0dB"), "{filter}");
        opts.output_format = OutputFormat::Opus;
        assert_eq!(output_rate(&opts, 44_100), 48_000);
    }

    #[test]
    fn only_a_short_file_trades_loudnorm_for_a_plain_gain() {
        let with_secs = |secs| LoudnormStats { secs, ..stats() };
        let gain = NormDecision::Gain { gain_db: 7.5 };
        let decide = |d| leave_peaks_to_limiter(d, -16.0);
        // Padded: the length is that of the padding, and says nothing.
        assert_eq!(decide(NormDecision::Padded(with_secs(Some(5.0)))), gain);
        assert_eq!(decide(NormDecision::Standard(with_secs(Some(2.4)))), gain);
        for secs in [None, Some(3.5)] {
            let long = || NormDecision::Standard(with_secs(secs));
            assert_eq!(decide(long()), long());
        }
        assert_eq!(decide(NormDecision::Skipped), NormDecision::Skipped);
    }

    #[test]
    fn added_silence_is_absent_when_off_and_a_single_argument_when_on() {
        assert_eq!(added_silence_filter(&ProcessingOptions::default()), None);
        for &silence in crate::types::AddedSilence::all() {
            let filter = added_silence_filter(&ProcessingOptions {
                added_silence: Some(silence),
                ..Default::default()
            })
            .unwrap();
            assert!(!filter.contains(char::is_whitespace), "{filter}");
            let ms = silence.ms();
            assert!(
                filter.ends_with(&format!("adelay={ms}:all=1,apad=pad_dur={ms}ms")),
                "{filter}"
            );
        }
    }

    #[test]
    fn trim_chain_is_absent_entirely_when_the_option_is_off() {
        // Off has to mean "not in the command line at all", not "a no-op
        // filter": the default configuration must produce exactly the ffmpeg
        // invocation it produced before this option existed.
        let opts = ProcessingOptions::default();
        assert!(!opts.trim_silence);
        assert_eq!(trim_chain_for(&opts), None);
    }

    #[test]
    fn trim_chain_is_built_from_the_options_when_the_option_is_on() {
        let opts = ProcessingOptions {
            trim_silence: true,
            trim_silence_threshold: SilenceThreshold::Hard,
            trim_silence_pad: SilencePad::Medium,
            ..Default::default()
        };
        assert_eq!(
            trim_chain_for(&opts).as_deref(),
            Some(trim_silence_chain(SilenceThreshold::Hard, SilencePad::Medium).as_str())
        );
    }

    #[test]
    fn the_automixer_chain_puts_the_trim_behind_the_whole_clean_up() {
        // The point of the whole arrangement: with Clean up on, the threshold
        // judges the signal *after* dereverb, the expander and the gate have
        // taken the noise out. Composed here the way `process_with_rust_dsp`
        // composes it, so this fails if that order is ever flipped.
        let opts = ProcessingOptions {
            trim_silence: true,
            ..Default::default()
        };
        let trim = trim_chain_for(&opts).unwrap();
        let chain = format!("{},{}", post_deesser_filters(&opts), trim);

        let post_at = chain.find(&post_deesser_filters(&opts)).unwrap();
        let trim_at = chain.find(&trim).unwrap();
        assert!(post_at < trim_at, "the trim must come last: {chain}");
        assert!(chain.ends_with(&trim));
    }

    #[test]
    fn trim_reaches_the_encode_in_front_of_the_normalization_filter() {
        // The trim travels as the `prefix` that pass 1 and pass 2 both take,
        // so the signal that was measured is the signal that gets normalized.
        // Whatever else is in the prefix, loudnorm goes after all of it.
        let chain = default_chain();
        let mut cmd = Command::new("ffmpeg");
        apply_norm_decision(
            &mut cmd,
            &NormDecision::Peak { gain_db: 2.0 },
            -16.0,
            44100,
            Some(&chain),
        );
        assert_eq!(
            args_of(&cmd),
            vec![
                "-af".to_string(),
                format!("{chain},volume=2.0000dB"),
                "-ar".to_string(),
                "44100".to_string(),
            ]
        );
    }

    #[test]
    fn the_fixed_eq_is_the_three_wide_filters_ahead_of_the_compressor() {
        assert_eq!(
            post_deesser_filters(&ProcessingOptions::default()),
            "pan=mono|c0=c0,\
             highpass=f=40:poles=2:width_type=q:width=1.0,highpass=f=40:poles=1,\
             equalizer=f=310:width_type=q:width=0.339:g=-2.5,\
             equalizer=f=2970:width_type=q:width=0.271:g=1.7,\
             acompressor=threshold=0.251:ratio=4:attack=5:release=80:makeup=1.585"
        );
    }

    #[test]
    fn a_set_high_pass_replaces_the_fixed_one_and_the_low_pass_follows_the_compressor() {
        let opts = ProcessingOptions {
            high_pass_hz: Some(20.0),
            low_pass_hz: Some(16_500.0),
            ..Default::default()
        };
        let chain = post_deesser_filters(&opts);
        assert!(!chain.contains("f=40"), "{chain}");
        assert_eq!(chain.matches("highpass=f=20:").count(), 2, "{chain}");
        assert!(chain.starts_with("pan=mono|c0=c0,highpass"), "{chain}");
        assert!(
            chain.ends_with("makeup=1.585,lowpass=f=16500:poles=2:width_type=q:width=0.707:r=f64"),
            "{chain}"
        );
        assert!(!chain.chars().any(char::is_whitespace), "{chain}");
    }

    #[test]
    fn the_filters_are_absent_entirely_when_they_are_off() {
        let opts = ProcessingOptions::default();
        assert_eq!(high_pass_filter(&opts), None);
        assert_eq!(low_pass_filter(&opts), None);
    }

    #[test]
    fn the_verification_reads_the_chain_back_from_the_encode() {
        let mut cmd = Command::new("ffmpeg");
        assert_eq!(filter_arg(&cmd), None);
        cmd.args(["-i", "in.wav", "-af", "a,b", "-ar", "44100"]);
        assert_eq!(filter_arg(&cmd).as_deref(), Some("a,b"));
    }

    #[test]
    fn the_vad_cut_goes_behind_the_normalization_and_in_front_of_nothing() {
        // Silero VAD is cut from the *normalized* take: `-af` is the clean-up
        // chain, then the normalization, then the cut -- never the other way.
        let chain = default_chain();
        let cut = "asetpts=PTS-STARTPTS,atrim=start=1.000,asetpts=PTS-STARTPTS".to_string();
        let mut cmd = Command::new("ffmpeg");
        apply_norm_decision_then(
            &mut cmd,
            &NormDecision::Peak { gain_db: 2.0 },
            -16.0,
            44100,
            Some(&chain),
            Some(cut.clone()),
        );
        assert_eq!(
            args_of(&cmd),
            vec![
                "-af".to_string(),
                format!("{chain},volume=2.0000dB,{cut}"),
                "-ar".to_string(),
                "44100".to_string(),
            ]
        );
    }

    #[test]
    fn the_filter_the_vad_hears_is_the_filter_the_encode_applies() {
        // The detection pass and the encode must share one string, or the cut
        // is made on a different timeline from the one it was found on.
        let chain = default_chain();
        let decision = NormDecision::Peak { gain_db: -3.5 };
        let heard = norm_filter(&decision, -16.0, Some(&chain)).unwrap();

        let mut cmd = Command::new("ffmpeg");
        apply_norm_decision_then(&mut cmd, &decision, -16.0, 44100, Some(&chain), None);
        assert_eq!(args_of(&cmd)[1], heard);
        assert!(
            !heard.contains("atrim") && !heard.contains("afade"),
            "the model hears the take before the cut: {heard}"
        );
    }

    #[test]
    fn a_skipped_normalization_leaves_the_vad_with_the_prefix_alone() {
        assert_eq!(norm_filter(&NormDecision::Skipped, -16.0, None), None);
        assert_eq!(
            norm_filter(&NormDecision::Skipped, -16.0, Some("a,b")).as_deref(),
            Some("a,b")
        );
    }

    #[test]
    fn join_filters_joins_what_is_there() {
        assert_eq!(join_filters(None, None), None);
        assert_eq!(join_filters(Some("a".into()), None).as_deref(), Some("a"));
        assert_eq!(join_filters(None, Some("b".into())).as_deref(), Some("b"));
        assert_eq!(
            join_filters(Some("a".into()), Some("b".into())).as_deref(),
            Some("a,b")
        );
    }

    // -----------------------------------------------------------------------
    // output_path_for
    // -----------------------------------------------------------------------

    fn writing(output_format: OutputFormat) -> ProcessingOptions {
        ProcessingOptions {
            output_format,
            ..Default::default()
        }
    }

    #[test]
    fn ogg_as_wav_changes_the_name_and_pins_the_muxer_for_ogg_only() {
        for &format in OutputFormat::all() {
            let opts = ProcessingOptions {
                ogg_as_wav: true,
                ..writing(format)
            };
            let ogg = format == OutputFormat::Ogg;
            let out = output_path_for(
                Path::new("/in/line1.wav"),
                Path::new("/in"),
                Path::new("/out"),
                &opts,
            )
            .unwrap();
            let extension = if ogg { "WAV" } else { format.extension() };
            assert_eq!(out, Path::new("/out/line1").with_extension(extension));

            let mut cmd = Command::new("ffmpeg");
            add_format_args(&mut cmd, &opts);
            let pinned = args_of(&cmd).windows(2).any(|w| w == ["-f", "ogg"]);
            assert_eq!(pinned, ogg, "{format:?}");
        }
    }

    #[test]
    fn a_faulty_ogg_file_is_corrected_on_disk_or_refused() {
        use crate::ogg::tests::{file, MODES};

        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("line1.vocan-partial.ogg");
        let (tx, rx) = std::sync::mpsc::channel();
        let opts = ProcessingOptions {
            log: Some(tx),
            ..writing(OutputFormat::Ogg)
        };
        let run = |bytes: &[u8]| {
            std::fs::write(&partial, bytes).unwrap();
            let result = check_ogg_timestamps(&partial, Path::new("line1.ogg"), &opts);
            let log: Vec<String> = rx
                .try_iter()
                .filter_map(|m| match m {
                    AppMsg::Log(line) => Some(line),
                    _ => None,
                })
                .collect();
            (result, std::fs::read(&partial).unwrap(), log)
        };

        let good = file([2048, 3200, 4000], MODES);
        let (result, on_disk, log) = run(&good);
        assert!(result.is_ok() && on_disk == good && log.is_empty());

        let (result, on_disk, log) = run(&file([936, 2088, 2888], MODES));
        assert!(result.is_ok() && on_disk == good);
        assert!(log[0].starts_with("line1.ogg: ") && log[0].contains("1112"));

        assert!(run(&file([2048, 6499, 7000], MODES)).0.is_err());

        let (result, _, log) = run(b"something else");
        assert!(result.is_ok() && log[0].contains("[WARNING]"));
    }

    #[test]
    fn only_the_formats_that_store_timestamps_end_with_the_restamp() {
        for &format in OutputFormat::all() {
            let opts = ProcessingOptions {
                added_silence: Some(crate::types::AddedSilence::Ms50),
                ..writing(format)
            };
            let tail = tail_filters(&opts, 48_000, None).unwrap();
            assert_eq!(
                tail.ends_with(RESTAMP_FILTER),
                matches!(format, OutputFormat::Ogg | OutputFormat::Opus),
                "{format:?}: {tail}"
            );
        }
    }

    #[test]
    fn output_path_for_mirrors_the_input_tree_and_rewrites_the_extension() {
        let out = output_path_for(
            Path::new("/in/voice/line1.mp3"),
            Path::new("/in"),
            Path::new("/out"),
            &writing(OutputFormat::Flac),
        )
        .unwrap();
        assert_eq!(out, Path::new("/out/voice/line1.flac"));
    }

    #[test]
    fn output_path_for_maps_different_source_extensions_onto_one_output() {
        // The collision the batch scanner has to catch: because every format
        // rewrites the extension, two sources that differ only in theirs land
        // on the same path -- and the batch processes files in parallel, so
        // both would be written at once.
        let a = output_path_for(
            Path::new("/in/line1.wav"),
            Path::new("/in"),
            Path::new("/out"),
            &writing(OutputFormat::AdpcmWav),
        )
        .unwrap();
        let b = output_path_for(
            Path::new("/in/line1.mp3"),
            Path::new("/in"),
            Path::new("/out"),
            &writing(OutputFormat::AdpcmWav),
        )
        .unwrap();
        assert_eq!(a, b, "this is the collision, and it must be detectable");
    }

    #[test]
    fn partial_path_keeps_the_extension_ffmpeg_selects_its_muxer_from() {
        assert_eq!(
            partial_path(Path::new("/out/voice/line1.wav")),
            Path::new("/out/voice/line1.vocan-partial.wav")
        );
        assert_eq!(
            partial_path(Path::new("/out/line1.flac")),
            Path::new("/out/line1.vocan-partial.flac")
        );
    }

    #[test]
    fn partial_path_stays_in_the_destination_directory() {
        // The commit is a rename, which is only atomic within one filesystem
        // directory -- so the scratch file must be a sibling of the target.
        let out = Path::new("/out/voice/line1.wav");
        assert_eq!(partial_path(out).parent(), out.parent());
    }

    #[test]
    fn output_path_for_errors_when_the_input_is_outside_the_base() {
        assert!(output_path_for(
            Path::new("/elsewhere/line1.wav"),
            Path::new("/in"),
            Path::new("/out"),
            &writing(OutputFormat::AdpcmWav),
        )
        .is_err());
    }

    #[test]
    fn apply_skipped_decision_without_prefix_still_restores_sample_rate() {
        // Regression test: previously this branch added no args at all,
        // which meant the Automixer pipeline's Skipped fallback (e.g. a
        // fully silent file) left the output at the DSP stage's 48 kHz
        // (with nnnoiseless or DeepFilterNet3 on) instead of the source rate.
        let mut cmd = Command::new("ffmpeg");
        apply_norm_decision(&mut cmd, &NormDecision::Skipped, -16.0, 48000, None);
        assert_eq!(args_of(&cmd), vec!["-ar", "48000"]);
    }
}
