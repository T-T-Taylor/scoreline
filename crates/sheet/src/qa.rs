//! Build-time self-check: does every proven-ink note actually light at
//! its onset?
//!
//! The pipeline has many ways to lose one chord member's light — a
//! snap that rode its mate, a completion whose ink gathered wide, a
//! dedup that merged two distinct printed heads. Each is invisible in
//! the aggregate counts and maddening in the player: "half a chord
//! lights". Rather than waiting for the user to flag every dark head,
//! the layer verifies its own output the way a listener would — every
//! note that carries proven ink must have a light covering its onset —
//! repairs what a lit sibling can vouch for (the chord sounds as one,
//! so its members share one window), and reports the rest so a build
//! that cannot light its music says so instead of shipping silently.

use serde::{Deserialize, Serialize};

use crate::layer::Highlight;
use crate::strip::NoteSpot;

/// One proven-ink note that never lights at its onset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaDarkNote {
    pub pitch: u8,
    pub track: u16,
    /// The note's score position (quarter lines).
    pub score_time: f64,
    /// Where the note's light should have been.
    pub audio_time: f64,
    /// Notehead center on the strip.
    pub x: f32,
    pub y: f32,
    /// Which mint produced the note's ink (`HeadInk`, `ChordInk`, …).
    pub origin: String,
    /// Whether a lit sibling adopted this note (its window, its
    /// attack), so the head does light despite sitting here.
    pub repaired: bool,
}

/// The build's lighting audit, serialized into the preview bundle so a
/// build that cannot light its notes is visible without any user
/// report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QaReport {
    /// Notes carrying proven notehead ink (the ones that must light).
    pub proven_notes: usize,
    /// Of those, how many light at their own onset.
    pub lit_notes: usize,
    /// Dark notes a lit sibling adopted — lit after all, by the
    /// chord's shared window.
    pub repaired_notes: usize,
    /// Still-dark notes, capped (earliest first) — the build's honest
    /// defect list.
    pub dark_notes: Vec<QaDarkNote>,
    /// Groups of lights that fire together on distinct printed columns
    /// of the same measure (beyond chord-column reach). This is the
    /// collapsed-beat defect: sequential printed notes lit as one
    /// chord instead of sounding one at a time.
    #[serde(default)]
    pub collapsed_lights: usize,
    /// Capped samples for [`Self::collapsed_lights`], earliest first.
    #[serde(default)]
    pub collapsed_samples: Vec<QaCollapsedLight>,
    /// `lit / proven`, 1.0 = every proven head lights.
    pub coverage: f64,
    /// Bands whose left crop edge sliced through printed ink — a
    /// chopped notehead prints as a stem with a sliver, the "a note has
    /// been cut off" defect, even when its light is repaired.
    pub sliced_bands: Vec<QaSlicedBand>,
    /// Recording strikes no light comes on for (isolated attacks
    /// only), capped — the audible "it didn't light when I played it"
    /// defect list.
    pub unlit_attacks: Vec<QaUnlitAttack>,
    /// Aligned notes with NO proven ink at all — the QA's coverage
    /// audits proven-ink notes, so a note whose spot never found its
    /// notehead escapes the audit silently. These are counted (and
    /// sampled, earliest first, capped) so a build that cannot even
    /// find its notes' ink says so.
    pub inkless_notes: usize,
    pub inkless_samples: Vec<QaDarkNote>,
    /// Recording stretches the audio demonstrably plays (a run of
    /// strikes) while no light is on and none comes on near them —
    /// the transcription lacks the material, so the sheet has a hole
    /// where the recording performs. The "the sheet jumps past what I
    /// hear" class; consecutive strikes merge into one stretch,
    /// capped, earliest first.
    pub unaccompanied_audio: Vec<QaUnaccompaniedStretch>,
    /// Measures whose printed noteheads are a step smaller than the
    /// book's own (the ink-scaling fallback squeezed a dense measure
    /// below its neighbours' glyph size) — the "this measure looks
    /// squished" inconsistency. Capped, worst first.
    pub squished_measures: Vec<QaSquishedMeasure>,
    /// Distinct proven notes assigned to the same printed notehead.
    /// Capped, earliest first.
    #[serde(default)]
    pub shared_heads: Vec<QaSharedHead>,
    /// Total distinct notes sharing a printed head (the cap only
    /// limits the samples).
    #[serde(default)]
    pub shared_head_notes: usize,
    /// Proven notes whose light at their own printed head runs past
    /// the note's audio window.
    #[serde(default)]
    pub overlit_notes: usize,
    /// Capped samples for [`Self::overlit_notes`], earliest first.
    #[serde(default)]
    pub overlit_samples: Vec<QaOverlitNote>,
}

