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

## Root causes found (2026-11-16, this pass)

1. **1:57 is a real performance cut of the printed second ending.** The
   OMR merged measures 49a/49b and part of 50 into one 2.5 s span. The
   skipped measure's only claimed head (x=17861) was matched to the next
   measure's chord attack, while ghost heads at 17957/18054/18112 were
   adopted with fabricated reading-time onsets and used as scroll anchors.
   That produced the 0.37 s flash across the measure plus fake lights.
   Fixed by (a) recording boxes whose printed cluster lost its onset to a
   *different* measure and keeping their ghosts dark, and (b) anchoring the
   second map only to corrected highlight windows.
2. **The next chord sounded 0.64 s early.** The fermata chord is printed a
   measure later than its OMR score time, so its aligned onset sat in the
   previous sustain (117.959) instead of the real attack at 118.603. A
   targeted “sustain rescue” now re-pins a mismeasured group to the single
   attack before the next group. This also turns the 1:57 crossing into a
   smooth ~1 s glide that lands on the chord as it sounds.
3. **The 2:33 measure was falsely dark.** The OMR dropped every note in
   printed measure 64, but the recording does strike independent attacks
   inside it. All-ghost boxes now light when such an attack exists; the
   same rule keeps the genuinely cut 1:57 measure dark.
4. **A barline edge stole a lone note's instant.** When the next measure's
   barline fell inside the merge window to the right of a measure's last
   note, the map took the max x and then “stranded” the note, lighting it
   up to 0.2 s early. A lone note anchor now owns its instant; the map
   glides across the cut measure instead.
5. **The ending scrolled past the final chord.** The map ran to the final
   barline (x=29965), leaving the sustained chord ~286 px behind. The map
   now holds the playhead on the final chord's column from its onset to the
   end of the recording.

## Current audited numbers (current code, same timeline)

- 586 highlights (634 in the first vector build; 626 in the previous fixed
  build before the skipped-measure ghosts were removed).
- Onsets >80 ms from any recording attack: 50 (was 70 in the vector build,
  61 in the previous fixed build).
- Playhead-to-head offset at onset: median 2.7 px, p95 28.3 px, max 128 px
  (the max is the 2:33→2:34 attack burst; the cap trails one run note).
- No printed measure has a dwell below 0.6 s; 1:57 now takes ~1.0 s and
  2:33 ~0.68 s.
- Final chord at x≈29679; playhead holds at x≈29680 from 201.067 s to the
  end, six heads lit, printed `F` black.

## Verification of `medley-fix3.mp4` (2026-11-16)

- 1920×1080, 204.3 s, 6129 frames, 37.1 MB, original audio passed through.
- 1:57: no lights in the cut second ending; the paper glides across it for
  ~0.66 s and reaches the fermata chord as it sounds at 118.603 (frame
  117.6 shows only the last run note lit; 118.0/118.4 show the unplayed
  measure moving under the playhead with no fake lights).
- 2:33: the OMR-dropped measure's printed heads light (frame 153.5).
- Ending: 201.2 and 203.9 are the same held picture — six final-chord heads
  green (including the low bass at x≈29679.4, y≈545.7), printed `F` black,
  playhead on the chord. No scroll past the final note.
- Per-measure audit: 86 boxes; the only box with no lights is the real cut
  at 1:57. No box dwells under 0.6 s except the pickup and the held final
  measure (the hold truncates its nominal dwell).
- Highlight audit: 586 lights; 50 onsets >80 ms from a recording attack
  (down from 70); playhead-to-head offset median 2.7 px, p95 28.3 px,
  max 128 px (a 0.03 s burst at 2:33→2:34).

## Remaining hypotheses / next work

- H2 (still possible): a few highlight onsets remain >80 ms off the attack
  grid (50 rows); audit whether they are held notes, ornaments, or genuine
  misplacements. The worst playhead offsets are all fast-run bursts.
- H3: the “ends a few measures behind” report is not reproducible in
  `medley-vec1` frames (the final measure is on screen), but the final hold
  now makes the ending unambiguous. Verify the new render.
- H4: the pacing cap trades pinning for smoothness; p95 is fine, max 128 px
  during one 0.03 s burst. Decide whether to soften that burst or accept it.
- Consider a visible “cut measure” treatment (dim/grey) for genuinely
  skipped measures so 1:57 reads as intentional rather than an error.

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
  `medley-fix3.mp4`).

## Current state

- Root causes above fixed and verified; sheet lib 88 tests green; workspace
  clippy clean; touched files formatted.
- Latest render: `/tmp/opencode/medley-fix3.mp4`.
- Remaining known limitation: one 0.03 s run at 2:33→2:34 makes the paper
  trail the lights by up to 128 px for a few frames (speed cap). Everything
  else is within p95 28 px.
- Untracked/local diagnostics: `/tmp/opencode/knots-now5.txt`,
  `/tmp/opencode/full-now2.txt`, `/tmp/opencode/frames-fix3/`.