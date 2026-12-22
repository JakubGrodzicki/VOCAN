//! Checks a written file against the signal that went into its encoder.
//!
//! The comparison is **not** with the source file: trimming, filters and
//! normalization change the signal on purpose. The reference is the encode's
//! own input put through the encode's own filter chain a second time, so what
//! is left between the two is the codec and nothing else.
//!
//! This finds technical faults: a file that does not decode, came out short,
//! clips once decoded, changed level, or no longer holds the same signal. It
//! does not judge how a lossy format sounds. SDR in particular says nothing
//! about that (Opus at 16 kbps scores 6 dB on speech), so it is only used to
//! tell "the same take" from "something else".
//!
//! One ffmpeg process per file does all of it.

use anyhow::{anyhow, Context, Result};
use std::path::Path;

use crate::ffmpeg::{ffmpeg_cmd, ffmpeg_failed};
use crate::proc::output_supervised;
use crate::types::OutputFormat;

/// Both signals are compared at this rate, whatever they were at: Opus always
/// decodes to 48 kHz, and dynamic `loudnorm` leaves the reference at 192 kHz.
const COMPARE_RATE_HZ: u32 = 48_000;

// The limits below were set from measurements of every output format on speech,
// pink noise and a 0.3 s snippet at 8, 22.05, 44.1 and 48 kHz. They sit outside
// everything a working encode produced, so a warning means a fault and not a
// low bitrate.

/// Length differences up to this are normal. Measured: Vorbis -5.8 to +20 ms,
/// everything but ADPCM otherwise exact.
const LENGTH_TOLERANCE_SECS: f64 = 0.030;
/// ADPCM is written in whole blocks, so its last one is padded with silence: up
/// to 2041 samples, which is 255 ms at 8 kHz.
const ADPCM_PADDING_SECS: f64 = 0.260;
/// Measured: speech -0.5 to 0 LU (LAME writes MP3 about 0.45 dB quieter), noise
/// down to -2.1 LU on Opus at 16 kbps.
const LEVEL_TOLERANCE_LU: f64 = 2.5;
/// Measured: 0.5 dB at worst (noise on Opus at 16 kbps). Unrelated signals of
/// equal level give about -3 dB.
const MIN_SDR_DB: f64 = 0.0;
/// A reference that never rises above this has nothing to compare.
const SILENT_PEAK_DBTP: f64 = -60.0;

/// What one side of the comparison measured.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Side {
    pub secs: f64,
    /// Integrated loudness; `None` when the take is too short or too quiet for
    /// EBU R128 to give one.
    pub lufs: Option<f64>,
    /// True peak; negative infinity for digital silence.
    pub peak_dbtp: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measurement {
    /// The signal in front of the encoder.
    pub reference: Side,
    /// The written file, decoded.
    pub output: Side,
    /// Signal-to-distortion ratio; `None` when it is undefined (silence).
    /// Infinite for a lossless copy.
    pub sdr_db: Option<f64>,
}

impl Measurement {
    /// Everything that is wrong with the file, in words. Empty when it passed.
    pub fn problems(&self, format: OutputFormat) -> Vec<String> {
        let (r, o) = (&self.reference, &self.output);
        let mut found = Vec::new();

        let longer_by = o.secs - r.secs;
        let padding = if format == OutputFormat::AdpcmWav {
            ADPCM_PADDING_SECS
        } else {
            LENGTH_TOLERANCE_SECS
        };
        if longer_by < -LENGTH_TOLERANCE_SECS || longer_by > padding {
            found.push(format!(
                "it is {:.2} s long instead of {:.2} s",
                o.secs, r.secs
            ));
        }

        // Only overs the encoder added: a source that was already over full
        // scale is not a conversion fault.
        if o.peak_dbtp > 0.0 && o.peak_dbtp > r.peak_dbtp {
            found.push(format!(
                "it can clip on playback, the encoder raised its peak from {:+.1} to {:+.1} dBTP",
                r.peak_dbtp, o.peak_dbtp
            ));
        }

        // Nothing below means anything for a silent take.
        if r.peak_dbtp <= SILENT_PEAK_DBTP {
            return found;
        }
        if o.peak_dbtp <= SILENT_PEAK_DBTP {
            found.push("it is silent".to_owned());
            return found;
        }
        if let Some(change) = self.level_change() {
            if change.abs() > LEVEL_TOLERANCE_LU {
                found.push(format!("its level changed by {change:+.1} LU"));
            }
        }
        if self.sdr_db.is_some_and(|sdr| sdr < MIN_SDR_DB) {
            found.push("its content does not match the signal that was encoded".to_owned());
        }
        found
    }

