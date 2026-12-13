# Audyt przetwarzania dźwięku w VOCAN

Data: 2026-12-13 · gałąź `Development` · commit `88ddea3`

Ten dokument powstał wyłącznie z czytania kodu. Nie uruchamiałem testów, programu ani FFmpeg i nie przetwarzałem żadnych plików audio. Tam, gdzie wniosek zależy od tego, jak zachowuje się zewnętrzne narzędzie (FFmpeg, libvorbis, DeepFilterNet), sprawdziłem jego dokumentację albo kod źródłowy i zaznaczam to przy danym punkcie.

Każde ustalenie ma etykietę pewności:

- **[potwierdzone]**: kod VOCAN plus dokumentacja lub źródło narzędzia zewnętrznego (FFmpeg `ffmpeg-filters.html`, `af_loudnorm.c`, `af_sidechaincompress.c`, libvorbis `vorbisenc.c` i `lib/modes/setup_*.h`, DeepFilterNet `enhance_wav.rs`).
- **[wniosek]**: wynika z czytania kodu i rachunku, ale nikt tego nie zmierzył.
- **[nie do sprawdzenia czytaniem]**: zależy od wersji narzędzia albo od materiału, więc rozstrzyga to dopiero pomiar.

Dokument ma dwie części:

- **Część A**: przebieg pełnego przetwarzania jednego pliku i całego batcha. Co, czym, w jakiej kolejności, w jakim formacie sygnału i na jakich plikach.
- **Część B**: zgodność deklaracji z kodem. Co twierdzą README, UI i komentarze, a co kod robi naprawdę.

Na początek streszczenie najważniejszych ustaleń.

---

## 0. Najważniejsze ustalenia (do decyzji)

Te punkty to błędy tej samej klasy co wczorajszy problem z OGG: parametr FFmpeg albo DSP ma inne jednostki lub inne znaczenie, niż zakłada etykieta, komentarz albo README.

| # | Ustalenie | Pewność | Skutek |
|---|---|---|---|
| 1 | `loudnorm` z `LRA=1.0` prawie nigdy nie działa w trybie liniowym. FFmpeg zostaje przy trybie liniowym tylko wtedy, gdy zmierzone LRA ≤ 1 LU (i ≠ 0) i gdy szczyt po wzmocnieniu nie przekroczy −1,5 dBTP. Dla mowy to praktycznie nigdy nie zachodzi, więc filtr przechodzi w tryb **dynamiczny**: automatyczną regulację wzmocnienia (AGC) z oknem 3 s, limiterem i wewnętrznym upsamplingiem do 192 kHz. Gdy plik jest krótszy niż 3 s **i** tryb liniowy został odrzucony, filtr mierzy plik sam i **ignoruje** statystyki z przebiegu 1 z dopełnieniem ciszą. | potwierdzone (źródło `af_loudnorm.c`); gałąź < 3 s: częściowo, patrz B.1.2 | README („two-pass linear method”), komunikat w logu „LUFS 2-pass” i komentarze opisują coś innego niż to, co faktycznie słychać. Dynamika jest spłaszczana, a nie tylko przesuwany poziom. |
| 2 | `acompressor ... makeup=4` to mnożnik liniowy ×4, czyli **+12,04 dB**, a nie +4 dB. | potwierdzone (źródło `af_sidechaincompress.c`) | Przy włączonym Automixerze i **wyłączonej** normalizacji nic nie ogranicza poziomu, więc mowa o normalnym poziomie przekracza 0 dBFS i się **przesterowuje** przy zapisie. Test e2e sam to przyznaje (`tests/pipeline_e2e.rs:1031`). Margines 8 dB w zabezpieczeniu przed pustym plikiem jest policzony dla złej wartości. |
| 3 | Próg bramki widmowej (−45 „dB”) jest porównywany z **nieznormalizowanym** modułem FFT (N=2048, okno Hann). W praktyce odpowiada szumowi białemu o poziomie ok. **−74 dBFS RMS**, a dla sinusa ok. −99 dBFS. | wniosek (rachunek) | Bramka działa tylko na szum cichszy niż ok. −74 dBFS (dla szumu białego). Nagranie z szumem np. −60…−50 dBFS zostaje praktycznie nietknięte; w bardzo cichym studiu bramka zadziała, głównie przy wysokich częstotliwościach. Napis „−45 dB” sugeruje coś zupełnie innego. |
| 4 | Ekspander ma próg **poniżej** szumu tła zmierzonego przed DFN3 (percentyl 12 minus 2…8 dB). | wniosek | Bez DFN3 przerwy na poziomie szumu tła zostają powyżej progu, więc ekspander prawie nic nie robi. Podpowiedź w UI („Pushes the gaps between words down”) jest prawdziwa praktycznie tylko razem z DFN3. |
| 5 | README opisuje stary korektor. Brak w kodzie stałego „Voice EQ 50%” (120 Hz / 400 Hz / 2,5 kHz / 10 kHz); jego miejsce zajął opcjonalny **adaptacyjny EQ**. Brak też „six-band EQ”, HPF 70 Hz i półki 8 kHz; w kodzie jest HPF 40 Hz i dwa pasma (310 Hz, 2970 Hz). | potwierdzone (kod) | Dokumentacja nie opisuje tego, co program robi z dźwiękiem. |
| 6 | Nie każda kombinacja ustawień OGG Constant (CBR) da się zakodować. Stereo przy 44,1/48 kHz ma w libvorbis minimum 45 kbps, więc opcja **36 kbps nie przejdzie dla źródła stereo** (ścieżka bez Automixera zachowuje stereo). Mono 16 kHz akceptuje najwyżej 100 kbps, a mono 22,05 kHz najwyżej 90 kbps, więc **128 kbps nie przejdzie**. | potwierdzone (tabele libvorbis) | Taki plik kończy się błędem kodowania. Komentarz w `types.rs` opisuje pomiar wykonany tylko dla mono 44,1/48 kHz. |
| 7 | Gdy normalizacja albo Automixer jest włączona, VOCAN zawsze dodaje `-ar <częstotliwość źródła>`. | wniosek | Źródło 88,2/96 kHz wyeksportowane do MP3 prawdopodobnie się nie zakoduje, bo libmp3lame przyjmuje najwyżej 48 kHz. Jeśli sondowanie się nie powiedzie, plik jest po cichu przepróbkowany do 44,1 kHz. |
| 8 | Komunikat w logu „Converted without normalization (silent/empty)” pojawia się dla **każdego** pliku, gdy normalizacja jest po prostu wyłączona. | potwierdzone (kod) | Log jest mylący. |

Szczegóły i odwołania do kodu są w części B.

---

## Część A: przebieg pełnego przetwarzania

### A.1. Co oznacza „wszystkie opcje”

Dwie pary opcji wzajemnie się wykluczają, więc pełna konfiguracja wymaga wyboru:

- **Odszumianie**: bramka widmowa (Spectral gate) **albo** nnnoiseless. W UI to jeden przełącznik segmentowy (`src/app.rs:1690-1702`).
- **Przycinanie ciszy**: przycinanie progowe (`silenceremove`) **albo** Silero VAD. VAD zastępuje próg (`src/processing.rs:122-125`, `147-170`).

Poniżej opisuję konfigurację maksymalną:

- Automixer ON, a w nim Dereverb (DFN3) z post-filtrem, Downward expander, **nnnoiseless** i Adaptive EQ;
- Trim silence ON z **Silero VAD**;
- Normalize volume ON;
- format wyjściowy, np. OGG albo Opus.

Warianty z bramką widmową i z przycinaniem progowym zaznaczam tam, gdzie zmieniają przebieg.

Przykładowe źródło: `line01.wav`, 44,1 kHz, stereo, 6 s.

### A.2. Warstwa batcha (raz na uruchomienie)

