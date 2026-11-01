# Scoreline

Aligns sheet music / MIDI to an artist's **actual recording** with Dynamic
Time Warping and overlays animated note visualizations on top of existing
music videos.

Unlike traditional MIDI visualizers (Synthesia, SeeMusic) that render notes
synced to synthesized audio, Scoreline aligns the score to the human
performance — rubato, tempo drift and all — then composites the visualization
over the artist's own video footage. Open source, MIT licensed.

**Status:** workspace scaffold + input foundations (handoff Steps 1–2).
The core technical work — chroma alignment (Step 4), GPU rendering (Step 5),
video I/O (Step 6) — comes next.

## Repository layout

| Crate | Purpose |
|---|---|
| `crates/core` | Shared types: `NoteEvent`, `AlignedNoteEvent`, `AlignedTimeline`, render config, themes |
| `crates/midi-input` | Standard MIDI File → `Vec<NoteEvent>`, with tempo-map timing |
| `crates/pdf-input` | *(planned)* OMR via oemer subprocess → MusicXML → `NoteEvent` |
| `crates/audio-features` | *(planned)* Chroma extraction (symphonia + rustfft) |
| `crates/alignment` | *(planned)* Constrained DTW alignment engine |
| `crates/render` | *(planned)* wgpu render engine + style plugins (Falling, Horizontal, PianoRoll, Pulse) |
| `crates/video-io` | *(planned)* FFmpeg decode/encode and compositing |
| `crates/preview` | *(planned)* Real-time preview with split-test variants |
| `crates/export` | *(planned)* Batch export queue |
| `crates/cli` | *(planned)* Headless rendering |
| `frontend/` + `src-tauri/` | *(planned)* Tauri + Svelte GUI |

## Building

```console
$ cargo test          # 21 unit tests, zero warnings
```

## Trying MIDI parsing

```console
$ cargo run -p scoreline-midi-input --example print_notes -- path/to/song.mid
 start(s)   end(s)   len   vel   pitch   instrument               track
   0.000    0.588  0.588  112   C4      Acoustic Grand Piano     1
   ...
```

## Conventions

* **Times are seconds, `f64`**, everywhere; MIDI ticks convert through the
  file's own tempo map, SMPTE files use fixed ticks-per-second.
* **Note identity:** every note keeps its source `track` index so render
  styles can color per track; the alignment core sees one merged timeline.
* **Themes are JSON.** Colors accept `#RRGGBB` / `#RRGGBBAA` / `#RGB` hex
  strings or `[r, g, b, a]` float arrays; configs round-trip through serde.
* **Percussion (GM channel 10) is filtered** by default — flip with
  `ParseOptions { filter_percussion: false }`.
* All dependencies must be MIT / Apache-2.0 (see `Cargo.toml` workspace deps).

## License

MIT — see [LICENSE](LICENSE).
