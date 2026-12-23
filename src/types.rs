use serde::Deserialize;
use std::sync::mpsc::Sender;

// ---------------------------------------------------------------------------
// Expander Reduction Profile
// ---------------------------------------------------------------------------

/// Preset reduction depth for the downward expander.
///
/// Each variant maps to a fixed maximum attenuation in dB. There is no
/// free-form numeric input — the expander is bounded, never a true gate to -inf.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ReductionProfile {
    /// -8.0 dB — gentle, barely audible.
    Safe,
    /// -12.0 dB — balanced default.
    #[default]
    Recommended,
    /// -18.0 dB — aggressive but still bounded.
    Hard,
    /// -32.0 dB — outlier; can start sounding like a hard gate in practice.
    Max,
}

impl ReductionProfile {
    /// Returns the maximum attenuation in dB for this profile.
    pub fn db(self) -> f32 {
        match self {
            Self::Safe => -8.0,
            Self::Recommended => -12.0,
            Self::Hard => -18.0,
            Self::Max => -32.0,
        }
    }

    /// Human-readable label for the UI dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Self::Safe => "Safe (-8.0 dB)",
            Self::Recommended => "Recommended (-12.0 dB)",
            Self::Hard => "Hard (-18.0 dB)",
            Self::Max => "MAX (-32.0 dB)",
        }
    }

    /// All variants in dropdown order.
    pub fn all() -> &'static [ReductionProfile] {
        &[Self::Safe, Self::Recommended, Self::Hard, Self::Max]
    }
}

// ---------------------------------------------------------------------------
// Silence Trim Presets
// ---------------------------------------------------------------------------

/// What counts as silence when trimming the ends of a take.
///
/// There is no free-form dB entry here, for the same reason the expander has
/// none: the number is only meaningful relative to a given recording's own
/// noise floor, which nobody can read off a waveform by eye. Set it too low and
/// the trim silently does nothing; too high and it eats the first word. Four
/// presets, ordered by how much they risk, is a question a user can answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SilenceThreshold {
    /// -60.0 dB — only silence close to digital zero. On a real room
    /// recording this often trims nothing at all, which is the safe way to be
    /// wrong.
    Safe,
    /// -45.0 dB — balanced default, right for clean studio material.
    #[default]
    Recommended,
    /// -32.0 dB — copes with an untreated room; can eat a quiet breath.
    Hard,
    /// -21.0 dB — outlier; cuts quiet consonants and the tails of words.
    Max,
}

impl SilenceThreshold {
    /// Returns the threshold in dB below which audio is treated as silence. It
    /// is compared with the peak level, not the RMS (see
    /// `crate::processing::trim_silence_chain`).
    pub fn db(self) -> f32 {
        match self {
            Self::Safe => -60.0,
            Self::Recommended => -45.0,
            Self::Hard => -32.0,
            Self::Max => -21.0,
        }
    }

    /// Human-readable label for the UI dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Self::Safe => "Safe (-60 dB)",
            Self::Recommended => "Recommended (-45 dB)",
            Self::Hard => "Hard (-32 dB)",
            Self::Max => "MAX (-21 dB)",
        }
    }

    /// All variants in dropdown order.
    pub fn all() -> &'static [SilenceThreshold] {
        &[Self::Safe, Self::Recommended, Self::Hard, Self::Max]
    }
}

/// How much of the original silence to leave at each end of a trimmed take.
///
/// A ceiling, not a target. The filter keeps *up to* this much of the silence
/// that was already in the file and never manufactures any, so a take carrying
/// 0.3 s of lead-in keeps 0.3 s even on [`Self::Long`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SilencePad {
    /// 0 ms — cut at the first and last sample above the threshold.
    #[default]
    Tight,
    /// 0.25 s.
    Short,
    /// 0.5 s.
    Medium,
    /// 1 s.
    Long,
}

