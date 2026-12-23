# VOCAN

VOCAN is a tool for batch audio processing. Voice-over teams use VOCAN to prepare audio files for games and other embedded playback systems.

VOCAN applies these processes to each audio file:

- Dynamics processing
- Equalization
- Noise reduction
- Dereverberation
- Loudness normalization

VOCAN writes the output files in a format that you select. The default format is 24-bit PCM WAV. VOCAN can also write PCM, FLAC, MP3, OGG, and Opus files. Every output file is mono: VOCAN is made for dubbing and voice-over takes, and it downmixes stereo sources.

VOCAN is written in Rust. The graphical interface uses the `egui` library. VOCAN sends the audio encoding tasks to FFmpeg and, for some tasks, to external DSP tools. VOCAN also has its own DSP modules for the spectral gate, the equalizer, and the expander.

VOCAN scans folders and processes files in parallel. VOCAN uses a Rayon thread pool. The size of the pool matches the number of CPU cores on the host computer, minus one.

## Features

### Loudness normalization (optional)

VOCAN can normalize the loudness of each file. VOCAN uses this method:

1. If the file is 3 seconds or longer, VOCAN measures the EBU R128 integrated loudness (LUFS) and the loudness range in a first pass. The second pass normalizes the file with the FFmpeg `loudnorm` filter, aiming at the target LUFS, a loudness range (LRA) of 1 LU, and a true peak of −1.5 dBTP.
2. If step 1 fails, or if the file is shorter than 3 seconds, VOCAN adds silence to a copy of the file. VOCAN then repeats the first pass on this copy.
3. If step 2 fails, VOCAN uses peak normalization instead. You can set the target peak level.
4. If step 3 also fails, VOCAN does not normalize the file. VOCAN converts the file without normalization and says so in the log.

A loudness measurement fails when the file is silent or has very little signal.

**Linear or dynamic.** The low LRA target is deliberate: a small loudness range helps the heavily compressed formats (low-bitrate OGG, MP3 and Opus, 4-bit ADPCM). `loudnorm` keeps the file's dynamics untouched (one constant gain, "linear") only when the file already fits that range. Speech of 3 seconds or more almost never does, so `loudnorm` normalizes it **dynamically**: it rides the gain slowly over 3-second windows, bringing quiet phrases up and loud ones down, with a true-peak limiter. This lowers the loudness range between phrases. It does not change the dynamics within a syllable; with the Automixer on, the compressor does that. A file shorter than 3 seconds gets one constant gain. If that gain would push the highest sample over −1.5 dBFS, `loudnorm` uses less gain, and the file ends up quieter than the target. This check uses the sample peak, not the true peak, so the true peak of a short file can land slightly above −1.5 dBTP.

The log names the mode `loudnorm` reported for every file, for example `Processed (LUFS, dynamic)`. With normalization switched off, the log says `Converted (normalization off)`.

### Limiter (optional)

A true-peak limiter, for every file. Select the **Limiter** checkbox, at the bottom of the **Loudness** section, and set the ceiling: −3.0 to 0.0 dBTP, in steps of 0.1. It does not depend on the switch of that section, which only controls the normalization, and works with the Automixer on or off. It only turns down the peaks that go over the ceiling; a file that stays under it does not change.

With normalization on, the two work together:

- `loudnorm` uses the ceiling of the limiter as its true-peak target, instead of −1.5 dBTP.
- A file shorter than 3 seconds gets the full gain to the target LUFS, and the limiter catches the peaks. Without the limiter, `loudnorm` gives such a file less gain when a peak is in the way, and the file ends up quieter than the target. The log says `Processed (LUFS, gain … dB into the limiter)`. A file with very high peaks can still end up a little under the target, because the limiter takes some loudness away.

With the limiter off, `loudnorm` keeps its own limit of −1.5 dBTP.

MP3, OGG and Opus change the waveform when they encode, so the peaks of the finished file can be slightly over the ceiling. Leave some room for them, for example −1.5 dBTP. **Verify output** reports the peak of every file.

### Silence trimming (optional)

VOCAN can cut the dead air off the front and the back of every take. Select the **Trim silence** checkbox, in the **Files** section.

This option is independent of everything else. It does not belong to the Automixer chain and the Automixer master switch does not control it. You can use it on its own, with only the format conversion.

VOCAN never touches the pauses **inside** a line. A dramatic pause, a breath, or a gap between sentences comes through untouched. VOCAN only removes silence that runs from the very start of the file to the first sound, and from the last sound to the very end.

**Silence below.** This setting decides what counts as silence. There is no free-form dB entry, because the right number depends on the noise floor of your own recordings, which you cannot read off a waveform by eye. Pick a preset instead:

| Preset | Threshold | What it does |
| --- | --- | --- |
| Safe | −60 dB | Cuts only silence close to digital zero. On a real room recording this often trims nothing at all. |
| Recommended | −45 dB | The default. Right for clean studio material. |
| Hard | −32 dB | Copes with an untreated room. Can eat a quiet breath. |
| MAX | −21 dB | Cuts quiet consonants and the tails of words, not just the dead air. |

If a preset is too low for your material, the silence in your files is louder than the threshold, so VOCAN finds no silence and trims nothing. That is the safe way to be wrong, but it does mean "nothing happened" is a real answer. Move one preset up.

The threshold is compared with **peaks**, the height you see on a waveform, and not with the average (RMS) level that most noise meters show. Steady room noise peaks about 10 to 13 dB above its RMS level. Recommended (−45 dB) therefore stops trimming when the noise is louder than about −58 dB RMS, and Hard (−32 dB) when it is louder than about −45 dB RMS.

**Keep.** This setting decides how much of the original silence stays at each end: Tight (0 ms), Short (0.25 s), Medium (0.5 s), or Long (1 s). Tight is the default and cuts at the first and last sample above the threshold.

Keep is a **ceiling, not a target**. VOCAN keeps up to this much of the silence that was already in the file and never adds any. A take with 0.3 s of lead-in keeps 0.3 s even on Long.

