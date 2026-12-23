#[cfg(windows)]
use std::os::windows::process::CommandExt;

use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::proc::output_supervised;
use crate::types::{LoudnormMode, LoudnormStats};

std::thread_local! {
    /// How many ffmpeg invocations this thread has built.
    ///
    /// Process startup dominates the cost of a short voice-over file -- a
    /// typical line is converted in less time than it takes to launch the four
    /// processes involved -- so the per-file process count is a performance
    /// budget, not an implementation detail. `tests/spawn_budget.rs` asserts it.
    ///
    /// Two deliberate choices:
    ///
    /// * **Unconditional, not `#[cfg(test)]`.** Integration tests under
    ///   `tests/` link `vocan` compiled *without* `cfg(test)`, so a counter
    ///   behind that attribute would not exist in the code being measured, and
    ///   the assertion would silently be checking nothing. One non-atomic
    ///   increment against a `Command::spawn` is unmeasurable.
    /// * **Thread-local, not a global atomic.** `cargo test` runs test
    ///   functions on separate threads of one binary, and several ffmpeg tests
    ///   spawn concurrently; a shared counter would total them up and make any
    ///   assertion flaky -- worse than no assertion, because it would look like
    ///   coverage.
    ///
    /// Every construction here is followed by a spawn, so this counts real
    /// processes. If that ever stops being true the budget test's numbers
    /// change, which is the alarm doing its job.
    static SPAWN_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Number of ffmpeg invocations built on the current thread since the last
/// [`reset_spawn_count`]. See [`struct@SPAWN_COUNT`].
pub fn spawn_count() -> u64 {
    SPAWN_COUNT.with(|c| c.get())
}

/// Zeroes the current thread's counter, returning its previous value.
pub fn reset_spawn_count() -> u64 {
    SPAWN_COUNT.with(|c| c.replace(0))
}

pub fn ffmpeg_cmd(ffmpeg: &Path) -> Command {
    SPAWN_COUNT.with(|c| c.set(c.get() + 1));

    let mut cmd = Command::new(ffmpeg);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    // Nothing here ever feeds ffmpeg on stdin, and an inherited stdin lets it
    // consume input meant for the parent process.
    cmd.arg("-nostdin");
    cmd
}

/// Returns `true` for file extensions that ffmpeg can decode as audio.
pub fn is_audio_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some(
            "wav"
                | "wave"
                | "mp3"
                | "flac"
                | "aiff"
                | "aif"
                | "ogg"
                | "opus"
                | "m4a"
                | "aac"
                | "wma"
                | "mp2"
                | "ac3"
                | "dts"
                | "mka"
        )
    )
}

/// Returns the banner line of `ffmpeg -version`, or `None` if `text` is not what
/// a real FFmpeg prints.
///
/// The probe used to accept any program named `ffmpeg` that exited with 0, so a
/// stub, a wrapper script or an unrelated tool earlier on PATH was reported as a
/// working install, and every file then failed at conversion time instead.
/// FFmpeg's first line is always `ffmpeg version <id> Copyright ...`.
fn parse_version_banner(text: &str) -> Option<String> {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    const PREFIX: &str = "ffmpeg version";
    let head = first.get(..PREFIX.len())?;
    let rest = &first[PREFIX.len()..];
    (head.eq_ignore_ascii_case(PREFIX) && rest.starts_with(char::is_whitespace))
        .then(|| first.to_owned())
}

/// Runs `<bin> -version` and returns FFmpeg's banner line if `bin` really is a
/// working FFmpeg.
///
/// Builds `Command::new` directly rather than through [`ffmpeg_cmd`]: the probe
/// must not flash a console window on Windows (`CREATE_NO_WINDOW`), and
/// `ffmpeg_cmd` appends `-nostdin`, which a bare `-version` has no reason to
/// depend on -- and which would also bump [`spawn_count`] for something that is
/// not part of a file's process budget.
pub fn probe_version(bin: &Path) -> Option<String> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    let output = cmd
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_version_banner(&String::from_utf8_lossy(&output.stdout))
}