    fn level_change(&self) -> Option<f64> {
        Some(self.output.lufs? - self.reference.lufs?)
    }

    /// The numbers, for the log.
    pub fn summary(&self) -> String {
        let mut parts = vec![format!("{:.2} s", self.output.secs)];
        parts.push(if self.output.peak_dbtp.is_finite() {
            format!("peak {:.1} dBTP", self.output.peak_dbtp)
        } else {
            "silent".to_owned()
        });
        if let Some(change) = self.level_change() {
            // `+ 0.0` turns a negative zero into a positive one.
            let change = (change * 10.0).round() / 10.0 + 0.0;
            parts.push(format!("level {change:+.1} LU"));
        }
        match self.sdr_db {
            Some(sdr) if sdr.is_finite() => parts.push(format!("SDR {sdr:.0} dB")),
            Some(sdr) if sdr > 0.0 => parts.push("identical signal".to_owned()),
            _ => {}
        }
        parts.join(", ")
    }
}

/// The filter graph: input 0 through `chain` is the reference, input 1 is the
/// written file. Each side is split in two, once into the comparison and once
/// into its own meters, so that the meters see all of it even when the other
/// side ends first.
fn graph(chain: Option<&str>) -> String {
    let same =
        format!("aresample={COMPARE_RATE_HZ},aformat=sample_fmts=dblp:channel_layouts=mono,asplit");
    let chain = chain.map(|c| format!("{c},")).unwrap_or_default();
    // `framelog=verbose` keeps ebur128 from printing a line every 100 ms.
    let meters = |side: &str| {
        format!(
            "astats@{side}=measure_perchannel=none:measure_overall=Number_of_samples,\
             ebur128@{side}=peak=true:framelog=verbose"
        )
    };
    format!(
        "[0:a:0]{chain}{same}[r1][r2];[1:a:0]{same}[o1][o2];[r1][o1]asdr[sdr];\
         [r2]{}[ref];[o2]{}[out]",
        meters("ref"),
        meters("out")
    )
}

/// Decodes `output` and compares it with `source` put through `chain`, which
/// has to be the `-af` value of the encode that wrote `output`.
pub fn measure(
    source: &Path,
    chain: Option<&str>,
    output: &Path,
    ffmpeg: &Path,
) -> Result<Measurement> {
    let mut cmd = ffmpeg_cmd(ffmpeg);
    cmd.args(["-hide_banner", "-nostats", "-i"]).arg(source);
    cmd.arg("-i").arg(output);
    cmd.args(["-filter_complex", &graph(chain)]);
    for label in ["[sdr]", "[ref]", "[out]"] {
        cmd.args(["-map", label, "-f", "null", "-"]);
    }
    let run = output_supervised(&mut cmd).context("Failed to run FFmpeg (verification)")?;
    let stderr = String::from_utf8_lossy(&run.stderr);
    if !run.status.success() {
        return Err(ffmpeg_failed("verification", &stderr));
    }
    parse(&stderr).ok_or_else(|| anyhow!("could not read FFmpeg's measurements"))
}