**Cost.** The threshold trim launches no extra processes. VOCAN adds the filter to a chain that FFmpeg was going to run anyway, so a trimmed run launches exactly as many processes and reads each file exactly as many times as an untrimmed one. The optional speech detection described below launches one extra FFmpeg process per file, and a second one for a file that is very quiet.

If nothing in a file stays above the threshold, nothing survives the trim. VOCAN then reports the file as an error and writes no output for it, rather than publishing an empty audio file that looks like a successful conversion. This can also happen to a very quiet take that does contain speech. If it does, pick a lower preset or use Silero VAD.

#### Detect speech with Silero VAD (optional)

The threshold trim judges volume. In a noisy room, the noise is louder than the threshold, so the trim finds no silence and does nothing. For that case, the **Trim silence** option has a second mode: select **Detect speech with Silero VAD**. VOCAN then finds the speech with a small speech-detection model (Silero VAD) instead of a volume threshold.

In this mode, VOCAN does this to each file:

1. It finds where the last speech ends and where the first speech starts, then moves that start back to the first sound leading into it. When in doubt it keeps audio, so a breath or a click just before the line stays in.
2. It keeps 150 ms before that first sound and 150 ms after the last speech.
3. It drops everything outside that span.
4. It fades in and out at the two edges. You choose the length of each with **Fade in** and **Fade out**: 100, 75, 50, 25 or 5 ms. The default is 75 ms. Both follow an S-curve (half a sine wave), which starts and ends flat. The fades sit inside the 150 ms margins and never touch the speech.

Pauses inside the line stay, the same as with the threshold trim. If VOCAN finds no speech in a file, it does not trim or fade it.

The **Silence below** and **Keep** settings do not apply in this mode. The threshold trim is not used. The mode works with the Automixer on and with the Automixer off.

The mode needs the model file `silero_vad.onnx`, which the setup scripts download. If the file is missing, the checkbox is disabled and a hint tells you to run the setup script again. It also costs one extra FFmpeg process per file (two for a very quiet file). See "Silero VAD speech detection" in Technical Details.

### Add silence (optional)

VOCAN can add silence before and after every file: 150, 125, 100 or 50 ms at each end. Select the **Add silence** checkbox, in the **Files** section.

This option does not depend on **Trim silence** or on Silero VAD. It is the last step before encoding, so the silence comes on top of whatever is already at the ends of the file. For example, Silero VAD keeps 150 ms of the recording around the speech; with 125 ms added, the speech starts about 275 ms into the file. To get only the added silence after a threshold trim, set **Keep** to Tight.

The added silence is digital zero. It does not affect the loudness normalization and costs no extra FFmpeg process. ADPCM is written in whole blocks, so an ADPCM file can end with a little more silence than you chose. If the trim leaves nothing of a file, VOCAN still reports an error and does not write a file of pure silence.

### High pass and low pass (optional)

Two filters in the **Files** section. Like the trim, they apply to every file, with the Automixer on or off, and launch no extra process.

- **High pass**: 1 to 80 Hz, 18 dB per octave. It removes rumble under the voice. With the Automixer on, it **replaces** that chain's fixed 40 Hz high pass, so a cutoff below 40 Hz lets more rumble through than the Automixer does on its own.
- **Low pass**: 16 to 20 kHz, 12 dB per octave. This is a gentle roll-off, not a wall: set to 16 kHz, it turns 20 kHz down by about 13 dB in a 48 kHz file. It changes nothing in a file whose sample rate does not reach that high.

The level at the cutoff itself is −3 dB. Both filters run before the silence trim and before the loudness measurement.

### Automixer chain (optional)

The Automixer applies these processes, in this order:

1. De-esser. This step uses the FFmpeg `deesser` filter. It always runs.
2. Dereverberation, with DeepFilterNet3 (optional). This step also reduces noise.
3. Downward expansion (optional). This step uses a Rust module. The module finds the noise floor of the room and turns down the pauses, where only the room is heard, by a bounded amount.
4. Noise reduction (optional). Select one of these two methods:
   - The spectral gate. This is a Rust module, based on the FFT.
   - `nnnoiseless`. This method is based on RNNoise.
5. Adaptive EQ (optional, on by default). VOCAN measures each take against an average speech spectrum in four wide bands and moves each band part of the way towards it, by at most 1.5 dB. The gains are fixed for the whole file.
6. Post-processing with FFmpeg. It always runs: a 40 Hz high-pass filter, two wide EQ bands (−2.5 dB at 310 Hz, +1.7 dB at 2970 Hz), and a compressor with 4 dB of makeup gain. A **High pass** set in the **Files** section takes the place of the 40 Hz one, and a **Low pass** runs behind the compressor.

### Output formats

VOCAN can write these formats:

- 4-bit IMA ADPCM WAV. Use this format for game voice-over.
- 16-bit PCM WAV.
- 24-bit PCM WAV. This is the default format. It is the standard bit depth for professional audio work.
- FLAC. This format uses lossless compression.
- MP3. You can set the bitrate: 32, 48, 64, 128, 256 or 320 kbps.
- OGG Vorbis. Select a mode. **Variable** (the default) sets a quality level, q0 to q10, and the log shows the bitrate range the files came out at. **Constant** writes every file at exactly the bitrate you set: 36, 48, 64 or 128 kbps. Below 32 kHz, libvorbis does not accept every Constant bitrate. It allows at most 90 kbps at 22.05 and 24 kHz, 100 kbps at 16 kHz, 48 kbps at 11.025 kHz and 36 kbps at 8 kHz. Above 50 kHz (88.2 or 96 kHz sources, for example) libvorbis has no constant bitrate at all; use Variable there. Setting **Sample rate** (below) to 32, 44.1 or 48 kHz lifts all of these limits. VOCAN does not change the bitrate or the sample rate to fit on its own: such a file fails with an error that says what to pick instead.
- Opus. You can set the bitrate, from 16 to 256 kbps. This format gives the smallest files for speech. VOCAN always writes Opus at 48 kHz, strips the metadata, and tunes the encoder for speech. Not every player, game engine or platform can play Opus, so check that the medium for your audio supports it.

Every format is written mono. VOCAN downmixes a stereo source by averaging its channels, before the loudness measurement, so normalization corrects the level of the downmix. A recording with the voice on one channel only comes out 6 dB quieter after the downmix. Normalization restores that; without normalization, the file stays quieter.

