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
path is the product's primary one. Step 10 ships the sheet-scroll view:
the score's *actual printed notation*, re-flowed into one long
horizontal strip scrolling right-to-left under a fixed playhead, with
sounding notes' ink recolored live (that is now the default `scoreline`
output; `--style falling` opts back into the waterfall). Batch export
jobs (score + recording pairs on worker threads, with progress events
and cancellation) live in the export queue. The product client is the
hosted web app (`crates/service` + `frontend/`): projects and assets,
queued renders, live progress, inline playback and feedback triage. An
MCP server at `POST /mcp` exposes the same projects, exports, output
links and GoHighLevel delivery to team chat bots with revocable tokens
created from the web app's **Connect AI** dialog.
The CLI and the diagnostic examples remain the local development and
verification path.

## Repository layout

| Crate | Purpose |
|---|---|
| `crates/core` | Shared types: `NoteEvent`, `AlignedNoteEvent`, `AlignedTimeline`, render config, themes |
| `crates/midi-input` | Standard MIDI File → `Vec<NoteEvent>`, with tempo-map timing |
| `crates/audio-features` | Chroma extraction: symphonia decode → FFT → 12-bin pitch-class frames |
| `crates/pdf-input` | Sheet-music PDF → pdfium page renders → oemer/Audiveris OMR → MusicXML → `NoteEvent` |
| `crates/alignment` | Banded DTW alignment: score chroma ↔ recording chroma → `AlignedTimeline` |
| `crates/render` | wgpu render engine: style layout (pure CPU math) → instanced-quad GPU paint (Falling shipped) |
| `crates/video-io` | FFmpeg decode/encode: video frames in as RGBA8, composited video out with the original audio passed through |
| `crates/compositing` | Export pipeline: decode → overlay (falling notes on the GPU, sheet band on the CPU) → blend → encode, source audio passed through |
| `crates/sheet` | The sheet-scroll view: staff/barline detection, the page systems re-flowed into one strip, time→x scroll map, per-frame band draw |
| `crates/export` | Batch export queue: full pipelines as jobs — progress events, cancellation, bounded parallelism |
| `crates/feedback` | Shared issue/feature report model, Markdown renderer and local JSON/Markdown/PNG bundle store |
| `crates/cli` | The `scoreline` binary: PDF + recording → aligned, annotated video in one command |
| `crates/service` | Web backend (Phase 1): axum `api` + render `worker` on Postgres — the multi-tenant path the web app runs on (see `crates/service/README.md`) |
| `frontend/` | Svelte 5 + Vite web app: projects/assets, render form + live SSE, inline previews, feedback capture/triage |

## Building

Requirements: a stable Rust toolchain, a C compiler and `pkg-config`, and
the FFmpeg development libraries (`libavcodec-dev`, `libavformat-dev`,
`libavutil-dev`, `libswscale-dev`, `libswresample-dev`, `libavfilter-dev`
— the `Dockerfile` lists the exact packages used by the container build).
The pipeline also needs `libpdfium.so` at runtime (`SCORELINE_PDFIUM_LIB`),
an oemer Python environment, and optionally Audiveris; see "Trying the
whole pipeline" below for the versions that work together.

```console
$ cargo test --workspace
$ (cd frontend && npm ci && npm run check && npm run build)   # Node 22+
```

The web stack (Postgres + `api` + `worker`) is documented in
`crates/service/README.md`. `docker compose up -d --build` runs it in
containers, and `deploy/README.md` covers the reference user-level
systemd setup. The `testdata/` directory (sheet-music PDFs, recordings,
`libpdfium.so`) is private and not committed; examples and tests that
reference those fixtures skip or fail with a clear message when they are
absent.

## Trying the sheet-scroll view

The product's default view is the score's *printed notation* itself:
every detected staff system is re-flowed into one long horizontal strip,
scrolled right-to-left under a fixed playhead (a third of the band in
from the left — two thirds of read-ahead), with the notes sounding
*right now* recolored in their track color, Synthesia-lit-keys style.
The band occupies the full frame width, top 45%; the artist's video
stays visible below it. It is the `scoreline` CLI's default output:

```console
$ scoreline score.pdf performance.mp4 --out annotated.mp4
[4/4] composing overlay…
      sheet-scroll band (strip + scroll map)…
      wrote annotated.mp4 (1920×1080, 204.3s span, 6129 frames) — original audio passed through
```