/// Priority:
///   1. `ffmpeg` available on PATH (verified by running `ffmpeg -version`)
///   2. `ffmpeg.exe` / `ffmpeg` sitting next to the current executable
pub fn find_ffmpeg() -> Result<PathBuf> {
    if probe_version(Path::new("ffmpeg")).is_some() {
        return Ok(PathBuf::from("ffmpeg"));
    }

    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let candidate = exe_dir.join(if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            });
            if candidate.is_file() && probe_version(&candidate).is_some() {
                return Ok(candidate);
            }
        }
    }

    Err(anyhow!(
        "FFmpeg not found.\n\
         Place ffmpeg.exe in the same folder as this application, \
         or add it to your system PATH."
    ))
}

/// Runs `ffmpeg -i <input>` once and returns its stderr, which is where FFmpeg
/// prints the stream summary (sample rate, duration) when no output is given.
fn probe_stderr(input: &Path, ffmpeg: &Path) -> Option<String> {
    let mut cmd = ffmpeg_cmd(ffmpeg);
    cmd.args(["-hide_banner", "-i"]).arg(input);
    let output = output_supervised(&mut cmd).ok()?;
    Some(String::from_utf8_lossy(&output.stderr).into_owned())
}

/// Extracts the sample rate from a probe's stderr text.
fn parse_sample_rate(stderr: &str) -> Option<u32> {
    let tokens: Vec<&str> = stderr.split_whitespace().collect();
    for window in tokens.windows(2) {
        // Real ffmpeg output is "<rate> Hz, <channels> ..." -- "Hz" carries
        // a trailing comma, so it must be trimmed just like the number is.
        if window[1].trim_end_matches(',') == "Hz" {
            if let Ok(sr) = window[0].trim_end_matches(',').parse::<u32>() {
                if (8_000..=192_000).contains(&sr) {
                    return Some(sr);
                }
            }
        }
    }
    None
}

/// Extracts the duration in seconds from a probe's stderr text.
fn parse_duration(stderr: &str) -> Option<f32> {
    for line in stderr.lines() {
        if line.contains("Duration:") {
            for token in line.split_whitespace() {
                let t = token.trim_end_matches(',');
                let parts: Vec<&str> = t.split(':').collect();
                if parts.len() == 3 {
                    if let (Ok(h), Ok(m), Ok(s)) = (
                        parts[0].parse::<f32>(),
                        parts[1].parse::<f32>(),
                        parts[2].parse::<f32>(),
                    ) {
                        return Some(h * 3600.0 + m * 60.0 + s);
                    }
                }
            }
        }
    }
    None
}

/// Returns both the sample rate and the duration from a **single** ffmpeg
/// process.
///
/// Callers that need both (the non-Automixer path in `process_single_file`)
/// should use this rather than calling [`get_sample_rate`] and
/// [`get_duration`] back to back: those spawn one process each and then parse
/// the very same stderr text, doubling the process count for every file in a
/// batch.
pub fn probe_input(input: &Path, ffmpeg: &Path) -> (Option<u32>, Option<f32>) {
    match probe_stderr(input, ffmpeg) {
        Some(stderr) => (parse_sample_rate(&stderr), parse_duration(&stderr)),
        None => (None, None),
    }
}

/// Returns the sample rate of the source file.
pub fn get_sample_rate(input: &Path, ffmpeg: &Path) -> Option<u32> {
    parse_sample_rate(&probe_stderr(input, ffmpeg)?)
}

/// Returns the duration of the file in seconds.
pub fn get_duration(input: &Path, ffmpeg: &Path) -> Option<f32> {
    parse_duration(&probe_stderr(input, ffmpeg)?)
}

