# Scoreline

Aligns sheet music / MIDI to an artist's **actual recording** with Dynamic
Time Warping and overlays animated note visualizations on top of existing
music videos.

Unlike traditional MIDI visualizers (Synthesia, SeeMusic) that render notes
synced to synthesized audio, Scoreline aligns the score to the human
performance — rubato, tempo drift and all — then composites the visualization
over the artist's own video footage. Open source, MIT licensed.

**Status:** the alignment core, the render engine, video I/O, compositing
and PDF input are in (handoff Steps 1–8), plus the headless `scoreline`
CLI (Step 9) chaining them end to end: a sheet-music PDF plus the
artist's recording in, an annotated video out — no MIDI required, that
path is the product's primary one. Next: real-time preview + export
queue (rest of Step 9), the Tauri + Svelte GUI (Step 10).

## Repository layout

| Crate | Purpose |
|---|---|
| `crates/core` | Shared types: `NoteEvent`, `AlignedNoteEvent`, `AlignedTimeline`, render config, themes |
| `crates/midi-input` | Standard MIDI File → `Vec<NoteEvent>`, with tempo-map timing |
| `crates/audio-features` | Chroma extraction: symphonia decode → FFT → 12-bin pitch-class frames |
| `crates/pdf-input` | Sheet-music PDF → pdfium page renders → oemer OMR → MusicXML → `NoteEvent` |
| `crates/alignment` | Banded DTW alignment: score chroma ↔ recording chroma → `AlignedTimeline` |
| `crates/render` | wgpu render engine: style layout (pure CPU math) → instanced-quad GPU paint (Falling shipped) |
| `crates/video-io` | FFmpeg decode/encode: video frames in as RGBA8, composited video out with the original audio passed through |
| `crates/compositing` | Export pipeline: decode → falling-notes overlay → blend → encode, source audio passed through |
| `crates/preview` | Real-time preview: the aligned overlay playing live over the recording, paced by the audio clock |
| `crates/export` | *(planned)* Batch export queue |
| `crates/cli` | The `scoreline` binary: PDF + recording → aligned, annotated video in one command |
| `frontend/` + `src-tauri/` | *(planned)* Tauri + Svelte GUI |

## Building

```console
$ cargo test          # 92 tests, zero warnings
```

## Trying MIDI parsing

```console
$ cargo run -p scoreline-midi-input --example print_notes -- path/to/song.mid
 start(s)   end(s)   len   vel   pitch   instrument               track
   0.000    0.588  0.588  112   C4      Acoustic Grand Piano     1
   ...
```

## Trying chroma extraction

```console
$ cargo run -p scoreline-audio-features --example chroma_report -- path/to/song.wav
'/tmp/chords.wav': 44100 Hz, 3.913s decoded
333 frames, hop 11.61 ms
   ...
```

## Trying alignment

```console
$ cargo run -p scoreline-alignment --example align_report -- path/to/song.mid path/to/recording.wav
overall confidence 0.87 (mean path cost 0.13)
 stem  pitch   score(s)  audio(s)  scoreΔms  conf
    0  C4        0.00      0.30     300.3    0.95
    ...
```

`scoreΔms` is how far the performance pushed the note (+ = later than the
score). Below 0.5 overall confidence usually means score and audio aren't the
same piece.

## Trying rendering

Renders one Falling-style frame of a MIDI file at a given audio time and
writes it as a PPM image (works headless, no window; GPU tests skip
gracefully on machines without an adapter):

```console
$ cargo run -p scoreline-render --example render_frame -- path/to/song.mid \
    --time 3.0 --size 1280x720 --out frame.ppm
'/tmp/twinkle.mid': 12 notes, score length 5.59s
t=3.00s → 9 visible: 8 falling, 1 sounding
wrote frame.ppm (1280×720)
```

The example uses an identity timeline (score time = audio time); real
previews pass an aligned timeline from Step 4 into the very same
`StyleContext → falling_quads → Renderer::paint_rgba` path.

## Trying video decode/encode

Video I/O binds FFmpeg 9 via `ffmpeg-next`; development needs the distro
dev packages (`libavcodec-dev libavformat-dev libavutil-dev libswscale-dev
libswresample-dev libavfilter-dev`). The real-video tests run against
`testdata/Winter 1.mp4` and skip when the fixture is absent:

```console
$ cargo test -p scoreline-video-io      # decode + encode round-trip tests
```

The API `crates/compositing` drives:

```rust
use scoreline_video_io::{VideoDecoder, VideoEncoder, VideoEncoderOptions, probe};

let info = probe("performance.mp4")?;      // duration, dimensions, fps, streams
let mut decoder = VideoDecoder::open("performance.mp4")?;
for frame in decoder.by_ref() {            // VideoFrame: RGBA8 + time (s)
    let frame = frame?;
    // ... overlay the aligned timeline, then:
    // encoder.write_frame(&frame.pixels, frame.time)?;
}
```

`VideoEncoder::create(path, dimensions, options)` opens the output; call
`pass_audio_through("source.mp4")` **before** the first `write_frame` and
the original audio track is muxed through untouched — no re-encode, no
quality loss.

## Trying compositing

One call composites the aligned timeline over the artist's video: frames
decoded, notes painted on the GPU with a transparent clear, blended in
place, encoded with the source's audio muxed through untouched:

```console
$ cargo run -p scoreline-compositing --example compose_video -- \
    song.mid performance.mp4 --out composed.mp4 --start 0.0 --end 10.0
'song.mid': 384 notes, score length 204.31s
wrote composed.mp4 (1920×1080, 10.00s span, 250 frames) — original audio passed through
```

The example uses an identity timeline (score time = audio time), exactly
like `render_frame`; real exports pass an aligned timeline from Step 4
into the very same `compose_video` call. Like the GPU tests, compositing
needs a wgpu adapter — headless machines without one get `NoAdapter`
instead of a half-written export file.

## Trying PDF input