/// One band whose left edge carries sliced ink (see
/// [`crate::strip::SlicedBand`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaSlicedBand {
    /// Band index (placement order).
    pub band: usize,
    /// Page the band cropped from.
    pub page: usize,
    /// System index on that page.
    pub system: usize,
}

/// Recording attacks no light comes on for: the artist struck a note
/// and nothing lit — either the alignment dropped the onset or the
/// lights pin to wrong instants. The "chord did not light with its
/// chord" class, audible as silence where a light should be.
/// Only isolated attacks are audited (no neighbour attack within
/// [`ATTACK_ISOLATION_S`]): a fast run's cluster members are
/// indistinguishable from the attack detector's own echoes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaUnlitAttack {
    /// The recording time of the strike.
    pub audio_time: f64,
}

/// One stretch of recording strikes the sheet plays nothing through:
/// the transcription lacks the material (an intro flourish over a
/// printed rest, an embellished section boundary).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaUnaccompaniedStretch {
    /// First unaccompanied strike in the stretch.
    pub start: f64,
    /// Last unaccompanied strike in the stretch.
    pub end: f64,
    /// How many strikes the stretch holds.
    pub attacks: usize,
}

/// One measure whose printed glyph size steps below the book's own:
/// the visible inconsistency a reader reports as a squished measure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaSquishedMeasure {
    /// The measure's score-time start (stable identifier).
    pub score_start: f64,
    /// Median lit-notehead width in the measure, strip px.
    pub head_width: f32,
    /// The book's median lit-notehead width, strip px.
    pub book_width: f32,
}

/// One note's use of a printed notehead, for the shared-head audit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaHeadUse {
    pub pitch: u8,
    pub score_time: f64,
    pub audio_time: f64,
    pub x: f32,
    pub y: f32,
    pub origin: String,
}

/// Two distinct aligned notes claiming the same printed notehead.
/// Causes the "previous chord stays lit while the new note misses its
/// head" defect: one head gets two lights while its neighbour's head
/// is left dark (or adopted as an untimed ghost).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaSharedHead {
    pub first: QaHeadUse,
    pub second: QaHeadUse,
}

/// Two lights in one measure firing at the same instant on printed
/// columns too far apart to be chord mates: a collapsed beat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaCollapsedLight {
    pub audio_time: f64,
    pub score_start: f64,
    pub first_x: f32,
    pub second_x: f32,
}

/// A note whose light at the same printed head outlives the note's own
/// sounding window by more than the tolerance (the "previous chord
/// stays lit too long" defect).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QaOverlitNote {
    pub pitch: u8,
    pub score_time: f64,
    pub audio_time: f64,
    pub note_end: f64,
    pub light_start: f64,
    pub light_end: f64,
    pub x: f32,
    pub y: f32,
}

/// Spot-centre distance under which two highlights light the same
/// head (kept in step with the layer's dedup guard).
const SAME_HEAD_PX: f32 = 6.0;