/// Builds an error carrying FFmpeg's own explanation of a failed run.
///
/// The measurement helpers below used to ignore the exit status entirely and go
/// straight to parsing, so a file FFmpeg refused outright came back as
/// "Missing JSON in FFmpeg output" -- a description of our parser, not of the
/// problem. FFmpeg prints the actual reason last, after the banner and the
/// stream dump, so the tail is the part worth keeping.
///
/// `loudnorm` prints its JSON summary when the filter graph is torn down, which
/// is *after* the reason a run failed. Left in, that ~350-character block would
/// fill most of the tail and push the reason out of it, so it is dropped first.
pub(crate) fn ffmpeg_failed(stage: &str, stderr: &str) -> anyhow::Error {
    const MAX_TAIL_CHARS: usize = 600;
    let stderr = without_loudnorm_report(stderr);
    let trimmed = stderr.trim_end();
    let tail = match trimmed.char_indices().nth_back(MAX_TAIL_CHARS - 1) {
        Some((start, _)) => format!("...{}", &trimmed[start..]),
        None => trimmed.to_string(),
    };
    if tail.is_empty() {
        anyhow!("FFmpeg failed during {stage} without reporting a reason")
    } else {
        anyhow!("FFmpeg failed during {stage}: {tail}")
    }
}

/// `stderr` without the last `loudnorm` JSON summary (and the
/// `[Parsed_loudnorm_N @ ...]` line that introduces it), if it has one.
fn without_loudnorm_report(stderr: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let Some(key) = stderr.rfind("\"input_i\"") else {
        return Cow::Borrowed(stderr);
    };
    let (Some(open), Some(close_rel)) = (stderr[..key].rfind('{'), stderr[key..].find('}')) else {
        return Cow::Borrowed(stderr);
    };
    let close = key + close_rel + 1;
    // The header is the line right in front of the brace.
    let before = stderr[..open].trim_end();
    let header_start = before.rfind('\n').map_or(0, |i| i + 1);
    let start = if before[header_start..].contains("loudnorm") {
        header_start
    } else {
        open
    };
    Cow::Owned(format!("{}{}", &stderr[..start], &stderr[close..]))
}

/// Measures the integrated loudness (LUFS-I) for folder overview analysis.
pub fn measure_lufs(input: &Path, ffmpeg: &Path) -> Result<Option<f32>> {
    let filter = "loudnorm=I=-23:TP=-1.5:LRA=1.0:print_format=json";
    let mut cmd = ffmpeg_cmd(ffmpeg);
    cmd.args(["-y", "-hide_banner", "-i"])
        .arg(input)
        .args(["-vn", "-af", filter, "-f", "null", "-"]);
    let output = output_supervised(&mut cmd).context("FFmpeg error during loudness measurement")?;

    let stderr_str = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(ffmpeg_failed("loudness measurement", &stderr_str));
    }
    let stats = extract_loudnorm_stats(&stderr_str)?;

    match stats.input_i.parse::<f32>() {
        Ok(val) if val.is_finite() && val >= -99.0 => Ok(Some(val)),
        _ => Ok(None),
    }
}

/// Numbers the samples from zero without gaps, whatever timestamps they had. The
/// audio passes through unchanged. `round` because the division can come out a
/// hair under a whole number, and the result would be cut down to one less.
pub const RESTAMP_FILTER: &str = "asetpts=round(N/SR/TB)";

/// The true-peak target of the normalization when the limiter is off.
pub const LOUDNORM_TP: f32 = -1.5;

/// How much audio FFmpeg says it wrote, in seconds: the last `time=` of its
/// progress report.
fn processed_secs(stderr: &str) -> Option<f64> {
    let (_, rest) = stderr.rsplit_once("time=")?;
    let mut parts = rest.split_whitespace().next()?.split(':');
    let mut next = || {
        parts
            .next()?
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_sign_positive())
    };
    Some(next()? * 3600.0 + next()? * 60.0 + next()?)
}

