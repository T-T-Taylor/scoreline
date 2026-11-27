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

### Latest reports (2026-11-17)

1. The first measure looked stretched; around 10 s a note failed to light
   and the score fell behind, then skipped to catch up. Both were the same
   box-allocation bug (the pickup measure was dropped), fixed in `a4234a8`
   and verified in `medley-aud2.mp4`.
2. By ~3:00 the score was measures behind, so the song ended (last note
   ~3:14) before the paper reached the final measure. Cause: the warp was
   pinned to the recording's 204.3 s file end, stretching the last measures
   over the final chord's decay. Fixed in this pass; see
   “Trailing-decay root cause” and `medley-aud3.mp4`.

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

- 86 measure boxes, 590 notes, **597 highlights, 0 dark measures**.
- Dwell under 0.5 s only at m16 (0.42 s, 5 lights), m47 (0.44 s, 6
  lights) and the held final m85 (0.42 s, 6 lights) — all lit.
- Playhead-to-head offset: median 2.6 px, **p95 11.9 px, max 57.0 px**
  (the pickup fix removed the one-measure box shift).
- 1:57: fermata chord at x≈18698, onset 117.707 s, paper on it; next note
  at 118.688 s, paper on it. No dark measure, no catch-up.
- Ending: the printed final chord (F) starts at 194.987 s and stays lit
  to the file end; the paper holds on its column from the same onset.
  The recording's last note is at ~3:14 (194.5 s); the remaining tail is
  the chord's decay.
- 3:00: paper is on m79 (the measure beginning at score 122), the
  F-major chord sounding at 180.03 s.

## Trailing-decay root cause (2026-11-17)

- The recording keeps sounding for ~10 s after the last played note: the
  final chord rings while the hall/room tail continues to 204.3 s.
- The warp's end was pinned to the file's last frame, so the final three
  measures had to stretch over that decay. `score_to_audio` mapped the
  final chord to 201.07 s (and put the paper a measure behind at 3:00);
  the audible final chord starts at 194.45 s.
- Fix: `ChromaFeatures` now carries the pre-normalization pitch salience
  per frame (`energies`); `align` finds the last played attack (log-energy
  rise above a -60 dB floor) and ends the DTW there plus the final note's
  printed duration. The final chord's highlight is then extended to the
  real file end, so the fermata stays lit through the decay.
- Result: final chord onset 194.987 s, paper holds on the final column
  from 194.99 s; at 3:00 the paper is on m79 (score 122) with the heard
  F-major chord; whole-piece p95 11.9 px, max 57.0 px, 0 dark heads.

## Verification of `medley-aud3.mp4` (trailing-decay fix, 2026-11-17)

- 1920×1080, 204.3 s, 6129 frames, original audio passed through.
- **3:00 is no longer behind.** Frame 180.0 shows the playhead on m79
  (paper x≈28767; the m79 box is 28730–29079), and the F-major chord
  sounding at 180.03 lights at the playhead (x≈28770). The old map was at
  x≈28424 there, most of a measure behind.
- **The score reaches the final measure with the music.** The final printed
  chord lights at 194.987 s (the roll spans 194.45–195.19 s), and the paper
  holds on its column from that onset to the file end. Frame 204.0 shows
  the six final-chord heads green, the printed `F` black, and the playhead
  on the chord.
- The pickup is still compact (frame 0.5) and the 10.2 s note still lights
  at the playhead; 1:57 is unchanged (fermata chord at 117.707 s, paper
  on it by the next frame).
- Whole-piece audit: 597 highlights, 594 detected heads / **0 dark**,
  0 dark measures; playhead offset median 2.6 px, **p95 11.9 px, max
  57.0 px**.
- Render: `/tmp/opencode/medley-aud3.mp4`.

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

## Review feedback + hosted preview (2026-11-27)

The review loop is part of the hosted product client, built on one
transport-agnostic report model:

- `crates/feedback` — `FeedbackReport` (JSON, schema 1), Markdown
  renderer and a directory-backed `LocalReportStore`. A bundle is
  `report.json` + `report.md` + `screenshot.png`.
- Hosted service (`crates/service`) — `feedback` table + `/api/feedback`
  (create/list/detail/status) and report/Markdown/PNG downloads, all
  tenant-scoped. Bundles live under `feedback/<id>/` in object storage.