```
START PROCESSING  (src/app.rs:524)
│
├─ 1. Walidacja folderów (validate_folders, app.rs:238)
│     • źródło musi istnieć,
│     • folder wyjściowy jest TWORZONY (create_dir_all), żeby dało się go kanonizować,
│     • odrzuca ten sam folder oraz wyjście zagnieżdżone w źródle.
│
├─ 2. Snapshot ustawień -> ProcessingOptions (app.rs:722)
│     • target_lufs = Some(x) tylko gdy Normalize ON,
│     • trim_silence_vad = checkbox && model dostępny.
│
├─ 3. Wątek roboczy: skan WalkDir po rozszerzeniach (ffmpeg.rs:63:
│     wav wave mp3 flac aiff aif ogg opus m4a aac wma mp2 ac3 dts mka)
│
├─ 4. Deduplikacja wyjść (app.rs:574-616)
│     • line01.wav i line01.mp3 -> ten sam plik wyjściowy -> drugi jest
│       POMIJANY z [ERROR]; na Windows porównanie bez rozróżniania wielkości liter.
│
├─ 5. rayon par_iter, pula = rdzenie - 1 (main.rs:27)
│     dla każdego pliku: catch_unwind(process_single_file)   (app.rs:637)
│     • błąd -> "[ERROR] Error <plik>: <powód>", reszta batcha leci dalej,
│     • panika -> "[ERROR] Panic while processing",
│     • sukces -> linia z rodzajem normalizacji (app.rs:646-666),
│     • OGG Variable: po zapisie VOCAN czyta CAŁY plik wyjściowy i liczy
│       średni bitrate stron audio (processing.rs:506) -> zakres w logu na końcu.
│
└─ 6. Koniec: "Processing finished." albo "Processing stopped by user."
```

**Stop** (`app.rs:1955-1969`) robi trzy rzeczy:

- ustawia flagę anulowania, więc pliki, które jeszcze nie wystartowały, są pomijane;
- zabija **wszystkie** działające procesy potomne (`proc::terminate_all`): FFmpeg i deep-filter;
- przerwane kodowanie kasuje swój plik `.vocan-partial` (`processing.rs:643-675`).

Przerwane pliki trafiają do logu jako `[ERROR]`, bo ich proces zakończył się niezerowym kodem. Tak samo działa zamknięcie okna (`app.rs:807-809`).

**Bramka pamięci** (`memory.rs`) dotyczy tylko Automixera. Każdy plik rezerwuje (czas trwania × częstotliwość DSP × 4 B × 2,5, a z DFN3 × 3,5) z budżetu równego 50% RAM. Krótkie pliki nigdy na siebie nie czekają.

### A.3. Jeden plik: Automixer ON, wszystkie moduły, VAD, normalizacja ON

Oznaczenia: **[FF]** to proces FFmpeg, **[DF]** to proces deep-filter, **[RS]** to kod Rust w pamięci.

```
process_single_file  (processing.rs:1147)
│
├─ a. Ścieżka wyjściowa: <out>/<ścieżka względna>/line01.<ext>; tworzy podfoldery.
├─ b. plan_trim (processing.rs:147): VAD ON -> sprawdza silnik ONNX i model.
│     Brak modelu kończy plik błędem, zanim zacznie się praca.
│
└─ process_with_rust_dsp  (processing.rs:766)
   │
   ├─ 1 [FF] SONDA: ffmpeg -i line01.wav  (stderr -> częstotliwość i czas trwania)
   │     source_sr = 44100 (gdy się nie uda: 44100 na sztywno)
   │     dsp_sr = 48000, bo DFN3 lub nnnoiseless jest włączony
   │     (bez nich dsp_sr = source_sr)
   │
   ├─ 2 bramka pamięci: rezerwacja ~6 s × 48k × 4 B × 3,5
   │
   ├─ 3 [FF] DE-ESSER -> potok
   │     ffmpeg -i line01.wav -vn -af deesser=i=0.4:m=0.5:f=0.5:s=o
   │            -ac 1 -ar 48000 -f f32le pipe:1
   │     de-esser działa na STEREO, potem downmix do MONO i resampling do 48 kHz
   │     wynik: Vec<f32>, mono, 48 kHz, w pamięci (bez pliku tymczasowego)
   │     pusty wynik -> błąd "decoded to no audio at all"
   │
   ├─ 4 [RS] OSZACOWANIE SZUMU TŁA (tylko gdy ekspander ON)
   │     RMS w oknach 25 ms (Hann, 50% zakładki), percentyl 12 -> noise_floor_db
   │     (na sygnale PRZED DFN3)
   │
   ├─ 5 [DF] DEREVERB DeepFilterNet3
   │     zapis: %TEMP%/vocan-scratch-<pid>/tmpXXXX.wav (f32, mono, 48 kHz, hound)
   │     deep-filter -D -a 30.0 -o <tmpdir> tmpXXXX.wav [--pf]
   │     odczyt: pierwszy *.wav z <tmpdir> (hound, dowolny format -> f32 mono)
   │     miks: out = dry·(1−mix) + wet·mix   (mix = suwak/100, domyślnie 0,8)
   │     pliki tymczasowe DFN3 są usuwane po powrocie z funkcji
   │
   ├─ 6 [RS] EKSPANDER W DÓŁ
   │     próg = noise_floor − (2…8 dB wg Safety margin)
   │     detektor RMS 3 ms, atak 10 ms, release 200 ms, hold 60 ms, kolano 3 dB
   │     tłumienie ograniczone profilem (−8/−12/−18/−32 dB)
   │
   ├─ 7 [RS] ODSZUMIANIE: nnnoiseless (mix 0,75, kompensacja 1 ramki = 10 ms)
   │     [wariant: bramka widmowa, FFT 2048 / hop 512, próg −45, ratio 2, przy dsp_sr]
   │
   ├─ 8 [RS] ADAPTACYJNY EQ (gdy ON)
   │     pomiar widma mowy w 4 pasmach względem ANSI S3.5,
   │     siła 0,5 × pewność (1–4 s mowy), limit ±1,5 dB,
   │     filtry: low shelf 225 Hz, peak 450 Hz Q0,67, peak 2 kHz Q0,55,
   │     high shelf 4,5 kHz; wpis do logu z decyzją dla każdego pasma
   │
   ├─ 9 [RS] (tylko przycinanie progowe) zabezpieczenie przed pustym plikiem:
   │     szczyt + 8 dB < próg -> błąd    [przy VAD pomijane]
   │
   ├─ 10 ZAPIS: %TEMP%/vocan-scratch-<pid>/tmpYYYY.wav (f32, mono, 48 kHz)
   │      zwolnienie bufora i rezerwacji pamięci
   │
   │   post_filters = pan=mono|c0=c0,
   │                  highpass=f=40:poles=2:width_type=q:width=1.0,
   │                  highpass=f=40:poles=1,
   │                  equalizer=f=310:width_type=q:width=0.339:g=-2.5,
   │                  equalizer=f=2970:width_type=q:width=0.271:g=1.7,
   │                  acompressor=threshold=0.251:ratio=4:attack=5:release=80:makeup=4
   │   [wariant progowy: + ",silenceremove=...,areverse,silenceremove=...,areverse"]
   │
   ├─ 11 [FF] POMIAR GŁOŚNOŚCI, przebieg 1 (czas ≥ 3 s)
   │      ffmpeg -i tmpYYYY.wav -af <post_filters>,loudnorm=I=T:TP=-1.5:LRA=1.0:
   │             print_format=json -f null -
   │      niepowodzenie -> [FF] wersja z dopełnieniem: apad=pad_dur=max(5, t+1),atrim,...
   │      niepowodzenie -> [FF] volumedetect -> normalizacja szczytowa (limit +40 dB)
   │      niepowodzenie -> Skipped (bez normalizacji)
   │      (czas < 3 s: przebieg standardowy jest pomijany, od razu wersja z dopełnieniem)
   │
   ├─ 12 łańcuch normalizacji jako napis:
   │      chain = <post_filters>,loudnorm=...:measured_*=...:linear=true
   │      (albo <post_filters>,volume=XdB, albo samo <post_filters>)
   │
   ├─ 13 [FF] DETEKCJA MOWY Silero VAD
   │      ffmpeg -i tmpYYYY.wav -af <chain>,aformat=channel_layouts=mono
   │             -ac 1 -ar 16000 -f f32le pipe:1
   │      ramki po 512 próbek (32 ms) -> ONNX -> prawdopodobieństwo + szczyt ramki
   │      poziom (p99 szczytów) < −20 dBFS -> [FF] DRUGI odczyt z volume=+G dB
   │      histereza 0,4/0,25, cisza 5 ramek, min. 8 ramek mowy,
   │      start cofany po "brzmiących" ramkach, margines 150 ms, wyciszenia 75 ms
   │      -> vad_cut = asetpts,atrim=start:end,asetpts,afade=in,afade=out
   │      brak mowy -> vad_cut = brak (plik nieprzycięty, wpis w logu)
   │
   ├─ 14 [FF] KODOWANIE KOŃCOWE
   │      ffmpeg -y -i tmpYYYY.wav -vn
   │             -af <chain>[,<vad_cut>]
   │             -ar 44100                     <- przywrócenie częstotliwości źródła
   │             -c:a <kodek> <argumenty formatu>
   │             <out>/line01.vocan-partial.<ext>
   │      sukces -> rename na <out>/line01.<ext>  (atomowo w obrębie katalogu)
   │      błąd -> usunięcie .vocan-partial, plik docelowy nietknięty
   │
   └─ 15 tmpYYYY.wav usunięty przy wyjściu z funkcji (Drop NamedTempFile)
```

