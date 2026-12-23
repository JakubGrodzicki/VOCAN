//! End-to-end / property-style tests for the full `process_single_file`
//! pipeline: real ffmpeg, synthetic fixtures, asserting measurable output
//! properties (format, loudness, finiteness) rather than byte-exact golden
//! files -- lossy encoders and loudnorm's internal EBU R128 implementation
//! aren't guaranteed bit-for-bit stable across ffmpeg versions, so pinning
//! exact bytes here would be brittle across environments.
//!
//! Gated behind `#[ignore]`, same as `tests/ffmpeg_integration.rs`. Run with:
//!
//!   cargo test --test pipeline_e2e -- --ignored

mod common;

use common::{
    ffmpeg_has_encoder, ffmpeg_path, read_wav_samples_f32, skip_if_no_ffmpeg, write_sine_wav,
    write_take_with_noise_floor_wav, write_take_with_pause_wav,
};
use std::path::Path;
use vocan::processing::process_single_file;
use vocan::types::{AddedSilence, OutputFormat, ProcessingOptions, SilencePad, SilenceThreshold};

/// Only the fields that differ from the shipped defaults are named here, so
/// this stays correct when a new option is added. `ProcessingOptions::default()`
/// is hand-written to mirror `AudioBatchApp::new` and is checked against it by
/// `processing_options_default_matches_the_ui_defaults` in src/app.rs.
fn base_opts() -> ProcessingOptions {
    ProcessingOptions {
        target_lufs: Some(-16.0),
        output_format: OutputFormat::Pcm24Wav,
        ..Default::default()
    }
}

#[test]
#[ignore]
fn output_matches_requested_format_and_extension() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();

    for &format in OutputFormat::all() {
        let codec = format.ffmpeg_codec();
        if !ffmpeg_has_encoder(codec) {
            eprintln!("SKIP {format:?}: ffmpeg has no '{codec}' encoder in this environment");
            continue;
        }

        let input_path = input_base.join("tone.wav");
        write_sine_wav(&input_path, 3.0, 44100, 440.0, 0.5);

        let mut opts = base_opts();
        opts.output_format = format;

        process_single_file(
            &input_path,
            &input_base,
            &output_base,
            &opts,
            &ffmpeg_path(),
        )
        .unwrap_or_else(|e| panic!("processing failed for {format:?}: {e}"));

        // Mirrors process_single_file's own output-path computation:
        // output_base.join(rel_path).with_extension(format.extension()).
        let output_path = output_base
            .join("tone.wav")
            .with_extension(format.extension());
        assert!(
            output_path.exists(),
            "missing output for {format:?} at {output_path:?}"
        );
    }
}

#[test]
#[ignore]
fn output_lufs_within_tolerance_of_target() {
    if skip_if_no_ffmpeg() {
        return;
    }
    use vocan::ffmpeg::measure_lufs;

    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input_path = input_base.join("tone.wav");
    write_sine_wav(&input_path, 5.0, 44100, 440.0, 0.5);

    let mut opts = base_opts();
    opts.target_lufs = Some(-16.0);
    opts.output_format = OutputFormat::Pcm24Wav; // lossless -> tight tolerance is fair

    process_single_file(
        &input_path,
        &input_base,
        &output_base,
        &opts,
        &ffmpeg_path(),
    )
    .expect("processing should succeed");

    let output_path = output_base.join("tone.wav");
    let measured = measure_lufs(&output_path, &ffmpeg_path())
        .expect("ffmpeg ok")
        .expect("measurable LUFS on output");
    assert!(
        (measured - (-16.0)).abs() < 0.5,
        "measured {measured} LUFS, expected ~-16.0"
    );
}

#[test]
#[ignore]
fn automixer_pipeline_produces_finite_non_clipping_output() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input_path = input_base.join("tone.wav");
    write_sine_wav(&input_path, 3.0, 44100, 440.0, 0.4);

    let mut opts = base_opts();
    opts.automixer = true;
    opts.automixer_spectral_gate = true;
    opts.automixer_expander = true;
    opts.output_format = OutputFormat::Pcm24Wav; // easy to read back with hound

    process_single_file(
        &input_path,
        &input_base,
        &output_base,
        &opts,
        &ffmpeg_path(),
    )
    .expect("automixer pipeline should succeed");

    let output_path = output_base.join("tone.wav");
    let samples = read_wav_samples_f32(&output_path);
    assert!(!samples.is_empty(), "output has no samples");
    assert!(
        samples.iter().all(|s| s.is_finite()),
        "output contains NaN/Inf"
    );
    assert!(
        samples.iter().all(|s| s.abs() <= 1.05),
        "output exceeds expected ceiling (clipping?)"
    );
}

/// Regression test for a bug where the Rust-DSP (Automixer) pipeline left
/// the output file at its internal 48kHz processing rate instead of
/// restoring the source's original sample rate, whenever normalization was
/// off or fell back past the Standard/Padded EBU R128 passes (see
/// `apply_norm_decision` in src/processing.rs). Uses a 44.1kHz source with
/// normalization disabled -- exactly the case that previously skipped `-ar`
/// entirely.
#[test]
#[ignore]
fn automixer_without_normalization_preserves_source_sample_rate() {
    if skip_if_no_ffmpeg() {
        return;
    }
    use vocan::ffmpeg::get_sample_rate;

    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input_path = input_base.join("tone.wav");
    write_sine_wav(&input_path, 2.0, 44100, 440.0, 0.4);

    let mut opts = base_opts();
    opts.target_lufs = None; // normalization off -- previously skipped `-ar` entirely
    opts.automixer = true;
    opts.automixer_spectral_gate = true;
    opts.output_format = OutputFormat::Pcm24Wav;

    process_single_file(
        &input_path,
        &input_base,
        &output_base,
        &opts,
        &ffmpeg_path(),
    )
    .expect("automixer pipeline without normalization should succeed");

    let output_path = output_base.join("tone.wav");
    let sr = get_sample_rate(&output_path, &ffmpeg_path()).expect("output sample rate");
    assert_eq!(
        sr, 44100,
        "expected output resampled back to source rate (44100), got {sr}"
    );
}

/// The Rust DSP stages take their sample rate as a parameter, so the pipeline
/// only forces 48kHz when a stage that genuinely requires it is enabled
/// (nnnoiseless or DeepFilterNet3). With neither on, a 44.1kHz source is
/// processed at 44.1kHz end to end and never round-trips through 48kHz.
///
/// This asserts the observable half of that: the output rate. The absence of
/// the intermediate resample is not visible in the output file itself, which
/// is exactly why the previous test above (which pins the same output rate for
/// a different reason) does not cover it.
#[test]
#[ignore]
fn automixer_at_source_rate_still_produces_correct_output_rate() {
    if skip_if_no_ffmpeg() {
        return;
    }
    use vocan::ffmpeg::get_sample_rate;

    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();

    // 22050 Hz: neither the source rate nor the old hard-coded DSP rate, so a
    // stray 48000 anywhere in the chain would show up plainly.
    for &(rate, nn) in &[(22050u32, false), (44100, false), (44100, true)] {
        let input_path = input_base.join(format!("tone_{rate}_{nn}.wav"));
        write_sine_wav(&input_path, 2.0, rate, 440.0, 0.4);

        let mut opts = base_opts();
        opts.automixer = true;
        opts.automixer_expander = true;
        // With nn = true the DSP must internally run at 48kHz (RNNoise
        // requires it) and still restore `rate` on the way out.
        opts.automixer_nn_dereverb = nn;
        opts.output_format = OutputFormat::Pcm24Wav;

        process_single_file(
            &input_path,
            &input_base,
            &output_base,
            &opts,
            &ffmpeg_path(),
        )
        .unwrap_or_else(|e| panic!("rate={rate} nn={nn} failed: {e}"));

        let output_path = output_base
            .join(format!("tone_{rate}_{nn}.wav"))
            .with_extension("wav");
        let sr = get_sample_rate(&output_path, &ffmpeg_path()).expect("output sample rate");
        assert_eq!(sr, rate, "rate={rate} nn={nn}: got output at {sr} Hz");
    }
}

#[test]
#[ignore]
fn automixer_toggle_combinations_do_not_error() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();

    // (spectral_gate, nn_dereverb, expander). DFN3 dereverb is intentionally
    // excluded from this combination matrix -- it shells out to an external
    // `deep-filter` binary/model that a CI runner won't have installed, and
    // this matrix is meant to run everywhere ffmpeg does. DFN3 has its own
    // dedicated, separately-gated tests in tests/dfn3_integration.rs. Spectral
    // gate and nnnoise are mutually exclusive in the app's own UI;
    // process_with_rust_dsp just checks spectral_gate first, so that pairing
    // is mirrored here.
    let combos: &[(bool, bool, bool)] = &[
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (false, false, true),
        (true, false, true),
        (false, true, true),
    ];

    for (i, &(sg, nn, exp)) in combos.iter().enumerate() {
        for eq in [true, false] {
            let input_path = input_base.join(format!("tone_{i}_{eq}.wav"));
            write_sine_wav(&input_path, 2.0, 48000, 300.0, 0.4);

            let mut opts = base_opts();
            opts.automixer = true;
            opts.automixer_spectral_gate = sg;
            opts.automixer_nn_dereverb = nn;
            opts.automixer_expander = exp;
            opts.automixer_adaptive_eq = eq;
            opts.output_format = OutputFormat::Pcm24Wav;

            process_single_file(
                &input_path,
                &input_base,
                &output_base,
                &opts,
                &ffmpeg_path(),
            )
            .unwrap_or_else(|e| panic!("combo sg={sg} nn={nn} exp={exp} eq={eq} failed: {e}"));
        }
    }
}