/// The statistics in a pass-1 `stderr`, or `None` when the loudness is not usable.
fn pass1_stats(stderr: &str, target_tp: f32) -> Result<Option<LoudnormStats>> {
    let mut stats = extract_loudnorm_stats(stderr)?;
    stats.target_tp = target_tp;
    stats.secs = processed_secs(stderr);
    match stats.input_i.parse::<f32>() {
        Ok(val) if val.is_finite() && val >= -99.0 => Ok(Some(stats)),
        _ => Ok(None),
    }
}

/// Normalization Pass 1 (standard, no padding).
pub fn get_file_stats(
    input: &Path,
    ffmpeg: &Path,
    target_lufs: f32,
    target_tp: f32,
    prefix: Option<&str>,
) -> Result<Option<LoudnormStats>> {
    let loudnorm = format!(
        "loudnorm=I={target}:TP={target_tp}:LRA=1.0:print_format=json",
        target = target_lufs
    );
    let filter = match prefix {
        Some(p) => format!("{},{}", p, loudnorm),
        None => loudnorm,
    };
    let mut cmd = ffmpeg_cmd(ffmpeg);
    cmd.args(["-y", "-hide_banner", "-i"])
        .arg(input)
        .args(["-vn", "-af", &filter, "-f", "null", "-"]);
    let output =
        output_supervised(&mut cmd).context("FFmpeg error during loudnorm analysis (pass 1)")?;

    let stderr_str = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(ffmpeg_failed("loudnorm analysis (pass 1)", &stderr_str));
    }
    pass1_stats(&stderr_str, target_tp)
}

/// Normalization Pass 1 with silence padding — for files ~1-3s.
pub fn get_file_stats_padded(
    input: &Path,
    ffmpeg: &Path,
    target_lufs: f32,
    target_tp: f32,
    pad_to_secs: f32,
    prefix: Option<&str>,
) -> Result<Option<LoudnormStats>> {
    let loudnorm = format!(
        "loudnorm=I={target}:TP={target_tp}:LRA=1.0:print_format=json",
        target = target_lufs
    );
    let pad_chain = format!(
        "apad=pad_dur={pad},atrim=end={pad},{loudnorm}",
        pad = pad_to_secs,
        loudnorm = loudnorm,
    );
    let filter = match prefix {
        Some(p) => format!("{},{}", p, pad_chain),
        None => pad_chain,
    };
    let mut cmd = ffmpeg_cmd(ffmpeg);
    cmd.args(["-y", "-hide_banner", "-i"])
        .arg(input)
        .args(["-vn", "-af", &filter, "-f", "null", "-"]);
    let output = output_supervised(&mut cmd)
        .context("FFmpeg error during padded loudnorm analysis (pass 1)")?;

    let stderr_str = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(ffmpeg_failed(
            "padded loudnorm analysis (pass 1)",
            &stderr_str,
        ));
    }
    pass1_stats(&stderr_str, target_tp)
}

/// Measures the file's peak level (dBFS) using the `volumedetect` filter.
pub fn measure_peak_dbfs(input: &Path, ffmpeg: &Path, prefix: Option<&str>) -> Result<f32> {
    let filter = match prefix {
        Some(p) => format!("{},volumedetect", p),
        None => "volumedetect".to_string(),
    };
    let mut cmd = ffmpeg_cmd(ffmpeg);
    cmd.args(["-y", "-hide_banner", "-i"])
        .arg(input)
        .args(["-vn", "-af", &filter, "-f", "null", "-"]);
    let output = output_supervised(&mut cmd).context("FFmpeg error during peak measurement")?;

    let stderr_str = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(ffmpeg_failed("peak measurement", &stderr_str));
    }

    for line in stderr_str.lines() {
        if line.contains("max_volume:") {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            for (i, token) in tokens.iter().enumerate() {
                if *token == "max_volume:" {
                    if let Some(val_str) = tokens.get(i + 1) {
                        if let Ok(val) = val_str.parse::<f32>() {
                            return Ok(val);
                        }
                    }
                }
            }
        }
    }

    Err(anyhow!("Could not parse max_volume from FFmpeg output"))
}