impl SilencePad {
    /// Returns the amount of silence kept at each end, in seconds.
    pub fn secs(self) -> f32 {
        match self {
            Self::Tight => 0.0,
            Self::Short => 0.25,
            Self::Medium => 0.5,
            Self::Long => 1.0,
        }
    }

    /// Human-readable label for the UI dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Self::Tight => "Tight (0 ms)",
            Self::Short => "Short (0.25 s)",
            Self::Medium => "Medium (0.5 s)",
            Self::Long => "Long (1 s)",
        }
    }

    /// All variants in dropdown order.
    pub fn all() -> &'static [SilencePad] {
        &[Self::Tight, Self::Short, Self::Medium, Self::Long]
    }
}

/// Length of a fade at one edge of a take trimmed with Silero VAD.
///
/// The longest one is shorter than the margin kept around the speech
/// ([`crate::vad::MARGIN_SECS`]), so no choice here can fade the voice itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum VadFade {
    Ms100,
    #[default]
    Ms75,
    Ms50,
    Ms25,
    /// Only enough to keep the cut from clicking.
    Ms5,
}

impl VadFade {
    /// Returns the length of the fade, in seconds.
    pub fn secs(self) -> f64 {
        match self {
            Self::Ms100 => 0.100,
            Self::Ms75 => 0.075,
            Self::Ms50 => 0.050,
            Self::Ms25 => 0.025,
            Self::Ms5 => 0.005,
        }
    }

    /// Human-readable label for the UI dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ms100 => "100 ms",
            Self::Ms75 => "75 ms",
            Self::Ms50 => "50 ms",
            Self::Ms25 => "25 ms",
            Self::Ms5 => "5 ms",
        }
    }

    /// All variants in dropdown order.
    pub fn all() -> &'static [VadFade] {
        &[Self::Ms100, Self::Ms75, Self::Ms50, Self::Ms25, Self::Ms5]
    }
}

/// Silence added in front of a finished file and behind it.
///
/// Unlike [`SilencePad`], which only decides how much existing silence a trim
/// leaves, this is new digital silence, always exactly this much at each end.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum AddedSilence {
    #[default]
    Ms150,
    Ms125,
    Ms100,
    Ms50,
}

impl AddedSilence {
    /// Returns the silence added at each end, in milliseconds.
    pub fn ms(self) -> u32 {
        match self {
            Self::Ms150 => 150,
            Self::Ms125 => 125,
            Self::Ms100 => 100,
            Self::Ms50 => 50,
        }
    }

    /// Human-readable label for the UI dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ms150 => "150 ms",
            Self::Ms125 => "125 ms",
            Self::Ms100 => "100 ms",
            Self::Ms50 => "50 ms",
        }
    }

    /// All variants in dropdown order.
    pub fn all() -> &'static [AddedSilence] {
        &[Self::Ms150, Self::Ms125, Self::Ms100, Self::Ms50]
    }
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct LoudnormStats {
    pub input_i: String,
    pub input_tp: String,
    pub input_lra: String,
    pub input_thresh: String,
    pub target_offset: String,
    /// The true-peak target the measurement ran with. Pass 2 has to use the same
    /// one, `target_offset` depends on it.
    #[serde(skip)]
    pub target_tp: f32,
    /// Length of the measured signal, padding included, if FFmpeg reported it.
    #[serde(skip)]
    pub secs: Option<f64>,
}

/// How FFmpeg's `loudnorm` actually normalized a file, as it reports it in the
/// `normalization_type` field of its JSON summary.
///
/// VOCAN asks for `linear=true`, but `loudnorm` only honours that when the
/// measured loudness range already fits the `LRA=1.0` target (and the true peak
/// leaves room). Speech of three seconds or more almost never does, so those
/// files are normalized in **dynamic** mode: a slow gain rider over 3 s windows
/// with a true-peak limiter, which is what lowers their loudness range. Shorter
/// files are normalized with one constant gain and report `linear`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoudnormMode {
    Linear,
    Dynamic,
}