/// Measures what FFmpeg actually does with the fixed EQ's filters, one at a
/// time, on sines. Q is not defined the same way everywhere: FFmpeg uses the RBJ
/// definition and plugins vary, so the table this prints (`--nocapture`) is what
/// to compare against the plugin the values came from.
#[test]
#[ignore]
fn the_fixed_eq_filters_do_what_their_settings_say() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.wav");
    let output = dir.path().join("out.wav");

    let gain_db = |filter: &str, freq: f32| {
        write_sine_wav(&input, 2.0, 48000, freq, 0.1);
        let status = std::process::Command::new(ffmpeg_path())
            .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(&input)
            .args(["-af", filter, "-c:a", "pcm_f32le"])
            .arg(&output)
            .status()
            .unwrap();
        assert!(status.success(), "{filter}");
        let rms = |s: &[f32]| (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt();
        // The first second is left out: it holds the filter's settling time.
        let before = read_wav_samples_f32(&input);
        let after = read_wav_samples_f32(&output);
        20.0 * (rms(&after[48000..]) / rms(&before[48000..])).log10()
    };

    let hpf = "highpass=f=40:poles=2:width_type=q:width=1.0,highpass=f=40:poles=1";
    let low = "equalizer=f=310:width_type=q:width=0.339:g=-2.5";
    let high = "equalizer=f=2970:width_type=q:width=0.271:g=1.7";
    for (name, filter, f) in [
        ("HPF 40 Hz", hpf, 40.0f32),
        ("310 Hz -2.5 dB", low, 310.0),
        ("2970 Hz +1.7 dB", high, 2970.0),
    ] {
        let (half, at, double) = (
            gain_db(filter, f / 2.0),
            gain_db(filter, f),
            gain_db(filter, f * 2.0),
        );
        println!("{name}: f/2 {half:+.2} dB, f {at:+.2} dB, 2f {double:+.2} dB");
    }

    // 3rd-order Butterworth: -3 dB at the cutoff, close to -18 dB an octave down.
    assert!((gain_db(hpf, 40.0) + 3.0).abs() < 0.2);
    assert!((gain_db(hpf, 20.0) + 18.1).abs() < 0.5);
    assert!((gain_db(low, 310.0) + 2.5).abs() < 0.05);
    assert!((gain_db(high, 2970.0) - 1.7).abs() < 0.05);
}

#[test]
#[ignore]
fn the_adaptive_eq_reports_to_the_log_only_when_it_is_on() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();

    for eq in [true, false] {
        let input_path = input_base.join(format!("tone_{eq}.wav"));
        write_sine_wav(&input_path, 2.0, 48000, 300.0, 0.4);

        let (tx, rx) = std::sync::mpsc::channel();
        let mut opts = base_opts();
        opts.automixer = true;
        opts.automixer_adaptive_eq = eq;
        opts.output_format = OutputFormat::Pcm24Wav;
        opts.log = Some(tx);
        process_single_file(
            &input_path,
            &input_base,
            &output_base,
            &opts,
            &ffmpeg_path(),
        )
        .unwrap();

        let mentioned = rx.try_iter().any(|m| match m {
            vocan::types::AppMsg::Log(line) => line.contains("adaptive EQ"),
            _ => false,
        });
        assert_eq!(mentioned, eq);
    }
}

/// The old fixed Voice EQ had a 10 kHz band, above Nyquist for anything under
/// 20 kHz, and failed the whole file on it.
#[test]
#[ignore]
fn automixer_handles_low_sample_rate_sources() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();

    for sample_rate in [8_000, 16_000] {
        for eq in [true, false] {
            let input_path = input_base.join(format!("tone_{sample_rate}_{eq}.wav"));
            write_sine_wav(&input_path, 2.0, sample_rate, 300.0, 0.4);

            let mut opts = base_opts();
            opts.automixer = true;
            opts.automixer_adaptive_eq = eq;
            opts.output_format = OutputFormat::Pcm24Wav;

            process_single_file(
                &input_path,
                &input_base,
                &output_base,
                &opts,
                &ffmpeg_path(),
            )
            .unwrap_or_else(|e| panic!("{sample_rate} Hz eq={eq} failed: {e}"));
        }
    }
}

/// The Automixer's scratch WAV comes from hound, which labels a single channel
/// front left. A player takes that literally and plays the file in the left ear
/// only, and an encoder without that layout (ADPCM) makes the file stereo, so the
/// label must not reach the output.
#[test]
#[ignore]
fn automixer_output_is_mono_and_not_front_left() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input_path = input_base.join("tone.wav");
    write_sine_wav(&input_path, 3.0, 48000, 440.0, 0.5);

    for target_lufs in [Some(-16.0), None] {
        for &format in OutputFormat::all() {
            let codec = format.ffmpeg_codec();
            if !ffmpeg_has_encoder(codec) {
                eprintln!("SKIP {format:?}: ffmpeg has no '{codec}' encoder in this environment");
                continue;
            }
            let mut opts = base_opts();
            opts.automixer = true;
            opts.target_lufs = target_lufs;
            opts.output_format = format;
            process_single_file(
                &input_path,
                &input_base,
                &output_base,
                &opts,
                &ffmpeg_path(),
            )
            .unwrap_or_else(|e| panic!("processing failed for {format:?}: {e}"));

            let output_path = output_base
                .join("tone.wav")
                .with_extension(format.extension());
            let probe = std::process::Command::new(ffmpeg_path())
                .args(["-hide_banner", "-i"])
                .arg(&output_path)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&probe.stderr).into_owned();
            let stream = stderr
                .lines()
                .find(|line| line.contains("Audio:"))
                .unwrap_or_else(|| panic!("no audio stream for {format:?}: {stderr}"));
            println!("{format:?} lufs={target_lufs:?}: {}", stream.trim());
            assert!(
                stream.contains(" mono,"),
                "{format:?} lufs={target_lufs:?} is not mono: {stream}"
            );

            // Read from the header itself, so this does not rest on how FFmpeg
            // chooses to print it. 4 is SPEAKER_FRONT_CENTER.
            if format == OutputFormat::Pcm24Wav {
                let bytes = std::fs::read(&output_path).unwrap();
                assert_eq!(&bytes[12..16], b"fmt ");
                assert_eq!(u16::from_le_bytes([bytes[20], bytes[21]]), 0xFFFE);
                let mask = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]);
                assert_eq!(mask, 4, "lufs={target_lufs:?}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Silence trim
// ---------------------------------------------------------------------------

/// Runs one fixture through the pipeline and returns the output's length in
/// seconds, measured from the samples actually written.
fn processed_secs(
    opts: &ProcessingOptions,
    name: &str,
    sample_rate: u32,
    write_fixture: impl FnOnce(&Path),
) -> f32 {
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input_path = input_base.join(format!("{name}.wav"));
    write_fixture(&input_path);

    process_single_file(&input_path, &input_base, &output_base, opts, &ffmpeg_path())
        .unwrap_or_else(|e| panic!("{name} failed: {e}"));

    let out = output_base
        .join(format!("{name}.wav"))
        .with_extension(opts.output_format.extension());
    read_wav_samples_f32(&out).len() as f32 / sample_rate as f32
}

/// 1 s lead, 0.5 s of line, a 0.5 s beat, 0.5 s of line, 1 s tail = 3.5 s.
/// Trimmed at the ends only, it must come back as 1.5 s.
fn take_with_pause(path: &Path) {
    write_take_with_pause_wav(path, 1.0, 0.5, 0.5, 1.0, 48000, 440.0, 0.5);
}

/// Isolates the trim: no normalization (which cannot change length anyway) and
/// no clean-up, so the only thing acting on the duration is the trim itself.
fn trim_only_opts() -> ProcessingOptions {
    ProcessingOptions {
        target_lufs: None,
        trim_silence: true,
        output_format: OutputFormat::Pcm24Wav,
        ..Default::default()
    }
}

#[test]
#[ignore]
fn trim_silence_cuts_the_ends_and_keeps_the_pause_inside_the_line() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // This is the test the feature exists for. The obvious one-filter
    // `silenceremove` recipe (start_periods=1 + a positive stop_periods) passes
    // a "did it get shorter?" check and fails this one: on this exact fixture
    // it returns ~0.8s, having cut the take at the 0.5s beat and discarded the
    // second half of the line. The answer has to be ~1.5s -- both words and the
    // beat between them -- not 3.5s and not 1.0s.
    let trimmed = processed_secs(&trim_only_opts(), "trimmed", 48000, take_with_pause);
    assert!(
        (trimmed - 1.5).abs() < 0.12,
        "expected ~1.5s (0.5 + 0.5 pause + 0.5), got {trimmed:.3}s -- under ~1.1s \
         the pause inside the line was cut out, or the take was truncated at it"
    );

    let mut opts = trim_only_opts();
    opts.trim_silence = false;
    let untouched = processed_secs(&opts, "untouched", 48000, take_with_pause);
    assert!(
        (untouched - 3.5).abs() < 0.05,
        "with the trim off nothing should be removed, got {untouched:.3}s"
    );
}