pub fn apply_loudnorm_pass2(
    cmd: &mut Command,
    target_lufs: f32,
    stats: &LoudnormStats,
    source_sr: u32,
    prefix: Option<&str>,
) {
    let filter = loudnorm_pass2_filter(target_lufs, stats, prefix);
    cmd.args(["-af", &filter, "-ar", &source_sr.to_string()]);
}

/// The pass-2 `-af` value: `prefix` (if any) followed by the `loudnorm` filter
/// built from the pass-1 `stats`.
///
/// Split out of [`apply_loudnorm_pass2`] so the same string can be handed to a
/// speech-detection pass, which has to hear exactly what the encode will.
///
/// `linear=true` is a request, not a guarantee. `loudnorm` keeps linear mode
/// only when the measured loudness range is within the `LRA=1.0` target and the
/// true peak leaves room; otherwise it normalizes dynamically (a 3 s gain rider
/// with a true-peak limiter, run at 192 kHz internally). With `LRA=1.0` that is
/// the usual outcome for speech of 3 s or more, and it is deliberate: the low
/// loudness range it leaves helps the heavily compressed formats VOCAN writes.
/// Files under 3 s get one constant gain either way. `print_format=json` makes
/// the filter report which mode it used; [`extract_normalization_type`] reads it
/// back from the encode's stderr for the log.
///
/// [`RESTAMP_FILTER`] follows directly: in its dynamic mode `loudnorm` leaves a
/// gap of up to 100 ms in the timestamps some 3 s before the end, and a cut made
/// by time behind it (the Silero VAD trim) would take that much off the take.
pub fn loudnorm_pass2_filter(
    target_lufs: f32,
    stats: &LoudnormStats,
    prefix: Option<&str>,
) -> String {
    let loudnorm = format!(
        "loudnorm=I={lufs}:TP={tp}:LRA=1.0:\
         measured_I={mi}:measured_LRA={mlra}:measured_TP={mtp}:\
         measured_thresh={mt}:offset={off}:linear=true:print_format=json,{RESTAMP_FILTER}",
        lufs = target_lufs,
        tp = stats.target_tp,
        mi = stats.input_i,
        mlra = stats.input_lra,
        mtp = stats.input_tp,
        mt = stats.input_thresh,
        off = stats.target_offset,
    );
    match prefix {
        Some(p) => format!("{},{}", p, loudnorm),
        None => loudnorm,
    }
}

pub fn extract_loudnorm_stats(stderr: &str) -> Result<LoudnormStats> {
    let start_idx = stderr.rfind('{').context("Missing JSON in FFmpeg output")?;
    let end_idx = stderr.rfind('}').context("Missing JSON in FFmpeg output")?;
    // Each brace is located independently, so a stray '{' printed *after* the
    // JSON block (ffmpeg is free to keep writing to stderr) leaves start_idx
    // past end_idx. Slicing that range panics rather than failing the parse --
    // and the caller's `catch_unwind` would report it as an opaque
    // "Panic while processing" with no indication of the real cause.
    if start_idx >= end_idx {
        return Err(anyhow!("Malformed JSON block in FFmpeg output"));
    }
    let json_str = &stderr[start_idx..=end_idx];
    let stats: LoudnormStats = serde_json::from_str(json_str)?;
    Ok(stats)
}