impl LoudnormMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Dynamic => "dynamic",
        }
    }
}

/// Describes the normalization method used for a file -- used for logging.
#[derive(Debug, PartialEq)]
pub enum NormResult {
    /// EBU R128 `loudnorm`, pass-1 measured on the file itself (files >= 3s).
    /// `mode` is what `loudnorm` reported for the encode; `None` when its
    /// summary could not be read.
    Standard { mode: Option<LoudnormMode> },
    /// EBU R128 `loudnorm`, pass-1 measured on a silence-padded copy (files < 3s,
    /// or files >= 3s whose standard pass returned -inf/invalid).
    Padded { mode: Option<LoudnormMode> },
    /// One constant gain to the LUFS target, with the limiter behind it to catch
    /// the peaks. Used for files under 3 s when the limiter is on.
    Gain { gain_db: f32 },
    /// Peak normalization fallback, used only when EBU R128 measurement
    /// (standard or padded) failed to produce a valid loudness value.
    Peak { gain_db: f32 },
    /// Normalization was requested but nothing usable could be measured: the
    /// signal is silent or empty, or peak gain would exceed the 40 dB safety cap.
    Skipped,
    /// Normalization is switched off in the options.
    Off,
}

pub enum AppMsg {
    Log(String),
    Progress(usize, usize),
    Error(String),
    Finished,
    Stopped,
    AnalysisResult(f32),
    /// One file has been through the output verification.
    Verified {
        /// What the check found, ready for the log.
        line: String,
        /// Whether it found a problem, or could not be carried out.
        flagged: bool,
    },
}

// ---------------------------------------------------------------------------
// Output Format
// ---------------------------------------------------------------------------

/// Output container/codec selection.
///
/// `Pcm24Wav` is the default -- 24-bit PCM WAV, the industry-standard bit depth
/// for professional audio.
///
/// `AdpcmWav` produces 4-bit IMA ADPCM WAV files, the smallest practical format
/// for game voice-over, at the cost of lossy 4-bit quantization. The other
/// variants pick a different distribution format.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum OutputFormat {
    /// 4-bit IMA ADPCM WAV -- suggested for video game voice-over.
    AdpcmWav,
    /// 16-bit PCM WAV -- universal compatibility.
    Pcm16Wav,
    /// 24-bit PCM WAV -- industry-standard bit depth for professional audio (default).
    #[default]
    Pcm24Wav,
    /// FLAC -- lossless compression.
    Flac,
    /// MP3 -- lossy, widely compatible.
    Mp3,
    /// OGG Vorbis -- lossy, good quality at low bitrates.
    Ogg,
    /// Opus -- lossy, the smallest files for speech. Always 48 kHz.
    Opus,
}

