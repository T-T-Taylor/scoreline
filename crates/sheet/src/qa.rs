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
use crate::strip::{NoteSpot, NoteSpotOrigin};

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
    /// `lit / proven`, 1.0 = every proven head lights.
    pub coverage: f64,
    /// Bands whose left crop edge sliced through printed ink — a
    /// chopped notehead prints as a stem with a sliver, the "a note has
    /// been cut off" defect, even when its light is repaired.
    pub sliced_bands: Vec<QaSlicedBand>,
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

/// How far from a lit sibling a dark member may sit and still be
/// adopted by it: same printed chord, a second's heads apart. Matches
/// the layer's own boundary-cluster reach.
const SIBLING_REACH_PX: f32 = 144.0;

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
/// the performance skipped.
pub(crate) fn verify_lighting(
    events: &[(&NoteSpot, f64, f64, f64, u8, u16)],
    highlights: &mut Vec<Highlight>,
    measures: &[crate::strip::MeasureBox],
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
            let is_lit = lit.iter().any(|h| {
                (h.spot.x - spot.x).abs() <= SAME_HEAD_PX
                    && (h.spot.y - spot.y).abs() <= SAME_HEAD_PX
            });
            if is_lit {
                report.lit_notes += 1;
                continue;
            }
            // Repair: a lit sibling in the same attack vouches for the
            // column — the chord sounds as one and must light as one.
            // A sibling in the same printed measure box adopts from
            // any distance (the collapsed-beat case); one in a
            // different box only from chord reach, so a cut measure's
            // ink stays dark.
            let box_of = |x: f32| {
                measures
                    .iter()
                    .position(|b| x >= b.x0 && x < b.x1)
            };
            let sibling = lit
                .iter()
                .find(|h| {
                    (h.spot.x - spot.x).abs() <= SIBLING_REACH_PX
                        && (h.spot.y - spot.y).abs() <= SIBLING_REACH_PX
                })
                .or_else(|| {
                    let member_box = box_of(spot.x);
                    lit.iter().find(|h| {
                        member_box.is_some()
                            && box_of(h.spot.x) == member_box
                    })
                });
            let origin = match spot.origin {
                NoteSpotOrigin::HeadInk => "HeadInk",
                NoteSpotOrigin::SnappedInk => "SnappedInk",
                NoteSpotOrigin::ChordInk => "ChordInk",
                NoteSpotOrigin::ProvenInk => "ProvenInk",
                NoteSpotOrigin::Prediction => "Prediction",
            };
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
                    origin: origin.to_string(),
                    repaired: false,
                });
            }
        }
        index = end + 1;
    }
    if !repairs.is_empty() {
        highlights.extend(repairs);
        highlights.sort_by(|a, b| {
            a.audio_start
                .partial_cmp(&b.audio_start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    if report.proven_notes > 0 {
        report.coverage =
            report.lit_notes as f64 / report.proven_notes as f64;
    }
    report
}
