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

use crate::detect::{detect_systems, Staff, System};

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

/// One measure's box on the strip, in strip pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureBox {
    /// Global measure id (matches `MeasureSpan::measure` on the
    /// transcribed score's merged measure list).
    pub measure: u32,
    /// Left edge — the barline the measure starts after.
    pub x0: f32,
    /// Right edge — the barline the measure ends at.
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
    /// Every measure box, left-to-right (also the scroll anchors).
    pub measures: Vec<MeasureBox>,
    /// Per input [`SheetNoteMeta`] (1:1 with the transcribed score's
    /// `sheet` list): the note's spot, or `None` when detection
    /// couldn't place its measure.
    pub notes: Vec<Option<NoteSpot>>,
    /// How many notes found no measure box (detection misses).
    pub skipped_notes: usize,
}

/// Where one system's band landed on the strip.
#[derive(Debug, Clone, Copy)]
struct Placement {
    page: usize,
    /// Index into that page's detected systems.
    system: usize,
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

/// Recolor-box half size, in staff spaces: the box hugs the notehead
/// with a little air for stems and accidentals.
const BOX_HALF_WIDTH_SPACES: f32 = 1.1;
const BOX_HALF_HEIGHT_SPACES: f32 = 1.6;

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
        for (system_index, system) in systems.iter().enumerate() {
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
                page,
                system: system_index,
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

    // Pass 3: measure boxes. Global ids follow detection order —
    // page by page, system by system, box by box.
    let mut measures: Vec<MeasureBox> = Vec::new();
    let mut measure_id = 0_u32;
    for placement in &placements {
        let system = &page_systems[placement.page][placement.system];
        for (left, right) in system.measure_boxes() {
            measures.push(MeasureBox {
                measure: measure_id,
                x0: placement.x_offset + left * placement.sx,
                x1: placement.x_offset + right * placement.sx,
            });
            measure_id += 1;
        }
    }

    // Pass 4: note spots. Global ids are assigned in the exact same
    // order the notes' pages/systems/boxes are walked, so a note's box
    // is `measures[id_base + boxes_before + local_box]` by construction.
    let mut notes: Vec<Option<NoteSpot>> = Vec::with_capacity(score.sheet.len());
    let mut skipped = 0_usize;
    for (index, meta) in score.sheet.iter().enumerate() {
        let spot = place_note(meta, &page_systems, &placements, &measures)
            .map(|(x, y, space)| NoteSpot {
                x,
                y,
                half_w: space * BOX_HALF_WIDTH_SPACES,
                half_h: space * BOX_HALF_HEIGHT_SPACES,
                track: score.notes.get(index).map_or(0, |note| note.track),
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
        notes,
        skipped_notes: skipped,
    })
}

/// Total measure boxes detected on a page — that page's slice of the
/// global id space.
fn page_box_count(page_systems: &[Vec<System>], page: usize) -> usize {
    page_systems
        .get(page)
        .map_or(0, |systems| systems.iter().map(|s| s.measure_boxes().len()).sum())
}

/// Resolves one note's (page, measure) → system → box → strip pixels.
/// Returns `(x, y, scaled staff space)` or `None` when the measure's
/// box wasn't detected.
fn place_note(
    meta: &SheetNoteMeta,
    page_systems: &[Vec<System>],
    placements: &[Placement],
    measures: &[MeasureBox],
) -> Option<(f32, f32, f32)> {
    let page = meta.page as usize;
    let systems = page_systems.get(page)?;

    // Global id where this page's boxes start, and where this page's
    // band placements start (both accumulate in page order).
    let id_base: usize = (0..page).map(|p| page_box_count(page_systems, p)).sum();
    let placement_base: usize = (0..page).map(|p| page_systems.get(p).map_or(0, Vec::len)).sum();

    // The system holding this measure, by cumulative box count.
    let mut boxes_before = 0_usize;
    for (system_index, system) in systems.iter().enumerate() {
        let count = system.measure_boxes().len();
        if (meta.measure as usize) < boxes_before + count {
            let local_box = meta.measure as usize - boxes_before;
            let measure_box = measures.get(id_base + boxes_before + local_box)?;

            // x: the beat fraction across the measure's box (already in
            // strip pixels).
            let frac = if meta.measure_len_q > 0.0 {
                (meta.position_q / meta.measure_len_q).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let x = measure_box.x0 + frac * (measure_box.x1 - measure_box.x0);

            // y: the written pitch against the staff's line rows, in
            // band coordinates and scaled into the strip.
            let placement = placements.get(placement_base + system_index)?;
            let staff = staff_of_system(system, meta.staff);
            let bottom_row = staff.lines[4] - placement.band_top;
            let top_row = staff.lines[0] - placement.band_top;
            let space = ((bottom_row - top_row) / 4.0).max(1.0) * placement.sy;
            let steps = i32::from(meta.diatonic()) - i32::from(meta.bottom_line_diatonic);
            let y = bottom_row * placement.sy - (steps as f32) * space / 2.0;

            return Some((x, y, space));
        }
        boxes_before += count;
    }
    None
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