/// The `normalization_type` the last `loudnorm` summary in `stderr` reports, if
/// there is one.
pub fn extract_normalization_type(stderr: &str) -> Option<LoudnormMode> {
    const KEY: &str = "\"normalization_type\"";
    let rest = &stderr[stderr.rfind(KEY)? + KEY.len()..];
    let value = rest.split('"').nth(1)?;
    match value {
        "linear" => Some(LoudnormMode::Linear),
        "dynamic" => Some(LoudnormMode::Dynamic),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Representative capture of real `ffmpeg -af loudnorm=...:print_format=json`
    // stderr output (banner lines trimmed, JSON block kept verbatim in shape).
    const SAMPLE_STDERR: &str = r#"
Input #0, wav, from 'input.wav':
  Duration: 00:00:05.00, bitrate: 1411 kb/s
Stream #0:0: Audio: pcm_s16le, 44100 Hz, mono, s16, 705 kb/s
[Parsed_loudnorm_0 @ 0x7f8b3b008dc0]
{
	"input_i" : "-23.50",
	"input_tp" : "-6.00",
	"input_lra" : "5.00",
	"input_thresh" : "-33.50",
	"output_i" : "-23.00",
	"output_tp" : "-2.00",
	"output_lra" : "5.00",
	"output_thresh" : "-33.00",
	"normalization_type" : "dynamic",
	"target_offset" : "0.50"
}
size=N/A time=00:00:05.00 bitrate=N/A speed=  42x
"#;

    #[test]
    fn extract_loudnorm_stats_parses_trailing_json() {
        let stats = extract_loudnorm_stats(SAMPLE_STDERR).unwrap();
        assert_eq!(stats.input_i, "-23.50");
        assert_eq!(stats.input_tp, "-6.00");
        assert_eq!(stats.input_lra, "5.00");
        assert_eq!(stats.input_thresh, "-33.50");
        assert_eq!(stats.target_offset, "0.50");
    }

    #[test]
    fn extract_normalization_type_reads_the_reported_mode() {
        assert_eq!(
            extract_normalization_type(SAMPLE_STDERR),
            Some(LoudnormMode::Dynamic)
        );
        let linear = SAMPLE_STDERR.replace("\"dynamic\"", "\"linear\"");
        assert_eq!(
            extract_normalization_type(&linear),
            Some(LoudnormMode::Linear)
        );
        assert_eq!(extract_normalization_type("no summary here"), None);
    }

    #[test]
    fn ffmpeg_failed_drops_the_loudnorm_summary_that_follows_the_reason() {
        // The reason sits before the summary, which loudnorm prints on teardown.
        let stderr = format!(
            "{}\nError while filtering: Invalid argument\n{}",
            "x".repeat(5000),
            SAMPLE_STDERR
        );
        let err = ffmpeg_failed("conversion", &stderr).to_string();
        assert!(err.contains("Error while filtering"), "got: {err}");
        assert!(!err.contains("input_i"), "got: {err}");
        assert!(!err.contains("Parsed_loudnorm"), "got: {err}");
    }

    #[test]
    fn the_length_is_read_from_the_last_progress_report() {
        let stderr = "size=N/A time=00:00:01.00 speed=2x\rsize=N/A time=00:01:02.53 speed=9x";
        assert_eq!(processed_secs(stderr), Some(62.53));
        for bad in ["", "size=N/A time=N/A speed=1x", "time=-00:00:00.02 "] {
            assert_eq!(processed_secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn pass_2_uses_the_true_peak_target_pass_1_was_measured_with() {
        let stats = pass1_stats(SAMPLE_STDERR, -2.3).unwrap().unwrap();
        assert!(loudnorm_pass2_filter(-16.0, &stats, None).contains(":TP=-2.3:"));
    }

    #[test]
    fn extract_loudnorm_stats_missing_json_errors() {
        let stderr = "Input #0, wav, from 'input.wav':\nno json here at all\n";
        assert!(extract_loudnorm_stats(stderr).is_err());
    }

    #[test]
    fn extract_loudnorm_stats_malformed_json_errors() {
        let stderr = "[Parsed_loudnorm_0]\n{ this is not valid json }\n";
        assert!(extract_loudnorm_stats(stderr).is_err());
    }

    #[test]
    fn extract_loudnorm_stats_only_opening_brace_errors() {
        let stderr = "[Parsed_loudnorm_0]\n{ \"input_i\": \"-23.50\" \n";
        assert!(extract_loudnorm_stats(stderr).is_err());
    }

    #[test]
    fn extract_loudnorm_stats_trailing_open_brace_after_json_errors_without_panicking() {
        // Regression test: `rfind('{')` and `rfind('}')` are independent, so a
        // '{' emitted after the JSON block puts start_idx past end_idx. The
        // slice `&stderr[start_idx..=end_idx]` used to panic here instead of
        // returning Err.
        let stderr = "{ \"input_i\" : \"-23.50\" }\nffmpeg: unexpected {\n";
        assert!(extract_loudnorm_stats(stderr).is_err());
    }

    #[test]
    fn ffmpeg_failed_keeps_the_tail_where_the_real_reason_lives() {
        // FFmpeg prints the banner and stream dump first and the actual error
        // last, so truncation has to keep the end, not the beginning.
        let stderr = format!(
            "{}\nInvalid data found when processing input\n",
            "x".repeat(5000)
        );
        let err = ffmpeg_failed("conversion", &stderr).to_string();
        assert!(err.contains("Invalid data found"), "got: {err}");
        assert!(err.contains("conversion"));
        assert!(
            err.len() < 1000,
            "the tail should be bounded, got {}",
            err.len()
        );
    }

    #[test]
    fn ffmpeg_failed_truncates_on_a_char_boundary() {
        // Slicing a multi-byte codepoint in half would panic. Each 'ą' is two
        // bytes, so a byte-offset cut would land inside one.
        let stderr = "ą".repeat(5000);
        let err = ffmpeg_failed("conversion", &stderr).to_string();
        assert!(err.contains('ą'));
    }

    #[test]
    fn ffmpeg_failed_reports_something_useful_when_stderr_is_empty() {
        let err = ffmpeg_failed("conversion", "   \n").to_string();
        assert!(err.contains("without reporting a reason"), "got: {err}");
    }

    #[test]
    fn version_banner_accepts_real_ffmpeg_output() {
        let gyan = "ffmpeg version 2025-02-13-git-19a2d26177-full_build-www.gyan.dev \
                    Copyright (c) 2000-2025 the FFmpeg developers\nbuilt with gcc 14.2.0\n";
        assert!(parse_version_banner(gyan)
            .unwrap()
            .starts_with("ffmpeg version 2025"));
        // Distro builds and CRLF line endings (Windows pipes) must work too.
        assert!(
            parse_version_banner("ffmpeg version 4.4.2-0ubuntu0.22.04.1 Copyright\r\nx\r\n")
                .is_some()
        );
        assert!(parse_version_banner("\n\nFFmpeg version N-1234-gabc Copyright").is_some());
    }

    #[test]
    fn version_banner_rejects_things_that_are_not_ffmpeg() {
        assert!(parse_version_banner("").is_none());
        assert!(parse_version_banner("   \n  \n").is_none());
        assert!(parse_version_banner("usage: ffmpeg [options]").is_none());
        assert!(parse_version_banner("avconv version 12.3 Copyright").is_none());
        assert!(parse_version_banner("ffmpeg versions are great").is_none());
        // A cut inside a multi-byte character must not panic.
        assert!(parse_version_banner("ffmpeg ąąąą").is_none());
        assert!(parse_version_banner("ąą").is_none());
    }

    #[test]
    fn probe_version_rejects_a_missing_binary() {
        assert!(probe_version(Path::new("definitely-not-an-installed-ffmpeg-xyz")).is_none());
    }

    #[test]
    #[ignore = "needs ffmpeg"]
    fn probe_version_accepts_the_installed_ffmpeg() {
        let banner = probe_version(Path::new("ffmpeg")).expect("ffmpeg on PATH");
        assert!(banner.to_ascii_lowercase().starts_with("ffmpeg version"));
        assert!(find_ffmpeg().is_ok());
    }

    #[test]
    fn extract_loudnorm_stats_braces_in_reverse_order_errors_without_panicking() {
        // The minimal shape of the same bug: a '}' that precedes the last '{'.
        let stderr = "closing } first, opening { last";
        assert!(extract_loudnorm_stats(stderr).is_err());
    }
}