### Sample rate (optional)

By default, every file keeps the sample rate of its source. To give all files the same rate, set **Sample rate**, under the output format, to 48, 44.1 or 32 kHz. This works for every format except Opus, which is always 48 kHz.

VOCAN converts the rate last, after the filters, the normalization and the trim, so the setting does not change how they work. A lower rate removes the highest frequencies: at 32 kHz, nothing above 16 kHz is left. A rate higher than the source's makes PCM and FLAC files larger and does not improve the sound.

### OGG files for Gothic (optional)

Gothic plays small speech files that are OGG Vorbis inside but have the extension `.WAV`. To write them, select the OGG Vorbis format and then the **Save as .WAV (Gothic)** checkbox under it. VOCAN converts each source once and gives the OGG file that name. The content and the size are the same as those of the `.ogg` file. Set **Sample rate** to 44.1 kHz. **Variable** at q3 gives about 80 kbps.

Many audio programs go by the extension and cannot open such a file, or read it as a normal WAV. Keep your original files.

VOCAN checks the timestamps in every OGG file it writes, with or without this option. When they do not match the audio, players built on libvorbis, such as Audacity, skip a few milliseconds about one second into the file, which is heard as a click. Other players do not, so the fault is easy to miss. VOCAN corrects a constant error without encoding again and says so in the log. If the timestamps contradict each other, the file fails with an error.

This applies to the files VOCAN writes. It can also read a faulty OGG file and write a correct one, but that encodes the audio a second time and lowers its quality. Convert from the original recording where you can.

### Remove metadata (optional)

Select the **Remove metadata** checkbox, under the output format, to write files without tags (title, artist, comments), chapters and the FFmpeg version. The sound does not change, and the source files are not touched. MP3 and OGG files can still name their encoder. Opus files are always written without metadata.

With the Automixer on, the source's tags and chapters are never copied to the output. The option then only removes the FFmpeg version.

### Verify output (optional)

VOCAN can check each file after writing it. Select the **Verify output** checkbox, under the output format. VOCAN decodes the file and compares it with the signal that went into the encoder, after trimming, filters and normalization, so only the conversion itself is judged. The log gives the numbers for every file, and a `[WARNING]` line when something is wrong:

| Check | Warns when |
| --- | --- |
| Decoding | The file cannot be decoded. |
| Length | It is more than 30 ms off. ADPCM may be up to 260 ms longer, because its last block is padded. |
| True peak | The encoder pushed it over 0 dBTP, so it can clip on playback. |
| Level | It changed by more than 2.5 LU. MP3 comes out about 0.45 dB quieter, which is normal. Takes too short for a loudness measurement skip this check. |
| Content | The signal-to-distortion ratio (SDR) is below 0 dB: this is not the same signal. |

A warning never deletes or changes the file. The check costs one extra FFmpeg process per file.

**It does not tell you whether a low bitrate sounds good.** The limits are wide enough for every format VOCAN offers, so they find faulty files and not poor quality. Do not compare formats by their SDR either: good lossy codecs change the waveform in ways the ear does not notice. Listen to low-bitrate files.

### Analysis mode

VOCAN can scan a folder and calculate the average LUFS value of all audio files in the folder. You can apply this value as the loudness target with one click.

### Parallel and resilient processing

VOCAN processes files in parallel. If a file causes an error, VOCAN logs the error and continues with the other files. You can stop a run at any time. Stop takes effect at once: VOCAN terminates the FFmpeg and DeepFilterNet3 processes that are running, discards the partial output of the files in progress, and skips the remaining files. Files that were already finished stay. Closing the window during a run does the same.

## Requirements

VOCAN needs FFmpeg. Do one of these two things:

- Add FFmpeg to the system PATH.
- Put the FFmpeg executable file in the same folder as the VOCAN executable file.

On Windows, the FFmpeg file name is `ffmpeg.exe`. On Linux and macOS, the file name is `ffmpeg`.

