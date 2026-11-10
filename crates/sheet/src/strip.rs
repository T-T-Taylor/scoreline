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

use crate::detect::{band_ink_extent, detect_systems, header_cut, lead_in_end, System};
use crate::ink::{self, Head, InkObject};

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
    /// Band (global system index) the box's ink lives in. A long
    /// measure's box run can straddle a system break, so a measure's
    /// boxes need not share one; a note's staff rows come from the
    /// band of the box its x falls in.
    pub band: usize,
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
#[derive(Debug, Clone, PartialEq)]
pub struct NoteSpot {
    /// Notehead center, strip x.
    pub x: f32,
    /// Notehead center, strip y.
    pub y: f32,
    /// Recolor-box half width.
    pub half_w: f32,
    /// Recolor-box half height.
    pub half_h: f32,
    /// The notehead's exact ink, strip pixels, sorted by row —
    /// non-empty for [`NoteSpotOrigin::HeadInk`] and snapped heads,
    /// whose recolor paints exactly these pixels instead of an
    /// ellipse.
    pub pixels: Vec<(i32, i32)>,
    /// How this spot found its notehead.
    pub origin: NoteSpotOrigin,
    /// Source track (for the highlight color).
    pub track: u16,
}

/// How a note's spot found its notehead ink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteSpotOrigin {
    /// Matched to a head the pixel detector found: the spot sits on
    /// the head's centroid and recolors its exact pixels. No OMR
    /// pitch error can displace it.
    HeadInk,
    /// No head matched, but the windowed snap found notehead-scale
    /// ink near the prediction: the spot sits on that ink's
    /// centroid and recolors an ellipse around it.
    SnappedInk,
    /// The note's chord had an ink-backed mate while it held only a
    /// prediction — or its snap landed on a mate's exact spot, riding
    /// ink that is not its own: a chord sounds and lights as one, so
    /// chord completion recolored the canvas ink at the member's own
    /// prediction — the lit mate vouches for the position the gates
    /// could not prove.
    ChordInk,
    /// The spot's own position passed the head-shape gate with no
    /// mate to vouch: the ink inside a head-scale ellipse at the
    /// prediction has a notehead's proportions (a whole-chord stack
    /// the detector fused and rejected, or a mateless note). Same
    /// gate as completion — only notehead-proportioned ink recolors.
    ProvenInk,
    /// Neither — the spot keeps a tightened prediction box. This is
    /// the fallback the snap fallback exists for.
    Prediction,
}

/// A filled-head erosion core the detector rejected, with the gate
/// that rejected it — the fusion diagnostic for never-lit notes. When
/// a printed notehead never highlights, a real core that failed a
/// shape gate near its prediction (usually by fusing with a beam or a
/// neighbouring head) is the first suspect; these make the loss
/// visible instead of silent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RejectedCore {
    /// Band (strip segment) index holding the core.
    pub band: usize,
    /// Core centroid, strip pixels.
    pub cx: f32,
    /// Core centroid, strip pixels.
    pub cy: f32,
    /// Core bounding-box width, px.
    pub core_w: i32,
    /// Core bounding-box height, px.
    pub core_h: i32,
    /// Core pixel count.
    pub area: usize,
    /// The gate that rejected it.
    pub reason: ink::CoreReject,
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
    /// Notes whose spot came from a detected head
    /// ([`NoteSpotOrigin::HeadInk`]) — the exact-pixel highlights.
    pub heads_matched: usize,
    /// Prediction spots chord completion promoted to ink recolors
    /// ([`NoteSpotOrigin::ChordInk`]): a lit chord-mate vouched for
    /// the note's position. Chords light whole or not at all.
    pub chord_completed: usize,
    /// Prediction spots self-proved to ink recolors
    /// ([`NoteSpotOrigin::ProvenInk`]): nobody vouched for them, but
    /// the ink at the prediction passed the head-shape gate.
    pub self_proved: usize,
    /// Detected heads no note claimed (false positives — extra clef
    /// ink, undetected fused heads' partners). The monotone matcher
    /// leaves them unlit; they only matter if the count grows.
    pub unmatched_heads: usize,
    /// Filled-head cores the detector's gates rejected — see
    /// [`RejectedCore`]. Diagnostic only; nothing consumes them.
    pub rejected_cores: Vec<RejectedCore>,
    /// The global ink-object map: every surviving ink component of
    /// every band, in strip pixels. Notehead detection matches
    /// against these instead of re-reading pixels.
    pub objects: Vec<InkObject>,
    /// Noteheads detected directly from the strip's ink, in strip
    /// coordinates — placement ground truth OMR pitch errors can't
    /// displace.
    pub heads: Vec<Head>,
    /// Per band: that band's ten staff line rows in strip pixels
    /// (top→bottom, five per staff). Line-row exclusion for ink
    /// sampling off the canvas (augmentation dots, fill classification).
    pub staff_rows: Vec<Vec<f32>>,
}

/// Where one system's band landed on the strip. Systems are indexed
/// globally: page by page, in detection order within the page.
#[derive(Debug, Clone, Copy)]
struct Placement {
    /// Strip x of the band's left edge.
    x_offset: f32,
    /// Band width on the strip, px.
    band_width: u32,
    /// First band row (page image y the band was cropped from).
    band_top: f32,
    /// First band column (page image x the band was cropped from).
    /// Page x left of this was dropped — the page margin, and on every
    /// band after the first the printed clef/key header too.
    crop_left: f32,
    /// Band px → strip px, horizontally.
    sx: f32,
    /// Band px → strip px, vertically.
    sy: f32,
    /// Staff space of the band's system, in strip px.
    space: f32,
}

impl Placement {
    /// Maps a page-image x onto the strip: the crop shifted every
    /// band's content left by its dropped lead.
    fn strip_x(&self, page_x: f32) -> f32 {
        self.x_offset + (page_x - self.crop_left) * self.sx
    }
}

/// White margins flanking the paper and separating consecutive systems,
/// in strip pixels.
const MARGIN: u32 = 24;

/// Search window around the predicted position, in staff spaces
/// (half-width each way / half-height each way): far enough to catch
/// OMR/beat-fraction drift, tight enough not to reach the neighbour
/// chord. The height stays inside the ledger tolerance — a head
/// beyond it is a different note's head (the treble clef's lower
/// ball, a detection false positive, sits 2.6 spaces off an A4
/// prediction and must stay out).
/// How far left of the prediction the snap window reaches. Asymmetric
/// on purpose: reaching left steals ink from *earlier* beats — a
/// window that reaches 2.6 spaces back crossed the barline into the
/// previous measure's last head (a first-beat prediction inset a
/// couple of spaces by engraving matched it), lighting a note that
/// already played while its own head went dark. Rightward reach
/// stays generous: the next beat's head is a full beat away, while
/// engraving insets only pull notes right of their predicted x.
const SNAP_WINDOW_LEFT_SPACES: f32 = 0.8;
const SNAP_WINDOW_WIDTH_SPACES: f32 = 2.6;
const SNAP_WINDOW_HEIGHT_SPACES: f32 = 2.5;
/// The head detection behind a snap runs on a window this much wider
/// than the snap window, in spaces each way. Without the margin the
/// window *clips* neighbouring glyphs — a treble clef cut down to its
/// lower ball loses the height that the tall-shape gate rejects it
/// by, and the ball passes as a head (it did, at 160s). The margin
/// restores the glyphs' true bounds; targets are still chosen inside
/// the snap window itself.
const SNAP_EXTRA_MARGIN_SPACES: f32 = 4.0;
/// Tightened fallback box when no usable ink sits near the prediction
/// (the old 1.1/1.6 boxes recolored staff lines and neighbours).
const FALLBACK_HALF_WIDTH_SPACES: f32 = 1.0;
const FALLBACK_HALF_HEIGHT_SPACES: f32 = 0.9;
/// Head↔note matching gates, in staff spaces. X: predictions drift
/// up to ~2.3 spaces at measure starts (the run spans barline to
/// barline; engraving insets the first chord), so the gate spans
/// that. Y: a note's predicted pitch row is exact place-math — within
/// a ledger of its head on the same staff — so a full space admits
/// half-step meta quirks and rejects anything that would light a
/// neighbor pitch. Wider dy means a wrong staff or a wrong match,
/// and those must fall to snap or the prediction box instead.
const MATCH_GATE_X_SPACES: f32 = 2.5;
const MATCH_GATE_Y_SPACES: f32 = 1.0;

/// Header false-positive zone, in staff spaces past each band's first
/// measure box edge. The box opens right after the brace lead-in, so
/// the clef and key signature live within a few spaces of it: on this
/// score every header false positive (the treble clef's tail ball, a
/// flat-sign bowl — both head-scale ink at middle-C pitch) sits within
/// 7.0 spaces of the box edge, and the first real system-start
/// notehead never before 8.5. A zone this wide plus the box anchor
/// kills the header ink without touching the notes it sits beside;
/// anchoring on the band's left edge instead made the zone useless —
/// wide lead-ins put the clef *past* any edge-anchored distance that
/// still holds for tight lead-ins.
const HEADER_ZONE_SPACES: f32 = 7.7;

/// Chord-mate pull-back, in staff spaces: two notes of one chord
/// predict the same x (identical beat fractions — any difference is
/// float rounding), so a next-note x this close is a chord-mate and
/// the cursor rewinds over the matched head's equal-x neighbours.
const CHORD_TIE_SPACES: f32 = 0.2;

/// Chord-completion re-detection reach, in staff spaces each way of
/// (mate x, predicted pitch row). Tight on purpose: within it there
/// is little but this beat's own heads, so the nearest-head pick is
/// safe, and a neighbouring beat's head at the same pitch row stays
/// out of reach.
const CHORD_WINDOW_SPACES: f32 = 1.2;

/// Chord-completion guards and recolor scale, in staff spaces. The
/// completion only fires when a lit chord-mate sits within 3.5
/// spaces of the prediction on the same staff (about an octave —
/// same-chord plausibly close); on the *other* staff a mate is this
/// chord's other hand and always plausible — the shape gate on the
/// gathered ink is what keeps the recolor honest. The forced recolor
/// gathers the canvas ink inside a head-scale ellipse at the
/// prediction.
const CHORD_GUARD_Y_SPACES: f32 = 3.5;
const CHORD_HALF_WIDTH_SPACES: f32 = 0.95;
const CHORD_HALF_HEIGHT_SPACES: f32 = 0.8;