`--style falling` opts back into the Synthesia-style waterfall. The
band scrolls through the alignment's warp path, so it tracks the
artist's rubato rather than a constant speed, and it needs no GPU —
the sheet path draws on the CPU (`SheetLayer::draw`), the same function
the export pipeline calls. The CLI shares the flag
(`--style sheet|falling`, default sheet).

How the strip is built (`crates/sheet`):

1. **detect** — staff lines group into systems (2 per system for a
   grand staff, from the score's `<staves>` declaration); barline
   columns are found by ink coverage over each system's rows, with
   near-adjacent clusters fused (double barlines, dropouts).
2. **strip** — each system is cropped, rescaled to one uniform band
   height, and blitted left-to-right. Measures and notes carry strip
   pixel geometry: detection's boxes are geometry ground truth, oemer's
   MusicXML measures are time ground truth, and where the two disagree
   (oemer merges printed measures it couldn't see barlines for) each
   page's boxes are distributed across its measures proportionally to
   measure duration, every measure keeping at least one box.
3. **geometry** — a born-digital PDF (Finale, Sibelius, Dorico,
   MuseScore) already prints each notehead as a positioned notation-font
   glyph. Those glyphs are read straight from the PDF and used as head
   positions, so a ledger-line note the raster detector's band gate
   misses still lights, and a printed dynamic in a text font can never
   be mistaken for a note. Scanned PDFs fall back to raster head
   detection; every recolor paints only proven notehead ink.
4. **scroll** — recording time → strip x, a monotone curve through the
   measure boxes and the proven note/ghost anchors. A second pass caps
   paper speed and acceleration, so a fast flourish or a printed
   measure the performance skips is crossed in a readable glide instead
   of a one-frame teleport; the playhead may trail an anchor by a
   notehead during the burst and catches up after it.
5. **layer** — per-frame band draw: paper over the video, ink
   recolored where notes sound, playhead line. Lights use the
   recording's onsets; a note whose printed column sits far behind the
   paper is re-pinned to the column's reading instant, and a ghost
   printed on a chord shares that chord's window.

The `audit_probe` example runs the whole sheet stage on a real PDF plus
recording and prints per-measure lightability (how many notes in each
measure become ink recolors vs. stay dark), misplacement outliers, and
the warp path's band-edge dwell — the numbers behind "notes get
skipped" reports:

```console
$ cargo run -p scoreline-sheet --release --example audit_probe -- \
    testdata/stars-were-gleaming-christmas-medley.pdf "testdata/Winter 1.mp4" \
    --cache ~/.cache/scoreline/omr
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
same piece, but path cost alone can stay comfortable on same-key wrong music
or a recording that performs only part of the score. The pipeline's
reliability guard additionally checks note-level evidence from
`AlignmentResult::quality` — median note confidence, share of printed onsets
pinned to recorded attacks, pitch-class agreement with the recording, and a
plausible performance/score tempo ratio (0.25–4×, so a path that stretches the
score across unrelated music cannot masquerade as a very slow performance) —
and refuses to build a preview/export with a clear error rather than showing
highlights that race ahead of the music. If the recording performs only a
contiguous excerpt of the score — including a false start followed by a pause
and a resumption partway through the score — the pipeline locates that span,
aligns it on its own, crops the sheet strip to the excerpt's measures, and
shows only the excerpt's notes (the bundle carries
`excerpt: { score_start, score_end, notes }`); a recording that matches neither
the whole score nor an excerpt is still rejected. The cropped excerpt keeps the
original printed clef/key/time header in front of its first visible measure,
and system-start header cuts never slice lyrics or a first note's accidental.
In the live preview, **Space** toggles play/pause and **← / →** skip 5 seconds
(the transport also has −5 s / +5 s buttons). The **Preview as** toggle above
the stage overlays approximate **Reels / Shorts** (9:16) or **Facebook /
Instagram feed ad** (4:5) platform UI and safe zones on the current export
crop, showing what the app covers or dims and what falls outside the crop;
if the export frame doesn't match the platform shape it offers a one-click
switch to 9:16 or 4:5. This overlay is a guidance aid only — it does not
change the exported video.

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
renders pass an aligned timeline from Step 4 into the very same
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
into the very same `compose_video` call. The falling style needs a wgpu
adapter — headless machines without one get `NoAdapter` instead of a
half-written export file. Sheet-scroll runs (style `horizontal` with a
`SheetLayer` in `ComposeParams::sheet`) draw on the CPU and compose
headless with no adapter at all.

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
cleanly without them), plus an optional stronger OMR engine:

* **pdfium** — `libpdfium.so`/`pdfium.dll` from the
  [pdfium-binaries](https://github.com/paulocoutinhox/PdfiumProject)
  releases (or extracted from the `pypdfium2` wheel). Put it on the loader
  path or point `SCORELINE_PDFIUM_LIB` at the file.
* **oemer** — `pip install oemer` (onnxruntime; the first run downloads
  model checkpoints, and inference takes minutes per page).
* **Audiveris** (optional, stronger on engraved PDFs) — the 5.x Linux
  `.deb`/installer from the [Audiveris releases](https://github.com/Audiveris/audiveris/releases)
  runs headless via `-batch -export`. Point `AUDIVERIS_BIN` at its
  launcher (or put `audiveris` on `PATH`); the CLI then selects it
  automatically (`--omr auto` is the default):

  ```console
  $ AUDIVERIS_BIN=/opt/audiveris/bin/Audiveris \
      scoreline score.pdf performance.mp4 --out annotated.mp4
  ```

  Audiveris finds the printed measures and notes far more reliably than
  oemer (the medley fixture: 86 uniform measures instead of merged spans
  and dropped notes). Without an Audiveris launcher the CLI falls back to
  oemer; `--omr oemer` forces that path. OMR caches are keyed by engine,
  so switching never serves a stale transcript.

The full PDF → notes transcribe test is `#[ignore]`d for that reason:
`cargo test -p scoreline-pdf-input -- --ignored` runs it against
`testdata/stars-were-gleaming-christmas-medley.pdf`.

## Trying the whole pipeline

The `scoreline` binary chains every stage — OMR → chroma → DTW alignment →
composite — in one command:

```console
$ scoreline score.pdf performance.mp4 --out annotated.mp4
[1/4] transcribing sheet music (cold OMR cache: minutes per page)…
      596 notes, score length 118.8s
[2/4] extracting audio features…
      48000 Hz, 204.3s, 19152 frames @ 10.7ms
[3/4] aligning score to recording…
      overall confidence 0.50
[4/4] composing overlay…
      sheet-scroll band (strip + scroll map)…
      wrote annotated.mp4 (1920×1080, 204.3s span, 6129 frames) — original audio passed through
```

That run is real: the medley PDF against `Winter 1.mp4`, a performance
~1.7× slower than the transcribed score — exactly the global tempo ratio
the identity-scaled DTW band was built for. The warp comes out monotonic
with a linear tempo drift, and the composed frames show notes striking
the line where the music plays. The 0.50 confidence figure is at the
bar but still pessimistic — cosine cost between binary score chroma and
a real recording, with sub-bin semitone leakage in the low/mid register,
sustain and decay smear, and OMR's own imperfect pitches all counting
against it. Treat confidence as a *comparative* signal for now;
calibrating it for OMR'd scores is follow-up work.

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

## Reviewing renders

The hosted web app is the review surface. The open project (and its
selected score/recording pair) is kept in the URL, so refreshing, using
the update toast, or sharing the link reopens the same workspace. A project page plays
completed renders inline; **Flag issue** pauses the player at the
current frame, captures that frame as PNG and posts `/api/feedback`,
and **Request a feature** files the same report shape without a
playback snapshot. Reports are listed per project with their Markdown
and screenshot, and can be triaged `open`/`reviewed`/`planned`/`declined`/`fixed`/`failed`.

Full exports can also be delivered to the signed-in project's
**GoHighLevel** workspace from the Export panel: upload the finished video
to the **GHL Media Library**, and optionally schedule it as a **Social
Planner post** (pick connected accounts, caption, post/reel type and
publish time). Delivery runs automatically after the video finishes
rendering; the Renders dropdown shows each stage's status, links to the
uploaded media, and offers a retry (reusing the uploaded video and letting
a passed publish time be rescheduled) if GHL rejects a step. The GHL
marketplace app and `GHL_SCOPE` need `medias.write`,
`socialplanner/account.readonly` and `socialplanner/post.write` enabled;
see `crates/service/README.md` for the OAuth/reconnect details.

The shared report model lives in `crates/feedback` (JSON schema 1,
Markdown renderer, local bundle store); the API persists the JSON and
the `report.json` / `report.md` / `screenshot.png` bundle under
`feedback/<id>/`. See `crates/service/README.md` for running the stack
locally.

### Autonomous feedback worker

`scripts/feedback_agent.py` runs as the `scoreline-feedback-agent` user
systemd unit and watches `service-data/feedback/`. On first start it
baselines reports already on disk (so historical feedback is not replayed);
after that every new report is picked up within a couple of seconds:

1. **Screen** — an OpenCode agent reads the report and decides `accept`
   (valid and in scope), `decline` (retraction, spam, duplicate/already
   fixed, out of scope) or `needs_info` (too vague or needs a human
   decision). Accepted items become `planned`, declined `declined`, and
   needs-info `reviewed` in the `feedback` table.
2. **Wait list** — only one item is screened or implemented at a time.
   Reports arriving while a fix is running are discovered by the watcher
   thread, persisted in `service-data/feedback-agent/state.json`, and
   processed FIFO afterwards (pending reports are screened before queued
   work starts, so a retraction can cancel an older queued item). An
   interrupted run keeps its OpenCode session id and is resumed rather
   than restarted.
3. **Work** — an accepted item launches an autonomous engineer session
   that reads the report, fixes/implement the request, adds regression
   tests, runs the workspace checks, commits, and (with
   `SCORELINE_AGENT_DEPLOY=1`, the default) rebuilds/restarts affected
   services and verifies public `/health`. Completed items become `fixed`.
4. **Credit wait** — if the provider reports insufficient credits/quota or
   a rate limit, the active item is parked in `needs_credits_*` and every
   queued item waits with it. The worker probes again every
   `SCORELINE_AGENT_CREDIT_RETRY_SECS` (default 300 s); when a refresh
   succeeds it resumes the interrupted session and drains the wait list.

Inspect or steer it with:

```console
$ python3 scripts/feedback_agent.py status          # active item, wait list, credit wait
$ python3 scripts/feedback_agent.py enqueue <id>    # queue an older report deliberately
$ journalctl --user -u scoreline-feedback-agent -f  # live log
```

State, agent verdicts/results and per-item JSON/stderr transcripts live in
`service-data/feedback-agent/`. Tuning knobs are documented in
`.env.example`; `deploy/install-systemd.sh` installs the unit alongside the
API, worker and tunnel (see `deploy/README.md` for the reference host and
path assumptions).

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
  visualization region's height; below it sits a full A0–C8 piano keyboard
  (52 white + 36 black keys, sharps straddling their white-key boundary).
  A note's *bottom* edge (its leading edge — notes fall downward) reaches
  the keyboard top exactly at `audio_start`, and its body extends upward by
  its duration, glowing 35% toward `Theme::active_color` while sounding.
  Notes stop at the keyboard; the matching keys light while sounding.
  Four variants (`RenderConfig.falling_style`: `classic`, `neon`,
  `minimal`, `rousseau`) restyle the keybed, notes and guides, and
  `Theme.show_line` toggles the strike line (and the sheet playhead)
  independently. `rousseau` is a concert overlay modeled on Rousseau's
  piano visualizations, with the recording (or chosen background layer)
  left visible on a transparent stage and in the footer below the keys:
  a tall glossy keybed, rounded falling bars, and a colored bloom with
  curling smoke and drifting sparks where notes meet the keys. It derives
  its own taller keybed geometry from the frame (roughly seven times
  taller than a white key is wide, within size bounds). Under the default
  `glow` effect its bars, pressed keys, bloom, smoke and sparks use the
  selected track colors — or the right/left hand colors when
  `falling_hand_colors` is on — with white-hot cores; `fire`, `sparkle`
  and `rainbow` recolor the glow.
  Falling notes can optionally color by hand instead of by source track:
  with `Theme.falling_hand_colors` on, notes and lit keys use
  `right_hand_color` for staff 1 / track 0 (the upper staff) and
  `left_hand_color` for lower staves (track 1), while sheet mode keeps
  `note_colors`. The toggle and both colors live in Style → Falling
  notes and persist with the editor/export theme.
* **Light-up effects (`Theme.highlight_effect`, CLI `--highlight-effect`):**
  `glow` (default) keeps the selected colors. `fire` ignites sounding notes
  and pressed keys with ember/orange/gold flicker, flame tongues, and rising
  embers; `sparkle` twinkles sounding notes toward warm white with drifting
  cross-shaped sparks; `rainbow` sweeps their hue around the colour wheel
  with a white-hot core. The same effects tint and halo highlighted sheet
  noteheads. Every helper in `crates/core/src/effect.rs` is a deterministic
  pure function of audio time and a per-note seed (mirrored by the browser
  preview), so exported frames and the live preview match without any RNG
  state; sheet sprite tints use bounded quantized palettes to keep the
  preview cache small. Old themes without the field parse as `glow`.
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
* **The sheet-scroll band is the printed score, re-flowed:** detected
  systems stack into one uniform-height strip; the playhead anchors a
  third of the band in from the left; sounding notes' ink is recolored
  outright (not tinted) to the track color — or to the theme's light-up
  effect tint with a soft halo on the paper — coverage-driven so
  anti-aliased noteheads keep their shape. Highlights key on the exact
  identity triple `(score_start, pitch, track)` the alignment preserves.
  Filled head detection and ghost/orphan adoption also require a
  notehead-dense ink window, so an eighth-note flag's crown (which can
  survive head-scale erosion, especially after measure-warp squeezing)
  is never recolored as if it were a notehead. Printed time-signature
  glyph clusters are reserved meter ink — stitched systems drop a
  repeated meter after a courtesy signature, and meter digits never
  enter the notehead/highlight set. A note past the matcher's x gate
  prefers the nearer on-pitch head over an earlier dropped same-pitch
  note, and consecutive untranscribed ghost heads with fewer attacks
  than heads are read in print order between their lit neighbours, so
  a dropped beamed run lights as the paper crosses it instead of
  appearing behind the playhead. A tie's merged note lights only its
  onset head: the printed continuation head at the later column is
  claimed by that held light and stays dark instead of re-lighting at
  the end of the tie. Before alignment, detected head runs
  the OMR dropped (two or more same-staff unmatched heads close together
  in a played measure) are recovered into the score at their printed
  columns and staff pitches, so DTW places the dropped figure itself
  instead of jumping the following chord — and the playhead/highlights —
  several notes ahead of the recording; a head whose column lies well
  inside an earlier same-pitch note's sounding span is a tie continuation
  and is left for that held light instead of being recovered as a new
  attack (a head at that note's release boundary is just engraving error
  away from the printed end, so the first note of a dropped beamed run
  that starts there is still recovered; a run whose first head repeats the
  held note's pitch — the E5 starting the 3:25 beamed E5–D5–G4 figure
  after a held E5 chord — is still a dropped melodic run when another
  unclaimed head sits in a different column and staff row beside it, and
  its recovered attack snaps to the held note's release so the chord
  ends exactly when the run's first head sounds).
  After the warp is settled, a recovered printed chord that is the
  missing start of a tie whose stop the OMR did keep folds into that held
  note at the onset head instead of becoming a second attack, so the
  highlight cannot fire before the recording strikes the chord. A
  repeated chord that shares its pitch classes with the chord before it
  keeps the attack that voices all its members instead of letting a
  single-note or subset group printed after it steal that strike, so the
  chord lights on its own attack rather than interpolating early from
  the preceding sustain. Broadband spectral-flux attack detection uses a
  gentler track-wide floor, measured as a rise over the local decay wash,
  so soft strikes inside a resonant passage still pin their printed notes
  instead of letting the highlight shift late onto the next loud attack.
* **Sheet geometry reconciles two sources of truth:** detection boxes
  are geometry ground truth, oemer's measures are time ground truth;
  each page's boxes are distributed across its measures proportionally
  to duration (every measure ≥ 1 box, last measure to the page's final
  box), so scroll anchors always agree with the note clock even where
  oemer merged printed measures.
* **The sheet path uses no GPU:** `SheetLayer::draw` is pure CPU over
  RGBA buffers — exports compose headless, and the compositing GPU
  painter is only created for falling-style runs.
* **Preview mask strips are tiled and use a per-tile mip pyramid:** the
  server cuts the high-resolution ink/line masks into 4096 px wide PNG
  tiles (`sheet.mask_tile_width`), so a 35-minute full-book strip
  hundreds of thousands of pixels wide never loads or decodes as one
  giant browser image (Chromium caps canvas dimensions well below that).
  The live preview fetches only tiles around the playhead under a
  bounded LRU tile cache, halves each tile into cached power-of-two
  levels, and draws the smallest level still at least as tall as the
  band, so scaling the band small never point-samples thin staff or bar
  lines into uneven/dropped rows. Sounding-notehead masks and sprites
  are built lazily from the same tiles rather than one crop per
  highlight at load time. Highlights carry a compact base64 pixel bitset
  (`bbox` + `mask`) and `scroll_knots` are simplified within 0.25 strip
  pixels, so a 35-minute full book is a few MB of JSON instead of ~50 MB.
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
  note, with an open tie tracked per pitch/track so a tied chord keeps
  every member instead of a later chord-tone overwriting its mates;
  grace notes are skipped. Track = part × 16 + (staff − 1), so
  two-staff piano scores keep hands colored separately. OMR timing
  repair bounds each measure by its declared `<time>` signature when one
  is present (carried until the next meter change), falling back to the
  page's majority walked length only where no meter is declared — a page
  that opens in 4/4 and later changes to 3/4 keeps its opening bars at
  four quarters instead of compressing them onto the later meter. An
  internal bar the OMR walk leaves short of its declared/inherited meter
  (dropped beamed figures or rests) keeps the full bar length, padded
  with silence and followed by the shifted later bars, instead of
  squeezing a 9/8 bar to 3/4's time and dragging the rest of the page
  early; first/last measures on a page keep their walked extent because
  they can be a pickup or an incomplete closing bar. On
  born-digital PDFs the printed time-signature digits are read from the
  PDF text layer and correct a misread `<time>` before that repair runs
  (a printed 9/8 read as 6/8 would otherwise compress the bar and put the
  final printed chord on the wrong beat, lighting it early).
* **Video seeking is keyframe-granular:** decode resumes from the keyframe
  at-or-before the requested time and frames earlier than the requested
  time are filtered out, so callers see a clean monotonic timeline.
* **Video I/O binds system FFmpeg 9** via `ffmpeg-next` 9 (shared libs,
  pkg-config). It uses the registered H.264 encoder and swscale only —
  no `libavdevice`, no filters.
* **Compositing is a one-call pipeline:** probe → decode → paint
  (sheet band drawn in place, or `falling_quads` at each frame's own
  timestamp painted on the GPU and blended in place) → encode. An
  optional background layer (still image, or a looping video synced to
  the recording clock) can replace the recording's picture while the
  recording still supplies timing and audio; it is cover-fitted to the
  source frame before crop/output scaling. Invalid windows and a missing
  sheet layer are rejected before any I/O, and the GPU painter is created
  before the output file, so failures never leave a half-written export.
* **Teaser timeout fades the visualization, not the recording:**
  `RenderConfig.timeout_sec` + `timeout_text` + `timeout_text_scale` /
  `timeout_text_style` / `timeout_text_color` (and `ExportJob`, CLI
  `--timeout`, `--timeout-text`, `--timeout-text-scale`,
  `--timeout-text-style`, `--timeout-text-color`, API fields of the same
  names) fade the whole sheet band or falling-notes overlay (keyboard,
  notes, strike line) uniformly over 1.5 s starting at `timeout_sec` on
  the output timeline (clip exports rebase their window, so the timeout
  counts from the clip's start). The recording — video or replacement
  background, plus audio — keeps playing; once the visualization has
  faded, a centered rounded card fades in with the wrapped promo text.
  Newlines separate paragraphs, long lines wrap, oversized text shrinks
  to fit, and empty text simply leaves the faded visualization. The
  promo text has editable size (`timeout_text_scale`, 0.25–4.0, default
  1.0), style (`bold`, `regular`, `italic`, `bold-italic`; default bold;
  italics use a deterministic 0.2 synthetic oblique) and color
  (`#RRGGBB`, default white). Export text is rasterized in Rust with
  embedded DejaVu Sans / DejaVu Sans Bold (`ab_glyph`), matching the
  canvas preview's bundled fonts, timing and layout constants. Unset
  `timeout_sec` disables it.
* **The overlay blend is premultiplied-over with integer rounding:** per
  channel `out = src + (base × (255 − a) + 127) / 255` — exact copy at
  `a = 255`, skip at `a = 0`, and idempotent (re-blending a result over
  itself changes nothing), so encoding can never double-apply the notes.
* **Decoding yields every frame the file contains:** one packet can
  complete several frames (B-frame reordering, end-of-input flush), so
  the decoder queues completed frames instead of keeping only the first.
* **The RGBA converter is built from the first decoded frame, not the
  header:** files whose codec parameters are still unspecified at open
  (a seek-trimmed export starting mid-GOP is one) would otherwise abort
  inside swscale on the open-time guess.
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
