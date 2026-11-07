//! The staff strip: page systems re-flowed into one long horizontal
//! line, plus the pixel geometry of every measure and note on it.
//!
//! Each detected system is cropped from its page image, rescaled to one
//! uniform band height (the median band height — so most systems are
//! copied 1:1 and none is distorted more than its neighbors), and
//! blitted left-to-right. Measure and note positions are carried along
//! in strip pixels, so the scroll layer and the highlight layer share
//! one coordinate system.
//!
//! The one convention the geometry trusts: systems hold whole measures
//! in order, one measure per barline gap. A missed barline shifts the
//! ids of every later measure on that page — [`SheetStrip::skipped_notes`]
//! and the probe example make such misses visible instead of silent.

use image::{imageops, Rgba, RgbaImage};

use scoreline_core::SheetNoteMeta;
use scoreline_pdf_input::{PageImage, TranscribedScore};

use crate::detect::{detect_systems, lead_in_end, Staff, System};

/// What the strip builder can fail with.
#[derive(Debug, thiserror::Error)]
pub enum SheetError {
    /// No staff systems were detected on any page — usually a DPI far
    /// from print resolution or a non-musical PDF.
    #[error("no staff systems detected on any page (bad DPI, or not sheet music?)")]
    NoSystems,
    /// A page has no pixels: [`transcribe_score`] was bypassed (its
    /// notes-only sibling [`pdf_to_notes`] drops images).
    #[error(
        "page {0} has no image — build the strip from transcribe_score(), not pdf_to_notes()"
    )]
    MissingPageImage(usize),
}

/// One measure box on the strip, in strip pixels — a *segment* of a
/// measure when oemer merged printed measures into one (a 9-quarter
/// measure spanning three printed boxes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureBox {
    /// Global measure id this box belongs to (matches
    /// `MeasureSpan::measure` on the transcribed score's merged
    /// measure list).
    pub measure: u32,
    /// Left edge — the barline the box starts after.
    pub x0: f32,
    /// Right edge — the barline the box ends at.
    pub x1: f32,
    /// Score-clock time where this box's ink begins sounding (this
    /// segment's start, not the whole measure's).
    pub score_start: f64,
    /// Score-clock time where this box's segment ends.
    pub score_end: f64,
}

/// One measure's box run on the strip: where its printed span lives
/// and which system holds it. Note placement interpolates across the
/// run by beat fraction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureRun {
    /// Global measure id.
    pub measure: u32,
    /// Index of the holding system within its page.
    pub system: usize,
    /// Run extent in strip pixels (`x0` of the first box, `x1` of the
    /// last; equal when the measure got no box of its own — its notes
    /// collapse onto the shared barline).
    pub x0: f32,
    pub x1: f32,
}

/// One note's highlight anchor on the strip, in strip pixels: the
/// notehead's center and the half-size of its recolor box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoteSpot {
    /// Notehead center, strip x.
    pub x: f32,
    /// Notehead center, strip y.
    pub y: f32,
    /// Recolor-box half width.
    pub half_w: f32,
    /// Recolor-box half height.
    pub half_h: f32,
    /// Source track (for the highlight color).
    pub track: u16,
}

/// The finished strip: one long row of band systems with the pixel
/// geometry of everything that scrolls across it.
#[derive(Debug, Clone, PartialEq)]
pub struct SheetStrip {
    /// RGBA8 pixels, `width × height × 4`, opaque paper.
    pub rgba: Vec<u8>,
    /// Strip width, px.
    pub width: u32,
    /// Strip height (the uniform band height), px.
    pub height: u32,
    /// Every measure box segment, left-to-right — the scroll anchors,
    /// each carrying its score-time window.
    pub measures: Vec<MeasureBox>,
    /// One run per score measure (same order/ids as the merged
    /// measure list): where that measure's boxes live on the strip.
    pub measure_runs: Vec<MeasureRun>,
    /// Per input [`SheetNoteMeta`] (1:1 with the transcribed score's
    /// `sheet` list): the note's spot, or `None` when detection
    /// couldn't place its measure.
    pub notes: Vec<Option<NoteSpot>>,
    /// How many notes found no measure box (detection misses).
    pub skipped_notes: usize,
    /// Spots whose recolor box was snapped onto actual notehead ink.
    pub ink_snapped: usize,
    /// Spots with no usable ink near the prediction (they keep a
    /// tightened prediction box).
    pub inkless_notes: usize,
}