/// Off-column chord members re-anchor, in staff spaces past the
/// chord's printed column. A member whose spot proved ink this far
/// from the group's column matched a stranger: oemer sometimes
/// attaches a mid-measure note's pitch to the chord at the beat
/// before, and the matcher then pairs the beat-0 prediction with the
/// stranger's head (a beamed pair mid-measure) — the member's own
/// head, stacked with its mates at the column, never lights. The
/// column ink near the member's pitch row is where its head prints.
const CHORD_OFF_COLUMN_SPACES: f32 = 4.0;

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
    // and lay out the placements left to right. Each band is cropped
    // to the system's ink extent, and every band after the first also
    // drops its printed clef/key header — the strip reads as one
    // continuous run of measures instead of restarting at every
    // system (and page) break. A header ending in a time signature
    // keeps that glyph: the meter changed at this system.
    let band_height = median(&band_rows).unwrap_or(200.0).round().max(60.0) as u32;
    let mut bands: Vec<RgbaImage> = Vec::new();
    let mut placements: Vec<Placement> = Vec::new();
    // Per placement: the system's staff line rows in strip pixels —
    // the position gate notehead detection applies.
    let mut placement_staff_rows: Vec<Vec<f32>> = Vec::new();
    // Per placement: whether its printed header was cropped off.
    let mut header_cuts: Vec<bool> = Vec::new();
    let mut total_width = MARGIN * 2;
    let mut band_index = 0_usize;
    for (page, systems) in page_systems.iter().enumerate() {
        let image = score.pages[page].image.as_ref().expect("checked above");
        for system in systems.iter() {
            let y0 = (system.band_top.round() as i64).clamp(0, i64::from(image.height) - 1) as u32;
            let y1 = (system.band_bottom.round() as i64)
                .clamp(i64::from(y0) + 1, i64::from(image.height)) as u32;
            let pad = system.staves.first().map_or(6.0, |staff| staff.space);
            // Ink extent in page x: the strip keeps this plus a one-
            // space breathing pad on each side.
            let (ink_left, ink_right) = band_ink_extent(image, system.band_top, system.band_bottom);
            let mut crop_left = (ink_left - pad).max(0.0);
            let mut header_cut_applied = false;
            if band_index > 0 {
                // Drop the repeated clef/key header — mid-gap past it,
                // or at its meter glyph when one is printed there.
                let boxes = system.measure_boxes();
                let cut = boxes
                    .first()
                    .and_then(|&(left, right)| header_cut(image, system, left, right));
                if let Some(cut) = cut {
                    crop_left = cut;
                    header_cut_applied = true;
                }
            }
            header_cuts.push(header_cut_applied);
            let crop_right = (ink_right + pad).min(image.width as f32 - 1.0).max(crop_left + 1.0);
            let crop_width = ((crop_right - crop_left).round() as u32).clamp(1, image.width);
            let crop_left = crop_left.clamp(0.0, (image.width as f32 - 1.0).max(0.0));
            let band = band_slice_cols(image, y0, y1 - y0, crop_left.round() as u32, crop_width);
            let sy = band_height as f32 / (y1 - y0) as f32;
            let sx = sy; // uniform aspect: bands keep their engraved shape
            let scaled_width = ((band.width() as f32 * sx).round() as u32).max(1);
            // The system's staff space, scaled into strip pixels —
            // the ruler every ink-scale decision in this band uses.
            let space = system.staves.first().map_or(sy * 6.0, |staff| {
                ((staff.lines[4] - staff.lines[0]) / 4.0).max(1.0) * sy
            });
            let resized =
                imageops::resize(&band, scaled_width, band_height, imageops::FilterType::Triangle);
            placements.push(Placement {
                x_offset: total_width as f32,
                band_width: scaled_width,
                band_top: system.band_top,
                crop_left,
                sx,
                sy,
                space,
            });
            placement_staff_rows.push(
                system
                    .staves
                    .iter()
                    .flat_map(|staff| {
                        staff
                            .lines
                            .iter()
                            .map(|&line| (line - system.band_top) * sy)
                    })
                    .collect(),
            );
            total_width += scaled_width + MARGIN;
            bands.push(resized);
            band_index += 1;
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
    // Per placement: whether the lead-in walk moved the first box's
    // edge past the header ink.
    let mut trim_moved = vec![false; placements.len()];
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
                    // The walk chains the header glyphs and stops in
                    // the gap past them: when it moved, the box edge
                    // IS the header's end.
                    trim_moved[placement_base + system_index] = left_page > left + 1.0;
                }
                boxes.push((
                    placement.strip_x(left_page),
                    placement.strip_x(right),
                ));
                system_of.push(system_index);
            }
        }
        let count = boxes.len();

        // Box boundaries per measure: a small DP over spans × segments.
        // Each span takes a consecutive run of segments, priced by how
        // far its take strays from the measure's own printed-bar count.
        // A bar is the page's median walk — the notated meter's
        // footprint, which merges and under-walks average out — so a
        // two-bar merge expects two segments and a phantom split
        // expects one. A walk overrunning the bar by half a beat or
        // more is oemer's un-split merge: at least two printed bars,
        // and the only kind of measure allowed one segment beyond its
        // count, because when the detected barlines outnumber the
        // spans the surplus belongs to a merged measure — a plain
        // measure must never steal a neighbor's segment. Where the
        // expected counts sum to the segment count (the common case)
        // the allocation is exact and unique; the old
        // duration-proportional split instead rounded cumulatively, so
        // one inflated boundary pushed every following measure a bar
        // late and predictions aimed at the wrong measure's ink.
        // Width (the duration's share of the page's engraved width)
        // only breaks ties between equal-count allocations.
        let mut sorted_q: Vec<f64> = spans
            .iter()
            .map(|span| f64::from(span.length_q))
            .filter(|len| *len > 0.0)
            .collect();
        sorted_q.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        // Lower middle: with an even count the upper middle can land on
        // a merge's inflated walk and inflate every bar reading.
        let bar_q = sorted_q
            .get((sorted_q.len().saturating_sub(1)) / 2)
            .copied()
            .or(sorted_q.last().copied())
            .unwrap_or(0.0);
        let total_q: f64 = spans.iter().map(|span| f64::from(span.length_q)).sum();
        let total_width: f32 = boxes.iter().map(|(x0, x1)| x1 - x0).sum();
        let space = placements[placement_base].space;
        // Cost weights: a segment of count deviation dominates; width
        // deviations are tie-breaks only.
        const COUNT_COST: f32 = 1.0;
        const WIDTH_COST: f32 = 0.15;
        // Per span: expected segment count, and whether the walk
        // overran the bar (an un-split oemer merge).
        let expected_bars: Vec<usize> = spans
            .iter()
            .map(|span| {
                let len = f64::from(span.length_q);
                let raw = if bar_q > 0.5 {
                    (len / bar_q).round() as usize
                } else {
                    1
                };
                if bar_q > 0.5 && len > bar_q + 0.5 {
                    raw.max(2)
                } else {
                    raw.max(1)
                }
            })
            .collect();
        let overfull: Vec<bool> = spans
            .iter()
            .map(|span| bar_q > 0.5 && f64::from(span.length_q) > bar_q + 0.5)
            .collect();
        let mut dp = vec![vec![f32::INFINITY; count + 1]; spans.len() + 1];
        let mut take = vec![vec![0_usize; count + 1]; spans.len() + 1];
        let mut prefix = vec![0.0_f32; count + 1];
        for (index, (x0, x1)) in boxes.iter().enumerate() {
            prefix[index + 1] = prefix[index] + (x1 - x0);
        }
        let mut takes = vec![0_usize; spans.len()];
        // Escalating attempts: first only merged measures may take one
        // segment beyond their count (the surplus belongs to a merge).
        // If no allocation closes the segment ledger — detection found
        // far more barlines than the spans can claim — let any measure
        // take one extra, then finally lift the cap entirely (a
        // straddled measure spanning several systems' boxes).
        for extra in 0..=2_usize {
            for row in &mut dp {
                row.iter_mut().for_each(|cell| *cell = f32::INFINITY);
            }
            for row in &mut take {
                row.iter_mut().for_each(|cell| *cell = 0);
            }
            dp[0][0] = 0.0;
            for (i, span) in spans.iter().enumerate() {
                let expected = if total_q > 0.0 {
                    (f64::from(total_width) * f64::from(span.length_q) / total_q) as f32
                } else {
                    0.0
                };
                let bars = expected_bars[i];
                let cap = bars
                    + match extra {
                        0 => if overfull[i] { 1 } else { 0 },
                        1 => 1,
                        _ => count,
                    };
                for t in 0..=count {
                    let base = dp[i][t];
                    if !base.is_finite() {
                        continue;
                    }
                    for taken in 0..=(count - t).min(cap) {
                        let actual = prefix[t + taken] - prefix[t];
                        let cost = base
                            + (taken as f64 - bars as f64).abs() as f32 * COUNT_COST
                            + ((actual - expected).abs() / space) * WIDTH_COST;
                        if cost < dp[i + 1][t + taken] {
                            dp[i + 1][t + taken] = cost;
                            take[i + 1][t + taken] = taken;
                        }
                    }
                }
            }
            if dp[spans.len()][count].is_finite() {
                let mut cursor = count;
                for i in (0..spans.len()).rev() {
                    takes[i] = take[i + 1][cursor];
                    cursor -= takes[i];
                }
                break;
            }
        }

        let mut first = 0_usize;
        for (span, taken) in spans.iter().zip(&takes) {
            let last = first + taken;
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
                for (index, (x0, x1)) in boxes[first..last].iter().enumerate() {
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
                        band: placement_base + system_of[first + index],
                    });
                }
            }
            first = last;
        }

        measure_offset += spans.len() as u32;
        placement_base += systems.len();
    }
    measure_offsets.push(measure_offset);

    // Header false-positive zone per band: every head left of the
    // band's first measure box edge is clef/key/time ink and never a
    // notehead. Anchored on the box edge, not the band edge: the box
    // opens right after the brace lead-in, so the zone hugs the header
    // ink wherever the lead-in is wide. When the lead-in walk moved
    // the box edge past the header, that edge already ends the header
    // — only a half-space of antialiasing can sit past it, and a wide
    // reach here would zone the first measure's own heads. Bands whose
    // box stayed put keep the wide reach: their header ink lies ahead
    // of the edge. And bands whose header was cropped off need no zone
    // at all — the ink it guards against is gone.
    let mut zones: Vec<Option<f32>> = vec![None; placements.len()];
    for measure in &measures {
        if header_cuts[measure.band] {
            continue;
        }
        let reach = if trim_moved[measure.band] {
            0.5
        } else {
            HEADER_ZONE_SPACES
        };
        let anchored = measure.x0 + placements[measure.band].space * reach;
        let slot = &mut zones[measure.band];
        *slot = Some(slot.map_or(anchored, |zone| zone.min(anchored)));
    }
    let header_zone: Vec<f32> = zones
        .into_iter()
        .zip(&placements)
        .zip(&header_cuts)
        .map(|((zone, placement), cut)| {
            if *cut {
                placement.x_offset
            } else {
                zone.unwrap_or(placement.x_offset + placement.space * 4.0)
            }
        })
        .collect();

    // Pass 4: the global ink-object map. Every band's surviving ink
    // components and detected noteheads, in strip pixels — the exact
    // pixel sets an ink-true recolor iterates. Bands never share ink
    // (white margins separate them), so per-band extraction sees
    // whole objects. This runs before the note pass so matching can
    // consume each band's heads.
    let mut heads_per_band: Vec<Vec<Head>> = Vec::with_capacity(placements.len());
    let mut objects = Vec::new();
    let mut rejected_cores = Vec::new();
    for (band, (placement, staff_rows)) in
        placements.iter().zip(&placement_staff_rows).enumerate()
    {
        let (band_objects, band_heads, band_rejects) = ink::extract_objects_with_rejects(
            &canvas,
            ink::Region {
                x: placement.x_offset.round() as u32,
                y: 0,
                w: placement.band_width,
                h: band_height,
            },
            placement.space,
            staff_rows,
            header_zone[band],
        );
        objects.extend(band_objects);
        heads_per_band.push(band_heads);
        rejected_cores.extend(band_rejects.into_iter().map(|reject| RejectedCore {
            band,
            cx: reject.cx,
            cy: reject.cy,
            core_w: reject.core_w,
            core_h: reject.core_h,
            area: reject.area,
            reason: reject.reason,
        }));
    }

    // Pass 5: note spots. Each prediction is first matched, band by
    // band in x order, to a detected head — the pixel detector's
    // placement beats the prediction wherever a head exists; notes
    // without a head fall back to the windowed snap, then to the
    // tightened prediction box.
    let mut notes: Vec<Option<NoteSpot>> = vec![None; score.sheet.len()];
    let mut skipped = 0_usize;
    let mut heads_matched = 0_usize;
    let mut ink_snapped = 0_usize;
    let mut inkless = 0_usize;
    let mut unmatched_heads = 0_usize;

    // Predictions grouped by band: place_note returns the band the
    // note's measure run lives in, and matching runs per band — a
    // head never leaves its band, so neither may a match.
    let mut predictions: Vec<Option<(f32, f32, f32)>> = vec![None; score.sheet.len()];
    let mut band_notes: Vec<Vec<usize>> = vec![Vec::new(); placements.len()];
    for (index, meta) in score.sheet.iter().enumerate() {
        match place_note(
            meta,
            &measure_runs,
            &measures,
            &placement_staff_rows,
            &page_systems,
            &measure_offsets,
        ) {
            Some((x, y, space, band)) => {
                predictions[index] = Some((x, y, space));
                band_notes[band].push(index);
            }
            None => skipped += 1,
        }
    }

    // Staff row spans per band, in strip coordinates — the pitch rows
    // each staff's notes may legitimately predict at (the matcher's
    // cross-staff test needs them).
    let mut staff_spans: Vec<Vec<(f32, f32)>> = Vec::with_capacity(placements.len());
    let mut span_base = 0_usize;
    for systems in page_systems.iter() {
        for system in systems.iter() {
            let placement = &placements[span_base];
            staff_spans.push(
                system
                    .staves
                    .iter()
                    .map(|staff| {
                        let top = (staff.lines[0] - placement.band_top) * placement.sy;
                        let bottom = (staff.lines[4] - placement.band_top) * placement.sy;
                        (top, bottom)
                    })
                    .collect(),
            );
            span_base += 1;
        }
    }

    for (band, note_indices) in band_notes.iter_mut().enumerate() {
        if note_indices.is_empty() {
            unmatched_heads += heads_per_band[band].len();
            continue;
        }
        let space = placements[band].space;
        // Both sides in scan order: heads by (x, y) — raster order is
        // not scan order, hollows trail filleds — and notes by their
        // predicted (x, y), which chord-mates share.
        let mut band_heads = heads_per_band[band].clone();
        band_heads.sort_by(|a, b| {
            a.cx.partial_cmp(&b.cx)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.cy.partial_cmp(&b.cy).unwrap_or(std::cmp::Ordering::Equal))
        });
        // Raster ties split a stacked chord's heads across a
        // sub-pixel x difference (105 vs 106), so plain (x, y) order
        // can run against the notes' pitch-row order and a strict
        // order constraint would strand a mate on nothing. Cluster
        // near-equal x — one chord's printed column — and order each
        // cluster by y: within the column, pitch rows are the truth.
        let cluster_tol = space * CHORD_TIE_SPACES;
        let mut clustered: Vec<Head> = Vec::with_capacity(band_heads.len());
        let mut column: Vec<Head> = Vec::new();
        for head in band_heads {
            if let Some(first) = column.first() {
                if head.cx - first.cx > cluster_tol {
                    column.sort_by(|a, b| {
                        a.cy.partial_cmp(&b.cy).unwrap_or(std::cmp::Ordering::Equal)
                    });
                    clustered.append(&mut column);
                }
            }
            column.push(head);
        }
        column.sort_by(|a, b| a.cy.partial_cmp(&b.cy).unwrap_or(std::cmp::Ordering::Equal));
        clustered.append(&mut column);
        let band_heads = clustered;
        note_indices.sort_by(|&a, &b| {
            let (ax, ay, _) = predictions[a].expect("band holds placed notes only");
            let (bx, by, _) = predictions[b].expect("band holds placed notes only");
            ax.partial_cmp(&bx)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| ay.partial_cmp(&by).unwrap_or(std::cmp::Ordering::Equal))
        });

        // Monotone assignment, one DP per band. A note's predicted x
        // comes from the beat fraction, and an engraver's spacing is
        // not linear: in dense measures the two orders diverge enough
        // that a greedy first-nearest match pairs wrong — stealing a
        // neighbour's head and stranding both sides (the medley page
        // held 122 unclaimed heads against 84 dark notes). So solve
        // the band whole: matched pairs keep scan order on both
        // sides — a head never serves two notes, a note claims at
        // most one head — and the total note-head distance is
        // minimal. Chord mates sharing a predicted x pair with the
        // stacked heads at the printed x in y order; a drifted
        // prediction prefers skipping over a long bad reach.
        let note_count = note_indices.len();
        let head_count = band_heads.len();
        let ledger = space * 2.5;
        // Pair costs in staff-space²; a pair beyond the y gate is
        // forbidden — an on-staff note must not claim a head an
        // octave away just because x lines up. Off-staff predictions
        // (cross-staff engraving, the odd mis-assigned staff) match
        // on x alone.
        let mut cost = vec![vec![f32::INFINITY; head_count]; note_count];
        for (i, &note_index) in note_indices.iter().enumerate() {
            let (x, y, _) = predictions[note_index].expect("band holds placed notes only");
            let on_staff = staff_spans[band]
                .iter()
                .any(|&(top, bottom)| y >= top - ledger && y <= bottom + ledger);
            for (j, head) in band_heads.iter().enumerate() {
                let dy = (head.cy - y).abs();
                if on_staff && dy > space * MATCH_GATE_Y_SPACES {
                    continue;
                }
                let dx = (head.cx - x).abs();
                // Reaches past the gate saturate: a system-start
                // measure's heads print inset past clef and key —
                // several spaces right of the box's beat-0 x — and a
                // dense measure's compressed spacing drifts too.
                // Skipping that ink would strand real heads, so
                // beyond the gate x stops carrying distance signal
                // and the y gate plus the order constraint decide.
                let reach = (dx / space).min(MATCH_GATE_X_SPACES);
                cost[i][j] = reach * reach + (dy * dy) / (space * space);
            }
        }
        // Skipping (note or head unmatched) costs what a full-gate
        // reach would, so a pair matches only when it beats leaving
        // both sides alone.
        let skip_cost = MATCH_GATE_X_SPACES * MATCH_GATE_X_SPACES;
        let mut total = vec![vec![f32::INFINITY; head_count + 1]; note_count + 1];
        // 0 = head j-1 stays unmatched, 1 = match, 2 = note i-1 stays
        // unmatched.
        let mut back = vec![vec![0_u8; head_count + 1]; note_count + 1];
        total[0][0] = 0.0;
        for i in 0..=note_count {
            for j in 0..=head_count {
                if i > 0 {
                    let candidate = total[i - 1][j] + skip_cost;
                    if candidate < total[i][j] {
                        total[i][j] = candidate;
                        back[i][j] = 2;
                    }
                    if j > 0 {
                        let pair = cost[i - 1][j - 1];
                        if pair.is_finite() {
                            let candidate = total[i - 1][j - 1] + pair;
                            if candidate < total[i][j] {
                                total[i][j] = candidate;
                                back[i][j] = 1;
                            }
                        }
                    }
                }
                if j > 0 {
                    let candidate = total[i][j - 1] + skip_cost;
                    if candidate < total[i][j] {
                        total[i][j] = candidate;
                        back[i][j] = 0;
                    }
                }
            }
        }
        let mut pairs = Vec::new();
        let (mut i, mut j) = (note_count, head_count);
        while i > 0 || j > 0 {
            match back[i][j] {
                1 => {
                    pairs.push((i - 1, j - 1));
                    i -= 1;
                    j -= 1;
                }
                2 => i -= 1,
                _ => j -= 1,
            }
        }
        pairs.reverse();

        let mut note_matched = vec![false; note_count];
        for &(ni, hj) in &pairs {
            note_matched[ni] = true;
            let note_index = note_indices[ni];
            let head = &band_heads[hj];
            let (min_x, min_y) = head
                .pixels
                .iter()
                .copied()
                .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
                .expect("a matched head carries pixels");
            let (max_x, max_y) = head
                .pixels
                .iter()
                .copied()
                .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
                .expect("a matched head carries pixels");
            let mut pixels = head.pixels.clone();
            pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            let track = score.notes.get(note_index).map_or(0, |note| note.track);
            notes[note_index] = Some(NoteSpot {
                x: head.cx,
                y: head.cy,
                half_w: ((max_x - min_x + 1) as f32 * 0.5).max(space * 0.35),
                half_h: ((max_y - min_y + 1) as f32 * 0.5).max(space * 0.3),
                pixels,
                origin: NoteSpotOrigin::HeadInk,
                track,
            });
            heads_matched += 1;
        }

        // Notes the assignment left unmatched: the snap fallback —
        // the nearest detection-grade head in the window. Its pixels
        // ride along, so the recolor lights the whole notehead by
        // membership instead of stroking a box around it.
        for (ni, &note_index) in note_indices.iter().enumerate() {
            if note_matched[ni] {
                continue;
            }
            let (x, y, _) = predictions[note_index].expect("band holds placed notes only");
            let snap = snap_spot_to_ink(
                &canvas,
                x,
                y,
                space,
                &placement_staff_rows[band],
                header_zone[band],
                SNAP_WINDOW,
            );
            let snapped = snap.is_some();
            let snapped_spot = snap.unwrap_or(SnappedSpot {
                x,
                y,
                half_w: space * FALLBACK_HALF_WIDTH_SPACES,
                half_h: space * FALLBACK_HALF_HEIGHT_SPACES,
                pixels: Vec::new(),
            });
            if snapped {
                ink_snapped += 1;
            } else {
                inkless += 1;
            }
            let mut pixels = snapped_spot.pixels;
            pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            let track = score.notes.get(note_index).map_or(0, |note| note.track);
            notes[note_index] = Some(NoteSpot {
                x: snapped_spot.x,
                y: snapped_spot.y,
                half_w: snapped_spot.half_w,
                half_h: snapped_spot.half_h,
                pixels,
                origin: if snapped {
                    NoteSpotOrigin::SnappedInk
                } else {
                    NoteSpotOrigin::Prediction
                },
                track,
            });
        }
        unmatched_heads += head_count - pairs.len();
    }

    // Pass 6: chord completion. A chord sounds as one and must light
    // as one — half-lit chords read as wrong notes. Two members are
    // completed at the *mate's* x — the mate's spot is where this
    // beat's heads actually print, a truth the prediction's linear
    // beat-fraction x misses by the engraving inset. First, members
    // still holding a bare prediction box while a mate found ink:
    // the snap pass ran wide around the prediction and its gates
    // found nothing, but the head may print too far right for that
    // window. Second, members whose snap landed on a mate's exact
    // spot — two notes riding one head means one of them took ink
    // that is not its own, usually a stacked head detection fused
    // away; the member's own prediction marks where its ink should
    // be. For both, a tight re-detection at (mate x, predicted pitch
    // row) runs first — the tight reach cannot steal a neighbouring
    // beat's head at the same pitch row — and failing that, the
    // canvas ink inside a head-scale ellipse there is recolored
    // outright: membership, no gates left to fail, the lit mate
    // vouching for the position. Members whose nearest ink-backed
    // mate is too far — a chord whose whole other staff failed —
    // keep their spots: a recolor no mate vouches for is the
    // stray-box paint this pipeline exists to refuse.
    let mut note_band = vec![0_usize; score.sheet.len()];
    for (band, note_indices) in band_notes.iter().enumerate() {
        for &index in note_indices {
            note_band[index] = band;
        }
    }
    let mut chord_groups: std::collections::BTreeMap<u64, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (index, note) in score.notes.iter().enumerate() {
        chord_groups
            .entry((note.start_time * 1000.0).round() as u64)
            .or_default()
            .push(index);
    }
    let mut chord_completed = 0_usize;
    for members in chord_groups.into_values() {
        if members.len() < 2 {
            continue;
        }
        // The chord's lit members: (spot y, spot x) — the vouching
        // anchors a completion may attach to. The track rides along:
        // a piano chord's members span the two staves, and
        // completion must cross between them — the printed chord's
        // x aligns across staves even though its rows do not.
        let anchors: Vec<(f32, f32, u16)> = members
            .iter()
            .filter_map(|&index| {
                let spot = notes[index].as_ref()?;
                matches!(spot.origin, NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk)
                    .then(|| {
                        (
                            spot.y,
                            spot.x,
                            score.notes.get(index).map_or(0, |n| n.track),
                        )
                    })
            })
            .collect();
        if anchors.is_empty() {
            continue;
        }
        // How many ink-backed members share each spot: a member
        // riding a mate's exact spot took ink that is not its own.
        let mut spot_counts: std::collections::BTreeMap<(i64, i64), usize> =
            std::collections::BTreeMap::new();
        for &index in &members {
            if let Some(spot) = notes[index]
                .as_ref()
                .filter(|spot| matches!(spot.origin, NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk))
            {
                *spot_counts
                    .entry(((spot.x * 2.0).round() as i64, (spot.y * 2.0).round() as i64))
                    .or_default() += 1;
            }
        }
        // The chord's printed column: the anchor x with the most
        // anchors within a space of it. Chords print stacked at one
        // x, so the dominant column is robust even when some anchors
        // sit on strangers.
        let column_space = members
            .iter()
            .find_map(|&i| predictions[i].map(|p| p.2))
            .unwrap_or(10.0);
        let mut column_x = 0.0_f32;
        let mut column_count = 0_usize;
        for &(_, anchor_x, _) in &anchors {
            let count = anchors
                .iter()
                .filter(|&&a| (a.1 - anchor_x).abs() <= column_space)
                .count();
            if count > column_count {
                column_count = count;
                column_x = anchor_x;
            }
        }
        // Anchors actually at the printed column. Non-empty whenever
        // the column vote found a pair — in particular whenever an
        // off-column member needs it below.
        let column_anchors: Vec<(f32, f32, u16)> = anchors
            .iter()
            .copied()
            .filter(|&a| (a.1 - column_x).abs() <= column_space)
            .collect();
        for &index in &members {
            let Some((_, py, space)) = predictions[index] else {
                continue;
            };
            let (Some(spot), track) = (
                notes[index].as_ref(),
                score.notes.get(index).map_or(0, |n| n.track),
            ) else {
                continue;
            };
            let riding = matches!(spot.origin, NoteSpotOrigin::SnappedInk)
                && spot_counts
                    .get(&((spot.x * 2.0).round() as i64, (spot.y * 2.0).round() as i64))
                    .copied()
                    .unwrap_or(0)
                    > 1;
            // Off-column members: their spot proved ink (usually a
            // solid head) far from the chord's column — a stranger's,
            // not their own. The column ink near their pitch row is
            // where their head prints with its mates.
            let off_column = column_count >= 2
                && matches!(
                    spot.origin,
                    NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk
                )
                && (spot.x - column_x).abs() > space * CHORD_OFF_COLUMN_SPACES;
            if !matches!(spot.origin, NoteSpotOrigin::Prediction)
                && !riding
                && !off_column
            {
                continue;
            }
            // The anchor pool: off-column members must not anchor to
            // ink off the column — their own stranger spot sits at
            // their exact pitch row and would win any nearest-by-y
            // vote, re-pointing them to the very head that stole
            // their match. Their head prints at the column, so only
            // column anchors may vouch for them.
            let pool = if off_column {
                &column_anchors
            } else {
                &anchors
            };
            let nearest = pool
                .iter()
                .copied()
                .min_by(|a, b| {
                    (a.0 - py).abs().partial_cmp(&(b.0 - py).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .expect("anchors checked non-empty");
            let (mate_y, mate_x, mate_track) = nearest;
            // The guard only rules out same-staff strangers (beyond
            // an octave the "mate" is wrong). A mate on the other
            // staff is this chord's other hand — the group shares
            // one onset by construction, and the shape gate below
            // keeps whatever ink gets gathered honest.
            let member_track = score.notes.get(index).map_or(0, |n| n.track);
            if mate_track == member_track
                && (py - mate_y).abs() > space * CHORD_GUARD_Y_SPACES
            {
                continue;
            }
            let band = note_band[index];
            let completed = snap_spot_to_ink(
                &canvas,
                mate_x,
                py,
                space,
                &placement_staff_rows[band],
                header_zone[band],
                CHORD_WINDOW,
            )
            .filter(|spot| !spot.pixels.is_empty())
            .unwrap_or_else(|| chord_force_ink(&canvas, mate_x, py, space));
            if completed.pixels.is_empty() {
                continue;
            }
            let mut pixels = completed.pixels;
            pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            notes[index] = Some(NoteSpot {
                x: completed.x,
                y: completed.y,
                half_w: completed.half_w,
                half_h: completed.half_h,
                pixels,
                origin: NoteSpotOrigin::ChordInk,
                track,
            });
            chord_completed += 1;
        }
    }

    // Pass 7: self-proof. A spot still holding a bare prediction after
    // matching, snap, and completion has ink nobody vouched for — most
    // often a member of a whole-chord stack the detector fused into
    // one tall component and rejected, so no mate ever lit to vouch
    // for it. The shape gate is what actually keeps non-head notation
    // dark; vouching only decides whose ink gets gathered. So gather
    // the ink in a head-scale ellipse at the prediction itself and
    // recolor it when — and only when — it has a notehead's
    // proportions. Paper, stems, beams, ledger lines, and accidentals
    // fail the gate and stay dark.
    let mut self_proved = 0_usize;
    for index in 0..score.sheet.len() {
        if notes[index]
            .as_ref()
            .is_none_or(|spot| spot.origin != NoteSpotOrigin::Prediction)
        {
            continue;
        }
        let Some((x, y, space)) = predictions[index] else {
            continue;
        };
        let proven = chord_force_ink(&canvas, x, y, space);
        if proven.pixels.is_empty() {
            continue;
        }
        let mut pixels = proven.pixels;
        pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let track = score.notes.get(index).map_or(0, |note| note.track);
        notes[index] = Some(NoteSpot {
            x: proven.x,
            y: proven.y,
            half_w: proven.half_w,
            half_h: proven.half_h,
            pixels,
            origin: NoteSpotOrigin::ProvenInk,
            track,
        });
        self_proved += 1;
    }

    let heads: Vec<Head> = heads_per_band.into_iter().flatten().collect();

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
        heads_matched,
        chord_completed,
        self_proved,
        unmatched_heads,
        rejected_cores,
        objects,
        heads,
        staff_rows: placement_staff_rows,
    })
}