**Argumenty formatu** (`processing.rs:458-618`) dodawane w kroku 14:

| Format | Argumenty |
|---|---|
| ADPCM WAV | `-c:a adpcm_ima_wav` |
| PCM 16 / PCM 24 | `-c:a pcm_s16le` / `-c:a pcm_s24le` |
| FLAC | `-c:a flac` |
| MP3 | `-c:a libmp3lame -b:a Nk` (N: 32/48/64/128/256/320) |
| OGG Variable (domyślny) | `-c:a libvorbis -q:a Q` (Q: 0…10, domyślnie 4) |
| OGG Constant | `-c:a libvorbis -b:a Nk -minrate Nk -maxrate Nk` (N: 36/48/64/128) |
| Opus | `-c:a libopus -b:a Nk -vbr on -compression_level 10 -application voip\|audio [-frame_duration 60] -ac 1 -ar 48000 -map_metadata -1 -fflags +bitexact -flags:a +bitexact` (voip i ramki 60 ms dla N ≤ 48) |

Dla Opus ostatnie `-ar 48000` wygrywa z wcześniejszym `-ar <źródło>`, a `-map_metadata -1` usuwa tagi. Pozostałe formaty dziedziczą metadane źródła (domyślne zachowanie FFmpeg).

### A.4. Format sygnału na każdym etapie (przykład: 44,1 kHz stereo, konfiguracja z A.3)

| Etap | Gdzie | Częstotliwość | Kanały | Typ próbek |
|---|---|---|---|---|
| Wejście | plik | 44,1 kHz | 2 | wg pliku |
| De-esser | FF | 44,1 kHz | 2 | float (wewnętrznie FF) |
| Po de-esserze | potok → RS | **48 kHz** | **1** | f32 |
| Szum tła, DFN3, ekspander, nnnoiseless, EQ | RS / DF | 48 kHz | 1 | f32 |
| Plik pośredni | dysk | 48 kHz | 1 | f32 WAV |
| post_filters, kompresor | FF | 48 kHz | 1 | float/double |
| `loudnorm` (tryb dynamiczny) | FF | **192 kHz** (upsampling wewnętrzny) | 1 | double |
| Cięcie VAD | FF | 192 kHz | 1 | |
| Wyjście | plik | **44,1 kHz** (Opus: 48 kHz) | **1** | wg kodeka |
| Detekcja VAD (osobny proces) | FF → RS | 16 kHz | 1 | f32 |

Bez DFN3 i bez nnnoiseless cały łańcuch Rust działa przy 44,1 kHz i jest tylko jedno przepróbkowanie: w górę do 192 kHz w `loudnorm` i z powrotem.

**Automixer zawsze daje wyjście mono**, niezależnie od formatu. Ścieżka bez Automixera zachowuje liczbę kanałów źródła; wyjątkiem jest Opus, który zawsze jest mono.

### A.5. Jeden plik: Automixer OFF

```
process_single_file (processing.rs:1173-1258)
│
├─ prefix = [aformat=channel_layouts=mono  (tylko Opus)]
│           [,silenceremove...areverse...  (tylko przycinanie progowe)]
│
├─ Normalizacja ON:
│   1 [FF] sonda (częstotliwość + czas)
│   2 [FF] przebieg 1 na pliku ŹRÓDŁOWYM z prefiksem (-> z dopełnieniem -> szczytowa)
│   3 [FF] (VAD) detekcja na <prefix>,<loudnorm|volume>
│   4 [FF] kodowanie: -af <prefix>,<loudnorm|volume>[,<vad_cut>] -ar <źródło> <format>
│
└─ Normalizacja OFF:
    1 [FF] (VAD) detekcja na surowym pliku
    2 [FF] kodowanie: -af <prefix lub mono,vad_cut>   (BEZ -ar, bez sondy)
```

Plików tymczasowych nie ma; jedynym plikiem pośrednim jest `.vocan-partial`.

### A.6. Liczba procesów na plik

| Konfiguracja | Minimum | Maksimum |
|---|---|---|
| Bez Automixera, bez normalizacji | 1 FF | 1 FF (+2 przy VAD) |
| Bez Automixera, z normalizacją | 3 FF (sonda, przebieg 1, kodowanie) | 5 FF (+ dopełnienie + szczyt) |
| Automixer, bez normalizacji | 3 FF (sonda, de-esser, kodowanie) | 3 FF (+2 przy VAD) |
| Automixer, z normalizacją | 4 FF | 6 FF |
| + Silero VAD | +1 FF | +2 FF (cichy plik) |
| + DFN3 | +1 deep-filter | +1 deep-filter |

Najgorszy przypadek pełnej konfiguracji: plik ≥ 3 s, przebieg standardowy i z dopełnieniem zawiodły, plik cichy dla VAD. Daje to **8 procesów FFmpeg i 1 deep-filter** (sonda, de-esser, standard, dopełnienie, volumedetect, VAD, drugi odczyt VAD, kodowanie).

---

## Część B: zgodność deklaracji z kodem

Kolumna „Źródło deklaracji” wskazuje, skąd pochodzi twierdzenie: README (numer wiersza), UI (tekst w `app.rs`) albo komentarz w kodzie.

### B.1. Normalizacja głośności

