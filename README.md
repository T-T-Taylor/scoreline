# Scoreline

Aligns sheet music / MIDI to an artist's **actual recording** with Dynamic
Time Warping and overlays animated note visualizations on top of existing
music videos.

Unlike traditional MIDI visualizers (Synthesia, SeeMusic) that render notes
synced to synthesized audio, Scoreline aligns the score to the human
performance — rubato, tempo drift and all — then composites the visualization
over the artist's own video footage. Open source, MIT licensed.

**Status:** the alignment core is in (handoff Steps 1–4). Scoreline can take
MIDI + a real recording and produce an aligned timeline with confidences.
Next: GPU rendering (Step 5), video I/O (Step 6), OMR/PDF input (Step 8).

## Repository layout

| Crate | Purpose |
|---|---|
| `crates/core` | Shared types: `NoteEvent`, `AlignedNoteEvent`, `AlignedTimeline`, render config, themes |
| `crates/midi-input` | Standard MIDI File → `Vec<NoteEvent>`, with tempo-map timing |
| `crates/audio-features` | Chroma extraction: symphonia decode → FFT → 12-bin pitch-class frames |
| `crates/pdf-input` | *(planned)* OMR via oemer subprocess → MusicXML → `NoteEvent` |
| `crates/alignment` | Banded DTW alignment: score chroma ↔ recording chroma → `AlignedTimeline` |
| `crates/render` | *(planned)* wgpu render engine + style plugins (Falling, Horizontal, PianoRoll, Pulse) |
| `crates/video-io` | *(planned)* FFmpeg decode/encode and compositing |
| `crates/preview` | *(planned)* Real-time preview with split-test variants |
| `crates/export` | *(planned)* Batch export queue |
| `crates/cli` | *(planned)* Headless rendering |
| `frontend/` + `src-tauri/` | *(planned)* Tauri + Svelte GUI |

## Building

```console
$ cargo test          # 44 unit tests, zero warnings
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
* **Themes are JSON.** Colors accept `#RRGGBB` / `#RRGGBBAA` / `#RGB` hex
  strings or `[r, g, b, a]` float arrays; configs round-trip through serde.
* **Percussion (GM channel 10) is filtered** by default — flip with
  `ParseOptions { filter_percussion: false }`.
* All dependencies must be MIT / Apache-2.0 (see `Cargo.toml` workspace deps).

## License

MIT — see [LICENSE](LICENSE).