impl OutputFormat {
    /// Returns the FFmpeg codec name (`-c:a` value) for this format.
    pub fn ffmpeg_codec(&self) -> &'static str {
        match self {
            Self::AdpcmWav => "adpcm_ima_wav",
            Self::Pcm16Wav => "pcm_s16le",
            Self::Pcm24Wav => "pcm_s24le",
            Self::Flac => "flac",
            Self::Mp3 => "libmp3lame",
            Self::Ogg => "libvorbis",
            Self::Opus => "libopus",
        }
    }

    /// Returns the file extension (without leading dot) for this format.
    pub fn extension(&self) -> &'static str {
        match self {
            Self::AdpcmWav | Self::Pcm16Wav | Self::Pcm24Wav => "wav",
            Self::Flac => "flac",
            Self::Mp3 => "mp3",
            Self::Ogg => "ogg",
            Self::Opus => "opus",
        }
    }

    /// Returns `true` if this format is lossy and needs a bitrate argument.
    pub fn needs_bitrate(&self) -> bool {
        matches!(self, Self::Mp3 | Self::Ogg | Self::Opus)
    }

    /// Bitrates (kbps) offered in the UI for this format; empty for formats
    /// without a bitrate setting.
    ///
    /// MP3 starts at 32: 36 is not an MP3 bitrate, and LAME quietly wrote
    /// 32 kbps files for it. OGG stops at 128: libvorbis refuses mono above
    /// 240 kbps even at 44.1/48 kHz, so 256 and 320 never encoded at all.
    /// (Every output is mono, so the mono limits are the ones that apply; below
    /// 32 kHz they are lower still, see `ogg_constant_max_kbps`.)
    pub fn bitrate_options(&self) -> &'static [u32] {
        match self {
            Self::Mp3 => &[32, 48, 64, 128, 256, 320],
            Self::Ogg => &[36, 48, 64, 128],
            Self::Opus => &[16, 20, 24, 32, 48, 64, 96, 128, 256],
            _ => &[],
        }
    }

    /// Bitrate selected when the current one is not offered by this format.
    pub fn default_bitrate(&self) -> u32 {
        match self {
            Self::Opus => 32,
            _ => 128,
        }
    }

    /// `true` when `kbps` is low enough that the result needs a listening check.
    pub fn is_low_bitrate(&self, kbps: u32) -> bool {
        match self {
            Self::Mp3 | Self::Ogg => kbps <= 48,
            Self::Opus => kbps <= 24,
            _ => false,
        }
    }

    /// Human-readable label for the UI dropdown.
    pub fn label(&self) -> &'static str {
        match self {
            Self::AdpcmWav => "4-bit ADPCM WAV (suggested for game VO)",
            Self::Pcm16Wav => "16-bit PCM WAV",
            Self::Pcm24Wav => "24-bit PCM WAV (industry standard)",
            Self::Flac => "FLAC (lossless)",
            Self::Mp3 => "MP3",
            Self::Ogg => "OGG Vorbis",
            Self::Opus => "Opus (smallest files for speech)",
        }
    }

    /// All variants in dropdown order.
    pub fn all() -> &'static [OutputFormat] {
        &[
            Self::AdpcmWav,
            Self::Pcm16Wav,
            Self::Pcm24Wav,
            Self::Flac,
            Self::Mp3,
            Self::Ogg,
            Self::Opus,
        ]
    }
}

/// Sample rate of the written files.
///
/// Opus ignores it: libopus takes neither 44.1 nor 32 kHz, so those files are
/// always 48 kHz. Every other format accepts all of these.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum OutputSampleRate {
    /// Whatever the source file has.
    #[default]
    Source,
    Hz48000,
    Hz44100,
    Hz32000,
}

impl OutputSampleRate {
    /// The forced rate in Hz, or `None` to keep the source's.
    pub fn hz(self) -> Option<u32> {
        match self {
            Self::Source => None,
            Self::Hz48000 => Some(48_000),
            Self::Hz44100 => Some(44_100),
            Self::Hz32000 => Some(32_000),
        }
    }

    /// Human-readable label for the UI dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "Same as source",
            Self::Hz48000 => "48 kHz",
            Self::Hz44100 => "44.1 kHz",
            Self::Hz32000 => "32 kHz",
        }
    }

    /// All variants in dropdown order.
    pub fn all() -> &'static [OutputSampleRate] {
        &[Self::Source, Self::Hz48000, Self::Hz44100, Self::Hz32000]
    }
}

/// How OGG Vorbis spends its bits.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum OggMode {
    /// VBR (`-q:a`): constant quality, the size follows the content. Pauses
    /// cost almost nothing, so this is the best quality per byte for speech.
    #[default]
    Variable,
    /// Hard rate management: every file at exactly the selected bitrate.
    Constant,
}