/// Reads the measurements out of ffmpeg's stderr.
fn parse(stderr: &str) -> Option<Measurement> {
    #[derive(Default, Clone, Copy)]
    struct Raw {
        samples: Option<f64>,
        lufs: Option<f64>,
        peak: Option<f64>,
    }
    fn number(text: &str) -> Option<f64> {
        text.split_whitespace().next()?.parse().ok()
    }

    let mut sides = [Raw::default(); 2];
    // The side whose ebur128 summary is being read: its values are on lines of
    // their own, without the filter's name.
    let mut current: Option<usize> = None;
    let mut sdr = None;
    for line in stderr.lines() {
        if let Some((_, rest)) = line.split_once("SDR ch") {
            // "SDR ch0: 26.07 dB"
            sdr = rest.split_once(':').and_then(|(_, v)| number(v));
            continue;
        }
        // Not `starts_with('[')`: a progress line has no newline of its own, and
        // the filter that reports first ends up behind it.
        let side = ["@ref ", "@out "].iter().position(|s| line.contains(s));
        if side.is_some() || line.starts_with('[') {
            if let (Some(i), Some((_, n))) = (side, line.split_once("Number of samples:")) {
                sides[i].samples = number(n);
            }
            current = side.filter(|_| line.contains("ebur128@"));
            continue;
        }
        let Some(i) = current else { continue };
        let line = line.trim_start();
        if let Some(v) = line.strip_prefix("I:") {
            sides[i].lufs = number(v);
        } else if let Some(v) = line.strip_prefix("Peak:") {
            sides[i].peak = number(v);
        }
    }

    let side = |raw: Raw| {
        Some(Side {
            secs: raw.samples? / f64::from(COMPARE_RATE_HZ),
            // ebur128 prints its -70 LUFS gate when nothing got past it.
            lufs: raw.lufs.filter(|l| *l > -69.9),
            peak_dbtp: raw.peak?,
        })
    };
    Some(Measurement {
        reference: side(sides[0])?,
        output: side(sides[1])?,
        sdr_db: sdr.filter(|s: &f64| !s.is_nan()),
    })
}