- Hosted web app (`frontend/`) — completed renders play inline; **flag
  issue** pauses at the current frame, captures it to PNG and posts the
  report; **Request a feature** posts the same shape. Reports are listed
  per project with links and triage status.
- Preview renders are now genuinely cheap: `ExportJob.preview` downscales
  the decoder (854×480 box) and encodes `ultrafast`/CRF 28, while the
  worker keeps OMR/alignment identical to delivery. `VideoDecoder::open_scaled`
  sizes its swscale target correctly and has a fixture test.

**Removed (2026-11-27):** `crates/preview` and `src-tauri`. The native
preview took CLI paths only and was never used for review; the Tauri
shell loaded the same Svelte app but had no local API behind it and its
`invoke` bridge was already superseded by `/api`. Both duplicated the
hosted client without adding uploads. The hosted web app is the only
product client and the target for end-to-end/product testing; the
`crates/feedback` model and bearer-key upload path stay for tooling.

## Full-book stress test (2026-11-27)

The 40-page `Easier-Christmas-Piano-JASON-TONIOLI-Full-Book-RegSize2025.pdf`
opens with a cover, contents and prose pages that have no staves.
Audiveris reports `No regularly spaced lines found` and exits nonzero on
those; the pipeline now treats that specific failure as an empty page
(cached as a valid MusicXML document with one empty part), so the music
pages after the front matter still transcribe. Other Audiveris failures
still abort — silently dropping a music page would lose notes/measures.
The `align_diagnose` example now accepts `--omr auto|oemer|audiveris`, so
the stress run uses the same engine selection as the CLI.

**Result (2026-11-27).** The 40-page book has 5 front-matter pages and
35 music pages. Audiveris cached all 40: pages 1–5 are 330-byte empty
transcripts, page 6 onward is real MusicXML. The full run took ~34 min
(OMR ~20, 24-minute alignment ~14) and produced:

- **3,695 notes**, printed span **920.8 s** against the album's
  **1453.5 s** (global tempo ratio ~0.63, so a large positive
  audio−score shift is expected, not drift).
- Overall confidence **0.58** (mean path cost 0.420); **0 note pairs
  jump backwards >1 s**.
- Onsets landing on audio attack spikes: **79 % aligned vs 65 %
  identity**; pitch class in the recording's top two: **50 % vs 28 %
  identity** — the warp is doing real work over the whole 24 minutes.
- 1,598 of 3,695 notes have per-note confidence <0.3, mostly dense
  chords/arrangement differences; the accepted medley render runs at
  overall 0.40 with every printed head lit, so this count alone is not
  a failure gate.

This is an alignment stress result, not a full 24-minute render
verification: a render would still need the same dark-head/measure
audit used for the medley. The important structural result is that the
book transcribes past its non-music front matter and the long warp
stays monotone with no gross measure/order failures.

## Remaining work

- The final chord lights at 194.987 s while the rolled chord's first
  attack is 194.45 s (0.5 s). The chord is fully voiced by 195.0, so this
  is a roll nuance, not a measure lag; revisit only if it reads late.
- The rolled Bb chord at score 128 is pinned ~1.8 s after its audible
  attack (188.86 s) on a sustained D#: a local onset-repair limit, not a
  scroll/end problem. The paper is at most half a measure behind in m83.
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
- `c4de6fb` End the alignment at the last played note (fixes the 3:00 drift
  and the late final chord; verified in `medley-aud3.mp4`).

## Current state

- Audiveris backend wired end-to-end (`--omr audiveris`, `AUDIVERIS_BIN`,
  engine-aware cache key, `.mxl` unpacking); pdf-input 33 tests, CLI 14
  tests, alignment 27 tests and sheet 88 tests green; workspace clippy
  clean.
- Latest render: `/tmp/opencode/medley-aud3.mp4` (Audiveris score,
  trailing-decay trim).
- 1:57 solved; 0 dark measures / 0 dark heads; 3:00 and the final chord
  are on the playhead. Remaining known issue is brief speed-cap trail in
  two very fast runs (max 57 px, p95 11.9 px) and a 0.5 s rolled-chord
  onset nuance at the final chord.
- Local Audiveris install: `/tmp/opencode/audiveris/opt/audiveris/bin/Audiveris`
  (set `AUDIVERIS_BIN` to it).