#[test]
#[ignore]
fn trim_silence_works_from_the_end_of_the_automixer_chain() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // With Clean up on, the trim is spliced onto the end of the pass-2 filter
    // chain rather than the front of the de-esser pass, so that the threshold
    // judges the denoised signal. It still has to trim the same ends by the
    // same amount -- the option means one thing regardless of what else is on.
    let mut opts = trim_only_opts();
    opts.automixer = true;
    opts.automixer_spectral_gate = true;

    let trimmed = processed_secs(&opts, "automixer_trimmed", 48000, take_with_pause);
    assert!(
        (trimmed - 1.5).abs() < 0.12,
        "expected ~1.5s through the Automixer path, got {trimmed:.3}s"
    );
}

#[test]
#[ignore]
fn the_threshold_preset_decides_whether_a_noisy_take_is_trimmed_at_all() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // The whole justification for the preset existing. The "silence" here is a
    // real room floor at -38 dB RMS (-33 dB peak), not digital zero: it sits *above* the
    // Recommended threshold, so that preset can find no silence and correctly
    // trims nothing. Hard sits below the floor and trims properly.
    //
    // On a fixture made of digital silence every preset behaves identically,
    // which is why this test needs its own fixture.
    let noisy = |path: &Path| {
        write_take_with_noise_floor_wav(path, 1.0, 0.5, 0.5, 1.0, 48000, 440.0, 0.5, -38.0)
    };

    let mut opts = trim_only_opts();
    opts.trim_silence_threshold = SilenceThreshold::Recommended;
    let untrimmed = processed_secs(&opts, "noisy_recommended", 48000, noisy);
    assert!(
        (untrimmed - 3.5).abs() < 0.1,
        "a -38 dB floor is louder than the -45 dB threshold, so nothing should be \
         trimmed; got {untrimmed:.3}s"
    );

    opts.trim_silence_threshold = SilenceThreshold::Hard;
    let trimmed = processed_secs(&opts, "noisy_hard", 48000, noisy);
    assert!(
        (trimmed - 1.5).abs() < 0.15,
        "Hard (-32 dB) sits below the floor and should trim it; got {trimmed:.3}s"
    );
}

#[test]
#[ignore]
fn the_pad_preset_leaves_the_amount_of_silence_it_advertises() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // Tight is an exact cut; Medium keeps 0.5s at each end, so 1.0s more in
    // total. The mapping runs through `start_silence`, which also has to
    // cancel out the filter's 50ms detection window -- if that cancellation is
    // ever dropped, Tight starts biting the onset and this gap changes.
    let mut opts = trim_only_opts();
    opts.trim_silence_pad = SilencePad::Tight;
    let tight = processed_secs(&opts, "pad_tight", 48000, take_with_pause);

    opts.trim_silence_pad = SilencePad::Medium;
    let medium = processed_secs(&opts, "pad_medium", 48000, take_with_pause);

    assert!(
        (medium - tight - 1.0).abs() < 0.1,
        "Medium should leave 0.5s at each end, i.e. 1.0s more than Tight; got \
         {tight:.3}s vs {medium:.3}s"
    );
}

#[test]
#[ignore]
fn the_pad_preset_is_a_ceiling_and_never_invents_silence() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // A take that only has 0.2s of dead air at each end, asked to keep 1s.
    // The filter keeps what is there and stops -- it cannot pad a file out to
    // the requested length, and anyone who reads "Long (1 s)" as a promise of
    // one second would file this as a bug.
    let short_ends =
        |path: &Path| write_take_with_pause_wav(path, 0.2, 0.5, 0.5, 0.2, 48000, 440.0, 0.5);

    let mut opts = trim_only_opts();
    opts.trim_silence_pad = SilencePad::Long;
    let kept = processed_secs(&opts, "pad_ceiling", 48000, short_ends);
    assert!(
        (kept - 1.9).abs() < 0.06,
        "the file is 1.9s and has less silence than Long asks to keep, so it should \
         come back whole; got {kept:.3}s"
    );
}

#[test]
#[ignore]
fn trim_silence_leaves_a_take_with_no_dead_air_alone() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // A trim that quietly shaves the onset off every clean take would never
    // show up in the tests above, and would be audible on plosives.
    let secs = processed_secs(&trim_only_opts(), "tone", 48000, |path| {
        write_sine_wav(path, 2.0, 48000, 440.0, 0.5)
    });
    assert!(
        (secs - 2.0).abs() < 0.02,
        "a take with no silence at either end must come back whole, got {secs:.3}s"
    );
}

#[test]
#[ignore]
fn trim_silence_reports_a_fully_silent_file_instead_of_writing_an_empty_one() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // Everything below the threshold means nothing would survive the trim.
    // Writing a valid, empty audio file would look exactly like a successful
    // conversion until someone played it.
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input_path = input_base.join("silent.wav");
    common::write_silence_wav(&input_path, 2.0, 48000);

    let mut opts = trim_only_opts();
    opts.automixer = true;
    opts.automixer_spectral_gate = true;

    let err = process_single_file(
        &input_path,
        &input_base,
        &output_base,
        &opts,
        &ffmpeg_path(),
    )
    .expect_err("a file that trims down to nothing must be reported, not published");
    let msg = err.to_string();
    assert!(msg.contains("Trim silence threshold"), "unhelpful: {msg}");
    assert!(msg.contains("digital silence"), "unhelpful: {msg}");
    assert!(
        !output_base.join("silent.wav").exists(),
        "nothing should have been written"
    );
}

#[test]
#[ignore]
fn the_threshold_judges_peaks_so_a_quiet_ending_survives() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // A loud second, then half a second that peaks 1.5 dB over the threshold
    // (RMS 1.5 dB under it), the way a word dies away. Judged by RMS, the
    // ending is cut off; the dead air around the line goes either way.
    let secs = processed_secs(&trim_only_opts(), "quiet_ending", 48000, |path| {
        let tone = |secs: f32, amplitude: f32| {
            (0..(secs * 48000.0) as usize).map(move |i| {
                amplitude * (std::f32::consts::TAU * 440.0 * i as f32 / 48000.0).sin()
            })
        };
        let samples: Vec<f32> = tone(1.0, 0.0)
            .chain(tone(1.0, 0.3))
            .chain(tone(0.5, 10f32.powf(-43.5 / 20.0)))
            .chain(tone(1.0, 0.0))
            .collect();
        common::write_f32_wav(path, &samples, 48000);
    });
    assert!((secs - 1.5).abs() < 0.03, "kept {secs:.3} s of 1.5 s");
}

#[test]
#[ignore]
fn a_take_too_quiet_for_the_threshold_is_an_error_in_every_format() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // Peaks 1 dB under the -45 dB threshold: the trim removes all of it.
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input_path = input_base.join("quiet.wav");
    common::write_sine_wav(&input_path, 2.0, 48000, 440.0, 10f32.powf(-46.0 / 20.0));

    for &format in OutputFormat::all() {
        for target_lufs in [None, Some(-16.0)] {
            let opts = ProcessingOptions {
                target_lufs,
                output_format: format,
                ..trim_only_opts()
            };
            let err = process_single_file(
                &input_path,
                &input_base,
                &output_base,
                &opts,
                &ffmpeg_path(),
            )
            .expect_err("an empty result must be an error");
            let msg = err.to_string();
            assert!(
                msg.contains("Trim silence threshold"),
                "{format:?}/{target_lufs:?}: {msg}"
            );
            assert_eq!(
                std::fs::read_dir(&output_base).unwrap().count(),
                0,
                "{format:?}/{target_lufs:?}: nothing may be left behind"
            );
        }
    }
}