impl OggMode {
    /// Segmented-control order.
    pub fn all() -> &'static [OggMode] {
        &[Self::Variable, Self::Constant]
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Variable => "Variable",
            Self::Constant => "Constant",
        }
    }

    /// Vorbis quality levels offered in Variable mode. Never negative: FFmpeg
    /// treats a negative `-q:a` as unset and libvorbis falls back to 3.
    pub fn quality_options() -> &'static [u8] {
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
    }

    /// Quality selected by default in Variable mode. A starting point, to be
    /// tuned by ear on real dubbing.
    pub const DEFAULT_QUALITY: u8 = 4;

    /// `true` when `quality` is low enough that the result needs a listening check.
    pub fn is_low_quality(quality: u8) -> bool {
        quality <= 1
    }
}

// ---------------------------------------------------------------------------
// Processing Options
// ---------------------------------------------------------------------------

/// Cutoffs offered for the high-pass filter, in Hz.
pub const HIGH_PASS_HZ: std::ops::RangeInclusive<f32> = 1.0..=80.0;
/// Cutoffs offered for the low-pass filter, in Hz.
pub const LOW_PASS_HZ: std::ops::RangeInclusive<f32> = 16_000.0..=20_000.0;

/// Ceilings offered for the limiter, in dBTP.
pub const LIMITER_DBTP: std::ops::RangeInclusive<f32> = -3.0..=0.0;

/// Bundles all parameters needed by `process_single_file`.
///
/// This replaces the long parameter list and makes it easier to add new
/// options without changing function signatures everywhere.
#[derive(Clone)]
pub struct ProcessingOptions {
    pub target_lufs: Option<f32>,
    pub target_peak_dbfs: f32,
    /// True-peak ceiling of the limiter, from [`LIMITER_DBTP`]; `None` is off.
    /// Independent of `target_lufs`.
    pub limiter_dbtp: Option<f32>,
    pub automixer: bool,
    pub automixer_spectral_gate: bool,
    pub automixer_nn_dereverb: bool,
    pub automixer_dfn3_dereverb: bool,
    pub automixer_dfn3_mix: f32,
    pub automixer_dfn3_postfilter: bool,
    /// Module 5: smart downward expander (noise-floor-based, bounded).
    pub automixer_expander: bool,
    /// 0–100, UI-facing "Safety Margin". Higher = more conservative = larger margin.
    pub automixer_expander_safety_pct: f32,
    /// Preset reduction depth (Safe/Recommended/Hard/Max).
    pub automixer_expander_reduction_profile: ReductionProfile,
    /// Module 2: measures each take and corrects four bands by at most 1.5 dB.
    pub automixer_adaptive_eq: bool,
    /// Trims leading and trailing silence from every file, via FFmpeg's
    /// `silenceremove`.
    ///
    /// Deliberately **not** an automixer module: it is a filter folded into a
    /// chain the pipeline already builds, so it costs no extra process and no
    /// extra pass, and it works with the automixer on or off. See
    /// `crate::processing::trim_silence_chain`.
    pub trim_silence: bool,
    /// What counts as silence for the trim. Ignored when `trim_silence` is off.
    pub trim_silence_threshold: SilenceThreshold,
    /// How much of the original silence the trim leaves at each end. Ignored
    /// when `trim_silence` is off.
    pub trim_silence_pad: SilencePad,
    /// Finds the speech with Silero VAD instead of listening for a level.
    /// Replaces the threshold trim entirely: `trim_silence_threshold` and
    /// `trim_silence_pad` are ignored while this is on. Ignored when
    /// `trim_silence` is off. See `crate::vad`.
    pub trim_silence_vad: bool,
    /// Fade at the start of a take trimmed with Silero VAD. Ignored unless
    /// `trim_silence_vad` is in use; the threshold trim does not fade.
    pub vad_fade_in: VadFade,
    /// Fade at the end, under the same condition.
    pub vad_fade_out: VadFade,
    /// Silence added at both ends of the finished audio; `None` is off.
    /// Independent of `trim_silence`: it goes behind the trim if there is one,
    /// and works the same without it.
    pub added_silence: Option<AddedSilence>,
    /// High-pass cutoff in Hz, from [`HIGH_PASS_HZ`]; `None` is off. With the
    /// automixer on it takes the place of that chain's fixed 40 Hz high pass.
    pub high_pass_hz: Option<f32>,
    /// Low-pass cutoff in Hz, from [`LOW_PASS_HZ`]; `None` is off.
    pub low_pass_hz: Option<f32>,
    pub output_format: OutputFormat,
    /// Sample rate of the written files. Ignored for Opus.
    pub output_sample_rate: OutputSampleRate,
    /// Bitrate in kbps for lossy formats (MP3, OGG, Opus). Ignored for lossless,
    /// and for OGG in [`OggMode::Variable`].
    pub bitrate_kbps: u32,
    /// Variable (quality) or Constant (bitrate) OGG. Ignored for other formats.
    pub ogg_mode: OggMode,
    /// Vorbis `-q:a` level for [`OggMode::Variable`]. Ignored otherwise.
    pub ogg_quality: u8,
    /// Gives OGG files the extension `.WAV`, the way Gothic expects its small
    /// speech files. The content is the same OGG. Ignored for other formats.
    pub ogg_as_wav: bool,
    /// Writes the file without the source's tags and chapters and without
    /// FFmpeg's version. Opus files are always written that way.
    pub strip_metadata: bool,
    /// Decodes every written file and compares it with the signal that went
    /// into the encoder. Costs one ffmpeg process per file and only ever
    /// reports; it never fails or removes a file. See `crate::verify`.
    pub verify_output: bool,
    /// Optional channel back to the UI log, for conditions the caller should
    /// see but that are not errors -- currently only the memory gate making a
    /// file wait, which without an explanation is indistinguishable from a hang.
    pub log: Option<Sender<AppMsg>>,
}