DeepFilterNet3 is optional. VOCAN needs DeepFilterNet3 only when you enable the dereverb option. Get the `deep-filter` executable file from the [DeepFilterNet releases page](https://github.com/Rikorose/DeepFilterNet/releases). Put this file in a `models` folder next to the VOCAN executable file: `models/deep-filter`. On Windows, the file name is `deep-filter.exe`. As a fallback, VOCAN also accepts the file in the same folder as the FFmpeg executable file. To use a file in another place, set the environment variable `VOCAN_DEEPFILTER` to its full path.

The Silero VAD model is optional. VOCAN needs it only for the **Detect speech with Silero VAD** checkbox. The model is one file, `silero_vad.onnx` (about 2.3 MB), and it must sit in a `models` folder next to the VOCAN executable file: `models/silero_vad.onnx`. As a fallback, VOCAN also accepts the file directly next to the executable. To use a file in another place, set the environment variable `VOCAN_SILERO_MODEL` to its full path. This variable takes priority over both folders. This model file is the only extra download. ONNX Runtime, which runs the model, is built into the VOCAN executable file, so you do not install it.

Silero VAD is not available on Intel Macs, because ONNX Runtime has no build for them. On an Intel Mac, VOCAN works as usual but the checkbox stays disabled.

At the bottom left of the VOCAN window, three status lines show what VOCAN found when it started: **FFmpeg** (green when `ffmpeg -version` runs and identifies itself as FFmpeg, red when it is missing), **DeepFilterNet3** and **Silero VAD** (green when the file is there, amber when it is missing). Hover over an amber or red line to see what is missing. VOCAN checks only at startup, so restart it after you install something. When FFmpeg is found on your PATH, VOCAN looks for `deep-filter` next to the VOCAN executable file. When FFmpeg sits in a folder by itself, VOCAN looks for `deep-filter` in that folder.

On Windows, the VOCAN executable file now links ONNX Runtime, and so needs Windows 10 version 1903 or newer (it uses DirectML.dll, d3d12.dll and dxgi.dll, which come with Windows) and the Microsoft Visual C++ Redistributable 2015-2022 (x64). This holds for the whole program, whether or not you use Silero VAD.

The setup script in the next section can install all these requirements for you.

## Build Instructions

### Quick setup (recommended)

VOCAN has one setup script for macOS and Linux, and one setup script for Windows. Each script does all these steps:

1. Detects your operating system and CPU architecture.
2. Installs Rust, if it is missing.
3. Installs FFmpeg, if it is missing.
4. Builds VOCAN in release mode.
5. Downloads DeepFilterNet3 and places it in a `models` folder next to the VOCAN binary.
6. Downloads the Silero VAD model into a `models` folder next to the VOCAN binary, and checks its SHA-256 hash.
7. Runs the automated test suite, to confirm that the build works.
8. Copies the finished files into a clean `VOCAN-App` folder and deletes the `target` build folder (unless you pass `--keep-build` or `-KeepBuild`).

Do these steps on macOS or Linux:

```bash
git clone https://github.com/JakubGrodzicki/VOCAN.git
cd VOCAN
chmod +x installMacLinux.sh
./installMacLinux.sh
```

Do these steps on Windows, in PowerShell:

```powershell
git clone https://github.com/JakubGrodzicki/VOCAN.git
cd VOCAN
.\installWindows.ps1
```

The script prints the location of the finished binary at the end.

To skip the DeepFilterNet3 download, add the flag `--no-dfn3` (macOS/Linux) or `-NoDfn3` (Windows). To skip the Silero VAD model download, add the flag `--no-vad` (macOS/Linux) or `-NoVad` (Windows). To skip the test suite, add the flag `--skip-tests` (macOS/Linux) or `-SkipTests` (Windows).

The Silero VAD model is the only extra download. The build itself fetches a prebuilt ONNX Runtime from the network and links it into the executable file, so there is nothing more to ship. If the model download or its hash check fails, the script deletes the file, prints a warning, and carries on. VOCAN then works without the Silero VAD checkbox. On Intel Macs, the script prints a warning and skips the model, because ONNX Runtime has no build for that CPU.

On Linux, the build needs the OpenSSL headers and `pkg-config`, because the ONNX Runtime download runs over TLS. The script installs `libssl-dev` and `pkg-config` (or the matching packages for `dnf` and `pacman`) for you. It also installs a C compiler if it is missing (on macOS it only checks that the Xcode command line tools exist, and tells you to run `xcode-select --install` if they do not). On Fedora without RPM Fusion, the script installs `ffmpeg-free` instead of `ffmpeg`. On Linux x86_64, the `deep-filter` file from the DeepFilterNet releases is a static `musl` build.

**Note about DeepFilterNet3 and downloaded-file warnings:** the script downloads the `deep-filter` executable file from its official GitHub releases page and clears the "downloaded file" flag from your operating system, so that the file can run. On macOS, this flag is the Gatekeeper quarantine attribute. On Windows, this flag is the Mark of the Web. This is the same action you would take yourself, through your file manager, to run a downloaded executable file.

### Manual build

If you prefer not to use the setup script, do these steps:

1. Clone the repository.

   ```bash
   git clone https://github.com/JakubGrodzicki/VOCAN.git
   cd VOCAN
   ```

2. Build the release binary.

   ```bash
   cargo build --release
   ```

3. Find the binary at `target/release/VOCAN`. On Windows, the file name is `VOCAN.exe`.

4. Optional: download the Silero VAD model, for the **Detect speech with Silero VAD** checkbox. Put it in a `models` folder next to the binary.

   On macOS or Linux:

   ```bash
   mkdir -p target/release/models
   curl -fL -o target/release/models/silero_vad.onnx \
     https://github.com/snakers4/silero-vad/raw/v6.2.2/src/silero_vad/data/silero_vad.onnx
   echo "1a153a22f4509e292a94e67d6f9b85e8deb25b4988682b7e174c65279d8788e3  target/release/models/silero_vad.onnx" | sha256sum -c -
   ```

   On macOS, `sha256sum` may be missing. Use `shasum -a 256 -c -` instead. The check must print `OK`.

   On Windows, in PowerShell:

   ```powershell
   New-Item -ItemType Directory -Force target\release\models | Out-Null
   Invoke-WebRequest -UseBasicParsing -OutFile target\release\models\silero_vad.onnx `
     -Uri 'https://github.com/snakers4/silero-vad/raw/v6.2.2/src/silero_vad/data/silero_vad.onnx'
   (Get-FileHash target\release\models\silero_vad.onnx -Algorithm SHA256).Hash
   ```

   The hash must be `1a153a22f4509e292a94e67d6f9b85e8deb25b4988682b7e174c65279d8788e3`. PowerShell prints it in capital letters. If you run VOCAN with `cargo run`, the binary is in `target/debug`, so either copy the `models` folder there or set `VOCAN_SILERO_MODEL` to the full path of the file.

   On Linux, the build needs the OpenSSL headers and `pkg-config` first (on Debian and Ubuntu: `sudo apt-get install libssl-dev pkg-config`), because the `ort` build script downloads ONNX Runtime over TLS. Intel Macs cannot build with Silero VAD, because ONNX Runtime has no build for them.

`Cargo.toml` lists all dependencies. VOCAN uses these main dependencies:

- `eframe` and `egui`, for the graphical interface
- `rfd`, for native file dialogs
- `rustfft`, `biquad`, and `nnnoiseless`, for the custom DSP modules
- `hound`, to read and write WAV files
- `tempfile`, to manage temporary files
- `rayon` and `num_cpus`, for parallel processing
- `anyhow`, for error handling
- `serde` and `serde_json`, to parse the FFmpeg `loudnorm` JSON output
- `walkdir`, to scan folders
- `ort`, to run the Silero VAD model with ONNX Runtime. The build downloads a prebuilt ONNX Runtime and links it statically

## Usage

Do these steps to process a folder of audio files:

1. Start the application.
2. Set the source folder and the output folder.
3. To measure the average loudness of the source files, click **Analyze folder loudness...**. To apply this value as the target, click **Set as target**.
4. To enable loudness normalization, select the **Normalize volume** checkbox. Set the target LUFS value and the target peak dBFS value. VOCAN uses the target peak value only as a fallback, when the LUFS measurement fails. To keep the peaks of every file under a ceiling, select **Limiter** and set the ceiling. It works with or without the normalization.
5. Select an output format. If you select MP3, OGG or Opus, also set the bitrate. To give every file the same sample rate, set **Sample rate**. For Gothic, select OGG Vorbis and **Save as .WAV (Gothic)**.
6. To cut the silence off the start and the end of every take, select the **Trim silence** checkbox. This option sits in the **Files** section, with the other settings that apply to every file. It works on its own — you do not need to enable the Automixer for it. Then set:
   - **Silence below**: what counts as silence. Safe (−60 dB), Recommended (−45 dB), Hard (−32 dB), or MAX (−21 dB). If the trim seems to do nothing, your recordings are noisier than the preset expects — move one step up.
   - **Keep**: how much of the original silence stays at each end. Tight (0 ms), Short (0.25 s), Medium (0.5 s), or Long (1 s).
   - **Detect speech with Silero VAD**: instead of a volume threshold, find the speech with a model. VOCAN keeps 150 ms before the first sound leading into the speech and 150 ms after the last speech, with fades at the edges, and does not trim or fade a file with no speech. This mode replaces **Silence below** and **Keep**. **Fade in** and **Fade out** set the length of each fade (100, 75, 50, 25 or 5 ms; default 75 ms). It is disabled, with a hint, when the model file is missing. Run the setup script again to download it.
   To add silence before and after every file, select **Add silence** in the same section and choose the length. It works with or without the trim.
   To filter every file, select **High pass** or **Low pass** in the same section and set the cutoff.
   To write files without tags, select **Remove metadata** under the output format.
   To check every written file, select **Verify output** in the same place.
7. To enable the Automixer, select the **Automixer** checkbox. Then set the Automixer options:
   - **Dereverb** (DeepFilterNet3): this step runs before the expander, the noise-reduction step and the EQ step. You can set the mix level (0–100%). You can also enable the **Post-filter (aggressive)** option — this applies more aggressive noise suppression in the noisiest parts of the signal. Use post-filter for outdoor or field recordings; leave it off for clean studio recordings to preserve naturalness.
   - **Downward expander**: this option estimates the noise floor from the signal before the dereverb step, and turns down what stays at that level — the room tone in the pauses — by a bounded amount. Set the **Safety margin** slider, from 0% to 100%. It sets how far above the noise floor the threshold sits: 10 dB at 0%, 4 dB at 100%. Higher is safer and touches less material. Select a **Reduction** profile: Safe, Recommended, Hard, or Max. Each profile sets how far the pauses are turned down. Hard and Max are more aggressive and can sound less natural. The log shows the room level and the threshold for every file, or why the expander was left out.
   - **Noise reduction**: Off, **Spectral gate**, or **nnnoiseless**. Only one can be on.
   - **Adaptive EQ**: on by default. It measures each take and evens it out by at most 1.5 dB. The log shows what it did to each file.
   - The de-esser, the fixed EQ and the compressor are always on when the Automixer is on.
8. Click **START PROCESSING**. VOCAN shows the progress and the log messages in the lower pane.

To stop a run, click **Stop**. VOCAN cancels the files that are in progress at once, discards their partial output, and skips the remaining files.

## Automated Tests

VOCAN has an automated test suite. Run this command to run the fast tests:

```bash
cargo test
```

The fast tests check the DSP math, the loudness-normalization logic, and the application state. These tests do not need FFmpeg.

Run this command to run the full test suite:

```bash
cargo test -- --ignored
```

The full test suite needs a real FFmpeg executable on the PATH. These tests generate WAV files, then process the files through the real pipeline.

The full test suite also includes tests for the DeepFilterNet3 dereverb feature. These tests need a `deep-filter` executable file in a `models` folder next to the test executable, or the environment variable `VOCAN_DEEPFILTER` set to its path (the setup script sets this variable for you). The setup script in "Build Instructions" installs this file for you. If VOCAN cannot find the file, these tests print a skip notice and pass without an error, so the full test suite still works on a computer without DeepFilterNet3.

It also includes tests for Silero VAD speech detection. These tests need the model file and a speech recording. They read the paths from the environment variables `VOCAN_SILERO_MODEL` and `VOCAN_VAD_FIXTURE` (CI sets both). If a file is missing, the tests print a skip notice and pass.

`TESTING.md` has a manual test checklist for the graphical interface.

## Technical Details

### Audio pipeline (Automixer mode)

When Automixer is on, each file goes through a pipeline of Rust steps and FFmpeg steps. Every Rust DSP step uses mono, 32-bit float audio.

VOCAN runs the Rust chain at the **source sample rate**. Two steps are the exception: nnnoiseless and DeepFilterNet3 are models trained at 48 kHz and require it. When you enable either one, VOCAN converts the whole Rust chain to 48 kHz instead. VOCAN restores the original sample rate at the final encoding step in every case, with one exception: Opus can only be written at 48 kHz, so Opus files are always 48 kHz. This means a 44.1 kHz file with neither of those two steps enabled is never resampled at all.

1. **De-esser**: the FFmpeg `deesser` filter (`i=0.4:m=0.5:f=0.5:s=o`) processes the file. FFmpeg sends the output to Rust, as mono f32le audio at the pipeline rate described above. If nothing comes back at all, because the file holds no audio, VOCAN fails that file with an error instead of writing an empty output.
2. **Noise floor estimation**: this step runs only when the expander is on. VOCAN measures the windowed RMS level of the signal. The window is 25 ms long, with 50% overlap and a Hann shape. VOCAN normalizes the windowed energy by the sum of squares of the window itself, so the result is a true RMS level. VOCAN takes the 12th percentile of the result as the noise floor, and the 95th percentile as the level of the voice. This step runs on the signal after the de-esser step and before the dereverb step. This order stops the dereverb step from changing the noise floor estimate. If the file is too short or too quiet, VOCAN skips the expander step for that file. VOCAN also skips it when the voice is less than 20 dB above the noise floor: such a take has no real pauses, and its "floor" is quiet speech, which the expander must not turn down.
3. **DeepFilterNet3**: this step runs only when dereverb is on. The model removes noise and reverb at the same time, at 48 kHz mono. The `-D` flag aligns the output with the input, sample for sample. `-D` drops the model's delay (about 30 ms) from the start of the output without padding the end, so VOCAN appends 100 ms of silence to the input and cuts the output back to the original length. The end of the take is processed like the rest of it. VOCAN reads and writes the WAV data with the `hound` library. This step does not need an extra FFmpeg process. VOCAN mixes the output with the dry signal, at the ratio that you set. The default attenuation limit is 30 dB. You can enable an optional **post-filter** (`--pf`), which applies more aggressive suppression to highly noisy regions — this is useful for outdoor or field recordings but may reduce naturalness in clean recordings.
4. **Downward Expander**: this step runs only when the expander is on. The level detector uses an RMS window of about 3 ms. The expander has a soft knee, attack and release smoothing, and a mandatory hold time. The hold time stops the expander from opening and closing too fast. The threshold is the noise floor plus an offset. The Safety margin slider sets the offset: 10 dB at 0%, down to 4 dB at 100%. The room tone in the pauses sits at the noise floor, under the threshold, so it is turned down; the voice sits well above it and passes. The reduction profile (also called "depth") sets the maximum attenuation — this is how much the signal gets reduced below the threshold. The attenuation never reaches −∞ dB; instead, each profile applies a bounded reduction. The gain closes slowly (200 ms release, after a 60 ms hold), so a pause needs most of a second to reach the full reduction, and short gaps between words are barely touched.

   | Profile | Maximum attenuation |
   | --- | --- |
   | Safe | −8.0 dB |
   | Recommended | −12.0 dB |
   | Hard | −18.0 dB |
   | Max | −32.0 dB |

   **Note on older builds:** the threshold used to sit *below* the noise floor (the floor minus 2 to 8 dB). The pauses sit at the floor, so nothing fell under the threshold, and the expander only acted when DeepFilterNet3 had lowered the noise first. The threshold now sits above the floor, so the expander turns down the room tone on its own. If you tuned the settings against an older build, expect the expander to act much more strongly; raise the Safety margin or pick a gentler Reduction profile to compensate.

5. **Spectral Gate or nnnoiseless**: select one of these two options. The spectral gate runs at the pipeline rate. nnnoiseless always runs at 48 kHz.
6. **Adaptive EQ**: this step runs only when Adaptive EQ is on (the default). VOCAN measures the long-term spectrum of the speech in the take (frames more than 25 dB under the mean level count as background) and compares it with the ANSI S3.5 speech spectrum in four bands: low (160–200 Hz), low-mid (250–800 Hz), presence (1–4 kHz) and high (5–8 kHz). Each band is corrected by half of its deviation, and the whole EQ changes no frequency by more than 1.5 dB. A band is only boosted when the speech in it is at least 12 dB above the background. With less than 1 second of speech, nothing is corrected. The filters are a low shelf at 225 Hz, peaks at 450 Hz and 2 kHz, and a high shelf at 4.5 kHz, with gains fixed for the whole file. The log shows the decision for each band.
7. **Post-EQ and dynamics** (FFmpeg):
   - A channel relabel to mono (`pan=mono|c0=c0`), so players and encoders do not treat the single channel as front left.
   - A 2-pole high-pass filter (Q 1.0) and a 1-pole high-pass filter, both at 40 Hz. Together they form a 3rd-order Butterworth high-pass, 18 dB per octave.
   - Two wide EQ bands: −2.5 dB at 310 Hz and +1.7 dB at 2970 Hz.
   - A compressor. The threshold is about −12 dBFS. The ratio is 4:1. The attack time is 5 ms. The release time is 80 ms. The makeup gain is 4 dB (`makeup=1.585`: FFmpeg reads `makeup` as a linear factor, not in dB). A full-scale peak leaves the compressor at about −5 dBFS, so the chain does not clip even without normalization.
   - The **silence trim**, if it is on. It comes last in this chain, so the threshold judges the signal after every cleaning step has finished with it. See "Silence trimming" below.
8. **Normalization**: VOCAN uses the two-pass EBU R128 method (`loudnorm`), with padding for short files, or peak normalization. For speech of 3 seconds or more this is usually `loudnorm`'s dynamic mode; see "Loudness normalization" in Features and "Loudness normalization fallback" below. VOCAN measures the pass-1 stats on the processed temporary WAV file. This method keeps the pass-1 measurement and the pass-2 normalization on the same signal.
9. **Limiter**: if it is on, VOCAN brings the audio to the output sample rate, then runs `alimiter` at 192 kHz, where the highest sample is practically the true peak. The attack is 1 ms, with the same look-ahead, and the release 50 ms. A shorter attack is possible, but the converted file then goes over the ceiling (by 0.6 to 0.8 dB on speech with 0.1 ms).
10. **Silero VAD cut**: if speech detection is on, VOCAN detects the speech on the output of the normalization chain and appends the cut behind it. See "Silero VAD speech detection" below.
11. **Added silence**: if **Add silence** is on, VOCAN appends `adelay` and `apad` behind everything else. An `astats` filter in front of them counts the samples, so that a file the trim left empty is still reported.
12. **Encoding**: VOCAN writes the file in the format that you selected, in mono. VOCAN restores the original sample rate, or converts to the one set in **Sample rate** (Opus is always 48 kHz).

### Silence trimming

This section describes the threshold trim, which is the default. The speech-detection mode is described in "Silero VAD speech detection" below.

VOCAN builds this filter chain, and gives it to FFmpeg as part of a chain that already runs. `THRESHOLD` comes from the **Silence below** preset and `SILENCE` from the **Keep** preset; shown here at the defaults, Recommended and Tight:

```
silenceremove=start_periods=1:start_duration=0.05:start_threshold=-45dB:start_silence=0.05:detection=peak,
areverse,
silenceremove=start_periods=1:start_duration=0.05:start_threshold=-45dB:start_silence=0.05:detection=peak,
areverse
```

**Why it is built this way.** The recipe that circulates for this job is a single `silenceremove` with a start section and a stop section:

```
silenceremove=start_periods=1:start_duration=0.05:start_threshold=-45dB:
              stop_periods=1:stop_duration=0.35:stop_threshold=-45dB
```

That recipe does not trim the end of a file. A positive `stop_periods` does not mean "trim the tail" — it means "stop copying at the Nth silence", and FFmpeg then discards everything after that point. Measured on a 3.5-second test file (1 s of silence, 0.5 s of tone, a 0.5 s pause, 0.5 s of tone, 1 s of silence), that recipe returns **0.82 seconds**: it cut the file at the pause and threw the second half away. A negative `stop_periods` is no better — it deletes the pauses inside the line as well. Any voice-over take with a beat in the middle of it comes back mutilated, and nothing in the output says so.

VOCAN therefore trims the tail the same way it trims the head: it reverses the stream, runs the same head trim again, and reverses back. Both ends get identical treatment, and neither pass ever looks past the first sound it finds, so pauses inside the line survive by construction. The same 3.5-second test file returns **1.5 seconds** — both bursts and the beat between them.

**Why `detection=peak`.** By default FFmpeg compares the threshold with the RMS level of a 20 ms window, which for speech lies some 10 dB below its peaks. With that default, the same presets cut the quiet ends of words and left nothing at all of a quiet take. With peak detection, VOCAN keeps more of the speech, and in return a noisy room needs a higher preset.

**Why `start_silence`.** `start_duration=0.05` is the detection window: 50 ms of sound has to arrive before the filter accepts that the take has begun, so a single click above the threshold cannot anchor the trim. Without `start_silence`, FFmpeg *consumes* the audio it used to make that decision, and every take loses the first 50 ms of its own onset — on a plosive, that is the whole plosive.

So `start_silence` is never below 0.05: that floor cancels the detection window out, which is what makes the Tight preset an exact cut rather than a 50 ms bite. The **Keep** preset is added on top of the floor, and the mapping is exactly linear — Tight is `start_silence=0.05`, Short is `0.30`, Medium is `0.55`, Long is `1.05`. A file with no silence at either end comes through Tight sample for sample.

**Where it runs.** With the Automixer off, the trim is the whole `-af` chain. There is no cleaning chain for it to sit behind, so the threshold meets the raw recording — this is the case the presets exist for.

With the Automixer on, the trim goes **last**, appended to the end of the second FFmpeg pass, after the post-EQ and the compressor and before the loudness normalization. Trimming first would be cheaper, because every Rust DSP step would then see a shorter signal. It would also ask the threshold to tell speech from silence on the noisiest version of the audio that exists, before dereverb, the expander and the spectral gate have taken the noise out. On an untreated room that is exactly when the trim finds no silence and does nothing, so VOCAN pays for the reliability instead.

In both cases the trim is part of the filter chain that the loudness measurement pass uses as well as the encoding pass, so the signal that is measured is the signal that is normalized.

`areverse` buffers the whole stream inside FFmpeg. For voice-over takes this costs nothing. It is worth knowing before pointing VOCAN at hour-long files with this option on.

**One note on the interaction with other steps.** The 3-second threshold that picks the first loudness measurement is read from the untrimmed length, because that is all a probe can report without an extra process. It only decides which measurement is tried first, and the padded pass behind it catches any file that turns out to be too short.

### Silero VAD speech detection

This is the second mode of **Trim silence**. It replaces the threshold filter chain above. VOCAN never uses both in one run.

1. **Detection.** VOCAN starts one extra FFmpeg process per file. It decodes the file through the same filter chain the encode will apply in front of the cut — the loudness normalization if it is on, and with the Automixer on also the cleaned-up temporary file and its post-EQ and compressor — then to 16 kHz mono, and streams the samples to VOCAN. The model therefore hears the take at the level it will be delivered at, and its timestamps are on the timeline of the output. VOCAN feeds them, frame by frame, to the Silero VAD model, which runs in ONNX Runtime. The model returns a speech probability for each frame.
2. **Hysteresis.** Speech starts when the probability reaches 0.4. Speech ends only after the probability has stayed below 0.25 for five frames in a row (160 ms). This is Silero's own rule: a pause closes the speech when a quiet frame lies 100 ms after the first quiet one. The two limits and the minimum pause stop a single weak frame, such as a stop consonant, from chopping a word in half.
3. **Short bursts are ignored.** A speech burst shorter than 250 ms does not count. A click, a cough, or a chair creak cannot anchor the trim.
4. **One span.** VOCAN takes the start of the first speech burst and the end of the last one. Pauses between them stay, so a breath or a dramatic pause inside a line comes through untouched.
5. **The start moves back to the first sound.** The model is often late on the opening of a line: it can miss a sigh, a hum, or a first syllable, and a short first word falls under the 250 ms rule. So VOCAN walks back from the start of the span, over every frame that still sounds. A frame sounds when its peak is at most 40 dB under the level of the file and at least 10 dB over the noise floor in front of the speech (the 5th percentile of the per-frame peaks there). A frame within 10 dB of the level always sounds, so a take that opens on the voice keeps it. A pause of up to about 400 ms does not stop the walk, a longer one does. The end of the span is not moved. When in doubt, this errs toward keeping audio: a sound close in front of the line, such as a breath or a click, stays in for you to judge.
6. **Margins and fades.** VOCAN keeps 150 ms before the span and 150 ms after it. It applies a fade-in at the start and a fade-out at the end, each 100, 75, 50, 25 or 5 ms long (75 ms by default), in the shape of an S (`afade` with `curve=hsin`). Both fades sit inside the margins, so they never fall on speech. If the speech starts or ends closer than the length of the fade to the edge of the file, that fade is only as long as the room that is there. Speech at the very first sample gets no fade-in.
7. **No speech, no change.** If the model finds no speech, VOCAN does not trim or fade the file. Everything else you switched on, such as normalization or the Automixer, still applies. A take shorter than 250 ms counts as no speech. Stereo is mixed to mono for the detection, so a file whose channels cancel each other (opposite phase) also counts as no speech.
8. **Final chain.** VOCAN adds `atrim` and `afade` to the FFmpeg chain that already writes the output. This works the same with the Automixer on and with the Automixer off. The rest of the audio is not changed.

**Cost.** One extra FFmpeg process per file, for the detection decode. VOCAN keeps only the per-frame probabilities and peaks, not the audio, so memory use grows by about one megabyte per hour of audio.

**Quiet files.** The model judges speech partly by level, and a take recorded very quietly can be detected late, which would cut the start of the first word. So if the level of a file is below -20 dBFS, VOCAN decodes it a second time with a gain that brings that level to about -10 dBFS (at most +40 dB). The level is the 99th percentile of the per-frame peaks, not the single loudest sample, so one bump of the microphone does not hide that the take is quiet. Speech and pauses are raised together, so the model sees the same relation between them. This applies to the detection only. The audio that is written is never changed by it. A very quiet file therefore costs two extra FFmpeg processes instead of one.

**Model location.** VOCAN looks for the model in this order:

1. The path in the environment variable `VOCAN_SILERO_MODEL`, if it is set.
2. `models/silero_vad.onnx`, in the folder with the VOCAN executable file.
3. `silero_vad.onnx`, directly in the folder with the VOCAN executable file.

If VOCAN finds no model, the checkbox is disabled. ONNX Runtime is linked statically through the `ort` crate, so it is part of the executable file.

### Non-Automixer mode

When Automixer is off, FFmpeg processes the file directly. FFmpeg downmixes the file to mono (`aformat=channel_layouts=mono`), applies the silence trim, if it is on, and then only the loudness step or the peak-normalization step, then encodes the file. The loudness measurement hears the same downmixed, trimmed signal. VOCAN does not run the Rust DSP modules. VOCAN does not create temporary files.

### Spectral Gate

- The FFT size is 2048 samples. The hop size is 512 samples, for 75% overlap. VOCAN uses a Hann window.
- VOCAN pads the signal with one FFT frame of silence at each end before the analysis. Without this padding, the samples near each end receive only partial overlap-add: the file starts with an audible fade-in, and up to 2047 samples at the end (about 43 ms at 48 kHz) are never written and stay silent.
- An envelope follower tracks each frequency bin. Each bin has its own attack rate and release rate.
- The threshold is −45 dB, in dBFS of broadband noise RMS: white noise at an RMS of −45 dBFS puts every frequency bin right at the threshold. Tones read higher on this scale, so voiced speech sits well above it. The envelope rises fast and falls slowly, so it follows the peaks of the noise: in practice the reduction sets in a few dB under −45 dBFS of noise.
- Below the threshold, a bin is expanded at a 2:1 ratio: a bin 10 dB under the threshold is turned down another 10 dB.
- No bin is ever turned down by more than 12 dB. The gate runs before normalization, and this cap keeps it from taking out the quiet high bins of consonants on a quietly recorded take. Measured on white (broadband) noise: at −65 dBFS it comes out 12 dB lower, at −55 dBFS about 6 dB lower, and at −45 dBFS or louder it passes. Real room noise is rarely white: rumble puts its low bins above the threshold and leaves them alone, while the high-frequency hiss sits lower and is turned down more.

### nnnoiseless

- VOCAN uses the `nnnoiseless` crate. This crate is a Rust port of RNNoise.
- VOCAN scales the input to the 16-bit integer range that the model expects.
- The default dry/wet mix is 0.75. VOCAN compensates for one RNNoise frame of latency in the output.

### DeepFilterNet3 integration

- VOCAN sends the audio to the `deep-filter` executable through temporary WAV files, with 100 ms of silence appended so that the last samples of the take are processed too (see step 3 above). VOCAN runs it with `-D` (delay compensation) and an attenuation limit of 30 dB. VOCAN looks for this executable in this order: the file named by the `VOCAN_DEEPFILTER` environment variable, then `models/deep-filter` next to the VOCAN executable, then the folder of the FFmpeg executable.
- The model expects 48 kHz mono audio. VOCAN mixes the output with the original signal, at the ratio that you set.
- VOCAN reads and writes the WAV files with the `hound` library.

### Loudness normalization fallback

| File duration | Method |
| --- | --- |
| 3 seconds or longer | Standard two-pass EBU R128. Usually dynamic mode (see "Loudness normalization" in Features) |
| Shorter than 3 seconds | Two-pass EBU R128, with silence padding to at least 5 seconds for the measurement. One constant gain |
| Last resort | Peak normalization, to the target peak dBFS. The default target is −3 dBFS. The gain cannot exceed 40 dB. |

VOCAN always uses the padded method for files shorter than 3 seconds. This method gives the FFmpeg `loudnorm` filter enough time to measure the EBU R128 loudness. In pass 2, `loudnorm` uses that measurement only when the file fits its linear mode; otherwise it measures the short file itself and applies one gain, limited so that the highest sample stays under the −1.5 dB peak target. With the limiter on, VOCAN applies the gain itself for these files; see "Limiter" in Features.

The `loudnorm` filter has a silence gate at −70 LUFS. This gate excludes silence from the measurement. Pass 2 always normalizes the original file, without padding.

## Logs and Errors

VOCAN writes all log messages to the graphical interface. If FFmpeg fails, VOCAN captures the end of the FFmpeg error output (the last 600 characters, where FFmpeg states the reason, with the `loudnorm` summary taken out) and adds it to the log message.

For every finished file, the log says how it was normalized: `Processed (LUFS, dynamic)` or `Processed (LUFS, linear)`, with `measured with padding` for short files, `Processed (LUFS, gain … dB into the limiter)` for short files with the limiter on, `Processed (peak norm, gain … dB)`, `Converted (normalization off)`, or `Converted without normalization` with the reason when nothing usable could be measured. If one file causes a panic, VOCAN catches the panic and logs it. The panic does not stop the worker pool.

VOCAN uses the `tempfile` crate to manage temporary files. VOCAN deletes these files automatically. VOCAN also deletes the DeepFilterNet3 output folder after each run.

## Third-party components

- The Silero VAD model (`silero_vad.onnx`): MIT license, [snakers4/silero-vad](https://github.com/snakers4/silero-vad). The setup scripts download it. VOCAN does not include it in this repository.
- ONNX Runtime: MIT license, Microsoft. VOCAN gets it through the `ort` crate, which downloads a prebuilt copy at build time and links it into the executable file.

## License

The source files do not state a license. All rights belong to the original author, unless another document states otherwise.