/// Resolves one note's strip pixels: its measure's run gives x (beat
/// fraction across the run — merged measures span several boxes), the
/// band of the box its x falls in gives y (a long measure's run can
/// straddle a system break, so the run's own system is only a
/// fallback). Returns `(x, y, scaled staff space, band)` or `None`
/// when the measure got no run (page without reconciliation).
fn place_note(
    meta: &SheetNoteMeta,
    runs: &[MeasureRun],
    boxes: &[MeasureBox],
    staff_rows: &[Vec<f32>],
    page_systems: &[Vec<System>],
    measure_offsets: &[u32],
) -> Option<(f32, f32, f32, usize)> {
    let page = meta.page as usize;
    let id = measure_offsets.get(page).copied()? + meta.measure;
    let run = runs
        .binary_search_by(|run| run.measure.cmp(&id))
        .ok()
        .and_then(|index| runs.get(index))?;

    // Beat fraction across the measure.
    let frac = if meta.measure_len_q > 0.0 {
        (meta.position_q / meta.measure_len_q).clamp(0.0, 1.0)
    } else {
        0.0
    };

    // x: the beat fraction across the run, mapped through the run's
    // boxes. Boxes are the measure's real segments — a long measure's
    // run can straddle a system break, and the inter-band margin
    // splits its raw x span — so the note must land inside the box
    // holding its beat, not at a linear whole-run position that can
    // fall into the gap between bands. The walk weights boxes by
    // width, the same split that carves the measure's score time into
    // the boxes' score windows.
    let measure_boxes = match boxes
        .binary_search_by(|box_| box_.measure.cmp(&id))
        .ok()
    {
        // binary_search may land on *any* of a measure's equal-id
        // boxes — a merged measure spanning several boxes must not
        // lose its leading ones (a mid-run hit maps first beats into
        // a later box).
        Some(mut index) => {
            while index > 0 && boxes[index - 1].measure == id {
                index -= 1;
            }
            &boxes[index..]
        }
        None => &[],
    };
    let measure_boxes = match measure_boxes
        .iter()
        .position(|box_| box_.measure != id)
    {
        Some(end) => &measure_boxes[..end],
        None => measure_boxes,
    };
    let total_width: f32 = measure_boxes.iter().map(|box_| box_.x1 - box_.x0).sum();
    let mut x = run.x1;
    let mut band = None;
    if !measure_boxes.is_empty() {
        let mut target = frac * total_width;
        let last = measure_boxes.len() - 1;
        for (index, box_) in measure_boxes.iter().enumerate() {
            let width = box_.x1 - box_.x0;
            if target <= width || index == last {
                x = box_.x0 + target.min(width);
                band = Some(box_.band);
                break;
            }
            target -= width;
        }
    }
    let band = band.unwrap_or_else(|| {
        // No box holds this beat (a collapsed run): the run's system.
        let base: usize = (0..page).map(|p| page_systems[p].len()).sum();
        base + run.system
    });

    // y: the written pitch against the staff's line rows, in strip
    // coordinates (band-local, pre-scaled).
    let rows = staff_rows.get(band)?;
    let staff_index = (meta.staff as usize).min(rows.len() / 5).max(1) - 1;
    let rows = rows.get(staff_index * 5..staff_index * 5 + 5)?;
    let bottom_row = rows[4];
    let top_row = rows[0];
    let space = ((bottom_row - top_row) / 4.0).max(1.0);
    let steps = i32::from(meta.diatonic()) - i32::from(meta.bottom_line_diatonic);
    let y = bottom_row - (steps as f32) * space / 2.0;

    Some((x, y, space, band))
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
/// A snapped spot: the head's centre, its notehead-scale recolor
/// box, and the head's own pixels (strip coordinates) for exact
/// recolor.
struct SnappedSpot {
    x: f32,
    y: f32,
    half_w: f32,
    half_h: f32,
    pixels: Vec<(i32, i32)>,
}

/// The snap window's reach around its target, in staff spaces: right
/// of the target x and each way of the target y (left is always
/// [`SNAP_WINDOW_LEFT_SPACES`]). The snap pass uses the full reach;
/// chord completion passes a tighter one — at the lit mate's own x
/// there is little but this beat's heads, and a tight window cannot
/// reach the neighbouring beat's head at the same pitch row.
struct SnapWindow {
    reach_x_sp: f32,
    reach_y_sp: f32,
}

const SNAP_WINDOW: SnapWindow = SnapWindow {
    reach_x_sp: SNAP_WINDOW_WIDTH_SPACES,
    reach_y_sp: SNAP_WINDOW_HEIGHT_SPACES,
};

const CHORD_WINDOW: SnapWindow = SnapWindow {
    reach_x_sp: CHORD_WINDOW_SPACES,
    reach_y_sp: CHORD_WINDOW_SPACES,
};

/// Finds the notehead nearest the target, inside the snap window.
/// The target must pass the *detection* gates — the same pipeline
/// that builds the strip's head map, run over the window — because a
/// snap that accepted raw ink lit whatever head-scale blob was near:
/// eighth rests (a rest at 40s) and clef curls (every system-start
/// prediction, whose box lands on the brace-margin header) are
/// narrow, head-scale, and exactly what detection exists to refuse.
/// Returns the head's centre, a notehead-scale box, and the head's
/// own pixels (strip coordinates) so the highlight can recolor the
/// whole notehead by membership, or `None` when the window holds no
/// detection-grade head — the caller keeps its fallback.
fn snap_spot_to_ink(
    canvas: &RgbaImage,
    x: f32,
    y: f32,
    space: f32,
    staff_rows: &[f32],
    clef_zone: f32,
    window: SnapWindow,
) -> Option<SnappedSpot> {
    let width = canvas.width() as i64;
    let height = canvas.height() as i64;
    let wx0 = ((x - space * SNAP_WINDOW_LEFT_SPACES).floor() as i64).clamp(0, width);
    let wx1 = ((x + space * window.reach_x_sp).ceil() as i64).clamp(0, width);
    let wy0 = ((y - space * window.reach_y_sp).floor() as i64).clamp(0, height);
    let wy1 = ((y + space * window.reach_y_sp).ceil() as i64).clamp(0, height);
    // Detection's window: wider by the margin, so the objects keep
    // their full shape and the shape gates judge them whole.
    let mx0 = (wx0 - (space * SNAP_EXTRA_MARGIN_SPACES) as i64).max(0);
    let mx1 = (wx1 + (space * SNAP_EXTRA_MARGIN_SPACES) as i64).min(width);
    let my0 = (wy0 - (space * SNAP_EXTRA_MARGIN_SPACES) as i64).max(0);
    let my1 = (wy1 + (space * SNAP_EXTRA_MARGIN_SPACES) as i64).min(height);
    let w = (mx1 - mx0) as u32;
    let h = (my1 - my0) as u32;
    if w == 0 || h == 0 {
        return None;
    }

    // The window sits `my0` rows down the band, and detection sees
    // window-local rows — shift the band's staff rows to match.
    let rows: Vec<f32> = staff_rows.iter().map(|row| row - my0 as f32).collect();
    let (_, heads) = ink::extract_objects(
        canvas,
        ink::Region {
            x: mx0 as u32,
            y: my0 as u32,
            w,
            h,
        },
        space,
        &rows,
        clef_zone,
    );
    let centre_x = x.round();
    let centre_y = y.round();
    // Targets must sit in the snap window itself — the margin exists
    // only so detection sees whole shapes.
    heads
        .into_iter()
        .filter(|head| {
            head.cx >= wx0 as f32
                && head.cx <= wx1 as f32
                && head.cy >= wy0 as f32
                && head.cy <= wy1 as f32
        })
        .min_by(|a, b| {
            let da = (a.cx - centre_x).powi(2) + (a.cy - centre_y).powi(2);
            let db = (b.cx - centre_x).powi(2) + (b.cy - centre_y).powi(2);
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|head| {
            let min_x = head.pixels.iter().map(|&(x, _)| x).min().unwrap_or(0);
            let max_x = head.pixels.iter().map(|&(x, _)| x).max().unwrap_or(0);
            let min_y = head.pixels.iter().map(|&(_, y)| y).min().unwrap_or(0);
            let max_y = head.pixels.iter().map(|&(_, y)| y).max().unwrap_or(0);
            let half_w = (((max_x - min_x + 1) as f32 * 0.5).max(space * 0.35))
                .clamp(0.0, space * 1.1);
            let half_h = (((max_y - min_y + 1) as f32 * 0.5).max(space * 0.3))
                .clamp(0.0, space * 0.95);
            SnappedSpot {
                x: head.cx,
                y: head.cy,
                half_w,
                half_h,
                pixels: head.pixels,
            }
        })
}

/// Chord completion's force step: gathers the canvas ink inside a
/// head-scale ellipse at the prediction and returns it as the spot's
/// recolor pixels. No detection gates left to fail — the chord's lit
/// mates vouch for the position — but the gathered ink must still be
/// head-*shaped* ([`head_ink_shape`]): completion vouches for a
/// position, not for any ink that happens to sit there. Ink that
/// fails the shape gate (a beam, a stem, a ledger line, an
/// accidental) returns empty pixels and the caller keeps the
/// prediction box — the member stays dark rather than recoloring
/// notation that is not a notehead.
fn chord_force_ink(canvas: &RgbaImage, x: f32, y: f32, space: f32) -> SnappedSpot {
    let half_w = space * CHORD_HALF_WIDTH_SPACES;
    let half_h = space * CHORD_HALF_HEIGHT_SPACES;
    let width = i64::from(canvas.width());
    let height = i64::from(canvas.height());
    let wx0 = ((x - half_w).floor() as i64).clamp(0, width);
    let wx1 = ((x + half_w).ceil() as i64).clamp(wx0, width);
    let wy0 = ((y - half_h).floor() as i64).clamp(0, height);
    let wy1 = ((y + half_h).ceil() as i64).clamp(wy0, height);
    let mut pixels = Vec::new();
    if wx1 > wx0 && wy1 > wy0 {
        // Ink by the weak threshold's own lights: strict ink and the
        // antialiasing fringe both belong to the notehead being
        // recolored.
        let (strict, weak) = ink::dark_mask(
            canvas,
            wx0 as u32,
            wy0 as u32,
            (wx1 - wx0) as u32,
            (wy1 - wy0) as u32,
        );
        let stride = (wx1 - wx0) as usize;
        let centre_x = x - wx0 as f32;
        let centre_y = y - wy0 as f32;
        for ly in 0..wy1 - wy0 {
            for lx in 0..wx1 - wx0 {
                let dx = (lx as f32 + 0.5 - centre_x) / half_w;
                let dy = (ly as f32 + 0.5 - centre_y) / half_h;
                let index = ly as usize * stride + lx as usize;
                if dx * dx + dy * dy <= 1.0 && (strict[index] || weak[index]) {
                    pixels.push(((wx0 + lx) as i32, (wy0 + ly) as i32));
                }
            }
        }
    }
    if !head_ink_shape(&pixels, space) {
        return SnappedSpot {
            x,
            y,
            half_w,
            half_h,
            pixels: Vec::new(),
        };
    }
    SnappedSpot {
        x,
        y,
        half_w,
        half_h,
        pixels,
    }
}

/// Shape gate for forced recolor ink: does the gathered ink have a
/// notehead's proportions? A head is a ~1.3 × 1.0 staff-space slanted
/// blob; a beam is a thin diagonal, a stem a narrow column, a ledger
/// line a long low bar, an accidental a narrow stroke — each fails at
/// least one bound, and lighting any of them is the "coloring things
/// that are not notes" defect. Chord completion vouches for a
/// position, not for whatever ink happens to sit there.
fn head_ink_shape(pixels: &[(i32, i32)], space: f32) -> bool {
    if pixels.is_empty() {
        return false;
    }
    let (mut min_x, mut min_y) = (i32::MAX, i32::MAX);
    let (mut max_x, mut max_y) = (i32::MIN, i32::MIN);
    for &(x, y) in pixels {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let width = (max_x - min_x + 1) as f32 / space;
    let height = (max_y - min_y + 1) as f32 / space;
    // Ink bulk within the bounding box: heads are solid blobs, thin
    // strokes (beams, lines, stems) fill little of theirs.
    let fill = pixels.len() as f32
        / ((max_x - min_x + 1) as f32 * (max_y - min_y + 1) as f32);
    width >= 0.7 && height >= 0.5 && fill >= 0.45
}

/// Crops a horizontal band of rows out of a page image.
fn band_slice(image: &PageImage, y0: u32, height: u32) -> RgbaImage {
    let width = image.width as usize;
    let start = y0 as usize * width * 4;
    let end = start + height as usize * width * 4;
    let data = image.rgba[start..end.min(image.rgba.len())].to_vec();
    RgbaImage::from_raw(image.width, height, data).expect("band slice of exact size")
}

/// Crops rows *and* columns: one system's band, trimmed to the page x
/// range the strip keeps (ink extent, minus a repeated header on
/// every band after the first).
fn band_slice_cols(image: &PageImage, y0: u32, height: u32, x0: u32, width: u32) -> RgbaImage {
    let band = band_slice(image, y0, height);
    imageops::crop_imm(&band, x0, 0, width.max(1), height).to_image()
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

    /// `staff_page` with notehead-scale blobs (the layer fixture's
    /// geometry: 13×9 ellipses pass detection at space 10) at page
    /// positions.
    fn staff_page_with_heads(blobs: &[(f32, f32)]) -> PageImage {
        let mut image = staff_page();
        let mut canvas =
            RgbaImage::from_raw(image.width, image.height, image.rgba.clone())
                .expect("fixture canvas");
        for &(cx, cy) in blobs {
            fill_ellipse(&mut canvas, cx, cy, 6.0, 4.0);
        }
        image.rgba = canvas.into_raw();
        image
    }

    /// A one-page score: `blobs` are the printed noteheads, `metas`
    /// the score notes (each meta's pitch follows from its diatonic
    /// step; the audio events mirror it at the fixture's score times).
    fn head_score(blobs: &[(f32, f32)], metas: Vec<SheetNoteMeta>) -> TranscribedScore {
        const SEMITONES: [i32; 7] = [0, 2, 4, 5, 7, 9, 11];
        let notes: Vec<NoteEvent> = metas
            .iter()
            .map(|meta| {
                let pitch = 12 * (i32::from(meta.octave) + 1)
                    + SEMITONES[usize::from(meta.step)]
                    + i32::from(meta.alter);
                let start = f64::from(meta.measure) * 4.0
                    + f64::from(meta.position_q) * 4.0 / f64::from(meta.measure_len_q);
                NoteEvent {
                    pitch: pitch as u8,
                    start_time: start,
                    end_time: start + 1.0,
                    velocity: 100,
                    track: 0,
                    instrument: None,
                }
            })
            .collect();
        TranscribedScore {
            notes,
            sheet: metas,
            pages: vec![blob_page(blobs)],
            measures: vec![
                MeasureSpan { measure: 0, start_time: 0.0, duration: 4.0, length_q: 4.0 },
                MeasureSpan { measure: 1, start_time: 4.0, duration: 4.0, length_q: 4.0 },
            ],
            staves_per_system: 1,
        }
    }

    /// A score page carrying notehead blobs: the transcriber's page
    /// image plus its per-page measure table (two measures, the
    /// fixture's score timeline; only the global table merges pages).
    fn blob_page(blobs: &[(f32, f32)]) -> PageTranscription {
        PageTranscription {
            image: Some(staff_page_with_heads(blobs)),
            notes: Vec::new(),
            sheet: Vec::new(),
            measures: vec![
                MeasureSpan { measure: 0, start_time: 0.0, duration: 4.0, length_q: 4.0 },
                MeasureSpan { measure: 1, start_time: 4.0, duration: 4.0, length_q: 4.0 },
            ],
        }
    }

    /// A note meta on the fixture page. `steps` above the bottom line
    /// (E4, diatonic 30) set the pitch row: 0 = E4, 3 = A4.
    fn meta(measure: u32, position_q: f32, measure_len_q: f32, steps: i16) -> SheetNoteMeta {
        SheetNoteMeta {
            page: 0,
            measure,
            staff: 1,
            step: ((30 + steps - 28).rem_euclid(7)) as u8,
            alter: 0,
            octave: ((30 + steps) / 7) as i8,
            bottom_line_diatonic: 30,
            position_q,
            measure_len_q,
        }
    }

    #[test]
    fn chord_mates_consume_leading_heads_in_y_order() {
        // A system-start chord: beat-0 predictions sit far left of the
        // printed heads (the extension rule's territory), and two
        // stacked heads wait at the same x. Notes must pair with the
        // heads at their own pitch rows — sorted both sides, each
        // head consumed once, both recoloring exact head ink.
        let score = head_score(
            &[(105.0, 50.0), (105.0, 35.0)],
            vec![meta(0, 0.0, 4.0, 0), meta(0, 0.0, 4.0, 3)],
        );
        let strip = build_strip(&score, 1).expect("fixture builds");

        let low = &strip.notes[0];
        let high = &strip.notes[1];
        assert_eq!(low.as_ref().map(|s| s.origin), Some(NoteSpotOrigin::HeadInk));
        assert_eq!(high.as_ref().map(|s| s.origin), Some(NoteSpotOrigin::HeadInk));
        let (low_y, high_y) = match (low.as_ref(), high.as_ref()) {
            (Some(a), Some(b)) => (a.y, b.y),
            _ => panic!("both notes placed"),
        };
        assert!((low_y - 50.0).abs() < 2.0, "E4 on the bottom line: {low_y}");
        assert!((high_y - 35.0).abs() < 2.0, "A4 a step and a half up: {high_y}");
        assert!(!low.as_ref().unwrap().pixels.is_empty());
        assert!(!high.as_ref().unwrap().pixels.is_empty());
        assert_eq!(strip.heads_matched, 2);
    }

    #[test]
    fn a_gate_rejected_note_snaps_to_the_nearest_head() {
        // A prediction a step and a half off its pitch row (an OMR
        // pitch error): the 1-space matcher gate refuses the head,
        // and the snap takes it instead — detection-grade ink only,
        // carrying the head's pixels.
        let score = head_score(&[(185.0, 50.0)], vec![meta(1, 0.0, 4.0, 3)]);
        let strip = build_strip(&score, 1).expect("fixture builds");

        let spot = strip.notes[0].as_ref().expect("placed");
        assert_eq!(spot.origin, NoteSpotOrigin::SnappedInk);
        // The head prints at page x 185; band 0's strip offset (the
        // margin at the strip edge plus the band's own) puts it near
        // strip 233. Assert against the head itself — the snap must
        // land on the detected head, wherever the margins put it.
        let head_x = strip.heads[0].cx;
        assert!((spot.x - head_x).abs() < 2.0, "on the head at strip {head_x}: {}", spot.x);
        assert!((spot.y - strip.heads[0].cy).abs() < 2.0);
        assert!(!spot.pixels.is_empty(), "snap carries the head's pixels");
        assert_eq!(strip.heads_matched, 0);
        assert_eq!(strip.unmatched_heads, 1);
    }

    #[test]
    fn a_straddled_run_places_late_notes_in_their_box_band() {
        // One measure spanning two systems: its run covers both
        // bands' boxes, and a note three quarters through it must be
        // placed by the box its beat falls in — band 2's staff rows —
        // and matched against band 2's heads, not band 1's.
        // Two systems of one staff each: lines at 10..50 and
        // 90..130, the same barline columns in both.
        let width = 300_usize;
        let height = 140_usize;
        let mut rgba = vec![255_u8; width * height * 4];
        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
            rgba[index + 3] = 255;
        };
        for system_top in [10_usize, 90] {
            for line in 0..5 {
                for x in 0..width {
                    fill(x, system_top + line * 10, &mut rgba);
                }
            }
            for x in [20, 160, width - 1] {
                for y in system_top..system_top + 40 {
                    fill(x, y, &mut rgba);
                }
            }
        }
        // The straddled measure's late head: beat 6 of 8 lands in the
        // fourth box (band 2), whose prediction sits three quarters
        // across it — page x 260 keeps the head within the matcher's
        // 2.5-space gate of that prediction, on band 2's bottom line.
        let mut canvas = RgbaImage::from_raw(width as u32, height as u32, rgba)
            .expect("fixture canvas");
        fill_ellipse(&mut canvas, 260.0, 130.0, 6.0, 4.0);
        let image = PageImage {
            width: width as u32,
            height: height as u32,
            rgba: canvas.into_raw(),
        };

        let score = TranscribedScore {
            notes: vec![NoteEvent {
                pitch: 64,
                start_time: 6.0,
                end_time: 7.0,
                velocity: 100,
                track: 0,
                instrument: None,
            }],
            sheet: vec![meta(0, 6.0, 8.0, 0)],
            pages: vec![PageTranscription {
                image: Some(image),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: vec![MeasureSpan {
                    measure: 0,
                    start_time: 0.0,
                    duration: 8.0,
                    length_q: 8.0,
                }],
            }],
            measures: vec![MeasureSpan {
                measure: 0,
                start_time: 0.0,
                duration: 8.0,
                length_q: 8.0,
            }],
            staves_per_system: 1,
        };
        let strip = build_strip(&score, 1).expect("two systems build");
        assert_eq!(strip.measures.len(), 4, "one measure takes all four boxes");

        let spot = strip.notes[0].as_ref().expect("placed");
        assert_eq!(spot.origin, NoteSpotOrigin::HeadInk, "matched in its own band");
        assert!(
            spot.x > 500.0,
            "matched band 2's head (strip ≥ 372+), not band 1's: {}",
            spot.x
        );
    }

    #[test]
    fn heads_no_note_claims_count_as_unmatched() {
        let score = head_score(
            &[(105.0, 50.0), (230.0, 50.0)],
            vec![meta(0, 0.0, 4.0, 0)],
        );
        let strip = build_strip(&score, 1).expect("fixture builds");
        assert_eq!(strip.heads_matched, 1);
        assert_eq!(strip.unmatched_heads, 1);
        assert_eq!(strip.inkless_notes, 0);
    }

    #[test]
    fn a_raster_tie_pulls_the_cursor_back_for_the_chord_mate() {
        // Two stacked heads a raster-order tie apart (cx 105 vs 106 —
        // sorting puts the lower head first), and the notes sorted the
        // other way by their pitch rows. The first note matches the
        // *second* head; a cursor that only moves forward would
        // strand the mate on nothing. The pull-back rewinds over the
        // matched head's near-equal-x cluster so both pair up.
        let score = head_score(
            &[(105.0, 50.0), (106.0, 35.0)],
            vec![meta(0, 0.0, 4.0, 0), meta(0, 0.0, 4.0, 3)],
        );
        let strip = build_strip(&score, 1).expect("fixture builds");
        assert_eq!(strip.heads_matched, 2, "both chord-mates matched");
        assert_eq!(strip.unmatched_heads, 0);
        let low = strip.notes[0].as_ref().expect("low note placed");
        let high = strip.notes[1].as_ref().expect("high note placed");
        assert!((low.y - 50.0).abs() < 2.0, "low note on its own head");
        assert!((high.y - 35.0).abs() < 2.0, "high note on its own head");
        assert!(!low.pixels.is_empty() && !high.pixels.is_empty());
    }

    #[test]
    fn a_merged_measure_takes_two_segments_and_the_rest_stay_on_their_barlines() {
        // The medley page-2 defect: oemer's measures mix merged printed
        // bars (a 6-quarter walk over two barlines) with under-walked
        // ones, so the segment count outnumbers the measures. The old
        // duration-proportional split rounded cumulatively — one
        // inflated boundary pushed every following measure a bar late,
        // and highlights aimed at the wrong measure's ink. The DP
        // prices each measure's own take: the merged measure claims two
        // segments, every other measure keeps one, and the runs stay on
        // their printed barlines.
        let image = barline_page(&[20.0, 115.0, 210.0, 305.0, 400.0, 495.0, 590.0]);
        let span = |measure, length: f64| MeasureSpan {
            measure,
            start_time: 0.0,
            duration: length,
            length_q: length as f32,
        };
        let lengths = [3.0_f64, 6.0, 2.0, 2.0, 2.0, 3.0, 3.0];
        let score = TranscribedScore {
            notes: Vec::new(),
            sheet: Vec::new(),
            pages: vec![PageTranscription {
                image: Some(image),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: lengths
                    .iter()
                    .enumerate()
                    .map(|(measure, len)| span(measure as u32, *len))
                    .collect(),
            }],
            measures: lengths
                .iter()
                .enumerate()
                .map(|(measure, len)| span(measure as u32, *len))
                .collect(),
            staves_per_system: 1,
        };
        let strip = build_strip(&score, 1).expect("fixture builds");

        // Box left edges, from the barline columns: the page's single
        // system rescales at exactly 1.0 (the uniform band height is
        // this system's own height), and the first band's offset is two
        // margins (the strip's left edge plus the preceding band's
        // margin), so strip x = 2·MARGIN + page x.
        let edges: Vec<f32> = [20.0, 115.0, 210.0, 305.0, 400.0, 495.0, 590.0]
            .iter()
            .map(|x| 2.0 * MARGIN as f32 + x)
            .collect();
        let runs = &strip.measure_runs;
        assert_eq!(runs.len(), 7);
        assert_eq!(runs[0].x0, edges[0], "first measure on its own barline");
        assert_eq!(
            runs[1].x0, edges[1],
            "merged measure starts on the second barline"
        );
        assert_eq!(
            runs[1].x1, edges[3],
            "merged measure ends on the fourth barline (two segments)"
        );
        // Every later measure starts strictly right of its predecessor.
        for pair in runs.windows(2) {
            assert!(
                pair[1].x0 >= pair[0].x0,
                "runs advance left to right"
            );
        }
        // The final measure closes the page's last segment.
        assert_eq!(runs[6].x1, edges[6]);
    }

    #[test]
    fn a_surplus_segment_lands_on_the_merged_measure_not_a_neighbor() {
        // Page 3 of the medley: oemer under-walked a three-bar merge
        // to 6.5 quarters, and the page's systems hold one more
        // barline than the spans can claim. The surplus segment must
        // extend the merged measure (three boxes) — a plain measure
        // may never take a neighbor's segment, which would push every
        // later highlight a bar late.
        let image = barline_page(&[20.0, 120.0, 220.0, 320.0, 420.0]);
        let span = |measure, length: f64| MeasureSpan {
            measure,
            start_time: 0.0,
            duration: length,
            length_q: length as f32,
        };
        let lengths = [3.0_f64, 6.5];
        let score = TranscribedScore {
            notes: Vec::new(),
            sheet: Vec::new(),
            pages: vec![PageTranscription {
                image: Some(image),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: lengths
                    .iter()
                    .enumerate()
                    .map(|(measure, len)| span(measure as u32, *len))
                    .collect(),
            }],
            measures: lengths
                .iter()
                .enumerate()
                .map(|(measure, len)| span(measure as u32, *len))
                .collect(),
            staves_per_system: 1,
        };
        let strip = build_strip(&score, 1).expect("fixture builds");

        // Strip x = 2·MARGIN + page x (single system, scale 1.0).
        let edges: Vec<f32> = [20.0, 120.0, 220.0, 320.0, 420.0]
            .iter()
            .map(|x| 2.0 * MARGIN as f32 + x)
            .collect();
        let runs = &strip.measure_runs;
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].x0, edges[0]);
        assert_eq!(runs[0].x1, edges[1], "plain measure keeps its one box");
        assert_eq!(
            runs[1].x0, edges[1],
            "merged measure starts on its own barline"
        );
        assert_eq!(
            runs[1].x1, edges[4],
            "merged measure absorbs the surplus: three boxes"
        );
        let merged_boxes = strip
            .measures
            .iter()
            .filter(|box_| box_.measure == 1)
            .count();
        assert_eq!(merged_boxes, 3, "three segments under the merge");
    }

    /// A one-staff page with staff lines and barline columns at the
    /// given x positions (detection's raw material for measure boxes).
    fn barline_page(barlines: &[f32]) -> PageImage {
        let width = 620_usize;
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
        for x in barlines {
            let x = (*x as usize).min(width - 1);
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

    #[test]
    fn the_header_zone_kills_leading_false_heads() {
        // Head-scale ink within the header zone (the clef-ball
        // position: a few spaces past the first measure box) must
        // never become a head, while the same ink past the zone
        // detection keeps. The note — whose prediction sits at the
        // box edge, left of every surviving head — matches the real
        // head through the extension rule.
        let score = head_score(
            &[(40.0, 50.0), (105.0, 50.0)],
            vec![meta(0, 0.0, 4.0, 0)],
        );
        let strip = build_strip(&score, 1).expect("fixture builds");
        assert_eq!(strip.heads.len(), 1, "only the past-zone head survives: {}", strip.heads.len());
        assert!(strip.heads[0].cx > 140.0, "the survivor is the far head");
        assert_eq!(strip.heads_matched, 1);
        assert_eq!(strip.unmatched_heads, 0, "the zone ink was never a head");
        let spot = strip.notes[0].as_ref().expect("placed");
        assert_eq!(spot.origin, NoteSpotOrigin::HeadInk);
    }

    #[test]
    fn a_chord_member_on_coreless_bar_ink_stays_dark() {
        // A beat-0 chord: one mate's head prints and detection finds
        // it; the other's ink is a flat bar — head-scale in width but
        // coreless and only a third of a space tall, invisible to
        // every detection gate AND to the completion shape gate (a
        // beam-like sliver, not a notehead). The lit mate no longer
        // drags gate-refused ink along: completion vouches for a
        // position, not for whatever ink sits there, and recoloring
        // the bar is the "coloring things that are not notes" defect.
        // The bar note stays dark; the chord's proven head lights.
        let mut image = staff_page();
        {
            let mut canvas = RgbaImage::from_raw(image.width, image.height, image.rgba.clone())
                .expect("fixture canvas");
            fill_ellipse(&mut canvas, 105.0, 50.0, 6.0, 4.0);
            for y in 34..=36 {
                for x in 98..=112 {
                    canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
                }
            }
            image.rgba = canvas.into_raw();
        }
        let note = |pitch| NoteEvent {
            pitch,
            start_time: 0.0,
            end_time: 1.0,
            velocity: 100,
            track: 0,
            instrument: None,
        };
        let score = TranscribedScore {
            notes: vec![note(64), note(69)],
            sheet: vec![meta(0, 0.0, 4.0, 0), meta(0, 0.0, 4.0, 3)],
            pages: vec![PageTranscription {
                image: Some(image),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: vec![MeasureSpan {
                    measure: 0,
                    start_time: 0.0,
                    duration: 4.0,
                    length_q: 4.0,
                }],
            }],
            measures: vec![MeasureSpan {
                measure: 0,
                start_time: 0.0,
                duration: 4.0,
                length_q: 4.0,
            }],
            staves_per_system: 1,
        };
        let strip = build_strip(&score, 1).expect("fixture builds");
        let mate = strip.notes[0].as_ref().expect("mate placed");
        assert_eq!(mate.origin, NoteSpotOrigin::HeadInk, "the lit mate");
        let spot = strip.notes[1].as_ref().expect("bar note placed");
        assert_eq!(
            spot.origin,
            NoteSpotOrigin::Prediction,
            "bar ink is not a head and stays dark"
        );
        assert!(spot.pixels.is_empty(), "no ink rides along unproven");
        assert_eq!(strip.chord_completed, 0);
        assert_eq!(strip.heads_matched, 1);
    }

    #[test]
    fn a_chord_member_on_unproven_ink_stays_dark_even_with_a_lit_mate() {
        // A stacked chord: the upper member's own ink is a coreless
        // bar detection refuses, and completion re-runs for it at its
        // own pitch row — but the ink there fails the shape gate (a
        // 3px-tall bar is a beam sliver, not a head), so no ChordInk
        // is minted. The member stays dark: the chord's proven head
        // lights, and no notation outside real head ink recolors.
        let mut image = staff_page();
        {
            let mut canvas = RgbaImage::from_raw(image.width, image.height, image.rgba.clone())
                .expect("fixture canvas");
            fill_ellipse(&mut canvas, 105.0, 50.0, 6.0, 4.0);
            for y in 34..=36 {
                for x in 98..=112 {
                    canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
                }
            }
            image.rgba = canvas.into_raw();
        }
        let note = |pitch| NoteEvent {
            pitch,
            start_time: 0.0,
            end_time: 1.0,
            velocity: 100,
            track: 0,
            instrument: None,
        };
        let score = TranscribedScore {
            notes: vec![note(64), note(69)],
            sheet: vec![meta(0, 0.0, 4.0, 0), meta(0, 0.316, 4.0, 3)],
            pages: vec![PageTranscription {
                image: Some(image),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: vec![MeasureSpan {
                    measure: 0,
                    start_time: 0.0,
                    duration: 4.0,
                    length_q: 4.0,
                }],
            }],
            measures: vec![MeasureSpan {
                measure: 0,
                start_time: 0.0,
                duration: 4.0,
                length_q: 4.0,
            }],
            staves_per_system: 1,
        };
        let strip = build_strip(&score, 1).expect("fixture builds");
        let low = strip.notes[0].as_ref().expect("low member placed");
        assert_eq!(low.origin, NoteSpotOrigin::HeadInk);
        let upper = strip.notes[1].as_ref().expect("upper member placed");
        assert_eq!(
            upper.origin, NoteSpotOrigin::Prediction,
            "no ChordInk minted from gate-refused ink"
        );
        assert!(
            upper.pixels.is_empty(),
            "an unlit member carries no ink to recolor"
        );
        assert_eq!(strip.chord_completed, 0);
    }

    #[test]
    fn completion_rejects_beam_shaped_ink() {
        // The shape gate's direct fixture: a long, thin diagonal-ish
        // bar (a beam) crossing the completion ellipse gathers ink
        // that is head-scale in width but a fraction of a space tall —
        // exactly the "colored something that is not a note" shape.
        // head_ink_shape must refuse it while a real head passes.
        let beam: Vec<(i32, i32)> = (0..16)
            .flat_map(|dx| (0..2).map(move |dy| (dx, dy * 4 + (dx / 5))))
            .collect();
        let head: Vec<(i32, i32)> = (0..12)
            .flat_map(|dx: i32| {
                let h = 4 + (2 * dx).abs() / 3;
                (0..h).map(move |dy| (dx, dy + (4 - h.min(4)) / 2))
            })
            .collect();
        let space = 10.0_f32;
        assert!(!head_ink_shape(&beam, space), "a beam is not a head");
        assert!(head_ink_shape(&head, space), "a head passes");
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

        let spot = snap_spot_to_ink(&canvas, 43.0, 27.0, 8.0, &[24.0], 32.0, SNAP_WINDOW)
            .expect("notehead ink found");
        assert!((spot.x - 40.0).abs() < 2.0, "snapped x {} near the blob centre", spot.x);
        assert!((spot.y - 24.0).abs() < 2.0, "snapped y {} near the blob centre", spot.y);
        // The box stays notehead-scale, whatever the blob swallowed.
        assert!(spot.half_w <= 8.0 * 1.1 + 0.01, "half_w {} within notehead scale", spot.half_w);
        assert!(spot.half_h <= 8.0 * 0.95 + 0.01, "half_h {} within notehead scale", spot.half_h);
        // The snap carries the head's own pixels — the recolor lights
        // the whole notehead by membership, not a stroked box.
        assert!(
            !spot.pixels.is_empty(),
            "a snapped head carries its pixels for exact recolor"
        );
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
            snap_spot_to_ink(&canvas, 40.0, 28.0, 8.0, &[28.0], 32.0, SNAP_WINDOW).is_none(),
            "line-like ink is not a notehead"
        );
    }

    #[test]
    fn snap_prefers_the_notehead_over_a_beam_stub() {
        // A wide, thick beam stub (engraved beams run ~0.5-0.7 spaces
        // tall) sits nearer the prediction than the notehead does —
        // the snap must still take the notehead: stubs are exactly
        // the ink that made highlights land on beams, not notes.
        // The staff line the head sits on is part of that scene.
        let mut canvas = RgbaImage::from_pixel(80, 56, Rgba([255, 255, 255, 255]));
        for x in 0..80 {
            canvas.put_pixel(x, 38, Rgba([20, 20, 20, 255]));
        }
        for y in 20..25 {
            for x in 20..40 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
        fill_ellipse(&mut canvas, 34.0, 38.0, 5.0, 3.5);
        let spot = snap_spot_to_ink(&canvas, 32.0, 30.0, 8.0, &[38.0], 0.0, SNAP_WINDOW).expect("ink found");
        assert!(
            (spot.y - 38.0).abs() < 2.5,
            "must snap to the notehead (y≈38), not the beam stub (y≈22): got y={}",
            spot.y
        );
    }

    #[test]
    fn snap_without_ink_keeps_prediction() {
        let canvas = RgbaImage::from_pixel(80, 56, Rgba([255, 255, 255, 255]));
        assert!(snap_spot_to_ink(&canvas, 40.0, 28.0, 8.0, &[], 0.0, SNAP_WINDOW).is_none());
    }

    /// A two-system page: staff rows 10..50 and 90..130, the same
    /// barlines in both systems. The fair band cut puts the systems at
    /// rows 0..70 and 70..140, so the uniform band height is 70 and
    /// bands rescale at exactly 1.0 — strip x = band offset + page x.
    fn two_system_canvas() -> RgbaImage {
        let width = 300_usize;
        let height = 140_usize;
        let mut rgba = vec![255_u8; width * height * 4];
        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
            rgba[index + 3] = 255;
        };
        for system_top in [10_usize, 90] {
            for line in 0..5 {
                for x in 0..width {
                    fill(x, system_top + line * 10, &mut rgba);
                }
            }
            for x in [20, 160, width - 1] {
                for y in system_top..system_top + 40 {
                    fill(x, y, &mut rgba);
                }
            }
        }
        RgbaImage::from_raw(width as u32, height as u32, rgba).expect("fixture canvas")
    }

    fn canvas_page(canvas: RgbaImage) -> PageImage {
        PageImage {
            width: canvas.width(),
            height: canvas.height(),
            rgba: canvas.into_raw(),
        }
    }

    /// A one-page score over the given canvas: `measures` printed
    /// boxes (4.0 quarters each), notes derived from the metas the
    /// way `head_score` builds them.
    fn score_with_page(
        image: PageImage,
        metas: Vec<SheetNoteMeta>,
        measures: u32,
    ) -> TranscribedScore {
        const SEMITONES: [i32; 7] = [0, 2, 4, 5, 7, 9, 11];
        let span = |measure: u32| MeasureSpan {
            measure,
            start_time: f64::from(measure) * 4.0,
            duration: 4.0,
            length_q: 4.0,
        };
        let notes = metas
            .iter()
            .map(|meta| {
                let pitch = 12 * (i32::from(meta.octave) + 1)
                    + SEMITONES[usize::from(meta.step)]
                    + i32::from(meta.alter);
                let start = f64::from(meta.measure) * 4.0
                    + f64::from(meta.position_q) * 4.0 / f64::from(meta.measure_len_q);
                NoteEvent {
                    pitch: pitch as u8,
                    start_time: start,
                    end_time: start + 1.0,
                    velocity: 100,
                    track: 0,
                    instrument: None,
                }
            })
            .collect();
        TranscribedScore {
            notes,
            sheet: metas,
            pages: vec![PageTranscription {
                image: Some(image),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: (0..measures).map(span).collect(),
            }],
            measures: (0..measures).map(span).collect(),
            staves_per_system: 1,
        }
    }

    /// Reads the strip canvas at a strip point: true when it's ink.
    fn dark_at(strip: &SheetStrip, x: f32, y: f32) -> bool {
        let x = x.round() as i64;
        let y = y.round() as i64;
        let index = (y * i64::from(strip.width) + x) * 4;
        let (r, _g, _b) = (
            strip.rgba[index as usize],
            strip.rgba[index as usize + 1],
            strip.rgba[index as usize + 2],
        );
        r < 150
    }

    /// The band-0 head position that pins the strip's scale: a head
    /// printed at page `head_page_x` sits at 2·MARGIN + head_page_x·sx.
    fn scale_of(strip: &SheetStrip, head_page_x: f32) -> f32 {
        let spot = strip.notes[0].as_ref().expect("band 0 note placed");
        (spot.x - 2.0 * MARGIN as f32) / head_page_x
    }

    #[test]
    fn stitching_cuts_the_repeated_header_from_following_bands() {
        // Band 1 prints a clef + key signature before its first head.
        // The strip drops them (mid-gap cut at page 78), so band 1's
        // content lands 78·sx px left of where the same band without
        // a header would put it — the seam reads as one continuous
        // run instead of a restart.
        let build = |header: bool| {
            let mut canvas = two_system_canvas();
            if header {
                fill_ellipse(&mut canvas, 30.0, 110.0, 7.0, 16.0); // clef
                fill_ellipse(&mut canvas, 50.0, 110.0, 6.0, 4.0); // key accidental
            }
            fill_ellipse(&mut canvas, 106.0, 50.0, 6.0, 4.0);
            fill_ellipse(&mut canvas, 106.0, 130.0, 6.0, 4.0);
            // The first box's left edge is the lead-in gap, so the
            // beat-fraction run differs with the header: uncut it
            // spans (20..160), cut it spans (78..160) — the head at
            // page 106 sits at the same fraction of its own run.
            let position_q = if header { 1.365_85 } else { 2.457_142_9 };
            score_with_page(
                canvas_page(canvas),
                vec![meta(0, 0.0, 4.0, 0), meta(2, position_q, 4.0, 0)],
                4,
            )
        };
        let ctrl = build_strip(&build(false), 1).expect("clean page builds");
        let cut = build_strip(&build(true), 1).expect("headered page builds");

        let ctrl1 = ctrl.notes[1].as_ref().expect("band 1 note placed");
        let cut0 = cut.notes[0].as_ref().expect("band 0 note placed");
        let cut1 = cut.notes[1].as_ref().expect("band 1 note placed");
        assert_eq!(cut0.origin, NoteSpotOrigin::HeadInk);
        assert_eq!(cut1.origin, NoteSpotOrigin::HeadInk);
        assert_eq!(cut0.x, ctrl.notes[0].as_ref().expect("ctrl band 0").x,
            "band 0 keeps its own content");

        let sx = scale_of(&cut, 106.0);
        // Cut content: band offset (2·MARGIN + band 0 width + MARGIN)
        // plus the head's in-band position past the crop (106 − 78).
        let band1_offset = 2.0 * MARGIN as f32 + 299.0 * sx + MARGIN as f32;
        assert!(
            (cut1.x - (band1_offset + 28.0 * sx)).abs() < 2.0,
            "head at the cropped position: {} vs {}",
            cut1.x,
            band1_offset + 28.0 * sx
        );
        // The same page without header ink keeps the head 78·sx right:
        // exactly the dropped lead's width.
        assert!(
            (ctrl1.x - cut1.x - 78.0 * sx).abs() < 2.0,
            "shift equals the cut: {}",
            ctrl1.x - cut1.x
        );
        assert!(cut.width < ctrl.width);
        let expected = ((299.0 + 221.0) * sx) as u32 + 4 * MARGIN;
        assert!(
            cut.width.abs_diff(expected) <= 3,
            "band 1 is 221·sx wide: {} vs {expected}",
            cut.width
        );

        // The key accidental is physically gone from the canvas: at
        // the strip point where the uncut layout would print it
        // (in-band col 50, a row clear of the staff lines) the cut
        // strip holds band 1's empty page 128 instead.
        let key_x = band1_offset + 50.0 * sx;
        let key_y = cut1.y + (108.0 - 130.0) * sx;
        assert!(!dark_at(&cut, key_x, key_y), "the cut drops the accidental");
    }

    #[test]
    fn stitching_keeps_a_time_signature_glyph_on_the_band_that_changes_meter() {
        // Band 1's lead-in ends in a tall, narrow glyph: a time
        // signature (the meter changes here). The cut moves to the
        // glyph's left edge (page 44), not the mid-gap lead end (77) —
        // the meter prints, the clef before it still drops.
        let mut canvas = two_system_canvas();
        fill_ellipse(&mut canvas, 30.0, 110.0, 6.0, 16.0); // clef, cols 24..36
        // Time signature: two stacked digits (cols 44..54), one in
        // each space flanking the middle line — tall (38 px) and
        // narrow (11 px) together, but each digit covers well under
        // the barline-coverage threshold so detection never mistakes
        // the glyph for a barline.
        for x in 44..=54 {
            for y in 91..=103 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
            for y in 117..=129 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
        fill_ellipse(&mut canvas, 106.0, 50.0, 6.0, 4.0);
        fill_ellipse(&mut canvas, 106.0, 130.0, 6.0, 4.0);
        let score = score_with_page(
            canvas_page(canvas),
            // The run is the lead-trimmed box (77.5..160): the head at
            // 106 sits 28.5/82.5 of the way across it.
            vec![meta(0, 0.0, 4.0, 0), meta(2, 1.381_82, 4.0, 0)],
            4,
        );
        let strip = build_strip(&score, 1).expect("fixture builds");

        let cut1 = strip.notes[1].as_ref().expect("band 1 note placed");
        assert_eq!(cut1.origin, NoteSpotOrigin::HeadInk);
        let sx = scale_of(&strip, 106.0);
        let band1_offset = 2.0 * MARGIN as f32 + 299.0 * sx + MARGIN as f32;
        // Cut at the glyph (44): the head sits (106−44)·sx in-band.
        // A blind mid-gap cut (77) would put it at +29·sx — 33 px off.
        assert!(
            (cut1.x - (band1_offset + 62.0 * sx)).abs() < 2.0,
            "crop starts at the meter glyph: {}",
            cut1.x
        );
        // The first band-1 measure box opens at the lead-in gap
        // (page 77.5), remapped through the 44 px crop: strip_x puts
        // it 33.5·sx into the band.
        let box0 = &strip.measures[2];
        assert!(
            (box0.x0 - (band1_offset + 33.5 * sx)).abs() < 2.5,
            "box edge remapped through the crop: {}",
            box0.x0
        );
        // The glyph itself prints: its upper digit's ink at page
        // (49, 95) — a row clear of the staff lines — survives the
        // crop, and the dropped clef's column (page 74, in-band) is
        // white paper.
        assert!(
            dark_at(&strip, band1_offset + 5.0 * sx, cut1.y - 35.0 * sx),
            "the time signature survives"
        );
        assert!(
            !dark_at(&strip, band1_offset + 30.0 * sx, cut1.y - 6.0 * sx),
            "the clef before it is gone"
        );
    }

    #[test]
    fn stitching_keeps_the_first_bands_header() {
        // Band 0 opens the piece: its clef + key signature stay, and
        // their ink never shifts content — the same page with and
        // without a header lays out identically.
        let build = |header: bool| {
            let mut canvas = RgbaImage::from_pixel(300, 60, Rgba([255, 255, 255, 255]));
            let fill = |x: usize, y: usize, canvas: &mut RgbaImage| {
                canvas.put_pixel(x as u32, y as u32, Rgba([20, 20, 20, 255]));
            };
            for line in 0..5 {
                for x in 0..300 {
                    fill(x, 10 + line * 10, &mut canvas);
                }
            }
            for x in [20_usize, 160, 299] {
                for y in 10..50 {
                    fill(x, y, &mut canvas);
                }
            }
            if header {
                fill_ellipse(&mut canvas, 30.0, 30.0, 7.0, 16.0); // clef
                fill_ellipse(&mut canvas, 50.0, 30.0, 6.0, 4.0); // key accidental
            }
            // The head sits far enough past the header that no
            // header-scale gap precedes it — the box spans (20..160)
            // either way, one beat fraction serves both builds.
            fill_ellipse(&mut canvas, 156.0, 50.0, 6.0, 4.0);
            score_with_page(canvas_page(canvas), vec![meta(0, 3.885_7, 4.0, 0)], 2)
        };
        let ctrl = build_strip(&build(false), 1).expect("clean page builds");
        let kept = build_strip(&build(true), 1).expect("headered page builds");

        let spot = kept.notes[0].as_ref().expect("note placed");
        let ctrl_spot = ctrl.notes[0].as_ref().expect("ctrl note placed");
        assert_eq!(spot.origin, NoteSpotOrigin::HeadInk);
        assert_eq!(spot.x, ctrl_spot.x, "band 0's header shifts nothing");
        assert_eq!(kept.width, ctrl.width);

        // The key accidental still prints (page 50, row 28 — clear
        // of the staff lines).
        let sx = scale_of(&kept, 156.0);
        assert!(
            dark_at(&kept, 2.0 * MARGIN as f32 + 50.0 * sx, spot.y - 22.0 * sx),
            "the opening signature stays visible"
        );
    }
}
