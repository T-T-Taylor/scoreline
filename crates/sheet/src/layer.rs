//! The sheet layer: what a viewer sees, per frame.
//!
//! The band shows the strip scrolled so that the current position sits
//! at a fixed fraction of the band's width (one third from the left —
//! two thirds of the band is read-ahead). On top, every note that is
//! sounding *right now* has its ink recolored to its track color: the
//! Synthesia-lit-keys treatment the user asked for — the note changes
//! color outright, it is not tinted. A faint playhead line marks the
//! anchor column.
//!
//! The draw is pure CPU over RGBA buffers: no GPU, no renderer — the
//! compositing path and the real-time preview call the same function.

use scoreline_core::{
    effect_seed, highlight_tint, AlignedTimeline, Color, HighlightEffect, Rect, RenderConfig,
    SPARKLE_WARM,
};
use scoreline_pdf_input::TranscribedScore;

use crate::scroll::{ScrollKnot, ScrollMap};
use crate::strip::{build_strip, MeasureBox, NoteSpot, NoteSpotOrigin, SheetError, SheetStrip};

/// Fraction of the band's width the playhead sits at. One third from
/// the left: two thirds of the band ahead of the music, one third
/// behind it.
pub const PLAYHEAD_FRACTION: f32 = 1.0 / 3.0;

/// The default normalized band for sheet-scroll mode: full width, the
/// lower third of the frame — the artist's video stays the focus above
/// and the printed music sits along the bottom like a caption strip.
pub const DEFAULT_BAND: Rect = Rect::new(0.0, 2.0 / 3.0, 1.0, 1.0 / 3.0);

/// Width of the playhead line, px.
const PLAYHEAD_LINE_WIDTH: f32 = 2.0;

/// How strongly the playhead line shows (0.0–1.0 against the paper).
const PLAYHEAD_LINE_STRENGTH: f32 = 0.35;

/// Floor for a highlight's audio window: three 30fps video frames.
/// The alignment can produce zero- or sub-frame-length windows for
/// very short notes (or imperfect alignment); without a floor such
/// notes fall between rendered frame times and never light up. Two
/// frames still misses one of every few renders when frame sampling
/// lands near the window edges — three guarantees at least one
/// rendered frame time lands inside.
const MIN_VISIBLE_SECONDS: f64 = 3.0 / 30.0;

/// One highlightable note: its lighting window plus where it sits on
/// the strip. The window is the recording's own: the note lights when
/// it sounds. A stranded onset — one the scroll merge can only place
/// behind the playhead — lights at its printed column's reading
/// instant instead, so a light is never behind the reader.
#[derive(Debug, Clone, PartialEq)]
pub struct Highlight {
    /// The moment the light comes on: the recording onset, or the
    /// column's reading instant for a stranded onset.
    pub audio_start: f64,
    /// The moment the light goes out: the aligned duration after
    /// `audio_start` (floored to [`MIN_VISIBLE_SECONDS`] so short
    /// notes still render).
    pub audio_end: f64,
    /// Where the note sits on the strip.
    pub spot: NoteSpot,
}

/// A screen-space recolor region for one frame: the bounding box
/// gates per-row pixel work. A spot with head pixels recolors by
/// exact membership — the screen pixel maps to a strip pixel, and
/// only pixels that ARE the head's ink recolor. A spot without them
/// (an unproven prediction) does not light at all: there is no ink
/// to recolor, and painting the ellipse would color whatever
/// notation — a key signature, a beam — happens to sit there.
#[derive(Debug, Clone)]
struct ActiveBox {
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    /// The head's ink, encoded `(strip_row * strip_width + strip_col)`
    /// and sorted — binary-search membership per screen pixel.
    pixels: Vec<i64>,
    color: Color,
    /// Soft halo color painted on the paper around the head (fire,
    /// sparkle, rainbow); `None` for the plain glow effect.
    glow: Option<Color>,
    /// Halo strength (alpha at the head's edge) and screen-space radius.
    glow_strength: f32,
    glow_pad: f32,
}

/// The ready-to-draw sheet view: strip pixels, scroll map, and the
/// per-note highlight windows, built once per run.
#[derive(Debug, Clone, PartialEq)]
pub struct SheetLayer {
    strip: SheetStrip,
    scroll: ScrollMap,
    /// Highlights sorted by `audio_start` — binary-searchable per frame.
    highlights: Vec<Highlight>,
    /// Longest audio window among the highlights; bounds the backward
    /// scan for still-sounding notes.
    max_window: f64,
    /// Per strip row: does it sit on a staff line? The line-color
    /// override (theme `line_color`) paints exactly these rows.
    line_rows: Vec<bool>,
    /// The detection-proven scroll anchors fed to the map — diagnostic
    /// exposure for the anchor audit's merge replay.
    anchors: Vec<ScrollKnot>,
    /// The build's lighting audit: every proven-ink note must light at
    /// its onset; this says which did, which a sibling adopted, and
    /// which stayed dark.
    qa: crate::qa::QaReport,
}

impl SheetLayer {
    /// Builds the layer: strip from the transcribed score's pages,
    /// scroll map from the alignment's warp path, highlights matched to
    /// the score's notes by `(score_start, pitch, track)` — the exact
    /// identity triple the alignment preserves.
    pub fn build(
        score: &TranscribedScore,
        timeline: &AlignedTimeline,
        staves_per_system: usize,
    ) -> Result<SheetLayer, SheetError> {
        let strip = build_strip(score, staves_per_system)?;
        Self::build_with_strip(score, timeline, strip)
    }