| Deklaracja | Źródło deklaracji | Co robi kod | Werdykt |
|---|---|---|---|
| „VOCAN uses a two-pass linear method” | README:25; komentarz `processing.rs:757-760`; UI `app.rs:165` („Two-pass EBU R128”); log „LUFS 2-pass” | Przebieg 1 z `LRA=1.0` (`ffmpeg.rs:283`, `318`), przebieg 2 z `linear=true` i `LRA=1.0` (`ffmpeg.rs:409-411`). | **NIEZGODNE w praktyce** (szczegóły w B.1.1) |
| ≥ 3 s: standard; < 3 s: z dopełnieniem do ≥ 5 s; potem szczytowa z limitem 40 dB; potem Skipped | README:23-28, 398-404 | `decide_normalization` (`processing.rs:259-285`), `pad_secs = max(5, t+1)` (`:352`) | ZGODNE (sama logika decyzji) |
| „Pass 2 always normalizes the original file, without padding” | README:406 | `norm_filter` buduje `loudnorm` bez `apad` (`:428-442`) | ZGODNE, ale patrz B.1.2: dla plików < 3 s statystyki z dopełnieniem nie sterują wzmocnieniem |
| Pomiar przebiegu 1 na przetworzonym pliku tymczasowym | README:307 | `measure_and_decide_normalization(&temp_wav_path, ... Some(&post_filters))` (`:1067-1075`) | ZGODNE |
| Normalizacja szczytowa do zadanego dBFS | README:402; UI | `volumedetect` → `max_volume` (szczyt próbkowy) → `volume=XdB` | ZGODNE. Szczyt próbkowy, nie true peak; UI ostrzega o tym powyżej −1 dBFS. |
| Analiza folderu: „average LUFS” | README:101-103 | średnia arytmetyczna wartości LUFS z `measure_lufs` na plikach źródłowych, bez dopełnienia (`app.rs:449-511`) | ZGODNE. Średnia jest arytmetyczna w dB, nie energetyczna; krótkie pliki mogą wypaść jako „Skipped in analysis”. |

#### B.1.1. `loudnorm` prawie zawsze działa w trybie dynamicznym **[potwierdzone]**

Według dokumentacji FFmpeg (opcja `linear`): „Target LRA shouldn't be lower than source LRA and the change in integrated loudness shouldn't result in a true peak which exceeds the target TP. If any of these conditions aren't met, normalization mode will revert to dynamic.”

W `af_loudnorm.c` (`init()`) tryb liniowy jest wybierany tylko wtedy, gdy spełnione są wszystkie warunki:

```
measured_tp != 99 && measured_thresh != -70 && measured_lra != 0 && measured_i != 0
&& (measured_tp + (target_i - measured_i)) <= target_tp
&& measured_lra <= target_lra
```

VOCAN ustawia `target_lra = 1.0` LU, czyli minimum dozwolone przez filtr (zakres 1–50, domyślnie 7). Dłuższe nagrania mowy mają typowo LRA kilka do kilkunastu LU. Krótkie ujęcie (3–6 s) mieści tylko kilka okien krótkookresowych, więc jego LRA może wyjść małe albo równe 0. Wartość 0 to jednak wartość-strażnik (sentinel), która też wyklucza tryb liniowy. Dlatego:

- dla praktycznie każdego realnego nagrania `loudnorm` przechodzi w **tryb dynamiczny**: AGC liczone z głośności krótkookresowej (okno 3 s), z docelowym zakresem 1 LU i limiterem true-peak −1,5 dBTP. Dokumentacja dodaje: „In dynamic mode … the audio stream will be upsampled to 192 kHz”;
- nawet przy LRA ≤ 1 tryb liniowy odpada, gdy po wzmocnieniu szczyt przekroczyłby −1,5 dBTP. To częste, gdy ciche nagranie trzeba podnieść.

Skutek: wynik ma zadaną głośność zintegrowaną, ale **dynamika jest dodatkowo ściskana**. W Automixerze dzieje się to na wierzchu `acompressor`. README, UI i log mówią o liniowej normalizacji dwuprzebiegowej, której w praktyce nie ma. Komunikat „Processed (LUFS 2-pass)” mówi, o co VOCAN poprosił, a nie co FFmpeg zrobił.

Test `pipeline_e2e.rs:111-114` tego nie wykryje. Sprawdza tylko, czy wynik trafia w −16 ±0,5 LUFS, a tryb dynamiczny też w to trafia.

**Weryfikacja do zrobienia samodzielnie.** Do przebiegu 2 dopisz `:print_format=json`. FFmpeg wypisze wtedy pole `"normalization_type"`, które dla mowy powinno pokazać `"dynamic"`.

**Kierunki naprawy.** Do wyboru jest:

- podnieść `LRA` (np. do 20 albo do maksimum 50), żeby tryb liniowy stał się osiągalny;
- przyjąć tryb dynamiczny świadomie i opisać go w README;
- zrezygnować z `loudnorm` w przebiegu 2 i liczyć wzmocnienie samemu (`volume=` z `target_i − measured_i`), z osobnym limiterem.

#### B.1.2. Pliki krótsze niż 3 s: statystyki z dopełnieniem nie sterują wzmocnieniem **[potwierdzone źródłem, poza jednym krokiem; skutek: wniosek]**

Pierwsza ramka, którą dostaje filtr, ma długość pobraną w `activate()`: `ff_inlink_consume_samples(inlink, nb_samples, nb_samples, &in)` z `nb_samples = frame_size(sr, 3000)` dopóki `frame_type == FIRST_FRAME`. To potwierdzone dosłownie. Niepotwierdzony dosłownie jest jeden krok: że przy końcu strumienia krótszego niż 3 s FFmpeg oddaje całą resztę jako jedną krótszą ramkę (mechanizm EOF w `avfilter.c`). To standardowe zachowanie, ale cytatu brak. Jeśli tak jest, pierwsza ramka pliku < 3 s to cały plik i działa poniższa gałąź.

W `af_loudnorm.c` (`filter_frame()`) jest gałąź:

```
if (s->frame_type == FIRST_FRAME && in->nb_samples < frame_size(sample_rate, 3000)) {
    ff_ebur128_loudness_global(s->r128_in, &global);   // własny pomiar filtra
    ... ff_ebur128_sample_peak(...)                     // szczyt próbkowy
    offset    = pow(10., (target_i - global) / 20.);
    offset_tp = true_peak * offset;
    s->offset = offset_tp < target_tp ? offset : target_tp / true_peak;
    s->frame_type = LINEAR_MODE;
}
```

`frame_type` startuje jako `FIRST_FRAME` i zostaje nim, gdy warunek trybu liniowego z B.1.1 nie przeszedł. Przy `LRA=1.0` to typowe; przy krótkim pliku z dopełnieniem `measured_lra` może też wyjść 0, co blokuje tryb liniowy. W takim przypadku dla wejścia krótszego niż 3 s filtr:

- **sam** mierzy głośność niedopełnionego pliku;
- **ignoruje** `measured_I` z przebiegu 1 z dopełnieniem;
- ogranicza wzmocnienie szczytem próbkowym do −1,5 dB.

Przebieg z dopełnieniem nadal decyduje o tym, czy plik dostanie `loudnorm`, czy normalizację szczytową. Samo wzmocnienie liczy jednak filtr na nowo. Dla bardzo krótkich wejść (< 400 ms, poniżej jednego bloku bramkowania R128) pomiar globalny filtra może być nieokreślony, a wtedy wzmocnienie wyznacza tylko limit szczytu. Tej części nie da się rozstrzygnąć czytaniem.

#### B.1.3. Detekcja VAD słyszy regulator **[wniosek]**

`vad.rs:114-120` wyjaśnia, czemu detekcja **nie** używa regulatora poziomu (`dynaudnorm`): podnosi pauzy do poziomu mowy i model bierze oddechy za mowę. Tymczasem VAD dostaje łańcuch normalizacji (`processing.rs:1078-1081`, `1227-1230`), a ten w praktyce jest dynamicznym `loudnorm` (B.1.1), czyli też regulatorem. Ma wolne okno 3 s i bramkę, więc efekt jest prawdopodobnie słabszy niż przy `dynaudnorm`. Mimo to założenie z komentarza nie jest spełnione. Tylko pomiar na prawdziwych nagraniach pokaże, czy to przesuwa cięcia.

### B.2. Automixer: łańcuch i parametry