Sheet music enters the pipeline as a PDF, rasterized by pdfium, transcribed
page by page by the [oemer](https://github.com/BreezeWhite/oemer) OMR
tool (a Python subprocess), and parsed from MusicXML into notes:

```console
$ cargo run -p scoreline-pdf-input --example print_score -- path/to/score.pdf
'score.pdf': 612 notes over 201.37s
 start(s)   end(s)   len   vel   pitch   track
    0.000    0.738  0.738   100   F4      0
    ...
```

Two runtime dependencies are needed (the crate builds and its tests skip
cleanly without them):

* **pdfium** — `libpdfium.so`/`pdfium.dll` from the
  [pdfium-binaries](https://github.com/paulocoutinhox/PdfiumProject)
  releases (or extracted from the `pypdfium2` wheel). Put it on the loader
  path or point `SCORELINE_PDFIUM_LIB` at the file.
* **oemer** — `pip install oemer` (onnxruntime; the first run downloads
  model checkpoints, and inference takes minutes per page).

The full PDF → notes transcribe test is `#[ignore]`d for that reason:
`cargo test -p scoreline-pdf-input -- --ignored` runs it against
`testdata/stars-were-gleaming-christmas-medley.pdf`.

## Trying the whole pipeline

The `scoreline` binary chains every stage — OMR → chroma → DTW alignment →
composite — in one command:

```console
$ scoreline score.pdf performance.mp4 --out annotated.mp4
[1/4] transcribing sheet music (cold OMR cache: minutes per page)…
      596 notes, score length 158.2s
[2/4] extracting audio features…
      48000 Hz, 204.3s, 19152 frames @ 10.7ms
[3/4] aligning score to recording…
      overall confidence 0.40
      NOTE: below 0.5 — check that the recording is a performance of this score
[4/4] composing overlay…
      wrote annotated.mp4 (1920×1080, 204.3s span, 6129 frames) — original audio passed through
```

That run is real: the medley PDF against `Winter 1.mp4`, a performance
~1.3× slower than the transcribed score — exactly the global tempo ratio
the identity-scaled DTW band was built for. The warp comes out monotonic
with a linear tempo drift, and the composed frames show notes striking
the line where the music plays. The 0.40 *confidence number* is another
matter: it is the cosine cost between binary score chroma and a real
recording, which is inherently pessimistic — sub-bin semitone leakage in
the low/mid register, sustain and decay smear, and OMR's own imperfect
pitches all count against it. Treat confidence as a *comparative* signal
for now; calibrating it for OMR'd scores is follow-up work.

`align_diagnose` reports the alignment's shape — where the recording's
music actually starts/ends (silence is all-zero chroma), shift and
monotonicity statistics, onset-vs-attack agreement, and sample points of
recording pitch classes against the timeline:

```console
$ cargo run -p scoreline-cli --example align_diagnose -- \
    score.pdf performance.mp4 --cache ~/.cache/scoreline/omr
```

`dump_frame` pulls one composited frame out as a PNG for eyeballing the
overlay:

```console
$ cargo run -p scoreline-cli --example dump_frame -- annotated.mp4 45 frame.png
```

The recording can be a video (the audio track is decoded for features,
then passed through to the output untouched) or a plain audio file.
`--start/--end` bounds composition to a window; `--dpi` changes the PDF
rasterization; `-h` shows everything.

OMR transcription is cached per score + DPI, content-keyed by a hash of
the PDF's bytes, so only the first run pays the minutes-per-page oemer
cost — and a changed PDF or DPI can never read a stale entry. The cache
lives in `~/.cache/scoreline/omr` (Linux) or
`%LOCALAPPDATA%\scoreline\omr` (Windows); `--cache`/`--no-cache` override.

On this dev machine the pipeline runs with the two runtime deps on the
environment:

```console
$ export SCORELINE_PDFIUM_LIB="$PWD/testdata/lib/libpdfium.so"
$ export PATH="$HOME/.venvs/omr/bin:$PATH"          # oemer in its venv
$ cargo run -p scoreline-cli --release -- \
    testdata/stars-were-gleaming-christmas-medley.pdf "testdata/Winter 1.mp4"
```

oemer is picky about its Python environment: its 2022-era ONNX models
fail on onnxruntime ≥ 1.16 (negative `pads` attributes, rejected at
load) and the 1.15.1 wheels carry a stale executable-stack ELF flag that
hardened kernels refuse — clear it with `patchelf --clear-execstack` (or
an equivalent header tweak) after installing. Python ≤ 3.12 is needed:
older onnxruntime wheels don't exist for 3.13. On this dev machine the
working combo lives in `~/.venvs/omr` (Python 3.11 + onnxruntime 1.15.1,
numpy < 2).

## Trying the preview

`crates/preview` plays the aligned overlay **live** instead of
re-encoding: the audio track is the master clock (the device callback
counts delivered samples, and media time is simply
`samples / device_rate` — rate mismatches are a stateless linear
resampler on the producer side), video frames present as the clock
reaches them, and without audio or display hardware the same story
degrades silently/nonzero-exit rather than crashing:

```console
$ export SCORELINE_PDFIUM_LIB="$PWD/testdata/lib/libpdfium.so"
$ export PATH="$HOME/.venvs/omr/bin:$PATH"   # oemer, for a cold OMR cache
$ cargo run -p scoreline-preview --example preview -- \
    score.pdf performance.mp4
[1/3] transcribing sheet music (cold OMR cache: minutes per page)…
      596 notes
[2/3] extracting audio features…
[3/3] aligning score to recording…
      overall confidence 0.40

[4/4] opening the preview window (close it to stop)…
```

Same OMR cache and options as the CLI (`--dpi`, `--cache`, `--no-cache`).
Architecture notes, since they lock the later GUI in:

* the pure, unit-tested sync core is `Clock` (sample-accurate playback
  clock), `SampleRing` (SPSC ring, underrun = silence while the clock
  keeps flowing), and `resample_at` (rate mismatch handled by the
  producer);
* audio out is cpal; no device → the same clock is advanced by a wall
  ticker and the preview plays silent;
* the window is pinned to the video's pixel size (no rescaling), frames
  ship as RGBA over a bounded mpsc, uploaded via `queue.write_texture`;
  pacing stays on the player thread so the window never blocks on audio.

The headless failure mode on a display-less machine is a clean error —
`Present("can't open a display: …")` — after the alignment completes,
which is how CI can assert the whole chain minus the window itself.

## Conventions

* **Times are seconds, `f64`**, everywhere; MIDI ticks convert through the
  file's own tempo map, SMPTE files use fixed ticks-per-second.
* **Chroma runs at the audio's native sample rate** — no resampling. Bin
  frequencies come from `bin_index * sample_rate / window_size`, and each
  `ChromaFeatures` carries `hop_time` (= hop / sample rate) as its frame
  clock, which the alignment core uses to keep score/audio axes
  commensurate.
* **Chroma is peak-picked and interpolated:** only local spectral maxima
  (≥ 3 bins apart) fold into the pitch classes, positioned by parabolic
  interpolation on the log-power curve. That keeps a tone's energy on its
  own class instead of smearing neighbors — windows this short can't
  resolve a semitone at the low end without it.
* **Alignment uses an identity-scaled Sakoe-Chiba band:** cell `(i, j)` is
  admissible iff `|j − i·m/n| ≤ w`, so globally faster/slower performances
  stay in-band (a plain `|i − j|` band fails at any tempo ratio ≠ 1). The
  warp path is then averaged into a score-frame → audio-time map; alignment
  never panics — degenerate cases fall back to an identity map marked with
  worst-case confidence.
* **Note identity:** every note keeps its source `track` index so render
  styles can color per track; the alignment core sees one merged timeline.
* **Falling style convention:** the strike line is "now", at 85% of the
  visualization region's height. A note's *bottom* edge (its leading edge —
  notes fall downward) crosses the line exactly at `audio_start`; the
  segment below the line (currently sounding) is drawn in
  `Theme::active_color` and the body above it glows 35% toward active.
  Played notes keep falling below the line until they scroll out of the
  region. Pitch range 21–108 (piano) maps linearly across the region's x.
* **Render pixel contract:** frames are premultiplied RGBA8, tight-packed,
  top row first, in `Rgba8Unorm` (no sRGB conversion) so colors authored as
  sRGB floats map 1:1 onto bytes. Straight-alpha inputs are premultiplied
  exactly once, in the fragment shader. A transparent clear produces a
  compositable overlay for compositing; a theme background yields
  opaque frames.
* **Layout is pure math, GPU is dumb:** `StyleContext → Vec<NoteQuad>` has
  no wgpu dependency and is exhaustively unit-tested; the renderer only
  paints the quads it is given. GPU tests skip gracefully on `NoAdapter`.
* **Video ships RGBA8 in, compresses out:** decoders yield tight RGBA8
  frames with seconds timestamps, the same packing `crates/render` already
  emits, so compositing is a pixel-space blit. Encoders take RGBA back,
  convert to YUV420P via swscale, and reject odd dimensions at open (4:2:0
  needs even sizes).
* **The artist's audio is never re-encoded:** the original audio stream is
  copied packet-by-packet into the output (codec parameters lifted from the
  source, codec tag reset for the muxer), interleaved ahead of the current
  video timestamp so muxer buffers stay lean.
* **Sheet-music PDFs go through three replaceable stages:** pdfium
  rasterizes pages at 300 DPI (library loaded at runtime — never linked),
  the `oemer` subprocess transcribes each page image to MusicXML
  (deskew off — renders are straight), and a pure MusicXML parser yields
  note events. Pages merge sequentially in time: page *n* starts after
  page *n−1* ends, each page keeping its own tempo map.
* **OMR results cache content-keyed:** with `TranscribeOptions::cache_dir`,
  each page's MusicXML lands in `<cache>/<key>/page-NNN.xml` where `<key>`
  is FNV-1a-64 over the PDF's bytes plus the DPI — deterministic, std-only,
  collision-unlucky-by-never. Hits skip the minutes-long oemer call per
  page; cache *write* failures are ignored (a failing cache costs
  re-transcription next run, nothing worse).
* **MusicXML timing treats `<duration>` as authoritative:** divisions
  convert to quarter notes; `<type>`/dots are display metadata. Tempo
  comes from `<sound tempo>` or `<metronome>` (beat unit applied),
  defaulting to 120 BPM; chords share the previous note's start;
  `<backup>`/`<forward>` implement voices; ties merge into one long
  note; grace notes are skipped. Track = part × 16 + (staff − 1), so
  two-staff piano scores keep hands colored separately.
* **Video seeking is keyframe-granular:** decode resumes from the keyframe
  at-or-before the requested time and frames earlier than the requested
  time are filtered out, so callers see a clean monotonic timeline.
* **Video I/O binds system FFmpeg 9** via `ffmpeg-next` 9 (shared libs,
  pkg-config). It uses the registered H.264 encoder and swscale only —
  no `libavdevice`, no filters.
* **Compositing is a five-stage one-call pipeline:** probe → decode →
  paint (`falling_quads` at each frame's own timestamp over the video's
  pixel dimensions, cleared transparent) → blend in place → encode.
  Invalid windows are rejected before any I/O, and the GPU painter is
  created before the output file, so failures never leave a half-written
  export.
* **The overlay blend is premultiplied-over with integer rounding:** per
  channel `out = src + (base × (255 − a) + 127) / 255` — exact copy at
  `a = 255`, skip at `a = 0`, and idempotent (re-blending a result over
  itself changes nothing), so encoding can never double-apply the notes.
* **Decoding yields every frame the file contains:** one packet can
  complete several frames (B-frame reordering, end-of-input flush), so
  the decoder queues completed frames instead of keeping only the first.
* **Known quirk of this dev machine's FFmpeg 9.0.2:** its H.264 decoder
  never emits a stream's *final* frame, though the file itself contains
  it (verified against stock libav C APIs, with two independent encoders
  and several decoder configurations). Tests tolerate the off-by-one;
  other builds and players decode every frame.
* **Themes are JSON.** Colors accept `#RRGGBB` / `#RRGGBBAA` / `#RGB` hex
  strings or `[r, g, b, a]` float arrays; configs round-trip through serde.
* **Percussion (GM channel 10) is filtered** by default — flip with
  `ParseOptions { filter_percussion: false }`.
* All dependencies must be MIT / Apache-2.0 (see `Cargo.toml` workspace deps).

## License

MIT — see [LICENSE](LICENSE).
