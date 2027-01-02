//! Printed duration truth: a notehead's fill (hollow vs solid) and its
//! augmentation dot, read from the strip's own ink, say how long the
//! printed note is. OMR sometimes splits one printed chord's duration
//! across voices — a dotted-half chord transcribed as quarters plus
//! halves — and the wrong members then light for the wrong length: a
//! quarter that should have held the whole measure goes dark early,
//! right beside its still-lit mate.
//!
//! Where the print contradicts a *short* transcription, the print
//! wins: the note's score-time end is lengthened (never shortened)
//! before alignment, so windows, the DTW reference, and the audible
//! synth all inherit the corrected duration. Filled heads are left
//! alone — dotted quarters and ties make a printed short duration
//! untrustworthy in that direction, and over-lighting is the visible
//! defect being fixed.
//!
//! Classification needs ink that is actually the note's head. A
//! matched head (exact or snapped ink) qualifies directly; chord
//! completion's gathered ink qualifies when it reads hollow AND
//! carries an augmentation dot — a merged stack of open heads reads
//! hollow but so can two filled heads fused into one blob, and the
//! dot is what separates a printed dotted half from that impostor.
//! A solid reading never lengthens.

use std::collections::HashMap;

use scoreline_core::{NoteEvent, SheetNoteMeta};
use scoreline_pdf_input::TranscribedScore;

use crate::strip::{NoteSpot, NoteSpotOrigin, SheetStrip};

/// Ink threshold matching detection's: a pixel darker than this (mean
/// channel) is printed ink.
const INK_MEAN: u16 = 150;
/// Interior-ink density under which a head counts as hollow: a solid
/// head fills its inner ellipse completely; a hollow one leaves it
/// white except where the ring crosses.
const HOLLOW_DENSITY: f32 = 0.62;

/// Decisively hollow, for completion-gathered chord ink: the blob
/// follows the gathering window rather than the head's own extents,
/// so staff lines caught beside the head dilute a filled interior
/// enough to pass [`HOLLOW_DENSITY`] (measured: a filled quarter
/// gathered with its lines reads ~0.43; open heads read under 0.1).
const CHORD_INK_HOLLOW_DENSITY: f32 = 0.3;

/// Rebuilds the score's notes with printed-duration overrides applied,
/// and returns the strip the overrides were read from so the caller's
/// `SheetLayer` can reuse it instead of rebuilding.
pub fn notes_with_printed_durations(
    score: &TranscribedScore,
    staves_per_system: usize,
) -> Result<(Vec<NoteEvent>, SheetStrip), crate::SheetError> {
    notes_with_printed_durations_with(score, staves_per_system, &crate::strip::StripOptions::default())
}

/// [`notes_with_printed_durations`] with explicit [`StripOptions`].
pub fn notes_with_printed_durations_with(
    score: &TranscribedScore,
    staves_per_system: usize,
    options: &crate::strip::StripOptions,
) -> Result<(Vec<NoteEvent>, SheetStrip), crate::SheetError> {
    let strip = crate::strip::build_strip_with(score, staves_per_system, options)?;
    let mut notes = score.notes.clone();
    apply_printed_durations(score, &strip, &mut notes);
    Ok((notes, strip))
}

/// Printed-duration correction plus recovery of printed noteheads the
/// OMR dropped from the transcription.
///
/// A dropped beamed run is the classic "highlights run ahead of the
/// song" cause: the transcription has a rest where the print shows
/// three notes, so DTW maps the *next* printed chord onto the first
/// matching recording attack — several notes early — and the ghost
/// heads downstream can only squeeze into the tiny interval before
/// that early chord. Recovering those detected heads as score notes
/// before alignment lets DTW place the run itself and keep the chord
/// and playhead on the beat that actually sounds.
///
/// The recovered notes are appended to `score` (notes + sheet sidecar)
/// and to the strip's 1:1 spot list, and their heads are marked
/// matched so the downstream ghost pass doesn't light them twice.
pub fn notes_with_printed_durations_and_recovery(
    score: &mut TranscribedScore,
    staves_per_system: usize,
    options: &crate::strip::StripOptions,
) -> Result<(Vec<NoteEvent>, SheetStrip), crate::SheetError> {
    let mut strip = crate::strip::build_strip_with(score, staves_per_system, options)?;
    let mut notes = score.notes.clone();
    apply_printed_durations(score, &strip, &mut notes);
    score.notes = notes;
    merge_printed_ties(score, &mut strip);
    recover_omitted_heads(score, &mut strip);
    Ok((score.notes.clone(), strip))
}

fn apply_printed_durations(score: &TranscribedScore, strip: &SheetStrip, notes: &mut [NoteEvent]) {
    let mut ends = vec![None; notes.len()];
    for (index, note) in notes.iter().enumerate() {
        // strip.notes is 1:1 with score.sheet, which is 1:1 with
        // score.notes.
        let Some(Some(spot)) = strip.notes.get(index) else {
            continue;
        };
        if !matches!(
            spot.origin,
            NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk | NoteSpotOrigin::ChordInk
        ) {
            continue;
        }
        ends[index] = printed_end(score, strip, note, spot, index);
    }
    for (note, end) in notes.iter_mut().zip(ends) {
        if let Some(end) = end {
            if end > note.end_time + 1e-6 {
                note.end_time = end;
            }
        }
    }
}

const WHITE_SEMITONES: [i32; 7] = [0, 2, 4, 5, 7, 9, 11];

fn white_midi(step: u8, octave: i8) -> i32 {
    (i32::from(octave) + 1) * 12 + WHITE_SEMITONES[usize::from(step.min(6))]
}

/// Does a printed tie curve bridge the gap between an earlier note's
/// head and a later same-pitch head? A real tie is a thin arc crossing
/// the whole gap; a stem flag — the common OMR false-tie trigger, a
/// curved stroke pointing toward the next head — covers only the left
/// part and never reaches the later head's edge. Requiring ink across
/// the middle of the gap distinguishes the printed tie from the flag.
fn printed_tie_bridge(
    strip: &SheetStrip,
    from: &NoteSpot,
    to: &crate::ink::Head,
    space: f32,
    rows: &[f32],
) -> bool {
    crate::strip::tie_bridge_between(
        &from.pixels,
        from.y,
        &to.pixels,
        to.cy,
        space,
        rows,
        i64::from(strip.width),
        i64::from(strip.height),
        |x, y| is_dark(strip, x, y),
    )
}

struct RecoveredHead {
    head_index: usize,
    measure: u32,
    note: NoteEvent,
    meta: SheetNoteMeta,
    spot: NoteSpot,
    space: f32,
    /// Earlier same-pitch notes whose inflated/merged tie window this
    /// recovered attack splits when the print shows no tie curve.
    split_held: Vec<usize>,
    /// Projected score starts of this recovered head's tied
    /// continuation heads (also dropped by the OMR). They are merged
    /// into this note's held window rather than recovered as fresh
    /// attacks; their latest start sets the boundary for this note's
    /// end, so the tie sounds for its whole printed duration.
    tie_stops: Vec<f64>,
}