| Deklaracja | Źródło deklaracji | Co robi kod | Werdykt |
|---|---|---|---|
| Kolejność: de-esser → dereverb → ekspander → odszumianie → EQ → post-EQ/kompresor → normalizacja | README:78-87, 279-308; UI `app.rs:160-162` | `processing.rs:818-1120` w tej kolejności; szum tła liczony przed DFN3 | ZGODNE |
| De-esser `deesser=i=0.4:m=0.5:f=0.5:s=o` | README:285 | `processing.rs:24-26` | ZGODNE. Znaczenie opcji potwierdzone w dokumentacji FFmpeg (`i` czułość, `m` tłumienie, `f` zachowana treść, `s=o` wyjście przetworzone). |
| Łańcuch Rust przy częstotliwości źródła; 48 kHz tylko z DFN3 lub nnnoiseless; przywrócenie częstotliwości przy kodowaniu (Opus 48 kHz) | README:283 | `processing.rs:787-788`, `1089`, `1115`; Opus `:609` | ZGODNE |
| Komentarze „the DSP stage above always runs at a fixed 48kHz” | `processing.rs:399-406`, `1095-1096`; test `:1542-1547` | nieaktualne, patrz wiersz wyżej | **KOMENTARZ NIEAKTUALNY** |
| „Voice EQ … static bank … 50% strength” (120 Hz −3, 400 Hz −1,5, 2,5 kHz +2, 10 kHz +1,5); „always applies the Voice EQ” | README:86, 248, 300 | Nie ma takiego korektora. Jest **adaptacyjny EQ** (`audio_effects.rs:223-782`): pomiar względem widma ANSI S3.5, pasma 225 / 450 / 2000 / 4500 Hz, siła 0,5 × pewność, limit ±1,5 dB, **opcjonalny** (checkbox, domyślnie ON) | **NIEZGODNE (README opisuje stary projekt)** |
| Post-EQ: HPF 2+1 bieguny przy 70 Hz, pięć pasm 90/175/360/1350/4246 Hz, półka 8 kHz; „six-band parametric EQ” | README:87, 302-304 | HPF 40 Hz (2-biegunowy Q=1 i 1-biegunowy, razem Butterworth 3. rzędu, 18 dB/okt.), `equalizer` 310 Hz −2,5 dB Q0,339 i 2970 Hz +1,7 dB Q0,271, plus `pan=mono` (`processing.rs:29-46`). Sam komentarz o Butterworthcie jest poprawny. | **NIEZGODNE** |
| Kompresor: próg ok. −12 dBFS, 4:1, atak 5 ms, release 80 ms, **makeup 4 dB** | README:305; komentarz `processing.rs:966` („makeup is +4 dB”) | `threshold=0.251` (liniowo, −12 dBFS), poprawnie; `makeup=4` to **mnożnik ×4 = +12,04 dB** | **NIEZGODNE** (B.2.1) |
| Brak sygnału po de-esserze → błąd zamiast pustego pliku | README:285 | `processing.rs:871-873` | ZGODNE. Uzasadnienie w README („the trim removed all of it”) jest nieaktualne: w Automixerze przycinanie działa dopiero w kroku 14, nie w de-esserze. |
| Automixer daje wyjście mono | UI `app.rs:1727-1728` („Stereo sources are downmixed to mono”) | `-ac 1` w de-esserze (`:822`) + `pan=mono` | ZGODNE z UI; **README tego nie mówi** |

#### B.2.1. `makeup=4` to +12 dB i ryzyko przesterowania **[potwierdzone]**

Definicja w `af_sidechaincompress.c`: `{ "makeup", ..., {.dbl=1}, 1, 64, ... }`. Zastosowanie: `dst[c] = src[c] * level_in * (gain * makeup * mix + (1. - mix));`. Dokumentacja: „Set the amount by how much signal will be amplified after processing. Default is 1. Range is from 1 to 64.” To mnożnik liniowy, więc ×4 to +12,04 dB.

Konsekwencje:

1. **Automixer ON i normalizacja OFF prowadzą do przesterowania [wniosek].** Nic za kompresorem nie ogranicza poziomu. Przy detekcji RMS sygnał poniżej progu (−12 dBFS z kolanem ok. ±4,5 dB) dostaje pełne +12 dB. Mowa o RMS −20 dBFS wychodzi z RMS ok. −8 dBFS, a jej szczyty (współczynnik szczytu mowy to typowo 10–15 dB) przekraczają 0 dBFS. Konwersja do PCM, ADPCM i FLAC obcina je twardo; formaty stratne zakodują przekroczenie, które przy odtwarzaniu też się obetnie. Komentarz w `tests/pipeline_e2e.rs:1031-1033` to przyznaje: „The Automixer's compressor makeup lands a pure tone on 0 dBFS even in a PCM file when nothing normalizes it”. Z normalizacją ON problem znika: dynamiczny `loudnorm` ma limiter, a ścieżka szczytowa liczy wzmocnienie z pomiaru za kompresorem.
2. **Zabezpieczenie przed pustym plikiem** (`processing.rs:973-996`) zakłada, że post-łańcuch doda najwyżej ok. 5,7 dB (komentarz wymienia +4 i +1,7), i stosuje margines 8 dB. Faktycznie dodaje do ok. 13,7 dB. Plik, którego szczyt leży między (próg − 13,7) a (próg − 8) dB, zostanie odrzucony, choć po post-łańcuchu przeszedłby przez próg. Komentarz nazywa ten kierunek błędu „far worse”. Praktyczny zasięg jest mały, bo dotyczy nagrań ze szczytem rzędu −53…−59 dBFS dla presetu Recommended, a `silenceremove` patrzy na RMS, nie na szczyt. Mimo to założenie jest błędne.
3. Test `automixer_pipeline_produces_finite_non_clipping_output` (`pipeline_e2e.rs:119-156`) **nie może** wykryć przesterowania. Ma normalizację ON (`base_opts`), a próbki czyta z PCM24 jako liczby całkowite, więc |s| ≤ 1,0 zawsze, a sprawdzany pułap to 1,05.

#### B.2.2. Bramka widmowa: próg w nieznormalizowanej skali FFT **[wniosek z rachunku]**

Kod: `audio_effects.rs:96`, `165`, `171-184`, domyślnie `threshold_db = -45.0` (`:46`). Moduł `|X[k]|` pochodzi z `rustfft` bez normalizacji; normalizacja `1/fft_size` jest dopiero przy transformacie odwrotnej (`:196`).

Dla okna Hann N = 2048: Σw ≈ 1024, √Σw² ≈ 27,7. Stąd:

- sinus o pełnej skali daje w swoim prążku |X| ≈ 512 (+54 dB), więc próg −45 odpowiada sinusowi o poziomie ok. **−99 dBFS**;
- szum biały o RMS σ daje |X| ≈ 27,7·σ, więc próg odpowiada szumowi o RMS ok. **−74 dBFS**.

Przykład: szum na poziomie −60…−50 dBFS jest kilkanaście dB **nad** progiem, więc jego prążki dostają wzmocnienie 1,0. W bardzo cichym studiu (szum w okolicy −74 dBFS lub niżej) bramka zadziała, zwłaszcza na prążkach wysokich częstotliwości szumu różowego albo brązowego, które leżą niżej niż średnia. Która sytuacja przeważa, zależy od materiału. Pewne jest tylko to, że „−45 dB” w kodzie nie znaczy −45 dBFS. Kod robi formalnie to, co opisuje README („the threshold sets the expansion knee”), ale nazwa w UI („Intelligent noise removal”) obiecuje znacznie więcej. Pozostałe parametry są zgodne z README:380-382: FFT 2048, hop 512 (75%), Hann, dopełnienie o jedną ramkę FFT z każdej strony, osobne obwiednie atak i release dla każdego prążka, kompensacja COLA 2/3.