/// Where one system's band landed on the strip. Systems are indexed
/// globally: page by page, in detection order within the page.
#[derive(Debug, Clone, Copy)]
struct Placement {
    /// Strip x of the band's left edge.
    x_offset: f32,
    /// First band row (page image y the band was cropped from).
    band_top: f32,
    /// Band px → strip px, horizontally.
    sx: f32,
    /// Band px → strip px, vertically.
    sy: f32,
}

/// White margins flanking the paper and separating consecutive systems,
/// in strip pixels.
const MARGIN: u32 = 24;

/// Dark-ink threshold for the notehead snap: a channel average below
/// this counts as ink.
const SNAP_INK_AVERAGE: i32 = 150;
/// Search window around the predicted position, in staff spaces
/// (half-width each way / half-height each way): far enough to catch
/// OMR/beat-fraction drift, tight enough not to reach the neighbour
/// chord.
const SNAP_WINDOW_WIDTH_SPACES: f32 = 2.6;
const SNAP_WINDOW_HEIGHT_SPACES: f32 = 3.0;
/// Ink runs longer than this are staff lines or beams, in staff spaces.
const SNAP_LINE_RUN_WIDTH_SPACES: f32 = 3.0;
/// Ink runs taller than this are barlines or stems, in staff spaces.
const SNAP_LINE_RUN_HEIGHT_SPACES: f32 = 2.5;
/// A snapped box grows from the blob's bounds by this factor, clamped
/// to notehead scale.
const SNAP_BOX_GROW: f32 = 1.25;
/// Tightened fallback box when no usable ink sits near the prediction
/// (the old 1.1/1.6 boxes recolored staff lines and neighbours).
const FALLBACK_HALF_WIDTH_SPACES: f32 = 1.0;
const FALLBACK_HALF_HEIGHT_SPACES: f32 = 0.9;

