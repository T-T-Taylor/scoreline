# Medley score-video production plan

Living document for the Christmas-medley sheet-scroll render. Update this
file whenever the plan, findings, or acceptance state changes, so work can
resume cleanly after a context reset.

## Goal

A production-quality score video for
`testdata/stars-were-gleaming-christmas-medley.pdf` + its recording
(`testdata/Winter 1.mp4`), good enough to show off: every printed note that
sounds lights on its printed head, the paper never jumps or skips a measure,
and the last chord is lit on the last printed measure at the end.

## User-reported problems (2026-11-16, highest priority)

1. **Skips a measure at 1:57.**
2. **Numerous other timing/highlight errors — more than previous renditions.**
3. **Still does not end on the right note; a few measures behind at the end.**
4. Overall "not much of an improvement" over earlier renders.

Do not chase cosmetic polish until 1–3 are measurably fixed.

## Acceptance criteria

- At any instant, notes on screen are lit iff they sound; no note lights
  off its printed head, and no sounding printed head stays dark.
- No printed measure is crossed without being visible for its music; 1:57
  in particular must show every measure in order.
- Paper motion is continuous (no visible jump/snap); playhead-to-paper
  error is quantified, not hand-waved.
- By the final chord onset the paper is on the final measure and the six
  printed chord heads are lit; the printed `F` dynamic stays black.
- `cargo test -p scoreline-sheet --lib` green; `cargo clippy --workspace
  --all-targets` clean.
- Format only touched files (never `cargo fmt --all`).

## Pipeline / files

- `crates/pdf-input/src/pdf.rs` — PDF render + vector `PageGlyph` extraction.
- `crates/pdf-input/src/lib.rs` — `PageTranscription.glyphs`.
- `crates/sheet/src/strip.rs` — strip build, measure boxes, glyph head
  adoption, head↔note matching, ink-shape gates.
- `crates/sheet/src/ink.rs` — raster head detection / `head_from_center`.
- `crates/sheet/src/layer.rs` — highlight assembly, onset grouping, ghost
  adoption, dedup, scroll-map build.
- `crates/sheet/src/scroll.rs` — anchor merge, Hermite map, capped pacing.
- `crates/alignment/src/dtw.rs` — DTW, attack matching, onset repair.
- `crates/cli/examples/*` — probes (`dump_layer`, `dump_frames`,
  `scroll_probe`, `probe_pixels`, `probe_heads`, …).

## Baseline facts (from `layer-vec.*`, 2026-11-16)

- 86 measure boxes, printed measures 0..80. Numbers repeat where the score
  has repeat endings (29, 49, 51, 67); boxes are sequential in score time.
- 590 score notes, 590 aligned notes, 586 highlight rows.
- Last box `m80`: x 29618..29965, score 121.75..123.25.
- Final chord: x ≈ 29679, onset 201.067, release 204.032; six heads.
- Map knots (`knots-vec8.txt`): x ≈ 29674 at t=201.0, x = 29965 at t=204.0,
  so the map target is correct at the final chord. Must confirm the rendered
  frames agree (map vs. draw path could differ).
- At 1:57 (117 s) map x ≈ 17731–17750; measure 49's second box starts at
  x = 17812. Between 117.5 and 118.0 the map crosses 17776 → 18203
  (~854 px/s, under the 1100 px/s cap), i.e. one measure is crossed in
  about half a second. Inspect whether it is skipped or merely fast.
- Several measures have long audio gaps around their boundary (m47→m48
  +1.5 s, m48→m49 +1.1 s), so scroll lag is very visible there.
- `m16` has only 3 notes at 38.59 s — suspicious grouping worth checking.

## Hypotheses to test

- H1: the performance genuinely skips/repeats structural measures but the
  DTW has no long jumps, so a skipped printed measure is compressed into a
  fraction of a second and looks skipped; fix with jump-aware measure-level
  alignment.
- H2: highlight loss at 1:57 comes from column-cluster selection or
  `deduplicate_highlights` merging distinct notes, not from the map.
- H3: the "ends a few measures behind" claim is a stale render or a draw-path
  mismatch, since the map knots reach the final measure; verify with frames.
- H4: pacing caps trade pinning for smoothness; if anchors are wrong the cap
  makes the playhead trail, but a correct target should catch up during the
  final 3-second chord.

## Plan

1. **Reproduce with frames** (in progress): extract frames at 116.5–118.5 and
   200.5–204.0 in one `dump_frames` pass; compare on-screen measure numbers
   and lit heads against `layer-vec.*`.
2. **Quantify**: for each measure, compare the map x at the first/last note
   onset with the measure's x range; list crossed-but-not-shown measures and
   dark-on-arrival heads.
3. **Fix structure first**: jump-aware measure-level alignment (skip/repeat
   states) or an explicit measure-visibility guarantee; remove the heuristic
   "fast crossing" at 1:57.
4. **Fix highlights** only after the map is trustworthy: audit 1:57 columns,
   dedup, ghost windows; fix the ending if it is real.
5. **Render + verify** the acceptance criteria on the new build.
6. Commit each coherent step (user asked for a commit history as we go).

## Commands

```console
# Diagnose layer artifacts (slow: runs transcription + DTW)
cargo run -p scoreline-cli --release --example dump_layer -- \
  testdata/stars-were-gleaming-christmas-medley.pdf "testdata/Winter 1.mp4" \
  --cache ~/.cache/scoreline/omr --out /tmp/opencode/layer-vec

# Batch frames in one decode pass
cargo run -p scoreline-cli --release --example dump_frames -- \
  /tmp/opencode/medley-vec1.mp4 --at 117 118 201 203 --dir /tmp/opencode/frames

# Scroll map + highlights in a window
cargo run -p scoreline-cli --release --example scroll_probe -- \
  testdata/stars-were-gleaming-christmas-medley.pdf \
  /tmp/opencode/layer-vec.timeline.json --from 114 --to 120 \
  --cache ~/.cache/scoreline/omr
```

## Commit log

- `4f5c7ef` Read notation glyphs from born-digital PDFs and pace the scroll
  (baseline before this round of debugging).

## Current state

- Baseline committed; plan file added.
- Investigating: 1:57 skip, error-rate regression, ending position.
- No new acceptance result yet.