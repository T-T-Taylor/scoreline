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

use scoreline_core::NoteEvent;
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
    for (index, note) in notes.iter_mut().enumerate() {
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
        let printed_end = match printed_end(score, &strip, note, spot, index) {
            Some(end) => end,
            None => continue,
        };
        if printed_end > note.end_time + 1e-6 {
            note.end_time = printed_end;
        }
    }
    Ok((notes, strip))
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
}