#### B.2.3. Ekspander: działa w praktyce tylko razem z DFN3 **[wniosek]**

| Deklaracja | Źródło deklaracji | Co robi kod | Werdykt |
|---|---|---|---|
| Szum tła: RMS 25 ms, 50% zakładki, Hann, normalizacja przez Σw², percentyl 12; na sygnale przed DFN3; za krótki lub za cichy plik → pominięcie | README:286 | `audio_effects.rs:1171-1250`, `processing.rs:884-888` | ZGODNE |
| Próg = szum tła − margines 2…8 dB; profile −8/−12/−18/−32 dB; detektor RMS ok. 3 ms; kolano, atak, release, hold | README:288-295 | `:1108-1122`, `:1269-1423` (kolano 3 dB, atak 10 ms, release 200 ms, hold 60 ms) | ZGODNE |
| „Pushes the gaps between words down, without gating them to silence” | UI `app.rs:1631` | patrz niżej | **ZALEŻY OD DFN3** |

Szum w przerwach **jest** szumem tła, czyli tym, co mierzy percentyl 12. Detektor 3 ms z obwiednią w dB śledzi więc poziom bliski szumowi tła, a próg leży 2…8 dB **niżej**. Przerwy zostają nad progiem, a ekspander ich nie tłumi; komentarz w kodzie mówi to wprost: „room tone … never touched” (`audio_effects.rs:1116-1118`).

Inaczej jest z DFN3. Przy miksie 80% resztkowy szum to ok. 20% sygnału oryginalnego (−14 dB) plus mokra ścieżka. Spada więc poniżej progu liczonego jeszcze przed DFN3, a ekspander dokłada pełną głębokość profilu. Wtedy działa jak ograniczona bramka.

Bez DFN3 ekspander rusza tylko fragmenty cichsze od szumu tła. Etykieta „compute heavy” w UI też jest wątpliwa: ekspander to O(n) z jednym `exp2` na próbkę.

#### B.2.4. DeepFilterNet3 **[potwierdzone źródłem `enhance_wav.rs`]**