impl ProcessingOptions {
    /// Whether the files are OGG Vorbis under a `.WAV` name.
    pub fn writes_ogg_as_wav(&self) -> bool {
        self.ogg_as_wav && self.output_format == OutputFormat::Ogg
    }

    /// Extension of the written files, without the dot.
    pub fn output_extension(&self) -> &'static str {
        if self.writes_ogg_as_wav() {
            "WAV"
        } else {
            self.output_format.extension()
        }
    }
}

/// Mirrors the initial state of `AudioBatchApp`, so that constructing
/// `ProcessingOptions::default()` in a test exercises the same configuration
/// the application actually ships with.
///
/// Written out by hand rather than `#[derive(Default)]` on purpose: the derive
/// would produce `target_peak_dbfs: 0.0`, `bitrate_kbps: 0`,
/// `automixer_dfn3_mix: 0.0` and `automixer_expander_safety_pct: 0.0`, none of
/// which is the real default. Tests would still pass -- they would just quietly
/// be testing peak normalization to 0 dBFS and `-b:a 0k`. The parity test in
/// `app.rs` keeps this in step with the UI.
impl Default for ProcessingOptions {
    fn default() -> Self {
        Self {
            target_lufs: None,
            target_peak_dbfs: -3.0,
            limiter_dbtp: None,
            automixer: false,
            automixer_spectral_gate: false,
            automixer_nn_dereverb: false,
            automixer_dfn3_dereverb: false,
            automixer_dfn3_mix: 80.0,
            automixer_dfn3_postfilter: false,
            automixer_expander: false,
            automixer_expander_safety_pct: 50.0,
            automixer_expander_reduction_profile: ReductionProfile::Recommended,
            automixer_adaptive_eq: true,
            trim_silence: false,
            trim_silence_threshold: SilenceThreshold::Recommended,
            trim_silence_pad: SilencePad::Tight,
            trim_silence_vad: false,
            high_pass_hz: None,
            low_pass_hz: None,
            vad_fade_in: VadFade::default(),
            vad_fade_out: VadFade::default(),
            added_silence: None,
            output_format: OutputFormat::Pcm24Wav,
            output_sample_rate: OutputSampleRate::Source,
            bitrate_kbps: 128,
            ogg_mode: OggMode::Variable,
            ogg_quality: OggMode::DEFAULT_QUALITY,
            ogg_as_wav: false,
            strip_metadata: false,
            verify_output: false,
            log: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduction_profile_db_matches_documented_values() {
        assert_eq!(ReductionProfile::Safe.db(), -8.0);
        assert_eq!(ReductionProfile::Recommended.db(), -12.0);
        assert_eq!(ReductionProfile::Hard.db(), -18.0);
        assert_eq!(ReductionProfile::Max.db(), -32.0);
    }

    #[test]
    fn reduction_profile_all_lists_every_variant_once() {
        let all = ReductionProfile::all();
        assert_eq!(all.len(), 4);
        assert_eq!(
            all,
            &[
                ReductionProfile::Safe,
                ReductionProfile::Recommended,
                ReductionProfile::Hard,
                ReductionProfile::Max,
            ]
        );
    }

    #[test]
    fn reduction_profile_default_is_recommended() {
        assert_eq!(ReductionProfile::default(), ReductionProfile::Recommended);
    }

    #[test]
    fn added_silence_labels_match_the_lengths() {
        let ms: Vec<u32> = AddedSilence::all().iter().map(|s| s.ms()).collect();
        assert_eq!(ms, [150, 125, 100, 50]);
        for s in AddedSilence::all() {
            assert_eq!(s.label(), format!("{} ms", s.ms()));
        }
    }

    #[test]
    fn silence_threshold_db_matches_documented_values() {
        assert_eq!(SilenceThreshold::Safe.db(), -60.0);
        assert_eq!(SilenceThreshold::Recommended.db(), -45.0);
        assert_eq!(SilenceThreshold::Hard.db(), -32.0);
        assert_eq!(SilenceThreshold::Max.db(), -21.0);
    }

    #[test]
    fn silence_threshold_is_ordered_from_least_to_most_aggressive() {
        // The dropdown is a risk ladder, and the UI warns on the last rung.
        // A variant reordered into the wrong slot would put the warning on the
        // wrong preset without breaking anything else.
        let dbs: Vec<f32> = SilenceThreshold::all().iter().map(|t| t.db()).collect();
        assert!(dbs.windows(2).all(|w| w[0] < w[1]), "{dbs:?}");
        assert_eq!(SilenceThreshold::all().last(), Some(&SilenceThreshold::Max));
    }

    #[test]
    fn silence_threshold_all_lists_every_variant_once() {
        assert_eq!(
            SilenceThreshold::all(),
            &[
                SilenceThreshold::Safe,
                SilenceThreshold::Recommended,
                SilenceThreshold::Hard,
                SilenceThreshold::Max,
            ]
        );
    }

    #[test]
    fn silence_threshold_default_is_recommended() {
        assert_eq!(SilenceThreshold::default(), SilenceThreshold::Recommended);
    }

    #[test]
    fn vad_fades_match_their_labels_and_fit_inside_the_margin() {
        let ms: Vec<u32> = VadFade::all()
            .iter()
            .map(|f| (f.secs() * 1000.0).round() as u32)
            .collect();
        assert_eq!(ms, [100, 75, 50, 25, 5]);
        for f in VadFade::all() {
            let label = format!("{} ms", (f.secs() * 1000.0).round());
            assert_eq!(f.label(), label);
            assert!(
                f.secs() < crate::vad::MARGIN_SECS,
                "{f:?} reaches the speech"
            );
        }
        assert_eq!(VadFade::default(), VadFade::Ms75);
    }

    #[test]
    fn silence_pad_secs_matches_documented_values() {
        assert_eq!(SilencePad::Tight.secs(), 0.0);
        assert_eq!(SilencePad::Short.secs(), 0.25);
        assert_eq!(SilencePad::Medium.secs(), 0.5);
        assert_eq!(SilencePad::Long.secs(), 1.0);
    }

    #[test]
    fn silence_pad_all_lists_every_variant_once() {
        assert_eq!(
            SilencePad::all(),
            &[
                SilencePad::Tight,
                SilencePad::Short,
                SilencePad::Medium,
                SilencePad::Long,
            ]
        );
    }

    #[test]
    fn silence_pad_default_is_tight() {
        // Tight reproduces the behaviour that shipped before the presets
        // existed, so the default cannot silently change anyone's output.
        assert_eq!(SilencePad::default(), SilencePad::Tight);
        assert_eq!(SilencePad::default().secs(), 0.0);
    }

    #[test]
    fn output_format_extension_codec_and_bitrate_flag_are_consistent() {
        let cases: &[(OutputFormat, &str, &str, bool)] = &[
            (OutputFormat::AdpcmWav, "wav", "adpcm_ima_wav", false),
            (OutputFormat::Pcm16Wav, "wav", "pcm_s16le", false),
            (OutputFormat::Pcm24Wav, "wav", "pcm_s24le", false),
            (OutputFormat::Flac, "flac", "flac", false),
            (OutputFormat::Mp3, "mp3", "libmp3lame", true),
            (OutputFormat::Ogg, "ogg", "libvorbis", true),
            (OutputFormat::Opus, "opus", "libopus", true),
        ];
        for (format, extension, codec, needs_bitrate) in cases {
            assert_eq!(format.extension(), *extension, "{format:?} extension");
            assert_eq!(format.ffmpeg_codec(), *codec, "{format:?} codec");
            assert_eq!(
                format.needs_bitrate(),
                *needs_bitrate,
                "{format:?} needs_bitrate"
            );
        }
    }

    #[test]
    fn output_format_all_lists_every_variant_once() {
        assert_eq!(OutputFormat::all().len(), 7);
    }

    #[test]
    fn bitrate_options_exist_exactly_for_formats_that_need_a_bitrate() {
        for &format in OutputFormat::all() {
            assert_eq!(
                !format.bitrate_options().is_empty(),
                format.needs_bitrate(),
                "{format:?}"
            );
        }
    }

    #[test]
    fn opus_offers_the_requested_bitrates() {
        let opts = OutputFormat::Opus.bitrate_options();
        for kbps in [16, 20, 24, 32, 64, 128, 256] {
            assert!(opts.contains(&kbps), "{kbps}");
        }
        assert!(opts.windows(2).all(|w| w[0] < w[1]), "ascending: {opts:?}");
    }

    #[test]
    fn ogg_options_stay_inside_what_libvorbis_accepts_for_mono() {
        // Measured with hard rate management at 44.1 and 48 kHz: 32..=240.
        for &kbps in OutputFormat::Ogg.bitrate_options() {
            assert!((32..=240).contains(&kbps), "{kbps}");
        }
    }

    #[test]
    fn default_bitrate_is_offered_by_every_lossy_format() {
        for &format in OutputFormat::all() {
            if format.needs_bitrate() {
                assert!(
                    format.bitrate_options().contains(&format.default_bitrate()),
                    "{format:?}"
                );
            }
        }
    }

    #[test]
    fn low_bitrate_threshold_keeps_mp3_and_ogg_behaviour() {
        assert!(OutputFormat::Mp3.is_low_bitrate(48));
        assert!(!OutputFormat::Mp3.is_low_bitrate(64));
        assert!(OutputFormat::Ogg.is_low_bitrate(36));
        assert!(!OutputFormat::Ogg.is_low_bitrate(64));
        assert!(OutputFormat::Opus.is_low_bitrate(24));
        assert!(!OutputFormat::Opus.is_low_bitrate(32));
        assert!(!OutputFormat::Flac.is_low_bitrate(1));
    }

    #[test]
    fn output_format_default_is_pcm24_wav() {
        assert_eq!(OutputFormat::default(), OutputFormat::Pcm24Wav);
    }
}
