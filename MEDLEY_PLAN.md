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

## Root causes (corrected after user review)

1. **The sheet is complete: every printed note is played.** The earlier
   “performance cut at 1:57” conclusion was wrong and has been removed.
2. **The oemer transcription was the root cause.** It merged measures
   (measure 49 came out as 2.5 s / 5 quarters), shifted measure 49b/50
   content, dropped notes, and produced wrong pitches. The scroll map was
   therefore timed to a bad score: at 1:58 the paper was one measure behind
   and then caught up across the next measure. The “cut measure” guards
   were treating a symptom of bad score data.
3. **Audiveris fixes the score model.** Audiveris 5.11 (headless,
   `-batch -export`, one run per rendered page) transcribes the same PDF
   into 86 uniform 3/4 measures with coherent notes. Re-aligning that score
   puts the fermata chord on its real attack at **117.707 s** (not
   118.603 s); the paper is on the chord at 1:57 and moves smoothly through
   the measure. The 1:58 lag/skip is gone in the layer probe.
4. **The all-ghost proof window was too tight** for a compressed measure:
   m47's attacks sit at its dwell edges, so the box stayed dark. Widening
   the window by 0.10 s (still excluding neighbour onsets) lights it.
5. **The final hold remains:** the map stops on the final chord from its
   onset to the end instead of scrolling to the barline.

## Current audited numbers (Audiveris score, current code)

- 86 measure boxes, 590 notes, **595 highlights, 0 dark measures**.
- Dwell under 0.5 s only at m16 (0.42 s, 5 lights), m47 (0.44 s, 6
  lights) and the held final m85 (0.42 s, 6 lights) — all lit.
- Playhead-to-head offset: median 2.6 px, p95 22.8 px, max 173.7 px.
  The max is a dense run around 68.98 s (and 135 px at 81.6 s); both are
  speed-cap lag in fast runs, not a structural skip.
- 1:57: fermata chord at x≈18698, onset 117.707 s, paper on it; next note
  at 118.688 s, paper on it. No dark measure, no catch-up.
- Ending: final chord held on the playhead to the end (same rule as before).

## Verification of `medley-aud2.mp4` (pickup fix, 2026-11-16)

- The pickup measure now owns its own box: compact clef/header + a
  short anacrusis, followed by full 3/4 measures. It no longer stretches
  to a full measure.
- The ~10 s regression is gone. The old one-measure box shift put the
  m4 notes in the m5 box and vice versa; now the note at 10.165 s lights
  at the playhead (green x 628–649 at frame 10.2), and the next note at
  11.051 s follows in order. No backward jump, no catch-up skip.
- Whole-piece audit: 597 highlights, 594 detected heads / 0 dark,
  0 dark measures; playhead offset median 2.5 px, **p95 12.8 px, max
  57.1 px** (down from p95 22.8 / max 174 before the pickup fix).
- 1:57 and the ending are unchanged: fermata chord lit at the playhead,
  final chord held with the low bass green and `F` black.
- Render: `/tmp/opencode/medley-aud2.mp4` (1920×1080, 204.3 s, 6129
  frames, 36.9 MB).

## Verification of `medley-aud1.mp4` (Audiveris, 2026-11-16)

- 1920×1080, 204.3 s, 6129 frames, 37.1 MB, original audio passed through.
- **1:57 is correct.** Frames 117.3/117.7 show the last run notes lit on
  their printed heads; 118.1 shows the fermata chord lit at the playhead
  (onset 117.707 s); 118.7 shows the chord plus the next note lit, paper
  on both. No dark measure, no one-measure lag, no catch-up skip.
- The formerly dark all-ghost measure lights (108.52–108.84 s).
- Fast runs at 68.98 s and 81.6 s show the expected speed-cap trail (max
  174 px for a few frames); all run notes are lit on their heads.
- Ending: 201.3 and 203.9 are the same held picture — six final-chord
  heads green including the low bass, printed `F` black, playhead on the
  chord; no scroll past the final note.
- Per-measure audit: 86 boxes, **0 dark**, 595 highlights; only m16/m47
  and the held final m85 dwell under 0.5 s, all lit. Offset median 2.6 px,
  p95 22.8 px.
- Head coverage: **594 detected printed heads, 0 dark** — every head
  either owns a highlight at its centre or its ink pixels are already
  painted by a chord-mate's highlight. (`scroll_probe --dark-heads`.)
  This is the direct check for “all printed notes are played and lit.”

## Remaining work

- Render and visually verify the Audiveris build.
- Investigate the 68.98 s / 81.6 s fast-run offsets; decide whether to
  soften the cap for those bursts.
- Product default decided: `auto` prefers Audiveris when configured/on
  PATH and falls back to oemer; `--omr oemer` forces the portable path.
- Keep the oemer-only cut/rescue heuristics as a fallback; they are no
  longer needed for this score.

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
- `d92da34` Add living plan for the medley production pass.
- `2fb6995` Keep cut measures dark and hold the final chord (verified in
  `medley-fix3.mp4`; superseded by the Audiveris score model).
- `58a4fde` Use Audiveris as an optional OMR engine (verified in
  `medley-aud1.mp4`).
- `c8f7dae` Document the Audiveris OMR backend.
- `c84d763` Record the Audiveris render verification.
- `4101c5b` Prefer Audiveris when its launcher is available.
- `bd5ea36` Prove every detected printed head is lit
  (`scroll_probe --dark-heads`).
- `a4234a8` Give the pickup its own box (fixes the ~10 s one-measure shift;
  verified in `medley-aud2.mp4`).

## Current state

- Audiveris backend wired end-to-end (`--omr audiveris`, `AUDIVERIS_BIN`,
  engine-aware cache key, `.mxl` unpacking); pdf-input 33 tests, CLI 14
  tests and sheet 88 tests green; workspace clippy clean.
- Latest render: `/tmp/opencode/medley-aud1.mp4` (Audiveris score).
- 1:57 solved; 0 dark measures; remaining known issue is brief speed-cap
  trail in two very fast runs (max 174 px, p95 22.8 px).
- Local Audiveris install: `/tmp/opencode/audiveris/opt/audiveris/bin/Audiveris`
  (set `AUDIVERIS_BIN` to it).