| Deklaracja | Źródło deklaracji | Co robi kod | Werdykt |
|---|---|---|---|
| `-D` wyrównuje wyjście z wejściem próbka w próbkę | README:287 | `audio_effects.rs:1052` | ZGODNE (`-D`: „Compensate delay of STFT and model lookahead”) |
| Limit tłumienia 30 dB; opcjonalny `--pf` | README:287 | `-a 30.0` na sztywno, `--pf` z checkboxa | ZGODNE (`-a`: „Attenuation limit in dB”; domyślna wartość CLI to 100) |
| WAV przez `hound`, bez dodatkowego FFmpeg | README:287, 394 | `write_wav_f32` / `read_wav_f32` | ZGODNE |
| Kolejność wyszukiwania: zmienna środowiskowa → `models/` → folder FFmpeg | README:392 | `audio_effects.rs:990-1012` | ZGODNE |
| Miks suchy/mokry wg suwaka | README:287 | `:1083-1090` | ZGODNE co do proporcji, ale patrz niżej: końcówka pliku |
| „If wet was shorter (it shouldn't be), fill with dry.” | komentarz `audio_effects.rs:1089` | Przy `-D` wyjście mokre **jest** krótsze | **KOMENTARZ NIEPRAWDZIWY** (patrz niżej) |

**Końcówka pliku z DFN3 [potwierdzone źródłem; wartość opóźnienia: wniosek].** W `enhance_wav.rs` bufor wyjściowy ma długość wejścia, a `-D` wycina z jego **początku** `delay` próbek (`enh.slice_axis_inplace(Axis(1), Slice::from(delay..))`). Wejście nie jest wcześniej dopełniane zerami, więc wyjście jest o `delay` próbek **krótsze**. `delay = fft_size − hop_size + lookahead × hop_size`; dla parametrów DFN3 (960 / 480 / lookahead 2) to ok. 1440 próbek, czyli ok. 30 ms przy 48 kHz. Do tego ostatnia niepełna ramka (< 480 próbek) nie jest przetwarzana i zostaje zerami.

VOCAN uzupełnia brakującą końcówkę sygnałem suchym (`:1090`). Ostatnie ok. 30–40 ms każdego pliku jest więc **bez dereverbu i odszumiania** (100% suche), a tuż przed nimi jest krótki fragment o poziomie 0,2 × sygnał suchy. Zwykle wypada to w ciszy na końcu, gdzie szum na chwilę wraca do pełnego poziomu. Przycinanie końca (próg lub VAD) może to usunąć. Naprawa: dopełnić wejście DFN3 zerami o `delay` (+ jedna ramka) i obciąć wynik do długości wejścia.

Uwaga drobna: CLI zapisuje wyjście w częstotliwości wejścia (i samo przepróbkowuje), więc wymóg 48 kHz po stronie VOCAN jest zachowawczy. `read_wav_f32` nie sprawdza częstotliwości pliku wyjściowego; przy obecnym CLI nie ma to znaczenia.

#### B.2.5. nnnoiseless

| Deklaracja | Źródło deklaracji | Co robi kod | Werdykt |
|---|---|---|---|
| Skalowanie do zakresu 16-bit, mix 0,75, kompensacja 1 ramki opóźnienia | README:386-388 | `audio_effects.rs:802-855` | ZGODNE |

Drobne: ostatnia ramka (≤ 10 ms) nie ma odpowiednika mokrego, więc zostaje w niej tylko `dry × 0,25`, czyli skok −12 dB na samym końcu pliku. Komentarz `:839-843` to przyznaje. Zwykle wypada to w ciszy; wystarczyłoby przepchnąć przez model jedną dodatkową ramkę zer.

Nazwa pola `automixer_nn_dereverb` i komentarz `app.rs:46` („pseudo-dereverb”) są mylące: to odszumiacz.

### B.3. Przycinanie ciszy

| Deklaracja | Źródło deklaracji | Co robi kod | Werdykt |
|---|---|---|---|
| `silenceremove` (głowa) → `areverse` → `silenceremove` → `areverse`; bez `stop_periods` | README:314-332 | `processing.rs:64-111` | ZGODNE |
| `start_silence` = 0,05 + Keep (0,05 / 0,30 / 0,55 / 1,05) | README:334-336 | `:69-74` | ZGODNE; znaczenie opcji potwierdzone w dokumentacji FFmpeg |
| Tight „cuts at the first and last sample above the threshold” | README:51, UI `app.rs:1521` | zależy od detekcji w `silenceremove` (domyślnie RMS w oknie ok. 20 ms) | **[nie do sprawdzenia czytaniem]**: cięcie ma ziarnistość okna detekcji, a filtr przepisano w FFmpeg 6.1. Liczby 0,82 s i 1,5 s w README:330-332 to pomiary zależne od wersji. |
| Automixer: przycinanie na końcu post-łańcucha, przed normalizacją; pomiar i kodowanie widzą ten sam sygnał | README:306, 340-342 | `processing.rs:1054-1057` | ZGODNE |
| Bez Automixera: przycinanie jako prefiks pomiaru i kodowania | README:338 | `:1193-1204` | ZGODNE |
| „In the pipeline it still runs first, ahead of everything in Clean up.” | komentarz `app.rs:1443` | odwrotnie: w Automixerze przycinanie jest **ostatnie** | **KOMENTARZ NIEPRAWDZIWY** |
| Bez Automixera całkowicie cichy plik jest zapisywany jako pusty | README:57 | brak zabezpieczenia w ścieżce bez Automixera | ZGODNE (udokumentowane ograniczenie) |

### B.4. Silero VAD

| Deklaracja | Źródło deklaracji | Co robi kod | Werdykt |
|---|---|---|---|
| Progi 0,4 / 0,25; koniec mowy po 5 cichych ramkach (160 ms) | README:353 | `vad.rs:53-69`, `207-261` (`min_silence_frames = ceil(0.1/0.032) = 4`, warunek `i - from >= 4`, czyli 5 ramek) | ZGODNE |
| Fragmenty mowy krótsze niż 250 ms są ignorowane | README:354 | `ceil(0.25/0.032) = 8` ramek, czyli faktycznie ≥ 256 ms | ZGODNE (różnica pomijalna) |
| Start cofany po „brzmiących” ramkach: −40 dB od poziomu, +10 dB nad szumem (p5), −10 dB zawsze, przerwa ≤ 400 ms | README:356 | `vad.rs:271-294` | ZGODNE |
| Marginesy 150 ms, wyciszenia 75 ms wewnątrz marginesów | README:357 | `vad.rs:314-374` | ZGODNE |
| Ratunek dla cichych plików: poziom (p99 szczytów) < −20 dBFS → drugi odczyt ze wzmocnieniem do ok. −10 dBFS, maks. +40 dB | README:363 | `vad.rs:108-130`, `498-500` | ZGODNE. Przy normalizacji ON detekcja słyszy już znormalizowany sygnał, więc ratunek praktycznie dotyczy tylko trybu bez normalizacji. |
| „It decodes the file to 16 kHz mono” | README:352 | detekcja dekoduje **przez cały łańcuch** (Automixer: plik tymczasowy + post_filters + normalizacja; bez Automixera: źródło + prefiks + normalizacja), a cięcie trafia **za** normalizację (`processing.rs:1078-1091`, `1226-1234`) | **README NIEPEŁNY**: nie mówi, że VAD działa na sygnale po normalizacji; komentarze w kodzie mówią to poprawnie. Patrz też B.1.3. |
| Brak mowy → bez przycinania i bez wyciszeń | README:358 | `processing.rs:208-213` | ZGODNE |
| Koszt: +1 proces FFmpeg (+2 dla cichego pliku) | README:361 | `vad.rs:496-500` | ZGODNE |

### B.5. Formaty wyjściowe

| Deklaracja | Źródło deklaracji | Co robi kod | Werdykt |
|---|---|---|---|
| „MP3. … from 36 to 320 kbps” | README:97 | 32/48/64/128/256/320 (`types.rs:261`) | **README NIEAKTUALNY** |
| „OGG Vorbis. You can set the bitrate, from 36 to 320 kbps” | README:98 | domyślnie **Variable** (`-q:a 4`, poziomy 0…10); Constant: 36/48/64/128 z `-minrate`/`-maxrate` | **README NIEAKTUALNY** (brak opisu trybu VBR i jakości) |
| Opus 16…256 kbps, mono, 48 kHz, bez metadanych, strojenie pod mowę | README:99 | `processing.rs:594-618`, lista `types.rs:263` | ZGODNE |
| ADPCM, PCM16, PCM24 (domyślny), FLAC | README:93-96 | `types.rs:217-227` | ZGODNE |
| Komentarz: „OGG stops at 128: libvorbis refuses mono above 240 kbps” | `types.rs:256-258` | dla mono 44,1/48 kHz prawdziwe (`rate_mapping_44_un`: 32 000 – 240 001) | ZGODNE, ale niepełne (B.5.1) |

#### B.5.1. OGG Constant: kombinacje, których libvorbis nie przyjmie **[potwierdzone tabelami libvorbis]**

libvorbis w trybie zarządzanym dzieli bitrate przez liczbę kanałów (`req/=ch`) i porównuje go z tabelą dla danej częstotliwości. Poza zakresem tabeli zwraca `OV_EIMPL`, więc kodowanie się nie udaje.

| Częstotliwość | Kanały | Akceptowany bitrate łącznie | Opcje VOCAN, które **nie przejdą** |
|---|---|---|---|
| 44,1 / 48 kHz | mono | 32 – 240 kbps | brak |
| 44,1 / 48 kHz | stereo | 45 – ok. 500 kbps | **36 kbps** |
| 22,05 kHz | mono | 16 – 90 kbps | **128 kbps** |
| 22,05 kHz | stereo | 30 – 172 kbps | brak |
| 16 kHz | mono | 16 – 100 kbps | **128 kbps** |
| 16 kHz | stereo | 24 – 172 kbps | brak |
| 32 kHz | — | nie sprawdzono (`setup_32.h`) | ? |

Kiedy to wystąpi:

- **Bez Automixera** VOCAN zachowuje kanały i częstotliwość źródła, więc stereo 44,1/48 kHz przy 36 kbps CBR skończy się błędem.
- **Automixer** zawsze daje mono, ale przywraca częstotliwość źródła, więc źródło 16 kHz albo 22,05 kHz przy 128 kbps CBR też skończy się błędem.

Tryb Variable (`-q:a`) nie ma tego problemu.

### B.6. Częstotliwość próbkowania, kanały, sondowanie

- **Wymuszone `-ar <źródło>`** [wniosek] dodaje kod normalizacji (`processing.rs:419`) i gałąź Automixera bez normalizacji (`:1115`). libmp3lame przyjmuje najwyżej 48 kHz, więc źródło 88,2/96 kHz eksportowane do MP3 przy normalizacji lub Automixerze najpewniej się nie zakoduje („sample rate not supported”). Bez normalizacji i bez Automixera `-ar` nie ma, więc FFmpeg sam wybierze obsługiwaną częstotliwość. Do sprawdzenia jednym plikiem.
- **Nieudana sonda** [potwierdzone kodem]: `probed_sr.unwrap_or(44100)` (`:780`, `:1209`) po cichu przepróbkowuje np. plik 48 kHz do 44,1 kHz. Nieznany czas trwania daje `duration = 0.0` (`:1216`), więc VOCAN pomija przebieg standardowy i od razu idzie do przebiegu z dopełnieniem.
- `parse_sample_rate` bierze pierwszy token „Hz” ze stderr (`ffmpeg.rs:170-184`), czyli pierwszy strumień audio. Kodowanie bez `-map` też wybiera „najlepszy” strumień; dla plików wielostrumieniowych mogą to być różne strumienie. Przypadek skrajny.

### B.7. Zatrzymywanie, logi, błędy

| Deklaracja | Źródło deklaracji | Co robi kod | Werdykt |
|---|---|---|---|
| „VOCAN first finishes the files that are in progress. VOCAN then skips the remaining files” | README:107, 251 | Stop **zabija** bieżące procesy i kasuje `.vocan-partial` (`app.rs:1955-1969`, `proc.rs:162-172`). Podpowiedź w UI mówi to poprawnie. | **README NIEAKTUALNY** |
| Błąd FFmpeg trafia do logu z wyjściem błędów | README:410 | `ffmpeg_failed` bierze **koniec** stderr (600 znaków), gdzie jest powód. Ale de-esser (`processing.rs:862`) i deep-filter (`audio_effects.rs:1069`) wklejają **całe** stderr, a `push_log` zostawia **początek** (2000 znaków, `app.rs:389-392`). | **CZĘŚCIOWO**: przy długim stderr w tych dwóch miejscach powód błędu może zostać ucięty |
| „Converted without normalization (silent/empty)” | log, `app.rs:660-665` | `NormResult::Skipped` zwracają obie ścieżki także wtedy, gdy normalizacja jest po prostu wyłączona (`processing.rs:1116`, `1252`) | **MYLĄCE** |
| Zapis atomowy (plik `.vocan-partial` + rename) | komentarze | `processing.rs:624-675` | ZGODNE |
| Wykrywanie kolizji wyjść | komentarze | `app.rs:574-616` | ZGODNE |
| Pula wątków = rdzenie − 1 | README:17 | `main.rs:27` | ZGODNE |
| Pliki tymczasowe usuwane automatycznie; folder DFN3 po każdym pliku | README:412 | `NamedTempFile` / `TempDir`, folder `vocan-scratch-<pid>`, sprzątanie porzuconych folderów starszych niż 24 h (`proc.rs:263`) | ZGODNE |

---

## Podsumowanie

**Działa tak, jak opisano:**

- architektura obu ścieżek i kolejność kroków;
- obsługa częstotliwości w łańcuchu Rust;
- przycinanie progowe (konstrukcja łańcucha);
- Silero VAD (logika segmentacji, marginesy, wyciszenia);
- integracja DFN3 i nnnoiseless;
- kalibracja pomiaru szumu tła;
- Opus i OGG Variable;
- zapis atomowy, deduplikacja, Stop w kodzie, bramka pamięci.

**Nie działa tak, jak opisano, albo opis jest nieaktualny:**

1. Normalizacja w praktyce nie jest liniowa (B.1.1, B.1.2).
2. Makeup kompresora to +12 dB, nie +4 dB; Automixer bez normalizacji przesterowuje (B.2.1).
3. Bramka widmowa ma próg w nieznormalizowanej skali (efektywnie ok. −74 dBFS, nie −45), więc działa tylko na bardzo cichy szum (B.2.2).
4. Ekspander bez DFN3 prawie nie tłumi przerw (B.2.3).
5. DFN3 z `-D` oddaje krótszy sygnał, więc ostatnie ok. 30 ms pliku zostaje nieprzetworzone (B.2.4).
6. README opisuje nieistniejący stały Voice EQ i stary post-EQ (B.2).
7. Część opcji OGG CBR nie zakoduje się dla stereo albo niskich częstotliwości (B.5.1).
8. Nieaktualne: README (bitrate MP3/OGG, Stop, mono w Automixerze, VAD po normalizacji) i komentarze (`processing.rs:399-406`, `966`, `1095-1096`, `app.rs:1443`, `audio_effects.rs:1089`).
9. Mylący log „silent/empty” przy wyłączonej normalizacji.

Ten audyt niczego nie zmienia w kodzie ani w README. Poprawki są osobną decyzją.

---

## Stan po poprawkach (13.12.2026)

Opisane wyżej ustalenia dotyczą kodu sprzed poprawek. Poniżej każdy punkt podsumowania i co się zmieniło. Numery linii z części A i B odnoszą się do stanu sprzed zmian.

| # | Punkt | Co zrobiono | Weryfikacja |
|---|---|---|---|
| 1 | Normalizacja nie jest liniowa | Tryb dynamiczny został świadomie, bo niskie LRA jest celem. Drugi przebieg `loudnorm` dostał `print_format=json`. VOCAN odczytuje z niego `normalization_type` i loguje faktyczny tryb („Processed (LUFS, dynamic)”). Opis w README i komentarzach poprawiony. | Sprawdzone FFmpeg-iem: pole `normalization_type` istnieje i dla plików < 3 s podaje `linear`. Test integracyjny wymaga, żeby tryb był zgłoszony. |
| 2 | `makeup=4` to +12 dB | `makeup=1.585` (+4 dB). Bezpiecznik przed pustym plikiem i jego komentarz są teraz prawdziwe (4 + 1,7 dB < 8 dB marginesu). | Test e2e sprawdza szczyt < 0 dBFS także bez normalizacji. |
| 3 | Bramka: próg ok. −74 dBFS | Próg przeskalowany przez √Σw², czyli −45 = szum szerokopasmowy o RMS −45 dBFS. Dodany limit tłumienia −12 dB. | Testy na szumie białym: −65 dBFS → −12 dB, −55 → ok. −6 dB, −45 i głośniej → bez zmian. Prawdziwy szum pokoju nie jest biały: niskie pasma (buczenie) zostają, syczenie jest tłumione mocniej. Obwiednia śledzi szczyty szumu, więc działanie zaczyna się kilka dB pod −45. |
| 4 | Ekspander bez DFN3 nie działa | Próg = szum tła + 10 dB (Safety 0%) … + 4 dB (100%). Ekspander pomija nagranie, w którym głos jest mniej niż 20 dB nad szumem (brak prawdziwych przerw). Log podaje poziom pokoju i próg albo powód pominięcia. | Testy: room tone w przerwie → ok. −12 dB (Recommended), głos 20 dB nad szumem nietknięty. Zwolnienie 200 ms: przerwa potrzebuje prawie sekundy, żeby zejść do pełnego tłumienia. |
| 5 | DFN3 skraca końcówkę | Do wejścia deep-filter dopisywane jest 100 ms ciszy, wynik przycinany do długości oryginału. Gdyby wynik mimo to był krótszy, końcówka zostaje uzupełniona sygnałem suchym i log o tym mówi. | Nowy test w `dfn3_integration.rs`, uruchomiony z `VOCAN-App/models/deep-filter.exe`. |
| 6, 8 | README i komentarze | README opisuje adaptacyjny EQ, post-EQ 40 Hz / 310 Hz / 2970 Hz, kompresor, mono, tryby OGG i granice libvorbis, Stop, VAD po normalizacji, nowy ekspander i bramkę. Komentarze o „stałych 48 kHz”, „linear normalization”, „trim runs first” i krótszym wyjściu DFN3 poprawione. | Przegląd ręczny. |
| 7 | OGG CBR stereo / niskie częstotliwości | Każdy format jest zapisywany w mono (downmix na początku łańcucha, przed pomiarem). OGG Constant powyżej limitu libvorbis kończy się czytelnym błędem bez zapisu pliku. Limity zmierzone: 8 kHz ≤ 36, 11,025 kHz ≤ 48, 16 kHz ≤ 100, 22,05/24 kHz ≤ 90 kbps; 32–48 kHz wszystkie opcje; **powyżej 50 kHz (np. 88,2/96 kHz) libvorbis nie ma trybu Constant w ogóle**, działa tylko Variable. | Testy e2e: każdy format wychodzi mono; 36 kbps ze stereo 48 kHz koduje się; 128 kbps przy 16 kHz daje komunikat. |
| 9 | Log „silent/empty” | Osobny wynik `Off` → „Converted (normalization off)”. „Skipped” podaje prawdziwą przyczynę. | Kompilacja i testy. |

**Czego testy nie pokryły:** testy Silero VAD z prawdziwą mową (12 testów w `vad_integration.rs`) zostały pominięte, bo lokalnie nie ma nagrania `test.wav`, którego używa CI. Testy VAD na sygnałach syntetycznych przeszły z modelem z `VOCAN-App/models`. Testy DFN3 przeszły z `VOCAN-App/models/deep-filter.exe`.

**Skutek uboczny, o którym trzeba wiedzieć:** trim progowy w Automixerze stoi za kompresorem. Po poprawce makeup cichy materiał dociera do niego o 8 dB ciszej niż wcześniej, a działające bramka i ekspander dodatkowo ściszają przerwy. Ten sam preset tnie więc bliżej mowy niż przed poprawkami. Silero VAD tego nie dotyczy. Przy włączonych ekspanderze i bramce tłumienie przerw się sumuje: przy ustawieniach domyślnych do ok. 24 dB.

**Do sprawdzenia odsłuchem, w tej kolejności:** (1) DFN3 + ekspander na nagraniu z hałaśliwego pokoju: próg liczony jest od szumu sprzed DFN3, a DFN3 ten szum usuwa, więc ciche końcówki słów i oddechy, które dotąd maskował szum, mogą teraz trafić pod próg i stracić do 12 dB; (2) punkty 2–4 na prawdziwych nagraniach (poziom po kompresorze bez normalizacji, czy bramka nie matowi spółgłosek, jak brzmią przerwy po ekspanderze).