/// Groups events by onset (the layer's grouping) and audits each
/// group's lighting against `highlights`, adopting dark members with a
/// lit sibling by pushing their shared window. `events` must be sorted
/// by audio time — the layer's `pending` list already is. `measures`
/// is the strip's measure boxes: a sibling in the *same printed
/// measure box* may adopt regardless of distance (the alignment can
/// collapse two printed beats into one instant, stranding the far
/// beat's head), while ink in a *different* box stays dark — that is
/// the cut-measure protection, and the audit must not light a measure
/// the performance skipped. `attacks` are the recording's own attack
/// times: every isolated one must have a light starting near it.
pub(crate) fn verify_lighting(
    events: &[(&NoteSpot, f64, f64, f64, u8, u16)],
    highlights: &mut Vec<Highlight>,
    measures: &[crate::strip::MeasureBox],
    attacks: &[f64],
) -> QaReport {
    let mut report = QaReport::default();
    let onset_eps = 0.004_f64;
    // Highlights are sorted by start; walk groups with a window over
    // the highlights that could cover each onset (windows are at most
    // a sustain long, so a bounded lookback is exact enough for the
    // audit — sustained lights only ever widen coverage).
    let sorted = {
        let mut sorted: Vec<&Highlight> = highlights.iter().collect();
        sorted.sort_by(|a, b| {
            a.audio_start
                .partial_cmp(&b.audio_start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        sorted
    };
    let mut repairs: Vec<Highlight> = Vec::new();
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < events.len() {
        let onset = events[index].1;
        let mut end = index;
        while end + 1 < events.len() && events[end + 1].1 - onset <= onset_eps {
            end += 1;
        }
        // Lit at the attack: the highlight's window must overlap the
        // attack's own span of tolerance. Containing a fixed probe
        // instant would misread every short note — a 0.2 s window ends
        // before `onset + 0.25`, and an honest light would be counted
        // dark. Lights the pipeline itself re-pinned (a sustain rescue
        // moves a light up to ~0.9 s to the attack the print depicts,
        // crossing-lights come on up to ~0.6 s early) still count: the
        // user sees them lit for the attack.
        while cursor < sorted.len() && sorted[cursor].audio_end < onset {
            cursor += 1;
        }
        let lit: Vec<&Highlight> = (cursor..sorted.len())
            .take_while(|&i| sorted[i].audio_start <= onset + 1.0)
            .map(|i| sorted[i])
            .filter(|h| h.audio_end >= onset)
            .collect();
        for &(spot, audio_start, audio_end, score_time, pitch, track) in
            &events[index..=end]
        {
            report.proven_notes += 1;
            let same_head = |h: &Highlight| {
                (h.spot.x - spot.x).abs() <= SAME_HEAD_PX
                    && (h.spot.y - spot.y).abs() <= SAME_HEAD_PX
            };
            let own_light = lit
                .iter()
                .copied()
                .filter(|h| same_head(h) && h.audio_start <= audio_start + 0.05)
                .min_by(|a, b| {
                    (a.audio_end - audio_end)
                        .partial_cmp(&(b.audio_end - audio_end))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            if let Some(highlight) = own_light {
                let excess = highlight.audio_end - audio_end;
                const OVERLIT_TOLERANCE_S: f64 = 0.25;
                if excess > OVERLIT_TOLERANCE_S {
                    report.overlit_notes += 1;
                    if report.overlit_samples.len() < 16 {
                        report.overlit_samples.push(QaOverlitNote {
                            pitch,
                            score_time,
                            audio_time: audio_start,
                            note_end: audio_end,
                            light_start: highlight.audio_start,
                            light_end: highlight.audio_end,
                            x: spot.x,
                            y: spot.y,
                        });
                    }
                }
            }
            let is_lit = lit.iter().copied().any(same_head);
            if is_lit {
                report.lit_notes += 1;
                continue;
            }
            // Repair: a lit chord sibling on the same attack vouches
            // for the column — the chord sounds as one and must light
            // as one. Only a real chord mate (same onset, within a
            // couple of head widths) qualifies: adopting a distant lit
            // note from the same measure would light a collapsed beat
            // as one chord instead of flagging the missing timings.
            let sibling = lit.iter().find(|h| {
                (h.audio_start - audio_start).abs() <= 0.05
                    && (h.spot.x - spot.x).abs() <= spot.half_w.max(h.spot.half_w) * 4.0
                    && (h.spot.y - spot.y).abs() <= spot.half_h.max(h.spot.half_h) * 4.0
            });
            let repaired = sibling.is_some();
            if repaired {
                let sibling = sibling.expect("repaired implies a sibling");
                repairs.push(Highlight {
                    audio_start: sibling.audio_start,
                    audio_end: sibling.audio_end.max(audio_end),
                    spot: (*spot).clone(),
                });
                report.repaired_notes += 1;
            } else if report.dark_notes.len() < 64 {
                report.dark_notes.push(QaDarkNote {
                    pitch,
                    track,
                    score_time,
                    audio_time: audio_start,
                    x: spot.x,
                    y: spot.y,
                    origin: spot.origin.origin_name().to_string(),
                    repaired: false,
                });
            }
        }
        index = end + 1;
    }
    // Shared-head audit: two distinct notes (a different pitch or a
    // different score/audio onset) must never claim the same printed
    // notehead. When they do, one head takes both lights while the
    // other note's own head stays dark (or gets ghosted), which the
    // viewer reports as "a note didn't highlight while the previous
    // chord stayed lit". Compared on the exact spot centres the lights
    // use, so an OMR pitch mistake that snaps a member onto a
    // neighbour's head is caught even when every note counts as lit.
    {
        let mut seen: Vec<(f32, f32, u8, u16, f64, f64, String)> = Vec::new();
        for &(spot, audio_start, _audio_end, score_time, pitch, track) in events {
            let clash = seen.iter().find(|(x, y, p, tr, sc, au, _)| {
                (x - spot.x).abs() <= SAME_HEAD_PX
                    && (y - spot.y).abs() <= SAME_HEAD_PX
                    && (*p != pitch
                        || *tr != track
                        || (*sc - score_time).abs() > 1e-3
                        || (*au - audio_start).abs() > 0.01)
            });
            if let Some((x, y, p, _tr, sc, au, origin)) = clash {
                report.shared_head_notes += 1;
                if report.shared_heads.len() < 16 {
                    report.shared_heads.push(QaSharedHead {
                        first: QaHeadUse {
                            pitch: *p,
                            score_time: *sc,
                            audio_time: *au,
                            x: *x,
                            y: *y,
                            origin: origin.clone(),
                        },
                        second: QaHeadUse {
                            pitch,
                            score_time,
                            audio_time: audio_start,
                            x: spot.x,
                            y: spot.y,
                            origin: spot.origin.origin_name().to_string(),
                        },
                    });
                }
            } else {
                seen.push((
                    spot.x,
                    spot.y,
                    pitch,
                    track,
                    score_time,
                    audio_start,
                    spot.origin.origin_name().to_string(),
                ));
            }
        }
    }
    // Isolated recording strikes with no light starting near them.
    // The repair pass above saves *transcribed* notes; this audits
    // the *recording* side — a strike the sheet never transcribed
    // (the ghost pass should have lit its own ink) or a light pinned
    // to the wrong instant both show up here.
    const ATTACK_ISOLATION_S: f64 = 0.25;
    const ATTACK_LIGHT_TOLERANCE_S: f64 = 0.15;
    for (i, &attack) in attacks.iter().enumerate() {
        let isolated = attacks
            .iter()
            .enumerate()
            .all(|(j, &other)| j == i || (other - attack).abs() > ATTACK_ISOLATION_S);
        if !isolated {
            continue;
        }
        let lit = highlights
            .iter()
            .any(|h| (h.audio_start - attack).abs() <= ATTACK_LIGHT_TOLERANCE_S);
        if !lit && report.unlit_attacks.len() < 32 {
            report.unlit_attacks.push(QaUnlitAttack { audio_time: attack });
        }
    }
    // Recording stretches the audio demonstrably performs (a run of
    // strikes) while no light is on and none comes on within a
    // tolerance of them: the transcription lacks the material — an
    // intro flourish over a printed rest, an embellished section
    // boundary — and the sheet runs dark or shows the next section
    // early through it. Near transcribed material only: strikes in a
    // between-songs void (the medley's page-turn gaps) are not a
    // lighting defect. Consecutive strikes merge into one stretch so
    // a long flourish reads as one entry, not twenty.
    {
        const ACCOMPANIED_LIGHT_EPS_S: f64 = 0.15;
        const NEAR_MUSIC_S: f64 = 3.0;
        const STRETCH_MERGE_S: f64 = 0.5;
        let mut stretches: Vec<QaUnaccompaniedStretch> = Vec::new();
        for &attack in attacks {
            let near_music = highlights.iter().any(|h| {
                h.audio_start - NEAR_MUSIC_S <= attack && attack <= h.audio_end + NEAR_MUSIC_S
            });
            if !near_music {
                continue;
            }
            let accompanied = highlights.iter().any(|h| {
                (h.audio_start <= attack && attack < h.audio_end + 0.05)
                    || (h.audio_start - attack).abs() <= ACCOMPANIED_LIGHT_EPS_S
            });
            if accompanied {
                continue;
            }
            match stretches.last_mut() {
                Some(stretch) if attack - stretch.end <= STRETCH_MERGE_S => {
                    stretch.end = attack;
                    stretch.attacks += 1;
                }
                _ => stretches.push(QaUnaccompaniedStretch {
                    start: attack,
                    end: attack,
                    attacks: 1,
                }),
            }
        }
        for stretch in stretches.into_iter().take(16) {
            report.unaccompanied_audio.push(stretch);
        }
    }
    // Glyph-size consistency: the reader must not see one measure's
    // noteheads a step smaller than the neighbours' (the old
    // ink-scaling fallback squeezed dense measures that way — a
    // "squished measure" report with nothing else wrong). Per measure,
    // the median lit-head pixel width against the book's median; a
    // measure that steps below 0.8× is flagged. The warp prints ink
    // 1:1 now, so any flag is a real detector or ink problem.
    {
        let box_of = |x: f32| {
            measures
                .iter()
                .position(|b| x >= b.x0 && x < b.x1)
        };
        let mut per_measure: Vec<(usize, Vec<f32>)> = Vec::new();
        let mut all_widths: Vec<f32> = Vec::new();
        for highlight in highlights.iter() {
            let pixels = &highlight.spot.pixels;
            if pixels.is_empty() {
                continue;
            }
            let min_x = pixels.iter().map(|p| p.0).min().unwrap_or(0);
            let max_x = pixels.iter().map(|p| p.0).max().unwrap_or(0);
            let width = (max_x - min_x + 1) as f32;
            // Heads only: a fused chord or a beam fragment reads wide,
            // and a sliver reads narrow — the median over a measure
            // absorbs both, so keep them all.
            if let Some(index) = box_of(highlight.spot.x) {
                match per_measure.iter_mut().find(|(i, _)| *i == index) {
                    Some((_, widths)) => widths.push(width),
                    None => per_measure.push((index, vec![width])),
                }
            }
            all_widths.push(width);
        }
        all_widths.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let book_width = all_widths
            .get(all_widths.len() / 2)
            .copied()
            .unwrap_or(0.0);
        if book_width > 4.0 {
            let mut flagged: Vec<(f64, f32)> = Vec::new();
            for (index, mut widths) in per_measure {
                if widths.len() < 4 {
                    continue;
                }
                widths.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let median = widths[widths.len() / 2];
                if median < book_width * 0.8 {
                    if let Some(box_) = measures.get(index) {
                        flagged.push((box_.score_start, median));
                    }
                }
            }
            flagged.sort_by(|a, b| {
                (a.1 / book_width)
                    .partial_cmp(&(b.1 / book_width))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for (score_start, head_width) in flagged.into_iter().take(16) {
                report.squished_measures.push(QaSquishedMeasure {
                    score_start,
                    head_width,
                    book_width,
                });
            }
        }
    }
    if !repairs.is_empty() {
        highlights.extend(repairs);
        highlights.sort_by(|a, b| {
            a.audio_start
                .partial_cmp(&b.audio_start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    // Collapsed-beat audit: in one measure, proven notes that share
    // one aligned onset but sit on distinct printed columns (far
    // beyond chord reach) mean sequential notes were collapsed to a
    // single instant. Report it so a build with collapsed timings is
    // visibly flagged rather than silently lighting a whole run at once.
    {
        const COLLAPSE_ONSET_EPS_S: f64 = 0.02;
        const COLLAPSE_COLUMN_GAP_PX: f32 = 72.0;
        let box_of = |x: f32| {
            measures
                .iter()
                .position(|b| x >= b.x0 && x < b.x1)
        };
        let mut start = 0_usize;
        while start < events.len() {
            let onset = events[start].1;
            let mut end = start + 1;
            while end < events.len() && (events[end].1 - onset).abs() <= COLLAPSE_ONSET_EPS_S {
                end += 1;
            }
            let group = &events[start..end];
            let mut by_box: std::collections::BTreeMap<usize, (f32, f32)> =
                std::collections::BTreeMap::new();
            for event in group {
                let spot = event.0;
                let Some(index) = box_of(spot.x) else {
                    continue;
                };
                let entry = by_box
                    .entry(index)
                    .or_insert((spot.x, spot.x));
                entry.0 = entry.0.min(spot.x);
                entry.1 = entry.1.max(spot.x);
            }
            for (index, (min_x, max_x)) in by_box {
                if max_x - min_x <= COLLAPSE_COLUMN_GAP_PX {
                    continue;
                }
                report.collapsed_lights += 1;
                if report.collapsed_samples.len() < 16 {
                    report.collapsed_samples.push(QaCollapsedLight {
                        audio_time: onset,
                        score_start: measures
                            .get(index)
                            .map_or(0.0, |box_| box_.score_start),
                        first_x: min_x,
                        second_x: max_x,
                    });
                }
            }
            start = end;
        }
    }
    if report.proven_notes > 0 {
        report.coverage =
            report.lit_notes as f64 / report.proven_notes as f64;
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strip::NoteSpotOrigin;

    fn spot(x: f32, y: f32) -> NoteSpot {
        NoteSpot {
            x,
            y,
            half_w: 6.0,
            half_h: 5.0,
            pixels: vec![(x as i32, y as i32)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        }
    }

    #[test]
    fn shared_heads_and_overlit_lights_are_reported() {
        let head = spot(100.0, 100.0);
        // Two different notes claim the same printed head; the light
        // at that head runs far past both notes' sounding windows.
        let events = vec![
            (&head, 1.0_f64, 1.5_f64, 5.0_f64, 60_u8, 0_u16),
            (&head, 2.0_f64, 2.5_f64, 5.5_f64, 62_u8, 0_u16),
        ];
        let mut highlights = vec![Highlight {
            audio_start: 1.0,
            audio_end: 3.0,
            spot: head.clone(),
        }];
        let report = verify_lighting(&events, &mut highlights, &[], &[]);
        assert_eq!(report.proven_notes, 2);
        assert_eq!(report.lit_notes, 2);
        assert!(report.shared_head_notes >= 1, "shared head must be flagged");
        let shared = report.shared_heads.first().expect("shared sample");
        assert_eq!(shared.first.pitch, 60);
        assert_eq!(shared.second.pitch, 62);
        assert_eq!(report.overlit_notes, 2, "both notes outlive their windows");

        // Clean control: distinct heads, exact windows.
        let left = spot(200.0, 100.0);
        let right = spot(230.0, 100.0);
        let events = vec![
            (&left, 1.0_f64, 1.5_f64, 5.0_f64, 60_u8, 0_u16),
            (&right, 1.2_f64, 1.7_f64, 6.0_f64, 64_u8, 0_u16),
        ];
        let mut highlights = vec![
            Highlight {
                audio_start: 1.0,
                audio_end: 1.5,
                spot: left.clone(),
            },
            Highlight {
                audio_start: 1.2,
                audio_end: 1.7,
                spot: right.clone(),
            },
        ];
        let report = verify_lighting(&events, &mut highlights, &[], &[]);
        assert_eq!(report.lit_notes, 2);
        assert_eq!(report.shared_head_notes, 0);
        assert_eq!(report.overlit_notes, 0);
    }
}