#[test]
#[ignore]
fn the_automixer_guard_neither_passes_an_empty_file_nor_rejects_a_good_one() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // Clean up adds 4 dB before the trim, less 2 dB at 440 Hz and 2 dB more at
    // 3 kHz. A 440 Hz tone at -50 dB therefore ends up under the -45 dB
    // threshold and a 3 kHz one at -49 dB over it.
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let opts = ProcessingOptions {
        automixer: true,
        ..trim_only_opts()
    };
    let go = |name: &str, freq: f32, peak_db: f32| {
        let input = input_base.join(name);
        common::write_sine_wav(&input, 2.0, 48000, freq, 10f32.powf(peak_db / 20.0));
        process_single_file(&input, &input_base, &output_base, &opts, &ffmpeg_path())
    };

    go("empty.wav", 440.0, -50.0).expect_err("nothing survives the trim");
    assert!(!output_base.join("empty.wav").exists());

    go("good.wav", 3000.0, -49.0).expect("this one survives the trim");
    let secs = common::wav_secs(&output_base.join("good.wav"));
    assert!((secs - 2.0).abs() < 0.1, "kept {secs} s");
}

/// Writes a 16-bit stereo WAV whose two channels carry the same sine
/// (a "dual-mono" file, which is what most stereo voice recordings are).
fn write_dual_mono_wav(path: &Path, secs: f32, sample_rate: u32, freq: f32, amp: f32) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    let n = (secs * sample_rate as f32) as usize;
    for i in 0..n {
        let t = i as f32 / sample_rate as f32;
        let s = ((2.0 * std::f32::consts::PI * freq * t).sin() * amp * i16::MAX as f32) as i16;
        w.write_sample(s).unwrap();
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();
}

/// The audio line of `ffmpeg -i <file>`, e.g.
/// `Audio: opus, 48000 Hz, mono, fltp`.
fn audio_stream_line(path: &Path) -> String {
    let out = std::process::Command::new(ffmpeg_path())
        .args(["-hide_banner", "-nostdin", "-i"])
        .arg(path)
        .output()
        .expect("run ffmpeg");
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .find(|l| l.contains("Audio:"))
        .unwrap_or_default()
        .to_owned()
}

/// Every OGG Constant option must encode, land near the bitrate its label states, and
/// give a larger file than the option below it. A mono 48 kHz source with
/// pauses, like a dubbing take: the pauses are what made libvorbis's
/// average-only mode undershoot, and `-q:a -1` once made the 36 kbps option
/// bigger than 48 kbps.
#[test]
#[ignore]
fn ogg_files_match_the_selected_bitrate_and_grow_with_it() {
    use common::{noise_at_dbfs, write_f32_wav};

    if skip_if_no_ffmpeg() {
        return;
    }
    if !ffmpeg_has_encoder("libvorbis") {
        eprintln!("SKIP: ffmpeg has no 'libvorbis' encoder in this environment");
        return;
    }

    const SR: u32 = 48_000;
    const SECS: f64 = 20.0;
    let mut samples = Vec::new();
    for i in 0..10u32 {
        samples.extend(noise_at_dbfs((SR as f32 * 1.4) as usize, -20.0, i + 1));
        samples.extend(std::iter::repeat_n(0.0, (SR as f32 * 0.6) as usize));
    }

    let mut last_size = 0;
    for &kbps in OutputFormat::Ogg.bitrate_options() {
        let dir = tempfile::tempdir().unwrap();
        let input_base = dir.path().join("in");
        let output_base = dir.path().join("out");
        std::fs::create_dir_all(&input_base).unwrap();
        let input_path = input_base.join("take.wav");
        write_f32_wav(&input_path, &samples, SR);

        let mut opts = base_opts();
        opts.output_format = OutputFormat::Ogg;
        opts.ogg_mode = vocan::types::OggMode::Constant;
        opts.bitrate_kbps = kbps;

        process_single_file(
            &input_path,
            &input_base,
            &output_base,
            &opts,
            &ffmpeg_path(),
        )
        .unwrap_or_else(|e| panic!("{kbps} kbps: processing failed: {e}"));

        let size = std::fs::metadata(output_base.join("take.ogg"))
            .unwrap()
            .len();
        let actual = size as f64 * 8.0 / SECS / 1000.0;
        assert!(
            (actual - kbps as f64).abs() <= kbps as f64 * 0.15,
            "{kbps} kbps option gave {actual:.1} kbps"
        );
        assert!(
            size > last_size,
            "{kbps} kbps: {size} B is not above the option below it ({last_size} B)"
        );
        last_size = size;
    }
}

/// Every OGG Variable quality must encode and give a larger file than the one
/// below it, and the bitrate the batch log reports must be the file's size over
/// the *output's* length -- with the trim on, that is shorter than the source.
#[test]
#[ignore]
fn ogg_variable_grows_with_quality_and_reports_the_output_bitrate() {
    use common::{noise_at_dbfs, write_f32_wav};
    use vocan::ffmpeg::get_duration;
    use vocan::processing::ogg_bitrate_kbps;
    use vocan::types::OggMode;

    if skip_if_no_ffmpeg() {
        return;
    }
    if !ffmpeg_has_encoder("libvorbis") {
        eprintln!("SKIP: ffmpeg has no 'libvorbis' encoder in this environment");
        return;
    }

    const SR: u32 = 48_000;
    let mut samples = vec![0.0; SR as usize * 2];
    for i in 0..6u32 {
        samples.extend(noise_at_dbfs((SR as f32 * 1.4) as usize, -20.0, i + 1));
        samples.extend(std::iter::repeat_n(0.0, (SR as f32 * 0.6) as usize));
    }
    samples.extend(std::iter::repeat_n(0.0, SR as usize * 2));

    let mut last_size = 0;
    for &q in OggMode::quality_options() {
        let dir = tempfile::tempdir().unwrap();
        let input_base = dir.path().join("in");
        let output_base = dir.path().join("out");
        std::fs::create_dir_all(&input_base).unwrap();
        let input_path = input_base.join("take.wav");
        write_f32_wav(&input_path, &samples, SR);

        let mut opts = base_opts();
        opts.output_format = OutputFormat::Ogg;
        opts.ogg_mode = OggMode::Variable;
        opts.ogg_quality = q;
        opts.trim_silence = true;

        process_single_file(
            &input_path,
            &input_base,
            &output_base,
            &opts,
            &ffmpeg_path(),
        )
        .unwrap_or_else(|e| panic!("q{q}: processing failed: {e}"));

        let out = output_base.join("take.ogg");
        let size = std::fs::metadata(&out).unwrap().len();
        assert!(
            size > last_size,
            "q{q}: {size} B is not above the quality below it ({last_size} B)"
        );
        last_size = size;

        let secs = get_duration(&out, &ffmpeg_path()).expect("output duration") as f64;
        let source_secs = samples.len() as f64 / SR as f64;
        assert!(
            secs < source_secs - 1.0,
            "q{q}: the trim did not shorten the file"
        );
        // The reported rate leaves out the header pages (a few KB of codebooks
        // in every file), and nothing else.
        let whole_file = size as f64 * 8.0 / secs / 1000.0;
        let reported = ogg_bitrate_kbps(&out).expect("bitrate of an Ogg Vorbis file");
        let header_bytes = (whole_file - reported) * 1000.0 * secs / 8.0;
        assert!(
            (1_000.0..=8_000.0).contains(&header_bytes),
            "q{q}: reported {reported:.2} kbps against {whole_file:.2} for the whole file              ({header_bytes:.0} B of headers)"
        );
    }
}

/// A one-second line and a twenty-second one made of the same material must
/// report about the same bitrate: the Vorbis setup header, a few KB in every
/// file, would otherwise make every short line look far more expensive.
#[test]
#[ignore]
fn ogg_variable_bitrate_does_not_depend_on_the_line_length() {
    use common::{noise_at_dbfs, write_f32_wav};
    use vocan::processing::ogg_bitrate_kbps;
    use vocan::types::OggMode;

    if skip_if_no_ffmpeg() {
        return;
    }
    if !ffmpeg_has_encoder("libvorbis") {
        eprintln!("SKIP: ffmpeg has no 'libvorbis' encoder in this environment");
        return;
    }

    const SR: u32 = 48_000;
    let cycle: Vec<f32> = noise_at_dbfs((SR as f32 * 0.7) as usize, -20.0, 7)
        .into_iter()
        .chain(std::iter::repeat_n(0.0, (SR as f32 * 0.3) as usize))
        .collect();

    let kbps_of = |cycles: usize| {
        let dir = tempfile::tempdir().unwrap();
        let input_base = dir.path().join("in");
        let output_base = dir.path().join("out");
        std::fs::create_dir_all(&input_base).unwrap();
        let input_path = input_base.join("line.wav");
        write_f32_wav(&input_path, &cycle.repeat(cycles), SR);

        let mut opts = base_opts();
        opts.output_format = OutputFormat::Ogg;
        opts.ogg_mode = OggMode::Variable;
        opts.ogg_quality = 4;
        process_single_file(
            &input_path,
            &input_base,
            &output_base,
            &opts,
            &ffmpeg_path(),
        )
        .unwrap_or_else(|e| panic!("{cycles} s: processing failed: {e}"));
        ogg_bitrate_kbps(&output_base.join("line.ogg")).expect("bitrate")
    };

    let short = kbps_of(1);
    let long = kbps_of(20);
    assert!(
        (short - long).abs() <= long * 0.15,
        "a 1 s line reads {short:.1} kbps, a 20 s line {long:.1} kbps"
    );
}