    /// Like [`SheetLayer::build`], but reuses an already-built strip —
    /// the printed-duration pass builds one to read head fill from, and
    /// rebuilding would double the strip work.
    pub fn build_with_strip(
        score: &TranscribedScore,
        timeline: &AlignedTimeline,
        mut strip: SheetStrip,
    ) -> Result<SheetLayer, SheetError> {
        // (score_start, pitch, track) → sheet row.
        let mut spot_of: std::collections::HashMap<(u64, u8, u16), usize> =
            std::collections::HashMap::with_capacity(score.notes.len());
        for (index, note) in score.notes.iter().enumerate() {
            spot_of.insert((note.start_time.to_bits(), note.pitch, note.track), index);
        }

        // Interior scroll anchors: detection-proven head positions
        // (head ink, ink-snapped spots, or shape-gated chord
        // completions — all riding printed ink) paired with the moment
        // their note sounds. Predictions are excluded — their x is the
        // linear beat fraction itself, the very assumption the anchors
        // exist to replace.
        let anchors: Vec<ScrollKnot> = timeline
            .notes
            .iter()
            .filter_map(|aligned| {
                let index =
                    spot_of.get(&(aligned.score_start.to_bits(), aligned.pitch, aligned.track))?;
                let spot = strip.notes.get(*index)?.as_ref()?;
                match spot.origin {
                    NoteSpotOrigin::HeadInk
                    | NoteSpotOrigin::SnappedInk
                    | NoteSpotOrigin::ChordInk
                    | NoteSpotOrigin::ProvenInk => Some(ScrollKnot {
                        time: aligned.audio_start,
                        x: spot.x,
                    }),
                    NoteSpotOrigin::Prediction => None,
                }
            })
            .collect();
        let scroll = ScrollMap::build_with_anchors(&strip.measures, timeline, &anchors);

        // Collect every matched note with ink, then light it at the
        // *recording's* onset. The artist hears when a note sounds; the
        // light has to land then. A chord's members share one onset, so
        // grouping by it also keeps the chord lighting as one — the
        // medley's 0:52 and 1:48 splices lit members a quarter-second
        // apart only because each followed its own printed column.
        //
        // One exception: a *stranded* onset, whose raw time lands well
        // past its printed column (the 2:43 head the scroll merge drops
        // as non-advancing), would light behind a playhead that already
        // raced past it. There the column's reading instant is the only
        // honest time: a head printed behind the playhead lights when
        // the print order says, never behind the reader.
        const ONSET_GROUP_EPS_S: f64 = 0.004;
        const STRANDED_AHEAD_PX: f32 = 48.0;
        // A group the OMR timed into one printed measure but engraved
        // in a later one is parked in the earlier measure's sustain:
        // its aligned onset lands between two attacks. The medley's
        // 1:58 fermata chord is the case — score time in the skipped
        // second ending, printed a bar later, aligned 0.64 s before
        // the attack that actually voices it. If the group is
        // mismeasured in that direction, sits on no attack, and the
        // gap before the next group holds exactly one attack, that
        // attack is its true onset. Both the light and the scroll
        // anchor move together.
        const SUSTAIN_RESCUE_MIN_GAP_S: f64 = 0.10;
        const SUSTAIN_RESCUE_MAX_S: f64 = 0.9;
        fn box_at_x(strip: &SheetStrip, x: f32) -> Option<usize> {
            strip.measures.iter().position(|b| x >= b.x0 && x < b.x1)
        }
        fn box_at_score(strip: &SheetStrip, score: f64) -> Option<usize> {
            strip
                .measures
                .iter()
                .position(|b| score >= b.score_start - 1e-9 && score < b.score_end - 1e-9)
        }
        let mut pending: Vec<(f64, f64, f64, NoteSpot)> = Vec::with_capacity(timeline.notes.len());
        for aligned in &timeline.notes {
            let key = (aligned.score_start.to_bits(), aligned.pitch, aligned.track);
            let Some(index) = spot_of.get(&key) else {
                continue;
            };
            let Some(Some(spot)) = strip.notes.get(*index) else {
                continue;
            };
            // Only proven notehead ink lights: a pixel-less prediction
            // has no ink of its own, and recoloring by region would
            // paint whatever notation sits at the guessed position —
            // key signatures, beams, empty staff. Unproven notes stay
            // dark (the chord rule is served by completion minting
            // shape-proven ink upstream, not by lighting guesses here).
            if spot.pixels.is_empty() {
                continue;
            }
            let duration = (aligned.audio_end - aligned.audio_start).max(MIN_VISIBLE_SECONDS);
            pending.push((
                aligned.audio_start,
                duration,
                aligned.score_start,
                spot.clone(),
            ));
        }
        pending.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut highlights = Vec::with_capacity(pending.len());
        let mut max_window = 0.0_f64;
        // Measure boxes whose printed cluster lost the onset to a
        // cluster in a *different* measure. That is the performance
        // cutting a printed measure: the score matched its notes to
        // the attacks of the measure actually played. Record it now,
        // before ghost adoption, so the cut measure's unplayed heads
        // cannot be lit by an edge attack from its neighbour.
        let mut overlapped = vec![false; strip.measures.len()];
        let mut cursor = 0;
        while cursor < pending.len() {
            let onset = pending[cursor].0;
            let mut end = cursor;
            while end + 1 < pending.len() && pending[end + 1].0 - onset <= ONSET_GROUP_EPS_S {
                end += 1;
            }
            let group = &pending[cursor..=end];
            // One onset can carry two *printed* positions when the
            // performance skips a printed measure: the skipped
            // measure's notes get matched to the same attacks as the
            // measure the player actually played, so at 1:58 a chord
            // at x=17861 and the sounding chord at x=18208 both lit
            // at 117.959 — one of them 347 px behind the playhead.
            // Split a group into printed clusters (a real chord is
            // one cluster; two voices on one beat can print a few
            // spaces apart) and keep the cluster nearest the paper's
            // position at that instant. A lone cluster is never
            // dropped — a stranded note still lights.
            let space = strip
                .note_space
                .iter()
                .flatten()
                .next()
                .copied()
                .unwrap_or(21.0);
            let mut ordered: Vec<&(f64, f64, f64, NoteSpot)> = group.iter().collect();
            ordered.sort_by(|a, b| {
                a.3.x
                    .partial_cmp(&b.3.x)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let mut clusters: Vec<Vec<&(f64, f64, f64, NoteSpot)>> = Vec::new();
            for member in ordered {
                let joins_last = clusters
                    .last()
                    .and_then(|last| last.last())
                    .is_some_and(|last| member.3.x - last.3.x <= space * 8.0);
                if joins_last {
                    clusters.last_mut().expect("checked above").push(member);
                } else {
                    clusters.push(vec![member]);
                }
            }
            let playhead = scroll.x_at(onset);
            let chosen = clusters
                .iter()
                .min_by(|a, b| {
                    let mean = |cluster: &[&(f64, f64, f64, NoteSpot)]| {
                        cluster.iter().map(|member| member.3.x).sum::<f32>() / cluster.len() as f32
                    };
                    (mean(a) - playhead)
                        .abs()
                        .partial_cmp(&(mean(b) - playhead).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .expect("a group has at least one member");
            // A repeat boundary sounds the section's last beat and its
            // first on the same attack — the playhead jumps back within
            // the instant, so the group legitimately holds two printed
            // positions: the one the paper leaves and the one it lands
            // on. Keep the cluster the paper lands on too. A skipped
            // printed measure (the case the nearest-cluster rule
            // exists for) never rewinds, so only the played column
            // lights there.
            const REWIND_PROBE_S: f64 = 0.2;
            let playhead_after = scroll.x_at(onset + REWIND_PROBE_S);
            let rewinds_here = playhead_after < playhead - 400.0;
            let mean_of = |cluster: &[&(f64, f64, f64, NoteSpot)]| {
                cluster.iter().map(|member| member.3.x).sum::<f32>() / cluster.len() as f32
            };
            let mut kept: Vec<&Vec<&(f64, f64, f64, NoteSpot)>> = vec![chosen];
            if rewinds_here {
                for cluster in &clusters {
                    if std::ptr::eq(cluster, chosen) {
                        continue;
                    }
                    if (mean_of(cluster) - playhead_after).abs() <= space * 12.0 {
                        kept.push(cluster);
                    }
                }
            }
            // The chord's own column: the median member. Deciding the
            // shared start from the median keeps a wide chord together
            // even when one member's ink is engraved off its beat.
            let mut columns: Vec<f32> = chosen.iter().map(|(_, _, _, spot)| spot.x).collect();
            columns.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let column = columns[columns.len() / 2];
            let chosen_box = box_at_x(&strip, column);
            for cluster in &clusters {
                if std::ptr::eq(cluster, chosen)
                    || kept.iter().any(|kept| std::ptr::eq(*kept, cluster))
                {
                    continue;
                }
                let mean = mean_of(cluster);
                if let Some(other) = box_at_x(&strip, mean) {
                    if Some(other) != chosen_box {
                        overlapped[other] = true;
                    }
                }
            }
            for cluster in kept.iter().copied() {
                let mut columns: Vec<f32> =
                    cluster.iter().map(|(_, _, _, spot)| spot.x).collect();
                columns.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let column = columns[columns.len() / 2];
                // Stranded: the paper is past this column and stays
                // past it (a landing spot after a rewind is not
                // stranded — the playhead reaches it within the
                // instant, so the light follows the sound).
                let mut audio_start = if scroll.x_at(onset) - column > STRANDED_AHEAD_PX
                    && playhead_after - column > STRANDED_AHEAD_PX
                {
                    scroll.t_at_before(column, onset)
                } else {
                    onset
                };
            // Sustain rescue (see the constants above): the group's
            // printed column is a later measure than its score time,
            // it sits on no attack, and exactly one attack lies before
            // the next group. That attack is the sound the print
            // depicts; move the light and its scroll anchor to it.
            if (audio_start - onset).abs() < 1e-9 {
                let score_start = group[0].2;
                if let (Some(score_box), Some(x_box)) =
                    (box_at_score(&strip, score_start), box_at_x(&strip, column))
                {
                    if x_box > score_box {
                        let next_onset = pending.get(end + 1).map_or(f64::INFINITY, |next| next.0);
                        let on_attack = timeline
                            .audio_attack_times
                            .iter()
                            .any(|attack| (attack - audio_start).abs() <= 0.06);
                        let mut candidates =
                            timeline
                                .audio_attack_times
                                .iter()
                                .copied()
                                .filter(|attack| {
                                    *attack > audio_start + SUSTAIN_RESCUE_MIN_GAP_S
                                        && *attack < next_onset - 0.02
                                        && *attack - audio_start <= SUSTAIN_RESCUE_MAX_S
                                });
                        if !on_attack {
                            if let Some(attack) = candidates.next() {
                                if candidates.next().is_none() {
                                    audio_start = attack;
                                }
                            }
                        }
                    }
                }
            }
                for (_, duration, _, spot) in cluster {
                    // A re-pinned (stranded) light starts at the
                    // column's crossing — possibly well before the
                    // note sounds. Whatever the start, the light must
                    // still cover the sounding instant: a head that
                    // goes dark a second before its own chord reads
                    // as a skipped chord, the defect no amount of
                    // scroll story-telling excuses.
                    let audio_end = (onset + *duration).max(audio_start + *duration);
                    highlights.push(Highlight {
                        audio_start,
                        audio_end,
                        spot: spot.clone(),
                    });
                    max_window = max_window.max(*duration);
                }
            }
            cursor = end + 1;
        }
        Self::claim_tie_continuation_heads(&mut strip.heads, &highlights, &scroll);
        Self::adopt_orphan_heads(&mut highlights, &mut strip.heads, &mut max_window);
        Self::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &overlapped,
            &scroll,
            &timeline.audio_attack_times,
            &mut max_window,
        );
        highlights.sort_by(|a, b| {
            a.audio_start
                .partial_cmp(&b.audio_start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // One printed head, one light. Completion and ghost adoption
        // can hand the same ink two windows (an OMR duplicate, a tied
        // note, a chord member adopted twice); recoloring it twice is
        // invisible but the second window would put a phantom anchor
        // on the scroll and can light the same head again seconds
        // later. Merge overlapping ink, keeping the first start and
        // extending through the last end (a tie stays lit).
        deduplicate_highlights(&mut highlights);
        for highlight in &highlights {
            max_window = max_window.max(highlight.audio_end - highlight.audio_start);
        }

        // Build-time self-check: every proven-ink note must light at
        // its onset. Dedup, mate-riding snaps, and wide gathers can
        // each darken one chord member; a lit sibling vouches for the
        // column and adopts it (the chord sounds as one). What stays
        // dark is reported, not shipped silently.
        let mut qa_events: Vec<(&NoteSpot, f64, f64, f64, u8, u16)> = timeline
            .notes
            .iter()
            .filter_map(|aligned| {
                let index = spot_of.get(&(
                    aligned.score_start.to_bits(),
                    aligned.pitch,
                    aligned.track,
                ))?;
                let spot = strip.notes.get(*index)?.as_ref()?;
                if spot.pixels.is_empty() {
                    return None;
                }
                Some((
                    spot,
                    aligned.audio_start,
                    aligned.audio_end,
                    aligned.score_start,
                    aligned.pitch,
                    aligned.track,
                ))
            })
            .collect();
        qa_events.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        // The audit's blind spot, made visible: aligned notes whose
        // spot carries no ink at all (the head was never found) are
        // not proven and escape the coverage check. Count them — the
        // aggregate must not look clean while a chord's ink was
        // never located.
        let mut inkless_samples: Vec<crate::qa::QaDarkNote> = Vec::new();
        let mut inkless_notes = 0_usize;
        for aligned in &timeline.notes {
            let proven = spot_of
                .get(&(
                    aligned.score_start.to_bits(),
                    aligned.pitch,
                    aligned.track,
                ))
                .and_then(|index| strip.notes.get(*index))
                .and_then(|spot| spot.as_ref())
                .is_some_and(|spot| !spot.pixels.is_empty());
            if proven {
                continue;
            }
            inkless_notes += 1;
            if inkless_samples.len() < 16 {
                inkless_samples.push(crate::qa::QaDarkNote {
                    pitch: aligned.pitch,
                    track: aligned.track,
                    score_time: aligned.score_start,
                    audio_time: aligned.audio_start,
                    x: 0.0,
                    y: 0.0,
                    origin: "Inkless".to_string(),
                    repaired: false,
                });
            }
        }
        let qa = crate::qa::verify_lighting(
            &qa_events,
            &mut highlights,
            &strip.measures,
            &timeline.audio_attack_times,
        );
        let mut qa = qa;
        qa.inkless_notes = inkless_notes;
        qa.inkless_samples = inkless_samples;
        qa.sliced_bands = strip
            .sliced_bands
            .iter()
            .map(|sliced| crate::qa::QaSlicedBand {
                band: sliced.band,
                page: sliced.page,
                system: sliced.system,
            })
            .collect();
        for highlight in &highlights {
            max_window = max_window.max(highlight.audio_end - highlight.audio_start);
        }

        // Rebuild the scroll map with every light as an anchor. The
        // first map (note anchors only) times the ghosts; once their
        // windows are known, the paper must reach their printed
        // columns at those instants too — otherwise a ghost adopted at
        // 2:27 lit 130 px ahead of the playhead. The map is the same
        // object the renderer follows, so this is the one place the
        // two clocks are reconciled.
        // Every proven-ink note also produced a highlight, and the
        // highlight may carry a repaired onset (a mismeasured group
        // re-pinned to the attack that voices it). Anchoring to the
        // raw note list would put the uncorrected time back on the
        // scroll, so the second map follows the lights themselves.
        let mut all_anchors: Vec<ScrollKnot> = highlights
            .iter()
            .map(|highlight| ScrollKnot {
                time: highlight.audio_start,
                x: highlight.spot.x,
            })
            .collect();
        all_anchors.sort_by(|a, b| {
            a.time
                .partial_cmp(&b.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut scroll = ScrollMap::build_with_anchors(&strip.measures, timeline, &all_anchors);
        // The final printed event owns the tail. A held chord ends the
        // piece; scrolling to the barline would slide the last note out
        // from under the playhead and leave the video on empty paper.
        if let Some(last_time) = highlights
            .iter()
            .map(|highlight| highlight.audio_start)
            .reduce(f64::max)
        {
            // Hold on the chord's own column, not its rightmost
            // ledger head: the last printed chord can span a notehead
            // width, and the playhead should sit on the chord.
            let mut columns: Vec<f32> = highlights
                .iter()
                .filter(|highlight| (highlight.audio_start - last_time).abs() <= 0.004)
                .map(|highlight| highlight.spot.x)
                .collect();
            columns.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let column = columns[columns.len() / 2];
            scroll.hold_from(last_time, column);
        }
        let anchors = all_anchors;

        // Staff-line rows: every band's detected line rows, ±1 px of
        // antialiasing. Bands are staff-anchored, so the rows agree
        // across the whole strip.
        let mut line_rows = vec![false; strip.height as usize];
        for rows in &strip.staff_rows {
            for &row in rows {
                let centre = row.round() as i64;
                for delta in -1..=1 {
                    let row = centre + delta;
                    if row >= 0 && (row as usize) < line_rows.len() {
                        line_rows[row as usize] = true;
                    }
                }
            }
        }

        Ok(SheetLayer {
            strip,
            scroll,
            highlights,
            max_window,
            line_rows,
            anchors,
            qa,
        })
    }

    /// Claims the printed continuation heads of a tie for the merged
    /// note's start-head highlight.
    ///
    /// The parser merges tied segments into one sounding note placed
    /// at its start head, so the tie's later printed head stays
    /// unmatched. Left unclaimed, orphan/ghost adoption recognizes it
    /// as a head in a played measure and lights it as a fresh chord
    /// member when the playhead reaches the later column — the 151.7 s
    /// report, where a held G lit again at the end of its tie instead
    /// of staying a light that began at its onset. A head on the same
    /// pitch row to the right of a highlight, read while that
    /// highlight's window still sounds, is such a continuation: it is
    /// the same note, not a new attack, so mark it claimed.
    fn claim_tie_continuation_heads(
        heads: &mut [crate::ink::Head],
        highlights: &[Highlight],
        scroll: &ScrollMap,
    ) {
        const TIE_EDGE_MARGIN_S: f64 = MIN_VISIBLE_SECONDS * 0.5;
        for head in heads.iter_mut() {
            if head.matched || !head_can_light(head) {
                continue;
            }
            let read_time = scroll.t_at(head.cx);
            let is_continuation = highlights.iter().any(|highlight| {
                let spot = &highlight.spot;
                let row_tolerance = (spot.half_h * 0.35).max(2.0);
                head.cx > spot.x + 1.0
                    && (head.cy - spot.y).abs() <= row_tolerance
                    && read_time > highlight.audio_start + TIE_EDGE_MARGIN_S
                    && read_time < highlight.audio_end - TIE_EDGE_MARGIN_S
            });
            if is_continuation {
                head.matched = true;
            }
        }
    }

    /// Chord adoption: a printed notehead the transcription missed
    /// lights with the chord that sounds it.
    ///
    /// The transcriber drops the tucked-in member of a printed
    /// second-cluster more often than any other head — the medley's
    /// final chord transcribed six of its seven printed rings — while
    /// the strip's own head detection still finds the orphan (an
    /// unmatched head). A chord sounds as one and must read as one,
    /// so an orphaned head pitch-adjacent to a lit member (within a
    /// space in y, inside the chord's printed cluster in x) rides that
    /// member's window with its exact ink. Orphans beyond the cluster
    /// are detection noise — clef fragments, double detections — and
    /// stay dark.
    fn adopt_orphan_heads(
        highlights: &mut Vec<Highlight>,
        heads: &mut [crate::ink::Head],
        max_window: &mut f64,
    ) {
        // A head is claimed when the strip matcher paired it to a
        // score note — the `matched` flag, not an ellipse overlap.
        // Fused-second chords ride a mate's tall window (fused-first
        // heads sit inside each other's half-size boxes), so a
        // geometric claim paints a neighbour's ink as taken; the
        // matcher's own pairing is the truth.
        let orphans: Vec<usize> = heads
            .iter()
            .enumerate()
            .filter(|(_, head)| !head.matched && head_can_light(head))
            .map(|(index, _)| index)
            .collect();
        if orphans.is_empty() {
            return;
        }
        // Chords = highlights sharing one onset. Starts are the
        // recording's onset grouped by the shared column, so a
        // chord's members share one; adjacent engraving — an
        // accidental, a separate notehead stem — can push a member a
        // pixel or two apart in x, never in time. Group within a few
        // milliseconds instead of demanding bit-identical starts, so
        // such a chord still reads as one.
        const CHORD_EPS_S: f64 = 0.004;
        let mut chords: std::collections::BTreeMap<i64, Vec<usize>> =
            std::collections::BTreeMap::new();
        for (index, highlight) in highlights.iter().enumerate() {
            let chord_key = (highlight.audio_start / CHORD_EPS_S).round() as i64;
            chords.entry(chord_key).or_default().push(index);
        }
        let mut adopted: std::collections::HashSet<(i64, i64)> = std::collections::HashSet::new();
        for members in chords.values() {
            for &or_head in &orphans {
                let hcx = heads[or_head].cx;
                let hcy = heads[or_head].cy;
                let key = (hcx.round() as i64, hcy.round() as i64);
                if adopted.contains(&key) {
                    continue;
                }
                // The nearest member in y wins; the cluster gates keep
                // distant strangers out.
                let nearest = members.iter().copied().min_by(|&a, &b| {
                    let da = (highlights[a].spot.y - hcy).abs();
                    let db = (highlights[b].spot.y - hcy).abs();
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                });
                let Some(member) = nearest else {
                    continue;
                };
                let spot = &highlights[member].spot;
                let dx = (spot.x - hcx).abs();
                let dy = (spot.y - hcy).abs();
                if dx > spot.half_w * 2.0 || dy > spot.half_h * 2.5 {
                    continue;
                }
                let mut pixels = heads[or_head].pixels.clone();
                pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                adopted.insert(key);
                // Adopted: the head is no longer anybody's to take —
                // the ghost pass must not re-adopt it with a scroll
                // window of its own.
                heads[or_head].matched = true;
                let audio_start = highlights[member].audio_start;
                // The orphan holds for as long as the chord's members
                // on its *own* track. A piano chord's hands sound the
                // same onset but release independently, and an orphan
                // riding the far hand's release would hold a strip head
                // past its own voice's end (m9's and m10's second
                // treble heads carried the bass's longer window).
                let track = highlights[member].spot.track;
                let audio_end = members
                    .iter()
                    .filter(|&&index| highlights[index].spot.track == track)
                    .map(|&index| highlights[index].audio_end)
                    .fold(f64::NEG_INFINITY, f64::max);
                highlights.push(Highlight {
                    audio_start,
                    audio_end,
                    spot: NoteSpot {
                        x: hcx,
                        y: hcy,
                        half_w: spot.half_w,
                        half_h: spot.half_h,
                        pixels,
                        // The chord vouches: same rule as completion.
                        origin: NoteSpotOrigin::ChordInk,
                        track: spot.track,
                    },
                });
                *max_window = (*max_window).max(audio_end - audio_start);
            }
        }
    }
    /// Detected noteheads the score never transcribed: a single-note
    /// onset — not a chord's tucked-in member, which
    /// [`Self::adopt_orphan_heads`] covers — that the OMR dropped
    /// from the sheet but the strip's head detection still found
    /// (m4's B3, the medley's 2:27 beamed head and 2:56 run). The
    /// note sounds in the recording, so it must light; there is simply
    /// no score row to ride.
    ///
    /// A ghost's onset comes from the recording's own attack times —
    /// [`AlignedTimeline::audio_attack_times`]. With no score row, the
    /// scroll map's interpolation is the only other guess, and it is
    /// wrong exactly where a note was dropped: the 2:27 head prints
    /// close to the next column but sounds right after the previous
    /// chord. Among the attacks between the neighbouring printed
    /// columns' onsets, the one nearest the scroll clock and not
    /// already claimed by a transcribed note is the ghost's onset.
    /// Without attack times (an older dump) the scroll clock is the
    /// fallback. The light releases at the next printed event's onset,
    /// so a beamed pair reads as two notes rather than one long light.
    ///
    /// A measure box with no claimed ink at all is a printed measure
    /// the performance skips (the medley's 1:56 gap): its heads stay
    /// dark, because lighting them would paint notes nobody played.
    ///
    /// Its value still runs to the next printed column on the same
    /// staff (staves are ~6 spaces apart, so a 4.5-space y window
    /// keeps the search on the ghost's own staff) or to the measure's
    /// end, which is the release fallback for a strip's last lone head.
    fn adopt_untimed_ghost_heads(
        highlights: &mut Vec<Highlight>,
        strip: &SheetStrip,
        overlapped: &[bool],
        scroll: &ScrollMap,
        attacks: &[f64],
        max_window: &mut f64,
    ) {
        // A head is claimed by the strip's own pairing — `matched`
        // (set by the matcher or the orphan adoption above) — not by
        // whether it sits inside a spot's half-size ellipse. The
        // ellipse is a head-scale reach: a fused-second head rides
        // its mate's tall window and "inside" there paints real ink
        // as taken. The matcher's pairing is the truth.
        //
        // Attack times are shared by the whole chord, so a claimed
        // attack is matched within a hair rather than exactly.
        const ATTACK_CLAIM_EPS_S: f64 = 0.03;
        /// How far from the scroll clock an unclaimed attack may be and
        /// still be believed. Wider than a beat at ordinary tempos, so a
        /// dropped note can be rescued; a whole measure of wrongness is
        /// not a timing estimate but a guess.
        const ATTACK_REACH_S: f64 = 0.9;
        let mut used: Vec<f64> = highlights.iter().map(|h| h.audio_start).collect();
        let mut candidates: Vec<(usize, f32, f32)> = Vec::new();
        for (head_index, head) in strip.heads.iter().enumerate() {
            if head.matched || !head_can_light(head) {
                continue;
            }
            let Some(box_index) = strip
                .measures
                .iter()
                .position(|b| head.cx >= b.x0 && head.cx < b.x1)
            else {
                continue;
            };
            // A box whose printed cluster lost its onset to a later
            // measure is the measure the performance cut; its heads
            // stay dark whatever edge attacks sit nearby.
            if overlapped.get(box_index).copied().unwrap_or(false) {
                continue;
            }
            let box_ = &strip.measures[box_index];
            let span = box_.x1 - box_.x0;
            if span <= 0.0 {
                continue;
            }
            // A box with no *surviving* light is the printed measure the
            // performance skipped. Claimed ink alone is not proof: when
            // the performance cuts a measure, its notes are matched to
            // the attacks of the measure actually played, and the
            // cluster choice above drops the skipped measure's copy
            // (the medley's second ending at 1:58 has one claimed head
            // that is dropped in favour of the sounding chord a bar
            // later). Lighting ghosts there paints notes nobody played
            // and drags the scroll across the cut measure.
            let played = highlights
                .iter()
                .any(|highlight| highlight.spot.x >= box_.x0 && highlight.spot.x < box_.x1);
            // A surviving light proves playback. An all-ghost box may
            // still be played: the OMR can drop every note in it (the
            // 2:33 measure), and only the recording's attacks prove
            // it. Those attacks must fall inside the box's dwell and
            // stay clear of the neighbouring boxes' own onsets — the
            // skipped second ending at 1:58 sits between a run's last
            // attack and the next chord, and those edge attacks
            // belong to the neighbours, not to it.
            let played = played || {
                let x0t = scroll.t_at(box_.x0);
                let x1t = scroll.t_at(box_.x1);
                let prev_onset = highlights
                    .iter()
                    .filter(|highlight| highlight.spot.x < box_.x0)
                    .map(|highlight| highlight.audio_start)
                    .fold(f64::NEG_INFINITY, f64::max);
                let next_onset = highlights
                    .iter()
                    .filter(|highlight| highlight.spot.x >= box_.x1)
                    .map(|highlight| highlight.audio_start)
                    .fold(f64::INFINITY, f64::min);
                attacks.iter().any(|&attack| {
                    // A compressed measure can be shorter than the
                    // pacing margins; allow a little outside its dwell
                    // (but never a neighbour's own onset).
                    attack > x0t - 0.10
                        && attack < x1t + 0.10
                        && attack > prev_onset + 0.10
                        && attack < next_onset - 0.10
                        && !highlights
                            .iter()
                            .any(|highlight| (highlight.audio_start - attack).abs() <= 0.06)
                })
            };
            if !played {
                continue;
            }
            let space = strip
                .staff_rows
                .get(box_.band)
                .and_then(|rows| rows.first().map(|top| rows[1] - top))
                .unwrap_or(21.0);
            let next_x = strip
                .heads
                .iter()
                .filter(|other| other.cx > head.cx + space * 0.55)
                .filter(|other| (other.cy - head.cy).abs() <= 4.5 * space)
                .map(|other| other.cx)
                .reduce(f32::min)
                .unwrap_or(box_.x1);
            let value_x = (next_x - head.cx).max(space * 0.25);
            candidates.push((head_index, value_x, space));
        }
        // Left to right, so each ghost's neighbours include the ones
        // already adopted.
        candidates.sort_by(|a, b| {
            strip.heads[a.0]
                .cx
                .partial_cmp(&strip.heads[b.0].cx)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let first_ghost = highlights.len();
        // Ghosts that are a chord's printed member share the chord's
        // onset and release, even though a transcribed member already
        // claimed that attack. Two voices on one column are one
        // sounded event; the old rule sent the ghost to the nearest
        // *unclaimed* attack, which at 2:27 was half a second earlier
        // and lit 130 px behind the playhead.
        let mut shared_columns: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for (head_index, value_x, space) in candidates {
            let head = &strip.heads[head_index];
            let scroll_start = scroll.t_at(head.cx);
            // The sounding instants of the printed events on either
            // side bound the attacks this ghost can own. `highlights`
            // is still in construction order, so this is a scan, not a
            // sort — the ghost count is small. Keep each boundary's
            // column too: when a run of dropped heads has fewer attacks
            // than heads, the leftovers share the interval by print
            // order instead of sliding behind the playhead.
            let (prev_start, prev_x) = highlights.iter().filter(|h| h.spot.x < head.cx).fold(
                (f64::NEG_INFINITY, head.cx),
                |(time, x), h| {
                    if h.audio_start > time || (h.audio_start == time && h.spot.x > x) {
                        (h.audio_start, h.spot.x)
                    } else {
                        (time, x)
                    }
                },
            );
            let (next_start, next_x) = highlights.iter().filter(|h| h.spot.x > head.cx).fold(
                (f64::INFINITY, head.cx),
                |(time, x), h| {
                    if h.audio_start < time || (h.audio_start == time && h.spot.x < x) {
                        (h.audio_start, h.spot.x)
                    } else {
                        (time, x)
                    }
                },
            );
            // A printed chord shares one column. If a lit note already
            // sits on this column, the ghost is its untranscribed
            // member: take the chord's own window.
            let chord_mate = highlights
                .iter()
                .filter(|h| (h.spot.x - head.cx).abs() <= space * 0.65)
                .min_by(|a, b| {
                    (a.audio_start - scroll_start)
                        .abs()
                        .partial_cmp(&(b.audio_start - scroll_start).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            let mut audio_start = scroll_start;
            let mut chord_end = None;
            if let Some(mate) = chord_mate {
                audio_start = mate.audio_start;
                chord_end = Some(mate.audio_end);
                shared_columns.insert(highlights.len());
            } else if let Some(&attack) = attacks
                .iter()
                .filter(|&&t| {
                    t > prev_start + ATTACK_CLAIM_EPS_S && t < next_start - ATTACK_CLAIM_EPS_S
                })
                .filter(|&&t| !used.iter().any(|&u| (u - t).abs() <= ATTACK_CLAIM_EPS_S))
                .filter(|&&t| (t - scroll_start).abs() <= ATTACK_REACH_S)
                .min_by(|&&a, &&b| {
                    (a - scroll_start)
                        .abs()
                        .partial_cmp(&(b - scroll_start).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            {
                audio_start = attack;
            }
            if chord_mate.is_none() && audio_start < prev_start - 1e-9 {
                // A fallback scroll time behind an earlier printed
                // light would put this head behind the playhead the
                // moment it lights (and the monotone scroll merge drops
                // its anchor). Read it in print order between its lit
                // neighbours instead: a dropped beamed run lights one
                // head after another as the paper crosses them.
                if prev_start.is_finite()
                    && next_start.is_finite()
                    && next_start > prev_start
                    && prev_x < head.cx
                    && head.cx < next_x
                {
                    let frac = ((head.cx - prev_x) / (next_x - prev_x)).clamp(0.0, 1.0);
                    audio_start = prev_start + (next_start - prev_start) * f64::from(frac);
                } else {
                    audio_start = prev_start.max(audio_start);
                }
            }
            used.push(audio_start);
            let audio_end = chord_end
                .unwrap_or_else(|| scroll.t_at(head.cx + value_x))
                .max(audio_start + MIN_VISIBLE_SECONDS);

            let mut pixels = head.pixels.clone();
            pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            let (min_x, min_y) = pixels
                .iter()
                .copied()
                .reduce(|acc, p| (acc.0.min(p.0), acc.1.min(p.1)))
                .unwrap_or((0, 0));
            let (max_x, max_y) = pixels
                .iter()
                .copied()
                .reduce(|acc, p| (acc.0.max(p.0), acc.1.max(p.1)))
                .unwrap_or((0, 0));
            highlights.push(Highlight {
                audio_start,
                audio_end,
                spot: NoteSpot {
                    x: head.cx,
                    y: head.cy,
                    half_w: f32::max(1.0, ((max_x - min_x) as f32 + 1.0) * 0.5),
                    half_h: f32::max(1.0, ((max_y - min_y) as f32 + 1.0) * 0.5),
                    pixels,
                    origin: NoteSpotOrigin::ChordInk,
                    track: 0,
                },
            });
            *max_window = (*max_window).max(audio_end - audio_start);
        }
        // Release each ghost at the next printed event's onset, so a
        // beamed pair reads as two notes instead of one long light.
        // (The provisional release above still bounds a lone last head.)
        let mut order: Vec<(f32, usize)> = highlights
            .iter()
            .enumerate()
            .map(|(index, highlight)| (highlight.spot.x, index))
            .collect();
        order.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        for pair in order.windows(2) {
            let (_, index) = pair[0];
            let (_, next) = pair[1];
            if index < first_ghost || shared_columns.contains(&index) {
                continue;
            }
            let start = highlights[index].audio_start;
            let end = highlights[next]
                .audio_start
                .max(start + MIN_VISIBLE_SECONDS);
            highlights[index].audio_end = end;
            *max_window = (*max_window).max(end - start);
        }
    }

    /// The underlying strip (geometry + pixels) — for probes and tests.
    pub fn strip(&self) -> &SheetStrip {
        &self.strip
    }

    /// Strip x the playhead sits at for audio time `now` — the scroll
    /// map's raw answer, for diagnostics and cross-checks.
    pub fn playhead_x_at(&self, now: f64) -> f64 {
        f64::from(self.scroll.x_at(now))
    }

    /// The scroll map's anchors — audio time / strip x — for
    /// diagnostics.
    pub fn scroll_knots(&self) -> &[ScrollKnot] {
        self.scroll.knots()
    }

    /// The paper's strip coordinate at audio time `t`. The preview's
    /// feedback report records this so a reviewer and the person
    /// debugging it see the same column.
    pub fn scroll_x_at(&self, t: f64) -> f32 {
        self.scroll.x_at(t)
    }

    /// Notes that carry highlight geometry, of all aligned notes.
    pub fn highlighted_notes(&self) -> usize {
        self.highlights.len()
    }

    /// The highlight windows — each note's aligned audio span plus its
    /// strip spot — for probes that verify the rendered video (which
    /// notes must be mint at a given time, and where on screen).
    pub fn highlights(&self) -> &[Highlight] {
        &self.highlights
    }

    /// The build's lighting audit — serialized into preview bundles and
    /// logged at build time, so a build that cannot light its notes
    /// says so without waiting for user reports.
    pub fn qa(&self) -> &crate::qa::QaReport {
        &self.qa
    }

    /// The strip's measure boxes — the box-edge scroll candidates the
    /// map merges with the note anchors. Diagnostic: the anchor audit
    /// re-plays the merge to read crawl-burst windows against the raw
    /// candidates.
    pub fn measure_boxes(&self) -> &[MeasureBox] {
        &self.strip.measures
    }

    /// The raw detection-proven anchors the scroll map merged with the
    /// box edges — the map's knot inputs, before any windowing.
    pub fn scroll_anchor_inputs(&self) -> &[ScrollKnot] {
        &self.anchors
    }

    /// Draws the sheet band over `frame` (RGBA8, `canvas` pixels) for
    /// audio time `now`. `band` is the normalized screen region the
    /// sheet occupies — everything outside it is left untouched.
    pub fn draw(
        &self,
        frame: &mut [u8],
        canvas: (u32, u32),
        band: Rect,
        now: f64,
        config: &RenderConfig,
    ) {
        let (canvas_w, canvas_h) = canvas;
        let bx = (band.x * canvas_w as f32).round().max(0.0) as u32;
        let by = (band.y * canvas_h as f32).round().max(0.0) as u32;
        let bw = ((band.width * canvas_w as f32).round() as u32)
            .min(canvas_w.saturating_sub(bx))
            .max(1);
        let bh = ((band.height * canvas_h as f32).round() as u32)
            .min(canvas_h.saturating_sub(by))
            .max(1);

        let scale = bh as f32 / self.strip.height as f32;
        let inv_scale = 1.0 / scale.max(1e-6);
        // Strip x at the band's left edge: the playhead's strip position
        // minus the read-ahead the anchor fraction implies.
        let playhead_x = scroll_px(bx, bw, PLAYHEAD_FRACTION);
        let scroll_left = self.scroll.x_at(now) - (playhead_x - bx as f32) * inv_scale;

        // Notes sounding now, as screen-space boxes.
        let theme = &config.theme;
        let strip_w = self.strip.width as i64;
        let mut active: Vec<ActiveBox> = Vec::with_capacity(8);
        let upper = self
            .highlights
            .partition_point(|highlight| highlight.audio_start <= now);
        let cutoff = now - self.max_window;
        let lower =
            self.highlights[..upper].partition_point(|highlight| highlight.audio_start <= cutoff);
        for highlight in &self.highlights[lower..upper] {
            if highlight.audio_end <= now {
                continue;
            }
            let spot = &highlight.spot;
            let x0 = playhead_screen_x(spot.x - spot.half_w, bx, scroll_left, scale);
            let x1 = playhead_screen_x(spot.x + spot.half_w, bx, scroll_left, scale);
            let y0 = by as f32 + (spot.y - spot.half_h) * scale;
            let y1 = by as f32 + (spot.y + spot.half_h) * scale;
            // The spot's head pixels arrive row-sorted; lexicographic
            // (row, col) order maps directly onto sorted strip keys.
            let pixels: Vec<i64> = spot
                .pixels
                .iter()
                .map(|&(x, y)| i64::from(y) * strip_w + i64::from(x))
                .collect();
            let base = theme.track_color(spot.track);
            let seed = effect_seed(
                f64::from(spot.x) * 0.5,
                f64::from(spot.y) * 0.5 + f64::from(spot.track) * 13.0,
            );
            // Sprite tints quantize their colors so the browser's
            // per-color sprite cache stays small; boundaries/glows use
            // the continuous helpers.
            let color = highlight_tint(
                theme.highlight_effect,
                base,
                theme.active_color,
                now,
                seed,
                true,
            );
            let (glow, glow_strength) = match theme.highlight_effect {
                HighlightEffect::Glow => (None, 0.0),
                HighlightEffect::Fire => (
                    Some(highlight_tint(
                        HighlightEffect::Fire,
                        base,
                        theme.active_color,
                        now,
                        seed + 1.7,
                        false,
                    )),
                    0.55,
                ),
                HighlightEffect::Sparkle => (Some(SPARKLE_WARM), 0.38),
                HighlightEffect::Rainbow => (Some(color), 0.32),
            };
            let glow_pad = (spot.half_h * scale * 1.6).clamp(4.0, 18.0);
            active.push(ActiveBox {
                x0,
                x1,
                y0,
                y1,
                pixels,
                color,
                glow,
                glow_strength,
                glow_pad,
            });
        }

        let opacity = config.opacity.clamp(0.0, 1.0);
        let strip_h = self.strip.height;
        // Strip pixels per screen pixel per axis, rounded up: the
        // footprint an exact-pixel membership check must cover.
        let footprint = (inv_scale.ceil() as i64).max(1);

        // Style inks. The strip raster is black ink on white paper;
        // ink coverage (1 − min channel) recolors every pixel into
        // theme colors while keeping its printed shape. The paper
        // layer's own alpha lets the video show through the paper
        // while the ink stays strong.
        let paper = theme.paper_color;
        let ink = theme.ink_color;
        let line = theme.line_color.unwrap_or(theme.ink_color);
        let paper_alpha = theme.paper_opacity.clamp(0.0, 1.0);
        let fade = theme.edge_fade.clamp(0.0, 0.45);
        let smoke = theme.smoke.clamp(0.0, 1.0);
        let fade_px = (fade * bh as f32).max(1.0);

        for row in by..by + bh {
            let strip_row = ((row - by) as f32 * inv_scale) as u32;
            let outside_vertically = strip_row >= strip_h;
            // Edge fade: smoothstep from the band's top/bottom edges
            // into the core, so the paper melts into the video instead
            // of ending in a hard line.
            let mut weight = opacity;
            let mut fade_frac = 1.0_f32;
            if fade > 0.0 {
                let from_top = (row - by + 1) as f32 / fade_px;
                let from_bottom = (by + bh - row) as f32 / fade_px;
                fade_frac = from_top.min(from_bottom).clamp(0.0, 1.0);
                fade_frac = fade_frac * fade_frac * (3.0 - 2.0 * fade_frac);
                weight *= fade_frac;
            }
            // Boxes covering this row (there are only a few).
            let mut row_boxes: Vec<&ActiveBox> = Vec::with_capacity(active.len());
            let mut row_glows: Vec<(f32, f32, f32, f32, Color, f32)> = Vec::new();
            for active_box in &active {
                if (row as f32) >= active_box.y0.floor()
                    && (row as f32) < active_box.y1.ceil()
                {
                    row_boxes.push(active_box);
                }
                if let Some(glow) = active_box.glow {
                    let top = active_box.y0 - active_box.glow_pad;
                    let bottom = active_box.y1 + active_box.glow_pad;
                    if (row as f32) + 0.5 >= top && (row as f32) + 0.5 < bottom {
                        let cx = (active_box.x0 + active_box.x1) * 0.5;
                        let cy = (active_box.y0 + active_box.y1) * 0.5;
                        let rx = (active_box.x1 - active_box.x0) * 0.5 + active_box.glow_pad;
                        let ry = (active_box.y1 - active_box.y0) * 0.5 + active_box.glow_pad;
                        row_glows.push((
                            cx,
                            cy,
                            rx.max(1.0),
                            ry.max(1.0),
                            glow,
                            active_box.glow_strength,
                        ));
                    }
                }
            }
            for col in bx..bx + bw {
                let strip_col = (scroll_left + (col - bx) as f32 * inv_scale) as i64;
                // Smoke: value noise thins the paper (everywhere a
                // little, in the fade zone a lot) so the band breathes
                // like fog instead of sitting as a flat rectangle.
                let mut paper_a = paper_alpha;
                let mut row_weight = weight;
                if smoke > 0.0 {
                    let n = noise2(col as f32 / 24.0, row as f32 / 24.0);
                    paper_a *= 1.0 - smoke * 0.3 * n;
                    row_weight *= 1.0 - smoke * 0.5 * n * (1.0 - fade_frac);
                }
                let mut coverage = 0.0_f32;
                let mut accent: Option<Color> = None;
                let line_row =
                    !outside_vertically && self.line_rows[strip_row.min(strip_h - 1) as usize];
                if !outside_vertically && strip_col >= 0 && strip_col < strip_w {
                    let index = ((strip_row as i64 * strip_w + strip_col) * 4) as usize;
                    let (r, g, b) = (
                        self.strip.rgba[index],
                        self.strip.rgba[index + 1],
                        self.strip.rgba[index + 2],
                    );
                    coverage = 1.0 - r.min(g).min(b) as f32 / 255.0;
                    // Highlight: exact head-pixel membership, exactly
                    // as before — only the ink it wins changes color.
                    for active_box in &row_boxes {
                        if (col as f32) >= active_box.x0.floor()
                            && (col as f32) < active_box.x1.ceil()
                        {
                            // Hard gate: no proven pixels, no
                            // recolor. (The layer build already drops
                            // pixel-less predictions; this keeps the
                            // invariant local.)
                            if active_box.pixels.is_empty() {
                                continue;
                            }
                            // The screen pixel covers a small
                            // rectangle of strip pixels (one per
                            // axis, rounded up). It recolors when
                            // ANY strip pixel under it is the
                            // head's ink — at 1:1 one pixel, at
                            // the usual 0.8× band scale a 2×2
                            // block, in shrunken test canvases
                            // more.
                            let mut hit = false;
                            for drow in 0..footprint {
                                for dcol in 0..footprint {
                                    let key = i64::from(strip_row + drow as u32) * strip_w
                                        + strip_col
                                        + dcol;
                                    if active_box.pixels.binary_search(&key).is_ok() {
                                        hit = true;
                                        break;
                                    }
                                }
                                if hit {
                                    break;
                                }
                            }
                            if hit {
                                accent = Some(active_box.color);
                                break;
                            }
                        }
                    }
                }
                let ink_color = accent.unwrap_or(if line_row { line } else { ink });
                // The convex blend: ink at full band weight, paper at
                // its own alpha, the video showing through whatever is
                // left. With default colors and no fade this is the
                // old `frame × (1−opacity) + band × opacity`.
                let a_ink = row_weight * coverage;
                let a_paper = row_weight * paper_a * (1.0 - coverage);
                let keep = 1.0 - a_ink - a_paper;
                let out = (row as usize * canvas_w as usize + col as usize) * 4;
                let mut or = ink_color.r * 255.0 * a_ink
                    + paper.r * 255.0 * a_paper
                    + f32::from(frame[out]) * keep;
                let mut og = ink_color.g * 255.0 * a_ink
                    + paper.g * 255.0 * a_paper
                    + f32::from(frame[out + 1]) * keep;
                let mut ob = ink_color.b * 255.0 * a_ink
                    + paper.b * 255.0 * a_paper
                    + f32::from(frame[out + 2]) * keep;

                // Effect halos: soft elliptical glow around each lit head
                // on top of paper and ink.
                if !row_glows.is_empty() {
                    let px = col as f32 + 0.5;
                    let py = row as f32 + 0.5;
                    for &(cx, cy, rx, ry, glow, strength) in &row_glows {
                        let dx = (px - cx) / rx;
                        let dy = (py - cy) / ry;
                        let d2 = dx * dx + dy * dy;
                        if d2 < 1.0 {
                            let falloff = 1.0 - d2;
                            let a = (strength * row_weight * falloff * falloff)
                                .clamp(0.0, 0.9);
                            if a > 0.002 {
                                let inv = 1.0 - a;
                                or = or * inv + glow.r * 255.0 * a;
                                og = og * inv + glow.g * 255.0 * a;
                                ob = ob * inv + glow.b * 255.0 * a;
                            }
                        }
                    }
                }

                // The playhead line, over everything — unless the
                // caller turned it off.
                if config.theme.show_line
                    && (col as f32) >= playhead_x
                    && (col as f32) < playhead_x + PLAYHEAD_LINE_WIDTH
                {
                    let grid = &config.theme.grid_color;
                    or = lerp_channel(or, grid.r, PLAYHEAD_LINE_STRENGTH);
                    og = lerp_channel(og, grid.g, PLAYHEAD_LINE_STRENGTH);
                    ob = lerp_channel(ob, grid.b, PLAYHEAD_LINE_STRENGTH);
                }

                frame[out] = or.round().clamp(0.0, 255.0) as u8;
                frame[out + 1] = og.round().clamp(0.0, 255.0) as u8;
                frame[out + 2] = ob.round().clamp(0.0, 255.0) as u8;
                frame[out + 3] = 255;
            }
        }
    }
}

/// Whether a detected head's ink is notehead-shaped enough to light as
/// a ghost or orphan. Filled heads are gated on window fill: an
/// eighth-note flag's crown survives erosion, and the uniform-measure
/// warp can squeeze its window into a notehead-sized box, but its
/// sparse curved ink is not a head. Hollow heads were already vetted
/// by `hollow_head_window_ok` and always pass here.
pub(crate) fn head_can_light(head: &crate::ink::Head) -> bool {
    head.kind != crate::ink::HeadKind::Filled
        || crate::ink::filled_head_window_ok(&head.pixels)
}

/// Merges highlights that light the same printed ink.
///
/// Completion and ghost adoption can hand one head two windows — an
/// OMR duplicate note, a tie, a chord member adopted twice. The second
/// window recolors ink that is already lit (invisible), but it also
/// becomes a scroll anchor at a different instant, which is not
/// invisible: the paper cannot be at the same head twice, so one of
/// the two lights ends up off the playhead. Keep the first onset and
/// extend through the last end (a tie stays continuously lit).
/// Two highlights whose spots sit within this distance in both axes
/// light the same printed head — a duplicate window on one head. Two
/// members a second apart sit ~a head-width apart (more than this)
/// and must keep their own lights.
const DEDUP_SAME_HEAD_PX: f32 = 6.0;

fn deduplicate_highlights(highlights: &mut Vec<Highlight>) {    if highlights.len() < 2 {
        return;
    }
    let mut kept: Vec<Highlight> = Vec::with_capacity(highlights.len());
    for highlight in highlights.drain(..) {
        let mut merged = false;
        // Recent highlights only: the same head cannot recur minutes
        // later without a new printed head, and scanning the whole
        // list for every note would be quadratic.
        for existing in kept.iter_mut().rev().take(24) {
            if existing.audio_start - highlight.audio_start > 4.0 {
                break;
            }
            // The windows must also meet in time: a repeat pass
            // replays the same printed head seconds later — its own
            // light, not a continuation of the first pass's. A tie or
            // an OMR duplicate sits within a fraction of a second.
            //
            // And the centres must agree: two chord members a second
            // apart print side by side, share the chord's one window,
            // and their gathered ink can overlap heavily — but their
            // centres are distinct printed heads. Merging by ink
            // overlap alone left the second head dark for the whole
            // chord (the "half a chord lights" defect).
            if pixel_overlap(&existing.spot.pixels, &highlight.spot.pixels) >= 0.6
                && highlight.audio_start <= existing.audio_end + 0.5
                && (existing.spot.x - highlight.spot.x).abs() <= DEDUP_SAME_HEAD_PX
                && (existing.spot.y - highlight.spot.y).abs() <= DEDUP_SAME_HEAD_PX
            {
                existing.audio_end = existing.audio_end.max(highlight.audio_end);
                // The merged light keeps BOTH sets' ink: a mate riding
                // the same head can carry pitch-row growth the other
                // lacks (the 38.24s chord's top arc lived only in the
                // rider's set and went dark when the rider merged away).
                let mut pixels = existing.spot.pixels.clone();
                pixels.extend(highlight.spot.pixels.iter().copied());
                pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                pixels.dedup();
                let (min_x, min_y) = pixels
                    .iter()
                    .copied()
                    .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
                    .expect("merged pixels non-empty");
                let (max_x, max_y) = pixels
                    .iter()
                    .copied()
                    .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
                    .expect("merged pixels non-empty");
                let space = (existing.spot.half_w / 0.35).max(existing.spot.half_h / 0.3);
                existing.spot.half_w = ((max_x - min_x + 1) as f32 * 0.5)
                    .max(space * 0.35);
                existing.spot.half_h = ((max_y - min_y + 1) as f32 * 0.5)
                    .max(space * 0.3);
                existing.spot.pixels = pixels;
                merged = true;
                break;
            }
        }
        if !merged {
            kept.push(highlight);
        }
    }
    kept.sort_by(|a, b| {
        a.audio_start
            .partial_cmp(&b.audio_start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    *highlights = kept;
}

/// Fraction of the smaller pixel set that the two sets share.
fn pixel_overlap(a: &[(i32, i32)], b: &[(i32, i32)]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let shared = small
        .iter()
        .filter(|&&(x, y)| {
            // Spot pixels are sorted by (y, x); compare with the same
            // key or binary search misses every element.
            large
                .binary_search_by(|&(lx, ly)| (ly, lx).cmp(&(y, x)))
                .is_ok()
        })
        .count();
    shared as f32 / small.len() as f32
}

/// Smooth deterministic value noise in [0, 1): a hashed integer
/// lattice with bilinear smoothing — the smoke behind the notes.
fn noise2(x: f32, y: f32) -> f32 {
    let xi = x.floor();
    let yi = y.floor();
    let xf = x - xi;
    let yf = y - yi;
    let lattice = |ix: i32, iy: i32| -> f32 {
        let mut n = ix
            .wrapping_mul(374761393)
            .wrapping_add(iy.wrapping_mul(668265263));
        n = (n ^ (n >> 13)).wrapping_mul(1274126177);
        n ^= n >> 16;
        (n & 0xFFFF) as f32 / 65535.0
    };
    let (ix, iy) = (xi as i32, yi as i32);
    let u = xf * xf * (3.0 - 2.0 * xf);
    let v = yf * yf * (3.0 - 2.0 * yf);
    let a = lattice(ix, iy);
    let b = lattice(ix + 1, iy);
    let c = lattice(ix, iy + 1);
    let d = lattice(ix + 1, iy + 1);
    a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v
}

fn scroll_px(bx: u32, bw: u32, fraction: f32) -> f32 {
    bx as f32 + bw as f32 * fraction
}

/// Screen x of a strip x for this frame's scroll position.
fn playhead_screen_x(strip_x: f32, bx: u32, scroll_left: f32, scale: f32) -> f32 {
    bx as f32 + (strip_x - scroll_left) * scale
}

/// Blends one f32 channel toward a `Color` channel (0.0–1.0) by `alpha`.
fn lerp_channel(from: f32, to: f32, alpha: f32) -> f32 {
    from + (to * 255.0 - from) * alpha
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_core::{MeasureSpan, NoteEvent, SheetNoteMeta};

    /// A 2-measure one-staff page, synthetic but detection-friendly:
    /// five lines, two barlines, and a notehead-sized blob under each
    /// note's spot (note 1 sits one space below the bottom line, note 2
    /// right on it — the blob fuses with the staff line there, which
    /// is the case the snap's bridge logic exists for). With no blobs
    /// the recolor tests used to pass by lighting the staff line a
    /// too-big box reached — the defect they exist to catch.
    fn tiny_page() -> PageImage {
        let width = 300_usize;
        let height = 60_usize;
        let mut rgba = vec![255_u8; width * height * 4];
        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
            rgba[index + 3] = 255;
        };
        for line in 0..5 {
            for x in 0..width {
                fill(x, 10 + line * 10, &mut rgba); // lines at 10,20,30,40,50
            }
        }
        for x in [20, 160, 300 - 1] {
            for y in 10..50 {
                fill(x, y, &mut rgba);
            }
        }
        // Notehead blobs (axis-aligned ellipses) at the two notes'
        // positions: ~x=105 (8.5 spaces past the first measure box —
        // outside the header false-positive zone, where real
        // engraving also keeps the system's first notehead) and
        // ~x=230 (halfway through measure 2), on the bottom staff
        // line. Note 0's beat-0 prediction sits at its measure box's
        // left edge, left of every head — the system-start case the
        // matcher's extension rule exists for.
        for (cx, cy) in [(105_usize, 50_usize), (230, 50)] {
            for y in (cy - 4)..=(cy + 4) {
                for x in (cx - 6)..=(cx + 6) {
                    let dx = (x as f32 - cx as f32) / 6.0;
                    let dy = (y as f32 - cy as f32) / 4.0;
                    if dx * dx + dy * dy <= 1.0 {
                        fill(x, y, &mut rgba);
                    }
                }
            }
        }
        PageImage {
            width: width as u32,
            height: height as u32,
            rgba,
        }
    }

    fn tiny_score() -> TranscribedScore {
        let note = |pitch, start, track| NoteEvent {
            pitch,
            start_time: start,
            end_time: start + 1.0,
            velocity: 100,
            track,
            instrument: None,
        };
        let meta = |measure, step, octave| SheetNoteMeta {
            page: 0,
            measure,
            staff: 1,
            step,
            alter: 0,
            octave,
            bottom_line_diatonic: 30, // treble: bottom line = E4
            position_q: 0.0,
            measure_len_q: 4.0,
            orphan_tie_stop: false,
        };
        TranscribedScore {
            notes: vec![note(60, 0.0, 0), note(64, 4.0, 0)],
            sheet: vec![meta(0, 0, 4), meta(1, 2, 4)],
            pages: vec![scoreline_pdf_input::PageTranscription {
                glyphs: Vec::new(),
                title: None,
                image: Some(tiny_page()),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: vec![
                    MeasureSpan {
                        measure: 0,
                        start_time: 0.0,
                        duration: 4.0,
                        length_q: 4.0,
                    },
                    MeasureSpan {
                        measure: 1,
                        start_time: 4.0,
                        duration: 4.0,
                        length_q: 4.0,
                    },
                ],
            }],
            measures: vec![
                MeasureSpan {
                    measure: 0,
                    start_time: 0.0,
                    duration: 4.0,
                    length_q: 4.0,
                },
                MeasureSpan {
                    measure: 1,
                    start_time: 4.0,
                    duration: 4.0,
                    length_q: 4.0,
                },
            ],
            staves_per_system: 1,
        }
    }

    fn aligned(score_start: f64, track: u16) -> AlignedNoteEvent {
        AlignedNoteEvent {
            pitch: if score_start < 2.0 { 60 } else { 64 },
            audio_start: score_start,
            audio_end: score_start + 1.0,
            score_start,
            score_end: score_start + 1.0,
            velocity: 100,
            track,
            confidence: 1.0,
        }
    }

    use scoreline_core::AlignedNoteEvent;
    use scoreline_pdf_input::PageImage;

    #[test]
    fn build_matches_highlights_by_score_identity() {
        let score = tiny_score();
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");
        assert_eq!(layer.strip().measures.len(), 2, "two boxes");
        assert_eq!(layer.highlighted_notes(), 2, "both aligned notes matched");
    }

    #[test]
    fn lights_use_audio_onsets_and_re_pin_a_stranded_one() {
        // A note lights when it sounds. The one exception is a
        // *stranded* onset — the medley's 2:43 head anchored at
        // (164.160, 24909.8), whose printed column lags the prior
        // knot's, so the scroll merge drops it as non-advancing and the
        // playhead has already passed. Lighting the raw 164.160 would
        // put the note behind the reader; its printed column's reading
        // instant keeps it in print order.
        //
        // Here the strip prints two heads — left (x≈105, score 0) and
        // right (x≈230, score 4). The timeline strands the left head:
        // its audio window lands at 9 s while the right head sounds at
        // 4 s.
        let score = tiny_score();
        let mut stranded = aligned(0.0, 0); // left head, pitch 60
        stranded.audio_start = 9.0;
        stranded.audio_end = 10.0;
        let on_time = aligned(4.0, 0); // right head, pitch 64, 4.0–5.0
        let timeline = AlignedTimeline::new(vec![stranded, on_time], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");
        assert_eq!(layer.highlighted_notes(), 2, "both heads light");

        let mut xs: Vec<(f32, f64)> = layer
            .highlights()
            .iter()
            .map(|h| (h.spot.x, h.audio_start))
            .collect();
        xs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let (left_x, left_start) = xs[0];
        let (right_x, right_start) = xs[1];
        assert!(left_x < right_x, "printed left-to-right");
        assert!(
            left_start <= right_start,
            "lights must stay in print order, got left {left_start:.3} right {right_start:.3}"
        );
        // The on-time head keeps its recording onset; the stranded one
        // is re-pinned to its column, not the raw 9 s.
        assert!(
            (right_start - 4.0).abs() < 1e-9,
            "on-time head lights at its onset: {right_start:.3}"
        );
        assert!(
            left_start < 3.0,
            "stranded onset is re-pinned to its column (~1.8 s), not the raw 9 s: {left_start:.3}"
        );
        // Each light comes on with the playhead on its own head —
        // either the raw onset was already there, or the column
        // reading instant put it there. The pacing pass may trail by a
        // fraction of a space during a burst; a few pixels is the
        // contract, not sub-pixel exactness.
        for h in layer.highlights() {
            let playhead = layer.playhead_x_at(h.audio_start) as f32;
            assert!(
                (h.spot.x - playhead).abs() < 8.0,
                "light comes on with the playhead on the head: spot {} vs playhead {playhead:.2}",
                h.spot.x
            );
        }
        // And a re-pinned light still covers the sounding instant: the
        // stranded left head's raw onset (9.0 s) must fall inside its
        // window — a head that goes dark before its own chord reads as
        // a skipped chord.
        let left = layer
            .highlights()
            .iter()
            .find(|h| h.audio_start < 3.0)
            .expect("the re-pinned left light");
        assert!(
            left.audio_end >= 10.0,
            "the stranded light covers the raw onset: {}",
            left.audio_end
        );
    }

    #[test]
    fn qa_flags_a_collapsed_beat_instead_of_adopting_it() {
        // The alignment collapsed two printed beats into one instant:
        // the far beat's proven head sits in the same measure box as
        // the lit cluster but beyond chord reach. That is the
        // collapsed-beat defect: flag the beat collapse and leave the
        // far head dark rather than lighting it with a sibling's
        // window (which would light the whole run at once).
        let pixels: Vec<(i32, i32)> = (0..10)
            .flat_map(|y| (0..12).map(move |x| (x, y)))
            .collect();
        let spot = |x: f32, y: f32| NoteSpot {
            x,
            y,
            half_w: 14.0,
            half_h: 10.5,
            pixels: pixels.clone(),
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let lit = spot(100.0, 100.0);
        let collapsed = spot(350.0, 92.0); // same box, beyond chord reach
        let other_measure = spot(900.0, 300.0); // a different box
        let mut highlights = vec![Highlight {
            audio_start: 10.0,
            audio_end: 12.0,
            spot: lit.clone(),
        }];
        let measures = vec![
            crate::strip::MeasureBox {
                measure: 0,
                x0: 0.0,
                x1: 500.0,
                score_start: 0.0,
                score_end: 4.0,
                band: 0,
            },
            crate::strip::MeasureBox {
                measure: 1,
                x0: 500.0,
                x1: 1000.0,
                score_start: 4.0,
                score_end: 8.0,
                band: 0,
            },
        ];
        let events = vec![
            (&lit, 10.0_f64, 12.0_f64, 20.0_f64, 60_u8, 0_u16),
            (&collapsed, 10.0, 12.0, 18.5, 64, 0),
            (&other_measure, 30.0, 32.0, 40.0, 67, 0),
        ];
        let report = crate::qa::verify_lighting(&events, &mut highlights, &measures, &[]);
        assert_eq!(report.repaired_notes, 0, "a distant beat is not a chord sibling");
        assert_eq!(report.collapsed_lights, 1, "the collapsed beat is flagged");
        assert!(
            report.dark_notes.iter().any(|d| d.pitch == 64),
            "the far collapsed head stays dark and reported: {:?}",
            report.dark_notes
        );
        assert_eq!(highlights.len(), 1, "no extra light invented at the wrong time");
    }

    #[test]
    fn dedup_keeps_a_seconds_two_heads() {
        // Two chord members a second apart share the chord's one
        // window and can even carry overlapping gathered ink — but
        // their centres are distinct printed heads. Merging by ink
        // overlap alone left the second head dark for the whole chord.
        let fused_pixels: Vec<(i32, i32)> = (0..12)
            .flat_map(|y| (0..16).map(move |x| (x, y)))
            .collect();
        let spot = |x: f32, y: f32, pixels: Vec<(i32, i32)>| NoteSpot {
            x,
            y,
            half_w: 14.0,
            half_h: 10.5,
            pixels,
            origin: NoteSpotOrigin::ChordInk,
            track: 0,
        };
        let highlight = |x: f32, y: f32, pixels: Vec<(i32, i32)>| Highlight {
            audio_start: 5.0,
            audio_end: 8.0,
            spot: spot(x, y, pixels),
        };
        // Identical (fused) pixel sets, centres a head apart: old
        // logic merged these; both must survive.
        let mut members = vec![
            highlight(100.0, 100.0, fused_pixels.clone()),
            highlight(110.0, 92.0, fused_pixels.clone()),
        ];
        deduplicate_highlights(&mut members);
        assert_eq!(members.len(), 2, "a second's two heads stay distinct");
        // A genuine duplicate — the same head re-adopted, centres
        // agreeing — still merges.
        let mut duplicate = vec![
            highlight(100.0, 100.0, fused_pixels.clone()),
            highlight(101.0, 101.0, fused_pixels),
        ];
        deduplicate_highlights(&mut duplicate);
        assert_eq!(duplicate.len(), 1, "one head, one light");
    }

    #[test]
    fn qa_adopts_a_dark_chord_member() {
        // A chord member whose own light was lost (mate-riding snap,
        // wide gather, dedup) but whose sibling lights: the audit
        // adopts it with the chord's shared window — the chord sounds
        // as one — and reports the counts.
        let pixels: Vec<(i32, i32)> = (0..10)
            .flat_map(|y| (0..12).map(move |x| (x, y)))
            .collect();
        let spot = |x: f32, y: f32| NoteSpot {
            x,
            y,
            half_w: 14.0,
            half_h: 10.5,
            pixels: pixels.clone(),
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let treble = spot(100.0, 100.0);
        let second = spot(110.0, 92.0); // a head-width beside its mate
        let lit = Highlight {
            audio_start: 10.0,
            audio_end: 12.0,
            spot: treble.clone(),
        };
        let mut highlights = vec![lit];
        // (spot, audio_start, audio_end, score_start, pitch, track)
        let events = vec![
            (&treble, 10.0_f64, 12.0_f64, 20.0_f64, 60_u8, 0_u16),
            (&second, 10.0, 12.0, 20.0, 64, 0),
        ];
        let report = crate::qa::verify_lighting(&events, &mut highlights, &[], &[]);
        assert_eq!(report.proven_notes, 2);
        assert_eq!(report.lit_notes, 1);
        assert_eq!(report.repaired_notes, 1, "the sibling adopted it");
        assert!(report.dark_notes.is_empty(), "nothing left dark");
        assert_eq!(highlights.len(), 2, "the repair is a real highlight");
        let repaired = &highlights[1];
        assert_eq!(repaired.audio_start, 10.0, "rides the chord's window");
        assert_eq!(repaired.spot.x, 110.0, "on the dark member's own head");
        assert!((report.coverage - 0.5).abs() < 1e-9);
    }

    #[test]
    fn qa_reports_a_dark_note_with_no_sibling() {
        // A proven-ink note whose column nobody lit and no sibling
        // vouches for: reported, not repaired — the build's honest
        // defect list.
        let pixels: Vec<(i32, i32)> = (0..10)
            .flat_map(|y| (0..12).map(move |x| (x, y)))
            .collect();
        let spot = |x: f32, y: f32| NoteSpot {
            x,
            y,
            half_w: 14.0,
            half_h: 10.5,
            pixels: pixels.clone(),
            origin: NoteSpotOrigin::SnappedInk,
            track: 1,
        };
        let lit = spot(100.0, 100.0);
        let far = spot(400.0, 300.0); // another measure entirely
        let mut highlights = vec![Highlight {
            audio_start: 10.0,
            audio_end: 12.0,
            spot: lit.clone(),
        }];
        let events = vec![
            (&lit, 10.0_f64, 12.0_f64, 20.0_f64, 60_u8, 0_u16),
            (&far, 30.0, 32.0, 40.0, 64, 1),
        ];
        let report = crate::qa::verify_lighting(&events, &mut highlights, &[], &[]);
        assert_eq!(report.proven_notes, 2);
        assert_eq!(report.lit_notes, 1);
        assert_eq!(report.repaired_notes, 0);
        assert_eq!(report.dark_notes.len(), 1);
        let dark = &report.dark_notes[0];
        assert_eq!(dark.pitch, 64);
        assert_eq!(dark.audio_time, 30.0);
        assert!(!dark.repaired);
        assert_eq!(highlights.len(), 1, "nothing was adopted");
    }

    #[test]
    fn a_chord_adopts_its_untranscribed_second() {
        // The medley's final chord: the transcriber dropped the
        // tucked-in member of a printed second-cluster, and the strip
        // detected the orphan ring no score note claims. The chord
        // sounds as one, so the orphan rides the chord's window with
        // its exact ink; a head outside any chord's cluster stays
        // dark.
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Hollow,
            matched,
        };
        let spot = |x: f32, y: f32| NoteSpot {
            x,
            y,
            half_w: 14.0,
            half_h: 10.5,
            pixels: vec![(5, 5), (6, 5)],
            origin: NoteSpotOrigin::HeadInk,
            track: 1,
        };
        let highlight = |x: f32, y: f32, start: f64| Highlight {
            audio_start: start,
            audio_end: start + 3.0,
            spot: spot(x, y),
        };
        let mut highlights = vec![
            highlight(100.0, 100.0, 10.0), // chord member
            highlight(100.0, 121.0, 10.0), // chord member a step up
            highlight(300.0, 100.0, 5.0),  // an earlier note elsewhere
        ];
        let mut heads = vec![
            head(100.0, 100.0, true),  // claimed by the first member
            head(119.0, 110.5, false), // the untranscribed second, tucked right
            head(150.0, 400.0, false), // far from every chord — noise
        ];
        let mut max_window = 3.0;
        SheetLayer::adopt_orphan_heads(&mut highlights, &mut heads, &mut max_window);
        assert_eq!(highlights.len(), 4, "one orphan adopted: {highlights:?}");
        let adopted = &highlights[3];
        assert_eq!(adopted.audio_start, 10.0, "rides the chord's window");
        assert_eq!(adopted.audio_end, 13.0);
        assert_eq!(adopted.spot.x, 119.0, "sits on the orphan head");
        assert_eq!(
            adopted.spot.pixels.len(),
            5,
            "recolors the head's exact ink"
        );
        assert!((max_window - 3.0).abs() < 1e-9, "window unchanged");
    }

    #[test]
    fn a_lone_untranscribed_head_still_lights() {
        // The OMR dropped a single note — not a chord's tucked-in
        // member, but a whole onset the sheet prints with no score
        // row (m4's B3). The ghost pass gives it a window from the
        // scroll map itself: the playhead reaches its printed column
        // at `t_at`, and the run of ink to the measure's end bounds
        // its release.
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched,
        };
        let claimed = NoteSpot {
            x: 100.0,
            y: 50.0,
            half_w: 16.0,
            half_h: 12.0,
            pixels: vec![(5, 5), (6, 5)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let highlights = vec![Highlight {
            audio_start: 0.0,
            audio_end: 1.0,
            spot: claimed.clone(),
        }];
        // Identity score→audio map (score_hop 1.0 s): a measure spanning
        // score 0..4 maps linearly onto audio 0..4, so every t_at below
        // is exact.
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![])
                .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let boxed = crate::strip::MeasureBox {
            measure: 0,
            x0: 0.0,
            x1: 400.0,
            score_start: 0.0,
            score_end: 4.0,
            band: 0,
        };
        let strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 60,
            measures: vec![boxed],
            measure_runs: vec![crate::strip::MeasureRun {
                measure: 0,
                system: 0,
                x0: 0.0,
                x1: 400.0,
            }],
            notes: vec![Some(claimed)],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 1,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 1,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: vec![
                head(100.0, 50.0, true),  // claimed by the score note
                head(250.0, 50.0, false), // the untranscribed ghost
            ],
            staff_rows: vec![vec![
                40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0,
            ]],
            note_space: vec![Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let scroll = ScrollMap::build_with_anchors(&strip.measures, &timeline, &[]);
        let mut highlights = highlights;
        let mut max_window = 1.0; // the claimed note's own span
        SheetLayer::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &[],
            &scroll,
            &[],
            &mut max_window,
        );
        assert_eq!(highlights.len(), 2, "ghost adopted: {highlights:?}");
        let ghost = &highlights[1];
        assert_eq!(ghost.spot.x, 250.0, "sits on the ghost head");
        assert_eq!(ghost.spot.pixels.len(), 5, "recolors the head's exact ink");
        // Ghost at x 250/400 of the 4-second measure, releasing at the
        // measure's end (no next head to the right).
        assert!(
            (ghost.audio_start - 2.5).abs() < 1e-6,
            "start via scroll: {}",
            ghost.audio_start
        );
        assert!(
            (ghost.audio_end - 4.0).abs() < 1e-6,
            "release via scroll: {}",
            ghost.audio_end
        );
        assert!(
            (max_window - 1.5).abs() < 1e-9,
            "max window grows to the ghost's span"
        );
    }

    #[test]
    fn a_skipped_measures_ghosts_stay_dark() {
        // The medley's 1:58 second ending: its one transcribed head is
        // matched to the next measure's chord attack and dropped by the
        // cluster choice, so no light survives in the box. The claimed
        // ink is not proof the measure was played; adopting its ghosts
        // would flash notes nobody played and anchor the scroll across
        // the cut measure.
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched,
        };
        let claimed = NoteSpot {
            x: 100.0,
            y: 50.0,
            half_w: 16.0,
            half_h: 12.0,
            pixels: vec![(5, 5), (6, 5)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![])
                .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 60,
            measures: vec![crate::strip::MeasureBox {
                measure: 0,
                x0: 0.0,
                x1: 400.0,
                score_start: 0.0,
                score_end: 4.0,
                band: 0,
            }],
            measure_runs: vec![crate::strip::MeasureRun {
                measure: 0,
                system: 0,
                x0: 0.0,
                x1: 400.0,
            }],
            // The claimed head exists in the strip, but its light was
            // dropped as a duplicate of the next measure's chord.
            notes: vec![Some(claimed)],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 1,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 2,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: vec![
                head(100.0, 50.0, true),
                head(250.0, 50.0, false), // unplayed ghost
            ],
            staff_rows: vec![vec![
                40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0,
            ]],
            note_space: vec![Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let scroll = ScrollMap::build_with_anchors(&strip.measures, &timeline, &[]);
        let mut highlights: Vec<Highlight> = Vec::new();
        let mut max_window = 0.0;
        // Only the box's edges are attacked (they belong to the
        // neighbouring measures); nothing independent sounds inside.
        SheetLayer::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &[],
            &scroll,
            &[-1.0, 5.0],
            &mut max_window,
        );
        assert!(
            highlights.is_empty(),
            "a skipped measure's ghosts stay dark: {highlights:?}"
        );
    }

    #[test]
    fn an_all_ghost_measure_still_lights_on_its_own_attack() {
        // The 2:33 measure: the OMR dropped every note, but the strip
        // still sees the printed heads and the recording strikes them.
        // No surviving light proves playback, but an independent
        // attack inside the box does, so the ghosts must light.
        let head = |cx: f32, cy: f32| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched: false,
        };
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![])
                .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 60,
            measures: vec![crate::strip::MeasureBox {
                measure: 0,
                x0: 0.0,
                x1: 400.0,
                score_start: 0.0,
                score_end: 4.0,
                band: 0,
            }],
            measure_runs: vec![crate::strip::MeasureRun {
                measure: 0,
                system: 0,
                x0: 0.0,
                x1: 400.0,
            }],
            notes: vec![None],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 0,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 1,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: vec![head(250.0, 50.0)],
            staff_rows: vec![vec![
                40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0,
            ]],
            note_space: vec![Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let scroll = ScrollMap::build_with_anchors(&strip.measures, &timeline, &[]);
        let mut highlights: Vec<Highlight> = Vec::new();
        let mut max_window = 0.0;
        SheetLayer::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &[],
            &scroll,
            &[0.0, 2.0, 4.0],
            &mut max_window,
        );
        assert_eq!(highlights.len(), 1, "ghost adopted: {highlights:?}");
        assert!(
            (highlights[0].audio_start - 2.0).abs() < 1e-6,
            "lights on its own attack: {}",
            highlights[0].audio_start
        );
    }

    #[test]
    fn a_ghost_lights_on_the_audio_attack_not_the_scroll_interpolation() {
        // The medley's 2:27 beamed head interpolates to ~147.8 s on the
        // scroll clock but the recording strikes it at 147.35 s. A head
        // with no score row has no aligned onset; the attack list is the
        // only truth, and the nearest unclaimed attack inside its
        // neighbours' span is the note's.
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched,
        };
        let claimed = NoteSpot {
            x: 100.0,
            y: 50.0,
            half_w: 16.0,
            half_h: 12.0,
            pixels: vec![(5, 5), (6, 5)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![])
                .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 60,
            measures: vec![crate::strip::MeasureBox {
                measure: 0,
                x0: 0.0,
                x1: 400.0,
                score_start: 0.0,
                score_end: 4.0,
                band: 0,
            }],
            measure_runs: vec![crate::strip::MeasureRun {
                measure: 0,
                system: 0,
                x0: 0.0,
                x1: 400.0,
            }],
            notes: vec![Some(claimed.clone())],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 1,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 1,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: vec![head(100.0, 50.0, true), head(250.0, 50.0, false)],
            staff_rows: vec![vec![
                40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0,
            ]],
            note_space: vec![Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let scroll = ScrollMap::build_with_anchors(&strip.measures, &timeline, &[]);
        let mut highlights = vec![Highlight {
            audio_start: 0.0,
            audio_end: 1.0,
            spot: claimed,
        }];
        let mut max_window = 1.0;
        // The scroll clock would put the ghost at 2.5 s; the recording's
        // attack is 2.0 s.
        SheetLayer::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &[],
            &scroll,
            &[0.0, 2.0, 4.0],
            &mut max_window,
        );
        assert_eq!(highlights.len(), 2, "ghost adopted: {highlights:?}");
        let ghost = &highlights[1];
        assert!(
            (ghost.audio_start - 2.0).abs() < 1e-6,
            "ghost lights on the attack, not the scroll clock: {}",
            ghost.audio_start
        );
        assert!(
            (ghost.audio_end - 4.0).abs() < 1e-6,
            "release at the measure end: {}",
            ghost.audio_end
        );
    }

    #[test]
    fn consecutive_ghost_heads_stay_in_print_order_between_lit_neighbours() {
        // A dropped beamed run: three printed heads lie between the
        // previous chord and the next transcribed note, but the attack
        // list carries only one strike in that span. The first ghost
        // claims it; the remaining heads must read in print order after
        // it, not fall back to earlier scroll times behind the playhead
        // (the 194.93 s "playhead passed two dark notes" defect).
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched,
        };
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![])
                .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 60,
            measures: vec![crate::strip::MeasureBox {
                measure: 0,
                x0: 0.0,
                x1: 400.0,
                score_start: 0.0,
                score_end: 4.0,
                band: 0,
            }],
            measure_runs: vec![crate::strip::MeasureRun {
                measure: 0,
                system: 0,
                x0: 0.0,
                x1: 400.0,
            }],
            notes: vec![None],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 2,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 3,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: vec![
                head(50.0, 50.0, true),
                head(150.0, 50.0, false),
                head(180.0, 50.0, false),
                head(210.0, 50.0, false),
                head(350.0, 50.0, true),
            ],
            staff_rows: vec![vec![
                40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0,
            ]],
            note_space: vec![Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let scroll = ScrollMap::build_with_anchors(&strip.measures, &timeline, &[]);
        let spot = |x: f32| NoteSpot {
            x,
            y: 50.0,
            half_w: 8.0,
            half_h: 6.0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let mut highlights = vec![
            Highlight {
                audio_start: 0.0,
                audio_end: 0.5,
                spot: spot(50.0),
            },
            Highlight {
                audio_start: 3.0,
                audio_end: 3.5,
                spot: spot(350.0),
            },
        ];
        let mut max_window = 0.5;
        SheetLayer::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &[],
            &scroll,
            &[0.0, 2.2, 3.0],
            &mut max_window,
        );
        let mut ghosts: Vec<&Highlight> = highlights
            .iter()
            .filter(|h| (150.0..=210.0).contains(&h.spot.x))
            .collect();
        ghosts.sort_by(|a, b| a.spot.x.total_cmp(&b.spot.x));
        assert_eq!(ghosts.len(), 3, "all three ghosts light: {highlights:?}");
        assert!(
            (ghosts[0].audio_start - 2.2).abs() < 1e-6,
            "first ghost claims the one attack: {}",
            ghosts[0].audio_start
        );
        for pair in ghosts.windows(2) {
            assert!(
                pair[1].audio_start > pair[0].audio_start,
                "ghost lights advance in print order: {:?}",
                ghosts.iter().map(|h| (h.spot.x, h.audio_start)).collect::<Vec<_>>()
            );
        }
        assert!(
            ghosts[2].audio_start < 3.0,
            "the run still finishes before the next transcribed note"
        );
    }

    #[test]
    fn a_ghost_on_a_transcribed_chord_shares_its_window() {
        // The medley's 2:27 beamed note is a chord member the OMR
        // dropped but the head detector found. Its column also holds a
        // transcribed note, so its onset is the chord's — even though
        // that attack is already "claimed". Searching only unclaimed
        // attacks sent it to a different note half a second earlier
        // and lit it 130 px behind the playhead.
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched,
        };
        let claimed = NoteSpot {
            x: 100.0,
            y: 50.0,
            half_w: 16.0,
            half_h: 12.0,
            pixels: vec![(5, 5), (6, 5)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![])
                .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 60,
            measures: vec![crate::strip::MeasureBox {
                measure: 0,
                x0: 0.0,
                x1: 400.0,
                score_start: 0.0,
                score_end: 4.0,
                band: 0,
            }],
            measure_runs: vec![crate::strip::MeasureRun {
                measure: 0,
                system: 0,
                x0: 0.0,
                x1: 400.0,
            }],
            notes: vec![Some(claimed.clone())],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 1,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 1,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: vec![
                head(100.0, 50.0, true),
                head(100.0, 120.0, false), // same column, other member
            ],
            staff_rows: vec![vec![
                40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0,
            ]],
            note_space: vec![Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let scroll = ScrollMap::build_with_anchors(&strip.measures, &timeline, &[]);
        let mut highlights = vec![Highlight {
            audio_start: 2.0,
            audio_end: 3.0,
            spot: claimed,
        }];
        let mut max_window = 1.0;
        SheetLayer::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &[],
            &scroll,
            &[0.0, 1.0, 2.0, 4.0],
            &mut max_window,
        );
        assert_eq!(highlights.len(), 2, "ghost adopted: {highlights:?}");
        let ghost = &highlights[1];
        assert!(
            (ghost.audio_start - 2.0).abs() < 1e-6,
            "ghost shares the chord onset: {}",
            ghost.audio_start
        );
        assert!(
            (ghost.audio_end - 3.0).abs() < 1e-6,
            "ghost shares the chord release: {}",
            ghost.audio_end
        );
    }

    #[test]
    fn a_tied_notes_continuation_head_is_not_relit_at_the_later_column() {
        // Report at 151.69 s: G5 is tied from one bar into the next,
        // where C5 re-strikes at the barline. The tie's stop head
        // prints right beside C5 but is the same held G5 — it must
        // stay dark instead of lighting as a fresh chord ghost when
        // the playhead reaches the end of the tie.
        let pixels: Vec<(i32, i32)> = (0..4)
            .flat_map(|y| (0..6).map(move |x| (x, y)))
            .collect();
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: pixels.clone(),
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched,
        };
        let spot = |x: f32, y: f32| NoteSpot {
            x,
            y,
            half_w: 14.0,
            half_h: 10.5,
            pixels: pixels.clone(),
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![])
                .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let measures = vec![crate::strip::MeasureBox {
            measure: 0,
            x0: 0.0,
            x1: 400.0,
            score_start: 0.0,
            score_end: 4.0,
            band: 0,
        }];
        let scroll = ScrollMap::build_with_anchors(&measures, &timeline, &[]);
        let mut heads = vec![
            head(100.0, 50.0, true),  // G5 onset, claimed by the score
            head(250.0, 148.0, true), // C5 re-strike at the next bar
            head(250.0, 50.0, false), // the tied G5 continuation head
        ];
        let mut highlights = vec![
            Highlight {
                audio_start: 0.0,
                audio_end: 4.0,
                spot: spot(100.0, 50.0),
            },
            Highlight {
                audio_start: 2.5,
                audio_end: 3.5,
                spot: spot(250.0, 148.0),
            },
        ];
        SheetLayer::claim_tie_continuation_heads(&mut heads, &highlights, &scroll);
        assert!(heads[2].matched, "tie continuation claimed by the held note");
        assert!(heads[1].matched, "chord head keeps its claim");

        let mut strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 200,
            measures,
            measure_runs: Vec::new(),
            notes: Vec::new(),
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 2,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 1,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads,
            staff_rows: vec![vec![
                40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 140.0, 150.0, 160.0, 170.0,
            ]],
            note_space: vec![Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let mut max_window = 4.0;
        SheetLayer::adopt_orphan_heads(&mut highlights, &mut strip.heads, &mut max_window);
        SheetLayer::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &[],
            &scroll,
            &[0.0, 2.5, 4.0],
            &mut max_window,
        );
        assert_eq!(
            highlights.len(),
            2,
            "no late tie-continuation light: {highlights:?}"
        );
        assert!(
            !highlights
                .iter()
                .any(|h| h.spot.x == 250.0 && h.spot.y == 50.0),
            "the tie's stop head stays dark: {highlights:?}"
        );
    }

    #[test]
    fn one_printed_head_lights_once() {
        // The 108.6 s duplicate: an OMR duplicate note snapped to a
        // head that was already lit, 0.9 s later. Recoloring the same
        // ink twice is invisible, but the second window anchored the
        // scroll to the same column at a different instant. Keep one
        // window, spanning both (a tie stays lit).
        let spot = NoteSpot {
            x: 100.0,
            y: 50.0,
            half_w: 8.0,
            half_h: 6.0,
            pixels: vec![(1, 1), (2, 1), (1, 2)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let mut highlights = vec![
            Highlight {
                audio_start: 1.0,
                audio_end: 1.5,
                spot: spot.clone(),
            },
            Highlight {
                audio_start: 1.8,
                audio_end: 2.5,
                spot,
            },
        ];
        deduplicate_highlights(&mut highlights);
        assert_eq!(highlights.len(), 1, "one head, one light: {highlights:?}");
        assert!((highlights[0].audio_start - 1.0).abs() < 1e-9);
        assert!((highlights[0].audio_end - 2.5).abs() < 1e-9);
    }

    #[test]
    fn a_ghost_in_an_unplayed_printed_measure_stays_dark() {
        // The medley's 1:56 gap: a whole printed measure the
        // performance skips. Its box has heads but no claimed ink, so
        // there is nothing proving the measure was played. Lighting
        // those heads would paint notes nobody played.
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched,
        };
        let claimed = NoteSpot {
            x: 100.0,
            y: 50.0,
            half_w: 16.0,
            half_h: 12.0,
            pixels: vec![(5, 5), (6, 5)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let boxed = |measure, x0, score_start| crate::strip::MeasureBox {
            measure,
            x0,
            x1: x0 + 200.0,
            score_start,
            score_end: score_start + 2.0,
            band: 0,
        };
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![])
                .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 60,
            measures: vec![boxed(0, 0.0, 0.0), boxed(1, 200.0, 2.0)],
            measure_runs: vec![
                crate::strip::MeasureRun {
                    measure: 0,
                    system: 0,
                    x0: 0.0,
                    x1: 200.0,
                },
                crate::strip::MeasureRun {
                    measure: 1,
                    system: 0,
                    x0: 200.0,
                    x1: 400.0,
                },
            ],
            notes: vec![Some(claimed.clone())],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 1,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 1,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: vec![
                head(100.0, 50.0, true),  // claimed: measure 0 was played
                head(300.0, 50.0, false), // in measure 1, which was skipped
            ],
            staff_rows: vec![vec![
                40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0,
            ]],
            note_space: vec![Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let scroll = ScrollMap::build_with_anchors(&strip.measures, &timeline, &[]);
        let mut highlights = vec![Highlight {
            audio_start: 0.0,
            audio_end: 1.0,
            spot: claimed,
        }];
        let mut max_window = 1.0;
        SheetLayer::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &[],
            &scroll,
            &[0.0, 1.0],
            &mut max_window,
        );
        assert_eq!(
            highlights.len(),
            1,
            "a ghost in a skipped measure stays dark: {highlights:?}"
        );
    }

    #[test]
    fn zero_length_window_still_lights_up() {
        // The alignment can hand back audio_end == audio_start for very
        // short notes. The note must still flash: the layer floors the
        // window at two 30fps frames so a rendered frame time inside it
        // exists.
        let score = tiny_score();
        let mut event = aligned(0.0, 0);
        event.audio_end = event.audio_start; // degenerate window
        let timeline = AlignedTimeline::new(vec![event], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");

        let (w, h) = (120_u32, 90_u32);
        let mut frame = vec![0_u8; (w * h * 4) as usize];
        let config = RenderConfig::default();
        // One 30fps frame past the note's start — with the floor the
        // window covers it; without, `now >= audio_end` skips the note.
        layer.draw(
            &mut frame,
            (w, h),
            Rect::new(0.0, 0.0, 1.0, 0.5),
            1.0 / 30.0,
            &config,
        );
        let any_accent = frame[..45 * w as usize * 4]
            .chunks(4)
            .any(|px| px[0] < 120 && px[1] > 150 && px[2] > 100);
        assert!(
            any_accent,
            "zero-length window must still highlight at its start"
        );
    }

    #[test]
    fn draw_recolors_sounding_ink_and_leaves_paper() {
        let score = tiny_score();
        let timeline = AlignedTimeline::new(vec![aligned(0.0, 0)], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");

        let (w, h) = (120_u32, 90_u32);
        let mut frame = vec![0_u8; (w * h * 4) as usize]; // black canvas
        let config = RenderConfig::default();
        layer.draw(
            &mut frame,
            (w, h),
            Rect::new(0.0, 0.0, 1.0, 0.5),
            0.5,
            &config,
        );

        // The band is 45 rows tall. Somewhere in it the note's ink is
        // now mint (track 0 #41D1A7): green high, red modest — a hue
        // neither the paper (255,255,255) nor the raw ink (20,20,20)
        // can produce.
        let any_accent = frame[..45 * w as usize * 4]
            .chunks(4)
            .any(|px| px[0] < 120 && px[1] > 150 && px[2] > 100);
        assert!(any_accent, "sounding note's ink must show the track color");

        // Below the band the video shows through untouched.
        assert!(
            frame[70 * w as usize * 4..]
                .chunks(4)
                .all(|px| px[..3] == [0, 0, 0]),
            "rows below the band stay video"
        );
    }

    #[test]
    fn light_up_effects_tint_heads_and_add_warm_glow() {
        let score = tiny_score();
        let timeline = AlignedTimeline::new(vec![aligned(0.0, 0)], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");
        let (w, h) = (120_u32, 90_u32);
        let band = Rect::new(0.0, 0.0, 1.0, 0.5);
        let draw_with = |effect: HighlightEffect, now: f64| {
            let config = RenderConfig {
                opacity: 1.0,
                theme: scoreline_core::Theme {
                    highlight_effect: effect,
                    edge_fade: 0.0,
                    ..scoreline_core::Theme::default()
                },
                ..RenderConfig::default()
            };
            let mut frame = vec![0_u8; (w * h * 4) as usize];
            layer.draw(&mut frame, (w, h), band, now, &config);
            frame
        };

        let glow = draw_with(HighlightEffect::Glow, 0.5);
        // Default glow keeps the mint track color (red modest, green high).
        assert!(glow[..45 * w as usize * 4]
            .chunks(4)
            .any(|px| px[0] < 120 && px[1] > 150 && px[2] > 100));

        let fire = draw_with(HighlightEffect::Fire, 0.5);
        assert!(
            fire[..45 * w as usize * 4]
                .chunks(4)
                .any(|px| px[0] > 140 && i32::from(px[0]) > i32::from(px[2]) + 40 && px[1] < px[0]),
            "fire head renders warm orange/gold"
        );
        assert_ne!(fire, glow, "fire replaces the mint highlight");
        // The warm halo tints paper around the head: some band pixel that
        // was pure white under glow is no longer white under fire.
        let band_len = 45 * w as usize * 4;
        let tinted_paper = (0..band_len / 4).any(|i| {
            let o = i * 4;
            glow[o..o + 3] == [255, 255, 255] && fire[o..o + 3] != [255, 255, 255]
        });
        assert!(tinted_paper, "fire paints a halo on the paper around the head");

        let sparkle = draw_with(HighlightEffect::Sparkle, 0.5);
        let rainbow = draw_with(HighlightEffect::Rainbow, 0.5);
        assert_ne!(sparkle, glow, "sparkle changes the head treatment");
        assert_ne!(rainbow, glow, "rainbow changes the head treatment");
        assert_eq!(fire, draw_with(HighlightEffect::Fire, 0.5), "deterministic");
        assert_ne!(
            fire,
            draw_with(HighlightEffect::Fire, 0.62),
            "fire flickers with time"
        );
        assert_ne!(
            rainbow,
            draw_with(HighlightEffect::Rainbow, 0.9),
            "rainbow sweeps with time"
        );
    }

    #[test]
    fn draw_obeys_the_show_line_toggle() {
        let score = tiny_score();
        let timeline = AlignedTimeline::new(vec![aligned(100.0, 0)], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");
        let (w, h) = (120_u32, 90_u32);
        let band = Rect::new(0.0, 0.0, 1.0, 0.5);
        let mut shown = vec![0_u8; (w * h * 4) as usize];
        let mut hidden = vec![0_u8; (w * h * 4) as usize];
        let base = RenderConfig {
            opacity: 1.0,
            theme: scoreline_core::Theme {
                edge_fade: 0.0,
                ..scoreline_core::Theme::default()
            },
            ..RenderConfig::default()
        };
        layer.draw(&mut shown, (w, h), band, 0.0, &base);
        let no_line = RenderConfig {
            theme: scoreline_core::Theme {
                show_line: false,
                ..base.theme.clone()
            },
            ..base
        };
        layer.draw(&mut hidden, (w, h), band, 0.0, &no_line);

        // Playhead sits at 1/3 of the band's width (col 40) over paper;
        // when hidden that column is plain paper.
        let row = 44usize; // near the band bottom, on white paper
        let idx = (row * w as usize + 40) * 4;
        assert!(
            shown[idx] < 235,
            "playhead darkens its column: {:?}",
            &shown[idx..idx + 3]
        );
        assert_eq!(
            &hidden[idx..idx + 3],
            &[255, 255, 255],
            "no playhead with show_line=false"
        );
    }

    #[test]
    fn draw_scrolls_with_time_and_keeps_the_video_below() {
        let score = tiny_score();
        let timeline = AlignedTimeline::new(vec![aligned(100.0, 0)], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");
        let (w, h) = (60_u32, 30_u32);
        let mut frame = vec![7_u8; (w * h * 4) as usize];
        let config = RenderConfig {
            opacity: 1.0,
            theme: scoreline_core::Theme {
                edge_fade: 0.0,
                ..scoreline_core::Theme::default()
            },
            ..RenderConfig::default()
        };
        layer.draw(
            &mut frame,
            (w, h),
            Rect::new(0.0, 0.0, 1.0, 0.5),
            0.0,
            &config,
        );

        // Band rows show paper (bright); rows below stay video (7).
        let band_pixels = &frame[..15 * w as usize * 4];
        let paper = band_pixels
            .chunks(4)
            .filter(|px| px[0] > 200 && px[1] > 200 && px[2] > 200)
            .count();
        assert!(paper > w as usize * 5, "band is mostly paper: {paper}");
        assert!(
            frame[20 * w as usize * 4..]
                .chunks(4)
                .all(|px| px[0] == 7 && px[1] == 7 && px[2] == 7),
            "below the band, the video is untouched"
        );
    }

    #[test]
    fn a_flag_shaped_head_stays_dark_as_a_ghost() {
        // The report's 120.04 s defect: an eighth-note flag's crown
        // passed head detection; the uniform-measure warp squeezed its
        // window into a notehead-sized box, and ghost adoption lit the
        // flag on an unclaimed attack. The sparse window gate keeps it
        // dark while a solid ghost head still lights.
        let flag_pixels: Vec<(i32, i32)> = {
            let rows = [
                "###########...........",
                "############..........",
                "#############.........",
                ".#############........",
                ".#...#########........",
                ".#......#######.......",
                ".#........######......",
                ".#.........#####......",
                ".#..........#####.....",
                ".#...........####.....",
                ".#............####....",
                ".#.............###....",
                ".#.............####...",
                ".#..............###...",
                ".#...............##...",
                ".#...............###..",
                ".#.................#..",
                ".#.................#..",
                ".#.................##.",
                ".#.................##.",
                ".#.................##.",
                ".#..................##",
                ".#..................##",
            ];
            let mut pixels = Vec::new();
            for (y, row) in rows.iter().enumerate() {
                for (x, cell) in row.chars().enumerate() {
                    if cell == '#' {
                        pixels.push((x as i32, y as i32));
                    }
                }
            }
            pixels
        };
        let solid_pixels: Vec<(i32, i32)> = (0..10)
            .flat_map(|y| (0..12).map(move |x| (x, y)))
            .collect();
        let head = |pixels: Vec<(i32, i32)>, cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels,
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched,
        };
        let timeline =
            AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![])
                .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 60,
            measures: vec![crate::strip::MeasureBox {
                measure: 0,
                x0: 0.0,
                x1: 400.0,
                score_start: 0.0,
                score_end: 4.0,
                band: 0,
            }],
            measure_runs: vec![crate::strip::MeasureRun {
                measure: 0,
                system: 0,
                x0: 0.0,
                x1: 400.0,
            }],
            notes: vec![None],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 0,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 1,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: vec![
                head(solid_pixels, 150.0, 50.0, false),
                head(flag_pixels, 250.0, 50.0, false),
            ],
            staff_rows: vec![vec![
                40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0,
            ]],
            note_space: vec![Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let scroll = ScrollMap::build_with_anchors(&strip.measures, &timeline, &[]);
        let mut highlights: Vec<Highlight> = Vec::new();
        let mut max_window = 0.0;
        SheetLayer::adopt_untimed_ghost_heads(
            &mut highlights,
            &strip,
            &[],
            &scroll,
            &[0.0, 2.0, 4.0],
            &mut max_window,
        );
        assert_eq!(highlights.len(), 1, "only the solid head lights: {highlights:?}");
        assert_eq!(highlights[0].spot.x, 150.0, "the flag stays dark");
    }
}