/// Folds a printed tie the OMR transcribed as two consecutive notes
/// (without MusicXML tie flags) back into one held note.
///
/// The strip's own ink is the authority: a thin tie arc spanning the
/// gap between two contiguous same-pitch heads on the same track is a
/// continuation, not a re-attack. Left as two notes, the continuation
/// lights as a fresh attack on the fraction clock between its
/// neighbours (the 22:44 Bb4 tied into the next eighth, whose stop lit
/// ahead of the A4 strike). Merging them extends the start note through
/// the stop's printed end and leaves the continuation head claimed but
/// without a note of its own, matching how MusicXML ties are parsed.
fn merge_printed_ties(score: &mut TranscribedScore, strip: &mut SheetStrip) {
    let count = score
        .notes
        .len()
        .min(score.sheet.len())
        .min(strip.notes.len());
    if count < 2 || strip.staff_rows.is_empty() {
        return;
    }
    let box_at_x = |x: f32| -> Option<usize> {
        strip
            .measures
            .iter()
            .position(|b| x >= b.x0 && x < b.x1)
            .or_else(|| strip.measures.iter().rposition(|b| x >= b.x0 && x <= b.x1))
    };
    let mut removed = vec![false; count];
    // (pitch, track) -> (last printed segment index, surviving start index)
    let mut last_segment: HashMap<(u8, u16), (usize, usize)> = HashMap::new();
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by(|&a, &b| {
        score.notes[a]
            .start_time
            .partial_cmp(&score.notes[b].start_time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.cmp(&b))
    });
    for index in order {
        let note = &score.notes[index];
        let key = (note.pitch, note.track);
        let Some(&(previous, root)) = last_segment.get(&key) else {
            last_segment.insert(key, (index, index));
            continue;
        };
        let prev_note = &score.notes[previous];
        let contiguous = prev_note.start_time < note.start_time
            && (note.start_time - prev_note.end_time).abs() <= 1e-3;
        if !contiguous {
            last_segment.insert(key, (index, index));
            continue;
        }
        let Some(Some(from_spot)) = strip.notes.get(previous) else {
            last_segment.insert(key, (index, index));
            continue;
        };
        let Some(Some(to_spot)) = strip.notes.get(index) else {
            last_segment.insert(key, (index, index));
            continue;
        };
        if from_spot.pixels.is_empty() || to_spot.pixels.is_empty() {
            last_segment.insert(key, (index, index));
            continue;
        }
        let Some(box_index) = box_at_x(from_spot.x).or_else(|| box_at_x(to_spot.x)) else {
            last_segment.insert(key, (index, index));
            continue;
        };
        let band = strip.measures[box_index].band;
        let Some(rows) = strip.staff_rows.get(band) else {
            last_segment.insert(key, (index, index));
            continue;
        };
        if rows.len() < 5 {
            last_segment.insert(key, (index, index));
            continue;
        }
        let space = strip
            .note_space
            .get(previous)
            .and_then(|v| *v)
            .or_else(|| strip.note_space.get(index).and_then(|v| *v))
            .unwrap_or(21.0);
        let bridged = crate::strip::tie_bridge_between(
            &from_spot.pixels,
            from_spot.y,
            &to_spot.pixels,
            to_spot.y,
            space,
            rows,
            i64::from(strip.width),
            i64::from(strip.height),
            |x, y| is_dark(strip, x, y),
        );
        if !bridged {
            last_segment.insert(key, (index, index));
            continue;
        }
        // Extend the surviving start note through this continuation's
        // printed end; a chain of tied segments keeps extending the
        // original note.
        let end = score.notes[index].end_time;
        if end > score.notes[root].end_time {
            score.notes[root].end_time = end;
        }
        removed[index] = true;
        // The tie arc for a following segment begins at this segment's
        // printed head, even though its note merged into the root.
        last_segment.insert(key, (index, root));
    }
    if !removed.iter().any(|&r| r) {
        return;
    }
    let mut kept_notes = Vec::with_capacity(score.notes.len());
    let mut kept_sheet = Vec::with_capacity(score.sheet.len());
    let mut kept_spots = Vec::with_capacity(strip.notes.len());
    let mut kept_space = Vec::with_capacity(strip.notes.len());
    for read in 0..count {
        if removed[read] {
            continue;
        }
        kept_notes.push(score.notes[read].clone());
        kept_sheet.push(score.sheet[read].clone());
        kept_spots.push(strip.notes[read].clone());
        kept_space.push(strip.note_space.get(read).copied().flatten());
    }
    for index in count..score.notes.len() {
        kept_notes.push(score.notes[index].clone());
        if let Some(meta) = score.sheet.get(index) {
            kept_sheet.push(meta.clone());
        }
        if let Some(spot) = strip.notes.get(index) {
            kept_spots.push(spot.clone());
        }
        kept_space.push(strip.note_space.get(index).copied().flatten());
    }
    score.notes = kept_notes;
    score.sheet = kept_sheet;
    strip.notes = kept_spots;
    strip.note_space = kept_space;
}