/// Opus accepts only 8/12/16/24/48 kHz and is always written as mono. A 44.1 kHz
/// stereo source must come out as `opus, 48000 Hz, mono` -- without the forced
/// rate FFmpeg refuses to open the encoder -- and the downmix, which sits in the
/// measured filter prefix, must leave the loudness on target and the peak
/// below full scale in both pipelines.
#[test]
#[ignore]
fn opus_from_a_stereo_44khz_source_is_48khz_mono_and_on_target() {
    use vocan::ffmpeg::{get_file_stats, measure_peak_dbfs};

    if skip_if_no_ffmpeg() {
        return;
    }
    if !ffmpeg_has_encoder("libopus") {
        eprintln!("SKIP: ffmpeg has no 'libopus' encoder in this environment");
        return;
    }

    for (automixer, target_lufs) in [
        (false, Some(-16.0)),
        (true, Some(-16.0)),
        (false, None),
        (true, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let input_base = dir.path().join("in");
        let output_base = dir.path().join("out");
        std::fs::create_dir_all(&input_base).unwrap();
        let input_path = input_base.join("tone.wav");
        write_dual_mono_wav(&input_path, 5.0, 44100, 440.0, 0.3);

        let mut opts = base_opts();
        opts.output_format = OutputFormat::Opus;
        opts.bitrate_kbps = 32;
        opts.automixer = automixer;
        opts.target_lufs = target_lufs;

        process_single_file(
            &input_path,
            &input_base,
            &output_base,
            &opts,
            &ffmpeg_path(),
        )
        .unwrap_or_else(|e| panic!("automixer={automixer}: processing failed: {e}"));

        let out = output_base.join("tone.opus");
        let line = audio_stream_line(&out);
        assert!(
            line.contains("opus") && line.contains("48000 Hz") && line.contains("mono"),
            "automixer={automixer}: unexpected stream: {line}"
        );

        // Without a LUFS target nothing normalizes the level, so only the
        // stream shape is meaningful.
        if let Some(target) = target_lufs {
            let stats = get_file_stats(&out, &ffmpeg_path(), target, -1.5, None)
                .expect("ffmpeg ok")
                .expect("stats for a 5s tone");
            let lufs: f32 = stats.input_i.parse().expect("integrated loudness");
            assert!(
                (lufs - target).abs() < 1.5,
                "automixer={automixer}: loudness {lufs} LUFS is off the {target} target"
            );
        }
        // Checked with and without a target. The compressor's makeup used to be
        // `makeup=4`, which FFmpeg reads as a factor (+12 dB), and it put this
        // tone on 0 dBFS whenever nothing normalized it afterwards.
        let peak = measure_peak_dbfs(&out, &ffmpeg_path(), None).expect("peak");
        assert!(peak < 0.0, "automixer={automixer}: peak {peak} dBFS clips");
    }
}

/// Every format is written mono, in both pipelines. VOCAN is for dubbing takes;
/// a stereo source (here dual-mono, as most stereo voice recordings are) is
/// downmixed in the measured filter prefix.
#[test]
#[ignore]
fn every_format_is_written_mono_from_a_stereo_source() {
    if skip_if_no_ffmpeg() {
        return;
    }
    for &format in OutputFormat::all() {
        if !ffmpeg_has_encoder(format.ffmpeg_codec()) {
            continue;
        }
        for automixer in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let input_base = dir.path().join("in");
            let output_base = dir.path().join("out");
            std::fs::create_dir_all(&input_base).unwrap();
            let input_path = input_base.join("tone.wav");
            write_dual_mono_wav(&input_path, 4.0, 48000, 440.0, 0.3);

            let mut opts = base_opts();
            opts.output_format = format;
            opts.bitrate_kbps = format.default_bitrate();
            opts.automixer = automixer;
            opts.target_lufs = None;
            process_single_file(
                &input_path,
                &input_base,
                &output_base,
                &opts,
                &ffmpeg_path(),
            )
            .unwrap_or_else(|e| panic!("{format:?} automixer={automixer}: {e}"));

            let out = output_base.join(format!("tone.{}", format.extension()));
            let line = audio_stream_line(&out);
            assert!(
                line.contains("mono"),
                "{format:?} automixer={automixer}: {line}"
            );
        }
    }
}

/// OGG Constant 36 kbps from a 48 kHz stereo source. libvorbis's minimum for
/// stereo at 44.1/48 kHz is 45 kbps, so before the forced downmix this failed
/// without the Automixer, which keeps the source's channels.
#[test]
#[ignore]
fn ogg_constant_36_kbps_encodes_from_a_stereo_source() {
    use vocan::types::OggMode;

    if skip_if_no_ffmpeg() {
        return;
    }
    if !ffmpeg_has_encoder("libvorbis") {
        eprintln!("SKIP: ffmpeg has no 'libvorbis' encoder in this environment");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input_path = input_base.join("tone.wav");
    write_dual_mono_wav(&input_path, 3.0, 48000, 440.0, 0.3);

    let mut opts = base_opts();
    opts.output_format = OutputFormat::Ogg;
    opts.ogg_mode = OggMode::Constant;
    opts.bitrate_kbps = 36;
    opts.automixer = false;
    process_single_file(
        &input_path,
        &input_base,
        &output_base,
        &opts,
        &ffmpeg_path(),
    )
    .expect("36 kbps Constant must encode once the source is downmixed");
}

/// OGG Constant 128 kbps from a 16 kHz source: libvorbis allows at most about
/// 100 kbps for mono there. The file fails, and the error says what to pick,
/// instead of FFmpeg's bare "error while opening encoder".
#[test]
#[ignore]
fn ogg_constant_over_the_libvorbis_limit_fails_with_a_readable_error() {
    use vocan::types::OggMode;

    if skip_if_no_ffmpeg() {
        return;
    }
    if !ffmpeg_has_encoder("libvorbis") {
        eprintln!("SKIP: ffmpeg has no 'libvorbis' encoder in this environment");
        return;
    }
    for (automixer, target_lufs) in [(false, None), (false, Some(-16.0)), (true, None)] {
        let dir = tempfile::tempdir().unwrap();
        let input_base = dir.path().join("in");
        let output_base = dir.path().join("out");
        std::fs::create_dir_all(&input_base).unwrap();
        let input_path = input_base.join("tone.wav");
        write_dual_mono_wav(&input_path, 3.0, 16000, 440.0, 0.3);

        let mut opts = base_opts();
        opts.output_format = OutputFormat::Ogg;
        opts.ogg_mode = OggMode::Constant;
        opts.bitrate_kbps = 128;
        opts.automixer = automixer;
        opts.target_lufs = target_lufs;
        let err = process_single_file(
            &input_path,
            &input_base,
            &output_base,
            &opts,
            &ffmpeg_path(),
        )
        .expect_err("libvorbis refuses 128 kbps mono at 16 kHz")
        .to_string();
        assert!(
            err.contains("16000 Hz") && err.contains("100 kbps"),
            "automixer={automixer} target={target_lufs:?}: {err}"
        );
        assert!(
            !output_base.join("tone.ogg").exists(),
            "nothing should have been written"
        );
    }
}

/// libvorbis has no constant bitrate above 50 kHz at all. A 96 kHz studio
/// source with OGG Constant fails with a message that says so, in both
/// pipelines (the Automixer restores the source rate at the encode).
#[test]
#[ignore]
fn ogg_constant_from_a_96khz_source_fails_with_a_readable_error() {
    use vocan::types::OggMode;

    if skip_if_no_ffmpeg() {
        return;
    }
    if !ffmpeg_has_encoder("libvorbis") {
        eprintln!("SKIP: ffmpeg has no 'libvorbis' encoder in this environment");
        return;
    }
    for automixer in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let input_base = dir.path().join("in");
        let output_base = dir.path().join("out");
        std::fs::create_dir_all(&input_base).unwrap();
        let input_path = input_base.join("tone.wav");
        write_dual_mono_wav(&input_path, 2.0, 96000, 440.0, 0.3);

        let mut opts = base_opts();
        opts.output_format = OutputFormat::Ogg;
        opts.ogg_mode = OggMode::Constant;
        opts.bitrate_kbps = 64;
        opts.automixer = automixer;
        let err = process_single_file(
            &input_path,
            &input_base,
            &output_base,
            &opts,
            &ffmpeg_path(),
        )
        .expect_err("libvorbis has no CBR at 96 kHz")
        .to_string();
        assert!(
            err.contains("96000 Hz") && err.contains("Variable"),
            "automixer={automixer}: {err}"
        );
    }
}

// ---------------------------------------------------------------------------
// High and low pass
// ---------------------------------------------------------------------------