/// The batch's closing log line.
pub fn tally_line(checked: usize, flagged: usize) -> String {
    let noun = if checked == 1 { "file" } else { "files" };
    match flagged {
        0 => format!("Verify output: {checked} {noun} checked, no problems found"),
        n => format!("Verify output: {checked} {noun} checked, {n} with warnings (see above)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STDERR: &str = "\
[Parsed_asdr_8 @ 0001] SDR ch0: 26.0684 dB
[ebur128@ref @ 0002] Summary:

  Integrated loudness:
    I:         -16.5 LUFS
    Threshold: -27.0 LUFS

  Loudness range:
    LRA:         3.1 LU

  True peak:
    Peak:       -1.7 dBFS
[astats@ref @ 0003] Overall
[astats@ref @ 0003] Number of samples: 288720
[ebur128@out @ 0004] Summary:

  Integrated loudness:
    I:         -16.9 LUFS

  True peak:
    Peak:       -1.6 dBFS
[astats@out @ 0005] Number of samples: 288000
";

    fn side(secs: f64, lufs: f64, peak_dbtp: f64) -> Side {
        Side {
            secs,
            lufs: Some(lufs),
            peak_dbtp,
        }
    }

    fn good() -> Measurement {
        Measurement {
            reference: side(6.0, -16.5, -1.7),
            output: side(6.0, -16.9, -1.6),
            sdr_db: Some(26.0),
        }
    }

    #[test]
    fn parse_keeps_the_two_sides_apart() {
        let m = parse(STDERR).unwrap();
        assert_eq!(m.reference, side(6.015, -16.5, -1.7));
        assert_eq!(m.output, side(6.0, -16.9, -1.6));
        assert_eq!(m.sdr_db, Some(26.0684));
        assert_eq!(parse("nothing measured"), None);

        // As ffmpeg really prints it: behind an unterminated progress line.
        let glued = STDERR.replacen(
            "[ebur128@ref",
            "size=N/A time=00:00:06.00 speed= 108x    [ebur128@ref",
            1,
        );
        assert_eq!(parse(&glued), Some(m));
    }

    #[test]
    fn parse_handles_silence_and_lossless_copies() {
        let silent = STDERR
            .replace("26.0684", "nan")
            .replace("-16.5 LUFS", "-70.0 LUFS")
            .replace("-1.7 dBFS", "-inf dBFS");
        let m = parse(&silent).unwrap();
        assert_eq!(m.sdr_db, None);
        assert_eq!(m.reference.lufs, None);
        assert_eq!(m.reference.peak_dbtp, f64::NEG_INFINITY);

        let lossless = parse(&STDERR.replace("26.0684", "inf")).unwrap();
        assert_eq!(lossless.sdr_db, Some(f64::INFINITY));
        assert!(lossless.summary().contains("identical signal"));
    }

    #[test]
    fn a_normal_lossy_file_passes() {
        assert!(good().problems(OutputFormat::Mp3).is_empty());
        assert_eq!(
            good().summary(),
            "6.00 s, peak -1.6 dBTP, level -0.4 LU, SDR 26 dB"
        );
    }

    #[test]
    fn a_short_file_is_reported_and_adpcm_padding_is_not() {
        let mut m = good();
        m.output.secs = 5.9;
        assert_eq!(m.problems(OutputFormat::AdpcmWav).len(), 1);
        m.output.secs = 6.2;
        assert!(m.problems(OutputFormat::AdpcmWav).is_empty());
        assert_eq!(m.problems(OutputFormat::Ogg).len(), 1);
    }

    #[test]
    fn only_a_peak_the_encoder_raised_over_full_scale_is_reported() {
        let mut m = good();
        m.output.peak_dbtp = 0.3;
        assert!(m.problems(OutputFormat::Ogg)[0].contains("clip"));
        m.reference.peak_dbtp = 0.5;
        assert!(m.problems(OutputFormat::Ogg).is_empty());
    }

    #[test]
    fn lost_level_lost_signal_and_wrong_content_are_reported() {
        let mut m = good();
        m.output.lufs = Some(-22.0);
        assert!(m.problems(OutputFormat::Ogg)[0].contains("level"));

        let mut m = good();
        m.output.peak_dbtp = f64::NEG_INFINITY;
        assert_eq!(m.problems(OutputFormat::Ogg), ["it is silent"]);

        let mut m = good();
        m.sdr_db = Some(-3.0);
        assert!(m.problems(OutputFormat::Ogg)[0].contains("content"));
    }

    #[test]
    fn a_silent_take_is_not_a_fault() {
        // Opus decodes digital silence to noise near -90 dBFS: SDR -inf.
        let m = Measurement {
            reference: Side {
                secs: 1.0,
                lufs: None,
                peak_dbtp: f64::NEG_INFINITY,
            },
            output: Side {
                secs: 1.0,
                lufs: None,
                peak_dbtp: -90.6,
            },
            sdr_db: Some(f64::NEG_INFINITY),
        };
        assert!(m.problems(OutputFormat::Opus).is_empty());
    }

    #[test]
    fn the_graph_puts_the_chain_on_the_reference_only() {
        let g = graph(Some("volume=2dB"));
        assert!(g.starts_with("[0:a:0]volume=2dB,aresample"), "{g}");
        assert_eq!(g.matches("volume=2dB").count(), 1);
        assert!(!g.chars().any(char::is_whitespace), "{g}");
        assert!(graph(None).starts_with("[0:a:0]aresample"));
    }

    #[test]
    fn the_tally_counts_warnings() {
        assert_eq!(
            tally_line(1, 0),
            "Verify output: 1 file checked, no problems found"
        );
        assert!(tally_line(12, 2).contains("12 files checked, 2 with warnings"));
    }
}