/// Turns unmatched detected noteheads in played measures into real
/// score notes before alignment. Only heads that pass the same
/// notehead-shape gate the highlighter uses are recovered; heads near
/// an existing spot (orphan chord members) and boxes with no claimed
/// note at all (a measure the performance skipped) stay with the
/// existing orphan/ghost passes.
fn recover_omitted_heads(score: &mut TranscribedScore, strip: &mut SheetStrip) {
    if strip.heads.is_empty() || score.notes.is_empty() {
        return;
    }
    let box_at_x = |x: f32| -> Option<usize> {
        strip.measures.iter().position(|b| x >= b.x0 && x < b.x1)
    };
    // Key signature / transposition per written diatonic step: the
    // typical actual pitch minus the white-key pitch of that written
    // note. A key with Bb reads -1 on B, C major 0 on every step.
    let mut step_offsets: Vec<HashMap<i32, usize>> = vec![HashMap::new(); 7];
    for (note, meta) in score.notes.iter().zip(&score.sheet) {
        if let Some(slot) = step_offsets.get_mut(usize::from(meta.step)) {
            let offset = i32::from(note.pitch) - white_midi(meta.step, meta.octave);
            *slot.entry(offset).or_insert(0) += 1;
        }
    }
    let key_alter: [i32; 7] = std::array::from_fn(|step| {
        step_offsets[step]
            .iter()
            .max_by(|(a_offset, a_count), (b_offset, b_count)| {
                a_count
                    .cmp(b_count)
                    .then_with(|| b_offset.abs().cmp(&a_offset.abs()))
            })
            .map_or(0, |(&offset, _)| offset)
    });
    let mut recovered: Vec<RecoveredHead> = Vec::new();
    // Walk the detected heads left to right: a printed tie's
    // continuation sits to the right of its start, so the start must
    // already be in `recovered` when the continuation is judged.
    let mut head_order: Vec<usize> = (0..strip.heads.len()).collect();
    head_order.sort_by(|&a, &b| {
        strip.heads[a]
            .cx
            .partial_cmp(&strip.heads[b].cx)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                strip.heads[a]
                    .cy
                    .partial_cmp(&strip.heads[b].cy)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    for head_index in head_order {
        let head = &strip.heads[head_index];
        if head.matched || !crate::layer::head_can_light(head) {
            continue;
        }
        let Some(box_index) = box_at_x(head.cx) else {
            continue;
        };
        let box_ = strip.measures[box_index];
        // Near an existing spot: this is an untranscribed chord member
        // or fused head, already covered by orphan adoption.
        let near_existing = strip.notes.iter().flatten().any(|spot| {
            (spot.x - head.cx).abs() <= spot.half_w * 2.0
                && (spot.y - head.cy).abs() <= spot.half_h * 2.5
        });
        if near_existing {
            continue;
        }
        let band = box_.band;
        let Some(rows) = strip.staff_rows.get(band) else {
            continue;
        };
        if rows.len() < 5 {
            continue;
        }
        // Which staff of the band holds this head, and its geometry.
        let mut staff_info: Option<(usize, f32, f32, f32)> = None;
        for staff_index in 0..rows.len() / 5 {
            let top = rows[staff_index * 5];
            let bottom = rows[staff_index * 5 + 4];
            let space = ((bottom - top) / 4.0).max(1.0);
            let reach = space * 3.0;
            if head.cy >= top - reach && head.cy <= bottom + reach {
                staff_info = Some((staff_index, bottom, space, top));
                break;
            }
        }
        let Some((staff_index, bottom_row, space, _top_row)) = staff_info else {
            continue;
        };
        // Reference note on the same staff in this band: supplies the
        // clef's bottom-line diatonic, the track color, and any local
        // octave transposition (8vb).
        let mut reference: Option<(usize, f32)> = None;
        for (index, spot) in strip.notes.iter().enumerate() {
            let Some(spot) = spot else { continue };
            let Some(meta) = score.sheet.get(index) else { continue };
            if usize::from(meta.staff) != staff_index + 1 {
                continue;
            }
            let Some(spot_box) = box_at_x(spot.x) else { continue };
            if strip.measures[spot_box].band != band {
                continue;
            }
            let distance = (spot.x - head.cx).abs();
            if reference.is_none_or(|(_, best)| distance < best) {
                reference = Some((index, distance));
            }
        }
        let Some((ref_index, _)) = reference else {
            continue;
        };
        let Some(ref_note) = score.notes.get(ref_index) else {
            continue;
        };
        let Some(ref_meta) = score.sheet.get(ref_index) else {
            continue;
        };
        let steps = ((bottom_row - head.cy) / (space * 0.5)).round() as i32;
        let diatonic = i32::from(ref_meta.bottom_line_diatonic) + steps;
        let step = diatonic.rem_euclid(7) as u8;
        let octave = diatonic.div_euclid(7) as i8;
        let expected_ref = white_midi(ref_meta.step, ref_meta.octave)
            + key_alter[usize::from(ref_meta.step.min(6))];
        let diff = i32::from(ref_note.pitch) - expected_ref;
        let local_octave = if diff.abs() >= 6 {
            ((f64::from(diff) / 12.0).round() as i32) * 12
        } else {
            0
        };
        let pitch = white_midi(step, octave)
            + key_alter[usize::from(step)]
            + local_octave;
        if !(0..=127).contains(&pitch) {
            continue;
        }
        let Some(span_index) = score.measures.iter().position(|span| span.measure == box_.measure)
        else {
            continue;
        };
        let span = score.measures[span_index];
        let width = (box_.x1 - box_.x0).max(1e-6);
        let frac = ((head.cx - box_.x0) / width).clamp(0.0, 1.0);
        let start_time = box_.score_start + f64::from(frac) * (box_.score_end - box_.score_start);
        // A printed head to the right of a note that is still sounding
        // on the same pitch and track is that note's tie continuation,
        // not a dropped onset. Recovering it would invent a fresh note
        // at the tie stop — the 213.67 s chord whose continuation
        // columns lit as separate attacks instead of staying tied to
        // the chord's start head. The hit must lie well inside the
        // held span: a head at the span's end boundary (the first of a
        // dropped beamed figure that starts where the previous note
        // releases, the 192.89 s measure) is off by only engraving
        // error from the printed end and is a new attack, not a tie.
        //
        // A head that starts a dropped melodic run — another unclaimed
        // notehead on the same staff at a different printed column and
        // staff row in this measure — is a new attack even when it
        // repeats the held note's pitch and the box fraction puts its
        // column inside the held span: the 205.26 s E5 begins the
        // beamed E5-D5-G4 run right after the held E5 chord releases.
        // Tie-stop heads repeat the held pitch row or stack in one
        // column, with no dropped melodic neighbour beside them.
        let head_staff = |cy: f32| -> Option<usize> {
            (0..rows.len() / 5).find(|&index| {
                let top = rows[index * 5];
                let bottom = rows[index * 5 + 4];
                let reach = ((bottom - top) / 4.0).max(1.0) * 3.0;
                cy >= top - reach && cy <= bottom + reach
            })
        };
        let starts_dropped_run = strip.heads.iter().enumerate().any(|(other_index, other)| {
            if other_index == head_index || other.matched || !crate::layer::head_can_light(other) {
                return false;
            }
            let dx = (other.cx - head.cx).abs();
            if dx <= space * 0.5
                || dx > space * 4.5
                || (other.cy - head.cy).abs() <= space * 0.4
            {
                return false;
            }
            if box_at_x(other.cx) != Some(box_index) || head_staff(other.cy) != Some(staff_index) {
                return false;
            }
            !strip.notes.iter().flatten().any(|spot| {
                (spot.x - other.cx).abs() <= spot.half_w * 2.0
                    && (spot.y - other.cy).abs() <= spot.half_h * 2.5
            })
        });
        let seconds_per_px = (box_.score_end - box_.score_start) / f64::from(width);
        let boundary_margin = f64::from(space * 0.5) * seconds_per_px;
        let track = ref_note.track;
        // Existing notes sharing this head's printed column: abutting
        // heads in a chord can sit a second apart (~1.2 staff spaces),
        // and their onset is the column's true printed onset. The
        // box-fraction clock drifts slightly inside the measure, so a
        // recovered chord member snaps to its mates.
        let chord_column_tolerance = f64::from(space * 3.5 * seconds_per_px as f32).max(0.12);
        let chord_mates: Vec<usize> = score
            .notes
            .iter()
            .enumerate()
            .filter_map(|(index, note)| {
                let spot = strip.notes.get(index)?.as_ref()?;
                if box_at_x(spot.x) != Some(box_index) {
                    return None;
                }
                if (spot.x - head.cx).abs() > space * 1.6 {
                    return None;
                }
                ((note.start_time - start_time).abs() <= chord_column_tolerance).then_some(index)
            })
            .collect();
        let has_column_mate = !chord_mates.is_empty();
        // The fraction clock drifts inside a measure, so a recovered
        // chord member's box-fraction time can land a fraction late
        // beside its printed mates. Snap it to the nearest mate's
        // onset: the column's true printed attack is the mates' onset,
        // and the alignment must see the whole chord as one group.
        let nearest_chord_onset = chord_mates
            .iter()
            .map(|&index| score.notes[index].start_time)
            .min_by(|a, b| {
                (a - start_time)
                    .abs()
                    .partial_cmp(&(b - start_time).abs())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        // A printed tie arc is decisive even at the held note's
        // release boundary: the fraction clock can place the tie-stop
        // head a hair inside the boundary margin where the dropped-run
        // exemption would otherwise recover it as a fresh attack.
        let tied_into_existing = score.notes.iter().enumerate().any(|(index, note)| {
            if note.pitch != pitch as u8 || note.track != track {
                return false;
            }
            let Some(Some(spot)) = strip.notes.get(index) else {
                return false;
            };
            spot.x < head.cx - 1.0
                && note.start_time < start_time - 1e-4
                && start_time < note.end_time + boundary_margin
                && printed_tie_bridge(strip, spot, head, space, rows)
        });
        if tied_into_existing {
            continue;
        }
        // A printed tie can join two heads the OMR dropped in the same
        // measure. The first is recovered as a fresh attack; when the
        // tie arc actually bridges the gap to a later same-pitch head,
        // that later head is its continuation (a hold, not a new
        // attack) and must not become a second score note. Skipping it
        // leaves the held note ending at the next real attack in the
        // measure (or the measure end), so its highlight stays lit
        // through the whole tied hold instead of re-lighting the stop.
        if let Some(tie_start) = recovered.iter_mut().find(|entry| {
            entry.measure == box_.measure
                && entry.note.pitch == pitch as u8
                && entry.note.track == track
                && entry.spot.x < head.cx - 1.0
                && entry.note.start_time < start_time - 1e-4
                && start_time < entry.note.end_time - boundary_margin
                && printed_tie_bridge(strip, &entry.spot, head, entry.space, rows)
        }) {
            tie_start.tie_stops.push(start_time);
            continue;
        }
        let held_notes: Vec<(usize, f64, f64)> = score
            .notes
            .iter()
            .enumerate()
            .filter_map(|(index, note)| {
                let Some(Some(spot)) = strip.notes.get(index) else {
                    return None;
                };
                (note.pitch == pitch as u8
                    && note.track == track
                    && spot.x < head.cx - 1.0
                    && note.start_time < start_time - 1e-4
                    && start_time < note.end_time - boundary_margin)
                    .then_some((index, note.start_time, note.end_time))
            })
            .collect();
        let held_through = held_notes
            .iter()
            .map(|&(_, _, end_time)| end_time)
            .fold(None, |best: Option<f64>, end| {
                Some(best.map_or(end, |best| best.max(end)))
            });
        let mut split_held: Vec<usize> = Vec::new();
        let start_time = match held_through {
            Some(end_time) if starts_dropped_run => {
                // The printed column is the release boundary, not a tie
                // stop: pull the recovered attack up to the held note's
                // end so the two do not overlap in the score clock (the
                // held chord releases exactly when the run's first head
                // sounds).
                start_time.max(end_time)
            }
            Some(_) => {
                // Same pitch still sounding under its merged window:
                // only a real printed tie curve makes this a tie-stop
                // continuation. A stem flag can look like a tie to the
                // OMR parser (the 11:33 chord's F5): the print shows no
                // bridge, so the chord re-attacks the pitch and the
                // continuation head must sound — split the held note at
                // the chord's onset and recover the chord member.
                let tied = held_notes.iter().any(|&(index, _, _)| {
                    strip
                        .notes
                        .get(index)
                        .and_then(|spot| spot.as_ref())
                        .is_some_and(|spot| printed_tie_bridge(strip, spot, head, space, rows))
                });
                // Only the flag-misread-as-tie shape: the candidate is
                // an open head (the following half/whole note the flag
                // was read as tied into) carrying a chord-mate column.
                // Filled same-pitch heads under a long window are the
                // ordinary tied-chord shape and keep their merge.
                if tied
                    || !has_column_mate
                    || head.kind != crate::ink::HeadKind::Hollow
                {
                    continue;
                }
                let chord_onset = chord_mates
                    .iter()
                    .map(|&index| score.notes[index].start_time)
                    .filter(|&onset| {
                        held_notes
                            .iter()
                            .any(|&(_, start, end)| onset > start + 1e-4 && onset < end - 1e-4)
                    })
                    .min_by(|a, b| {
                        (a - start_time)
                            .abs()
                            .partial_cmp(&(b - start_time).abs())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                let onset = chord_onset.unwrap_or(start_time);
                split_held = held_notes
                    .iter()
                    .filter_map(|&(index, start, end)| {
                        (onset > start + 1e-4 && onset < end - 1e-4).then_some(index)
                    })
                    .collect();
                onset
            }
            None => nearest_chord_onset.unwrap_or(start_time),
        };
        let measure_frac = if span.duration > 0.0 {
            ((start_time - span.start_time) / span.duration).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let position_q = (measure_frac as f32) * span.length_q;
        // Map the global played measure id back to its page-local id
        // for the sheet sidecar.
        let mut page = 0_usize;
        let mut local_index = 0_usize;
        let mut base = 0_usize;
        for (page_index, transcription) in score.pages.iter().enumerate() {
            if span_index < base + transcription.measures.len() {
                page = page_index;
                local_index = span_index - base;
                break;
            }
            base += transcription.measures.len();
        }
        let measure_id = score
            .pages
            .get(page)
            .and_then(|transcription| transcription.measures.get(local_index))
            .map_or(box_.measure, |local| local.measure);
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
        let half_w = (((max_x - min_x + 1) as f32) * 0.5).max(1.0);
        let half_h = (((max_y - min_y + 1) as f32) * 0.5).max(1.0);
        let note = NoteEvent {
            pitch: pitch as u8,
            start_time,
            end_time: span.start_time + span.duration,
            velocity: 100,
            track,
            instrument: ref_note.instrument.clone(),
        };
        let meta = SheetNoteMeta {
            page: page as u16,
            measure: measure_id,
            staff: (staff_index + 1) as u8,
            step,
            alter: key_alter[usize::from(step)].clamp(-2, 2) as i8,
            octave,
            bottom_line_diatonic: ref_meta.bottom_line_diatonic,
            position_q,
            measure_len_q: span.length_q,
            orphan_tie_stop: false,
        };
        let spot = NoteSpot {
            x: head.cx,
            y: head.cy,
            half_w,
            half_h,
            pixels,
            origin: NoteSpotOrigin::HeadInk,
            track,
        };
        recovered.push(RecoveredHead {
            head_index,
            measure: box_.measure,
            note,
            meta,
            spot,
            space,
            split_held,
            tie_stops: Vec::new(),
        });
    }
    if recovered.is_empty() {
        return;
    }
    // Recover dropped printed heads beside other printed heads on the
    // same staff in the same measure (a beamed figure, or a lone head
    // that continues a measure's already-claimed notes). A single fancy
    // glyph with no same-staff neighbour in the measure is still left
    // to the ghost pass rather than inventing a note. The neighbour can
    // be another recovered head or an existing claimed spot: a dropped
    // bass note beside the run's surviving OMR notes is just as real as
    // one beside recovered mates.
    let keep_run: Vec<bool> = (0..recovered.len())
        .map(|index| {
            let entry = &recovered[index];
            if !entry.split_held.is_empty() || !entry.tie_stops.is_empty() {
                return true;
            }
            let reach = entry.space * 6.0;
            let beside_recovered = recovered.iter().enumerate().any(|(other_index, other)| {
                other_index != index
                    && other.measure == entry.measure
                    && other.meta.staff == entry.meta.staff
                    && (other.spot.x - entry.spot.x).abs() <= reach
            });
            if beside_recovered {
                return true;
            }
            strip.notes.iter().enumerate().any(|(spot_index, spot)| {
                let Some(spot) = spot else {
                    return false;
                };
                let Some(meta) = score.sheet.get(spot_index) else {
                    return false;
                };
                let Some(spot_box) = box_at_x(spot.x) else {
                    return false;
                };
                spot_box == strip
                    .measures
                    .iter()
                    .position(|b| b.measure == entry.measure)
                    .unwrap_or(usize::MAX)
                    && usize::from(meta.staff) == usize::from(entry.meta.staff)
                    && (spot.x - entry.spot.x).abs() <= reach
            })
        })
        .collect();
    let mut kept = Vec::with_capacity(recovered.len());
    for (index, entry) in recovered.into_iter().enumerate() {
        if keep_run[index] {
            kept.push(entry);
        }
    }
    let recovered = kept;
    if recovered.is_empty() {
        return;
    }
    // Split false-tie held windows before inserting the recovered notes
    // (the held indexes refer to the pre-insertion list).
    for entry in &recovered {
        for &held_index in &entry.split_held {
            if let Some(held) = score.notes.get_mut(held_index) {
                if entry.note.start_time > held.start_time + 1e-4
                    && entry.note.start_time < held.end_time
                {
                    held.end_time = entry.note.start_time;
                }
            }
        }
    }
    // End each recovered note at the next printed event in its measure.
    let mut starts_by_measure: HashMap<u32, Vec<f64>> = HashMap::new();
    for note in &score.notes {
        if let Some(span) = score
            .measures
            .iter()
            .find(|span| span.start_time <= note.start_time && note.start_time < span.start_time + span.duration)
        {
            starts_by_measure
                .entry(span.measure)
                .or_default()
                .push(note.start_time);
        }
    }
    for entry in &recovered {
        starts_by_measure
            .entry(entry.measure)
            .or_default()
            .push(entry.note.start_time);
    }
    for RecoveredHead {
        head_index,
        measure: measure_id,
        mut note,
        meta,
        spot,
        space,
        tie_stops,
        ..
    } in recovered
    {
        let span = score.measures.iter().find(|s| s.measure == measure_id).copied();
        let mut end_time = span.map_or(note.end_time, |s| s.start_time + s.duration);
        // A merged tie's continuation column is not an attack; the
        // held note ends at the next real printed event after the
        // last tied head (or at the measure end).
        let end_after = tie_stops
            .iter()
            .copied()
            .fold(note.start_time, f64::max);
        if let Some(starts) = starts_by_measure.get(&measure_id) {
            if let Some(next) = starts
                .iter()
                .copied()
                .filter(|&start| start > end_after + 0.03)
                .fold(None, |best: Option<f64>, start| {
                    Some(best.map_or(start, |best| best.min(start)))
                })
            {
                end_time = end_time.min(next);
            }
        }
        if end_time > note.start_time + 1e-4 {
            note.end_time = end_time;
        }
        if let Some(head) = strip.heads.get_mut(head_index) {
            head.matched = true;
        }
        strip.unmatched_heads = strip.unmatched_heads.saturating_sub(1);
        strip.heads_matched += 1;
        let insert_at = score
            .notes
            .iter()
            .zip(&score.sheet)
            .position(|(existing, _)| {
                (existing.start_time, existing.pitch, existing.track)
                    > (note.start_time, note.pitch, note.track)
            })
            .unwrap_or(score.notes.len());
        score.notes.insert(insert_at, note);
        score.sheet.insert(insert_at, meta);
        if strip.notes.len() < score.notes.len() - 1 {
            strip.notes.resize(score.notes.len() - 1, None);
        }
        strip.notes.insert(insert_at, Some(spot));
        if strip.note_space.len() < insert_at {
            strip.note_space.resize(insert_at, None);
        }
        strip.note_space.insert(insert_at, Some(space));
    }
    if strip.note_space.len() < strip.notes.len() {
        strip.note_space.resize(strip.notes.len(), None);
    } else if strip.note_space.len() > strip.notes.len() {
        strip.note_space.truncate(strip.notes.len());
    }
}

/// The printed duration's score-time end for one note, when the print
/// contradicts the transcription: hollow head + dot → the measure's
/// end; hollow head without a dot → two beats (a plain half). `None`
/// keeps the transcription.
fn printed_end(
    score: &TranscribedScore,
    strip: &SheetStrip,
    note: &NoteEvent,
    spot: &NoteSpot,
    note_index: usize,
) -> Option<f64> {
    if !head_is_hollow(spot) {
        return None;
    }
    // Completion-gathered ink needs a stricter hollow read: its blob
    // is the gathering window, not the head.
    if spot.origin == NoteSpotOrigin::ChordInk && !chord_ink_is_hollow(strip, spot) {
        return None;
    }
    // The note's own measure occurrence. Repeated passes share printed
    // ink but carry separate played spans, so match the written measure
    // through the sheet sidecar and pick the occurrence covering this
    // note's global time (the global span table is page-grouped, not
    // sorted by occurrence time, once a repeat crosses a page turn).
    let span = measure_span_for_note(score, note_index, note)?;
    if span.length_q <= 0.0 || span.duration <= 0.0 {
        return None;
    }
    let dotted = has_augmentation_dot(strip, spot).unwrap_or(false);
    let end = if dotted {
        span.start_time + span.duration
    } else {
        note.start_time + 2.0 * (span.duration / f64::from(span.length_q))
    };
    // Never reach past the measure the print is in: a box-allocation
    // or span error must not stretch a note into the next bar.
    if end <= note.end_time + 1e-6 || end > span.start_time + span.duration + 1e-6 {
        None
    } else {
        Some(end)
    }
}


fn measure_span_for_note<'a>(
    score: &'a TranscribedScore,
    note_index: usize,
    note: &NoteEvent,
) -> Option<&'a scoreline_core::MeasureSpan> {
    let fallback = || {
        score
            .measures
            .iter()
            .rfind(|span| span.start_time <= note.start_time + 1e-9)
    };
    let Some(meta) = score.sheet.get(note_index) else {
        return fallback();
    };
    let page = meta.page as usize;
    let Some(page_data) = score.pages.get(page) else {
        return fallback();
    };
    let local_measures = &page_data.measures;
    let base: usize = score.pages[..page]
        .iter()
        .map(|page| page.measures.len())
        .sum();
    let Some(spans) = score.measures.get(base..base + local_measures.len()) else {
        return fallback();
    };
    let mut best: Option<&scoreline_core::MeasureSpan> = None;
    let mut best_distance = f64::INFINITY;
    for (local, span) in local_measures.iter().zip(spans.iter()) {
        if local.measure != meta.measure {
            continue;
        }
        let inside = note.start_time + 1e-6 >= span.start_time
            && note.start_time < span.start_time + span.duration.max(1e-9) - 1e-6;
        let distance = if inside {
            0.0
        } else {
            (note.start_time - span.start_time).abs()
        };
        if distance < best_distance {
            best_distance = distance;
            best = Some(span);
        }
    }
    best.or_else(fallback)
}

/// Hollow head test: the share of the head's own ink keys falling
/// inside the inner ellipse around its centre. Solid heads fill it;
/// hollow ones leave it white except where the ring crosses.
fn head_is_hollow(spot: &NoteSpot) -> bool {
    let rx = 0.45 * spot.half_w;
    let ry = 0.45 * spot.half_h;
    let area = std::f32::consts::PI * rx * ry;
    if area < 4.0 {
        return false;
    }
    let inside = spot
        .pixels
        .iter()
        .filter(|&&(x, y)| {
            let dx = (x as f32 - spot.x) / rx;
            let dy = (y as f32 - spot.y) / ry;
            dx * dx + dy * dy <= 1.0
        })
        .count();
    (inside as f32 / area) < HOLLOW_DENSITY
}

/// The gathered chord ink is hollow on staff-space radii: the
/// interior ellipse is fixed to the engraving's space, immune to how
/// far the gathering window's blob happens to spread.
fn chord_ink_is_hollow(strip: &SheetStrip, spot: &NoteSpot) -> bool {
    let Some(band) = band_of(strip, spot.x) else {
        return false;
    };
    let Some(rows) = strip.staff_rows.get(band) else {
        return false;
    };
    let Some(space) = rows
        .as_chunks::<5>()
        .0
        .first()
        .map(|staff| ((staff[4] - staff[0]) / 4.0).max(1.0))
    else {
        return false;
    };
    let rx = 0.42 * space;
    let ry = 0.30 * space;
    let area = std::f32::consts::PI * rx * ry;
    if area < 4.0 {
        return false;
    }
    let inside = spot
        .pixels
        .iter()
        .filter(|&&(x, y)| {
            let dx = (x as f32 - spot.x) / rx;
            let dy = (y as f32 - spot.y) / ry;
            dx * dx + dy * dy <= 1.0
        })
        .count();
    (inside as f32 / area) < CHORD_INK_HOLLOW_DENSITY
}

/// A compact ink blob just right of the head, clear of the staff
/// lines: an augmentation dot. The window reaches 0.8 spaces up as
/// well as down — a dot for a note sitting *on* a line is engraved in
/// the space above the line.
fn has_augmentation_dot(strip: &SheetStrip, spot: &NoteSpot) -> Option<bool> {
    let band = band_of(strip, spot.x)?;
    let rows = strip.staff_rows.get(band)?;
    let space = rows
        .as_chunks::<5>()
        .0
        .first()
        .map(|staff| ((staff[4] - staff[0]) / 4.0).max(1.0))?;
    let width = strip.width as i64;
    let height = strip.height as i64;
    let x0 = ((spot.x + spot.half_w + 0.15 * space) as i64).clamp(0, width - 1);
    let x1 = ((spot.x + spot.half_w + 0.95 * space) as i64).clamp(x0, width - 1);
    let y0 = ((spot.y - 0.8 * space) as i64).clamp(0, height - 1);
    let y1 = ((spot.y + 0.8 * space) as i64).clamp(y0, height - 1);
    let on_line_row = |y: i64| {
        rows.iter()
            .any(|&row| (y as f32 - row).abs() <= 1.5)
    };
    // One column of head margin: ink continuing left past the scan
    // marks a component as part of the head (its tilted tip reaches
    // past the blob's half-width) or of a stem or ledger attached to
    // it. A dot sits clear of all of that.
    let scan_x0 = x0 - 1;
    let mut ink = std::collections::BTreeSet::new();
    let mut window = 0_usize;
    for y in y0..=y1 {
        if on_line_row(y) {
            continue;
        }
        window += (x1 - scan_x0 + 1) as usize;
        for x in scan_x0..=x1 {
            if is_dark(strip, x, y) {
                ink.insert((x, y));
            }
        }
    }
    if window == 0 {
        return None;
    }
    // Components of the window ink, 8-connected. A dot is an
    // isolated one: small, a few pixels wide, with white between it
    // and the head mass. Anchored components (reaching the margin
    // column) are the head, its ledger, or its stem — never a dot.
    let mut dot = false;
    let mut seen: std::collections::BTreeSet<(i64, i64)> = std::collections::BTreeSet::new();
    for &seed in &ink {
        if !seen.insert(seed) {
            continue;
        }
        let mut component = vec![seed];
        let mut anchored = seed.0 == scan_x0;
        let mut max_run = 0_i64;
        let mut index = 0;
        while index < component.len() {
            let (x, y) = component[index];
            index += 1;
            for dx in -1..=1 {
                for dy in -1..=1 {
                    let neighbour = (x + dx, y + dy);
                    if ink.contains(&neighbour) && seen.insert(neighbour) {
                        anchored |= neighbour.0 == scan_x0;
                        component.push(neighbour);
                    }
                }
            }
        }
        // Longest horizontal run within the component: a dot runs a
        // few pixels; a beam, ledger, or head body runs wide.
        component.sort_unstable();
        let mut run = 0_i64;
        for pair in component.windows(2) {
            if pair[0].1 == pair[1].1 && pair[1].0 == pair[0].0 + 1 {
                run += 1;
            } else {
                max_run = max_run.max(run);
                run = 1;
            }
        }
        max_run = max_run.max(run);
        let width = max_run;
        // A dot is a few dark pixels in a compact blob; a head
        // fragment is wider than half a space, a stray speck smaller
        // than four.
        let min_pixels = ((window as f32) * 0.03) as usize;
        if !anchored
            && component.len() >= min_pixels.max(4)
            && component.len() <= (0.35 * space * space) as usize
            && width <= (0.45 * space) as i64
        {
            dot = true;
        }
    }
    Some(dot)
}

/// The band whose ink the strip x falls in: the measure box holding it.
fn band_of(strip: &SheetStrip, x: f32) -> Option<usize> {
    let index = strip
        .measures
        .binary_search_by(|box_| {
            if x < box_.x0 {
                std::cmp::Ordering::Greater
            } else if x >= box_.x1 {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .ok()?;
    Some(strip.measures[index].band)
}

fn is_dark(strip: &SheetStrip, x: i64, y: i64) -> bool {
    if x < 0 || y < 0 || x >= strip.width as i64 || y >= strip.height as i64 {
        return false;
    }
    let index = (y as usize * strip.width as usize + x as usize) * 4;
    let rgba = &strip.rgba;
    let (r, g, b) = (rgba[index], rgba[index + 1], rgba[index + 2]);
    (u16::from(r) + u16::from(g) + u16::from(b)) / 3 < INK_MEAN
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strip::MeasureBox;
    use image::{Rgba, RgbaImage};
    use scoreline_core::{MeasureSpan, SheetNoteMeta};
    use scoreline_pdf_input::{PageImage, PageTranscription};

    /// A one-staff fixture page: five staff lines (rows 10..50, space
    /// 10), barlines at 20 / 160 / 299 — two printed measures of 3/4.
    fn canvas(head_hollow: bool, dot: bool) -> RgbaImage {
        let mut canvas = RgbaImage::from_pixel(300, 60, Rgba([255, 255, 255, 255]));
        let paint = |canvas: &mut RgbaImage, x: i32, y: i32, dark: bool| {
            if (0..300).contains(&x) && (0..60).contains(&y) {
                let rgba = if dark {
                    Rgba([20, 20, 20, 255])
                } else {
                    Rgba([255, 255, 255, 255])
                };
                canvas.put_pixel(x as u32, y as u32, rgba);
            }
        };
        let ellipse = |canvas: &mut RgbaImage, cx: f32, cy: f32, rx: f32, ry: f32, dark: bool| {
            for y in -6..=6_i32 {
                for x in -8..=8_i32 {
                    let dx = x as f32 / rx;
                    let dy = y as f32 / ry;
                    if dx * dx + dy * dy <= 1.0 {
                        paint(canvas, cx as i32 + x, cy as i32 + y, dark);
                    }
                }
            }
        };
        for line in 0..5 {
            for x in 0..300 {
                paint(&mut canvas, x, 10 + line * 10, true);
            }
        }
        for x in [20_i32, 160, 299] {
            for y in 10..50 {
                paint(&mut canvas, x, y, true);
            }
        }
        // The notehead: a 13×9 ellipse in the first space (F4, row
        // 45 — off the staff lines, so a hollow head's white interior
        // can't cut a line); hollow clears a 7×5 interior (a printed
        // open head).
        ellipse(&mut canvas, 106.0, 45.0, 6.0, 4.0, true);
        if head_hollow {
            ellipse(&mut canvas, 106.0, 45.0, 3.0, 2.0, false);
        }
        // Augmentation dot: a small blob in the same space, just
        // right of the head.
        if dot {
            ellipse(&mut canvas, 116.0, 45.0, 1.5, 1.5, true);
        }
        canvas
    }

    fn score(canvas: RgbaImage, end_time: f64) -> TranscribedScore {
        let meta = SheetNoteMeta {
            page: 0,
            measure: 0,
            staff: 1,
            step: 3, // F4, the first space
            alter: 0,
            octave: 4,
            bottom_line_diatonic: 30, // bottom line = E4
            position_q: 0.0,
            measure_len_q: 3.0,
            orphan_tie_stop: false,
        };
        let span = |measure, start| MeasureSpan {
            measure,
            start_time: start,
            duration: 3.0,
            length_q: 3.0,
        };
        TranscribedScore {
            notes: vec![NoteEvent {
                pitch: 65,
                start_time: 0.0,
                end_time,
                velocity: 100,
                track: 0,
                instrument: None,
            }],
            sheet: vec![meta],
            pages: vec![PageTranscription {
                glyphs: Vec::new(),
                title: None,
                image: Some(PageImage {
                    width: 300,
                    height: 60,
                    rgba: canvas.into_raw(),
                }),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: vec![span(0, 0.0), span(1, 3.0)],
            }],
            measures: vec![span(0, 0.0), span(1, 3.0)],
            staves_per_system: 1,
        }
    }

    fn lit_origin(strip: &SheetStrip) -> NoteSpotOrigin {
        let spot = strip.notes[0].as_ref().expect("note placed on ink");
        assert!(!spot.pixels.is_empty(), "spot carries head pixels");
        spot.origin
    }

    #[test]
    fn a_dotted_hollow_head_holds_to_the_measure_end() {
        // oemer split the printed dotted half into a quarter: the
        // print (open head + dot) holds the whole 3/4 measure, and the
        // correction restores it before alignment.
        let (notes, strip) =
            notes_with_printed_durations(&score(canvas(true, true), 1.0), 1)
                .expect("fixture builds");
        assert!(matches!(
            lit_origin(&strip),
            NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk
        ));
        assert!(
            (notes[0].end_time - 3.0).abs() < 1e-9,
            "quarter corrected to the measure-length dotted half: {}",
            notes[0].end_time
        );
    }

    #[test]
    fn a_plain_hollow_head_holds_two_beats() {
        // An open head without a dot is a half note: two of the
        // measure's three beats.
        let (notes, strip) =
            notes_with_printed_durations(&score(canvas(true, false), 1.0), 1)
                .expect("fixture builds");
        assert!(matches!(
            lit_origin(&strip),
            NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk
        ));
        assert!(
            (notes[0].end_time - 2.0).abs() < 1e-9,
            "quarter corrected to a half: {}",
            notes[0].end_time
        );
    }

    #[test]
    fn a_filled_head_keeps_omrs_duration() {
        // A solid head says nothing against the transcription —
        // dotted quarters and ties make shortening untrustworthy, and
        // a filled head never lengthens.
        let (notes, strip) =
            notes_with_printed_durations(&score(canvas(false, true), 1.0), 1)
                .expect("fixture builds");
        assert!(matches!(
            lit_origin(&strip),
            NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk
        ));
        assert!((notes[0].end_time - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_printed_duration_never_shortens() {
        // The transcription already holds longer than the print says
        // (a tie oemer merged): the correction only ever lengthens.
        let (notes, _strip) =
            notes_with_printed_durations(&score(canvas(true, false), 2.5), 1)
                .expect("fixture builds");
        assert!((notes[0].end_time - 2.5).abs() < 1e-9);
    }

    /// A minimal one-band strip for the gathered-ink fixtures: paper
    /// with one measure box (x 20..160) and one staff (rows 10..50,
    /// space 10), plus whatever ink `paint` adds.
    fn chord_strip(paint: impl FnOnce(&mut RgbaImage)) -> SheetStrip {
        let mut canvas = RgbaImage::from_pixel(300, 60, Rgba([255, 255, 255, 255]));
        let paint_ink = |canvas: &mut RgbaImage, x: i32, y: i32| {
            if (0..300).contains(&x) && (0..60).contains(&y) {
                canvas.put_pixel(x as u32, y as u32, Rgba([20, 20, 20, 255]));
            }
        };
        for line in 0..5 {
            for x in 0..300 {
                paint_ink(&mut canvas, x, 10 + line * 10);
            }
        }
        paint(&mut canvas);
        SheetStrip {
            rgba: canvas.into_raw(),
            width: 300,
            height: 60,
            measures: vec![MeasureBox {
                measure: 0,
                x0: 20.0,
                x1: 160.0,
                score_start: 0.0,
                score_end: 3.0,
                band: 0,
            }],
            measure_runs: Vec::new(),
            notes: Vec::new(),
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 0,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 0,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: Vec::new(),
            staff_rows: vec![vec![10.0, 20.0, 30.0, 40.0, 50.0]],
            note_space: Vec::new(),
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        }
    }

    /// An open notehead's ring at (106, 45), the F4 space: the 13×9
    /// ellipse with a 9×6 interior cleared — what chord completion
    /// gathers for a member whose own column ink is a stacked ring.
    /// The cleared core matches a real engraved ring's (0.45×0.30
    /// staff spaces), so the space-scaled interior stays white.
    fn ring(paint: &mut RgbaImage) {
        for y in -4..=4_i32 {
            for x in -6..=6_i32 {
                let dx = x as f32 / 6.0;
                let dy = y as f32 / 4.0;
                if dx * dx + dy * dy <= 1.0 {
                    let inside = (x as f32 / 4.5).powi(2) + (y as f32 / 3.0).powi(2) <= 1.0;
                    if !inside {
                        let px = 106 + x;
                        let py = 45 + y;
                        if (0..300).contains(&px) && (0..60).contains(&py) {
                            paint.put_pixel(px as u32, py as u32, Rgba([20, 20, 20, 255]));
                        }
                    }
                }
            }
        }
    }

    /// The spot chord completion produces for the gathered ring:
    /// HeadInk-shaped extents, ChordInk origin.
    fn gathered_ring_spot(origin: NoteSpotOrigin) -> NoteSpot {
        let mut pixels = Vec::new();
        for y in 41..=49_i64 {
            for x in 100..=112_i64 {
                let dx = (x - 106) as f32 / 6.0;
                let dy = (y - 45) as f32 / 4.0;
                let inside = dx * dx + dy * dy <= 1.0;
                let core = ((x - 106) as f32 / 4.5).powi(2)
                    + ((y - 45) as f32 / 3.0).powi(2)
                    <= 1.0;
                if inside && !core {
                    pixels.push((x as i32, y as i32));
                }
            }
        }
        pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        NoteSpot {
            x: 106.0,
            y: 45.0,
            half_w: 6.0,
            half_h: 4.0,
            pixels,
            origin,
            track: 0,
        }
    }

    fn measure_score() -> TranscribedScore {
        let meta = SheetNoteMeta {
            page: 0,
            measure: 0,
            staff: 1,
            step: 3,
            alter: 0,
            octave: 4,
            bottom_line_diatonic: 30,
            position_q: 0.0,
            measure_len_q: 3.0,
            orphan_tie_stop: false,
        };
        let span = MeasureSpan {
            measure: 0,
            start_time: 0.0,
            duration: 3.0,
            length_q: 3.0,
        };
        TranscribedScore {
            notes: vec![NoteEvent {
                pitch: 65,
                start_time: 0.0,
                end_time: 1.0,
                velocity: 100,
                track: 0,
                instrument: None,
            }],
            sheet: vec![meta],
            pages: Vec::new(),
            measures: vec![span],
            staves_per_system: 1,
        }
    }

    #[test]
    fn gathered_chord_ink_with_a_dot_holds_the_measure_end() {
        // The m47 stack: completion gathers the mate's open dotted
        // head for a member oemer attached elsewhere. The gathered
        // ink reads hollow and carries the dot — the print's
        // dotted-half duration applies.
        let strip = chord_strip(|canvas| {
            ring(canvas);
            for y in 43..=47_i32 {
                for x in 115..=118_i32 {
                    canvas.put_pixel(x as u32, y as u32, Rgba([20, 20, 20, 255]));
                }
            }
        });
        let spot = gathered_ring_spot(NoteSpotOrigin::ChordInk);
        assert!(head_is_hollow(&spot));
        assert!(chord_ink_is_hollow(&strip, &spot));
        assert_eq!(has_augmentation_dot(&strip, &spot), Some(true));
        let score = measure_score();
        let end = printed_end(&score, &strip, &score.notes[0], &spot, 0);
        assert_eq!(end, Some(3.0), "dotted gather holds the whole measure");
        assert_eq!(score.notes[0].end_time, 1.0);
    }

    #[test]
    fn gathered_chord_ink_without_a_dot_holds_two_beats() {
        // The same stack, undotted: an open head is a half — two of
        // the measure's three beats (m47's upper voices).
        let strip = chord_strip(ring);
        let spot = gathered_ring_spot(NoteSpotOrigin::ChordInk);
        let score = measure_score();
        let end = printed_end(&score, &strip, &score.notes[0], &spot, 0);
        assert_eq!(end, Some(2.0), "undotted gather holds two beats");
    }

    #[test]
    fn dense_gathered_chord_ink_is_never_hollow() {
        // The m48 gather: ring fragments beside the neighbouring
        // FILLED quarter's edge — blob-relative reads hollow, but on
        // staff-space radii the interior is dense. The chord gate
        // refuses it: a filled quarter keeps oemer's duration.
        let mut pixels = gathered_ring_spot(NoteSpotOrigin::ChordInk).pixels;
        // The neighbour's filled edge: rows 43..47, columns 106..112.
        for y in 43..=47_i64 {
            for x in 106..=112_i64 {
                pixels.push((x as i32, y as i32));
            }
        }
        pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let strip = chord_strip(|canvas| {
            ring(canvas);
            for y in 43..=47_i32 {
                for x in 106..=112_i32 {
                    canvas.put_pixel(x as u32, y as u32, Rgba([20, 20, 20, 255]));
                }
            }
        });
        let spot = NoteSpot {
            x: 106.0,
            y: 45.0,
            half_w: 6.0,
            half_h: 4.0,
            pixels,
            origin: NoteSpotOrigin::ChordInk,
            track: 0,
        };
        assert!(!chord_ink_is_hollow(&strip, &spot), "dense interior");
        let score = measure_score();
        assert_eq!(printed_end(&score, &strip, &score.notes[0], &spot, 0), None);
    }

    fn recovery_strip(heads: Vec<crate::ink::Head>) -> SheetStrip {
        let mut strip = chord_strip(|_| {});
        strip.notes = vec![Some(NoteSpot {
            x: 40.0,
            y: 45.0,
            half_w: 6.0,
            half_h: 4.0,
            pixels: vec![(39, 44), (40, 44), (41, 44), (40, 45)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        })];
        strip.note_space = vec![Some(10.0)];
        strip.unmatched_heads = heads.iter().filter(|head| !head.matched).count();
        strip.heads_matched = heads.iter().filter(|head| head.matched).count();
        strip.heads = heads;
        strip
    }

    fn recovery_head(cx: f32, cy: f32) -> crate::ink::Head {
        let mut pixels = Vec::new();
        for dy in -1..=1 {
            for dx in -2..=1 {
                pixels.push((cx as i32 + dx, cy as i32 + dy));
            }
        }
        crate::ink::Head {
            object_index: 0,
            pixels,
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched: false,
        }
    }

    #[test]
    fn dropped_beamed_run_is_recovered_before_alignment() {
        // Two printed heads the OMR dropped sit beside each other in a
        // played measure (a dropped beamed run). Recovery adds them as
        // real notes at the printed columns, with pitches read from the
        // staff rows, and marks the heads matched so the ghost pass
        // doesn't light them twice.
        let mut strip = recovery_strip(vec![
            recovery_head(90.0, 45.0),
            recovery_head(120.0, 40.0),
        ]);
        let mut score = measure_score();
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 3, "both dropped heads become notes");
        assert_eq!(score.sheet.len(), 3);
        assert_eq!(strip.notes.len(), 3, "spots stay 1:1 with the score");
        assert_eq!(strip.note_space.len(), 3);
        assert_eq!(strip.unmatched_heads, 0);
        assert!(strip.heads.iter().all(|head| head.matched));
        assert_eq!(score.notes[1].pitch, 65, "first head sits on F4");
        assert!((score.notes[1].start_time - 1.5).abs() < 0.02);
        assert!(score.notes[1].end_time > score.notes[1].start_time + 0.03);
        assert_eq!(score.notes[2].pitch, 67, "second head sits on G4");
        assert!((score.notes[2].start_time - 2.14).abs() < 0.02);
        assert!((score.notes[2].end_time - 3.0).abs() < 1e-9);
    }

    #[test]
    fn a_tie_continuation_head_is_not_recovered_as_a_new_attack() {
        // Two printed tie-stop heads on the same pitch row while the
        // held note (pitch 65, 0..2.5s) still sounds are continuations
        // of that note, not a dropped beamed run: once a printed tie
        // arc actually bridges the heads, recovery must leave them for
        // the tie-continuation claim instead of inventing fresh
        // attacks at the later columns.
        let heads: Vec<_> = [106.0_f32, 128.0]
            .into_iter()
            .map(|x| recovery_head(x, 45.0))
            .collect();
        let mut strip = recovery_strip(heads);
        // The printed tie curve spanning from the held head to the
        // tie stops, clear of the staff lines at rows 40 and 50.
        let width = strip.width as usize;
        for x in 46..=122_usize {
            for y in [43_usize, 44] {
                let index = (y * width + x) * 4;
                strip.rgba[index] = 20;
                strip.rgba[index + 1] = 20;
                strip.rgba[index + 2] = 20;
                strip.rgba[index + 3] = 255;
            }
        }
        let mut score = measure_score();
        score.notes[0].end_time = 2.5;
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 1, "tie continuation stays merged");
        assert_eq!(strip.notes.len(), 1, "no spots invented for continuations");
        assert_eq!(strip.unmatched_heads, 2);
        assert!(strip.heads.iter().all(|head| !head.matched));
    }

    #[test]
    fn a_tie_stop_at_the_release_boundary_is_not_recovered_as_a_new_attack() {
        // The fraction clock can put a printed tie-stop head a hair
        // before its held note's end (inside the release-boundary
        // margin). A real tie curve still marks it as a continuation,
        // not a fresh attack at the boundary (the 12:42 column).
        let mut strip = recovery_strip(vec![recovery_head(106.0, 45.0)]);
        let width = strip.width as usize;
        for x in 46..=122_usize {
            for y in [43_usize, 44] {
                let index = (y * width + x) * 4;
                strip.rgba[index] = 20;
                strip.rgba[index + 1] = 20;
                strip.rgba[index + 2] = 20;
                strip.rgba[index + 3] = 255;
            }
        }
        let mut score = measure_score();
        score.notes[0].end_time = 1.9;
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 1, "tie stop stays merged");
        assert_eq!(strip.notes.len(), 1, "no spot invented for the tie stop");
        assert_eq!(strip.unmatched_heads, 1);
        assert!(!strip.heads[0].matched);
    }

    #[test]
    fn a_tie_between_recovered_heads_extends_the_held_note_instead_of_adding_the_stop() {
        // The 12:14 measure: the OMR dropped a beamed bass run, and
        // its last two same-pitch heads are joined by a printed tie
        // (a C3 eighth tied to a C3 quarter). Recovering both as fresh
        // attacks re-lights the tie's stop head as if the held note
        // were struck again, and steals the next measure's onset.
        // With the printed tie arc bridging them, only the tie's start
        // is recovered; the stop stays unclaimed for the layer's
        // tie-continuation claim, and the held note's window runs
        // through the whole tied duration.
        let mut head_a = recovery_head(106.0, 45.0);
        head_a.cx = 106.0;
        let mut strip = recovery_strip(vec![head_a, recovery_head(128.0, 45.0)]);
        let width = strip.width as usize;
        for x in 46..=124_usize {
            for y in [43_usize, 44] {
                let index = (y * width + x) * 4;
                strip.rgba[index] = 20;
                strip.rgba[index + 1] = 20;
                strip.rgba[index + 2] = 20;
                strip.rgba[index + 3] = 255;
            }
        }
        let mut score = measure_score();
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 2, "only the tie's start becomes a note");
        assert_eq!(score.sheet.len(), 2);
        assert_eq!(strip.notes.len(), 2, "spots stay 1:1 with the score");
        assert_eq!(strip.unmatched_heads, 1, "the tie stop stays for the layer claim");
        assert!(strip.heads[0].matched, "tie start head is recovered");
        assert!(!strip.heads[1].matched, "tie stop head is not lit as a fresh attack");
        let held = &score.notes[1];
        assert_eq!(held.pitch, 65, "recovered head sits on F4");
        assert!(
            (held.start_time - 1.843).abs() < 0.02,
            "tie start at its printed column: {}",
            held.start_time
        );
        assert!(
            (held.end_time - 3.0).abs() < 1e-9,
            "tie start holds through the tie stop to the measure end: {}",
            held.end_time
        );
    }

    #[test]
    fn a_recovered_chord_member_snaps_to_its_mates_printed_onset() {
        // The 09:45? chord: a printed chord member the OMR dropped is
        // detected slightly right of its mates by the box-fraction
        // clock. Its raw projection lands 0.21 s late; it must snap to
        // the existing mate's printed onset so the alignment sees one
        // chord group at the column's true attack.
        let mut head = recovery_head(100.0, 45.0);
        head.kind = crate::ink::HeadKind::Filled;
        let mut strip = recovery_strip(vec![head]);
        let mate_spot = NoteSpot {
            x: 100.0,
            y: 15.0,
            half_w: 6.0,
            half_h: 4.0,
            pixels: vec![(99, 14), (100, 14), (101, 14)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        strip.notes.push(Some(mate_spot));
        strip.note_space.push(Some(10.0));
        let mut score = measure_score();
        score.notes[0].end_time = 1.0;
        score.notes.push(NoteEvent {
            pitch: 65,
            start_time: 1.5,
            end_time: 3.0,
            velocity: 100,
            track: 0,
            instrument: None,
        });
        let mut mate_meta = score.sheet[0].clone();
        mate_meta.position_q = 1.5;
        score.sheet.push(mate_meta);
        recover_omitted_heads(&mut score, &mut strip);
        let recovered = score
            .notes
            .iter()
            .filter(|note| note.start_time > 1.0 && note.start_time < 2.5)
            .min_by(|a, b| {
                (a.start_time - 1.5)
                    .abs()
                    .partial_cmp(&(b.start_time - 1.5).abs())
                    .unwrap()
            })
            .expect("recovered note");
        assert_eq!(recovered.pitch, 65);
        assert!(
            (recovered.start_time - 1.5).abs() < 1e-9,
            "recovered chord member snaps to mate onset, got {}",
            recovered.start_time
        );
    }

    #[test]
    fn a_printed_tie_between_consecutive_omr_notes_folds_into_one_hold() {
        // The 22:44 tie: OMR emitted two contiguous same-pitch notes
        // without tie flags, but the print draws the tie arc between
        // their heads. Left as two attacks, the stop lights between
        // its neighbours; it must fold into the start note's hold.
        let mut strip = chord_strip(|canvas| {
            for x in 63..=106_i32 {
                canvas.put_pixel(x as u32, 45, Rgba([20, 20, 20, 255]));
            }
        });
        let spot = |x: f32, min: i32, max: i32| NoteSpot {
            x,
            y: 45.0,
            half_w: 4.0,
            half_h: 4.0,
            pixels: (min..=max).map(|px| (px, 45)).collect(),
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        strip.notes = vec![Some(spot(60.0, 56, 62)), Some(spot(110.0, 104, 110))];
        strip.note_space = vec![Some(10.0), Some(10.0)];
        let mut score = measure_score();
        score.notes = vec![
            NoteEvent {
                pitch: 65,
                start_time: 0.0,
                end_time: 1.0,
                velocity: 100,
                track: 0,
                instrument: None,
            },
            NoteEvent {
                pitch: 65,
                start_time: 1.0,
                end_time: 2.0,
                velocity: 100,
                track: 0,
                instrument: None,
            },
        ];
        let meta = score.sheet[0].clone();
        score.sheet.push(meta);
        merge_printed_ties(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 1, "tie folds into one held note");
        assert_eq!(score.sheet.len(), 1);
        assert_eq!(strip.notes.len(), 1);
        assert_eq!(strip.note_space.len(), 1);
        assert!((score.notes[0].end_time - 2.0).abs() < 1e-9);
        assert!((score.notes[0].start_time - 0.0).abs() < 1e-9);

        // No printed tie arc: the same-pitch repeat stays two attacks.
        let strip_no_arc = chord_strip(|_| {});
        let mut strip = strip_no_arc;
        strip.notes = vec![Some(spot(60.0, 56, 62)), Some(spot(110.0, 104, 110))];
        strip.note_space = vec![Some(10.0), Some(10.0)];
        let mut score = measure_score();
        score.notes = vec![
            NoteEvent {
                pitch: 65,
                start_time: 0.0,
                end_time: 1.0,
                velocity: 100,
                track: 0,
                instrument: None,
            },
            NoteEvent {
                pitch: 65,
                start_time: 1.0,
                end_time: 2.0,
                velocity: 100,
                track: 0,
                instrument: None,
            },
        ];
        let meta = score.sheet[0].clone();
        score.sheet.push(meta);
        merge_printed_ties(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 2, "beamed repeat without tie stays");
        assert_eq!(strip.notes.len(), 2);
    }

    #[test]
    fn a_repeated_pitch_recovered_pair_without_a_tie_arc_stays_two_attacks() {
        // Same shape without a printed tie curve: two same-pitch
        // dropped heads are ordinary repeated attacks and both must
        // be recovered.
        let mut strip = recovery_strip(vec![
            recovery_head(106.0, 45.0),
            recovery_head(128.0, 45.0),
        ]);
        let mut score = measure_score();
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 3, "both repeated heads become notes");
        assert_eq!(strip.notes.len(), 3);
        assert!(strip.heads.iter().all(|head| head.matched));
        assert_eq!(score.notes[1].pitch, 65);
        assert_eq!(score.notes[2].pitch, 65);
        assert!(
            (score.notes[1].end_time - score.notes[2].start_time).abs() < 1e-9,
            "the first attack ends at the second's onset"
        );
        assert!((score.notes[2].end_time - 3.0).abs() < 1e-9);
    }

    #[test]
    fn a_false_tie_chord_member_is_recovered_and_splits_the_held_note() {
        // The 11:33 chord: the OMR parser read the preceding eighth
        // note's stem flag as a tie and merged its F5 window through
        // the following half-note chord, leaving the chord's F5 head
        // dark while the earlier F5 lit. With no printed tie curve
        // bridging the heads, recovery must treat the chord head as a
        // new attack at the chord's onset and shorten the held note.
        let mut head = recovery_head(100.0, 45.0);
        head.kind = crate::ink::HeadKind::Hollow;
        let mut strip = recovery_strip(vec![head]);
        // An existing chord mate on the same printed column. Its staff
        // row is far enough above the recovered head that orphan
        // adoption's radius does not cover it.
        let mate_spot = NoteSpot {
            x: 100.0,
            y: 15.0,
            half_w: 6.0,
            half_h: 4.0,
            pixels: vec![(99, 14), (100, 14)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        strip.notes.push(Some(mate_spot));
        strip.note_space.push(Some(10.0));
        let mut score = measure_score();
        score.notes[0].end_time = 2.5;
        score.notes.push(NoteEvent {
            pitch: 76,
            start_time: 1.5,
            end_time: 3.0,
            velocity: 100,
            track: 0,
            instrument: None,
        });
        let mut mate_meta = score.sheet[0].clone();
        mate_meta.step = 2; // E5
        mate_meta.octave = 5;
        mate_meta.position_q = 1.5;
        score.sheet.push(mate_meta);
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 3, "the chord's F5 becomes a note");
        assert_eq!(score.sheet.len(), 3);
        assert_eq!(strip.notes.len(), 3, "spots stay 1:1 with the score");
        assert_eq!(strip.note_space.len(), 3);
        assert!(strip.heads.iter().all(|head| head.matched));
        let held = &score.notes[0];
        assert_eq!(held.pitch, 65);
        assert!(
            (held.end_time - 1.5).abs() < 1e-9,
            "held note ends at the chord onset: {}",
            held.end_time
        );
        let recovered = score
            .notes
            .iter()
            .find(|note| note.start_time > 1.0 && note.pitch == 65)
            .expect("recovered chord F4");
        assert_eq!(recovered.pitch, 65, "chord head reads F4");
        assert!(
            (recovered.start_time - 1.5).abs() < 1e-9,
            "recovered at the chord's printed onset: {}",
            recovered.start_time
        );
        assert!(recovered.end_time > recovered.start_time + 1.0);
    }

    #[test]
    fn a_dropped_run_starting_at_a_release_boundary_is_recovered_not_a_tie() {
        // The medley's 192.89 s measure: a beamed G5-E5-G5 run the OMR
        // dropped entirely begins right where the previous dotted G5
        // chord releases. The first head's column maps a hair before
        // that release boundary (engraving error), so the old
        // "inside the held span" test mistook it for a tie stop and
        // left the first note of the run dark. A dropped run's head
        // at the boundary is a new attack and must be recovered with
        // its beamed neighbours.
        let mut strip = recovery_strip(vec![
            recovery_head(106.0, 45.0),
            recovery_head(128.0, 40.0),
        ]);
        let mut score = measure_score();
        // The existing F4 holds until ~x108.7 (1.9 s); the new head's
        // column maps to ~1.843 s — inside the span by less than half
        // a staff space, i.e. at the release boundary.
        score.notes[0].end_time = 1.9;
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 3, "both dropped heads become notes");
        assert_eq!(score.notes[1].pitch, 65, "first head sits on F4");
        assert!(
            (score.notes[1].start_time - 1.843).abs() < 0.02,
            "recovered at its printed boundary column: {}",
            score.notes[1].start_time
        );
        assert_eq!(score.notes[2].pitch, 67, "second head sits on G4");
        assert!(strip.heads.iter().all(|head| head.matched));
    }

    #[test]
    fn a_repeated_pitch_run_starting_inside_the_held_span_is_recovered_at_release() {
        // The 205.26 s beamed E5-D5-G4 run: the OMR dropped all three
        // heads, and the first E5 repeats the held E5 chord's pitch.
        // The box fraction maps its column to ~1.84 s — inside the
        // held note's 0..2.0 s span by more than half a space because
        // the engraving's lead-in margin skews the measure — so the
        // tie guard must recognize the dropped melodic run beside it,
        // recover it at the release boundary (not overlapping the
        // held note), and leave true tie stops alone.
        let mut strip = recovery_strip(vec![
            recovery_head(106.0, 45.0),
            recovery_head(130.0, 40.0),
        ]);
        let mut score = measure_score();
        score.notes[0].end_time = 2.0;
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 3, "dropped run heads become notes");
        assert_eq!(score.notes[1].pitch, 65, "first head repeats the held pitch");
        assert!(
            (score.notes[1].start_time - 2.0).abs() < 1e-9,
            "snapped to the held note's release: {}",
            score.notes[1].start_time
        );
        assert_eq!(score.notes[2].pitch, 67, "second head steps down the staff");
        assert!(strip.heads.iter().all(|head| head.matched));
    }

    #[test]
    fn a_dropped_head_beside_a_print_only_spot_in_the_measure_is_recovered() {
        // The 12:10 measure: the OMR read the printed 4/4 glyph as its
        // only note, and that phantom note is later dropped, leaving
        // the measure's box with no proven spot at all. The printed
        // heads must still recover when a head sits within reach of a
        // claimed spot in the measure (the existing run's last note),
        // even if the OMR spot itself proved no ink.
        let mut strip = recovery_strip(vec![recovery_head(95.0, 45.0)]);
        let spot = strip.notes[0].as_mut().expect("fixture spot");
        spot.pixels.clear();
        spot.origin = NoteSpotOrigin::Prediction;
        let mut score = measure_score();
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 2, "the dropped head becomes a note");
        assert_eq!(strip.notes.len(), 2, "spots stay 1:1 with the score");
        assert_eq!(strip.notes[1].as_ref().map(|spot| spot.x), Some(95.0));
        assert!(strip.heads[0].matched);
    }

    #[test]
    fn an_isolated_stray_head_is_not_recovered_into_the_score() {
        // One lone ink detection with no same-run neighbour is not
        // evidence of a dropped beamed figure; leave it to the ghost
        // pass rather than inventing a score note.
        let mut strip = recovery_strip(vec![recovery_head(120.0, 40.0)]);
        let mut score = measure_score();
        recover_omitted_heads(&mut score, &mut strip);
        assert_eq!(score.notes.len(), 1, "no note invented from a stray head");
        assert_eq!(strip.notes.len(), 1);
        assert_eq!(strip.unmatched_heads, 1);
        assert!(!strip.heads[0].matched);
    }
}