/// Runs one 48 kHz tone through the pipeline and returns its gain in dB,
/// without the first second, which holds the filters' settling time.
fn tone_gain_db(freq: f32, opts: ProcessingOptions) -> f32 {
    let dir = tempfile::tempdir().unwrap();
    let (input_base, output_base) = (dir.path().join("in"), dir.path().join("out"));
    std::fs::create_dir_all(&input_base).unwrap();
    let input = input_base.join("tone.wav");
    write_sine_wav(&input, 3.0, 48000, freq, 0.25);
    process_single_file(&input, &input_base, &output_base, &opts, &ffmpeg_path()).unwrap();
    let before = read_wav_samples_f32(&input);
    let after = read_wav_samples_f32(&output_base.join("tone.wav"));
    20.0 * (common::rms(&after[48000..]) / common::rms(&before[48000..])).log10()
}

#[test]
#[ignore]
fn the_high_and_low_pass_cut_where_the_sliders_say() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let filtered = || ProcessingOptions {
        high_pass_hz: Some(80.0),
        low_pass_hz: Some(16_000.0),
        output_format: OutputFormat::Pcm24Wav,
        ..Default::default()
    };
    // -3 dB at both cutoffs, 18 dB per octave below the high pass, and the
    // voice left alone.
    for (freq, expected, tolerance) in [
        (40.0, -18.1, 0.5),
        (80.0, -3.0, 0.2),
        (300.0, 0.0, 0.1),
        (1000.0, 0.0, 0.1),
        (8000.0, 0.0, 0.1),
        (16_000.0, -3.0, 0.2),
    ] {
        let gain = tone_gain_db(freq, filtered());
        assert!(
            (gain - expected).abs() < tolerance,
            "{freq} Hz: {gain:+.2} dB, expected {expected:+.1}"
        );
    }
    // Off means off.
    let off = ProcessingOptions::default();
    assert!(tone_gain_db(40.0, off).abs() < 0.01);
}

#[test]
#[ignore]
fn a_lower_high_pass_lets_through_what_the_automixers_own_would_cut() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let gain = |high_pass_hz| {
        tone_gain_db(
            30.0,
            ProcessingOptions {
                automixer: true,
                automixer_adaptive_eq: false,
                high_pass_hz,
                output_format: OutputFormat::Pcm24Wav,
                ..Default::default()
            },
        )
    };
    let (own, set) = (gain(None), gain(Some(10.0)));
    assert!(
        set > own + 3.0,
        "own {own:+.1} dB, set to 10 Hz {set:+.1} dB"
    );
}

#[test]
#[ignore]
fn a_low_pass_above_what_the_file_can_hold_changes_nothing() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (input_base, output_base) = (dir.path().join("in"), dir.path().join("out"));
    std::fs::create_dir_all(&input_base).unwrap();
    for sample_rate in [8_000, 22_050, 32_000] {
        let input = input_base.join(format!("{sample_rate}.wav"));
        write_sine_wav(&input, 1.0, sample_rate, 1000.0, 0.5);
        let opts = ProcessingOptions {
            low_pass_hz: Some(16_000.0),
            output_format: OutputFormat::Pcm24Wav,
            ..Default::default()
        };
        process_single_file(&input, &input_base, &output_base, &opts, &ffmpeg_path()).unwrap();
        let before = read_wav_samples_f32(&input);
        let after = read_wav_samples_f32(&output_base.join(format!("{sample_rate}.wav")));
        assert_eq!(before.len(), after.len());
        let worst = before
            .iter()
            .zip(&after)
            .fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(worst < 1e-4, "{sample_rate} Hz: off by {worst}");
    }
}

// ---------------------------------------------------------------------------
// Verify output
// ---------------------------------------------------------------------------

/// Processes `input` with verification on and returns its (line, flagged).
fn verified(input: &Path, base: &Path, mut opts: ProcessingOptions) -> (String, bool) {
    let (tx, rx) = std::sync::mpsc::channel();
    opts.verify_output = true;
    opts.log = Some(tx);
    process_single_file(input, base, &base.join("out"), &opts, &ffmpeg_path()).unwrap();
    let mut found: Vec<_> = rx
        .try_iter()
        .filter_map(|m| match m {
            vocan::types::AppMsg::Verified { line, flagged } => Some((line, flagged)),
            _ => None,
        })
        .collect();
    assert_eq!(found.len(), 1, "one report per file");
    found.pop().unwrap()
}

#[test]
#[ignore]
fn a_good_encode_passes_verification_in_every_format() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("take.wav");
    // Everything that makes the output differ from the source is on: the check
    // has to see past all of it to the codec.
    write_take_with_pause_wav(&input, 1.0, 1.0, 0.5, 1.0, 44100, 440.0, 0.4);
    for &format in OutputFormat::all() {
        if !ffmpeg_has_encoder(format.ffmpeg_codec()) {
            eprintln!("SKIP {format:?}: no encoder");
            continue;
        }
        for automixer in [false, true] {
            let opts = ProcessingOptions {
                automixer,
                trim_silence: true,
                high_pass_hz: Some(60.0),
                low_pass_hz: Some(18_000.0),
                added_silence: Some(AddedSilence::Ms125),
                limiter_dbtp: Some(-1.0),
                output_format: format,
                bitrate_kbps: format.default_bitrate(),
                ..base_opts()
            };
            let (line, flagged) = verified(&input, dir.path(), opts);
            println!("{format:?} automixer={automixer}: {line}");
            assert!(!flagged, "{format:?} automixer={automixer}: {line}");
        }
    }
}

/// Runs `take_with_pause` through `opts` and returns the output samples (48 kHz).
fn processed_take(opts: &ProcessingOptions) -> Vec<f32> {
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input = input_base.join("take.wav");
    take_with_pause(&input);
    process_single_file(&input, &input_base, &output_base, opts, &ffmpeg_path()).unwrap();
    read_wav_samples_f32(&output_base.join("take.wav"))
}

/// Silence, then a quiet tone with a loud 4 ms burst every 300 ms, then silence:
/// peaks far over the average level, which is what a limiter is for.
fn write_peaky_wav(path: &Path, edge_secs: f32, secs: f32, sample_rate: u32) {
    let sr = sample_rate as f32;
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..((2.0 * edge_secs + secs) * sr) as usize {
        let t = i as f32 / sr - edge_secs;
        let level = match t {
            t if t < 0.0 || t >= secs => 0.0,
            t if t % 0.3 < 0.004 => 0.7,
            _ => 0.07,
        };
        let phase = 2.0 * std::f32::consts::PI * t;
        let s = level * 0.5 * ((330.0 * phase).sin() + (5100.0 * phase).sin());
        writer.write_sample(s).unwrap();
    }
    writer.finalize().unwrap();
}

/// Processes a peaky take and returns the file's samples, rate, integrated
/// loudness (measured with padding, for the short ones) and true peak.
fn processed_peaky(
    opts: &ProcessingOptions,
    edge_secs: f32,
    secs: f32,
) -> (Vec<f32>, u32, f32, f32) {
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    let output_base = dir.path().join("out");
    std::fs::create_dir_all(&input_base).unwrap();
    let input = input_base.join("take.wav");
    write_peaky_wav(&input, edge_secs, secs, 44100);
    process_single_file(&input, &input_base, &output_base, opts, &ffmpeg_path()).unwrap();
    let out = output_base.join("take.wav");
    let stats = vocan::ffmpeg::get_file_stats_padded(&out, &ffmpeg_path(), -16.0, -1.5, 10.0, None)
        .unwrap()
        .unwrap();
    let rate = hound::WavReader::open(&out).unwrap().spec().sample_rate;
    (
        read_wav_samples_f32(&out),
        rate,
        stats.input_i.parse().unwrap(),
        stats.input_tp.parse().unwrap(),
    )
}

#[test]
#[ignore]
fn the_limiter_holds_its_ceiling_with_and_without_everything_else() {
    if skip_if_no_ffmpeg() {
        return;
    }
    for automixer in [false, true] {
        for target_lufs in [None, Some(-10.0)] {
            for secs in [2.0, 5.0] {
                let mut opts = ProcessingOptions {
                    automixer,
                    target_lufs,
                    output_format: OutputFormat::Pcm24Wav,
                    ..Default::default()
                };
                let plain = processed_peaky(&opts, 0.0, secs);
                for ceiling in [-3.0, -0.4] {
                    // Without a target nothing brings the peaks up to -0.4.
                    let reached = target_lufs.is_some() || plain.3 > ceiling;
                    opts.limiter_dbtp = Some(ceiling);
                    let (samples, rate, _, peak) = processed_peaky(&opts, 0.0, secs);
                    let what = format!(
                        "automixer {automixer}, {target_lufs:?}, {secs} s, ceiling {ceiling}: \
                         {peak} dBTP, {} without",
                        plain.3
                    );
                    assert!(peak <= ceiling + 0.2, "over: {what}");
                    assert!(!reached || peak > ceiling - 0.5, "too low: {what}");
                    assert_eq!(rate, 44100, "{what}");
                    assert!(samples.len().abs_diff(plain.0.len()) <= 1, "{what}");
                }
            }
        }
    }
}

