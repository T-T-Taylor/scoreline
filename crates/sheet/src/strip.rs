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
    #[error("page {0} has no image — build the strip from transcribe_score(), not pdf_to_notes()")]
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

impl NoteSpotOrigin {
    /// The QA/bundle name for this mint (`HeadInk`, `ChordInk`, …) —
    /// carried on every highlight so a light sitting on the wrong ink
    /// names its maker.
    pub fn origin_name(&self) -> &'static str {
        match self {
            NoteSpotOrigin::HeadInk => "HeadInk",
            NoteSpotOrigin::SnappedInk => "SnappedInk",
            NoteSpotOrigin::ChordInk => "ChordInk",
            NoteSpotOrigin::ProvenInk => "ProvenInk",
            NoteSpotOrigin::Prediction => "Prediction",
        }
    }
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
    /// Prediction spots the post-warp rescue found ink for: the
    /// uniform-measure warp moved the canvas out from under a
    /// beat-fraction prediction, and the local sweep re-gathered the
    /// head it had been passing by. Same [`NoteSpotOrigin::ProvenInk`]
    /// mint as self-proof, tracked separately for the coverage audit.
    pub rescued: usize,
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
    /// Per sheet index (1:1 with `notes`): the staff space the strip
    /// builder's prediction used for that note, px — the scale the
    /// ink-minting passes gathered at. Diagnostic: the coverage audit
    /// re-probes a dark note with the exact space the build used.
    pub note_space: Vec<Option<f32>>,
    /// Bands whose crop sliced through printed ink at their left edge:
    /// the header cut ran past the header and chopped a note (usually
    /// a ledger-line first note whose stem read as a time signature),
    /// or the ink-extent crop clipped a glyph. Every band starts its
    /// crop in whitespace by design, so ink on column 0 is always a
    /// defect — surfaced in the bundle's QA so a build that mangles
    /// its own paper says so.
    pub sliced_bands: Vec<SlicedBand>,
    /// Per band (in placement order): the original system header kept
    /// for excerpt crops. `None` only for a band with no printable
    /// header (e.g. synthetic fixtures without measure boxes).
    pub band_headers: Vec<Option<BandHeader>>,
}

/// One band's original printed system header — the system-start barline,
/// clefs, key signature and any time signature printed at that system —
/// kept at the strip's band scale. A full strip drops repeated headers on
/// bands after the first so the music reads as one continuous system;
/// [`SheetStrip::crop_to_measures`] restores the right header in front of
/// an excerpt that opens away from the strip's original start.
#[derive(Debug, Clone, PartialEq)]
pub struct BandHeader {
    /// RGBA8 pixels, `width × strip.height × 4`, opaque.
    pub rgba: Vec<u8>,
    /// Header width in strip pixels.
    pub width: u32,
    /// True when the full strip cut this header off the band (a meter
    /// change may have kept only its time signature).
    pub cut: bool,
}

/// One band whose left edge carries sliced ink.
#[derive(Debug, Clone, PartialEq)]
pub struct SlicedBand {
    /// Band index (placement order).
    pub band: usize,
    /// Page the band cropped from.
    pub page: usize,
    /// System index on that page.
    pub system: usize,
}

/// What the strip's ink-minting passes would produce at one strip
/// position — the gather probe's answer. The coverage audit calls it to
/// learn why a note's prediction never gathered proven ink (which pass
/// would fire there, and on what distance or shape criterion it failed).
#[derive(Debug, Clone, PartialEq)]
pub struct GatherProbe {
    /// Staff space assumed for the gather.
    pub space: f32,
    /// The force gather ([`chord_force_ink`]) at the position.
    pub force: ProbeForce,
    /// The nearest detection-grade head inside the snap window of the
    /// position, if any.
    pub snap: Option<ProbeSnap>,
}

/// The force gather's raw outcome at one position.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeForce {
    /// Gathered ink pixels before the shape gate decided.
    pub pixels: usize,
    /// The shape-gate numbers over those pixels. `None` when the gate
    /// refused on bounding-box or fill bounds before the centre split.
    pub shape: Option<HeadShape>,
}

/// A detection-grade head the probe found near a position.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeSnap {
    /// Head centre, strip x/y.
    pub cx: f32,
    pub cy: f32,
    /// Distance from the probed position, px.
    pub dist_px: f32,
    /// Head ink pixels.
    pub pixels: usize,
}

impl SheetStrip {
    /// Crops the strip horizontally to just the measures whose global ids
    /// appear in `measure_ids` (a contiguous played excerpt). When the
    /// excerpt opens away from the very start of the score (mid-system or
    /// on a band whose repeated header was cut), the band's original
    /// printed header — clefs, key signature and its time signature — is
    /// restored in front of the first kept measure so the excerpt still
    /// reads as a complete piece of notation. The crop ends at the last
    /// kept measure's right edge (or the strip's trailing margin when the
    /// excerpt reaches the end). All x coordinates (measure boxes/runs,
    /// note spots, heads, ink objects) shift into the new origin. Returns
    /// `false` when no requested measure has a box on the strip, leaving
    /// the strip unchanged.
    pub fn crop_to_measures(&mut self, measure_ids: &[u32]) -> bool {
        if measure_ids.is_empty() || self.width == 0 || self.height == 0 {
            return false;
        }
        let keep: std::collections::HashSet<u32> = measure_ids.iter().copied().collect();
        let Some(first_index) = self
            .measures
            .iter()
            .position(|measure| keep.contains(&measure.measure))
        else {
            return false;
        };
        let Some(last_index) = self
            .measures
            .iter()
            .rposition(|measure| keep.contains(&measure.measure))
        else {
            return false;
        };
        let first_box = self.measures[first_index];
        let first_band_measure = self
            .measures
            .iter()
            .find(|measure| measure.band == first_box.band)
            .map(|measure| measure.measure);
        let opens_band = first_band_measure == Some(first_box.measure);
        let header = self
            .band_headers
            .get(first_box.band)
            .and_then(|header| header.as_ref());
        // The full strip already carries the header of its opening band
        // (and of titled movement starts). Any other opening needs the
        // header restored: an excerpt that starts mid-system lost it with
        // the omitted earlier measures, and a cut band starts after its
        // clefs (only a changed meter glyph may remain).
        let restore_header = header.filter(|header| !(opens_band && !header.cut));
        let left = if restore_header.is_some() {
            // Start the music at the first kept measure's own edge; the
            // restored header ends exactly there, so a meter glyph kept
            // on a cut band is not repeated twice.
            first_box.x0.max(0.0)
        } else if first_index == 0 {
            0.0
        } else {
            self.measures[first_index - 1].x1.min(first_box.x0).max(0.0)
        };
        let last_box = self.measures[last_index];
        let right = if last_index + 1 == self.measures.len() {
            self.width as f32
        } else {
            last_box
                .x1
                .ceil()
                .clamp(0.0, self.width as f32)
                .max(left + 1.0)
        };
        let left_px = left.floor().max(0.0) as u32;
        let right_px = right
            .ceil()
            .min(self.width as f32)
            .max((left_px + 1) as f32) as u32;
        if right_px <= left_px || right_px > self.width {
            return false;
        }
        // Restored headers get the same outer paper margin the full
        // strip starts with, then the original header pixels.
        let header_margin = MARGIN * 2;
        let header_cols = restore_header.map_or(0, |header| header_margin + header.width);
        let shift_x = left_px as f32 - header_cols as f32;
        let shift_px = left_px as i32 - header_cols as i32;
        let new_width = header_cols + (right_px - left_px);

        // Crop the RGBA canvas row by row, prepending the restored
        // header (over opaque white paper) when there is one.
        let old_stride = self.width as usize * 4;
        let new_stride = new_width as usize * 4;
        let column_offset = left_px as usize * 4;
        let kept_stride = (right_px - left_px) as usize * 4;
        let mut rgba = vec![255_u8; new_stride * self.height as usize];
        for row in 0..self.height as usize {
            let source = row * old_stride + column_offset;
            let target = row * new_stride + header_cols as usize * 4;
            rgba[target..target + kept_stride]
                .copy_from_slice(&self.rgba[source..source + kept_stride]);
            if let Some(header) = restore_header {
                let header_stride = header.width as usize * 4;
                let header_row = &header.rgba[row * header_stride..(row + 1) * header_stride];
                let header_target = row * new_stride + header_margin as usize * 4;
                rgba[header_target..header_target + header_stride].copy_from_slice(header_row);
            }
        }
        self.rgba = rgba;
        self.width = new_width;
        self.band_headers.clear();

        self.measures
            .retain(|measure| keep.contains(&measure.measure));
        for measure in &mut self.measures {
            measure.x0 -= shift_x;
            measure.x1 -= shift_x;
        }
        self.measure_runs.retain(|run| keep.contains(&run.measure));
        for run in &mut self.measure_runs {
            run.x0 -= shift_x;
            run.x1 -= shift_x;
        }
        for spot in self.notes.iter_mut().flatten() {
            spot.x -= shift_x;
            for pixel in &mut spot.pixels {
                pixel.0 -= shift_px;
            }
        }
        for object in &mut self.objects {
            object.x0 -= shift_px;
            object.x1 -= shift_px;
            for pixel in &mut object.pixels {
                pixel.0 -= shift_px;
            }
        }
        let left_f = shift_x;
        let right_f = shift_x + new_width as f32;
        self.heads
            .retain(|head| head.cx >= left_f && head.cx < right_f);
        for head in &mut self.heads {
            head.cx -= shift_x;
            for pixel in &mut head.pixels {
                pixel.0 -= shift_px;
            }
        }
        self.rejected_cores
            .retain(|core| core.cx >= left_f && core.cx < right_f);
        for core in &mut self.rejected_cores {
            core.cx -= shift_x;
        }
        true
    }

    /// Diagnostic probe, no mutation: applies the strip's ink-minting
    /// passes to one position on the stored canvas. `space` is the
    /// staff space of the note whose prediction is being probed. The
    /// coverage audit uses it to turn a "note never lights" report
    /// into the exact pass verdict at the prediction (and at candidate
    /// rescue positions, like a lit chord-mate's column).
    pub fn probe_gather(&self, x: f32, y: f32, space: f32) -> GatherProbe {
        let canvas = RgbaImage::from_raw(self.width, self.height, self.rgba.clone())
            .expect("strip canvas is a valid RgbaImage");
        let raw = chord_force_ink_raw(&canvas, x, y, space);
        let shape = head_ink_shape_stats(&raw, space);
        let band = self
            .measures
            .iter()
            .find(|b| x >= b.x0 && x < b.x1)
            .map(|b| b.band)
            .unwrap_or(0);
        let rows = self.staff_rows.get(band).map(Vec::as_slice).unwrap_or(&[]);
        let snap = snap_spot_to_ink(&canvas, x, y, space, rows, f32::NEG_INFINITY, SNAP_WINDOW)
            .map(|spot| ProbeSnap {
                cx: spot.x,
                cy: spot.y,
                dist_px: ((spot.x - x).powi(2) + (spot.y - y).powi(2)).sqrt(),
                pixels: spot.pixels.len(),
            });
        GatherProbe {
            space,
            force: ProbeForce {
                pixels: raw.len(),
                shape: (shape.width_sp > 0.0).then_some(shape),
            },
            snap,
        }
    }
}