/// Builds the strip from a fully transcribed score.
pub fn build_strip(
    score: &TranscribedScore,
    staves_per_system: usize,
) -> Result<SheetStrip, SheetError> {
    // Detect systems on every page up front: the uniform band height
    // needs all of them.
    let mut page_systems: Vec<Vec<System>> = Vec::with_capacity(score.pages.len());
    let mut band_rows: Vec<f32> = Vec::new();
    for (page, transcription) in score.pages.iter().enumerate() {
        let image = transcription
            .image
            .as_ref()
            .ok_or(SheetError::MissingPageImage(page))?;
        let systems = detect_systems(image, staves_per_system);
        band_rows.extend(systems.iter().map(|s| s.band_bottom - s.band_top));
        page_systems.push(systems);
    }
    if page_systems.iter().all(|systems| systems.is_empty()) {
        return Err(SheetError::NoSystems);
    }

    // Pass 1: slice every system's band, rescale to the uniform height,
    // and lay out the placements left to right.
    let band_height = median(&band_rows).unwrap_or(200.0).round().max(60.0) as u32;
    let mut bands: Vec<RgbaImage> = Vec::new();
    let mut placements: Vec<Placement> = Vec::new();
    let mut total_width = MARGIN * 2;
    for (page, systems) in page_systems.iter().enumerate() {
        let image = score.pages[page].image.as_ref().expect("checked above");
        for system in systems.iter() {
            let y0 = (system.band_top.round() as i64).clamp(0, i64::from(image.height) - 1) as u32;
            let y1 = (system.band_bottom.round() as i64)
                .clamp(i64::from(y0) + 1, i64::from(image.height)) as u32;
            let band = band_slice(image, y0, y1 - y0);
            let sy = band_height as f32 / (y1 - y0) as f32;
            let sx = sy; // uniform aspect: bands keep their engraved shape
            let scaled_width = ((band.width() as f32 * sx).round() as u32).max(1);
            let resized =
                imageops::resize(&band, scaled_width, band_height, imageops::FilterType::Triangle);
            placements.push(Placement {
                x_offset: total_width as f32,
                band_top: system.band_top,
                sx,
                sy,
            });
            total_width += scaled_width + MARGIN;
            bands.push(resized);
        }
    }

    // Pass 2: blit.
    let mut canvas = RgbaImage::from_pixel(total_width, band_height, Rgba([255, 255, 255, 255]));
    for (band, placement) in bands.iter().zip(&placements) {
        imageops::overlay(&mut canvas, band, placement.x_offset.round() as i64, 0);
    }

    // Pass 3: measure boxes reconciled with the score's measures.
    //
    // Detection boxes are geometry ground truth; oemer's measures are
    // time ground truth. The counts disagree because oemer merges
    // printed measures when it can't see a barline (a 9-quarter entry
    // spanning three printed boxes), so each page's boxes are
    // distributed across that page's measures proportionally to
    // measure duration, and every box inherits its segment's
    // score-time window. Scroll anchors stay consistent with the note
    // clock even where a barline was missed.
    let mut measures: Vec<MeasureBox> = Vec::new();
    let mut measure_runs: Vec<MeasureRun> = Vec::new();
    let mut measure_offsets: Vec<u32> = Vec::with_capacity(score.pages.len() + 1);
    let mut measure_offset = 0_u32;
    let mut span_base = 0_usize;
    let mut placement_base = 0_usize;
    for (page, systems) in page_systems.iter().enumerate() {
        measure_offsets.push(measure_offset);
        // Time windows come from the score's global measure table: the
        // per-page lists restart at 0:00 on every page (their documented
        // contract), which would wind the scroll clock back to each
        // page's first measure at every page turn. Pages own contiguous
        // ids in the global table, so each page slices out its run.
        let span_count = score.pages[page].measures.len();
        let spans = &score.measures[span_base..span_base + span_count];
        span_base += span_count;

        // Page-local box geometry (strip pixels) and each box's system.
        // The system's first box is inset past the clef–key–time
        // lead-in, so its notes spread from the first notehead's
        // neighborhood instead of the brace.
        let image = score.pages[page].image.as_ref().expect("checked above");
        let mut boxes: Vec<(f32, f32)> = Vec::new();
        let mut system_of: Vec<usize> = Vec::new();
        for (system_index, system) in systems.iter().enumerate() {
            let placement = &placements[placement_base + system_index];
            for (box_index, (left, right)) in system.measure_boxes().into_iter().enumerate() {
                let mut left_page = left;
                if box_index == 0 {
                    // Page coords in, page coords out; scaled below.
                    left_page = lead_in_end(image, system, left, right);
                }
                boxes.push((
                    placement.x_offset + left_page * placement.sx,
                    placement.x_offset + right * placement.sx,
                ));
                system_of.push(system_index);
            }
        }
        let count = boxes.len();

        // Box boundaries per measure: proportional to measure duration,
        // monotone, and the last measure always runs to the page's
        // final box. Each measure claims at least one box when any
        // remain — a short pickup measure rounds to zero boxes
        // otherwise, and its notes collapse onto the system's brace.
        let total: f64 = spans.iter().map(|span| span.duration).sum();
        let mut boundary: Vec<usize> = Vec::with_capacity(spans.len() + 1);
        let mut cum = 0.0_f64;
        boundary.push(0);
        for span in spans {
            cum += span.duration;
            let next = if total > 0.0 {
                (cum / total * count as f64).round() as usize
            } else {
                ((boundary.len() as f64) / spans.len().max(1) as f64 * count as f64).round()
                    as usize
            };
            let previous = *boundary.last().expect("seeded");
            boundary.push((next.max(previous + 1)).min(count));
        }
        if let Some(last) = boundary.last_mut() {
            *last = count;
        }

        for (local, span) in spans.iter().enumerate() {
            let (first, last) = (boundary[local], boundary[local + 1]);
            let (run_x0, run_x1) = if first < last {
                (boxes[first].0, boxes[last - 1].1)
            } else if first < count {
                // No box of its own: collapse onto the shared barline.
                (boxes[first].0, boxes[first].0)
            } else {
                boxes.last().map_or((0.0, 0.0), |box_| (box_.1, box_.1))
            };
            measure_runs.push(MeasureRun {
                measure: span.measure,
                system: system_of.get(first).copied().unwrap_or(0),
                x0: run_x0,
                x1: run_x1,
            });

            // The measure's boxes, each carrying its slice of the
            // measure's score-time window, weighted by box width.
            if first < last {
                let run_width: f32 =
                    boxes[first..last].iter().map(|(x0, x1)| x1 - x0).sum();
                let mut before = 0.0_f32;
                for (x0, x1) in &boxes[first..last] {
                    let width = x1 - x0;
                    let f0 = if run_width > 0.0 { before / run_width } else { 0.0 };
                    before += width;
                    let f1 = if run_width > 0.0 { before / run_width } else { 1.0 };
                    measures.push(MeasureBox {
                        measure: span.measure,
                        x0: *x0,
                        x1: *x1,
                        score_start: span.start_time + f64::from(f0) * span.duration,
                        score_end: span.start_time + f64::from(f1) * span.duration,
                    });
                }
            }
        }

        measure_offset += spans.len() as u32;
        placement_base += systems.len();
    }
    measure_offsets.push(measure_offset);

    // Pass 4: note spots. Each predicted spot snaps onto the notehead
    // ink itself when ink is nearby — the raw prediction (OMR pitch
    // row + linear beat-fraction x) drifts enough to miss the
    // notehead or straddle a staff line.
    let mut notes: Vec<Option<NoteSpot>> = Vec::with_capacity(score.sheet.len());
    let mut skipped = 0_usize;
    let mut ink_snapped = 0_usize;
    let mut inkless = 0_usize;
    for (index, meta) in score.sheet.iter().enumerate() {
        let spot = place_note(
            meta,
            &measure_runs,
            &page_systems,
            &placements,
            &measure_offsets,
        )
        .map(|(x, y, space)| {
            let snap = snap_spot_to_ink(&canvas, x, y, space);
            let (sx, sy, half_w, half_h) = snap.unwrap_or((
                x,
                y,
                space * FALLBACK_HALF_WIDTH_SPACES,
                space * FALLBACK_HALF_HEIGHT_SPACES,
            ));
            if snap.is_some() {
                ink_snapped += 1;
            } else {
                inkless += 1;
            }
            NoteSpot {
                x: sx,
                y: sy,
                half_w,
                half_h,
                track: score.notes.get(index).map_or(0, |note| note.track),
            }
        });
        if spot.is_none() {
            skipped += 1;
        }
        notes.push(spot);
    }

    Ok(SheetStrip {
        rgba: canvas.into_raw(),
        width: total_width,
        height: band_height,
        measures,
        measure_runs,
        notes,
        skipped_notes: skipped,
        ink_snapped,
        inkless_notes: inkless,
    })
}