#[test]
#[ignore]
fn the_limiter_leaves_a_take_under_its_ceiling_alone() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let mut opts = ProcessingOptions {
        output_format: OutputFormat::Pcm24Wav,
        ..Default::default()
    };
    let plain = processed_take(&opts);
    opts.limiter_dbtp = Some(-3.0);
    let limited = processed_take(&opts);
    assert_eq!(limited.len(), plain.len());
    // The tones of this take are cut off abruptly, and the conversion to 192 kHz
    // and back rounds those corners. Everywhere else it has to be the same audio;
    // that also pins the delay compensation, since a shift of one sample would be
    // an error of 0.03.
    let near_a_corner = |i: usize| {
        [1.0f32, 1.5, 2.0, 2.5]
            .iter()
            .any(|t| (i as f32 / 48000.0 - t).abs() < 0.002)
    };
    let (at, worst) = limited
        .iter()
        .zip(&plain)
        .map(|(a, b)| (a - b).abs())
        .enumerate()
        .filter(|(i, _)| !near_a_corner(*i))
        .fold((0, 0.0f32), |m, x| if x.1 > m.1 { x } else { m });
    println!("largest change {worst} at sample {at}");
    assert!(worst < 1e-3, "changed by {worst} at sample {at}");
}

#[test]
#[ignore]
fn with_the_limiter_a_short_take_gets_its_full_gain() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // The second take is only short once it is trimmed.
    for (edge_secs, trim_silence) in [(0.0, false), (1.0, true)] {
        let mut opts = ProcessingOptions {
            target_lufs: Some(-16.0),
            trim_silence,
            output_format: OutputFormat::Pcm24Wav,
            ..Default::default()
        };
        let without = processed_peaky(&opts, edge_secs, 2.0).2;
        opts.limiter_dbtp = Some(-1.5);
        let with = processed_peaky(&opts, edge_secs, 2.0).2;
        println!("trim {trim_silence}: {without} LUFS without the limiter, {with} with");
        assert!(
            with > without + 1.0,
            "trim {trim_silence}: {without} -> {with}"
        );
        assert!(
            with < -15.0,
            "trim {trim_silence}: {with} overshoots the target"
        );
    }
}

#[test]
#[ignore]
fn added_silence_wraps_the_finished_take_and_changes_nothing_in_it() {
    if skip_if_no_ffmpeg() {
        return;
    }
    for automixer in [false, true] {
        for trim_silence in [false, true] {
            for target_lufs in [None, Some(-16.0)] {
                let opts = ProcessingOptions {
                    automixer,
                    trim_silence,
                    target_lufs,
                    output_format: OutputFormat::Pcm24Wav,
                    ..Default::default()
                };
                let plain = processed_take(&opts);
                for &silence in AddedSilence::all() {
                    let what = format!(
                        "automixer {automixer}, trim {trim_silence}, {target_lufs:?}, {silence:?}"
                    );
                    let added = processed_take(&ProcessingOptions {
                        added_silence: Some(silence),
                        ..opts.clone()
                    });
                    let n = silence.ms() as usize * 48;
                    // One sample of slack: `loudnorm` runs at 192 kHz, and the
                    // conversion back rounds the length.
                    let extra = added.len() - plain.len();
                    assert!(extra.abs_diff(2 * n) <= 1, "{what}: {extra} samples added");

                    // The resampler rings for about a millisecond around an
                    // edge, so the silence is checked clear of it.
                    let quiet = |s: &[f32]| s.iter().all(|x| x.abs() < 1e-4);
                    assert!(quiet(&added[..n - 48]), "{what}: lead-in not silent");
                    assert!(
                        quiet(&added[added.len() - n + 48..]),
                        "{what}: tail not silent"
                    );
                    let take = &added[n + 48..n + plain.len() - 48];
                    let worst = take
                        .iter()
                        .zip(&plain[48..])
                        .fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
                    assert!(worst < 1e-3, "{what}: the take changed by {worst}");
                }
            }
        }
    }
}

#[test]
#[ignore]
fn added_silence_does_not_hide_a_take_trimmed_down_to_nothing() {
    if skip_if_no_ffmpeg() {
        return;
    }
    // The silence is produced even when no audio reaches it, so without a check
    // this would be published as a valid file holding only silence.
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    std::fs::create_dir_all(&input_base).unwrap();
    let input = input_base.join("quiet.wav");
    write_sine_wav(&input, 2.0, 48000, 440.0, 0.01);
    for &format in OutputFormat::all() {
        if !ffmpeg_has_encoder(format.ffmpeg_codec()) {
            eprintln!("SKIP {format:?}: no encoder");
            continue;
        }
        for target_lufs in [None, Some(-16.0)] {
            let output_base = dir.path().join("out");
            let opts = ProcessingOptions {
                target_lufs,
                trim_silence: true,
                trim_silence_threshold: SilenceThreshold::Max,
                added_silence: Some(AddedSilence::Ms150),
                output_format: format,
                bitrate_kbps: format.default_bitrate(),
                ..Default::default()
            };
            let err = process_single_file(&input, &input_base, &output_base, &opts, &ffmpeg_path())
                .expect_err("nothing was left of the take");
            assert!(
                err.to_string().contains("Trim silence threshold"),
                "{format:?}: {err}"
            );
            assert!(!output_base
                .join("quiet")
                .with_extension(format.extension())
                .exists());
        }
    }
}

#[test]
#[ignore]
fn remove_metadata_drops_the_source_tags_in_every_format() {
    if skip_if_no_ffmpeg() {
        return;
    }
    const TAG: &str = "VOCAN-TEST-TITLE";
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    std::fs::create_dir_all(&input_base).unwrap();
    let plain = dir.path().join("plain.wav");
    write_sine_wav(&plain, 3.0, 44100, 440.0, 0.25);
    let input = input_base.join("take.wav");
    let tagged = std::process::Command::new(ffmpeg_path())
        .args(["-v", "error", "-i"])
        .arg(&plain)
        .args(["-c", "copy", "-metadata", &format!("title={TAG}")])
        .arg(&input)
        .status()
        .unwrap();
    assert!(tagged.success());

    let contains =
        |bytes: &[u8], text: &str| bytes.windows(text.len()).any(|w| w == text.as_bytes());
    for &format in OutputFormat::all() {
        if !ffmpeg_has_encoder(format.ffmpeg_codec()) {
            eprintln!("SKIP {format:?}: no encoder");
            continue;
        }
        for strip_metadata in [false, true] {
            let output_base = dir.path().join(format!("{format:?}-{strip_metadata}"));
            let opts = ProcessingOptions {
                strip_metadata,
                output_format: format,
                bitrate_kbps: format.default_bitrate(),
                ..base_opts()
            };
            process_single_file(&input, &input_base, &output_base, &opts, &ffmpeg_path())
                .unwrap_or_else(|e| panic!("{format:?}: {e}"));
            let out = output_base.join("take").with_extension(format.extension());
            let bytes = std::fs::read(out).unwrap();
            let stripped = strip_metadata || format == OutputFormat::Opus;
            assert_eq!(
                contains(&bytes, TAG),
                !stripped,
                "{format:?} {strip_metadata}"
            );
            if stripped {
                // The version, as in "Lavf61.9.107".
                for version in ["Lavf6", "Lavf5", "Lavf7", "Lavf8"] {
                    assert!(!contains(&bytes, version), "{format:?}: {version}");
                }
            }
        }
    }
}

#[test]
#[ignore]
fn verification_catches_damaged_files() {
    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("a.wav");
    let other = dir.path().join("b.wav");
    write_sine_wav(&source, 3.0, 48000, 440.0, 0.25);
    write_sine_wav(&other, 3.0, 48000, 3000.0, 0.25);
    let check = |file: &Path| {
        vocan::verify::measure(&source, None, file, &ffmpeg_path())
            .map(|m| m.problems(OutputFormat::Pcm16Wav))
    };

    assert!(check(&source).unwrap().is_empty());
    // The same level and length, but not the same take.
    let problems = check(&other).unwrap().join("; ");
    assert!(problems.contains("content"), "{problems}");

    let bytes = std::fs::read(&source).unwrap();
    let cut = dir.path().join("cut.wav");
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    let problems = check(&cut).unwrap().join("; ");
    assert!(problems.contains("long instead of"), "{problems}");

    let junk = dir.path().join("junk.wav");
    std::fs::write(&junk, b"not audio at all").unwrap();
    assert!(check(&junk).is_err());
}

// ---------------------------------------------------------------------------
// Forced sample rate
// ---------------------------------------------------------------------------