/// Where one system's band landed on the strip. Systems are indexed
/// globally: page by page, in detection order within the page.
#[derive(Debug, Clone, Copy)]
struct Placement {
    /// Page the band came from — indexes the page's vector glyphs.
    page: usize,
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

/// Geometry of the printed system header, read from the vector glyph
/// table: the clefs, any key signature, and a time signature when one
/// is printed at this system. Used to place the repeated-header cut in
/// the white gap after the header, before any first-measure ink — a
/// first note's accidental and the lyric line under it both start
/// left of the notehead, so cutting near the notehead would slice them.
#[derive(Debug, Clone, Copy)]
struct GlyphHeaderInfo {
    /// Right edge of the clefs and key signature — the part every
    /// repeated-header cut must remove.
    dropped_right: f32,
    /// Right edge of the full header including a printed time signature.
    full_right: f32,
    /// Left edge of the printed time signature, which a repeated-header
    /// cut leaves behind on the strip (meters only print where they change).
    time_signature_left: Option<f32>,
}

fn is_accidental_glyph(glyph: &scoreline_pdf_input::pdf::PageGlyph) -> bool {
    // SMuFL notation fonts (Bravura, Petaluma, ...) map accidentals to
    // Private Use Area code points (U+E260 flat, U+E261 natural,
    // U+E262 sharp, ...), not the ASCII/musical-symbol characters a
    // few legacy fonts expose. Missing those left the repeated key
    // signature flats printed on every continuation system after the
    // clefs were cut off.
    matches!(
        glyph.symbol,
        '#' | 'b' | 'n' | '♯' | '♭' | '♮' | '𝄪' | '𝄫' | '\u{e260}'..='\u{e2ff}'
    )
}

/// Finds time-signature clusters on one staff inside `x_min..x_max`:
/// narrow glyphs sharing an x column whose combined height fills most
/// of the staff (two stacked digits, or one tall glyph in some fonts).
/// Each digit is itself tall (a notehead is ~1 space tall, a meter
/// digit ~2), which keeps stacked chord noteheads from reading as a
/// meter when scanning a whole system. Returns `(left, top, right,
/// bottom)` boxes in left-to-right order.
fn time_signature_clusters_on_staff(
    glyphs: &[scoreline_pdf_input::pdf::PageGlyph],
    staff: &crate::detect::Staff,
    x_min: f32,
    x_max: f32,
) -> Vec<(f32, f32, f32, f32)> {
    let space = staff.space;
    let top = staff.lines[0];
    let bottom = staff.lines[4];
    let mut candidates: Vec<&scoreline_pdf_input::pdf::PageGlyph> = glyphs
        .iter()
        .filter(|glyph| {
            glyph.y >= top
                && glyph.y <= bottom
                && glyph.left >= x_min
                && glyph.left < x_max
                && (glyph.right - glyph.left) <= 1.9 * space
                && (glyph.bottom - glyph.top) >= 1.4 * space
        })
        .collect();
    candidates.sort_by(|a, b| {
        a.left
            .partial_cmp(&b.left)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut clusters = Vec::new();
    let mut index = 0_usize;
    while index < candidates.len() {
        let mut left = candidates[index].left;
        let mut right = candidates[index].right;
        let mut top_y = candidates[index].top;
        let mut bottom_y = candidates[index].bottom;
        let mut next = index + 1;
        while next < candidates.len() && candidates[next].left <= right + 0.25 * space {
            let glyph = candidates[next];
            left = left.min(glyph.left);
            right = right.max(glyph.right);
            top_y = top_y.min(glyph.top);
            bottom_y = bottom_y.max(glyph.bottom);
            next += 1;
        }
        if right - left <= 1.9 * space
            && bottom_y - top_y >= 2.8 * space
            && top_y >= top - 0.5 * space
            && bottom_y <= bottom + 0.5 * space
        {
            clusters.push((left, top_y, right, bottom_y));
        }
        index = next;
    }
    clusters
}

/// Finds time-signature glyph boxes on every staff of the system, so
/// meter ink anywhere on the system can be kept out of the notehead
/// and highlight sets.
fn time_signature_boxes(
    glyphs: &[scoreline_pdf_input::pdf::PageGlyph],
    system: &System,
    x_min: f32,
    x_max: f32,
) -> Vec<(f32, f32, f32, f32)> {
    system
        .staves
        .iter()
        .flat_map(|staff| time_signature_clusters_on_staff(glyphs, staff, x_min, x_max))
        .collect()
}

/// Finds time-signature clusters on the top staff inside `x_min..x_max`:
/// one or more narrow glyphs sharing an x column whose combined height
/// fills most of the staff (two stacked digits, or one tall glyph in
/// some fonts). Returns `(left, right)` pairs in left-to-right order.
fn time_signature_clusters(
    glyphs: &[scoreline_pdf_input::pdf::PageGlyph],
    system: &System,
    x_min: f32,
    x_max: f32,
) -> Vec<(f32, f32)> {
    let Some(staff) = system.staves.first() else {
        return Vec::new();
    };
    time_signature_clusters_on_staff(glyphs, staff, x_min, x_max)
        .into_iter()
        .map(|(left, _, right, _)| (left, right))
        .collect()
}

/// Whether a point lies inside any of the boxes (inclusive).
fn in_any_box(boxes: &[(f32, f32, f32, f32)], x: f32, y: f32) -> bool {
    boxes
        .iter()
        .any(|&(x0, y0, x1, y1)| x >= x0 && x <= x1 && y >= y0 && y <= y1)
}

/// Whether a system prints a cautionary time signature at its trailing
/// edge (the meter printed at the end of the last measure before a
/// system break often repeats at the next system's start; keeping both
/// would print the meter twice at the seam).
fn system_has_trailing_time_signature(
    glyphs: &[scoreline_pdf_input::pdf::PageGlyph],
    system: &System,
) -> bool {
    let Some(space) = system.staves.first().map(|s| s.space) else {
        return false;
    };
    let Some(&(_, right)) = system.measure_boxes().last() else {
        return false;
    };
    let left_limit = right - 8.0 * space;
    // A courtesy meter may print just inside the last measure or in the
    // margin after its closing barline; scan past the barline to catch it.
    let clusters = time_signature_clusters(glyphs, system, left_limit, right + 6.0 * space);
    !clusters.is_empty()
}

fn glyph_header_info(
    glyphs: &[scoreline_pdf_input::pdf::PageGlyph],
    system: &System,
) -> Option<GlyphHeaderInfo> {
    let space = system.staves.first()?.space;
    let top = system.staves.first()?.lines[0];
    let bottom = system.staves.last()?.lines[4];
    let measure_right = system
        .measure_boxes()
        .first()
        .map(|&(_, right)| right)
        .unwrap_or(f32::INFINITY);
    let in_system = |glyph: &&scoreline_pdf_input::pdf::PageGlyph| {
        glyph.y >= top && glyph.y <= bottom && glyph.left < measure_right
    };

    // Clefs are the wide, tall glyphs at the system's left edge. Both
    // staves print one at the same x; a notehead, accidental, digit or
    // rest is never both wide and tall enough to pass.
    let clef_candidates: Vec<&scoreline_pdf_input::pdf::PageGlyph> = glyphs
        .iter()
        .filter(in_system)
        .filter(|glyph| {
            let width = (glyph.right - glyph.left).max(0.0);
            let height = (glyph.bottom - glyph.top).max(0.0);
            width >= 1.8 * space && height >= 2.8 * space
        })
        .collect();
    let clef_left = clef_candidates
        .iter()
        .map(|glyph| glyph.left)
        .fold(f32::INFINITY, f32::min);
    if !clef_left.is_finite() {
        return None;
    }
    let clef_right = clef_candidates
        .iter()
        .filter(|glyph| glyph.left <= clef_left + 1.0 * space)
        .map(|glyph| glyph.right)
        .fold(0.0_f32, f32::max);

    // First printed notehead to the right of the clefs (leftmost of its
    // chord). The header can never reach it, and an accidental sitting
    // right beside it belongs to the note, not to a key signature.
    let head_left = glyphs
        .iter()
        .filter(in_system)
        .filter(|glyph| glyph.left >= clef_right - 0.5)
        .filter(|glyph| {
            let width = (glyph.right - glyph.left).max(0.0);
            let height = (glyph.bottom - glyph.top).max(0.0);
            (0.9..=1.8).contains(&(width / space))
                && (0.6..=1.35).contains(&(height / space))
                && width >= height * 0.95
        })
        .map(|glyph| glyph.left)
        .fold(f32::INFINITY, f32::min);
    if !head_left.is_finite() {
        return None;
    }

    // A printed time signature is a narrow stack of tall digits on the
    // top staff (two glyphs, or one tall glyph in some fonts) whose
    // combined height fills most of the staff.
    let time_signature = time_signature_clusters(glyphs, system, clef_right - 0.5, head_left)
        .into_iter()
        .next();

    // Key-signature accidentals sit after the clefs (and before any
    // printed time signature) but are not attached to the first chord:
    // a first-note accidental hugs the notehead, a key accidental is
    // separated from it by the usual notation gap.
    let mut key_right = clef_right;
    for glyph in glyphs.iter().filter(in_system) {
        if glyph.left < clef_right - 0.5 || !is_accidental_glyph(glyph) {
            continue;
        }
        let width = glyph.right - glyph.left;
        let height = glyph.bottom - glyph.top;
        if width > 1.5 * space || height < 1.2 * space || height > 3.4 * space {
            continue;
        }
        if let Some((ts_left, _)) = time_signature {
            if glyph.left >= ts_left {
                continue;
            }
        }
        if glyph.right > head_left - 1.0 * space {
            continue;
        }
        key_right = key_right.max(glyph.right);
    }
    let full_right = time_signature
        .map(|(_, right)| right.max(key_right))
        .unwrap_or(key_right);
    Some(GlyphHeaderInfo {
        dropped_right: key_right,
        full_right,
        time_signature_left: time_signature.map(|(left, _)| left),
    })
}

/// Leftmost page column at/after `from_x` carrying non-staff-line ink in
/// the system zone (page pixels). Staff-line rows are ignored so the
/// scan sees the next real glyph — an accidental, note, rest, or lyric.
fn first_non_staff_ink(
    image: &PageImage,
    system: &System,
    zone_top: f32,
    zone_bottom: f32,
    from_x: f32,
    to_x: f32,
) -> Option<f32> {
    let width = image.width as usize;
    let top = (zone_top.round().max(0.0) as usize).min(image.height as usize - 1);
    let bottom = (zone_bottom.round() as usize).clamp(top + 1, image.height as usize);
    let mut is_line_row = vec![false; bottom - top];
    for staff in &system.staves {
        for line in &staff.lines {
            let row = line.round() as i64 - top as i64;
            for offset in -1..=1 {
                let row = row + offset;
                if row >= 0 && (row as usize) < is_line_row.len() {
                    is_line_row[row as usize] = true;
                }
            }
        }
    }
    let x0 = (from_x.round().max(0.0) as usize).min(width);
    let x1 = (to_x.ceil().max(0.0) as usize).min(width);
    for x in x0..x1 {
        for y in top..bottom {
            if is_line_row[y - top] {
                continue;
            }
            let index = (y * width + x) * 4;
            let mean = (u32::from(image.rgba[index])
                + u32::from(image.rgba[index + 1])
                + u32::from(image.rgba[index + 2]))
                / 3;
            if mean < 250 {
                return Some(x as f32);
            }
        }
    }
    None
}

/// A header cut in the middle of the white gap after `from_right`,
/// before whatever prints next (accidental, lyric, note, rest). Falls
/// back just past the header when nothing else inks before `limit_x`.
fn safe_gap_after(
    image: &PageImage,
    system: &System,
    zone_top: f32,
    zone_bottom: f32,
    from_right: f32,
    limit_x: f32,
) -> f32 {
    let lo = from_right.ceil().max(0.0);
    let limit = limit_x.max(lo);
    let Some(next) = first_non_staff_ink(image, system, zone_top, zone_bottom, lo, limit) else {
        return (lo + 1.0).min(limit);
    };
    let hi = next.floor();
    if hi > lo {
        ((lo + hi) * 0.5).floor().clamp(lo, hi)
    } else {
        lo.min(limit)
    }
}

/// The glyph-informed header cut for born-digital scores: the header
/// ends just before the system's first notehead-shaped glyph. Clefs
/// and key accidentals shape far from the gate below (clefs are much
/// taller than a head, accidentals are narrow), so the cut drops the
/// whole header while the first note keeps its ink.
/// Returns `(cut, header_right)`: `cut` lands in the gap just before the
/// first printed notehead so the clef/key/time header is dropped, and
/// `header_right` is the header ink's right edge. A tight engraving can
/// print lyrics right up against the header, so a snap-to-gap may try to
/// back the cut across the header itself; callers clamp to
/// `header_right` to keep the header removed without slicing the note.
fn glyph_header_cut(
    glyphs: &[scoreline_pdf_input::pdf::PageGlyph],
    system: &System,
) -> Option<(f32, f32)> {
    let space = system.staves.first()?.space;
    let top = system.staves.first()?.lines[0];
    let bottom = system.staves.last()?.lines[4];
    let (head_index, first_head) = glyphs.iter().enumerate().find(|(_, glyph)| {
        let width = (glyph.right - glyph.left).max(0.0);
        let height = (glyph.bottom - glyph.top).max(0.0);
        glyph.y >= top
            && glyph.y <= bottom
            && (0.9..=1.8).contains(&(width / space))
            && (0.6..=1.35).contains(&(height / space))
            && width >= height * 0.95
    })?;
    let header_right = glyphs
        .iter()
        .enumerate()
        .filter(|(index, glyph)| {
            *index != head_index
                && glyph.y >= top
                && glyph.y <= bottom
                && glyph.right <= first_head.left + 0.5
        })
        .map(|(_, glyph)| glyph.right)
        .fold(0.0_f32, f32::max);
    Some(((first_head.left - 0.6 * space).max(0.0), header_right))
}

/// Adds the noteheads a vector PDF already knows about.
///
/// The raster detector is good but not perfect: a half note on a
/// ledger line below the staff, or a head fused with a dynamic's
/// letter, can be missed. A Finale/Sibelius/Dorico PDF prints each
/// notehead as a positioned glyph, so the band can ask the page where
/// its heads are instead of guessing from pixels. Each glyph is gated
/// by notehead geometry (a head is ~1.3 × 0.6 staff spaces, wider
/// than tall) and by the same ink-shape test completion uses, so
/// rests, accidentals, clefs, and text never become heads.
///
/// Existing detected heads win when a glyph lands on one: the
/// detector's ink window is already correct, and adding a duplicate
/// would let the matcher pair two notes to one printed head. The
/// glyph path supplies exactly the heads the detector missed.
fn add_glyph_heads(
    objects: &[ink::InkObject],
    heads: &mut Vec<Head>,
    placement: &Placement,
    glyphs: &[scoreline_pdf_input::pdf::PageGlyph],
    band_height: u32,
) {
    if glyphs.is_empty() || placement.sy <= 0.0 || placement.space <= 0.0 {
        return;
    }
    // Page staff space (the glyph boxes are in page pixels).
    let page_space = placement.space / placement.sy;
    let page_bottom = placement.band_top + band_height as f32 / placement.sy;
    for glyph in glyphs {
        let width = glyph.right - glyph.left;
        let height = glyph.bottom - glyph.top;
        if width <= 0.0 || height <= 0.0 {
            continue;
        }
        let width_spaces = width / page_space;
        let height_spaces = height / page_space;
        // A printed notehead: about 1.1–1.5 staff spaces wide and
        // 0.7–1.2 tall (a Finale/Maestro half or quarter head is
        // ~1.3 × 1.05). Dynamics are square or taller; rests are
        // rectangle-shaped and rejected by the ink-shape gate below;
        // flats are narrow; clefs are much taller. The aspect floor
        // also keeps a letter (the medley's final "F") from passing
        // as a head.
        if !(0.9..=1.8).contains(&width_spaces)
            || !(0.6..=1.35).contains(&height_spaces)
            || width < height * 0.95
        {
            continue;
        }
        if glyph.y < placement.band_top || glyph.y >= page_bottom {
            continue;
        }
        let cx = placement.strip_x(glyph.x);
        if cx < placement.x_offset || cx > placement.x_offset + placement.band_width as f32 {
            continue;
        }
        let cy = (glyph.y - placement.band_top) * placement.sy;
        // The detector already found this head: keep its window.
        if heads.iter().any(|head| {
            (head.cx - cx).abs() <= placement.space * 0.45
                && (head.cy - cy).abs() <= placement.space * 0.45
        }) {
            continue;
        }
        if let Some(head) = ink::head_from_center(objects, cx, cy, placement.space) {
            if head_ink_shape(&head.pixels, placement.space) {
                heads.push(head);
            }
        }
    }
}

/// White margins flanking the paper (the strip's lead-in and its
/// trailing edge), in strip pixels. Consecutive systems butt together
/// instead of restarting after a paper gap: the next band starts on the
/// previous band's trailing white pad, so the staff lines and the scroll
/// read as one continuous line.
const MARGIN: u32 = 24;

/// How far outside the staves each band's crop keeps, in staff spaces.
/// Headroom for the notation itself — beams (~4 spaces above an
/// up-stemmed group), ledger-line notes (~5 below), slurs, dynamics,
/// fingering — while the page's own furniture falls outside: titles,
/// arranger credits, footers ("…Medley 3 of 3"), watermarks
/// (TONIOLI.com), and page numbers all print further than 5.5 spaces
/// from the staff lines, and every one of them once leaked into the
/// band. Cropping to the staves is what removes them.
const STAFF_CROP_MARGIN_SPACES: f32 = 5.5;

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
// A pitch row is exact — half a staff space is one diatonic step, a
// different written note. The old 1.0 gate let a neighbour voice's
// quarter (half a step off, dead on the beat-fraction x) outbid the
// note's own half-head a few spaces right, whose x the linear
// beat fraction mispredicts in dense measures; the stolen head lit
// for the wrong duration and the real head stayed dark (the 34.24s
// "did not light with its chord"). 0.4 keeps genuinely fused
// centroids out while the pitch-row rescue recovers heads past the
// x gate.
const MATCH_GATE_Y_SPACES: f32 = 0.4;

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

/// Printed chord-column width, in staff spaces. Chord mates predict
/// the same x (identical beat fractions), but a printed second offsets
/// its two noteheads side by side by about a notehead width (~1.2
/// spaces). Heads within this anchored tolerance of a column's first
/// head are one printed column and are ordered by pitch row for the
/// matcher; the next beat's column sits well beyond it.
const CHORD_TIE_SPACES: f32 = 1.35;
/// How far a snap blob's centre may sit from the note's exact pitch
/// row. Half a staff space is one diatonic step: a blob centred on the
/// neighbouring row (a same-staff F3 head for an E3 note) must be
/// refused so chord completion can recover the member's own head.
const SNAP_ROW_TOLERANCE_SPACES: f32 = 0.4;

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
/// How far the force-gather's erase window extends past the head-scale
/// ellipse, in staff spaces. A hollow notehead printed on a staff line
/// has its interior split by the line, and a stem often flanks it —
/// both are long ink runs that must be stripped before the shape gate
/// can see the ring, and the erasure only counts a run as a line once
/// it exceeds [`ink::LINE_RUN_WIDTH_SPACES`]·space. The mask is
/// gathered over a window padded past the ellipse so those runs cross
/// the threshold even when the object sits at the window's centre.
const CHORD_FORCE_ERASE_PAD_SPACES: f32 = 1.2;

/// Off-column chord members re-anchor, in staff spaces past the
/// chord's printed column. A member whose spot proved ink this far
/// from the group's column matched a stranger: oemer sometimes
/// attaches a mid-measure note's pitch to the chord at the beat
/// before, and the matcher then pairs the beat-0 prediction with the
/// stranger's head (a beamed pair mid-measure) — the member's own
/// head, stacked with its mates at the column, never lights. The
/// column ink near the member's pitch row is where its head prints.
const CHORD_OFF_COLUMN_SPACES: f32 = 4.0;

/// Post-warp rescue reach, in staff spaces each way of the warped
/// prediction. Passes 6 and 7 gather ink at the *pre-warp* prediction
/// column, but the uniform-measure warp re-interpolates the canvas so a
/// Prediction's head can sit up to a couple of spaces off the
/// beat-fraction column it landed on; the rescue sweeps a small grid
/// around the final spot for the real head.
const RESCUE_RADIUS_SPACES: f32 = 2.0;
/// Grid resolution of the rescue search, in staff spaces.
const RESCUE_STEP_SPACES: f32 = 0.2;

/// Options for the strip builder — structural choices the render
/// pipeline may want to flip without touching detection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StripOptions {
    /// Re-layout every measure to a width proportional to its printed
    /// duration, so equal measures print equally wide and the scroll
    /// reads as one continuous line instead of engraving luck. Notes,
    /// barlines, staff lines, and scroll anchors all move together.
    pub uniform_measures: bool,
}

impl Default for StripOptions {
    fn default() -> Self {
        Self {
            uniform_measures: true,
        }
    }
}

/// Builds the strip from a fully transcribed score.
pub fn build_strip(
    score: &TranscribedScore,
    staves_per_system: usize,
) -> Result<SheetStrip, SheetError> {
    build_strip_with(score, staves_per_system, &StripOptions::default())
}

/// The system's staff span in page pixels: the first staff's top line
/// to the last staff's bottom line — the notation itself, with every
/// text margin (title, lyrics, footers) excluded.
fn system_staff_span(system: &System) -> f32 {
    let top = system
        .staves
        .first()
        .map_or(system.band_top, |s| s.lines[0]);
    let bottom = system
        .staves
        .last()
        .map_or(system.band_bottom, |s| s.lines[4]);
    (bottom - top).max(1.0)
}

/// The system's staff space in page pixels (a staff's line gap).
fn system_space(system: &System) -> f32 {
    system.staves.first().map_or(6.0, |staff| {
        ((staff.lines[4] - staff.lines[0]) / 4.0).max(1.0)
    })
}

/// Collapses a printed light-light double barline (two thin vertical
/// strokes a fraction of a staff space apart) to one thin barline at
/// the fused boundary. Thick final/repeat strokes, single barlines,
/// and stems are untouched: a stroke must cover nearly the whole grand
/// staff and both strokes must be thin.
fn collapse_light_double_barlines(
    band_rows: &mut [u8],
    width: u32,
    height: u32,
    barlines: &[f32],
    row_top: u32,
    row_bottom: u32,
    space: f32,
) {
    if width < 3 || height == 0 || row_bottom <= row_top + 8 || space <= 0.0 {
        return;
    }
    let stride = width as usize * 4;
    let rows = (row_bottom - row_top + 1) as usize;
    let dark_at = |buf: &[u8], x: usize, y: u32| -> bool {
        let base = y as usize * stride + x * 4;
        buf[base] < 160 && buf[base + 1] < 160 && buf[base + 2] < 160
    };
    let column_coverage = |buf: &[u8], x: usize| -> f32 {
        let mut dark = 0_usize;
        for y in row_top..=row_bottom {
            if dark_at(buf, x, y) {
                dark += 1;
            }
        }
        dark as f32 / rows as f32
    };
    let max_thin = (space * 0.35).max(2.0);
    let max_gap = space * 1.2;
    let min_gap = (space * 0.12).max(2.0);
    // Collect candidates before mutating the raster.
    let mut collapsed: Vec<(usize, usize, usize, usize, f32)> = Vec::new();
    for &barline in barlines {
        let lo = ((barline - space * 1.2).floor().max(0.0) as usize).min(width as usize - 1);
        let hi = ((barline + space * 1.2).ceil().max(0.0) as usize).min(width as usize - 1);
        let mut clusters: Vec<(usize, usize)> = Vec::new();
        for x in lo..=hi {
            if column_coverage(band_rows, x) >= 0.85 {
                match clusters.last_mut() {
                    Some(last) if last.1 + 1 == x => last.1 = x,
                    _ => clusters.push((x, x)),
                }
            }
        }
        if clusters.len() != 2 {
            continue;
        }
        let (l0, l1) = clusters[0];
        let (r0, r1) = clusters[1];
        let lw = (l1 - l0 + 1) as f32;
        let rw = (r1 - r0 + 1) as f32;
        let gap = (r0 + r1) as f32 * 0.5 - (l0 + l1) as f32 * 0.5;
        let center = (l0 + l1 + r0 + r1) as f32 * 0.25;
        // The detected barline is the fused midpoint of the pair, so a
        // barline stroke plus a nearby clef or stem (fixtures and
        // tight engraving) is not a double barline.
        if lw > max_thin
            || rw > max_thin
            || gap < min_gap
            || gap > max_gap
            || (center - barline).abs() > (space * 0.25).max(2.0)
        {
            continue;
        }
        collapsed.push((l0, l1, r0, r1, center.round()));
    }
    for (l0, l1, r0, r1, center) in collapsed {
        // Wipe each stroke plus its antialias shoulder, leaving the
        // gap and any tie arcs crossing the barline alone.
        for (a, b) in [(l0, l1), (r0, r1)] {
            let from = a.saturating_sub(2);
            let to = (b + 2).min(width as usize - 1);
            for x in from..=to {
                if x >= a && x <= b || column_coverage(band_rows, x) >= 0.20 {
                    for y in row_top..=row_bottom {
                        let base = y as usize * stride + x * 4;
                        band_rows[base..base + 4].copy_from_slice(&[255, 255, 255, 255]);
                    }
                }
            }
        }
        let cx = center.round() as usize;
        let left = cx.saturating_sub(1).min(width as usize - 2);
        for x in left..=(left + 1).min(width as usize - 1) {
            for y in row_top..=row_bottom {
                let base = y as usize * stride + x * 4;
                band_rows[base..base + 4].copy_from_slice(&[20, 20, 20, 255]);
            }
        }
    }
}

/// Builds the strip with explicit [`StripOptions`].
pub fn build_strip_with(
    score: &TranscribedScore,
    staves_per_system: usize,
    options: &StripOptions,
) -> Result<SheetStrip, SheetError> {
    // Detect systems on every page up front: the uniform band height
    // needs all of them.
    let mut page_systems: Vec<Vec<System>> = Vec::with_capacity(score.pages.len());
    let mut staff_spans: Vec<f32> = Vec::new();
    let mut staff_spaces: Vec<f32> = Vec::new();
    for (page, transcription) in score.pages.iter().enumerate() {
        let image = transcription
            .image
            .as_ref()
            .ok_or(SheetError::MissingPageImage(page))?;
        let systems = detect_systems(image, staves_per_system);
        for system in &systems {
            staff_spans.push(system_staff_span(system));
            staff_spaces.push(system_space(system));
        }
        page_systems.push(systems);
    }
    if page_systems.iter().all(|systems| systems.is_empty()) {
        return Err(SheetError::NoSystems);
    }

    // Pass 1: slice every system's band and lay out the placements
    // left to right. The crop is anchored on the *staves*, not the
    // detected ink: rows [top staff − margin, bottom staff + margin],
    // scaled so every system's staff span fills the same target. This
    // is what makes measures look alike — the old ink-extent crop let
    // titles, footers, and page numbers above/below the staves inflate
    // some systems' crops, and the uniform *crop height* rescale then
    // shrank those systems' staves to a visibly smaller print. Here
    // every band's staff space is identical strip px, and the page's
    // text margins (which all print further than the crop margin) are
    // simply never copied in. Each band after the first also drops its
    // printed clef/key header — the strip reads as one continuous run
    // of measures instead of restarting at every system (and page)
    // break. A header ending in a time signature keeps that glyph:
    // the meter changed at this system. A page carrying a song title
    // opens a new movement, so its first system keeps the whole
    // header: the new song prints its own clef and time signature.
    let target_span = median(&staff_spans).unwrap_or(300.0).max(8.0);
    // The scale per system is `target / span`; the strip-space staff
    // space follows. The band height carries that space's margin on
    // both sides of the span — computed from the median *scaled*
    // space, since the span covers a whole system (both staves and
    // the lyric gap between them), not one staff.
    let space_target = median(
        &staff_spans
            .iter()
            .zip(&staff_spaces)
            .map(|(&span, &space)| space * target_span / span)
            .collect::<Vec<_>>(),
    )
    .unwrap_or(15.0)
    .max(1.0);
    let margin_rows = (STAFF_CROP_MARGIN_SPACES * space_target).round() as u32;
    let band_height = (target_span.round() as u32 + margin_rows * 2).max(60);
    let mut bands: Vec<RgbaImage> = Vec::new();
    let mut placements: Vec<Placement> = Vec::new();
    // Per placement: the system's staff line rows in strip pixels —
    // the position gate notehead detection applies.
    let mut placement_staff_rows: Vec<Vec<f32>> = Vec::new();
    // Per placement: whether its printed header was cropped off.
    let mut header_cuts: Vec<bool> = Vec::new();
    // Per placement: whether that band's header cut came from the glyph
    // table (the crop is then the first box's inset — it sits 0.6 spaces
    // before the first notehead by construction, while the raster walk's
    // own inset can land past the first note when tight engraving chains
    // the header into it).
    let mut cut_glyph_flags: Vec<bool> = Vec::new();
    // Per band: ink sliced at the band's left crop edge (see SlicedBand).
    let mut sliced: Vec<SlicedBand> = Vec::new();
    // Per band: the original printed system header, kept for excerpt crops.
    let mut band_headers: Vec<Option<BandHeader>> = Vec::new();
    // Per band: every printed time-signature glyph box, in strip pixels.
    // Meter digits are tall stacked glyphs whose lobes can pass the
    // notehead shape gates; no head or light may live on them.
    let mut band_time_signature_boxes: Vec<Vec<(f32, f32, f32, f32)>> = Vec::new();
    let mut total_width = MARGIN * 2;
    let mut band_index = 0_usize;
    // Whether the previous band's final measure prints a cautionary
    // time signature (so a matching meter at this system's start must
    // not be kept a second time).
    let mut previous_trailing_meter = false;
    // Right padding (white paper) of the previous band. The next band
    // starts on top of it so systems share one continuous staff line
    // instead of restarting after a paper margin.
    let mut previous_right_pad = 0_u32;
    for (page, systems) in page_systems.iter().enumerate() {
        let image = score.pages[page].image.as_ref().expect("checked above");
        for (system_index, system) in systems.iter().enumerate() {
            // Staff-anchored crop, in page pixels: the notation zone —
            // the staves ± the crop margin — is the window itself. At
            // this system's scale the zone spans exactly the band
            // height (`crop_rows × scale = band_height`, the resize
            // invariant), so the staff top lands `margin_rows` into
            // the band and every band's staves print at identical
            // strip rows — the seams read as one continuous system.
            // A page edge that lacks the zone rows (only page tops
            // and bottoms, and synthetic fixtures) shifts the window
            // inward, and the erase below whites out whatever
            // off-zone ink the shortened side then drags in.
            // Neighboring systems never enter the window: a gap under
            // twice the margin merges the systems at detection.
            let space_page = system_space(system);
            let meter_boxes_page = time_signature_boxes(
                &score.pages[page].glyphs,
                system,
                f32::NEG_INFINITY,
                f32::INFINITY,
            );
            let staff_top = system
                .staves
                .first()
                .map_or(system.band_top, |s| s.lines[0]);
            let staff_bottom = system
                .staves
                .last()
                .map_or(system.band_bottom, |s| s.lines[4]);
            let zone_top = staff_top - STAFF_CROP_MARGIN_SPACES * space_page;
            let zone_bottom = staff_bottom + STAFF_CROP_MARGIN_SPACES * space_page;
            let sy = target_span / system_staff_span(system);
            let crop_rows = ((band_height as f32 / sy).round() as u32).max(1);
            let page_h = image.height as f32;
            let y0 = if crop_rows >= image.height {
                0_u32
            } else {
                zone_top.round().clamp(0.0, page_h - crop_rows as f32) as u32
            };
            let y1 = (y0 + crop_rows).min(image.height).max(y0 + 1);
            let sy = band_height as f32 / (y1 - y0) as f32;
            let sx = sy; // uniform aspect: bands keep their engraved shape
            let pad = space_page;
            // Ink extent in page x: the strip keeps this plus a one-
            // space breathing pad on each side. Scanned within the
            // zone rows only — a title or footer wider than the staff
            // must not stretch the band.
            let (ink_left, ink_right) =
                band_ink_extent(image, zone_top.max(y0 as f32), zone_bottom.min(y1 as f32));
            let header_left_page = (ink_left - pad).max(0.0);
            let mut crop_left = header_left_page;
            let mut header_cut_applied = false;
            // True when the cut came from the glyph table — the first
            // box's inset (build-measures pass) reuses the crop in that
            // case instead of re-walking the raster.
            let mut cut_from_glyphs = false;
            // A page with a printed title opens a new song: its first
            // system keeps the clef/key/time header so the movement
            // starts as a movement, not as a spliced continuation.
            // Every other band after the first still drops the repeat.
            let movement_start = system_index == 0 && score.pages[page].title.is_some();
            let header_limit = system
                .measure_boxes()
                .first()
                .map(|&(_, right)| right)
                .unwrap_or(ink_right);
            let glyph_header_info = glyph_header_info(&score.pages[page].glyphs, system);
            if band_index > 0 && !movement_start {
                // Drop the repeated clef/key header — mid-gap past it,
                // or at its meter glyph when one is printed there.
                let boxes = system.measure_boxes();
                let raster_cut = boxes
                    .first()
                    .and_then(|&(left, right)| header_cut(image, system, left, right));
                let legacy_glyph_header = glyph_header_cut(&score.pages[page].glyphs, system);
                let legacy_glyph_cut = legacy_glyph_header.map(|(cut, _)| cut);
                let legacy_glyph_right = legacy_glyph_header.map(|(_, right)| right);
                // With the vector glyph table, locate the header itself
                // (clefs, key signature, and any printed time signature)
                // and cut in the white gap before the first measure's
                // ink. This keeps first-note accidentals and lyrics —
                // both of which print left of the notehead — whole.
                let glyph_cut = if let Some(info) = glyph_header_info {
                    Some(match info.time_signature_left {
                        Some(ts_left) if !previous_trailing_meter => ts_left,
                        Some(_) => safe_gap_after(
                            image,
                            system,
                            zone_top,
                            zone_bottom,
                            info.full_right,
                            header_limit,
                        ),
                        None => safe_gap_after(
                            image,
                            system,
                            zone_top,
                            zone_bottom,
                            info.dropped_right,
                            header_limit,
                        ),
                    })
                } else {
                    legacy_glyph_cut
                };
                let glyph_header_right = if let Some(info) = glyph_header_info {
                    Some(
                        if info.time_signature_left.is_some() && previous_trailing_meter {
                            // The previous system already prints this
                            // meter as a courtesy at its trailing edge;
                            // the whole meter glyph is dropped, not just
                            // the clef/key header.
                            info.full_right
                        } else {
                            info.dropped_right
                        },
                    )
                } else {
                    legacy_glyph_right
                };
                // Without the glyph table, raster header cutting can
                // land past the first notehead when engraving is tight;
                // the glyph fallback's first-head bound caps it.
                let cut = if glyph_header_info.is_some() {
                    glyph_cut
                } else {
                    match (raster_cut, glyph_cut) {
                        (Some(raster), Some(glyph)) if raster > glyph => Some(glyph),
                        (Some(raster), _) => Some(raster),
                        (None, glyph) => glyph,
                    }
                };
                cut_from_glyphs = glyph_header_info.is_some()
                    || matches!(&cut, Some(c) if Some(*c) == legacy_glyph_cut);
                if let Some(cut) = cut {
                    // The cut must land on whitespace: tight engraving
                    // chains accidentals and ledger lines into the
                    // first head, so even the glyph-informed cut can
                    // arrive on ink — and every sliced glyph prints as
                    // a mangled note. Snap to the nearest gap column
                    // (leftward first: keeping the glyph whole only
                    // widens the kept header).
                    let snapped = crate::detect::nearest_gap_column(
                        image,
                        system,
                        zone_top,
                        zone_bottom,
                        cut,
                    );
                    // Snapping left keeps the glyph it landed on whole,
                    // but it must never walk back across the clef/key
                    // header we set out to drop: in a tight layout
                    // (lyrics printed right against the clef) the gap
                    // walk can land on the header's left edge and put the
                    // clef back on the strip. Clamp it just past the
                    // header when the cut came from the glyph table.
                    let snapped = if cut_from_glyphs {
                        glyph_header_right.map(|right| {
                            let floor = right.ceil();
                            snapped.map_or(floor, |value| value.max(floor))
                        })
                    } else {
                        snapped
                    };
                    crop_left = snapped.unwrap_or(cut);
                    header_cut_applied = true;
                    if std::env::var("SCORELINE_STRIP_DEBUG_DIR").is_ok() {
                        if snapped.is_some() && snapped != Some(cut) {
                            eprintln!(
                                "band {band_index} cut-snap probe: chosen {cut} snapped {:?}",
                                snapped
                            );
                        }
                    }
                }
                if std::env::var("SCORELINE_STRIP_DEBUG_DIR").is_ok() {
                    eprintln!(
                        "band {band_index} header-cut probe: boxes0 {:?} raster {raster_cut:?} glyph {glyph_cut:?} legacy_glyph {legacy_glyph_cut:?} chosen {cut:?} from_glyphs {cut_from_glyphs} ink_left {ink_left:.1} barlines {:?}",
                        boxes.first(),
                        system.barlines.iter().take(3).collect::<Vec<_>>(),
                    );
                }
            }
            header_cuts.push(header_cut_applied);
            cut_glyph_flags.push(cut_from_glyphs);
            // Snapshot the band's original header before anything else:
            // from the ink pad through the end of the printed header
            // (clefs/key/time), in the white gap before the first
            // measure's ink so no lyric or accidental is ever copied
            // into the header sprite.
            let glyph_header_end = glyph_header_info.map(|info| {
                safe_gap_after(
                    image,
                    system,
                    zone_top,
                    zone_bottom,
                    info.full_right,
                    header_limit,
                )
            });
            let header_sprite =
                system
                    .measure_boxes()
                    .into_iter()
                    .next()
                    .and_then(|(raw_left, raw_right)| {
                        let header_end_page = glyph_header_end.unwrap_or_else(|| {
                            if cut_from_glyphs {
                                crop_left
                            } else {
                                lead_in_end(image, system, raw_left, raw_right)
                            }
                        });
                        let x0 = header_left_page.round().clamp(0.0, image.width as f32) as u32;
                        let x1 = header_end_page.round().clamp(0.0, image.width as f32) as u32;
                        if x1 <= x0 {
                            return None;
                        }
                        let slice = band_slice_cols(image, y0, y1 - y0, x0, x1 - x0);
                        let width = ((slice.width() as f32 * sx).round() as u32).max(1);
                        let resized = imageops::resize(
                            &slice,
                            width,
                            band_height,
                            imageops::FilterType::Triangle,
                        );
                        let mut rows = resized.into_raw();
                        let keep_from =
                            ((zone_top - y0 as f32) * sy).clamp(0.0, band_height as f32);
                        let keep_to =
                            ((zone_bottom - y0 as f32) * sy).clamp(keep_from, band_height as f32);
                        let span = width as usize * 4;
                        let top = keep_from.round() as u32;
                        let bottom = keep_to.round() as u32;
                        for row in 0..band_height {
                            if row < top || row >= bottom {
                                let base = row as usize * span;
                                rows[base..base + span].fill(255);
                            }
                        }
                        for pixel in rows.chunks_exact_mut(4) {
                            pixel[3] = 255;
                        }
                        Some(BandHeader {
                            rgba: rows,
                            width,
                            cut: header_cut_applied,
                        })
                    });
            band_headers.push(header_sprite);
            let crop_right = (ink_right + pad)
                .min(image.width as f32 - 1.0)
                .max(crop_left + 1.0);
            let crop_width = ((crop_right - crop_left).round() as u32).clamp(1, image.width);
            let crop_left = crop_left.clamp(0.0, (image.width as f32 - 1.0).max(0.0));
            let band = band_slice_cols(image, y0, y1 - y0, crop_left.round() as u32, crop_width);
            let scaled_width = ((band.width() as f32 * sx).round() as u32).max(1);
            // The system's staff space, scaled into strip pixels —
            // the ruler every ink-scale decision in this band uses.
            let space = system_space(system) * sy;
            let resized = imageops::resize(
                &band,
                scaled_width,
                band_height,
                imageops::FilterType::Triangle,
            );
            // Keep only the zone: rows above and below it go white.
            // When the page clipped the window (staff near a page
            // edge), the crop reaches past the zone on the far side
            // and this is what removes the ink it drags in — titles
            // at the page top, footers at the bottom.
            let keep_from = ((zone_top - y0 as f32) * sy).clamp(0.0, band_height as f32);
            let keep_to = ((zone_bottom - y0 as f32) * sy).clamp(keep_from, band_height as f32);
            let mut band_rows = resized.into_raw();
            {
                let erase = |rows: &mut [u8], from: u32, to: u32| {
                    let span = (scaled_width as usize) * 4;
                    for row in from..to.min(band_height) {
                        let base = row as usize * span;
                        rows[base..base + span].fill(255);
                    }
                };
                erase(&mut band_rows, 0, keep_from.round() as u32);
                erase(&mut band_rows, keep_to.round() as u32, band_height);
                // Printed text lines that sit outside the grand staff
                // (arranger credits, footers, performance directions)
                // belong to the page's furniture, not the music. Scan
                // the whole off-staff margin on both sides: a credit can
                // print barely a staff space above the top line and a
                // footer can sit just under the last bass note. The scan
                // boundary must not split a text line — an earlier
                // fixed 2.8-space cutoff erased the half of the line
                // inside the scan and left a sliced strip of letters
                // behind (the "Arr. JASON TONIOLI" / "8vb Left Hand"
                // cuts).
                let staff_top_row = ((staff_top - y0 as f32) * sy).max(0.0);
                let staff_bottom_row = ((staff_bottom - y0 as f32) * sy).max(0.0);
                let top_to = (staff_top_row - 1.0).clamp(0.0, band_height as f32).round() as u32;
                let bottom_from = (staff_bottom_row + 2.0)
                    .clamp(0.0, band_height as f32)
                    .round() as u32;
                if system_index == 0 {
                    erase_text_lines(
                        &mut band_rows,
                        scaled_width,
                        band_height,
                        0,
                        top_to,
                        TEXT_MIN_RUNS_PER_ROW,
                        TEXT_SPAN_FRACTION,
                        space,
                        true,
                    );
                }
                if system_index + 1 == systems.len() {
                    erase_text_lines(
                        &mut band_rows,
                        scaled_width,
                        band_height,
                        bottom_from,
                        band_height,
                        TEXT_MIN_RUNS_PER_ROW,
                        TEXT_SPAN_FRACTION,
                        space,
                        false,
                    );
                }
            }
            let resized =
                RgbaImage::from_raw(scaled_width, band_height, band_rows).expect("band canvas");
            // The band's left edge must not slice a glyph. The truthful
            // test lives on the page, not the canvas: a *sliced* glyph
            // carries ink just LEFT of the cut (the cut removed that
            // part), while a glyph whose left edge IS the cut — the
            // meter glyph a band may deliberately start on — has none.
            // Ink on the canvas's column 0 can't tell the two apart
            // (both print ink there), and a 1-px-wide edge hairline
            // would false-positive on it. Staff-line rows are exempt:
            // they run the system's full width and cross every
            // mid-system column.
            {
                let cut_col = (crop_left.round() as i64).max(1) as u32;
                let zone_top_page = zone_top.round().max(0.0) as u32;
                let zone_bottom_page = (zone_bottom.round() as u32).min(image.height);
                // The two page columns immediately left of the crop.
                // A sliced glyph leaves its cut face here — a dark run
                // of 5+ rows (a notehead's face spans ~34 rows, a
                // stem's ~75, lyric text ~20). Staff lines run 3–4 px
                // and cross every mid-system column, so they never
                // trip the height gate — no row exemptions to keep in
                // step with detection, and a sliced ledger line (2–3
                // px) is invisible anyway.
                let mut sliced_here = false;
                // A glyph-table header cut is placed before the first
                // printed notehead by construction; the only ink in the
                // two columns left of it is the removed clef/key/time
                // header itself (tightly packed against the next glyph),
                // which is not a sliced note. Only run the raster slice
                // probe when the cut was not derived from the glyph table.
                if !cut_from_glyphs {
                    for x in (cut_col.saturating_sub(2))..cut_col {
                        let mut run = 0_u32;
                        for y in zone_top_page..zone_bottom_page {
                            let index = (y as usize * image.width as usize + x as usize) * 4;
                            let dark = image.rgba[index] < 250
                                || image.rgba[index + 1] < 250
                                || image.rgba[index + 2] < 250;
                            if dark {
                                run += 1;
                                if run >= 5 {
                                    sliced_here = true;
                                    break;
                                }
                            } else {
                                run = 0;
                            }
                        }
                        if sliced_here {
                            break;
                        }
                    }
                }
                if sliced_here {
                    sliced.push(SlicedBand {
                        band: band_index,
                        page,
                        system: system_index,
                    });
                }
            }
            // The band's trailing white paper: how many columns past
            // its last ink. The next band starts there, so the two
            // systems share one staff line (and one barline) instead
            // of showing a gap where the paper margin was.
            let right_pad = {
                let mut pad = 0_u32;
                for x in (0..scaled_width).rev() {
                    let inked = (0..band_height).any(|y| {
                        let pixel = resized.get_pixel(x, y);
                        pixel[0] < 250 || pixel[1] < 250 || pixel[2] < 250
                    });
                    if inked {
                        break;
                    }
                    pad += 1;
                }
                pad
            };
            // A band whose header was cut begins mid-system: its
            // staff lines continue to the crop edge, but resampling can
            // leave a few white columns before the first inked one.
            // Shift it left over those columns so its staff lines
            // actually touch the previous band's last inked column
            // instead of leaving a hairline gap at the seam. Bands that
            // keep a header (song starts) keep their lead-in pad as the
            // visual breath between movements.
            let left_pad = if header_cut_applied {
                let mut pad = 0_u32;
                for x in 0..scaled_width {
                    let inked = (0..band_height).any(|y| {
                        let pixel = resized.get_pixel(x, y);
                        pixel[0] < 250 || pixel[1] < 250 || pixel[2] < 250
                    });
                    if inked {
                        break;
                    }
                    pad += 1;
                }
                pad
            } else {
                0
            };
            let overlap = previous_right_pad
                .saturating_add(left_pad)
                .min(scaled_width.saturating_sub(1));
            let x_offset = total_width - overlap;
            placements.push(Placement {
                page,
                x_offset: x_offset as f32,
                band_width: scaled_width,
                band_top: y0 as f32,
                crop_left,
                sx,
                sy,
                space,
            });
            band_time_signature_boxes.push(
                meter_boxes_page
                    .iter()
                    .map(|&(left, top, right, bottom)| {
                        (
                            x_offset as f32 + (left - crop_left) * sx,
                            (top - y0 as f32) * sy,
                            x_offset as f32 + (right - crop_left) * sx,
                            (bottom - y0 as f32) * sy,
                        )
                    })
                    .collect(),
            );
            // Optional diagnostics: dump every band's pre-overlay canvas
            // and placement arithmetic (SCORELINE_STRIP_DEBUG_DIR=/tmp/...).
            if let Ok(dir) = std::env::var("SCORELINE_STRIP_DEBUG_DIR") {
                let path = std::path::Path::new(&dir).join(format!("band-{band_index:03}.png"));
                let _ = resized.save(&path);
                eprintln!(
                    "band {band_index}: page {page} system {system_index} x_offset {x_offset} \
                     scaled_width {scaled_width} crop_left {crop_left} crop_width {crop_width} \
                     y0 {y0} y1 {y1} sx {sx:.4} sy {sy:.4} right_pad {right_pad} \
                     overlap {overlap} header_cut {header_cut_applied}",
                );
            }
            placement_staff_rows.push(
                system
                    .staves
                    .iter()
                    .flat_map(|staff| staff.lines.iter().map(|&line| (line - y0 as f32) * sy))
                    .collect(),
            );
            total_width = x_offset + scaled_width;
            previous_right_pad = right_pad;
            bands.push(resized);
            previous_trailing_meter =
                system_has_trailing_time_signature(&score.pages[page].glyphs, system);
            band_index += 1;
        }
    }
    // Trailing paper margin after the final system.
    total_width += MARGIN;

    // Pass 2: blit.
    let mut canvas = RgbaImage::from_pixel(total_width, band_height, Rgba([255, 255, 255, 255]));
    for (band, placement) in bands.iter().zip(&placements) {
        // Composite by darkness (min per channel), not replacement:
        // overlaying a band's white lead-in paper must not wipe the
        // previous band's last inked column at the seam. The two bands
        // overlap by their blank pads; whichever carries ink there
        // wins.
        let offset = placement.x_offset.round().max(0.0) as u32;
        let copy_width = band.width().min(canvas.width().saturating_sub(offset));
        let copy_height = band.height().min(canvas.height());
        for y in 0..copy_height {
            for x in 0..copy_width {
                let source = *band.get_pixel(x, y);
                let target = canvas.get_pixel_mut(offset + x, y);
                target[0] = target[0].min(source[0]);
                target[1] = target[1].min(source[1]);
                target[2] = target[2].min(source[2]);
                target[3] = 255;
            }
        }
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
    // Per page: written page-local measure -> global id of its first
    // occurrence. Note placement addresses printed columns, and every
    // occurrence of a written measure shares them — a later
    // occurrence's id would send the notes printed after the repeat
    // back onto the repeated section's ink.
    let mut first_occurrence: Vec<std::collections::BTreeMap<u32, u32>> =
        Vec::with_capacity(score.pages.len());

    for (page, systems) in page_systems.iter().enumerate() {
        measure_offsets.push(measure_offset);
        if systems.is_empty() {
            first_occurrence.push(std::collections::BTreeMap::new());
            // A staff-less page (front/back matter the OMR gate
            // skipped) owns no systems, no boxes and no measure spans
            // — nothing to place. Skip it before the DP reads
            // `placements[placement_base]`: after the book's last
            // music page that index already sits at placements' end.
            continue;
        }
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
                    if cut_glyph_flags[placement_base + system_index] {
                        // The band's crop came from the glyph table and
                        // sits 0.6 spaces before the first notehead —
                        // exactly the neighborhood the inset wants. The
                        // raster walk would re-derive the lead-in end,
                        // and tight engraving chains the header into
                        // the first note: its gap lands past the notes
                        // and beat 1 spreads from empty paper.
                        left_page = placement.crop_left;
                    } else {
                        // Page coords in, page coords out; scaled below.
                        left_page = lead_in_end(image, system, left, right);
                    }
                    // The walk chains the header glyphs and stops in
                    // the gap past them: when it moved, the box edge
                    // IS the header's end.
                    trim_moved[placement_base + system_index] = left_page > left + 1.0;
                }
                boxes.push((placement.strip_x(left_page), placement.strip_x(right)));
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
        //
        // Played occurrences: the repeat expansion lists a written
        // measure once per pass, so this page's spans can hold the
        // same written measure several times. The DP allocates the
        // page's printed boxes over the *written* measures (the
        // printed bars are the same ink on every pass); each
        // allocation then emits one box per occurrence, all sharing
        // the printed columns, each carrying its own played window —
        // the playhead walks the strip once and jumps back at the
        // repeat.
        let page_measures = &score.pages[page].measures;
        let mut written_order: Vec<u32> = Vec::new();
        let mut occurrences: std::collections::BTreeMap<u32, Vec<usize>> =
            std::collections::BTreeMap::new();
        for (index, span) in spans.iter().enumerate() {
            let written = page_measures
                .get(index)
                .map_or(span.measure, |local| local.measure);
            let entry = occurrences.entry(written).or_insert_with(|| {
                written_order.push(written);
                Vec::new()
            });
            entry.push(index);
        }
        first_occurrence.push(
            occurrences
                .iter()
                .map(|(&written, occs)| (written, spans[occs[0]].measure))
                .collect(),
        );

        let page_spans = spans;
        let unique_spans: Vec<&scoreline_core::MeasureSpan> = written_order
            .iter()
            .map(|&written| &spans[occurrences[&written][0]])
            .collect();
        let spans = &unique_spans[..];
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
                        0 => {
                            if overfull[i] {
                                1
                            } else {
                                0
                            }
                        }
                        1 => 1,
                        _ => count,
                    };
                // Every real measure owns at least one box when there are
                // enough boxes to go around. Without this lower bound the
                // width cost dropped a narrow pickup measure and gave its
                // box to the following bar: every box then sat one
                // measure ahead of its notes, and the first bar was
                // stretched to a full width.
                let min_taken = usize::from(count >= spans.len());
                for t in 0..=count {
                    let base = dp[i][t];
                    if !base.is_finite() {
                        continue;
                    }
                    let upper = (count - t).min(cap);
                    if min_taken > upper {
                        continue;
                    }
                    for taken in min_taken..=upper {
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
        for (&written, &taken) in written_order.iter().zip(&takes) {
            let last = first + taken;
            let (run_x0, run_x1) = if first < last {
                (boxes[first].0, boxes[last - 1].1)
            } else if first < count {
                // No box of its own: collapse onto the shared barline.
                (boxes[first].0, boxes[first].0)
            } else {
                boxes.last().map_or((0.0, 0.0), |box_| (box_.1, box_.1))
            };
            let run_system = system_of.get(first).copied().unwrap_or(0);
            // One run and one box set per played occurrence — the same
            // printed columns, one score-time window each.
            for &span_index in &occurrences[&written] {
                let span = &page_spans[span_index];
                measure_runs.push(MeasureRun {
                    measure: span.measure,
                    system: run_system,
                    x0: run_x0,
                    x1: run_x1,
                });

                // The measure's boxes, each carrying its slice of the
                // measure's score-time window, weighted by box width.
                if first < last {
                    let run_width: f32 = boxes[first..last].iter().map(|(x0, x1)| x1 - x0).sum();
                    let mut before = 0.0_f32;
                    for (index, (x0, x1)) in boxes[first..last].iter().enumerate() {
                        let width = x1 - x0;
                        let f0 = if run_width > 0.0 {
                            before / run_width
                        } else {
                            0.0
                        };
                        before += width;
                        let f1 = if run_width > 0.0 {
                            before / run_width
                        } else {
                            1.0
                        };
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
            }
            first = last;
        }

        // The page's global ids are the merge's consecutive numbering
        // over its PLAYED spans (every occurrence), so the next page's
        // base advances by the played count — the unique count would
        // slide every later page's notes onto earlier pages' ink.
        measure_offset += span_count as u32;
        placement_base += systems.len();
    }
    measure_offsets.push(measure_offset);

    // Played order: sequential occurrence ids ascend in played order,
    // so sorting by id puts the runs and boxes back in the order the
    // music plays — the scroll map walks them as a timeline, and the
    // placement lookups binary-search. Stable, so a merged measure's
    // several boxes keep their left-to-right order.
    measure_runs.sort_by_key(|run| run.measure);
    measures.sort_by_key(|box_| box_.measure);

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
        .enumerate()
        .map(|(band, ((zone, placement), cut))| {
            if *cut {
                // A band that changed meter keeps its leading time
                // signature on the strip even though the clef/key
                // header was cut; protect that kept meter glyph too.
                let kept_meter_right = band_time_signature_boxes[band]
                    .iter()
                    .filter(|&&(x0, _, x1, _)| {
                        x0 <= placement.x_offset + placement.space * 2.0 && x1 > placement.x_offset
                    })
                    .map(|&(_, _, x1, _)| x1)
                    .fold(f32::NEG_INFINITY, f32::max);
                if kept_meter_right.is_finite() {
                    kept_meter_right
                } else {
                    placement.x_offset
                }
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
    for (band, (placement, staff_rows)) in placements.iter().zip(&placement_staff_rows).enumerate()
    {
        let (band_objects, mut band_heads, band_rejects) = ink::extract_objects_with_rejects(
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
        // A born-digital page knows every notehead's exact position.
        // Add the ones the raster detector missed (ledger-line heads,
        // a head touching a dynamic) before the head list is frozen.
        add_glyph_heads(
            &band_objects,
            &mut band_heads,
            placement,
            &score.pages[placement.page].glyphs,
            band_height,
        );
        // Time-signature digits are tall stacked glyphs whose lobes can
        // pass the notehead shape gates. They are meter ink, never a
        // notehead: keep them out of matching, chord adoption, and
        // ghost lighting.
        let meter_boxes = &band_time_signature_boxes[band];
        if !meter_boxes.is_empty() {
            band_heads.retain(|head| !in_any_box(meter_boxes, head.cx, head.cy));
        }
        // Stacked chord heads that print touching come out as one
        // candidate; splitting them lets both chord members light.
        split_fused_heads(&mut band_heads, placement.space);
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
            &first_occurrence,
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

    // Reserve printed tie-continuation heads before note pairing. OMR
    // merges tied segments into one score note carrying only the start
    // head's x, so the tie-stop head prints as an unmatched extra. The
    // beat-fraction prediction of a later note can land closer to that
    // stop head than to its own displaced head (the 14:37 bass: the
    // quarter note's prediction sat on the tie stop, stealing its light
    // while the real quarter head stayed dark). A head joined by a
    // printed tie arc to an earlier same-row head, lying inside that
    // earlier score note's sounding window, is a continuation: claim it
    // so the DP cannot match a fresh onset to it, and let the real
    // next head take the note.
    for (band, note_indices) in band_notes.iter().enumerate() {
        if note_indices.is_empty() {
            continue;
        }
        let space = placements[band].space;
        let rows = &placement_staff_rows[band];
        if rows.len() < 5 {
            continue;
        }
        let step = (space * 0.5).max(1.0);
        let mut groups: std::collections::BTreeMap<(usize, i32), Vec<usize>> =
            std::collections::BTreeMap::new();
        for (head_index, head) in heads_per_band[band].iter().enumerate() {
            if head.matched {
                continue;
            }
            let Some(staff) = rows.chunks_exact(5).position(|chunk| {
                let top = chunk.iter().cloned().fold(f32::MAX, f32::min);
                let bottom = chunk.iter().cloned().fold(f32::MIN, f32::max);
                let staff_space = ((bottom - top) / 4.0).max(1.0);
                head.cy >= top - staff_space * 3.0 && head.cy <= bottom + staff_space * 3.0
            }) else {
                continue;
            };
            let row = (head.cy / step).round() as i32;
            groups.entry((staff, row)).or_default().push(head_index);
        }
        let width = i64::from(canvas.width());
        let height = i64::from(canvas.height());
        let mut continuation: Vec<usize> = Vec::new();
        for group in groups.values_mut() {
            group.sort_by(|&a, &b| {
                heads_per_band[band][a]
                    .cx
                    .partial_cmp(&heads_per_band[band][b].cx)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for pair in group.windows(2) {
                let (a_index, b_index) = (pair[0], pair[1]);
                let a = &heads_per_band[band][a_index];
                let b = &heads_per_band[band][b_index];
                if (a.cy - b.cy).abs() > space * 0.25 {
                    continue;
                }
                let Some((t_at_b, slack)) = score_time_at_x(&measures, b.cx, space) else {
                    continue;
                };
                let covered = note_indices.iter().any(|&note_index| {
                    let Some((px, py, _)) = predictions[note_index] else {
                        return false;
                    };
                    let note = &score.notes[note_index];
                    if (px - a.cx).abs() > space * MATCH_GATE_X_SPACES
                        || (py - a.cy).abs() > space * MATCH_GATE_Y_SPACES
                    {
                        return false;
                    }
                    note.start_time <= t_at_b + slack && t_at_b <= note.end_time + slack
                });
                if !covered {
                    continue;
                }
                let bridge = tie_bridge_between(
                    &a.pixels,
                    a.cy,
                    &b.pixels,
                    b.cy,
                    space,
                    rows,
                    width,
                    height,
                    |x, y| {
                        let pixel = canvas.get_pixel(x as u32, y as u32);
                        (u16::from(pixel[0]) + u16::from(pixel[1]) + u16::from(pixel[2])) / 3 < 150
                    },
                );
                if bridge && !continuation.contains(&b_index) {
                    continuation.push(b_index);
                }
            }
        }
        for head_index in continuation {
            heads_per_band[band][head_index].matched = true;
        }
    }

    for (band, note_indices) in band_notes.iter_mut().enumerate() {
        if note_indices.is_empty() {
            continue;
        }
        let space = placements[band].space;
        // Both sides in scan order: heads by (x, y) — raster order is
        // not scan order, hollows trail filleds — and notes by their
        // predicted (x, y), which chord-mates share.
        let mut band_heads: Vec<Head> = heads_per_band[band]
            .iter()
            .filter(|head| !head.matched)
            .cloned()
            .collect();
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
        let mut band_heads = clustered;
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
                // A saturated pair costs exactly what skipping does,
                // so it wins only through the order constraint —
                // letting it cost LESS than skipping lets any
                // headless note steal an on-pitch head in dense
                // repeated-pitch regions (the post-rewind systems
                // lost a hundred heads that way). The y term still
                // outweighs a saturated x reach (×9): the pitch row
                // is ground truth while the beat-fraction x is an
                // estimate, so a head on the wrong row never wins on
                // x proximity alone.
                let raw_reach = dx / space;
                let reach = raw_reach.min(MATCH_GATE_X_SPACES);
                // Past the gate every head costs the same skip floor
                // so a far on-pitch head can still satisfy the order
                // constraint. Keep a tiny slope on what lies beyond:
                // when an identical-pitch head in the previous measure
                // (a printed note the OMR dropped) and the note's own
                // head in this measure are both saturated, the nearer
                // one is the note's, not whichever prints earlier.
                let far_slope = ((raw_reach - MATCH_GATE_X_SPACES).max(0.0) * 0.05).min(1.0);
                cost[i][j] = reach * reach + far_slope + (dy * dy) / (space * space) * 9.0;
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
        // Matcher trace: the prediction each note placed at and the
        // head the assignment gave it (SCORELINE_STRIP_DEBUG_DIR) —
        // pairing defects (a stolen neighbour head, a stranded own
        // head) are invisible in the aggregate counts. Best-effort: a
        // missing debug directory must never kill a build.
        if let Ok(dir) = std::env::var("SCORELINE_STRIP_DEBUG_DIR") {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(std::path::Path::new(&dir).join("matches.txt"))
            {
                for (ni, &note_index) in note_indices.iter().enumerate() {
                    let (px, py, _) =
                        predictions[note_index].expect("band holds placed notes only");
                    let matched = pairs.iter().find(|&&(i, _)| i == ni);
                    let head = matched.map(|&(_, hj)| &band_heads[hj]);
                    let _ = writeln!(
                        file,
                        "note {} pitch {} pred ({:.1}, {:.1}) -> {} ({:.1}, {:.1})",
                        note_index,
                        score.notes.get(note_index).map_or(0, |n| n.pitch),
                        px,
                        py,
                        head.map_or("SKIP", |_| "head"),
                        head.map_or(0.0, |h| h.cx),
                        head.map_or(0.0, |h| h.cy),
                    );
                }
            }
        }
        for &(ni, hj) in &pairs {
            note_matched[ni] = true;
            let note_index = note_indices[ni];
            // The matched head is a clone (sorted/clustered) of an
            // original in `heads_per_band`; flag both the original
            // (the layer's adoption passes read it) and the clone
            // (the pitch-row rescue below hunts unclaimed clones and
            // must not hand the same head to a second note).
            flag_head_matched(&band_heads[hj], &mut heads_per_band[band]);
            band_heads[hj].matched = true;
            let track = score.notes.get(note_index).map_or(0, |note| note.track);
            let (_, pitch_y, _) = predictions[note_index].expect("band holds placed notes only");
            notes[note_index] = Some(matched_head_spot(
                &band_heads[hj],
                pitch_y,
                space,
                &canvas,
                &placement_staff_rows[band],
                track,
            ));
            heads_matched += 1;
        }

        // Pitch-row rescue. The assignment skips a note whose head
        // prints past the x gate — a saturated reach costs exactly
        // what skipping does — and the snap pass then often lands the
        // stranded note on a NEIGHBOUR voice's head (the 34.24s
        // chord's C4 prediction sat 3 spaces from its own head; B3
        // and G3 stranded beside it snapped onto the C4's head while
        // their own halves printed 4 spaces right, where the beat
        // fraction cannot see them). The pitch row is exact — half a
        // space is one diatonic step — so a head ON the note's row
        // within a wide reach is the note's own ink: claim the
        // nearest unclaimed one, in prediction-x order so repeated
        // notes pair in scan order and never reach backwards. Heads
        // still unclaimed after this fall to the snap pass as before.
        const RESCUE_REACH_SPACES: f32 = 8.0;
        const RESCUE_ROW_SPACES: f32 = 0.3;
        for (ni, &note_index) in note_indices.iter().enumerate() {
            if note_matched[ni] {
                continue;
            }
            let (x, pitch_y, _) = predictions[note_index].expect("band holds placed notes only");
            let rescued = band_heads
                .iter()
                .enumerate()
                .filter(|(_, head)| {
                    !head.matched
                        && (head.cy - pitch_y).abs() <= space * RESCUE_ROW_SPACES
                        && head.cx >= x - space
                        && (head.cx - x) <= space * RESCUE_REACH_SPACES
                })
                .min_by(|(_, a), (_, b)| {
                    (a.cx - x)
                        .abs()
                        .partial_cmp(&(b.cx - x).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            let Some((hj, _)) = rescued else {
                continue;
            };
            note_matched[ni] = true;
            flag_head_matched(&band_heads[hj], &mut heads_per_band[band]);
            band_heads[hj].matched = true;
            let track = score.notes.get(note_index).map_or(0, |note| note.track);
            notes[note_index] = Some(matched_head_spot(
                &band_heads[hj],
                pitch_y,
                space,
                &canvas,
                &placement_staff_rows[band],
                track,
            ));
            heads_matched += 1;
            // The clone lives in `band_heads`; the spot builder read
            // the clone — keep the pair list coherent for the trace
            // above and the unmatched-head count below.
            pairs.push((ni, hj));
        }

        // Notes the assignment left unmatched: the snap fallback —
        // the nearest detection-grade head in the window. Its pixels
        // ride along, so the recolor lights the whole notehead by
        // membership instead of stroking a box around it.
        let mut taken_snaps: Vec<(f32, f32)> = Vec::new();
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
            // The snap is pitch-blind: its window may reach a
            // neighbour's head (a displaced prediction, a fused stack
            // the detector split low), and a recolor there paints ink
            // that is not this note's — the 34.24s chord's stranded
            // treble notes snapped onto the previous quarter's head,
            // lighting it twice while their own halves stayed dark.
            // The pitch row is exact, so: a blob whose ink never
            // reaches the note's own row band is refused (the note
            // stays a prediction box — dark and QA-reported — rather
            // than lighting a stranger); a blob that does reach it is
            // the note's own head under a bad split, and the light
            // re-anchors to the row with the ink the ellipse there
            // collects (the 38.24s chord's fused third).
            let mut spot_y = snapped_spot.y;
            let mut spot_x = snapped_spot.x;
            let mut half_w = snapped_spot.half_w;
            let mut half_h = snapped_spot.half_h;
            let mut pixels = snapped_spot.pixels;
            let mut effective_snapped = snapped;
            if snapped {
                // The snap is pitch-blind: with the DP skipping a
                // displaced prediction (a saturated reach costs what
                // skipping does), several notes can snap onto the
                // SAME blob — the 34.24s chord's stranded treble
                // notes all landed on the previous quarter's head,
                // lighting it thrice while their own halves stayed
                // dark. First snap wins: a later snap onto an
                // already-taken blob is refused, the note keeps its
                // prediction box, and chord completion re-detects it
                // at the printed column from the mates that did land
                // truthfully. A split blob from a fused stack sits
                // several pixels from its mate — well outside the
                // same-blob epsilon — and snaps on freely.
                let same_blob = taken_snaps.iter().any(|&(tx, ty)| {
                    (tx - snapped_spot.x).abs() <= space * 0.15
                        && (ty - snapped_spot.y).abs() <= space * 0.15
                });
                // The pitch row is exact to half a staff space, so for
                // a chord member whose mates already lit, a blob centred
                // on a neighbouring row is a mate's/stranger's head —
                // the snap reaches a stranger when the member's own
                // head failed detection inside the shared stem stack
                // (the fermata chord's E3 snapped onto the F3 eighth
                // half a space below its row). Refuse it so chord
                // completion gathers the member's own ink at the chord
                // column. A lone note still takes a pitch-error snap:
                // its own head may genuinely print on the neighbour row
                // when the transcription misread the pitch.
                let has_lit_chord_mate =
                    score.notes.iter().enumerate().any(|(other_index, other)| {
                        other_index != note_index
                            && (other.start_time - score.notes[note_index].start_time).abs() <= 1e-6
                            && notes
                                .get(other_index)
                                .and_then(|spot| spot.as_ref())
                                .is_some_and(|spot| {
                                    !spot.pixels.is_empty()
                                        && matches!(
                                            spot.origin,
                                            NoteSpotOrigin::HeadInk
                                                | NoteSpotOrigin::SnappedInk
                                                | NoteSpotOrigin::ChordInk
                                                | NoteSpotOrigin::ProvenInk
                                        )
                                })
                    });
                let off_row = has_lit_chord_mate
                    && (snapped_spot.y - y).abs() > space * SNAP_ROW_TOLERANCE_SPACES;
                if same_blob || off_row {
                    effective_snapped = false;
                    spot_x = x;
                    spot_y = y;
                    half_w = space * FALLBACK_HALF_WIDTH_SPACES;
                    half_h = space * FALLBACK_HALF_HEIGHT_SPACES;
                    pixels = Vec::new();
                } else {
                    taken_snaps.push((snapped_spot.x, snapped_spot.y));
                    // Coverage repair: a blob split from fused ink can
                    // sit between two heads (the 38.24s chord's third
                    // split at the waist). When the blob reaches the
                    // note's pitch row, the head's own ink extends
                    // there — collect it so the light covers the whole
                    // printed head. The centre stays the blob's: the
                    // pitch row is exact only when the transcription
                    // is, and an OMR pitch error's snap must land on
                    // the ink it found.
                    let row_reach = (space * 0.6) as i32;
                    let pitch_row_i = y.round() as i32;
                    let touches_row = pixels
                        .iter()
                        .any(|&(_, py)| (py - pitch_row_i).abs() <= row_reach);
                    if touches_row {
                        let grown = head_pixels_at_pitch_row(
                            &canvas,
                            snapped_spot.x,
                            y,
                            space,
                            &placement_staff_rows[band],
                        );
                        if std::env::var("SCORELINE_SNAP_DEBUG").is_ok() {
                            eprintln!(
                                "snap debug: note {} pitch {} blob ({:.1},{:.1}) {}px \
                                 pitch row {:.1} grown {}px",
                                note_index,
                                score.notes.get(note_index).map_or(0, |n| n.pitch),
                                snapped_spot.x,
                                snapped_spot.y,
                                pixels.len(),
                                y,
                                grown.len(),
                            );
                        }
                        if !grown.is_empty() {
                            pixels.extend(grown);
                            pixels
                                .sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                            pixels.dedup();
                            let (min_x, min_y) = pixels
                                .iter()
                                .copied()
                                .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
                                .expect("snapped pixels non-empty");
                            let (max_x, max_y) = pixels
                                .iter()
                                .copied()
                                .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
                                .expect("snapped pixels non-empty");
                            half_w = ((max_x - min_x + 1) as f32 * 0.5).max(space * 0.35);
                            half_h = ((max_y - min_y + 1) as f32 * 0.5).max(space * 0.3);
                        }
                    }
                }
            }
            if effective_snapped {
                ink_snapped += 1;
            } else {
                inkless += 1;
            }
            pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            let track = score.notes.get(note_index).map_or(0, |note| note.track);
            notes[note_index] = Some(NoteSpot {
                x: spot_x,
                y: spot_y,
                half_w,
                half_h,
                pixels,
                origin: if effective_snapped {
                    NoteSpotOrigin::SnappedInk
                } else {
                    NoteSpotOrigin::Prediction
                },
                track,
            });
        }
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
                matches!(
                    spot.origin,
                    NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk
                )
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
        if std::env::var("SCORELINE_CHORD_DEBUG").is_ok() {
            eprintln!(
                "chord debug: group start {:.3} members {:?} anchors {:?}",
                score.notes[members[0]].start_time,
                members
                    .iter()
                    .map(|&index| (
                        index,
                        score.notes[index].pitch,
                        notes[index].as_ref().map(|s| (s.origin, s.x, s.y))
                    ))
                    .collect::<Vec<_>>(),
                anchors,
            );
        }
        // A member riding a mate's spot took ink that is not its own.
        // Compare centres with a small tolerance scaled by the staff
        // space instead of a rounded key: two members snapped onto the
        // same head can differ by a fraction of a pixel in y and land
        // in neighbouring key cells (the fused-second chord at 1042 s
        // slipped through exactly there, leaving its upper head dark).
        let (_, _, chord_space) = predictions[members[0]].unwrap_or((0.0, 0.0, 10.0));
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
            let Some((px, py, space)) = predictions[index] else {
                if std::env::var("SCORELINE_CHORD_DEBUG").is_ok() {
                    eprintln!(
                        "chord debug: member {index} pitch {} no prediction, spot {:?}",
                        score.notes[index].pitch,
                        notes[index].as_ref().map(|s| (s.x, s.y, s.origin)),
                    );
                }
                continue;
            };
            let (Some(spot), track) = (
                notes[index].as_ref(),
                score.notes.get(index).map_or(0, |n| n.track),
            ) else {
                continue;
            };
            let riding = matches!(spot.origin, NoteSpotOrigin::SnappedInk) && {
                let spot_x = spot.x;
                let spot_y = spot.y;
                note_duplicates_member(&notes, &members, index, spot_x, spot_y, chord_space)
            };
            // Off-column members: their spot proved ink (usually a
            // solid head) far from the chord's column — a stranger's,
            // not their own. The column ink near their pitch row is
            // where their head prints with its mates.
            // Only a spot that also sits far from its OWN predicted
            // column is a stranger's head. The engraving can put one
            // stave's half notes several spaces left of the other
            // stave's beat (263 s: bass half notes at the barline,
            // treble G on its beat two); a head matched right at its
            // own prediction row/column is genuine and must not be
            // dragged back to the other stave's column.
            let off_column = column_count >= 2
                && matches!(
                    spot.origin,
                    NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk
                )
                && (spot.x - column_x).abs() > space * CHORD_OFF_COLUMN_SPACES
                && (spot.x - px).abs() > space * MATCH_GATE_X_SPACES;
            if !matches!(spot.origin, NoteSpotOrigin::Prediction) && !riding && !off_column {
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
                    (a.0 - py)
                        .abs()
                        .partial_cmp(&(b.0 - py).abs())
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
            if mate_track == member_track && (py - mate_y).abs() > space * CHORD_GUARD_Y_SPACES {
                if std::env::var("SCORELINE_CHORD_DEBUG").is_ok() {
                    eprintln!(
                        "chord debug: member {index} pitch {} guard skip py {py:.1} mate_y {mate_y:.1} space {space:.1}",
                        score.notes[index].pitch,
                    );
                }
                continue;
            }
            let band = note_band[index];
            let snap_hit = snap_spot_to_ink(
                &canvas,
                mate_x,
                py,
                space,
                &placement_staff_rows[band],
                header_zone[band],
                CHORD_WINDOW,
            );
            // A snap that came back on *any already lit member's
            // head* — the nearest detection-grade head in the window
            // is an anchor, usually because the member's own head
            // printed but failed detection (a hollow ring a staff line
            // splits, a head fused into a stack component) — would
            // re-ride a neighbour and leave the member dark. The
            // chord column with the member's predicted pitch row is
            // where the member's own ink prints; force it straight off
            // the canvas instead.
            let snap_rode_mate = snap_hit.as_ref().is_none_or(|spot| {
                pool.iter().any(|&(anchor_y, anchor_x, _)| {
                    (spot.x - anchor_x).abs() <= space * 0.4
                        && (spot.y - anchor_y).abs() <= space * 0.6
                }) || ((spot.x - mate_x).abs() <= space * 0.4
                    && (spot.y - mate_y).abs() <= space * 0.6)
            });
            let completed = if snap_rode_mate {
                let forced = chord_force_ink(&canvas, mate_x, py, space);
                probe_second_head(forced, mate_x, mate_y, py, space, &canvas)
            } else {
                snap_hit.expect("snap_rode_mate implies a snap hit")
            };
            if completed.pixels.is_empty() {
                if std::env::var("SCORELINE_CHORD_DEBUG").is_ok() {
                    let raw = chord_force_ink_raw(&canvas, mate_x, py, space);
                    let stats = head_ink_shape_stats(&raw, space);
                    eprintln!(
                        "chord debug: member {index} pitch {} completion empty at mate ({mate_x:.1}, {py:.1}) \
                         raw {} px, shape w {:.2} h {:.2} fill {:.2} centre {:.2} passed {}",
                        score.notes[index].pitch,
                        raw.len(),
                        stats.width_sp,
                        stats.height_sp,
                        stats.fill,
                        stats.centre_fill,
                        stats.passed,
                    );
                }
                continue;
            }
            let mut pixels = completed.pixels;
            // The completion's snap returns a blob whose centre can
            // sit below the note's own head (the fused-third split
            // puts the blob in the shared waist); the pitch row is
            // exact, so when the blob reaches it, collect the ink
            // inside the row's ellipse too — the 38.24s chord's top
            // note lit only from the waist down without this.
            let row_reach = (space * 0.6) as i32;
            let pitch_row_i = py.round() as i32;
            if pixels
                .iter()
                .any(|&(_, pyy)| (pyy - pitch_row_i).abs() <= row_reach)
            {
                let grown = head_pixels_at_pitch_row(
                    &canvas,
                    completed.x,
                    py,
                    space,
                    &placement_staff_rows[band],
                );
                if !grown.is_empty() {
                    pixels.extend(grown);
                    pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                    pixels.dedup();
                }
            }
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

    // A snap, chord completion, or self-proof can still land on meter
    // ink when the prediction sits at a measure opening that carries a
    // time signature. Meter digits are not noteheads: drop such a spot
    // back to its bare prediction so it stays dark instead of lighting
    // the signature.
    for (band, note_indices) in band_notes.iter().enumerate() {
        let meter_boxes = &band_time_signature_boxes[band];
        if meter_boxes.is_empty() {
            continue;
        }
        for &index in note_indices {
            let Some(spot) = notes.get_mut(index).and_then(Option::as_mut) else {
                continue;
            };
            if spot.pixels.is_empty() || !in_any_box(meter_boxes, spot.x, spot.y) {
                continue;
            }
            let (px, py, space) = predictions[index].unwrap_or((spot.x, spot.y, 10.0));
            spot.x = px;
            spot.y = py;
            spot.half_w = space * FALLBACK_HALF_WIDTH_SPACES;
            spot.half_h = space * FALLBACK_HALF_HEIGHT_SPACES;
            spot.pixels.clear();
            spot.origin = NoteSpotOrigin::Prediction;
        }
    }

    // Repeated playback occurrences share one printed notehead: the
    // strip lays each written measure's ink out once, and later passes
    // reuse those printed columns. The matcher and snaps run per
    // occurrence, so a second pass can miss ink the first pass proved —
    // its prediction is identical, but the one-to-one head assignment
    // already spent that head, and a snap window reaching less far than
    // the assignment can strand it (the beamed pair a repeat replays
    // 39 s later). Once any occurrence of a printed note proved ink,
    // every occurrence of that same printed note carries the same spot.
    // Identity includes the played track and written position, so a
    // genuine second voice printing at the same place still shares the
    // head it would have shared on paper.
    type PrintedNoteKey = (
        u16, // page
        u32, // page-local measure
        u8,  // staff
        u8,  // step
        i8,  // alter
        i8,  // octave
        i16, // bottom-line diatonic
        u32, // position_q bits
        u32, // measure_len_q bits
        u8,  // sounding pitch
        u16, // track
    );
    let printed_note_key = |index: usize| -> Option<PrintedNoteKey> {
        let meta = score.sheet.get(index)?;
        let note = score.notes.get(index)?;
        Some((
            meta.page,
            meta.measure,
            meta.staff,
            meta.step,
            meta.alter,
            meta.octave,
            meta.bottom_line_diatonic,
            meta.position_q.to_bits(),
            meta.measure_len_q.to_bits(),
            note.pitch,
            note.track,
        ))
    };
    let mut canonical_spots: std::collections::BTreeMap<PrintedNoteKey, NoteSpot> =
        std::collections::BTreeMap::new();
    for index in 0..score.sheet.len() {
        let Some(key) = printed_note_key(index) else {
            continue;
        };
        let Some(Some(spot)) = notes.get(index) else {
            continue;
        };
        if spot.pixels.is_empty() {
            continue;
        }
        canonical_spots.entry(key).or_insert_with(|| spot.clone());
    }
    if !canonical_spots.is_empty() {
        for index in 0..score.sheet.len() {
            let Some(key) = printed_note_key(index) else {
                continue;
            };
            let Some(spot) = canonical_spots.get(&key) else {
                continue;
            };
            let Some(slot) = notes.get_mut(index) else {
                continue;
            };
            let same_ink = slot.as_ref().is_some_and(|current| {
                current.origin == spot.origin
                    && current.x == spot.x
                    && current.y == spot.y
                    && current.pixels == spot.pixels
            });
            if !same_ink {
                *slot = Some(spot.clone());
            }
        }
    }

    // Consumed-head tagging. A snapped, chord-completed,
    // or self-proven note rides one specific detected head's ink — the
    // snap pass re-detects that head and clones its pixels, completion
    // gathers its ink whole, self-proof gathers a head-shaped blob at
    // the prediction — while the DP assignment never paired that head
    // (its note lost the monotone race or never placed). Left untagged,
    // the layer's orphan/ghost adoption would hand the head a second,
    // scroll-derived window and double-light ink a note already owns.
    // The DP's `matched` flag says "paired to a note"; these heads are
    // equally owned — the spot's ellipse carries their centre and its
    // pixels contain the head's. HeadInk spots are deliberately not
    // ownership: a fused-second head rides its mate's tall HeadInk
    // window while remaining a real printed note the orphan pass must
    // still see (the medley's final chord). Only ink-minting passes
    // that took another head's exact pixels count.
    if !notes.is_empty() {
        let consumed: Vec<ConsumedInk> = notes
            .iter()
            .flatten()
            .filter(|spot| {
                matches!(
                    spot.origin,
                    NoteSpotOrigin::SnappedInk
                        | NoteSpotOrigin::ChordInk
                        | NoteSpotOrigin::ProvenInk
                )
            })
            .map(|spot| {
                (
                    spot.x,
                    spot.y,
                    spot.half_w,
                    spot.half_h,
                    spot.pixels.iter().copied().collect(),
                )
            })
            .collect();
        if !consumed.is_empty() {
            for band_heads in &mut heads_per_band {
                for head in band_heads.iter_mut() {
                    if head.matched {
                        continue;
                    }
                    let owned = consumed.iter().any(|(sx, sy, hw, hh, ink)| {
                        let dx = (sx - head.cx) / hw.max(1.0);
                        let dy = (sy - head.cy) / hh.max(1.0);
                        dx * dx + dy * dy <= 1.0 && head.pixels.iter().all(|p| ink.contains(p))
                    });
                    if owned {
                        head.matched = true;
                    }
                }
            }
        }
    }

    // Count unclaimed heads from the final ownership flags rather than
    // subtracting during adoption: a head can be adopted by more than one
    // ink-minting spot (chord completion copies pixels), and decrementing
    // per adoption drove the counter below zero.
    let unmatched_heads = heads_per_band
        .iter()
        .flatten()
        .filter(|head| !head.matched)
        .count();
    let mut heads: Vec<Head> = heads_per_band.into_iter().flatten().collect();

    // Pass 8: uniform measures. Every measure re-layouts to a width
    // proportional to its printed duration — equal measures print
    // equally wide (the engraved spacing varied with note density and
    // oemer's merges), and the scroll reads as one continuous line.
    // The raster is resampled column-wise through the same monotone
    // map that moves the geometry, so ink, barlines, note spots,
    // scroll anchors, and detection pixels all stay in agreement.
    let width = if options.uniform_measures && !measures.is_empty() {
        let strip_space = median(
            &placements
                .iter()
                .map(|placement| placement.space)
                .collect::<Vec<_>>(),
        )
        .unwrap_or(20.0);
        warp_uniform_measures(
            &mut canvas,
            &mut measures,
            &mut measure_runs,
            &mut notes,
            &mut heads,
            &mut objects,
            &mut band_time_signature_boxes,
            strip_space,
        )
    } else {
        canvas.width()
    };

    // The raster keeps both printed strokes of a light-light section
    // barline; after the uniform-measure stretch the pair reads as a
    // spare measure line beside the real boundary. Collapse only those
    // thin-stroke pairs to one barline, on the final canvas so the
    // measure layout and warp map stay untouched. Heavy final/repeat
    // strokes are not thin pairs and stay printed.
    {
        let mut boundaries: std::collections::BTreeSet<(i64, usize)> =
            std::collections::BTreeSet::new();
        for box_ in &measures {
            if box_.x1.is_finite() {
                boundaries.insert(((box_.x1 * 4.0).round() as i64, box_.band));
            }
        }
        let canvas_height = canvas.height();
        let raw: &mut [u8] = canvas.as_mut();
        for (x4, band) in boundaries {
            let Some(rows) = placement_staff_rows.get(band) else {
                continue;
            };
            if rows.len() < 5 {
                continue;
            }
            let top_row = rows[0]
                .round()
                .clamp(0.0, canvas_height as f32 - 1.0) as u32;
            let bottom_row = rows[rows.len() - 1]
                .round()
                .clamp(top_row as f32, canvas_height as f32 - 1.0) as u32;
            let space = ((rows[4] - rows[0]) / 4.0).max(1.0);
            collapse_light_double_barlines(
                raw,
                width,
                canvas_height,
                &[x4 as f32 / 4.0],
                top_row,
                bottom_row,
                space,
            );
        }
    }

    // Pass 9: post-warp rescue. Once the canvas is final, a Prediction
    // still holding its beaten prediction has nowhere left to go but
    // this sweep: the notes that matched heads, snapped, completed, or
    // self-proved are done — only predictions passed every earlier gate
    // by *missing* the ink (or gathering it a hair under the proof
    // floor) while the engraving sits a fraction of a space left of the
    // beat-fraction column the warp left them on.
    let meter_boxes: Vec<(f32, f32, f32, f32)> = band_time_signature_boxes
        .iter()
        .flatten()
        .copied()
        .collect();
    let rescued = rescue_dark_predictions(&canvas, &mut notes, &predictions, score, &meter_boxes);

    Ok(SheetStrip {
        rgba: canvas.into_raw(),
        width,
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
        rescued,
        unmatched_heads,
        rejected_cores,
        objects,
        heads,
        staff_rows: placement_staff_rows,
        note_space: predictions
            .into_iter()
            .map(|place| place.map(|(_, _, space)| space))
            .collect(),
        sliced_bands: sliced,
        band_headers,
    })
}

/// A monotone piecewise-linear x remap: `olds[i] ↦ news[i]`, linear in
/// between. Before the first knot it is the identity (the leading
/// header region keeps its width); past the last knot it extends by
/// the same slope it arrived on (the trailing margin keeps its width).
/// The uniform-measure warp builds it from many small knots — one per
/// printed-glyph / whitespace run — so ink columns keep their exact
/// width while the gaps between them absorb a measure's size change.
#[derive(Debug, Clone)]
struct XMap {
    olds: Vec<f32>,
    news: Vec<f32>,
}

impl XMap {
    fn map(&self, x: f32) -> f32 {
        let olds = &self.olds;
        if olds.is_empty() || x <= olds[0] {
            return x;
        }
        let last = olds.len() - 1;
        if x >= olds[last] {
            return self.news[last] + (x - olds[last]);
        }
        let upper = olds.partition_point(|&old| old < x).max(1);
        let (o0, o1) = (olds[upper - 1], olds[upper]);
        let (n0, n1) = (self.news[upper - 1], self.news[upper]);
        if o1 <= o0 {
            return n1;
        }
        n0 + (n1 - n0) * (x - o0) / (o1 - o0)
    }

    /// The inverse map — the resampler walks new columns and asks for
    /// each one where its ink came from.
    fn inverse(&self, nx: f32) -> f32 {
        let news = &self.news;
        if news.is_empty() || nx <= news[0] {
            return nx;
        }
        let last = news.len() - 1;
        if nx >= news[last] {
            return self.olds[last] + (nx - news[last]);
        }
        let upper = news.partition_point(|&new| new < nx).max(1);
        let (o0, o1) = (self.olds[upper - 1], self.olds[upper]);
        let (n0, n1) = (news[upper - 1], news[upper]);
        if n1 <= n0 {
            return o1;
        }
        o0 + (o1 - o0) * (nx - n0) / (n1 - n0)
    }
}

/// Fraction of the score's median measure duration a span must cover
/// before its duration is trusted as whole bars. OMR sometimes drops an
/// eighth from a full bar (2.5q for a 3q measure); snapping those to a
/// full cell keeps the scroll uniform instead of printing one narrow
/// measure among full ones. Genuine anacrusis measures (well under half
/// a bar) keep their printed width.
const WARP_SNAP_RATIO: f32 = 0.6;
/// How far the warp may stretch or squeeze one box relative to its
/// printed width. Beyond this the scroll spacing gives up on exact
/// duration proportionality — a degenerate box (a barline sliver
/// misread as a measure, with a full bar's duration) would otherwise
/// pull a full cell and smear its printed columns across it: the
/// fading black bar at band joins.
const WARP_MAX_STRETCH: f32 = 2.5;
const WARP_MIN_STRETCH: f32 = 0.5;
/// How far a whitespace run may stretch inside its box. Ink runs stay
/// rigid; capping the gaps keeps a misread sliver of white from
/// opening into a wide hole, with the box keeping whatever width its
/// runs actually produced.
const WARP_MAX_GAP_STRETCH: f32 = 4.0;
/// Inter-measure box gaps at or under this many strip pixels are
/// rounding slack between two bands' barline edges, not a real printed
/// lead-in. Preserving them verbatim leaves a one-column white hairline
/// through the staff lines at every band seam after the warp, so they
/// collapse to zero like every other adjacent box pair.
const WARP_SEAM_GAP_MAX: f32 = 4.0;
/// Minimum whitespace gap inside a measure, in staff spaces: dense
/// measures compress their whitespace to fit the uniform cell, and a
/// floor in pixels let engraving print noteheads a fraction of a space
/// from the barline (the 548 s "measure lines cut off notes" report).
/// Keeping at least 0.45 spaces of white between any two ink runs — a
/// barline and a notehead included — makes collision impossible and
/// lets the measure widen instead. A small absolute floor keeps the
/// rule meaningful on low-resolution fixtures.
const WARP_MIN_GAP_SPACES: f32 = 0.45;
const WARP_MIN_GAP_FLOOR_PX: f32 = 4.0;

/// Pixel average below which a column counts as printed ink in the
/// warp's profile. The same threshold the head detector uses.
const WARP_INK_AVERAGE: u32 = 150;

/// Re-layouts every measure to a duration-proportional width. Printed
/// strokes (noteheads, stems, beams, clefs, barlines, text) keep their
/// exact pixel width; only the white gaps between them stretch or
/// shrink to reach the measure's target. Full measures land one cell
/// wide, merged measures one cell per printed bar, and an anacrusis
/// keeps its engraved width. The same monotone map moves every piece
/// of strip geometry — boxes, runs, note spots (and their exact
/// pixels), heads, and the ink-object map. Vertical geometry is
/// untouched. Returns the new strip width.
fn warp_uniform_measures(
    canvas: &mut RgbaImage,
    measures: &mut [MeasureBox],
    measure_runs: &mut [MeasureRun],
    notes: &mut [Option<NoteSpot>],
    heads: &mut [Head],
    objects: &mut [InkObject],
    meter_boxes: &mut [Vec<(f32, f32, f32, f32)>],
    space: f32,
) -> u32 {
    if measures.len() < 2 {
        return canvas.width();
    }

    // Box indices grouped by measure, in x order (pass 3 built them
    // left-to-right).
    let mut by_measure: std::collections::BTreeMap<u32, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (index, box_) in measures.iter().enumerate() {
        by_measure.entry(box_.measure).or_default().push(index);
    }
    let mut groups: Vec<(Vec<usize>, f32, f32)> = Vec::with_capacity(by_measure.len());
    for idxs in by_measure.into_values() {
        let first = &measures[idxs[0]];
        let last = &measures[*idxs.last().expect("non-empty group")];
        groups.push((
            idxs,
            last.x1 - first.x0,
            (last.score_end - first.score_start) as f32,
        ));
    }

    // The score's meter: the median printed measure's duration. The
    // durations are snapped to it below so a dropped eighth cannot
    // resize a whole measure.
    let meter = median(
        &groups
            .iter()
            .map(|(_, _, duration)| *duration)
            .filter(|duration| *duration > 0.05)
            .collect::<Vec<_>>(),
    )
    .unwrap_or(0.0);
    if meter <= 0.05 {
        return canvas.width();
    }

    // The scale: strip px per score second, the median measure's own
    // printed rate — the strip keeps its overall look, measures merely
    // even out around it.
    let mut rates: Vec<f32> = Vec::new();
    for (_, printed, duration) in &groups {
        let ratio = duration / meter;
        let snapped = if ratio >= WARP_SNAP_RATIO {
            meter * ratio.round().max(1.0)
        } else {
            *duration
        };
        if snapped > 0.05 && *printed > 4.0 {
            rates.push(printed / snapped);
        }
    }
    let unit = median(&rates).unwrap_or(120.0);

    // Per-box target widths. A full bar takes one cell; a merged span
    // with several printed boxes takes one cell per bar (equal shares
    // within a band, score-time shares when a long measure straddles a
    // system break). A short measure keeps its printed width: its
    // extra room is header padding, not music, and squeezing that was
    // what scrunched the opening pickup notes.
    let mut targets = vec![0.0_f32; measures.len()];
    for (idxs, printed, duration) in &groups {
        let ratio = duration / meter;
        if ratio < WARP_SNAP_RATIO {
            for &index in idxs {
                targets[index] = measures[index].x1 - measures[index].x0;
            }
            continue;
        }
        // One cell per printed box, never fewer: a merged measure with
        // several boxes spans several engraved bars (each delimited by
        // its own barline), so the cells reflect the box count, not a
        // rounding of the recorded duration. Rounding down here would
        // split one cell across two (or three) boxes — the half-width
        // scrunched bars that read as a squeezed, misformed region.
        let cells = ratio.round().max(1.0).max(idxs.len() as f32);
        let want = (unit * meter * cells).max(4.0);
        let band = measures[idxs[0]].band;
        let same_band = idxs.iter().all(|&index| measures[index].band == band);
        if same_band {
            let share = want / idxs.len() as f32;
            for &index in idxs {
                targets[index] = share;
            }
        } else {
            let total = duration.max(0.05);
            for &index in idxs {
                let duration = (measures[index].score_end - measures[index].score_start) as f32;
                targets[index] = want * (duration / total).clamp(0.0, 1.0);
            }
        }
        let _ = printed;
    }

    // Column ink profile: how many dark pixels each strip column holds.
    // Bands sit side by side, so a column's count belongs to one band
    // only; the staff lines form the baseline and anything above it is
    // a printed stroke.
    let (width, height) = canvas.dimensions();
    let raw = canvas.as_raw();
    let mut column_dark = vec![0_u32; width as usize];
    for row in 0..height as usize {
        let base = row * width as usize * 4;
        for (col, count) in column_dark.iter_mut().enumerate() {
            let index = base + col * 4;
            let average =
                (u32::from(raw[index]) + u32::from(raw[index + 1]) + u32::from(raw[index + 2])) / 3;
            if average < WARP_INK_AVERAGE {
                *count += 1;
            }
        }
    }

    // Knots: each box maps to its target width through runs of ink and
    // whitespace. Between boxes the old gap is preserved (band seams
    // are already collapsed to a normal measure gap by the layout).
    let mut olds: Vec<f32> = Vec::with_capacity(measures.len() * 8 + 2);
    let mut news: Vec<f32> = Vec::with_capacity(measures.len() * 8 + 2);
    fn push_knot(olds: &mut Vec<f32>, news: &mut Vec<f32>, old: f32, new: f32) {
        if olds.is_empty() || old > olds[olds.len() - 1] + 0.01 {
            olds.push(old);
            news.push(new);
        }
    }
    let first = &measures[0];
    push_knot(&mut olds, &mut news, first.x0, first.x0);
    let mut cursor = first.x0;
    let mut previous_x1 = first.x0;
    // Played occurrences share printed columns: a repeated measure
    // contributes one box per pass, all with the same x range. The
    // printed ink lays out ONCE — the first occurrence lays out the
    // columns; later occurrences only carry their own time window
    // (remapped with the shared columns below).
    let mut laid_out: std::collections::BTreeSet<(i64, i64)> = std::collections::BTreeSet::new();
    for (box_, &wanted) in measures.iter().zip(&targets) {
        if !laid_out.insert((
            (box_.x0 * 4.0).round() as i64,
            (box_.x1 * 4.0).round() as i64,
        )) {
            continue;
        }
        // Detection's boxes can overlap (imprecise barlines, trimmed
        // leads) — on this book by hundreds of pixels. The map must
        // stay monotone in both coordinates, so this box owns only the
        // columns past where the previous one stopped; the shared
        // columns already carry their mapping from the previous box.
        let x0 = box_.x0.max(previous_x1);
        let x1 = box_.x1.max(x0);
        let source = x1 - x0;
        let target = wanted
            .max(0.0)
            .clamp(source * WARP_MIN_STRETCH, source * WARP_MAX_STRETCH);
        let old_gap = (x0 - previous_x1).max(0.0);
        if old_gap > WARP_SEAM_GAP_MAX {
            cursor += old_gap;
        }
        push_knot(&mut olds, &mut news, x0, cursor);
        if source <= 0.0 || target <= 0.0 {
            cursor += source;
            previous_x1 = x1;
            continue;
        }

        // Classify the box's integer columns, then normalise the run
        // widths to the box's exact (fractional) width.
        let mut runs: Vec<(f32, bool)> = Vec::new();
        let c0 = x0.round() as i64;
        let c1 = x1.round() as i64;
        if c1 > c0 && c0 >= 0 && c1 as usize <= column_dark.len() {
            let slice = &column_dark[c0 as usize..c1 as usize];
            // Glyph edges: a run boundary can fall mid-glyph (a
            // notehead's anti-aliased fringe reads lighter than its
            // core), and stretching those columns mangles the
            // glyph — the deformed noteheads. Widen every ink run by a
            // guard on each side so boundaries land in whitespace.
            const WARP_INK_GUARD: usize = 2;
            // The baseline is the box's WHITESPACE level, not its
            // median: when beams and stems fill over half the columns
            // (a dense beamed measure), the median rises past a lone
            // notehead's column count (measured 36 vs the head's 26)
            // and the head's columns read as whitespace — the warp
            // then squeezes the head to half width and the note
            // prints deformed. A blank column carries only staff
            // lines, so the minimum over the box is the whitespace
            // level, and one dark row above it is a glyph: the
            // counting threshold is the same that produced the
            // minimum, so `min` itself is a true blank column and
            // anything above carries printed ink. Whitespace above
            // the minimum (line-thickness drift) goes rigid —
            // over-classifying ink is self-correcting: excess
            // rigidity falls through to the uniform fallback below,
            // which scales glyphs evenly instead of deforming them.
            let baseline = *slice.iter().min().unwrap_or(&0) as f32;
            let raw: Vec<bool> = slice.iter().map(|&count| count as f32 > baseline).collect();
            let mut guarded = raw.clone();
            for (index, inked) in raw.iter().enumerate() {
                if !inked {
                    continue;
                }
                for delta in 1..=WARP_INK_GUARD {
                    if index >= delta {
                        guarded[index - delta] = true;
                    }
                    if index + delta < guarded.len() {
                        guarded[index + delta] = true;
                    }
                }
            }
            let mut ink = guarded[0];
            let mut start = 0_usize;
            for index in 1..=guarded.len() {
                let next = index < guarded.len() && guarded[index];
                if index == guarded.len() || next != ink {
                    runs.push(((index - start) as f32, ink));
                    start = index;
                    ink = next;
                }
            }
        }
        let covered: f32 = runs.iter().map(|(run, _)| *run).sum();
        if covered <= 0.0 {
            push_knot(&mut olds, &mut news, x1, cursor + target);
            cursor += target;
            previous_x1 = x1;
            continue;
        }
        let norm = source / covered;
        let rigid: f32 = runs
            .iter()
            .filter(|(_, ink)| *ink)
            .map(|(run, _)| *run * norm)
            .sum();
        let gap = source - rigid;
        // Ink NEVER scales: a glyph printed at a fraction of its
        // engraved width reads as a squished, misformed measure beside
        // its 1:1 neighbours (the old uniform fallback printed dense
        // measures' noteheads 22px wide next to 28px ones — a visible
        // size step the user reports as inconsistency). Whitespace
        // does the whole layout: gaps stretch (capped) toward the
        // cell, and when the ink alone outruns the cell they close to
        // zero and the measure advances past its wanted width by the
        // excess — the cell ideal bends before a glyph does.
        let gap_scale = if gap > 0.5 {
            ((target - rigid) / gap).clamp(0.0, WARP_MAX_GAP_STRETCH)
        } else {
            1.0
        };
        let mut old_at = x0;
        let mut new_at = cursor;
        // Never collapse whitespace between ink runs to touching or
        // cramped: dense measures whose rigid ink outruns the target
        // cell set gap_scale to 0, which used to print barlines into
        // the first notehead and notes against each other (the 548 s
        // "measure lines cut off notes" report). Every whitespace run
        // keeps at least 0.45 staff spaces (scaled to the source run so
        // a one-pixel crack cannot balloon), so the measure widens
        // instead of colliding.
        let min_gap = (space * WARP_MIN_GAP_SPACES).max(WARP_MIN_GAP_FLOOR_PX);
        for (run, ink) in &runs {
            let run = *run * norm;
            let new = if *ink {
                run
            } else {
                let floor = min_gap.min(run * WARP_MAX_GAP_STRETCH);
                (run * gap_scale).max(floor)
            };
            old_at += run;
            new_at += new;
            push_knot(&mut olds, &mut news, old_at, new_at);
        }
        // The width the runs actually produced: with the gap cap in
        // force this can fall short of the wanted cell, and with the
        // ink at 1:1 it can exceed it — honor the actual either way
        // rather than clipping the advance (a clipped advance would
        // start the next measure inside this one's ink) or forcing the
        // remainder through the box-edge pin, which would smear the
        // last run instead.
        let target = new_at - cursor;
        // Pin the box edge exactly even when the last run's rounded
        // width left a fraction.
        if (old_at - x1).abs() < 0.05 {
            if let Some(last_new) = news.last_mut() {
                *last_new = cursor + target;
            }
        } else {
            push_knot(&mut olds, &mut news, x1, cursor + target);
        }
        if let Ok(dir) = std::env::var("SCORELINE_STRIP_DEBUG_DIR") {
            use std::io::Write;
            // Best-effort: a missing debug directory must never kill a
            // build that took twelve minutes.
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(std::path::Path::new(&dir).join("boxes.txt"))
            {
                let _ = writeln!(
                    file,
                    "measure {} x {:.2}..{:.2} source {source:.2} wanted {wanted:.2} target {target:.2} \
                     rigid {rigid:.2} gap {gap:.2} gap_scale {gap_scale:.2} covered {covered:.2} cursor {cursor:.2}",
                    box_.measure, box_.x0, box_.x1,
                );
            }
        }
        cursor += target;
        previous_x1 = x1;
    }
    // Optional diagnostics: dump the warp's knot table — each segment's
    // old→new interval and its stretch ratio (SCORELINE_STRIP_DEBUG_DIR).
    if let Ok(dir) = std::env::var("SCORELINE_STRIP_DEBUG_DIR") {
        use std::io::Write;
        let path = std::path::Path::new(&dir).join("xmap.txt");
        if let Ok(mut file) = std::fs::File::create(&path) {
            for pair in olds.windows(2).zip(news.windows(2)) {
                let (old_span, new_span) = (pair.0[1] - pair.0[0], pair.1[1] - pair.1[0]);
                let ratio = if old_span > 0.01 {
                    new_span / old_span
                } else {
                    f32::INFINITY
                };
                let _ = writeln!(
                    file,
                    "old {:.2} -> {:.2}   new {:.2} -> {:.2}   ratio {ratio:.3}",
                    pair.0[0], pair.0[1], pair.1[0], pair.1[1]
                );
            }
        }
    }
    let map = XMap { olds, news };

    // Resample the canvas columns through the inverse map: each new
    // column lerps the two old columns it covers. Vertical untouched,
    // ratios bounded near 1 — linear interpolation is enough.
    let old_w = canvas.width();
    let old_h = canvas.height();
    let new_w = (map.map(old_w as f32).round() as u32).max(1);
    let mut out = RgbaImage::from_pixel(new_w, old_h, Rgba([255, 255, 255, 255]));
    {
        let src = canvas.as_raw();
        let dst = out.as_mut();
        let last_col = (old_w - 1) as i64;
        for row in 0..old_h {
            let row_base = (row * old_w) as usize * 4;
            let out_base = (row * new_w) as usize * 4;
            for nx in 0..new_w {
                let x = map.inverse(nx as f32 + 0.5);
                let c0 = x.floor().clamp(0.0, last_col as f32) as usize;
                let c1 = (c0 + 1).min(old_w as usize - 1);
                let frac = (x - c0 as f32).clamp(0.0, 1.0);
                let s0 = row_base + c0 * 4;
                let s1 = row_base + c1 * 4;
                let d = out_base + (nx as usize) * 4;
                for ch in 0..4 {
                    dst[d + ch] = (src[s0 + ch] as f32
                        + (src[s1 + ch] as f32 - src[s0 + ch] as f32) * frac)
                        .round() as u8;
                }
            }
        }
    }
    *canvas = out;

    // Remap the geometry. Exact-pixel lists keep their row-major sort:
    // y never moves and the monotone map preserves within-row order.
    let remap_pixels = |pixels: &mut Vec<(i32, i32)>, map: &XMap, width: u32| {
        let limit = width as i32 - 1;
        for (x, _) in pixels.iter_mut() {
            *x = map.map(*x as f32).round().clamp(0.0, limit as f32) as i32;
        }
    };
    for box_ in measures.iter_mut() {
        box_.x0 = map.map(box_.x0);
        box_.x1 = map.map(box_.x1);
    }
    for run in measure_runs.iter_mut() {
        run.x0 = map.map(run.x0);
        run.x1 = map.map(run.x1);
    }
    for spot in notes.iter_mut().flatten() {
        spot.x = map.map(spot.x);
        // Glyph ink keeps its exact width, so the notehead — and the
        // recolor box riding it — does not stretch or squeeze.
        remap_pixels(&mut spot.pixels, &map, new_w);
    }
    for head in heads.iter_mut() {
        head.cx = map.map(head.cx);
        remap_pixels(&mut head.pixels, &map, new_w);
    }
    for object in objects.iter_mut() {
        object.x0 = map.map(object.x0 as f32).round() as i32;
        object.x1 = map.map(object.x1 as f32).round() as i32;
        remap_pixels(&mut object.pixels, &map, new_w);
    }
    for boxes in meter_boxes.iter_mut() {
        for (x0, _, x1, _) in boxes.iter_mut() {
            *x0 = map.map(*x0);
            *x1 = map.map(*x1);
        }
    }

    new_w
}

/// Post-warp rescue for predictions the earlier ink-minting passes
/// passed by. Passes 6 and 7 gathered — and failed — at the *pre-warp*
/// beat-fraction column; Pass 8 then re-interpolated the canvas, so a
/// leftover Prediction's head can sit a fraction of a space left or
/// right of where its spot landed (the shape gate in the pre-warp
/// gather can even pass the very head at the warped position, as the
/// medley's p30 did — the build simply never re-ran the gather after
/// the warp). Sweep a small grid around the warped spot with the force
/// gather; accept the fullest cell whose ink has a notehead's shape
/// and whose pixels no other note already owns. Minting
/// [`NoteSpotOrigin::ProvenInk`]: nobody vouched for it, but the head
/// is there and the shape gate proved it.
fn rescue_dark_predictions(
    canvas: &RgbaImage,
    notes: &mut [Option<NoteSpot>],
    predictions: &[Option<(f32, f32, f32)>],
    score: &TranscribedScore,
    meter_boxes: &[(f32, f32, f32, f32)],
) -> usize {
    // Ownership: every ink pixel an existing lit note recolors. The
    // rescue must not light a head another note already claimed — that
    // is the double-lighting defect, and at its worst the "rescue"
    // would steal a lit chord-mate's head (the exact steal-cases that
    // keep the pass local and gated).
    let mut claimed: std::collections::HashSet<(i32, i32)> = std::collections::HashSet::new();
    for spot in notes
        .iter()
        .flatten()
        .filter(|spot| !spot.pixels.is_empty())
    {
        claimed.extend(spot.pixels.iter().copied());
    }
    let steps = (RESCUE_RADIUS_SPACES / RESCUE_STEP_SPACES).round() as i32;
    let mut rescued = 0_usize;
    for index in 0..score.sheet.len() {
        if notes[index]
            .as_ref()
            .is_none_or(|spot| spot.origin != NoteSpotOrigin::Prediction)
        {
            continue;
        }
        let Some((_, _, space)) = predictions[index] else {
            continue;
        };
        let (x, y) = {
            let spot = notes[index].as_ref().expect("origin checked above");
            (spot.x, spot.y)
        };
        let mut best: Option<SnappedSpot> = None;
        let mut best_len = 0_usize;
        for dy in -steps..=steps {
            for dx in -steps..=steps {
                let gx = x + dx as f32 * space * RESCUE_STEP_SPACES;
                let gy = y + dy as f32 * space * RESCUE_STEP_SPACES;
                let mut pixels = chord_force_ink_raw(canvas, gx, gy, space);
                if pixels.is_empty() || !head_ink_shape(&pixels, space) {
                    continue;
                }
                if pixels
                    .iter()
                    .any(|&(px, py)| in_any_box(meter_boxes, px as f32, py as f32))
                {
                    continue;
                }
                if pixels.iter().any(|p| claimed.contains(p)) {
                    continue;
                }
                if pixels.len() > best_len {
                    best_len = pixels.len();
                    let half_w = space * CHORD_HALF_WIDTH_SPACES;
                    let half_h = space * CHORD_HALF_HEIGHT_SPACES;
                    pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                    best = Some(SnappedSpot {
                        x: gx,
                        y: gy,
                        half_w,
                        half_h,
                        pixels,
                    });
                }
            }
        }
        let Some(found) = best else {
            continue;
        };
        let track = score.notes.get(index).map_or(0, |note| note.track);
        notes[index] = Some(NoteSpot {
            x: found.x,
            y: found.y,
            half_w: found.half_w,
            half_h: found.half_h,
            pixels: found.pixels,
            origin: NoteSpotOrigin::ProvenInk,
            track,
        });
        claimed.extend(
            notes[index]
                .as_ref()
                .expect("just written")
                .pixels
                .iter()
                .copied(),
        );
        rescued += 1;
    }
    rescued
}

/// Resolves one note's strip pixels: its measure's run gives x (beat
/// fraction across the run — merged measures span several boxes), the
/// band of the box its x falls in gives y (a long measure's run can
/// straddle a system break, so the run's own system is only a
/// fallback). Returns `(x, y, scaled staff space, band)` or `None`
/// when the measure got no run (page without reconciliation).
/// Builds a matched head's spot: the light anchored to the pitch row.
///
/// The pitch row (the prediction's y) is exact — half a space is one
/// diatonic step — while a blob's centroid can sit between two fused
/// heads. Collect the ink inside a notehead's ellipse at the row so
/// the light covers the whole printed head; keep the blob's centroid
/// as the y only where the ellipse found no ink at all.
fn matched_head_spot(
    head: &Head,
    pitch_y: f32,
    space: f32,
    canvas: &RgbaImage,
    staff_rows: &[f32],
    track: u16,
) -> NoteSpot {
    let mut pixels = head_pixels_at_pitch_row(canvas, head.cx, pitch_y, space, staff_rows);
    if pixels.is_empty() {
        pixels = head.pixels.clone();
    } else {
        pixels.extend(head.pixels.iter().copied());
        pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        pixels.dedup();
    }
    let (min_x, min_y) = pixels
        .iter()
        .copied()
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
        .expect("a matched head carries pixels");
    let (max_x, max_y) = pixels
        .iter()
        .copied()
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
        .expect("a matched head carries pixels");
    let y = if pixels
        .iter()
        .any(|&(_, py)| (py as f32 - pitch_y).abs() <= space * 0.6)
    {
        pitch_y
    } else {
        head.cy
    };
    NoteSpot {
        x: head.cx,
        y,
        half_w: ((max_x - min_x + 1) as f32 * 0.5).max(space * 0.35),
        half_h: ((max_y - min_y + 1) as f32 * 0.5).max(space * 0.3),
        pixels,
        origin: NoteSpotOrigin::HeadInk,
        track,
    }
}

/// Marks a head and the original it clones as matched (the layer's
/// adoption passes read the flag).
fn flag_head_matched(head: &Head, band_heads: &mut Vec<Head>) {
    if let Some(pos) = band_heads.iter().position(|h| h == head) {
        band_heads[pos].matched = true;
    }
}

/// Score-clock instant at a printed strip x within a measure box,
/// plus a small engraving tolerance in seconds (three quarters of one
/// staff space converted through the box's own px/second scale).
fn score_time_at_x(boxes: &[MeasureBox], x: f32, space: f32) -> Option<(f64, f64)> {
    let box_ = boxes
        .iter()
        .find(|box_| x >= box_.x0 && x < box_.x1)
        .or_else(|| boxes.iter().rev().find(|box_| x >= box_.x0 && x <= box_.x1))?;
    let width = (box_.x1 - box_.x0).max(1e-3);
    let frac = f64::from(((x - box_.x0) / width).clamp(0.0, 1.0));
    let t = box_.score_start + frac * (box_.score_end - box_.score_start);
    let seconds_per_px = ((box_.score_end - box_.score_start) / f64::from(width)).abs();
    let slack = (f64::from(space * 0.75) * seconds_per_px).max(0.015);
    Some((t, slack))
}

/// Does printed ink bridge the gap between two same-pitch heads — the
/// tie-curve test recovery and strip matching share? Each column
/// between the heads' facing edges (with an end margin) must carry
/// ink near the heads' row, ignoring staff lines. Stem flags curve
/// toward the next head but only cover the left part of the gap, not
/// every column across it.
pub(crate) fn tie_bridge_between(
    from_pixels: &[(i32, i32)],
    from_y: f32,
    to_pixels: &[(i32, i32)],
    to_y: f32,
    space: f32,
    rows: &[f32],
    width: i64,
    height: i64,
    is_dark: impl Fn(i64, i64) -> bool,
) -> bool {
    if from_pixels.is_empty() || to_pixels.is_empty() {
        return false;
    }
    let Some(from_max_x) = from_pixels.iter().map(|p| p.0).max() else {
        return false;
    };
    let Some(to_min_x) = to_pixels.iter().map(|p| p.0).min() else {
        return false;
    };
    let gap_len = to_min_x - from_max_x - 1;
    if gap_len < 4 {
        return false;
    }
    let margin = (((gap_len as f32) * 0.15).ceil() as i32)
        .max(2)
        .min(gap_len / 3);
    let x0 = from_max_x + 1 + margin;
    let x1 = to_min_x - 1 - margin;
    if x1 < x0 {
        return false;
    }
    let center = (from_y + to_y) * 0.5;
    // Ties hug their noteheads (measured ~0.8–1.5 spaces out, on the
    // side opposite the stems). Reaching 4 spaces also swept in beamed
    // groups' beams below/above the staff, making every beamed pair
    // look tied and stealing the second note's head.
    let reach = space * 1.7;
    let y0 = ((center - reach).floor() as i64).max(0);
    let y1 = ((center + reach).ceil() as i64).min(height - 1);
    if y1 < y0 {
        return false;
    }
    let on_staff_line = |y: i64| rows.iter().any(|&row| (y as f32 - row).abs() <= 2.5);
    let mut columns = 0_i32;
    let mut covered = 0_i32;
    for x in x0..=x1 {
        if x < 0 || i64::from(x) >= width {
            continue;
        }
        columns += 1;
        if (y0..=y1).any(|y| !on_staff_line(y) && is_dark(i64::from(x), y)) {
            covered += 1;
        }
    }
    columns > 0 && covered * 100 >= columns * 85
}

fn place_note(
    meta: &SheetNoteMeta,
    runs: &[MeasureRun],
    boxes: &[MeasureBox],
    staff_rows: &[Vec<f32>],
    page_systems: &[Vec<System>],
    first_occurrence: &[std::collections::BTreeMap<u32, u32>],
) -> Option<(f32, f32, f32, usize)> {
    let page = meta.page as usize;
    // The note's written page-local measure, addressed through its
    // first played occurrence — every occurrence prints the same ink.
    let id = first_occurrence
        .get(page)
        .and_then(|map| map.get(&meta.measure))
        .copied()?;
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
    let measure_boxes = match boxes.binary_search_by(|box_| box_.measure.cmp(&id)).ok() {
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
    let measure_boxes = match measure_boxes.iter().position(|box_| box_.measure != id) {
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

/// Grows a matched head's light to the printed head at the PITCH row.
///
/// The pitch row (the prediction's y) is exact — half a space is one
/// diatonic step. A blob split from fused ink (thirds share a column
/// and touch at the waist; the split's centroids land between the two
/// heads) under-covers its head: a light drawn from the blob alone
/// lit the 38.24s chord's top note only from the waist down. Collect
/// the ink inside a notehead's ellipse centred on the pitch row so
/// the light covers the whole printed head, wherever the split put
/// the centroid.
///
/// Two exclusions keep the collected set a *head*: staff-line rows
/// (±1, the split's own band — the light recolors ink-mask pixels,
/// and lines live in the line mask) and rows whose ink runs past
/// 2.5 spaces through the head (a beam or ledger neighbour crossing
/// the ellipse would fill a hollow head's interior and flip its
/// duration read).
fn head_pixels_at_pitch_row(
    canvas: &RgbaImage,
    cx: f32,
    pitch_y: f32,
    space: f32,
    staff_rows: &[f32],
) -> Vec<(i32, i32)> {
    let width = canvas.width() as i64;
    let height = canvas.height() as i64;
    let rx = (space * 0.65 + 1.0).ceil() as i64;
    let ry = (space * 0.6 + 1.0).ceil() as i64;
    let cx_i = cx.round() as i64;
    let cy_i = pitch_y.round() as i64;
    let on_line_row = |y: i64| staff_rows.iter().any(|&row| (row as i64 - y).abs() <= 1);
    // The dark run through row y around cx, capped at 4 spaces each
    // way — a beam's run outruns the cap, a head's doesn't.
    let run_width = |y: i64| -> i64 {
        if y < 0 || y >= height || cx_i < 0 || cx_i >= width {
            return 0;
        }
        let dark = |x: i64| -> bool {
            let p = canvas.get_pixel(x as u32, y as u32);
            (u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])) / 3 < WARP_INK_AVERAGE
        };
        if !dark(cx_i) {
            return 0;
        }
        let cap = (space * 4.0) as i64;
        let mut left = 0_i64;
        while left < cap && cx_i - left - 1 >= 0 && dark(cx_i - left - 1) {
            left += 1;
        }
        let mut right = 0_i64;
        while right < cap && cx_i + right + 1 < width && dark(cx_i + right + 1) {
            right += 1;
        }
        left + right + 1
    };
    let mut pixels = Vec::new();
    for y in (cy_i - ry)..=(cy_i + ry) {
        if y < 0 || y >= height || on_line_row(y) {
            continue;
        }
        if run_width(y) as f32 > space * 2.5 {
            continue;
        }
        for x in (cx_i - rx)..=(cx_i + rx) {
            if x < 0 || x >= width {
                continue;
            }
            let dx = (x - cx_i) as f32 / rx as f32;
            let dy = (y - cy_i) as f32 / ry as f32;
            if dx * dx + dy * dy > 1.0 {
                continue;
            }
            let p = canvas.get_pixel(x as u32, y as u32);
            let average = (u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])) / 3;
            if average < WARP_INK_AVERAGE {
                pixels.push((x as i32, y as i32));
            }
        }
    }
    pixels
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

/// One ink-minting spot standing in for ownership: its centre, its
/// recolor box, and the set of pixels it paints — what consumed-head
/// tagging compares against unclaimed heads. A spot that carries a
/// head's centre inside its ellipse and its whole pixel set has taken
/// that head's ink; the head is a note's, not an orphan's.
type ConsumedInk = (f32, f32, f32, f32, std::collections::HashSet<(i32, i32)>);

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
            let half_w =
                (((max_x - min_x + 1) as f32 * 0.5).max(space * 0.35)).clamp(0.0, space * 1.1);
            let half_h =
                (((max_y - min_y + 1) as f32 * 0.5).max(space * 0.3)).clamp(0.0, space * 0.95);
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
///
/// The gather runs over a window padded past the ellipse, and long
/// runs of ink — staff lines, stems, beams — are erased from it
/// first. A solid head prints as an ink blob and survives untouched;
/// a hollow head prints as a thin ring that staff lines pass straight
/// through, so without the erasure the line's long run widens the
/// ring's box and fails the very shape gate that keeps beams dark. A
/// head printed directly on a line therefore needs the line gone
/// before its walls can read as a ring.
/// Completes a chord member whose own head prints *beside* its mate —
/// a horizontal second. Two heads a second apart touch, so the force
/// gather at the mate's column either straddles both and fails the
/// width gate, or the member's head sits farther out than the gather's
/// reach and nothing is caught. Probe half-head and full-head offsets
/// to either side of the column at the member's predicted row: a
/// gather that passes the same shape gate there is the member's own
/// head. Probes whose ink still sits on the mate are refused — the
/// mate is already lit, and re-lighting it changes nothing.
/// True when another ink-backed member of this chord sits on the same
/// printed head as `index` (centres within a fraction of a staff space).
fn note_duplicates_member(
    notes: &[Option<NoteSpot>],
    members: &[usize],
    index: usize,
    x: f32,
    y: f32,
    space: f32,
) -> bool {
    members.iter().any(|&other| {
        if other == index {
            return false;
        }
        let Some(other_spot) = notes[other].as_ref() else {
            return false;
        };
        matches!(
            other_spot.origin,
            NoteSpotOrigin::HeadInk | NoteSpotOrigin::SnappedInk
        ) && (other_spot.x - x).abs() <= space * 0.2
            && (other_spot.y - y).abs() <= space * 0.2
    })
}

fn probe_second_head(
    forced: SnappedSpot,
    mate_x: f32,
    mate_y: f32,
    py: f32,
    space: f32,
    canvas: &RgbaImage,
) -> SnappedSpot {
    // A gather already sitting at the member's predicted row is its
    // own head; the recentred centre makes that test honest.
    let at_members_row = !forced.pixels.is_empty()
        && (forced.y - py).abs() <= space * 0.55
        && (forced.y - py).abs() < (forced.y - mate_y).abs();
    if at_members_row {
        return forced;
    }
    let mut best: Option<SnappedSpot> = None;
    let mut best_distance = space * 0.5;
    for &offset in &[space * 1.3, -(space * 1.3), space * 0.65, -(space * 0.65)] {
        let probe = chord_force_ink(canvas, mate_x + offset, py, space);
        if probe.pixels.is_empty() {
            continue;
        }
        let distance = ((probe.x - mate_x).powi(2) + (probe.y - mate_y).powi(2)).sqrt();
        if distance > best_distance {
            best_distance = distance;
            best = Some(probe);
        }
    }
    best.unwrap_or(forced)
}

fn chord_force_ink(canvas: &RgbaImage, x: f32, y: f32, space: f32) -> SnappedSpot {
    let half_w = space * CHORD_HALF_WIDTH_SPACES;
    let half_h = space * CHORD_HALF_HEIGHT_SPACES;
    let pixels = chord_force_ink_raw(canvas, x, y, space);
    // The gather's ellipse can straddle a fused stack (two heads
    // a second apart print touching): the blob then spans both
    // heads, reads taller than wide, and the aspect gate below
    // would refuse it — the member stays dark. Split a two-hump
    // span and keep the half nearest the predicted row: that is
    // this note's own head.
    let pixels = match split_two_humps(&pixels, space) {
        Some((top, bottom)) => {
            let centroid_y = |pixels: &[(i32, i32)]| -> f32 {
                let (sum, count) = pixels
                    .iter()
                    .fold((0.0f64, 0u64), |(s, n), &(_, y)| (s + y as f64, n + 1));
                (sum / count as f64) as f32
            };
            let top_y = centroid_y(&top);
            let bottom_y = centroid_y(&bottom);
            if (top_y - y).abs() <= (bottom_y - y).abs() {
                top
            } else {
                bottom
            }
        }
        None => pixels,
    };
    if !head_ink_shape(&pixels, space) {
        return SnappedSpot {
            x,
            y,
            half_w,
            half_h,
            pixels: Vec::new(),
        };
    }
    // The spot's centre is where the ink actually sits, not where the
    // gather was asked to look: a second-interval member gathered at
    // its mate's column owns ink half a head to the side, and a centre
    // still on the mate makes the two members' highlights coincide —
    // the second head then reads as lit-by-its-mate while staying dark.
    let (sum_x, sum_y, count) = pixels
        .iter()
        .fold((0.0f64, 0.0f64, 0u64), |(sx, sy, n), &(px, py)| {
            (sx + px as f64, sy + py as f64, n + 1)
        });
    SnappedSpot {
        x: (sum_x / count as f64) as f32,
        y: (sum_y / count as f64) as f32,
        half_w,
        half_h,
        pixels,
    }
}

/// The force step's ink gather without the shape gate: the canvas ink
/// inside a head-scale ellipse at `(x, y)` after long ink runs are
/// erased. [`chord_force_ink`] wraps this with [`head_ink_shape`]; the
/// gather probe (and unit tests) use the raw set to see *why* a gate
/// verdict went one way.
fn chord_force_ink_raw(canvas: &RgbaImage, x: f32, y: f32, space: f32) -> Vec<(i32, i32)> {
    let half_w = space * CHORD_HALF_WIDTH_SPACES;
    let half_h = space * CHORD_HALF_HEIGHT_SPACES;
    let width = i64::from(canvas.width());
    let height = i64::from(canvas.height());
    let pad = space * CHORD_FORCE_ERASE_PAD_SPACES;
    let wx0 = ((x - half_w - pad).floor() as i64).clamp(0, width);
    let wx1 = ((x + half_w + pad).ceil() as i64).clamp(0, width);
    let wy0 = ((y - half_h - pad).floor() as i64).clamp(0, height);
    let wy1 = ((y + half_h + pad).ceil() as i64).clamp(0, height);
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
        let ww = (wx1 - wx0) as usize;
        let hh = (wy1 - wy0) as usize;
        let mut grounds = Vec::with_capacity(strict.len());
        for (&ink, &gray) in strict.iter().zip(&weak) {
            grounds.push(ink || gray);
        }
        ink::erase_line_runs(&mut grounds, ww, hh, space);
        let centre_x = x - wx0 as f32;
        let centre_y = y - wy0 as f32;
        for ly in 0..wy1 - wy0 {
            for lx in 0..wx1 - wx0 {
                let dx = (lx as f32 + 0.5 - centre_x) / half_w;
                let dy = (ly as f32 + 0.5 - centre_y) / half_h;
                let index = ly as usize * ww + lx as usize;
                if dx * dx + dy * dy <= 1.0 && grounds[index] {
                    pixels.push(((wx0 + lx) as i32, (wy0 + ly) as i32));
                }
            }
        }
    }
    pixels
}

/// Shape gate for forced recolor ink: does the gathered ink have a
/// notehead's proportions? A head is a ~1.3 × 1.0 staff-space slanted
/// blob (filled) or the thin ring walls of an open note, and both are
/// lit; a beam is a thin diagonal, a stem a narrow column, a ledger
/// line a long low bar, an accidental a narrow stroke — each fails at
/// least one bound, and lighting any of them is the "coloring things
/// that are not notes" defect. Chord completion vouches for a
/// position, not for whatever ink happens to sit there.
fn head_ink_shape(pixels: &[(i32, i32)], space: f32) -> bool {
    head_ink_shape_stats(pixels, space).passed
}

/// The per-bound numbers [`head_ink_shape`] decides on, exposed so the
/// strip's gather probe (and tests) can see which bound rejected a
/// spot's ink and by how much.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeadShape {
    /// Bounding-box width, in staff spaces.
    pub width_sp: f32,
    /// Bounding-box height, in staff spaces.
    pub height_sp: f32,
    /// Ink bulk within the bounding box.
    pub fill: f32,
    /// Ink bulk within the box's inner quarter-by-quarter centre.
    pub centre_fill: f32,
    /// Whether the three accept branches admit this ink.
    pub passed: bool,
}

fn head_ink_shape_stats(pixels: &[(i32, i32)], space: f32) -> HeadShape {
    if pixels.is_empty() {
        return HeadShape {
            width_sp: 0.0,
            height_sp: 0.0,
            fill: 0.0,
            centre_fill: 0.0,
            passed: false,
        };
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
    if width < 0.55 || width > 1.9 || height < 0.45 || height > 1.5 {
        return HeadShape {
            width_sp: width,
            height_sp: height,
            fill: 0.0,
            centre_fill: 0.0,
            passed: false,
        };
    }
    // Every printed notehead is wider than it is tall. A letter or a
    // dynamic (the medley's final "F", which a rescue once painted as
    // a bass note) is square or taller; requiring the head's width to
    // at least match its height keeps text out of the recolor even
    // when a stray staff/ledger line pads its box sideways.
    if width < height * 0.95 {
        return HeadShape {
            width_sp: width,
            height_sp: height,
            fill: 0.0,
            centre_fill: 0.0,
            passed: false,
        };
    }
    // Ink bulk within the bounding box: heads are solid blobs, thin
    // strokes (beams, lines, stems) fill little of theirs — but a
    // hollow ring fills only its walls, so bulk alone cannot separate
    // a head from the ink that merely fences an empty middle.
    let fill = pixels.len() as f32 / ((max_x - min_x + 1) as f32 * (max_y - min_y + 1) as f32);
    if fill < 0.22 || fill > 0.95 {
        return HeadShape {
            width_sp: width,
            height_sp: height,
            fill,
            centre_fill: 0.0,
            passed: false,
        };
    }
    // Where does the ink sit? A filled head carries most of it across
    // the box's middle; a ring carries almost none there, its walls
    // hugging the perimeter. That split is what tells a real head from
    // sparse strokes that happen to fit a head-scale box: an
    // accidental fills its middle with strokes (neither solid nor
    // hollow), a beam's diagonal crosses it, and both stay dark. The
    // hollow branches need a near-empty centre, not merely a thin one:
    // a beam's diagonal fills a good quarter of the centre box, where
    // a ring's hollow interior stays blank to antialiasing debris.
    let box_w = max_x - min_x + 1;
    let box_h = max_y - min_y + 1;
    let cx0 = min_x + box_w / 4;
    let cx1 = max_x - box_w / 4;
    let cy0 = min_y + box_h / 4;
    let cy1 = max_y - box_h / 4;
    let centre_area = (cx1 - cx0 + 1).max(1) * (cy1 - cy0 + 1).max(1);
    let centre_ink = pixels
        .iter()
        .filter(|&&(px, py)| px >= cx0 && px <= cx1 && py >= cy0 && py <= cy1)
        .count() as f32;
    let centre_fill = centre_ink / centre_area as f32;
    // Three accept branches. A solid head: bulk across the middle.
    // A clean ring: thin walls, an empty middle. A *thick* ring —
    // walls grown fat by a stem fused into one component, or a hollow
    // head printed with a narrow crescent of an interior — carries
    // real wall ink (fill ≥ the beam/ledger floor) yet still keeps a
    // genuine hollow middle (centre_fill below the accidental/beam
    // bandwidth that the solid branch already absorbs). Thick rings
    // are exactly the heads whose counters never seal detection (a
    // ring bisected by a staff line, fused with a stem), so chord
    // completion needs this third band to light them. Whole notes in
    // Maestro are the extreme case: the glyph's fat side walls and
    // narrow tall counter (plus a fused ledger line) measured fill
    // ≈ 0.62, centre_fill ≈ 0.25, so the band reaches a little past
    // the half-note rings' bulk to keep those printed heads lightable.
    let passed = (fill >= 0.42 && centre_fill >= 0.5)
        || (fill <= 0.62 && centre_fill <= 0.2)
        || ((0.38..=0.70).contains(&fill) && (0.2..=0.45).contains(&centre_fill));
    HeadShape {
        width_sp: width,
        height_sp: height,
        fill,
        centre_fill,
        passed,
    }
}

/// Fused stacked chord heads: two heads a second apart print touching
/// (one component, one erosion core), so detection yields one
/// candidate spanning both — the matcher then rides both notes on one
/// head's ink and the lower member never lights ("one of the notes in
/// the chord failed to light"). Split a candidate that spans ~two
/// head heights with a two-hump vertical ink profile: partition at
/// the profile's valley and keep the split only when both halves pass
/// the same shape gate a real head must — that rejects head+stem and
/// head+ledger fusions, whose thin or flat halves fail the floors.
fn split_fused_heads(heads: &mut Vec<Head>, space: f32) {
    if heads.is_empty() {
        return;
    }
    let mut out: Vec<Head> = Vec::with_capacity(heads.len() + 2);
    for head in heads.drain(..) {
        match split_two_humps(&head.pixels, space) {
            Some((top, bottom)) => {
                let centroid = |pixels: &[(i32, i32)]| -> (f32, f32) {
                    let (sum_x, sum_y, count) = pixels
                        .iter()
                        .fold((0.0f64, 0.0f64, 0u64), |(sx, sy, n), &(x, y)| {
                            (sx + x as f64, sy + y as f64, n + 1)
                        });
                    ((sum_x / count as f64) as f32, (sum_y / count as f64) as f32)
                };
                let (tx, ty) = centroid(&top);
                let (bx, by) = centroid(&bottom);
                out.push(Head {
                    object_index: head.object_index,
                    pixels: top,
                    cx: tx,
                    cy: ty,
                    kind: head.kind,
                    matched: false,
                });
                out.push(Head {
                    object_index: head.object_index,
                    pixels: bottom,
                    cx: bx,
                    cy: by,
                    kind: head.kind,
                    matched: false,
                });
            }
            None => out.push(head),
        }
    }
    *heads = out;
}

/// Partitions an ink set at its two-hump vertical valley when it
/// spans ~two head heights: `Some((upper, lower))`, each half shape
/// gate-approved, or `None` when the ink is one element (no clear
/// valley, or a half fails the gate — a head fused with a stem or
/// ledger line).
fn split_two_humps(
    pixels: &[(i32, i32)],
    space: f32,
) -> Option<(Vec<(i32, i32)>, Vec<(i32, i32)>)> {
    if pixels.is_empty() {
        return None;
    }
    let (min_y, max_y) = pixels
        .iter()
        .fold((i32::MAX, i32::MIN), |(lo, hi), &(_, y)| {
            (lo.min(y), hi.max(y))
        });
    let rows = (max_y - min_y + 1) as usize;
    if (rows as f32) < space * 1.45 {
        return None;
    }
    let mut counts = vec![0usize; rows];
    for &(_, y) in pixels {
        counts[(y - min_y) as usize] += 1;
    }
    // Valley: the lightest row in the middle half of the span.
    let lo = (rows as f32 * 0.3) as usize;
    let hi = ((rows as f32 * 0.7) as usize).max(lo);
    let (valley_row, valley) = counts[lo..=hi.min(rows - 1)]
        .iter()
        .enumerate()
        .min_by_key(|(_, count)| **count)
        .map(|(index, count)| (index + lo, *count))
        .unwrap_or((0, 0));
    let peak = counts.iter().max().copied().unwrap_or(0);
    if peak == 0 || valley * 3 > peak * 2 {
        // No clear valley: one tall element, not two heads.
        return None;
    }
    let cut = min_y + valley_row as i32;
    let mut top: Vec<(i32, i32)> = Vec::new();
    let mut bottom: Vec<(i32, i32)> = Vec::new();
    for &(x, y) in pixels {
        if y < cut {
            top.push((x, y));
        } else {
            bottom.push((x, y));
        }
    }
    if top.is_empty() || bottom.is_empty() {
        return None;
    }
    // Each half of a fused pair must be a full head, not a sliver:
    // the stacked "2/4" time-signature counter splits into a head-sized
    // top and a 0.5-space bottom sliver that still squeaks past the
    // loose shape floor. Real fused chord heads are each ~1 space tall.
    let shapes_ok = [&top[..], &bottom[..]].into_iter().all(|pixels| {
        let height = pixels.iter().map(|&(_, y)| y).max().unwrap_or(0)
            - pixels.iter().map(|&(_, y)| y).min().unwrap_or(0)
            + 1;
        height as f32 >= space * 0.7 && head_ink_shape_stats(pixels, space).passed
    });
    if shapes_ok {
        Some((top, bottom))
    } else {
        None
    }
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

/// Minimum number of short dark runs (glyph strokes) per row for a
/// printed text line. Real text ("Arr. JASON TONIOLI", "8vb Left
/// Hand") breaks into one stroke per letter stem; beams and ledger
/// lines are long horizontal runs, and fingering/fermatas are only a
/// handful of marks.
const TEXT_MIN_RUNS_PER_ROW: u32 = 7;
/// Fraction of the band's width a printed text line spans. A tight
/// credit or right-aligned website URL covers a tenth of a page at
/// least; isolated notation marks cover under a few percent.
const TEXT_SPAN_FRACTION: f32 = 0.03;
/// Longest run counted as a glyph stroke, in staff spaces. Letter
/// stems are thin; beams and ledger lines run wider than this.
const TEXT_SHORT_RUN_SPACES: f32 = 1.2;
/// A text line's row group is about one staff space tall. Groups
/// thinner than this are single strokes/ledger lines; groups taller
/// than this are stems/chords connected to the staff.
const TEXT_MIN_HEIGHT_SPACES: f32 = 0.3;
const TEXT_MAX_HEIGHT_SPACES: f32 = 2.2;
/// Clear rows required between a text line and the staff, in staff
/// spaces. Notation (stems, beams, ledger lines) connects through this
/// zone; credits print with a visible gap.
const TEXT_STAFF_CLEARANCE_SPACES: f32 = 0.35;
/// How far past a detected text body's rows to grow through ascender
/// and descender ink, in staff spaces.
const TEXT_GROW_SPACES: f32 = 1.0;

/// Erases text-like row groups from a row range of a band canvas:
/// consecutive rows (gaps ≤ 2) with ≥ `min_runs` short dark runs per
/// row spanning ≥ `span_fraction` of the band's width, in rows
/// `from..to`. `anchored_at_end` marks a top margin (the staff sits at
/// `to`); otherwise it is a bottom margin (the staff sits at `from`).
/// Only connected small glyph components in the text's own x-clusters
/// are cleared, so notation sharing the rows elsewhere in the band
/// (stems, ledger notes) survives.
fn erase_text_lines(
    rows: &mut [u8],
    width: u32,
    height: u32,
    from: u32,
    to: u32,
    min_runs: u32,
    span_fraction: f32,
    space: f32,
    anchored_at_end: bool,
) {
    let height = height as usize;
    let from = (from as usize).min(height);
    let to = (to as usize).min(height).max(from);
    if from >= to {
        return;
    }
    let span = width as usize * 4;
    let width = width as usize;
    let max_short_run = ((space * TEXT_SHORT_RUN_SPACES).round() as usize).max(4);
    let min_group_rows = ((space * TEXT_MIN_HEIGHT_SPACES).ceil() as usize).max(3);
    let max_group_rows =
        ((space * TEXT_MAX_HEIGHT_SPACES).round() as usize).max(min_group_rows + 1);
    let clearance = ((space * TEXT_STAFF_CLEARANCE_SPACES).ceil() as usize).max(2);
    let grow_overshoot = ((space * TEXT_GROW_SPACES).ceil() as usize).max(1);
    let dark_runs = |rows: &[u8], row: usize| -> (u32, i32, i32) {
        let base = row * span;
        let mut short_runs = 0_u32;
        let mut in_run = false;
        let mut run_len = 0_usize;
        let mut min_col = i32::MAX;
        let mut max_col = -1_i32;
        for col in 0..width {
            let p = base + col * 4;
            let mean = (u32::from(rows[p]) + u32::from(rows[p + 1]) + u32::from(rows[p + 2])) / 3;
            if mean < 150 {
                if !in_run {
                    in_run = true;
                    run_len = 0;
                }
                run_len += 1;
                min_col = min_col.min(col as i32);
                max_col = max_col.max(col as i32);
            } else if in_run {
                if run_len <= max_short_run {
                    short_runs += 1;
                }
                in_run = false;
            }
        }
        if in_run && run_len <= max_short_run {
            short_runs += 1;
        }
        (short_runs, min_col, max_col)
    };
    // Collect consecutive text-like row groups. A gap of 2 white rows
    // splits groups (text lines are solid blocks; descender gaps never
    // reach 3 rows).
    let mut groups: Vec<(usize, usize, i32, i32)> = Vec::new();
    let mut current: Option<(usize, usize, i32, i32)> = None;
    for row in from..to {
        let (short_runs, min_col, max_col) = dark_runs(rows, row);
        let texty = short_runs >= min_runs;
        match (&mut current, texty) {
            (Some(state), true) => {
                state.1 = row;
                state.2 = state.2.min(min_col);
                state.3 = state.3.max(max_col);
            }
            (Some(state), false) => {
                if row > state.1 + 2 {
                    groups.push(current.take().expect("checked"));
                }
            }
            (None, true) => current = Some((row, row, min_col, max_col)),
            (None, false) => {}
        }
    }
    if let Some(state) = current {
        groups.push(state);
    }
    for (start, end, min_col, max_col) in groups {
        let group_rows = end - start + 1;
        if min_col < 0 || ((max_col - min_col) as f32) < span_fraction * width as f32 {
            continue;
        }
        if group_rows < min_group_rows || group_rows > max_group_rows {
            continue;
        }
        // A text line separated from the staff; notation connects
        // through the clearance zone to the staff/beam.
        let clear_of_staff = if anchored_at_end {
            end + 1 + clearance <= to
        } else {
            start >= from + clearance
        };
        if !clear_of_staff {
            continue;
        }
        // Tight x-clusters of ink in the text body rows; a stray
        // stem/ledger in the same rows far across the band must not
        // widen the erase region.
        let mut col_ink = vec![false; width];
        for row in start..=end.min(height - 1) {
            let base = row * span;
            for col in 0..width {
                let p = base + col * 4;
                let mean =
                    (u32::from(rows[p]) + u32::from(rows[p + 1]) + u32::from(rows[p + 2])) / 3;
                if mean < 150 {
                    col_ink[col] = true;
                }
            }
        }
        let gap_merge = ((space * 3.0).ceil() as usize).max(4);
        let min_cluster_width = ((space * 1.5).ceil() as usize).max(4);
        let mut clusters: Vec<(usize, usize)> = Vec::new();
        let mut col = 0_usize;
        while col < width {
            while col < width && !col_ink[col] {
                col += 1;
            }
            if col >= width {
                break;
            }
            let c0 = col;
            let mut c1 = col;
            while col < width {
                if col_ink[col] {
                    c1 = col;
                    col += 1;
                } else {
                    while col < width && !col_ink[col] {
                        col += 1;
                    }
                    if col >= width || col - c1 > gap_merge {
                        break;
                    }
                }
            }
            if c1 + 1 - c0 >= min_cluster_width {
                clusters.push((c0, c1));
            }
        }
        if clusters.is_empty() {
            continue;
        }
        let win_top = start.saturating_sub(grow_overshoot).max(from);
        let win_bot = (end + 1 + grow_overshoot).min(to).min(height);
        if win_top >= win_bot {
            continue;
        }
        let cluster_pad = ((space * 0.4).ceil() as usize).max(2);
        let max_glyph_height = ((space * 2.2).round() as usize).max(4);
        let max_glyph_width = ((space * 3.0).round() as usize).max(4);
        struct ClusterScan {
            sx0: usize,
            sw: usize,
            sh: usize,
            comps: Vec<(bool, Vec<usize>)>,
            label: Vec<i32>,
        }
        let mut scans: Vec<ClusterScan> = Vec::new();
        let mut total_components = 0_usize;
        let mut accepted_components = 0_usize;
        for (c0, c1) in clusters {
            let sx0 = c0.saturating_sub(cluster_pad);
            let sx1 = (c1 + cluster_pad).min(width - 1);
            let sw = sx1 - sx0 + 1;
            let sh = win_bot - win_top;
            let mut mask = vec![false; sw * sh];
            for (i, row) in (win_top..win_bot).enumerate() {
                let base = row * span;
                for j in 0..sw {
                    let col = sx0 + j;
                    let p = base + col * 4;
                    let mean =
                        (u32::from(rows[p]) + u32::from(rows[p + 1]) + u32::from(rows[p + 2])) / 3;
                    if mean < 200 {
                        mask[i * sw + j] = true;
                    }
                }
            }
            // Label connected glyph components inside this cluster's
            // window. Letters are small components that meet the body
            // rows; stems/staff-connecting strokes are tall/wide
            // components and stay untouched even when they run through
            // the text's rows (a low note's stem beside "8vb Left
            // Hand" shares nearly every row).
            let mut label = vec![0_i32; sw * sh];
            let mut comps: Vec<(bool, Vec<usize>)> = Vec::new();
            let mut stack: Vec<usize> = Vec::new();
            for idx in 0..sw * sh {
                if !mask[idx] || label[idx] != 0 {
                    continue;
                }
                let mut pixels: Vec<usize> = Vec::new();
                stack.push(idx);
                label[idx] = -2;
                let mut minr = usize::MAX;
                let mut maxr = 0_usize;
                let mut minc = usize::MAX;
                let mut maxc = 0_usize;
                while let Some(cur) = stack.pop() {
                    pixels.push(cur);
                    let r = cur / sw;
                    let c = cur % sw;
                    minr = minr.min(r);
                    maxr = maxr.max(r);
                    minc = minc.min(c);
                    maxc = maxc.max(c);
                    for dr in -1_i32..=1 {
                        for dc in -1_i32..=1 {
                            if dr == 0 && dc == 0 {
                                continue;
                            }
                            let nr = r as i32 + dr;
                            let nc = c as i32 + dc;
                            if nr < 0 || nc < 0 || nr >= sh as i32 || nc >= sw as i32 {
                                continue;
                            }
                            let ni = nr as usize * sw + nc as usize;
                            if mask[ni] && label[ni] == 0 {
                                label[ni] = -2;
                                stack.push(ni);
                            }
                        }
                    }
                }
                let abs_top = win_top + minr;
                let abs_bottom = win_top + maxr;
                let height_px = maxr - minr + 1;
                let width_px = maxc - minc + 1;
                let meets_body = abs_top <= end && abs_bottom >= start;
                let accepted =
                    meets_body && height_px <= max_glyph_height && width_px <= max_glyph_width;
                let id = comps.len() as i32 + 1;
                for &p in &pixels {
                    label[p] = id;
                }
                comps.push((accepted, pixels));
            }
            total_components += comps.len();
            accepted_components += comps.iter().filter(|(accepted, _)| *accepted).count();
            scans.push(ClusterScan {
                sx0,
                sw,
                sh,
                comps,
                label,
            });
        }
        // Real text is a run of small glyph components; notation that
        // happens to cross the same rows is mostly tall stems/beams
        // (rejected components), so require the group to look like text.
        if accepted_components < 3 || accepted_components * 2 < total_components {
            continue;
        }
        for scan in &scans {
            let ClusterScan {
                sx0,
                sw,
                sh,
                comps,
                label,
            } = scan;
            for (accepted, pixels) in comps {
                if !accepted {
                    continue;
                }
                for &p in pixels {
                    let r = p / sw;
                    let c = p % sw;
                    for dr in -1_i32..=1 {
                        for dc in -1_i32..=1 {
                            let nr = r as i32 + dr;
                            let nc = c as i32 + dc;
                            if nr < 0 || nc < 0 || nr >= *sh as i32 || nc >= *sw as i32 {
                                continue;
                            }
                            let ni = nr as usize * *sw + nc as usize;
                            let li = label[ni];
                            if li > 0 && !comps[(li - 1) as usize].0 {
                                continue;
                            }
                            let row = win_top + ni / *sw;
                            let col = *sx0 + ni % *sw;
                            let base = row * span;
                            let q = base + col * 4;
                            rows[q..q + 4].fill(255);
                        }
                    }
                }
            }
        }
    }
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
    use scoreline_pdf_input::pdf::PageGlyph;
    use scoreline_pdf_input::PageTranscription;

    /// The same detection-friendly page layer.rs's fixture uses: five
    /// staff lines, three barlines, nothing else.
    fn staff_page() -> PageImage {
        // 150 rows: tall enough that the staff-anchored crop (the
        // 40-row staff span ± 55 rows of notation margin at this
        // fixture's 10 px space) fits at scale 1.0 — page coordinates
        // then equal strip coordinates, and assertions can quote them
        // directly. Only rows 0..150 of the page are crop candidates:
        // the extra white rows below are never copied into the band.
        let width = 300_usize;
        let height = 150_usize;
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
            orphan_tie_stop: false,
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
            glyphs: Vec::new(),
            title: None,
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
    /// Builds with the uniform-measure warp off. The geometry
    /// expectations here read pre-warp strip semantics — detection,
    /// stitching, matching — and the warp has its own tests below.
    fn build_fixed(score: &TranscribedScore) -> SheetStrip {
        build_strip_with(
            score,
            1,
            &StripOptions {
                uniform_measures: false,
            },
        )
        .expect("fixture builds")
    }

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
        let mut canvas = RgbaImage::from_raw(image.width, image.height, image.rgba.clone())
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

    /// A score page carrying notehead blobs: the transcriber's page
    /// image plus its per-page measure table (two measures, the
    /// fixture's score timeline; only the global table merges pages).
    fn blob_page(blobs: &[(f32, f32)]) -> PageTranscription {
        PageTranscription {
            glyphs: Vec::new(),
            title: None,
            image: Some(staff_page_with_heads(blobs)),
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
            orphan_tie_stop: false,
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
        let strip = build_fixed(&score);

        let low = &strip.notes[0];
        let high = &strip.notes[1];
        assert_eq!(
            low.as_ref().map(|s| s.origin),
            Some(NoteSpotOrigin::HeadInk)
        );
        assert_eq!(
            high.as_ref().map(|s| s.origin),
            Some(NoteSpotOrigin::HeadInk)
        );
        let (low_y, high_y) = match (low.as_ref(), high.as_ref()) {
            (Some(a), Some(b)) => (a.y, b.y),
            _ => panic!("both notes placed"),
        };
        assert!((low_y - 50.0).abs() < 2.0, "E4 on the bottom line: {low_y}");
        assert!(
            (high_y - 35.0).abs() < 2.0,
            "A4 a step and a half up: {high_y}"
        );
        assert!(!low.as_ref().unwrap().pixels.is_empty());
        assert!(!high.as_ref().unwrap().pixels.is_empty());
        assert_eq!(strip.heads_matched, 2);
    }

    #[test]
    fn side_by_side_second_heads_pair_with_their_own_beats() {
        // Two beats, each a printed second (noteheads offset ~1.2
        // spaces sideways). The head sorter groups one printed column
        // by pitch row, so beat 2's upper head cannot steal beat 1's
        // identical pitch-row head: every note keeps its own distinct
        // head, no orphan is left for ghost adoption, and no head is
        // claimed twice.
        // Second measure (past the system-start clef zone); pitch rows
        // sit in the staff spaces (rows 45 and 35; a blob centred on a
        // staff line would be eaten by line erasure).
        let blobs = [(170.0, 45.0), (182.0, 35.0), (205.0, 45.0), (217.0, 35.0)];
        let metas = vec![
            meta(1, 0.0, 4.0, 1),
            meta(1, 0.0, 4.0, 3),
            meta(1, 1.0, 4.0, 1),
            meta(1, 1.0, 4.0, 3),
        ];
        let score = head_score(&blobs, metas);
        let strip = build_fixed(&score);
        let mut spots: Vec<(f32, f32)> = Vec::new();
        for note in 0..4 {
            let spot = strip.notes[note].as_ref().expect("note placed on ink");
            assert_eq!(spot.origin, NoteSpotOrigin::HeadInk, "note {note}");
            assert!(!spot.pixels.is_empty(), "note {note} carries pixels");
            // strip x = page x + band margin (the fixture's 48 px).
            let expected_x = blobs[note].0 + 48.0;
            let expected_y = blobs[note].1;
            assert!(
                (spot.x - expected_x).abs() < 2.0,
                "note {note} x {} vs its own head {expected_x}",
                spot.x
            );
            assert!(
                (spot.y - expected_y).abs() < 2.0,
                "note {note} y {} vs its own head {expected_y}",
                spot.y
            );
            assert!(
                spots
                    .iter()
                    .all(|&(x, y)| (x - spot.x).abs() > 4.0 || (y - spot.y).abs() > 4.0),
                "note {note} reuses an earlier note's head"
            );
            spots.push((spot.x, spot.y));
        }
        assert_eq!(strip.heads_matched, 4);
        assert_eq!(strip.unmatched_heads, 0, "no orphan left behind");
    }

    #[test]
    fn a_tie_continuation_head_does_not_steal_the_next_columns_spot() {
        // Measure 1 prints three heads on one pitch row: a tie start
        // (x=182), its continuation stop (x=207), and the next fresh
        // attack (x=232). The OMR merged the tie into one long note
        // (the first), so the second score note's beat-fraction
        // prediction lands near the continuation stop. The printed
        // tie arc marks the stop as a continuation: it must be reserved,
        // and the fresh note must claim its own head at x=232 instead
        // of re-lighting the held head.
        let blobs = [(182.0, 35.0), (207.0, 35.0), (232.0, 35.0)];
        let mut image = staff_page_with_heads(&blobs);
        let mut canvas = RgbaImage::from_raw(image.width, image.height, image.rgba.clone())
            .expect("fixture canvas");
        // A thin tie arc across the gap, on the side opposite the stems
        // and within ~1.5 staff spaces of the heads.
        for x in 189..=200 {
            for y in 24..=25 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
        image.rgba = canvas.into_raw();
        let metas = vec![
            meta(1, 0.0, 4.0, 3),
            meta(1, 1.0, 4.0, 3),
        ];
        let mut score = head_score(&blobs, metas);
        score.pages[0].image = Some(image);
        score.notes[0].end_time = 6.0; // the merged tie spans the stop head
        let strip = build_fixed(&score);

        let held = strip.notes[0].as_ref().expect("tie start placed");
        let fresh = strip.notes[1].as_ref().expect("next attack placed");
        assert_eq!(held.origin, NoteSpotOrigin::HeadInk);
        assert_eq!(fresh.origin, NoteSpotOrigin::HeadInk);
        assert!(
            (held.x - (182.0 + 48.0)).abs() < 2.0,
            "held note on its start head: {}",
            held.x
        );
        assert!(
            (fresh.x - (232.0 + 48.0)).abs() < 2.0,
            "fresh note on its own head, not the tie stop: {} vs {}",
            fresh.x,
            232.0 + 48.0
        );
        assert!(
            strip
                .notes
                .iter()
                .flatten()
                .all(|spot| (spot.x - (207.0 + 48.0)).abs() > 4.0),
            "no note may light the tie continuation head as a fresh attack"
        );
        assert_eq!(strip.heads_matched, 2);
        assert_eq!(strip.unmatched_heads, 0);
    }

    #[test]
    fn a_beam_outside_tie_reach_is_not_a_tie_bridge() {
        let rows = [10.0_f32, 20.0, 30.0, 40.0, 50.0];
        let left: Vec<(i32, i32)> = (0..10)
            .flat_map(|x| (25..35).map(move |y| (x, y)))
            .collect();
        let right: Vec<(i32, i32)> = (40..50)
            .flat_map(|x| (25..35).map(move |y| (x, y)))
            .collect();
        // A beamed group's beam runs across the whole gap ~3 spaces out.
        let beam = |x: i64, y: i64| (20..=29).contains(&x) && (62..=66).contains(&y);
        assert!(
            !tie_bridge_between(&left, 30.0, &right, 30.0, 10.0, &rows, 100, 100, beam),
            "a beam below the staff is not a tie"
        );
        // A real tie hugs the heads on the side opposite the stems.
        let tie = |x: i64, y: i64| (15..=34).contains(&x) && (14..=15).contains(&y);
        assert!(tie_bridge_between(
            &left, 30.0, &right, 30.0, 10.0, &rows, 100, 100, tie
        ));
    }

    #[test]
    fn a_chord_head_does_not_steal_a_dropped_previous_measure_note() {
        // A printed note the OMR dropped (the stray upper-row head in
        // measure 0) shares its pitch row with the first beat of measure
        // 1. The next measure's chord prints staggered sideways (~1.2
        // spaces, like the 194.93 s beamed run), with both its own upper
        // head and the dropped note beyond the matcher's x gate. The
        // nearer own head must win, not the earlier identical-pitch one.
        let blobs = [(122.0, 35.0), (180.0, 45.0), (192.0, 35.4)];
        let score = head_score(
            &blobs,
            vec![meta(1, 0.0, 4.0, 1), meta(1, 0.0, 4.0, 3)],
        );
        let strip = build_fixed(&score);
        let lower = strip.notes[0].as_ref().expect("lower note placed");
        let upper = strip.notes[1].as_ref().expect("upper note placed");
        assert_eq!(lower.origin, NoteSpotOrigin::HeadInk);
        assert_eq!(upper.origin, NoteSpotOrigin::HeadInk);
        assert!(
            (lower.x - (blobs[1].0 + 48.0)).abs() < 2.0,
            "lower on its own head: {} vs {}",
            lower.x,
            blobs[1].0 + 48.0
        );
        assert!(
            (upper.x - (blobs[2].0 + 48.0)).abs() < 2.0,
            "upper on its own head, not the dropped previous-measure note: {} vs {}",
            upper.x,
            blobs[2].0 + 48.0
        );
        assert_eq!(strip.unmatched_heads, 1, "the dropped head stays unclaimed");
    }

    #[test]
    fn a_gate_rejected_note_snaps_to_the_nearest_head() {
        // A prediction a step and a half off its pitch row (an OMR
        // pitch error): the 1-space matcher gate refuses the head,
        // and the snap takes it instead — detection-grade ink only,
        // carrying the head's pixels.
        let score = head_score(&[(185.0, 50.0)], vec![meta(1, 0.0, 4.0, 3)]);
        let strip = build_fixed(&score);

        let spot = strip.notes[0].as_ref().expect("placed");
        assert_eq!(spot.origin, NoteSpotOrigin::SnappedInk);
        // The head prints at page x 185; band 0's strip offset (the
        // margin at the strip edge plus the band's own) puts it near
        // strip 233. Assert against the head itself — the snap must
        // land on the detected head, wherever the margins put it.
        let head_x = strip.heads[0].cx;
        assert!(
            (spot.x - head_x).abs() < 2.0,
            "on the head at strip {head_x}: {}",
            spot.x
        );
        assert!((spot.y - strip.heads[0].cy).abs() < 2.0);
        assert!(!spot.pixels.is_empty(), "snap carries the head's pixels");
        assert_eq!(strip.heads_matched, 0);
        assert_eq!(
            strip.unmatched_heads, 0,
            "the snapped head is claimed (tagged matched), not an orphan"
        );
    }

    #[test]
    fn a_straddled_run_places_late_notes_in_their_box_band() {
        // One measure spanning two systems: its run covers both
        // bands' boxes, and a note three quarters through it must be
        // placed by the box its beat falls in — band 2's staff rows —
        // and matched against band 2's heads, not band 1's.
        // Two systems of one staff each: lines at 10..50 and
        // 250..290, the same barline columns in both; the page is
        // tall enough that each band's staff-anchored crop holds
        // only its own system.
        let width = 300_usize;
        let height = 400_usize;
        let mut rgba = vec![255_u8; width * height * 4];
        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
            rgba[index + 3] = 255;
        };
        for system_top in [10_usize, 250] {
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
        // 2.5-space gate of that prediction, on band 2's bottom line
        // (page row 290).
        let mut canvas =
            RgbaImage::from_raw(width as u32, height as u32, rgba).expect("fixture canvas");
        fill_ellipse(&mut canvas, 260.0, 290.0, 6.0, 4.0);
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
                glyphs: Vec::new(),
                title: None,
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
        assert_eq!(
            spot.origin,
            NoteSpotOrigin::HeadInk,
            "matched in its own band"
        );
        assert!(
            spot.x > 500.0,
            "matched band 2's head (strip ≥ 372+), not band 1's: {}",
            spot.x
        );
    }

    #[test]
    fn heads_no_note_claims_count_as_unmatched() {
        let score = head_score(&[(105.0, 50.0), (230.0, 50.0)], vec![meta(0, 0.0, 4.0, 0)]);
        let strip = build_fixed(&score);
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
        let strip = build_fixed(&score);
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
                glyphs: Vec::new(),
                title: None,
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
        let strip = build_fixed(&score);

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
            assert!(pair[1].x0 >= pair[0].x0, "runs advance left to right");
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
                glyphs: Vec::new(),
                title: None,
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
        let strip = build_fixed(&score);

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
    /// 150 rows tall so the staff-anchored crop fits at scale 1.0.
    fn barline_page(barlines: &[f32]) -> PageImage {
        let width = 620_usize;
        let height = 150_usize;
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
        let score = head_score(&[(40.0, 50.0), (105.0, 50.0)], vec![meta(0, 0.0, 4.0, 0)]);
        let strip = build_fixed(&score);
        assert_eq!(
            strip.heads.len(),
            1,
            "only the past-zone head survives: {}",
            strip.heads.len()
        );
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
                glyphs: Vec::new(),
                title: None,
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
        let strip = build_fixed(&score);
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
                glyphs: Vec::new(),
                title: None,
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
        let strip = build_fixed(&score);
        let low = strip.notes[0].as_ref().expect("low member placed");
        assert_eq!(low.origin, NoteSpotOrigin::HeadInk);
        let upper = strip.notes[1].as_ref().expect("upper member placed");
        assert_eq!(
            upper.origin,
            NoteSpotOrigin::Prediction,
            "no ChordInk minted from gate-refused ink"
        );
        assert!(
            upper.pixels.is_empty(),
            "an unlit member carries no ink to recolor"
        );
        assert_eq!(strip.chord_completed, 0);
    }

    #[test]
    fn a_vector_glyph_restores_a_ledger_head_the_band_gate_rejects() {
        // The medley's final bass note sits on ledger lines ~5 spaces
        // below the staff, outside the raster detector's ±3-space
        // window. A born-digital PDF knows exactly where it is; the
        // glyph path must add it back.
        let mut score = head_score(&[(105.0, 50.0), (200.0, 100.0)], vec![meta(0, 0.0, 4.0, 0)]);
        let plain = build_fixed(&score);
        assert!(
            !plain.heads.iter().any(|head| (head.cy - 100.0).abs() < 4.0),
            "the raster band gate should miss the ledger head: {:?}",
            plain.heads
        );
        score.pages[0].glyphs.push(PageGlyph {
            x: 200.0,
            y: 100.0,
            left: 193.0,
            top: 96.5,
            right: 207.0,
            bottom: 103.5,
            font: "AAAAAB+Maestro".into(),
            symbol: 'œ',
        });
        let with_glyph = build_fixed(&score);
        assert_eq!(
            with_glyph.heads.len(),
            plain.heads.len() + 1,
            "exactly the missed head is restored: {:?}",
            with_glyph.heads
        );
        assert!(
            with_glyph
                .heads
                .iter()
                .any(|head| (head.cy - 100.0).abs() < 4.0),
            "the vector head is restored: {:?}",
            with_glyph.heads
        );
    }

    #[test]
    fn a_vector_glyph_does_not_turn_a_rest_slab_into_a_head() {
        // A whole rest has a notehead-sized bounding box but fills it
        // like a slab. Geometry alone would accept it; the ink-shape
        // gate must refuse it.
        let mut score = head_score(&[(105.0, 50.0)], vec![meta(0, 0.0, 4.0, 0)]);
        if let Some(image) = score.pages[0].image.as_mut() {
            let width = image.width as usize;
            for y in 66..73 {
                for x in 193..207 {
                    let index = (y * width + x) * 4;
                    image.rgba[index] = 20;
                    image.rgba[index + 1] = 20;
                    image.rgba[index + 2] = 20;
                }
            }
        }
        score.pages[0].glyphs.push(PageGlyph {
            x: 200.0,
            y: 70.0,
            left: 193.0,
            top: 66.5,
            right: 207.0,
            bottom: 73.5,
            font: "AAAAAB+Maestro".into(),
            symbol: '˙',
        });
        let strip = build_fixed(&score);
        assert!(
            !strip.heads.iter().any(|head| (head.cy - 70.0).abs() < 4.0),
            "a rest slab is not a notehead: {:?}",
            strip.heads
        );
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
    fn completion_accepts_a_staff_line_bisected_thick_ring() {
        // The D3 rings Pass-6 recovers: a hollow head whose walls are
        // grown fat by a fused stem, printed spanning a staff line, so
        // its counter never seals into a detectable hollow. The forced
        // gather returns the ring's wall pixels (fill ~0.45 here) with
        // a genuinely hollow middle (centre_fill under the solid
        // branch's floor yet over an empty counter's). The dedicated
        // thick-ring branch must take it — while a stem alone stays
        // refused by the bounding-box bounds it cannot satisfy.
        let space = 25.0_f32;
        let mut pixels = Vec::new();
        // Ring: cols 3..18, rows 3..17, 4px walls (the hollow middle
        // stays blank).
        for y in 3..18 {
            for x in 3..19 {
                let wall = !(7..15).contains(&x) || !(7..15).contains(&y);
                if wall {
                    pixels.push((x, y));
                }
            }
        }
        // Stem fused to the bbox's right edge, the print's own column.
        for y in 5..25 {
            for x in 24..29 {
                pixels.push((x, y));
            }
        }
        let (mut min_x, mut min_y) = (i32::MAX, i32::MAX);
        let (mut max_x, mut max_y) = (i32::MIN, i32::MIN);
        for &(x, y) in &pixels {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        let box_w = max_x - min_x + 1;
        let box_h = max_y - min_y + 1;
        let fill = pixels.len() as f32 / (box_w as f32 * box_h as f32);
        let cx0 = min_x + box_w / 4;
        let cx1 = max_x - box_w / 4;
        let cy0 = min_y + box_h / 4;
        let cy1 = max_y - box_h / 4;
        let centre_ink = pixels
            .iter()
            .filter(|&&(px, py)| px >= cx0 && px <= cx1 && py >= cy0 && py <= cy1)
            .count() as f32;
        let centre_fill = centre_ink / ((cx1 - cx0 + 1) * (cy1 - cy0 + 1)) as f32;
        assert!(
            (0.38..=0.62).contains(&fill) && (0.2..=0.45).contains(&centre_fill),
            "fixture must sit in the thick-ring band: fill={fill:.3} centre_fill={centre_fill:.3}"
        );
        assert!(head_ink_shape(&pixels, space), "a thick ring is a head");

        let stem_only: Vec<(i32, i32)> = (5..25)
            .flat_map(|y| (24..29).map(move |x| (x, y)))
            .collect();
        assert!(
            !head_ink_shape(&stem_only, space),
            "a bare stem is not a head"
        );
    }

    #[test]
    fn completion_accepts_a_fat_whole_note_ring() {
        // Maestro whole notes print a fat-walled oval with a tall,
        // narrow counter; with the glyph's ledger line fused in, the
        // ink window measures fill ~0.62 and centre_fill ~0.25 —
        // past the thin-ring ceiling, just under the old thick-ring
        // fill cap. The glyph path must take this shape as a head,
        // or the whole note never enters the ghost pass and stays
        // dark beside the sounding melody (the 702.25 s report).
        let space = 25.0_f32;
        let mut pixels = Vec::new();
        for y in 0..23 {
            for x in 0..33 {
                let in_hole = (10..23).contains(&x) && (1..22).contains(&y);
                if !in_hole {
                    pixels.push((x, y));
                }
            }
        }
        let width = 33.0;
        let height = 23.0;
        let fill = pixels.len() as f32 / (width * height);
        let cx0 = 33 / 4;
        let cx1 = 32 - 33 / 4;
        let cy0 = 23 / 4;
        let cy1 = 22 - 23 / 4;
        let centre_area = (cx1 - cx0 + 1) * (cy1 - cy0 + 1);
        let centre_ink = pixels
            .iter()
            .filter(|&&(x, y)| x >= cx0 && x <= cx1 && y >= cy0 && y <= cy1)
            .count();
        let centre_fill = centre_ink as f32 / centre_area as f32;
        assert!(
            fill > 0.62 && fill <= 0.70 && (0.2..=0.45).contains(&centre_fill),
            "fixture must sit past the old thick-ring cap: fill={fill:.3} centre_fill={centre_fill:.3}"
        );
        assert!(head_ink_shape(&pixels, space), "a fat whole-note ring is a head");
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
        assert!(
            (spot.x - 40.0).abs() < 2.0,
            "snapped x {} near the blob centre",
            spot.x
        );
        assert!(
            (spot.y - 24.0).abs() < 2.0,
            "snapped y {} near the blob centre",
            spot.y
        );
        // The box stays notehead-scale, whatever the blob swallowed.
        assert!(
            spot.half_w <= 8.0 * 1.1 + 0.01,
            "half_w {} within notehead scale",
            spot.half_w
        );
        assert!(
            spot.half_h <= 8.0 * 0.95 + 0.01,
            "half_h {} within notehead scale",
            spot.half_h
        );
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
        let spot = snap_spot_to_ink(&canvas, 32.0, 30.0, 8.0, &[38.0], 0.0, SNAP_WINDOW)
            .expect("ink found");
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

    /// A two-system page: staff rows 10..50 and 250..290, the same
    /// barlines in both systems. Band 0's crop is rows 0..150 (its
    /// neighbor midpoint caps it at 150), band 1's is rows 195..345 —
    /// both stretch at exactly 1.0, so band 0's staff prints at strip
    /// rows 10..50 and band 1's at rows 55..95, and
    /// strip x = band offset + page x throughout.
    fn two_system_canvas() -> RgbaImage {
        let width = 300_usize;
        let height = 400_usize;
        let mut rgba = vec![255_u8; width * height * 4];
        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
            rgba[index + 3] = 255;
        };
        for system_top in [10_usize, 250] {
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
                glyphs: Vec::new(),
                title: None,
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
                fill_ellipse(&mut canvas, 30.0, 270.0, 7.0, 16.0); // clef
                fill_ellipse(&mut canvas, 50.0, 270.0, 6.0, 4.0); // key accidental
            }
            fill_ellipse(&mut canvas, 106.0, 50.0, 6.0, 4.0);
            fill_ellipse(&mut canvas, 106.0, 290.0, 6.0, 4.0);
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
        let ctrl = build_fixed(&build(false));
        let cut = build_fixed(&build(true));

        let ctrl1 = ctrl.notes[1].as_ref().expect("band 1 note placed");
        let cut0 = cut.notes[0].as_ref().expect("band 0 note placed");
        let cut1 = cut.notes[1].as_ref().expect("band 1 note placed");
        assert_eq!(cut0.origin, NoteSpotOrigin::HeadInk);
        assert_eq!(cut1.origin, NoteSpotOrigin::HeadInk);
        assert_eq!(
            cut0.x,
            ctrl.notes[0].as_ref().expect("ctrl band 0").x,
            "band 0 keeps its own content"
        );

        let sx = scale_of(&cut, 106.0);
        // Cut content: band offset (2·MARGIN lead-in + band 0's width,
        // whose trailing paper pad is zero here) plus the head's
        // in-band position past the crop (106 − 78). The next system
        // starts on the previous band's pad — no separating margin.
        let band1_offset = 2.0 * MARGIN as f32 + 299.0 * sx;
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
        let expected = ((299.0 + 221.0) * sx) as u32 + 3 * MARGIN;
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
    fn stitching_drops_a_repeated_meter_after_a_courtesy_signature() {
        // Band 0 ends with a courtesy 3/4 at the system break; band 1
        // opens with the same 3/4. The strip keeps the courtesy and
        // drops band 1's repeated meter, even when the snap-to-gap walk
        // would otherwise back up onto the meter's left edge and print
        // both signatures side by side.
        let mut canvas = two_system_canvas();
        // Band 0's trailing courtesy meter (page x 268..279).
        for x in 268..=279 {
            for y in 8..=21 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
            for y in 24..=37 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
        // Clef at page cols 24..36.
        fill_ellipse(&mut canvas, 30.0, 270.0, 6.0, 16.0);
        // Band 1 leading 3/4: two stacked digits, ink through col 54 so
        // safe_gap_after stops on the glyph's own edge.
        for x in 44..=54 {
            for y in 251..=265 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
            for y in 273..=287 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
        fill_ellipse(&mut canvas, 106.0, 50.0, 6.0, 4.0);
        fill_ellipse(&mut canvas, 106.0, 290.0, 6.0, 4.0);
        let mut score = score_with_page(
            canvas_page(canvas),
            vec![meta(0, 0.0, 4.0, 0), meta(2, 1.381_82, 4.0, 0)],
            4,
        );
        score.pages[0].glyphs = vec![
            // Band 0 trailing courtesy meter on the top staff.
            test_glyph(268.0, 7.0, 279.0, 22.0, '3'),
            test_glyph(268.0, 23.0, 279.0, 38.0, '4'),
            // Band 1 header: clef, repeated meter, first notehead.
            test_glyph(21.0, 242.0, 40.0, 294.0, '&'),
            test_glyph(44.0, 250.0, 54.0, 266.0, '3'),
            test_glyph(44.0, 272.0, 54.0, 288.0, '4'),
            test_glyph(100.0, 286.0, 113.0, 294.0, 'œ'),
        ];
        let strip = build_fixed(&score);
        let cut1 = strip.notes[1].as_ref().expect("band 1 note placed");
        assert_eq!(cut1.origin, NoteSpotOrigin::HeadInk);
        let sx = scale_of(&strip, 106.0);
        let band1_offset = 2.0 * MARGIN as f32 + 299.0 * sx;
        // Crop starts after the repeated meter (page 54), so the head
        // at page 106 sits 52 px in, not 62 (kept meter at page 44).
        assert!(
            (cut1.x - (band1_offset + 52.0 * sx)).abs() < 2.0,
            "repeated meter dropped before the head: {}",
            cut1.x
        );
        // The leading meter's ink (page col 49, clear of the staff
        // lines) is gone from band 1: this strip point now holds white
        // paper from past the glyph.
        assert!(
            !dark_at(&strip, band1_offset + 5.0 * sx, cut1.y - 35.0 * sx),
            "band 1 does not print the repeated time signature"
        );
    }

    #[test]
    fn time_signature_digits_are_not_noteheads() {
        // A mid-system meter's stacked digits are tall glyphs whose
        // lobes pass the notehead shape gates. The vector glyph boxes
        // mark them as meter ink, so they never enter the head list
        // (and never become ghost highlights), while real noteheads
        // beside them still detect.
        let mut score = score_with_page(
            staff_page_with_heads(&[(97.0, 35.0), (170.0, 35.0)]),
            vec![],
            2,
        );
        let control = build_fixed(&score);
        assert!(
            control
                .heads
                .iter()
                .any(|head| (head.cx - 145.0).abs() < 3.0 && (head.cy - 35.0).abs() < 3.0),
            "fixture's digit-lobe blob is detected as a head without the meter gate"
        );
        score.pages[0].glyphs = vec![
            test_glyph(90.0, 10.0, 104.0, 25.0, '3'),
            test_glyph(90.0, 26.0, 104.0, 41.0, '4'),
        ];
        let gated = build_fixed(&score);
        assert!(
            gated
                .heads
                .iter()
                .all(|head| !((head.cx - 145.0).abs() < 3.0 && (head.cy - 35.0).abs() < 3.0)),
            "time-signature digit ink must not be detected as a notehead"
        );
        assert!(
            gated
                .heads
                .iter()
                .any(|head| (head.cx - 218.0).abs() < 3.0 && (head.cy - 35.0).abs() < 3.0),
            "a real notehead beside the meter still detects"
        );
    }

    #[test]
    fn post_warp_rescue_refuses_ink_inside_a_time_signature_box() {
        // A note prediction parked on a printed meter glyph is cleared
        // by the meter gate, then the post-warp rescue sweeps around it
        // and used to re-light the meter ink as a ProvenInk spot. Rescue
        // must leave any candidate ink inside a printed time signature
        // box dark.
        let mut canvas = RgbaImage::from_pixel(300, 120, Rgba([255, 255, 255, 255]));
        fill_ellipse(&mut canvas, 100.0, 50.0, 10.0, 7.0);
        let score = score_with_page(
            staff_page(),
            vec![SheetNoteMeta {
                page: 0,
                measure: 0,
                staff: 1,
                step: 4,
                alter: 0,
                octave: 4,
                bottom_line_diatonic: 30,
                position_q: 0.0,
                measure_len_q: 4.0,
                orphan_tie_stop: false,
            }],
            1,
        );
        let blank_spot = || NoteSpot {
            x: 100.0,
            y: 50.0,
            half_w: 14.0,
            half_h: 10.0,
            pixels: Vec::new(),
            origin: NoteSpotOrigin::Prediction,
            track: 0,
        };
        let predictions = vec![Some((100.0_f32, 50.0_f32, 20.0_f32))];
        let meter_box = [(60.0_f32, 20.0_f32, 140.0_f32, 80.0_f32)];
        let mut notes = vec![Some(blank_spot())];
        assert_eq!(
            rescue_dark_predictions(&canvas, &mut notes, &predictions, &score, &meter_box),
            0,
            "meter ink must not be rescued"
        );
        assert_eq!(
            notes[0].as_ref().map(|spot| spot.origin),
            Some(NoteSpotOrigin::Prediction)
        );
        let mut notes = vec![Some(blank_spot())];
        assert_eq!(
            rescue_dark_predictions(&canvas, &mut notes, &predictions, &score, &[]),
            1,
            "a real notehead outside any meter box still rescues"
        );
    }

    #[test]
    fn stitching_keeps_a_time_signature_glyph_on_the_band_that_changes_meter() {
        // Band 1's lead-in ends in a tall, narrow glyph: a time
        // signature (the meter changes here). The cut moves to the
        // glyph's left edge (page 44), not the mid-gap lead end (77) —
        // the meter prints, the clef before it still drops.
        let mut canvas = two_system_canvas();
        fill_ellipse(&mut canvas, 30.0, 270.0, 6.0, 16.0); // clef, cols 24..36
                                                           // Time signature: two stacked digits (cols 44..54), one in
                                                           // each space flanking the middle line — tall (38 px) and
                                                           // narrow (11 px) together, but each digit covers well under
                                                           // the barline-coverage threshold so detection never mistakes
                                                           // the glyph for a barline.
        for x in 44..=54 {
            for y in 251..=263 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
            for y in 277..=289 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
        fill_ellipse(&mut canvas, 106.0, 50.0, 6.0, 4.0);
        fill_ellipse(&mut canvas, 106.0, 290.0, 6.0, 4.0);
        let score = score_with_page(
            canvas_page(canvas),
            // The run is the lead-trimmed box (77.5..160): the head at
            // 106 sits 28.5/82.5 of the way across it.
            vec![meta(0, 0.0, 4.0, 0), meta(2, 1.381_82, 4.0, 0)],
            4,
        );
        let strip = build_fixed(&score);

        let cut1 = strip.notes[1].as_ref().expect("band 1 note placed");
        assert_eq!(cut1.origin, NoteSpotOrigin::HeadInk);
        let sx = scale_of(&strip, 106.0);
        let band1_offset = 2.0 * MARGIN as f32 + 299.0 * sx;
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
        // The minimum whitespace-gap floor adds up to one floor per
        // gap the header's extra ink runs split; the header still must
        // not shift the note by a whole space or balloon the strip.
        assert!(
            (spot.x - ctrl_spot.x).abs() <= 8.0,
            "band 0's header barely shifts anything: {} vs {}",
            spot.x,
            ctrl_spot.x
        );
        assert!((kept.width as i32 - ctrl.width as i32).abs() <= 8);

        // The key accidental still prints (page 50, row 28 — clear
        // of the staff lines).
        let sx = scale_of(&kept, 156.0);
        assert!(
            dark_at(&kept, 2.0 * MARGIN as f32 + 50.0 * sx, spot.y - 22.0 * sx),
            "the opening signature stays visible"
        );
    }

    #[test]
    fn a_light_light_double_barline_collapses_but_a_heavy_final_keeps_both_strokes() {
        let mut raw = vec![255_u8; 120 * 60 * 4];
        let paint = |raw: &mut [u8], x: usize, y: usize| {
            let base = (y * 120 + x) * 4;
            raw[base..base + 4].copy_from_slice(&[20, 20, 20, 255]);
        };
        // Two thin strokes 10 px apart around the fused barline center.
        for x in [50_usize, 51, 61] {
            for y in 10..=50 {
                paint(&mut raw, x, y);
            }
        }
        super::collapse_light_double_barlines(&mut raw, 120, 60, &[56.5], 10, 50, 22.0);
        let dark_columns: Vec<usize> = (0..120)
            .filter(|&x| {
                (10..=50).all(|y| {
                    let base = (y * 120 + x) * 4;
                    raw[base] < 128
                })
            })
            .collect();
        assert_eq!(
            dark_columns,
            vec![55, 56],
            "both thin strokes collapse to one barline at the boundary: {dark_columns:?}"
        );

        // A thin + thick final double barline (9 px thick stroke) keeps
        // its strokes: it is a movement ending, not a spare measure line.
        let mut raw = vec![255_u8; 120 * 60 * 4];
        for x in [50_usize, 51] {
            for y in 10..=50 {
                paint(&mut raw, x, y);
            }
        }
        for x in 58..67 {
            for y in 10..=50 {
                paint(&mut raw, x, y);
            }
        }
        super::collapse_light_double_barlines(&mut raw, 120, 60, &[58.0], 10, 50, 20.0);
        assert!(
            (10..=50).all(|y| {
                let base = (y * 120 + 58) * 4;
                raw[base] < 128
            }),
            "the thick final stroke must stay printed"
        );
    }

    #[test]
    fn stitching_keeps_a_title_pages_first_system_header() {
        // Page 2 opens a new song: its PDF page carries a title, so
        // its first system keeps the clef/key header (the ink survives
        // and the head follows the uncut crop). The same page without
        // a title is a continuation: the repeated header drops.
        let page_image = |with_header: bool| -> PageImage {
            let mut image = staff_page();
            let mut canvas = RgbaImage::from_raw(image.width, image.height, image.rgba.clone())
                .expect("fixture canvas");
            if with_header {
                fill_ellipse(&mut canvas, 30.0, 30.0, 7.0, 16.0); // clef
                fill_ellipse(&mut canvas, 50.0, 30.0, 6.0, 4.0); // key accidental
            }
            fill_ellipse(&mut canvas, 106.0, 50.0, 6.0, 4.0); // notehead
            image.rgba = canvas.into_raw();
            image
        };
        let build = |titled: bool| {
            let span = |measure: u32| MeasureSpan {
                measure,
                start_time: f64::from(measure) * 4.0,
                duration: 4.0,
                length_q: 4.0,
            };
            // The box opens at the lead-in gap (page 78): the head at
            // page 106 sits at beat 1.36585 of the measure.
            let sheet_meta = |page: u16, measure: u32| SheetNoteMeta {
                page,
                ..meta(measure, 1.365_85, 4.0, 0)
            };
            let page = |title: Option<&str>| PageTranscription {
                glyphs: Vec::new(),
                title: title.map(str::to_string),
                image: Some(page_image(true)),
                notes: Vec::new(),
                sheet: Vec::new(),
                // Page-local measure lists restart at 0 on every page.
                measures: vec![span(0)],
            };
            let metas = vec![sheet_meta(0, 0), sheet_meta(1, 0)];
            let notes = metas
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    let start = 4.0 * index as f64 + 1.365_85;
                    NoteEvent {
                        pitch: 64,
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
                pages: vec![
                    page(Some("First Song")),
                    page(titled.then_some("Second Song")),
                ],
                measures: vec![span(0), span(1)],
                staves_per_system: 1,
            }
        };
        let cut = build_fixed(&build(false));
        let kept = build_fixed(&build(true));

        let cut1 = cut.notes[1].as_ref().expect("band 1 note placed");
        let kept1 = kept.notes[1].as_ref().expect("band 1 note placed");
        assert_eq!(cut1.origin, NoteSpotOrigin::HeadInk);
        assert_eq!(kept1.origin, NoteSpotOrigin::HeadInk);
        let sx = scale_of(&kept, 106.0);
        // The continuation band's first measure box opens at the crop
        // itself (the header was cut at page 78), so its x0 is the
        // band origin.
        let band1_offset = cut
            .measures
            .iter()
            .find(|box_| box_.band == 1)
            .expect("page 2 box")
            .x0;
        assert!(
            (cut1.x - (band1_offset + 28.0 * sx)).abs() < 2.0,
            "continuation cuts the header (head at +28·sx): {}",
            cut1.x
        );
        assert!(
            (kept1.x - (band1_offset + 106.0 * sx)).abs() < 2.0,
            "titled page keeps the whole header (head at +106·sx): {}",
            kept1.x
        );
        // The clef's ink (page 30, row 25 — clear of the staff lines)
        // survives in the titled band's left margin.
        assert!(
            dark_at(&kept, band1_offset + 30.0 * sx, kept1.y - 25.0 * sx),
            "titled page keeps its clef"
        );
        // Titled band is wider by exactly the kept header (page 78..end
        // cropped on the continuation, 0..end on the titled page).
        assert!(
            ((kept.width as f32) - (cut.width as f32) - 78.0 * sx).abs() < 3.0,
            "kept header adds its own width: {} vs {}",
            kept.width,
            cut.width
        );
    }

    /// `barline_page` with barlines at 20 / 320 / 420 / 520: measure
    /// 0 prints 300 px wide (4q), measure 1 only 100 px (2q), measure
    /// 2 only 100 px (4q) — and one notehead blob at page (170, 50),
    /// half a measure into measure 0. The median rate is measure 0's.
    fn uneven_measures() -> TranscribedScore {
        let start = |measure: u32, length: f64| MeasureSpan {
            measure,
            start_time: match measure {
                0 => 0.0,
                1 => 4.0,
                _ => 6.0,
            },
            duration: length,
            length_q: length as f32,
        };
        let mut image = barline_page(&[20.0, 320.0, 420.0, 520.0]);
        {
            let mut canvas = RgbaImage::from_raw(image.width, image.height, image.rgba.clone())
                .expect("fixture canvas");
            fill_ellipse(&mut canvas, 170.0, 50.0, 6.0, 4.0);
            image.rgba = canvas.into_raw();
        }
        TranscribedScore {
            notes: vec![NoteEvent {
                pitch: 64,
                start_time: 2.0,
                end_time: 3.0,
                velocity: 100,
                track: 0,
                instrument: None,
            }],
            sheet: vec![meta(0, 2.0, 4.0, 0)],
            pages: vec![PageTranscription {
                glyphs: Vec::new(),
                title: None,
                image: Some(image),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: vec![start(0, 4.0), start(1, 2.0), start(2, 4.0)],
            }],
            measures: vec![start(0, 4.0), start(1, 2.0), start(2, 4.0)],
            staves_per_system: 1,
        }
    }

    #[test]
    fn uniform_measures_relayout_widths_to_printed_durations() {
        // Measures printed 300 / 100 / 100 px but lasting 4q / 2q /
        // 4q. The warp re-lays each to its duration at the median
        // rate (measure 0's own 50 px/q sits between 25 and 75): the
        // long print gives up width, the squeezed 4q measure takes
        // it, boxes stay contiguous at their barlines, and the
        // strip's leading margin keeps its width. This is the
        // "measures look like a continuous line, not pieces of
        // different sizes" contract.
        let score = uneven_measures();
        let flat = build_fixed(&score);
        let warped = build_strip(&score, 1).expect("warped builds");

        // Off: the engraved widths (the printed barline gaps, at this
        // fixture's scale 1.0).
        for (box_, printed) in flat.measures.iter().zip([300, 100, 100]) {
            assert_eq!(
                (box_.x1 - box_.x0).round() as i32,
                printed,
                "flat measure width"
            );
        }

        // On: 200 / 100 / 200 — each duration × the median rate.
        for (index, expected) in [200.0, 100.0, 200.0].into_iter().enumerate() {
            let w = warped.measures[index].x1 - warped.measures[index].x0;
            assert!((w - expected).abs() <= 1.0, "measure {index}: {w}");
        }
        assert_eq!(
            warped.measures[0].x0,
            2.0 * MARGIN as f32 + 20.0,
            "the lead-in keeps its width"
        );
        for pair in warped.measures.windows(2) {
            assert_eq!(pair[1].x0, pair[0].x1, "boxes meet at their barline");
        }
        // Runs and canvas agree with the boxes.
        assert_eq!(warped.measure_runs[0].x0, warped.measures[0].x0);
        assert_eq!(warped.measure_runs[2].x1, warped.measures[2].x1);
        assert!(
            dark_at(&warped, warped.measures[1].x0, 30.0),
            "the barline ink moved with the map"
        );
    }

    #[test]
    fn a_dense_measure_never_squeezes_whitespace_below_the_gap_rule() {
        // Unity fixture: three measures with durations 4/2/4 and
        // printed widths 300/100/100. Measure 0 is packed with ink bars
        // separated by only 8 px whitespace and would normally compress
        // those gaps toward the 200 px cell. Every whitespace gap must
        // stay at least 0.45 staff spaces (9 px at space 20) — the rule
        // that stops barlines/notes colliding (548 s defect).
        let mut canvas = RgbaImage::from_pixel(620, 60, Rgba([255, 255, 255, 255]));
        for i in 0..15 {
            let x0 = 24 + i * 16;
            for y in 10..20 {
                for x in x0..(x0 + 8).min(320) {
                    canvas.put_pixel(x as u32, y as u32, Rgba([20, 20, 20, 255]));
                }
            }
        }
        let measure = |id: u32, x0: f32, x1: f32, s0: f64, s1: f64| MeasureBox {
            measure: id,
            x0,
            x1,
            score_start: s0,
            score_end: s1,
            band: 0,
        };
        let mut measures = vec![
            measure(0, 20.0, 320.0, 0.0, 4.0),
            measure(1, 320.0, 420.0, 4.0, 6.0),
            measure(2, 420.0, 520.0, 6.0, 10.0),
        ];
        let mut runs: Vec<MeasureRun> = Vec::new();
        let mut notes: Vec<Option<NoteSpot>> = Vec::new();
        let mut heads: Vec<Head> = Vec::new();
        let mut objects: Vec<InkObject> = Vec::new();
        let mut meter_boxes: Vec<Vec<(f32, f32, f32, f32)>> = Vec::new();
        let space = 20.0_f32;
        let width = warp_uniform_measures(
            &mut canvas,
            &mut measures,
            &mut runs,
            &mut notes,
            &mut heads,
            &mut objects,
            &mut meter_boxes,
            space,
        );
        assert!(width > 0);
        let first = measures[0];
        // Box start is the shared barline: expected 2*MARGIN? Warp kept
        // first.x0 fixed and pinned to cursor; the measure widened past
        // its 200 px wanted cell because gaps could not shrink below 9 px.
        assert!(
            first.x1 - first.x0 > 240.0,
            "dense measure widens instead of squeezing: {}",
            first.x1 - first.x0
        );
        assert_eq!(measures[1].x0, measures[0].x1, "boxes stay contiguous");
        // Measure the whitespace runs between ink columns in the
        // rendered first measure on an ink row.
        let dark = |x: u32| -> bool {
            let p = canvas.get_pixel(x, 15);
            (u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])) / 3 < 220
        };
        let x_start = first.x0.ceil() as u32;
        let x_end = first.x1.floor() as u32;
        let mut gaps = Vec::new();
        let mut x = x_start;
        while x < x_end {
            if dark(x) {
                x += 1;
                continue;
            }
            let start = x;
            while x < x_end && !dark(x) {
                x += 1;
            }
            // Internal gaps only: edge padding is the box boundary.
            if start > x_start && x < x_end {
                gaps.push(x - start);
            }
        }
        assert!(!gaps.is_empty(), "fixture has internal whitespace runs");
        let min_gap = space * WARP_MIN_GAP_SPACES;
        assert!(
            gaps.iter().all(|&gap| gap as f32 >= min_gap - 1.5),
            "every internal gap keeps ≥{min_gap}px: {gaps:?}"
        );
    }

    /// A pickup-measure page: barlines at 20 / 140 / 380 / 620, so
    /// the anacrusis prints 120 px and the two full bars 240 / 239.
    /// The pickup lasts 0.5 s against the full bars' 1.5 s and carries
    /// one notehead at page (100, 50), two thirds into its box.
    fn pickup_measures() -> TranscribedScore {
        let start = |measure: u32| match measure {
            0 => 0.0,
            1 => 0.5,
            _ => 2.0,
        };
        let duration = |measure: u32| if measure == 0 { 0.5 } else { 1.5 };
        let length = |measure: u32| if measure == 0 { 1.0 } else { 3.0 };
        let spans: Vec<MeasureSpan> = (0..3)
            .map(|measure| MeasureSpan {
                measure,
                start_time: start(measure),
                duration: duration(measure),
                length_q: length(measure),
            })
            .collect();
        let mut image = barline_page(&[20.0, 140.0, 380.0, 620.0]);
        {
            let mut canvas = RgbaImage::from_raw(image.width, image.height, image.rgba.clone())
                .expect("fixture canvas");
            fill_ellipse(&mut canvas, 100.0, 50.0, 6.0, 4.0);
            image.rgba = canvas.into_raw();
        }
        TranscribedScore {
            notes: vec![NoteEvent {
                pitch: 64,
                start_time: 0.25,
                end_time: 1.25,
                velocity: 100,
                track: 0,
                instrument: None,
            }],
            sheet: vec![meta(0, 0.666_67, 1.0, 0)],
            pages: vec![PageTranscription {
                glyphs: Vec::new(),
                title: None,
                image: Some(image),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: spans.clone(),
            }],
            measures: spans,
            staves_per_system: 1,
        }
    }

    #[test]
    fn an_anacrusis_keeps_its_printed_width_and_spacing() {
        // The pickup's duration is a third of a full bar, so a
        // duration-proportional width would squeeze its 120 px box to
        // 80 — compressing the note spacing and the notehead glyph
        // with it. A genuine anacrusis is its own engraved size: the
        // box, the head's x, and the head's ink all stay put, while
        // the full bars land one uniform cell.
        let score = pickup_measures();
        let flat = build_fixed(&score);
        let warped = build_strip(&score, 1).expect("warped builds");

        let flat_pickup = &flat.measures[0];
        let pickup = &warped.measures[0];
        assert!(
            (pickup.x0 - flat_pickup.x0).abs() < 0.01 && (pickup.x1 - flat_pickup.x1).abs() < 0.01,
            "the pickup box keeps its print: {}..{} vs {}..{}",
            pickup.x0,
            pickup.x1,
            flat_pickup.x0,
            flat_pickup.x1
        );
        let pickup_spot = warped.notes[0].as_ref().expect("pickup note placed");
        let flat_spot = flat.notes[0].as_ref().expect("flat pickup note placed");
        assert_eq!(pickup_spot.origin, NoteSpotOrigin::HeadInk);
        assert!(
            (pickup_spot.x - flat_spot.x).abs() < 0.01,
            "pickup spacing is untouched: {} vs {}",
            pickup_spot.x,
            flat_spot.x
        );
        let ink_width = |spot: &NoteSpot| {
            let lo = spot.pixels.iter().map(|(x, _)| *x).min().unwrap();
            let hi = spot.pixels.iter().map(|(x, _)| *x).max().unwrap();
            hi - lo
        };
        assert_eq!(
            ink_width(pickup_spot),
            ink_width(flat_spot),
            "the pickup's notehead keeps its engraved width"
        );

        let cell = warped.measures[1].x1 - warped.measures[1].x0;
        assert!((cell - 240.0).abs() <= 1.0, "full bar cell: {cell}");
        let second = warped.measures[2].x1 - warped.measures[2].x0;
        assert!(
            (second - cell).abs() <= 1.0,
            "both full bars take the same cell: {cell} vs {second}"
        );
    }

    /// Three bars printed 300 / 300 / 299 px and lasting 1.5 s each,
    /// except OMR under-walks the middle one as 1.0 s (2q instead of
    /// the printed 3q).
    fn undercounted_measures() -> TranscribedScore {
        let spans: Vec<MeasureSpan> = (0..3)
            .map(|measure| MeasureSpan {
                measure,
                start_time: match measure {
                    0 => 0.0,
                    1 => 1.5,
                    _ => 2.5,
                },
                duration: if measure == 1 { 1.0 } else { 1.5 },
                length_q: if measure == 1 { 2.0 } else { 3.0 },
            })
            .collect();
        TranscribedScore {
            notes: Vec::new(),
            sheet: Vec::new(),
            pages: vec![PageTranscription {
                glyphs: Vec::new(),
                title: None,
                image: Some(barline_page(&[20.0, 320.0, 620.0])),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: spans.clone(),
            }],
            measures: spans,
            staves_per_system: 1,
        }
    }

    #[test]
    fn an_undercounted_full_bar_snaps_to_one_cell() {
        // The middle measure prints exactly as wide as its neighbours
        // but OMR read its walk as 2q (1.0 s): a duration-proportional
        // layout would print it 200 px against their 300 px — the
        // "later measures look unnaturally resized" defect. A
        // near-full duration snaps to the meter, so all three bars
        // take the same cell and the line stays even.
        let score = undercounted_measures();
        let flat = build_fixed(&score);
        let warped = build_strip(&score, 1).expect("warped builds");

        let widths: Vec<f32> = warped
            .measures
            .iter()
            .map(|box_| box_.x1 - box_.x0)
            .collect();
        for (index, width) in widths.iter().enumerate() {
            assert!(
                (width - 300.0).abs() <= 1.0,
                "measure {index} lands one cell: {width}"
            );
        }
        assert!(
            (widths[1] - widths[0]).abs() <= 1.0,
            "the under-walked bar matches its neighbours: {} vs {}",
            widths[1],
            widths[0]
        );
        // The fixed point: this page already printed uniform bars (its
        // last barline is clipped one pixel by the page edge), so the
        // warp only rounds that edge to the shared cell — no drifting
        // resample of every bar.
        for (warped_box, flat_box) in warped.measures.iter().zip(&flat.measures) {
            assert!(
                (warped_box.x0 - flat_box.x0).abs() < 0.01
                    && (warped_box.x1 - flat_box.x1).abs() <= 1.5,
                "printed-even bars stay on their print: {}..{} vs {}..{}",
                warped_box.x0,
                warped_box.x1,
                flat_box.x0,
                flat_box.x1
            );
        }
        assert_eq!(
            warped.measures[0].x0,
            2.0 * MARGIN as f32 + 20.0,
            "the lead-in keeps its width"
        );
    }

    #[test]
    fn consecutive_systems_butt_without_a_paper_margin() {
        // Two systems cropped tight to their staves. The next band
        // starts on the previous band's trailing pad instead of after
        // a MARGIN of blank paper: only band 1's own printed lead-in
        // (page 0..20) sits between band 0's last barline and band 1's
        // first measure box — 20 px, less than one paper margin. The
        // strip ends one MARGIN past the final box, nothing between.
        let score = score_with_page(canvas_page(two_system_canvas()), Vec::new(), 4);
        let strip = build_fixed(&score);
        let seam = strip.measures[2].x0 - strip.measures[1].x1;
        assert_eq!(seam, 20.0, "only band 1's printed lead-in crosses the seam");
        assert!(
            seam < MARGIN as f32,
            "no inter-band paper margin: {seam} px"
        );
        assert_eq!(
            strip.width as f32,
            strip.measures[3].x1 + MARGIN as f32,
            "one trailing margin after the last system"
        );
    }

    #[test]
    fn the_warp_moves_spots_heads_and_pixels_with_the_ink() {
        let score = uneven_measures();
        let flat = build_fixed(&score);
        let warped = build_strip(&score, 1).expect("warped builds");

        let spot = warped.notes[0].as_ref().expect("placed");
        assert_eq!(spot.origin, NoteSpotOrigin::HeadInk);
        // Half a measure in stays half a measure in: the head prints
        // at page 170, the middle of measure 0's 300 px — the warp
        // keeps that fraction of the re-laid box (68 + 0.5·200).
        assert!(
            (spot.x - 168.0).abs() < 1.5,
            "spot rides its box: {}",
            spot.x
        );
        // Exact head pixels survive the resample 1:1, still inside
        // their measure, still in row-major order (y never moves, the
        // monotone map preserves within-row order).
        let flat_spot = flat.notes[0].as_ref().expect("flat placed");
        assert_eq!(
            spot.pixels.len(),
            flat_spot.pixels.len(),
            "no head pixel lost or invented"
        );
        let min_x = spot.pixels.iter().map(|(x, _)| *x).min().unwrap();
        let max_x = spot.pixels.iter().map(|(x, _)| *x).max().unwrap();
        assert!(
            min_x as f32 >= warped.measures[0].x0 && max_x as f32 <= warped.measures[0].x1,
            "pixels stay inside their re-laid measure"
        );
        assert!(
            spot.pixels
                .windows(2)
                .all(|w| (w[0].1, w[0].0) <= (w[1].1, w[1].0)),
            "pixels stay row-major sorted"
        );
        // The detected head lives in the same warped coordinates.
        assert!((warped.heads[0].cx - spot.x).abs() < 1.5);
        assert_eq!(warped.heads[0].pixels.len(), flat.heads[0].pixels.len());
        // The highlight box rides the glyph, and glyph ink keeps its
        // exact width through the warp — the box must not stretch or
        // squeeze with the measure.
        assert!(
            (spot.half_w - flat_spot.half_w).abs() < 0.01,
            "half_w survives the warp: {} vs {}",
            spot.half_w,
            flat_spot.half_w
        );
        let flat_min = flat_spot.pixels.iter().map(|(x, _)| *x).min().unwrap();
        let flat_max = flat_spot.pixels.iter().map(|(x, _)| *x).max().unwrap();
        assert!(
            ((max_x - min_x) - (flat_max - flat_min)).abs() <= 1,
            "the notehead itself keeps its engraved width"
        );
    }

    #[test]
    fn uniform_measures_is_a_fixed_point_when_engraving_is_already_even() {
        // Equal durations over equal prints (200 px each): the
        // median rate IS the print, every target equals its box, and
        // the warp is the identity — a strip that already reads as
        // one continuous line is copied untouched.
        let span = |measure: u32| MeasureSpan {
            measure,
            start_time: f64::from(measure) * 4.0,
            duration: 4.0,
            length_q: 4.0,
        };
        let score = TranscribedScore {
            notes: Vec::new(),
            sheet: Vec::new(),
            pages: vec![PageTranscription {
                glyphs: Vec::new(),
                title: None,
                image: Some(barline_page(&[20.0, 220.0, 420.0])),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: vec![span(0), span(1)],
            }],
            measures: vec![span(0), span(1)],
            staves_per_system: 1,
        };
        let flat = build_fixed(&score);
        let warped = build_strip(&score, 1).expect("warped builds");
        assert_eq!(warped.width, flat.width, "the canvas keeps its width");
        for (warped_box, flat_box) in warped.measures.iter().zip(&flat.measures) {
            assert!(
                (warped_box.x0 - flat_box.x0).abs() < 0.01
                    && (warped_box.x1 - flat_box.x1).abs() < 0.01,
                "box untouched: {} vs {}",
                warped_box.x0,
                flat_box.x0
            );
        }
    }

    #[test]
    fn a_merged_two_box_measure_keeps_one_cell_per_printed_bar() {
        // A span that claims two printed boxes (a 4q measure merged
        // from two engraved 2q bars — the medley's M51 shape) lasts
        // 4 seconds against the 3 s meter, so its ratio 1.33 rounds
        // to a single cell. The warp must not split that one cell
        // across the two boxes — that was the half-width scrunched
        // bar — but give each printed box its own full cell, the same
        // width the neighbor 3 s measures draw.
        let span = |measure: u32, start_time: f64, duration: f64, length_q: f32| MeasureSpan {
            measure,
            start_time,
            duration,
            length_q,
        };
        let spans = vec![
            span(0, 0.0, 4.0, 4.0),
            span(1, 4.0, 3.0, 2.0),
            span(2, 7.0, 3.0, 2.0),
        ];
        let score = TranscribedScore {
            notes: Vec::new(),
            sheet: Vec::new(),
            pages: vec![PageTranscription {
                glyphs: Vec::new(),
                title: None,
                image: Some(barline_page(&[20.0, 160.0, 300.0, 440.0, 580.0])),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: spans.clone(),
            }],
            measures: spans,
            staves_per_system: 1,
        };
        let warped = build_strip(&score, 1).expect("warped builds");

        // measure 0 prints two boxes; both land a full cell wide,
        // equal to measures 1 and 2's single cells.
        assert_eq!(
            warped.measures.len(),
            4,
            "two boxes for measure 0, one each"
        );
        assert_eq!(warped.measures[0].measure, 0);
        assert_eq!(warped.measures[1].measure, 0);
        assert_eq!(warped.measures[2].measure, 1);
        assert_eq!(warped.measures[3].measure, 2);
        let cells: Vec<f32> = warped
            .measures
            .iter()
            .map(|box_| box_.x1 - box_.x0)
            .collect();
        for (index, width) in cells.iter().enumerate() {
            assert!(
                (width - cells[2]).abs() < 1.0,
                "box {index} is one uniform cell, not half of one: {width}"
            );
        }
        // The boxes stay contiguous at their barlines.
        for pair in warped.measures.windows(2) {
            assert_eq!(pair[1].x0, pair[0].x1, "boxes meet at their barline");
        }
    }

    /// Two filled heads a second apart — side by side, touching, the
    /// engraving every adjacent-note chord prints.
    fn seconds_canvas() -> RgbaImage {
        let mut canvas = RgbaImage::from_pixel(200, 100, Rgba([255, 255, 255, 255]));
        // space = 12 px: a head is ~1.3 × 1.0 spaces.
        fill_ellipse(&mut canvas, 100.0, 50.0, 8.0, 6.0); // the mate
        fill_ellipse(&mut canvas, 113.0, 56.0, 8.0, 6.0); // the second, beside it
        canvas
    }

    #[test]
    fn force_gathers_recentre_on_their_ink() {
        // The gather is asked to look at one point but must report
        // where the ink actually is: a member completed at its mate's
        // column while its own head prints half a head to the side
        // would otherwise carry its mate's centre, and the two
        // highlights coincide — the second head reads lit while dark.
        let mut canvas = RgbaImage::from_pixel(200, 100, Rgba([255, 255, 255, 255]));
        fill_ellipse(&mut canvas, 113.0, 56.0, 8.0, 6.0); // the member's head
                                                          // Gather requested off the head (as completion does — at the
                                                          // mate's column), with the whole head inside the ellipse: the
                                                          // reported centre must follow the ink, not the request.
        let forced = chord_force_ink(&canvas, 110.0, 56.0, 12.0);
        assert!(
            !forced.pixels.is_empty(),
            "the member's head is within the gather's reach"
        );
        assert!(
            (forced.x - 113.0).abs() < 2.0,
            "centre follows the ink, not the request: {}",
            forced.x
        );
        assert!(
            (forced.y - 56.0).abs() < 2.0,
            "the centre sits on the head's row: {}",
            forced.y
        );
    }

    #[test]
    fn a_second_beside_its_mate_probes_for_its_own_head() {
        // A gather that came back empty — or on the mate's row — must
        // probe the offsets: the member's head prints beside its mate,
        // and refusing the probe leaves the head dark for the whole
        // chord (the reported "half a chord lights" defect).
        let canvas = seconds_canvas();
        let forced = SnappedSpot {
            x: 100.0,
            y: 50.0,
            half_w: 12.0 * CHORD_HALF_WIDTH_SPACES,
            half_h: 12.0 * CHORD_HALF_HEIGHT_SPACES,
            pixels: Vec::new(),
        };
        let completed = probe_second_head(forced, 100.0, 50.0, 56.0, 12.0, &canvas);
        assert!(!completed.pixels.is_empty(), "the probe found the head");
        assert!(
            (completed.x - 113.0).abs() < 6.0,
            "the probe sits on the member's own head, not the mate: {}",
            completed.x
        );
        // And a gather already at the member's row is kept as-is.
        let good = chord_force_ink(&canvas, 113.0, 56.0, 12.0);
        let kept = probe_second_head(
            SnappedSpot {
                x: good.x,
                y: good.y,
                half_w: good.half_w,
                half_h: good.half_h,
                pixels: good.pixels.clone(),
            },
            100.0,
            50.0,
            56.0,
            12.0,
            &canvas,
        );
        assert!(
            (kept.x - good.x).abs() < 1e-4 && kept.pixels.len() == good.pixels.len(),
            "a gather at the member's row needs no probe"
        );
    }

    #[test]
    fn text_erase_grows_through_descenders_but_not_into_notation() {
        let (width, height) = (300_u32, 100_u32);
        let mut rows = vec![255_u8; (width * height * 4) as usize];
        let mut fill = |x0: usize, x1: usize, y0: usize, y1: usize| {
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = (y * width as usize + x) * 4;
                    rows[p] = 20;
                    rows[p + 1] = 20;
                    rows[p + 2] = 20;
                }
            }
        };
        // Two word runs of letter strokes whose bounding span also
        // covers notation.
        for x in [10_usize, 20, 30, 40, 220, 230, 240, 250] {
            fill(x, x + 3, 15, 25);
        }
        // Descender below the left word, connected to a letter stroke.
        fill(20, 23, 25, 31);
        // Notation inside the text line's min..max span but at another
        // x, starting below the body.
        fill(150, 153, 30, 80);

        erase_text_lines(&mut rows, width, height, 0, 60, 2, 0.5, 20.0, true);

        let dark = |x: usize, y: usize| -> bool {
            let p = (y * width as usize + x) * 4;
            (u32::from(rows[p]) + u32::from(rows[p + 1]) + u32::from(rows[p + 2])) / 3 < 150
        };
        assert!(!dark(20, 18), "text body is erased");
        assert!(!dark(21, 27), "the descender under the text is erased too");
        assert!(dark(151, 35), "notation under the text's span survives");
        assert!(dark(151, 45), "notation further down survives");
    }

    #[test]
    fn text_erase_clears_a_credit_just_above_the_staff() {
        // A credit can print barely half a staff space above the top
        // line ("Arr. JASON TONIOLI" sat 1.2 spaces up, straddling the
        // old 2.8-space scan cutoff). The whole line must clear, not
        // just the part inside a fixed scan band.
        let (width, height) = (300_u32, 100_u32);
        let mut rows = vec![255_u8; (width * height * 4) as usize];
        let mut fill = |x0: usize, x1: usize, y0: usize, y1: usize| {
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = (y * width as usize + x) * 4;
                    rows[p] = 20;
                    rows[p + 1] = 20;
                    rows[p + 2] = 20;
                }
            }
        };
        for x in [40_usize, 55, 70, 85, 100, 115, 130, 145] {
            fill(x, x + 3, 75, 90);
        }
        erase_text_lines(&mut rows, width, height, 0, 100, 3, 0.2, 20.0, true);
        let dark = |x: usize, y: usize| -> bool {
            let p = (y * width as usize + x) * 4;
            (u32::from(rows[p]) + u32::from(rows[p + 1]) + u32::from(rows[p + 2])) / 3 < 150
        };
        for y in 75..90 {
            assert!(!dark(41, y), "credit row {y} is erased");
            assert!(!dark(146, y), "credit row {y} at the right edge is erased");
        }
    }

    #[test]
    fn text_erase_keeps_a_stem_running_through_the_text_rows() {
        // A low note's stem passes vertically through the text line's
        // rows right beside the first letter ("8vb Left Hand"). The
        // tall stem must survive while the letter glyphs clear.
        let (width, height) = (300_u32, 100_u32);
        let mut rows = vec![255_u8; (width * height * 4) as usize];
        let mut fill = |x0: usize, x1: usize, y0: usize, y1: usize| {
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = (y * width as usize + x) * 4;
                    rows[p] = 20;
                    rows[p + 1] = 20;
                    rows[p + 2] = 20;
                }
            }
        };
        // Text body: two word runs of letter strokes.
        for x in [80_usize, 90, 100, 110, 160, 170, 180, 190, 200, 210, 220] {
            fill(x, x + 3, 40, 55);
        }
        // Note stem two pixels wide, running from above the staff to
        // below the text, touching the text's row range.
        fill(70, 72, 5, 90);

        erase_text_lines(&mut rows, width, height, 0, 100, 2, 0.2, 20.0, false);

        let dark = |x: usize, y: usize| -> bool {
            let p = (y * width as usize + x) * 4;
            (u32::from(rows[p]) + u32::from(rows[p + 1]) + u32::from(rows[p + 2])) / 3 < 150
        };
        assert!(dark(71, 10), "the stem above the text survives");
        assert!(dark(71, 45), "the stem through the text rows survives");
        assert!(dark(71, 85), "the stem below the text survives");
        assert!(!dark(90, 45), "the text body is erased");
        assert!(!dark(200, 45), "the second word is erased");
    }

    #[test]
    fn split_two_humps_keeps_full_heads_and_refuses_a_glyph_sliver() {
        // A fused chord pair (two solid heads stacked 0.9 spaces apart)
        // has a clear valley and each half is a full head, so it splits.
        let space = 10.0_f32;
        let mut pair: Vec<(i32, i32)> = Vec::new();
        for (cy, rx, ry) in [(20.0_f32, 6.5_f32, 4.5_f32), (29.0, 6.5, 4.5)] {
            for y in 0..40 {
                for x in 0..20 {
                    let dx = (x as f32 - cy * 0.0 - 10.0) / rx;
                    let dy = (y as f32 - cy) / ry;
                    if dx * dx + dy * dy <= 1.0 {
                        pair.push((x, y));
                    }
                }
            }
        }
        pair.sort_unstable();
        pair.dedup();
        let (top, bottom) =
            split_two_humps(&pair, space).expect("two full fused heads should split");
        assert!(!top.is_empty() && !bottom.is_empty());
        assert!(top
            .iter()
            .all(|&(_, y)| y < bottom.iter().map(|&(_, y)| y).min().unwrap()));

        // A time-signature "2/4" counter stack: the upper lobe is a full
        // head but the lower lobe is a 0.6-space sliver — must be refused
        // as one tall element, not split into a ghost pair.
        let mut digit: Vec<(i32, i32)> = Vec::new();
        for y in 0..40 {
            for x in 0..20 {
                let dx = (x as f32 - 10.0) / 6.0;
                let dy1 = (y as f32 - 16.0) / 5.0;
                let dy2 = (y as f32 - 27.0) / 2.9;
                if dx * dx + dy1 * dy1 <= 1.0 || dx * dx + dy2 * dy2 <= 1.0 {
                    digit.push((x, y));
                }
            }
        }
        digit.sort_unstable();
        digit.dedup();
        assert!(
            split_two_humps(&digit, space).is_none(),
            "a 0.6-space lower sliver must not pass as a second head"
        );
    }
    fn test_glyph(left: f32, top: f32, right: f32, bottom: f32, symbol: char) -> PageGlyph {
        PageGlyph {
            x: (left + right) * 0.5,
            y: (top + bottom) * 0.5,
            left,
            top,
            right,
            bottom,
            font: "AAAAAB+Maestro".into(),
            symbol,
        }
    }

    #[test]
    fn glyph_header_info_keeps_the_first_notes_accidental_with_the_music() {
        let system = System {
            staves: vec![crate::detect::Staff {
                lines: [100.0, 110.0, 120.0, 130.0, 140.0],
                space: 10.0,
            }],
            barlines: vec![20.0, 400.0],
            band_top: 50.0,
            band_bottom: 190.0,
            staff_height: 40.0,
        };
        let glyphs = vec![
            // Treble clef, wide and tall at the left edge.
            test_glyph(30.0, 75.0, 56.0, 165.0, '&'),
            // Time signature 4/4, stacked narrow digits at one x column.
            test_glyph(65.0, 98.0, 82.0, 119.0, '4'),
            test_glyph(65.0, 120.0, 82.0, 141.0, '4'),
            // The first chord's sharp sits right beside the notehead.
            test_glyph(105.0, 112.0, 115.0, 134.0, '#'),
            test_glyph(118.0, 115.0, 132.0, 125.0, 'œ'),
        ];
        let info = glyph_header_info(&glyphs, &system).expect("header located");
        assert!(
            (info.dropped_right - 56.0).abs() < 0.01,
            "clef/key right only: {}",
            info.dropped_right
        );
        assert!(
            (info.full_right - 82.0).abs() < 0.01,
            "time signature kept in the full header: {}",
            info.full_right
        );
        assert!(
            (info.time_signature_left.unwrap() - 65.0).abs() < 0.01,
            "time signature left edge: {:?}",
            info.time_signature_left
        );
    }

    #[test]
    fn smufl_key_signature_flats_are_part_of_the_dropped_header() {
        // Bravura maps accidentals to Private Use Area code points
        // (U+E260 flat, U+E261 natural, U+E262 sharp), not the ASCII
        // 'b'/'#' a legacy font exposes. A repeated continuation-system
        // header must still drop its key-signature flats, not only its
        // clef.
        let system = System {
            staves: vec![crate::detect::Staff {
                lines: [100.0, 110.0, 120.0, 130.0, 140.0],
                space: 10.0,
            }],
            barlines: vec![20.0, 400.0],
            band_top: 50.0,
            band_bottom: 190.0,
            staff_height: 40.0,
        };
        let glyphs = vec![
            test_glyph(30.0, 75.0, 56.0, 165.0, '\u{e050}'),
            test_glyph(64.0, 106.0, 73.0, 130.0, '\u{e260}'),
            test_glyph(78.0, 102.0, 87.0, 126.0, '\u{e260}'),
            test_glyph(92.0, 106.0, 101.0, 130.0, '\u{e260}'),
            test_glyph(130.0, 115.0, 144.0, 125.0, '\u{f4be}'),
        ];
        let info = glyph_header_info(&glyphs, &system).expect("header located");
        assert!(
            (info.dropped_right - 101.0).abs() < 0.01,
            "key-signature flats belong to the dropped header, got {}",
            info.dropped_right
        );
    }

    #[test]
    fn system_has_trailing_time_signature_finds_a_courtesy_meter() {
        let system = System {
            staves: vec![crate::detect::Staff {
                lines: [100.0, 110.0, 120.0, 130.0, 140.0],
                space: 10.0,
            }],
            barlines: vec![20.0, 400.0],
            band_top: 50.0,
            band_bottom: 190.0,
            staff_height: 40.0,
        };
        // A courtesy meter printed after the last barline (outside the
        // measure box), as engravers do at a system break.
        let glyphs = vec![
            test_glyph(408.0, 98.0, 424.0, 119.0, '3'),
            test_glyph(408.0, 120.0, 424.0, 141.0, '4'),
        ];
        assert!(system_has_trailing_time_signature(&glyphs, &system));
    }

    #[test]
    fn glyph_header_cut_never_slices_lyrics_or_the_first_accidental() {
        // Second system opens with a clef, then a lyric syllable and the
        // first chord's accidental start left of the notehead. The cut
        // must land in the white gap after the clef, before both.
        let mut canvas = two_system_canvas();
        // Clef ink (cols 23..37), as in the other stitching fixtures.
        fill_ellipse(&mut canvas, 30.0, 270.0, 7.0, 16.0);
        // First-note accidental ink (page cols 90..96, rows 256..272).
        for x in 90..=96 {
            for y in 256..=272 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
        // Lyric text ink under the staff (page cols 80..86, rows 300..312).
        for x in 80..=86 {
            for y in 300..=312 {
                canvas.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
        fill_ellipse(&mut canvas, 106.0, 50.0, 6.0, 4.0);
        fill_ellipse(&mut canvas, 106.0, 290.0, 6.0, 4.0);
        let mut score = score_with_page(
            canvas_page(canvas),
            vec![meta(0, 0.0, 4.0, 0), meta(2, 1.8614, 4.0, 0)],
            4,
        );
        score.pages[0].glyphs = vec![
            test_glyph(21.0, 242.0, 39.0, 294.0, '&'),
            test_glyph(88.0, 256.0, 96.0, 272.0, '#'),
            test_glyph(100.0, 280.0, 116.0, 294.0, 'œ'),
        ];
        let strip = build_fixed(&score);
        let band1_offset = strip
            .measures
            .iter()
            .find(|box_| box_.measure == 2)
            .expect("band 1 measure box")
            .x0;
        let cut1 = strip.notes[1].as_ref().expect("band 1 note placed");
        assert_eq!(cut1.origin, NoteSpotOrigin::HeadInk);
        let sx = scale_of(&strip, 106.0);
        let cut_page = 106.0 - (cut1.x - band1_offset) / sx;
        assert!(
            cut_page > 39.0 && cut_page < 80.0,
            "cut lands after the clef and before lyric/accidental: {cut_page}"
        );
        // The lyric ink survived the crop: dark pixels exist in the band
        // where page column 83 maps.
        let lyric_x = (band1_offset + (83.0 - cut_page) * sx).round() as i64;
        let mut lyric_found = false;
        for x in (lyric_x - 3)..=(lyric_x + 3) {
            if x < 0 || x as u32 >= strip.width {
                continue;
            }
            if (0..strip.height).any(|y| {
                let index = (y as usize * strip.width as usize + x as usize) * 4;
                strip.rgba[index] < 100
            }) {
                lyric_found = true;
                break;
            }
        }
        assert!(lyric_found, "lyric text must stay in the cropped band");
        let accidental_x = (band1_offset + (93.0 - cut_page) * sx).round() as i64;
        let accidental_found = ((accidental_x - 3)..=(accidental_x + 3)).any(|x| {
            x >= 0
                && (x as u32) < strip.width
                && (0..strip.height).any(|y| {
                    let index = (y as usize * strip.width as usize + x as usize) * 4;
                    strip.rgba[index] < 100
                })
        });
        assert!(
            accidental_found,
            "first chord accidental stays with the music"
        );
    }

    #[test]
    fn crop_to_measures_restores_the_opening_header() {
        let width = 220_u32;
        let height = 20_u32;
        let mut rgba = vec![255_u8; width as usize * height as usize * 4];
        // Distinct ink in the old measure 0 and the kept measure 1.
        for (x, _) in [(60_u32, 5_usize), (150, 5)] {
            let index = (5 * width as usize + x as usize) * 4;
            rgba[index] = 0;
            rgba[index + 1] = 0;
            rgba[index + 2] = 0;
        }
        let mut header_rgba = vec![255_u8; 30 * height as usize * 4];
        let header_pixel = (5 * 30 + 5) * 4;
        header_rgba[header_pixel] = 0;
        header_rgba[header_pixel + 1] = 0;
        header_rgba[header_pixel + 2] = 0;
        let mut strip = SheetStrip {
            rgba,
            width,
            height,
            measures: vec![
                MeasureBox {
                    measure: 0,
                    x0: 20.0,
                    x1: 100.0,
                    score_start: 0.0,
                    score_end: 4.0,
                    band: 0,
                },
                MeasureBox {
                    measure: 1,
                    x0: 100.0,
                    x1: 200.0,
                    score_start: 4.0,
                    score_end: 8.0,
                    band: 0,
                },
            ],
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
            staff_rows: Vec::new(),
            note_space: Vec::new(),
            sliced_bands: Vec::new(),
            band_headers: vec![Some(BandHeader {
                rgba: header_rgba,
                width: 30,
                cut: false,
            })],
        };
        assert!(strip.crop_to_measures(&[1]));
        let header_cols = 2 * MARGIN + 30;
        assert_eq!(strip.width, header_cols + 120);
        assert_eq!(strip.measures.len(), 1);
        assert_eq!(strip.measures[0].measure, 1);
        assert!((strip.measures[0].x0 - header_cols as f32).abs() < 0.01);
        assert!((strip.measures[0].x1 - (header_cols + 100) as f32).abs() < 0.01);
        let dark = |strip: &SheetStrip, x: u32, y: u32| {
            let index = (y as usize * strip.width as usize + x as usize) * 4;
            strip.rgba[index] < 100
        };
        assert!(
            dark(&strip, MARGIN * 2 + 5, 5),
            "restored header pixels sit after the paper margin"
        );
        assert!(
            dark(&strip, header_cols + 50, 5),
            "kept measure content shifted after the header"
        );
        assert!(
            !dark(&strip, header_cols + 50 - 110, 5),
            "omitted measure 0 ink is gone"
        );
        assert!(strip.band_headers.is_empty());
    }
}