/// Resolves one note's strip pixels: its measure's run gives x (beat
/// fraction across the run — merged measures span several boxes), the
/// holding system gives y. Returns `(x, y, scaled staff space)` or
/// `None` when the measure got no run (page without reconciliation).
fn place_note(
    meta: &SheetNoteMeta,
    runs: &[MeasureRun],
    page_systems: &[Vec<System>],
    placements: &[Placement],
    measure_offsets: &[u32],
) -> Option<(f32, f32, f32)> {
    let page = meta.page as usize;
    let id = measure_offsets.get(page).copied()? + meta.measure;
    let run = runs
        .binary_search_by(|run| run.measure.cmp(&id))
        .ok()
        .and_then(|index| runs.get(index))?;

    // x: the beat fraction across the run (already strip pixels).
    let frac = if meta.measure_len_q > 0.0 {
        (meta.position_q / meta.measure_len_q).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let x = run.x0 + frac * (run.x1 - run.x0);

    // y: the written pitch against the staff's line rows, in band
    // coordinates and scaled into the strip.
    let systems = page_systems.get(page)?;
    let system = systems.get(run.system)?;
    let placement_base: usize = (0..page).map(|p| page_systems[p].len()).sum();
    let placement = placements.get(placement_base + run.system)?;
    let staff = staff_of_system(system, meta.staff);
    let bottom_row = staff.lines[4] - placement.band_top;
    let top_row = staff.lines[0] - placement.band_top;
    let space = ((bottom_row - top_row) / 4.0).max(1.0) * placement.sy;
    let steps = i32::from(meta.diatonic()) - i32::from(meta.bottom_line_diatonic);
    let y = bottom_row * placement.sy - (steps as f32) * space / 2.0;

    Some((x, y, space))
}

/// One connected ink component found by [`snap_spot_to_ink`].
#[derive(Debug, Clone, Copy)]
struct InkBlob {
    pixels: usize,
    sum_x: f32,
    sum_y: f32,
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
}

/// Whether a blob is a line fragment rather than a notehead: wider
/// than a few noteheads (staff line, beam — possibly a window-cut
/// fragment of one) or taller than a notehead stack (barline, stem),
/// or thinner than half a space in either direction (a leftover
/// streak). The run erasure removes whole lines, but a line that
/// crosses another loses a slice and can survive as exactly this
/// shape.
fn line_like(blob: &InkBlob, space: f32) -> bool {
    let width = (blob.x1 - blob.x0 + 1) as f32;
    let height = (blob.y1 - blob.y0 + 1) as f32;
    width > space * SNAP_LINE_RUN_WIDTH_SPACES
        || height > space * SNAP_LINE_RUN_HEIGHT_SPACES
        || width.min(height) < space * 0.5
}

/// Snaps a predicted note spot onto the notehead ink itself.
///
/// The predicted position comes from OMR pitch rows plus a linear
/// beat-fraction x, which drifts by a notehead or so in dense
/// measures — a recolor box drawn at the prediction then misses the
/// real notehead (it never lights up) or straddles a staff line
/// (staff ink recolors). This searches a small window around the
/// prediction for dark ink, erases line-like ink first (staff lines
/// and beams: runs wider than a few noteheads; barlines and stems:
/// runs taller than one), flood-fills the rest into blobs, and snaps
/// to the blob whose centroid is nearest the prediction, sizing the
/// recolor box from the blob's bounds (clamped to notehead scale).
/// Where the erased runs pass through the notehead it loses a row —
/// that shifts its bounds negligibly and its centroid not at all.
///
/// Returns `(x, y, half_w, half_h)` in strip pixels, or `None` when no
/// usable ink sits in the window (the caller keeps a tightened
/// prediction box).
fn snap_spot_to_ink(
    canvas: &RgbaImage,
    x: f32,
    y: f32,
    space: f32,
) -> Option<(f32, f32, f32, f32)> {
    let width = canvas.width() as i64;
    let height = canvas.height() as i64;
    let wx0 = ((x - space * SNAP_WINDOW_WIDTH_SPACES).floor() as i64).clamp(0, width);
    let wx1 = ((x + space * SNAP_WINDOW_WIDTH_SPACES).ceil() as i64).clamp(0, width);
    let wy0 = ((y - space * SNAP_WINDOW_HEIGHT_SPACES).floor() as i64).clamp(0, height);
    let wy1 = ((y + space * SNAP_WINDOW_HEIGHT_SPACES).ceil() as i64).clamp(0, height);
    let w = (wx1 - wx0) as usize;
    let h = (wy1 - wy0) as usize;
    if w == 0 || h == 0 {
        return None;
    }

    // Dark mask over the window.
    let mut ink = vec![false; w * h];
    for (row, wy) in (wy0..wy1).enumerate() {
        for (col, wx) in (wx0..wx1).enumerate() {
            let pixel = canvas.get_pixel(wx as u32, wy as u32);
            let average =
                (pixel[0] as i32 + pixel[1] as i32 + pixel[2] as i32) / 3;
            ink[row * w + col] = average < SNAP_INK_AVERAGE;
        }
    }

    // Erase line-like ink so staff lines, barlines, stems, and beams
    // can neither win the nearest-blob contest nor drag the notehead
    // blob's bounds across the whole window.
    let width_run = (space * SNAP_LINE_RUN_WIDTH_SPACES).max(1.0) as usize;
    let height_run = (space * SNAP_LINE_RUN_HEIGHT_SPACES).max(1.0) as usize;
    for row in 0..h {
        let base = row * w;
        let mut run = 0_usize;
        for col in 0..=w {
            let dark = col < w && ink[base + col];
            if dark {
                run += 1;
            } else {
                if run > width_run {
                    for cleared in col - run..col {
                        ink[base + cleared] = false;
                    }
                }
                run = 0;
            }
        }
    }
    for col in 0..w {
        let mut run = 0_usize;
        for row in 0..=h {
            let dark = row < h && ink[row * w + col];
            if dark {
                run += 1;
            } else {
                if run > height_run {
                    for cleared in row - run..row {
                        ink[cleared * w + col] = false;
                    }
                }
                run = 0;
            }
        }
    }

    // Re-bridge blobs the erasure cut through: an erased pixel with
    // ink on both sides along the erased direction is where a
    // notehead was fused to the line — restore it. Bare staff-line
    // pixels have ink on one side only and stay erased, so lines
    // still cannot chain blobs together.
    for row in 1..h - 1 {
        for col in 1..w - 1 {
            let index = row * w + col;
            if ink[index] {
                continue;
            }
            let bridges = (ink[index - w] && ink[index + w])
                || (ink[index - 1] && ink[index + 1]);
            if bridges {
                ink[index] = true;
            }
        }
    }

    // Connected components (4-neighbour flood fill).
    let min_pixels = ((space * 0.5) * (space * 0.5)).max(4.0) as usize;
    let mut label = vec![0_usize; w * h];
    let mut blobs: Vec<InkBlob> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for seed in 0..w * h {
        if !ink[seed] || label[seed] != 0 {
            continue;
        }
        let id = blobs.len() + 1;
        let mut blob = InkBlob {
            pixels: 0,
            sum_x: 0.0,
            sum_y: 0.0,
            x0: i64::MAX,
            y0: i64::MAX,
            x1: i64::MIN,
            y1: i64::MIN,
        };
        stack.clear();
        stack.push(seed);
        label[seed] = id;
        while let Some(current) = stack.pop() {
            let cx = (current % w) as i64;
            let cy = (current / w) as i64;
            blob.pixels += 1;
            blob.sum_x += cx as f32;
            blob.sum_y += cy as f32;
            blob.x0 = blob.x0.min(cx);
            blob.y0 = blob.y0.min(cy);
            blob.x1 = blob.x1.max(cx);
            blob.y1 = blob.y1.max(cy);
            for (dx, dy) in [(1_i64, 0), (-1, 0), (0, 1), (0, -1)] {
                let nx = cx + dx;
                let ny = cy + dy;
                if nx < 0 || ny < 0 || nx >= w as i64 || ny >= h as i64 {
                    continue;
                }
                let neighbour = (ny as usize) * w + nx as usize;
                if ink[neighbour] && label[neighbour] == 0 {
                    label[neighbour] = id;
                    stack.push(neighbour);
                }
            }
        }
        if blob.pixels >= min_pixels && !line_like(&blob, space) {
            blobs.push(blob);
        }
    }

    let centre_x = x.round() as i64;
    let centre_y = y.round() as i64;
    // Pick by centroid distance, penalizing blobs that don't look
    // like a notehead: wider than a notehead can be (beams — engraved
    // beams run a full space thick, so width is what exposes them),
    // wide-and-short (thin beam stubs, ledger-line fragments), or
    // wide-and-tall (fused seconds, articulations). The penalty must
    // exceed the prediction drift or a beam under the drift wins by a
    // hair. An imperfect blob still snaps when nothing better is
    // near — closer to the note than the raw prediction would be.
    let score = |blob: &InkBlob| {
        let dx = blob.sum_x / blob.pixels as f32 - centre_x as f32;
        let dy = blob.sum_y / blob.pixels as f32 - centre_y as f32;
        let distance = (dx * dx + dy * dy).sqrt();
        let width = (blob.x1 - blob.x0 + 1) as f32;
        let height = (blob.y1 - blob.y0 + 1) as f32;
        // A blob wider than a notehead can be is a beam (engraved
        // beams run a full space thick, so thickness alone doesn't
        // expose them — width does). Wide-and-short is the thin-beam
        // / ledger-stub case. Wide-and-tall only: a stem-down
        // notehead keeps its stem (shorter than the erasure
        // threshold) and reads as narrow-and-tall — that is a
        // notehead, not a fused stack.
        let wide = width > space * 1.7;
        let stub = height < space * 0.8 && width > space * 1.4;
        let tall = height > space * 1.5 && width > space * 1.4;
        distance + if wide || stub || tall { space * 3.0 } else { 0.0 }
    };
    blobs
        .iter()
        .min_by(|a, b| score(a).partial_cmp(&score(b)).unwrap_or(std::cmp::Ordering::Equal))
        .map(|blob| {
            let (mut cx, mut cy) = densest_patch(&ink, w, h, blob, space);
            cx += wx0 as f32;
            cy += wy0 as f32;
            let half_w = (((blob.x1 - blob.x0 + 1) as f32) * 0.5 * SNAP_BOX_GROW)
                .clamp(space * 0.35, space * 1.1);
            let half_h = (((blob.y1 - blob.y0 + 1) as f32) * 0.5 * SNAP_BOX_GROW)
                .clamp(space * 0.3, space * 0.95);
            (cx, cy, half_w, half_h)
        })
}

/// The densest notehead-scale patch of a blob, as window-local
/// coordinates. The blob centroid lands on the middle of whatever it
/// fused with — the stem of a stem-down notehead, the ledger line it
/// sits on — while the notehead is the *densest* part: slide a
/// space-sized window over the blob's bounds and take the window with
/// the most ink. Patch side is at least 1 so degenerate bounds still
/// return the centroid.
fn densest_patch(
    ink: &[bool],
    w: usize,
    h: usize,
    blob: &InkBlob,
    space: f32,
) -> (f32, f32) {
    let centroid_x = blob.sum_x / blob.pixels as f32;
    let centroid_y = blob.sum_y / blob.pixels as f32;
    let side = (space.round() as i64).max(1);
    let x0 = blob.x0.max(0);
    let y0 = blob.y0.max(0);
    let x1 = (blob.x1 + 1).min(w as i64);
    let y1 = (blob.y1 + 1).min(h as i64);
    if x1 - x0 <= side || y1 - y0 <= side {
        return (centroid_x, centroid_y);
    }
    let mut best: Option<(i64, i64, usize)> = None;
    let patch_distance = |wx: i64, wy: i64| -> f32 {
        let px = wx as f32 + side as f32 * 0.5;
        let py = wy as f32 + side as f32 * 0.5;
        ((px - centroid_x).powi(2) + (py - centroid_y).powi(2)).sqrt()
    };
    for wy in y0..=(y1 - side) {
        for wx in x0..=(x1 - side) {
            let mut count = 0_usize;
            for row in wy..wy + side {
                for col in wx..wx + side {
                    if ink[(row as usize) * w + col as usize] {
                        count += 1;
                    }
                }
            }
            // Most ink wins; ties go to the patch nearest the
            // centroid, so symmetric blobs (a bare notehead) keep
            // their centroid.
            let better = match best {
                None => true,
                Some((bx, by, best_count)) => {
                    count > best_count
                        || (count == best_count
                            && patch_distance(wx, wy) < patch_distance(bx, by))
                }
            };
            if better {
                best = Some((wx, wy, count));
            }
        }
    }
    let Some((wx, wy, _)) = best else {
        return (centroid_x, centroid_y);
    };
    (
        wx as f32 + side as f32 * 0.5,
        wy as f32 + side as f32 * 0.5,
    )
}

/// The staff a meta's `staff` number names, clamped into the system.
fn staff_of_system(system: &System, staff: u8) -> &Staff {
    let index = (staff as usize).min(system.staves.len()).max(1) - 1;
    &system.staves[index]
}

/// Crops a horizontal band of rows out of a page image.
fn band_slice(image: &PageImage, y0: u32, height: u32) -> RgbaImage {
    let width = image.width as usize;
    let start = y0 as usize * width * 4;
    let end = start + height as usize * width * 4;
    let data = image.rgba[start..end.min(image.rgba.len())].to_vec();
    RgbaImage::from_raw(image.width, height, data).expect("band slice of exact size")
}

fn median(values: &[f32]) -> Option<f32> {
    if values.is_empty() {
        return None;
    }
    let mut sorted: Vec<f32> = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(sorted[sorted.len() / 2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_core::{MeasureSpan, NoteEvent, SheetNoteMeta};
    use scoreline_pdf_input::PageTranscription;

    /// The same detection-friendly page layer.rs's fixture uses: five
    /// staff lines, three barlines, nothing else.
    fn staff_page() -> PageImage {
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
                fill(x, 10 + line * 10, &mut rgba);
            }
        }
        for x in [20, 160, width - 1] {
            for y in 10..50 {
                fill(x, y, &mut rgba);
            }
        }
        PageImage {
            width: width as u32,
            height: height as u32,
            rgba,
        }
    }

    /// Two pages × two measures. Per-page measure lists restart at 0:00
    /// on every page (their documented contract); only the global table
    /// carries the merged timeline. Boxes must take their score-time
    /// windows from the global table — page-local windows rewind the
    /// scroll clock at each page turn, which made the playhead race
    /// ahead of the music mid-video on multi-page scores.
    #[test]
    fn measure_windows_come_from_the_global_timeline_across_pages() {
        let span = |measure, start| MeasureSpan {
            measure,
            start_time: start,
            duration: 4.0,
            length_q: 4.0,
        };
        let meta = |page, measure| SheetNoteMeta {
            page,
            measure,
            staff: 1,
            step: 0,
            alter: 0,
            octave: 4,
            bottom_line_diatonic: 30, // treble: bottom line = E4
            position_q: 0.0,
            measure_len_q: 4.0,
        };
        let note = |start| NoteEvent {
            pitch: 60,
            start_time: start,
            end_time: start + 1.0,
            velocity: 100,
            track: 0,
            instrument: None,
        };
        let page = || PageTranscription {
            image: Some(staff_page()),
            notes: Vec::new(),
            sheet: Vec::new(),
            // Page-local clock: every page restarts at 0:00.
            measures: vec![span(0, 0.0), span(1, 4.0)],
        };
        let score = TranscribedScore {
            notes: vec![note(0.0), note(4.0), note(8.0), note(12.0)],
            sheet: vec![meta(0, 0), meta(0, 1), meta(1, 0), meta(1, 1)],
            pages: vec![page(), page()],
            measures: vec![span(0, 0.0), span(1, 4.0), span(2, 8.0), span(3, 12.0)],
            staves_per_system: 1,
        };

        let strip = build_strip(&score, 1).expect("two clean pages build");
        let boxes = &strip.measures;
        assert_eq!(boxes.len(), 4, "one box per measure");
        assert_eq!(boxes[2].measure, 2, "page 2's boxes carry global ids");
        assert!(
            boxes
                .windows(2)
                .all(|pair| pair[1].score_start >= pair[0].score_start),
            "score windows advance across the page turn"
        );
        assert_eq!(boxes[2].score_start, 8.0, "page 2 keeps the global clock");
        assert_eq!(boxes[3].score_end, 16.0);
    }

    /// Fills an axis-aligned ellipse of dark ink into a white canvas.
    fn fill_ellipse(canvas: &mut RgbaImage, cx: f32, cy: f32, rx: f32, ry: f32) {
        for (x, y, pixel) in canvas.enumerate_pixels_mut() {
            let dx = (x as f32 - cx) / rx;
            let dy = (y as f32 - cy) / ry;
            if dx * dx + dy * dy <= 1.0 {
                *pixel = Rgba([20, 20, 20, 255]);
            }
        }
    }

    #[test]
    fn snap_finds_the_notehead_blob() {
        // A notehead-shaped blob sitting on a staff line, plus a
        // barline — exactly the ink mix around a real note. The
        // prediction drifts a couple of pixels, as the linear
        // beat-fraction x does.
        let mut canvas = RgbaImage::from_pixel(80, 56, Rgba([255, 255, 255, 255]));
        for x in 0..80 {
            canvas.put_pixel(x, 24, Rgba([20, 20, 20, 255]));
        }
        for y in 8..44 {
            canvas.put_pixel(60, y, Rgba([20, 20, 20, 255]));
        }
        fill_ellipse(&mut canvas, 40.0, 24.0, 5.0, 3.5);

        let (x, y, half_w, half_h) =
            snap_spot_to_ink(&canvas, 43.0, 27.0, 8.0).expect("notehead ink found");
        assert!((x - 40.0).abs() < 2.0, "snapped x {x} near the blob centre");
        assert!((y - 24.0).abs() < 2.0, "snapped y {y} near the blob centre");
        // The box stays notehead-scale, whatever the blob swallowed.
        assert!(half_w <= 8.0 * 1.1 + 0.01, "half_w {half_w} within notehead scale");
        assert!(half_h <= 8.0 * 0.95 + 0.01, "half_h {half_h} within notehead scale");
    }

    #[test]
    fn snap_ignores_staff_lines_and_barlines() {
        // Only a staff line and a barline near the prediction — no
        // notehead. Both are line-like and must be ignored, leaving
        // nothing to snap to (the tiny_page fixture's world).
        let mut canvas = RgbaImage::from_pixel(80, 56, Rgba([255, 255, 255, 255]));
        for x in 0..80 {
            canvas.put_pixel(x, 28, Rgba([20, 20, 20, 255]));
        }
        for y in 8..44 {
            canvas.put_pixel(42, y, Rgba([20, 20, 20, 255]));
        }
        assert!(
            snap_spot_to_ink(&canvas, 40.0, 28.0, 8.0).is_none(),
            "line-like ink is not a notehead"
        );
    }

    #[test]
    fn snap_prefers_the_notehead_over_a_beam_stub() {
        // A wide, thick beam stub (engraved beams run ~0.5-0.7 spaces
        // tall) sits nearer the prediction than the notehead does —
        // the snap must still take the notehead: stubs are exactly
        // the ink that made highlights land on beams, not notes.
        let mut canvas = RgbaImage::from_pixel(80, 56, Rgba([255, 255, 255, 255]));
        for y in 20..25 {
            for x in 20..40 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
        fill_ellipse(&mut canvas, 34.0, 38.0, 5.0, 3.5);
        let (_x, y, _half_w, _half_h) =
            snap_spot_to_ink(&canvas, 32.0, 30.0, 8.0).expect("ink found");
        assert!(
            (y - 38.0).abs() < 2.5,
            "must snap to the notehead (y≈38), not the beam stub (y≈22): got y={y}"
        );
    }

    #[test]
    fn snap_without_ink_keeps_prediction() {
        let canvas = RgbaImage::from_pixel(80, 56, Rgba([255, 255, 255, 255]));
        assert!(snap_spot_to_ink(&canvas, 40.0, 28.0, 8.0).is_none());
    }
}