/// Every format at every offered rate, through all four encode paths, from one
/// source below the target and one above what OGG Constant can encode. The
/// length must survive the conversion, and the output check must accept it.
#[test]
#[ignore]
fn a_forced_sample_rate_reaches_every_format() {
    use vocan::ffmpeg::probe_input;
    use vocan::types::{OggMode, OutputSampleRate};

    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input_base = dir.path().join("in");
    std::fs::create_dir_all(&input_base).unwrap();

    for source_rate in [22_050, 96_000] {
        let input = input_base.join(format!("{source_rate}.wav"));
        write_sine_wav(&input, 2.0, source_rate, 1000.0, 0.3);
        for &format in OutputFormat::all() {
            if !ffmpeg_has_encoder(format.ffmpeg_codec()) {
                eprintln!("SKIP: no '{}' encoder", format.ffmpeg_codec());
                continue;
            }
            for &rate in OutputSampleRate::all() {
                let Some(hz) = rate.hz() else { continue };
                for (automixer, target_lufs) in [
                    (false, None),
                    (false, Some(-20.0)),
                    (true, None),
                    (true, Some(-20.0)),
                ] {
                    let case = format!(
                        "{source_rate} Hz -> {format:?} {rate:?}, automixer={automixer}, \
                         lufs={target_lufs:?}"
                    );
                    let opts = ProcessingOptions {
                        target_lufs,
                        automixer,
                        output_format: format,
                        output_sample_rate: rate,
                        ogg_mode: OggMode::Constant,
                        ..Default::default()
                    };
                    let (line, flagged) = verified(&input, &input_base, opts);
                    assert!(!flagged, "{case}: {line}");

                    let out = input_base
                        .join("out")
                        .join(input.file_name().unwrap())
                        .with_extension(format.extension());
                    let (sr, secs) = probe_input(&out, &ffmpeg_path());
                    let expected = if format == OutputFormat::Opus {
                        48_000
                    } else {
                        hz
                    };
                    assert_eq!(sr, Some(expected), "{case}");
                    let secs = secs.expect("duration");
                    assert!((secs - 2.0).abs() < 0.15, "{case}: {secs} s");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// OGG timestamps
// ---------------------------------------------------------------------------

/// Runs `input` through `opts` and returns the OGG file with the log. The
/// checker inside the pipeline repairs what it can, so "correct" here means that
/// it also had nothing to say.
fn ogg_and_log(input: &Path, out: &Path, mut opts: ProcessingOptions) -> (Vec<u8>, Vec<String>) {
    let (tx, rx) = std::sync::mpsc::channel();
    opts.log = Some(tx);
    process_single_file(input, input.parent().unwrap(), out, &opts, &ffmpeg_path())
        .unwrap_or_else(|e| panic!("{}: {e}", input.display()));
    let file = out
        .join(input.file_name().unwrap())
        .with_extension(opts.output_extension());
    let log = rx
        .try_iter()
        .filter_map(|m| match m {
            vocan::types::AppMsg::Log(line) if line.contains("timestamps") => Some(line),
            _ => None,
        })
        .collect();
    (std::fs::read(file).unwrap(), log)
}

/// The encoder must write correct timestamps by itself, whatever is in the
/// filter chain. Dynamic `loudnorm` used to leave a gap in them.
#[test]
#[ignore]
fn ogg_timestamps_match_the_audio_with_every_stage() {
    use vocan::ogg::{check, Timestamps};
    use vocan::types::OutputSampleRate;

    if skip_if_no_ffmpeg() || !ffmpeg_has_encoder("libvorbis") {
        eprintln!("SKIP: no libvorbis");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    // Lengths that do not fill the last 100 ms frame of `loudnorm`, one of them
    // short enough for a single page of audio.
    let takes = [(0.21, 48_000), (0.4, 44_100), (2.3, 22_050)].map(|(edge, rate)| {
        let input = dir.path().join(format!("{rate}.wav"));
        write_take_with_pause_wav(&input, edge, edge, 0.3, 1.613, rate, 440.0, 0.4);
        input
    });
    let run = |input: &Path| {
        for bits in 0..32u32 {
            let on = |bit: u32| bits >> bit & 1 == 1;
            let opts = ProcessingOptions {
                automixer: on(0),
                target_lufs: on(1).then_some(-16.0),
                limiter_dbtp: on(2).then_some(-1.0),
                trim_silence: on(3),
                added_silence: on(4).then_some(AddedSilence::Ms125),
                output_format: OutputFormat::Ogg,
                output_sample_rate: if on(0) == on(3) {
                    OutputSampleRate::Hz44100
                } else {
                    OutputSampleRate::Source
                },
                ..Default::default()
            };
            let case = format!("{} options {bits:05b}", input.display());
            let (file, log) = ogg_and_log(input, &out, opts);
            assert_eq!(check(&file).unwrap(), Timestamps::Correct, "{case}");
            assert!(log.is_empty(), "{case}: {log:?}");
        }
    };
    std::thread::scope(|s| {
        for input in &takes {
            s.spawn(|| run(input));
        }
    });
}

/// A source with faulty timestamps, the way they click in Gothic and Audacity,
/// must not hand them on to the new file.
#[test]
#[ignore]
fn faulty_timestamps_of_an_ogg_source_are_not_passed_on() {
    use vocan::ogg::{check, Timestamps};

    if skip_if_no_ffmpeg() || !ffmpeg_has_encoder("libvorbis") {
        eprintln!("SKIP: no libvorbis");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let clean = dir.path().join("clean.wav");
    write_sine_wav(&clean, 5.0, 44_100, 440.0, 0.3);
    let source = dir.path().join("faulty.ogg");
    let made = vocan::ffmpeg::ffmpeg_cmd(&ffmpeg_path())
        .args(["-y", "-v", "error", "-i"])
        .arg(&clean)
        .args(["-af", "asetpts=N-1112", "-c:a", "libvorbis"])
        .args(["-avoid_negative_ts", "disabled"])
        .arg(&source)
        .status()
        .unwrap();
    assert!(made.success());
    let Timestamps::Repaired { off_by, .. } = check(&std::fs::read(&source).unwrap()).unwrap()
    else {
        panic!("the source should be faulty");
    };
    assert_eq!(off_by, 1112);

    let opts = ProcessingOptions {
        output_format: OutputFormat::Ogg,
        ..Default::default()
    };
    let (file, log) = ogg_and_log(&source, &dir.path().join("out"), opts);
    assert_eq!(check(&file).unwrap(), Timestamps::Correct);
    assert!(log.is_empty(), "{log:?}");
}

/// OGG under a `.WAV` name is the same file as the `.ogg`, and the output check
/// can read it.
#[test]
#[ignore]
fn ogg_as_wav_is_the_same_file_under_another_name() {
    if skip_if_no_ffmpeg() || !ffmpeg_has_encoder("libvorbis") {
        eprintln!("SKIP: no libvorbis");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("take.wav");
    write_sine_wav(&input, 3.0, 48_000, 440.0, 0.3);
    let opts = |ogg_as_wav| ProcessingOptions {
        ogg_as_wav,
        output_format: OutputFormat::Ogg,
        // Without this FFmpeg gives every file a random serial number.
        strip_metadata: true,
        ..base_opts()
    };
    let (ogg, _) = ogg_and_log(&input, &dir.path().join("a"), opts(false));
    let (wav, _) = ogg_and_log(&input, &dir.path().join("b"), opts(true));
    assert!(dir.path().join("a/take.ogg").is_file());
    assert!(dir.path().join("b/take.WAV").is_file());
    assert!(wav.starts_with(b"OggS"));
    assert!(ogg == wav, "{} B against {} B", ogg.len(), wav.len());

    let (line, flagged) = verified(&input, dir.path(), opts(true));
    assert!(!flagged, "{line}");
}

/// A cut by time behind dynamic `loudnorm` (what the Silero VAD trim does) used
/// to end up to 100 ms early, because of the gap `loudnorm` leaves.
#[test]
#[ignore]
fn a_cut_behind_the_normalization_lands_where_it_was_asked_for() {
    use vocan::ffmpeg::{get_file_stats, loudnorm_pass2_filter};

    if skip_if_no_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("take.wav");
    write_sine_wav(&input, 4.325, 48_000, 440.0, 0.1);
    let stats = get_file_stats(&input, &ffmpeg_path(), -16.0, -1.5, None)
        .unwrap()
        .unwrap();
    let filter = format!(
        "{},atrim=start=0.2:end=4.1",
        loudnorm_pass2_filter(-16.0, &stats, None).replace("linear=true", "linear=false")
    );
    let out = dir.path().join("cut.wav");
    let run = vocan::ffmpeg::ffmpeg_cmd(&ffmpeg_path())
        .args(["-y", "-i"])
        .arg(&input)
        .args(["-af", &filter, "-ar", "48000"])
        .arg(&out)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("\"dynamic\""), "{stderr}");
    let secs = common::wav_secs(&out);
    assert!((secs - 3.9).abs() < 0.002, "{secs} s instead of 3.9 s");
}
