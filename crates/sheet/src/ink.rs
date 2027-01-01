//! Ink-object extraction: the engraved page as discrete components.
//!
//! The strip is a picture of ink, but highlights need to own exact
//! pixels, not a predicted box. This module turns a band of strip
//! pixels into connected [`InkObject`]s: dark runs wider than a beam
//! or taller than a stem (staff lines, barlines, long stems) are
//! erased, the gaps their removal cut through real note ink are
//! bridged back, and what remains is flood-filled into components —
//! each carrying every pixel it covers, so a recolor that iterates an
//! object's pixel list paints the note and nothing else.
//!
//! The notehead snap (strip.rs) runs this same pipeline over a small
//! window around one predicted position; [`extract_objects`] runs it
//! once per whole band for the global object map notehead detection
//! matches against.

use image::RgbaImage;

/// Channel average below which a pixel counts as ink.
pub(crate) const INK_AVERAGE: i32 = 150;
/// Channel average below which a pixel counts as antialiasing gray
/// — the partial-ink fringe around strokes. Hole-finding seals
/// these as ink; everything else keeps the strict mask.
pub(crate) const WEAK_AVERAGE: i32 = 210;
/// Dark runs wider than this many staff spaces are horizontal line
/// ink (staff lines, long beams).
pub(crate) const LINE_RUN_WIDTH_SPACES: f32 = 3.0;
/// Dark runs taller than this many staff spaces are vertical line
/// ink (barlines, stems).
pub(crate) const LINE_RUN_HEIGHT_SPACES: f32 = 2.5;

/// One connected component of surviving ink.
#[derive(Debug, Clone, PartialEq)]
pub struct InkObject {
    /// Bounding box, strip pixels (inclusive).
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    /// Every ink pixel of the object, `(x, y)` in strip coordinates —
    /// the exact membership an ink-true recolor iterates.
    pub pixels: Vec<(i32, i32)>,
}

impl InkObject {
    /// Object width, px.
    pub fn width(&self) -> f32 {
        (self.x1 - self.x0 + 1) as f32
    }

    /// Object height, px.
    pub fn height(&self) -> f32 {
        (self.y1 - self.y0 + 1) as f32
    }

    /// Mean of the object's pixels (bbox centre when somehow empty).
    pub fn centroid(&self) -> (f32, f32) {
        if self.pixels.is_empty() {
            return (
                (self.x0 + self.x1) as f32 * 0.5,
                (self.y0 + self.y1) as f32 * 0.5,
            );
        }
        let (mut sum_x, mut sum_y) = (0.0_f32, 0.0_f32);
        for (x, y) in &self.pixels {
            sum_x += *x as f32;
            sum_y += *y as f32;
        }
        let n = self.pixels.len() as f32;
        (sum_x / n, sum_y / n)
    }
}

/// What kind of notehead a detected head is — hollow rings (whole
/// and half notes) light differently from solid heads (quarter and
/// shorter) when the seasonal head-replacement feature lands, and
/// the kinds sanity-check the detector against the score's note
/// types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadKind {
    /// Solid notehead, found by erosion: a head-sized elliptical
    /// core of ink survives only inside a solid head.
    Filled,
    /// Ring notehead, found by its enclosed white hole.
    Hollow,
}

/// One notehead detected directly from ink — placement ground truth
/// that no OMR pitch error can displace.
#[derive(Debug, Clone, PartialEq)]
pub struct Head {
    /// Index into the same band's [`InkObject`] list: the ink this
    /// head's pixels belong to.
    pub object_index: usize,
    /// The head's own ink: the object's pixels within a head-scale
    /// window around the evidence (core or hole). An object can host
    /// several heads — beamed groups, fused seconds, tied rings — and
    /// a recolor must paint one note's head, not its neighbours'.
    /// Canvas pixels.
    pub pixels: Vec<(i32, i32)>,
    /// Head centre, canvas pixels.
    pub cx: f32,
    /// Head centre, canvas pixels.
    pub cy: f32,
    pub kind: HeadKind,
    /// Set when the strip matcher paired this exact head to a score
    /// note, or when a tied continuation head was claimed by its
    /// merged note's start-head highlight. Contrast with spot-ellipse
    /// overlap: a head may sit inside a neighbour's half-size box (a
    /// fused-second head 8 px away rides its mate's tall window) while
    /// remaining unclaimed — the being claimed test downstream is "was
    /// this head matched", not "is it near a spot".
    pub matched: bool,
}

/// Why a filled-head erosion core did not become a head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreReject {
    /// Core pixel count below the element-scaled floor.
    TooSmall,
    /// Core wider than 0.8 space (the bass clef's curl).
    TooWide,
    /// Less than half as tall as wide (a whole rest's slab).
    Slab,
    /// Taller than 1.3 spaces (symbol fragments, text junctions).
    TooTall,
    /// Centroid inside the clef/key/time zone.
    ClefZone,
    /// Centroid outside every staff's ±3-space band.
    OffStaff,
    /// Centroid between the staff's diatonic rows — a flag loop or
    /// other enclosed gap, not a notehead (real heads sit on a line or
    /// space, ledger rows included).
    OffGrid,
    /// The head-scale ink window is markedly taller than wide.
    WindowTooTall,
    /// The ink window is too sparse to be a filled notehead — a flag
    /// crown or other curved stroke whose erosion core fits inside a
    /// notehead-scale window but whose ink is mostly empty.
    SparseWindow,
}

/// A filled-head erosion core that did not become a head, with the
/// gate that rejected it — the fusion diagnostic. A real notehead
/// merged into a beam or a neighbouring head loses here while its
/// mates pass, and the only downstream trace is a note that never
/// lights; this names the gate so a too-strict one can be found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RejectedCore {
    /// Core centroid, region pixels.
    pub cx: f32,
    /// Core centroid, region pixels.
    pub cy: f32,
    /// Core bounding-box width, px.
    pub core_w: i32,
    /// Core bounding-box height, px.
    pub core_h: i32,
    /// Core pixel count.
    pub area: usize,
    /// The gate that rejected it.
    pub reason: CoreReject,
}

/// Erosion element radii, in staff spaces. A notehead is ~1.3 × 1.0
/// spaces but *slanted* — its dark span shifts several pixels between
/// top and bottom rows — so the largest axis-aligned region every row
/// shares is only ~0.8 × 0.6 spaces. The element must fit inside that
/// shared region with margin, or no core survives any real head; it
/// must still exceed stems (⅓ space wide), ring walls (~¼ space), and
/// line stubs, which it does.
const ERODE_RX_SPACES: f32 = 0.37;
const ERODE_RY_SPACES: f32 = 0.24;
/// Hole-area gate, in staff spaces squared: below the lower bound
/// are the slivers accidentals and crossed strokes enclose; above
/// the upper bound are gaps between symbols, not holes.
const HOLE_MIN_AREA_SPACES2: f32 = 0.06;
const HOLE_MAX_AREA_SPACES2: f32 = 1.5;
/// Hole-scale gates, in staff spaces — measured on the hole itself,
/// never on the object that walls it in: rings fuse with ties, slur
/// arcs, and ledger lines into objects far larger than ring scale,
/// and a ring whose ledger lines make it half a space taller than a
/// ring would be rejected on object bounds while its hole sits right
/// there. Hole width, then height: a ring's counter is wider than
/// tall; a natural sign's counter is taller than wide and dies on
/// aspect, a sharp's counters die on area.
const HOLE_MIN_WIDTH_SPACES: f32 = 0.25;
/// Width runs to 1.2 spaces: a ring's counter measures ~0.7 space at
/// large-space bands but ~1.05 at small-space ones (same counter
/// area, boxier render), and the gate must span both. The whites
/// this admits beyond rings — slivers between a wall and the next
/// staff line — run 1.8 spaces and wider, and still fail here.
const HOLE_MAX_WIDTH_SPACES: f32 = 1.2;
const HOLE_MIN_HEIGHT_SPACES: f32 = 0.15;
/// Height runs loose (0.85, not the ~0.55 a ring's counter measures
/// at large spaces): on small-space bands a ring sitting in a space
/// between staff lines keeps its full interior uncrossed — measured
/// 0.73 space tall on this score — while naturals, the shape a loose
/// height would admit, die on the h ≤ w aspect and the
/// rising-stroke check instead.
const HOLE_MAX_HEIGHT_SPACES: f32 = 0.85;

/// One canvas region to scan: origin and size, canvas pixels.
pub(crate) struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// The three masks one region scan keeps: the working mask after
/// line erasure and bridging (components read it), the pre-erasure
/// strict mask (holes read it — erasure would let an on-line ring's
/// interior leak), and the antialiasing fringe (hole-finding seals
/// it as ink so a hairline ring wall cannot leak sideways).
pub(crate) struct Masks {
    ink: Vec<bool>,
    original: Vec<bool>,
    weak: Vec<bool>,
    /// Mask dimensions: `h` rows of `w` cells.
    w: usize,
    h: usize,
}

/// The extraction pipeline over one canvas region: dark mask, line
/// erasure, bridging, components — plus notehead detection over the
/// surviving objects. `staff_rows` are the staff line rows in canvas
/// pixels (position gate for heads; empty skips the gate);
/// `clef_zone` is that zone's right edge in the same coordinates.
/// Everything comes back in canvas coordinates.
pub(crate) fn extract_objects(
    canvas: &RgbaImage,
    region: Region,
    space: f32,
    staff_rows: &[f32],
    clef_zone: f32,
) -> (Vec<InkObject>, Vec<Head>) {
    let (objects, heads, _) =
        extract_objects_with_rejects(canvas, region, space, staff_rows, clef_zone);
    (objects, heads)
}

/// [`extract_objects`] plus rejected cores — see
/// [`detect_heads_with_rejects`]. Rejected-core coordinates, like the
/// heads', are translated out of window-local pixels.
pub(crate) fn extract_objects_with_rejects(
    canvas: &RgbaImage,
    region: Region,
    space: f32,
    staff_rows: &[f32],
    clef_zone: f32,
) -> (Vec<InkObject>, Vec<Head>, Vec<RejectedCore>) {
    let Region { x: x0, y: y0, w, h } = region;
    let (original, weak) = dark_mask(canvas, x0, y0, w, h);
    let mut ink = original.clone();
    let erased = erase_line_runs(&mut ink, w as usize, h as usize, space);
    bridge_erased(&mut ink, &erased, w as usize, h as usize, space);
    let (mut objects, owner) = components(&ink, w as usize, h as usize, space);
    let (mut heads, mut rejects) = detect_heads_with_rejects(
        &Masks {
            ink,
            original,
            weak,
            w: w as usize,
            h: h as usize,
        },
        space,
        &objects,
        &owner,
        staff_rows,
        // The zone arrives in the caller's coordinates; detection
        // sees window-local ones.
        clef_zone - x0 as f32,
    );
    for object in &mut objects {
        object.x0 += x0 as i32;
        object.y0 += y0 as i32;
        object.x1 += x0 as i32;
        object.y1 += y0 as i32;
        for pixel in &mut object.pixels {
            pixel.0 += x0 as i32;
            pixel.1 += y0 as i32;
        }
    }
    for head in &mut heads {
        head.cx += x0 as f32;
        head.cy += y0 as f32;
        for pixel in &mut head.pixels {
            pixel.0 += x0 as i32;
            pixel.1 += y0 as i32;
        }
    }
    for reject in &mut rejects {
        reject.cx += x0 as f32;
        reject.cy += y0 as f32;
    }
    (objects, heads, rejects)
}

/// Dark mask over a canvas region: channel average below
/// [`INK_AVERAGE`]. The companion `weak` mask is the antialiasing
/// ring around the ink — averages from [`INK_AVERAGE`] up to but
/// not including [`WEAK_AVERAGE`] — which hole-finding seals as ink
/// so a one-pixel rendering gap in a thin ring wall cannot merge a
/// ring's interior with the white beyond it.
pub(crate) fn dark_mask(
    canvas: &RgbaImage,
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
) -> (Vec<bool>, Vec<bool>) {
    let stride = w as usize;
    let mut ink = vec![false; stride * h as usize];
    let mut weak = vec![false; stride * h as usize];
    for (row, wy) in (y0..y0 + h).enumerate() {
        for (col, wx) in (x0..x0 + w).enumerate() {
            let pixel = canvas.get_pixel(wx, wy);
            let average = (i32::from(pixel[0]) + i32::from(pixel[1]) + i32::from(pixel[2])) / 3;
            ink[row * stride + col] = average < INK_AVERAGE;
            weak[row * stride + col] = (INK_AVERAGE..WEAK_AVERAGE).contains(&average);
        }
    }
    (ink, weak)
}

/// Erases line-like ink so staff lines, barlines, stems, and beams
/// can neither chain unrelated symbols together nor drag an
/// object's bounds across the band. Returns which pixels it cleared
/// — [`bridge_erased`] may only restore those, so a ring's hole (the
/// eraser never touched it) cannot be re-inked by a wall flanking it.
pub(crate) fn erase_line_runs(ink: &mut [bool], w: usize, h: usize, space: f32) -> Vec<bool> {
    let mut erased = vec![false; w * h];
    let width_run = (space * LINE_RUN_WIDTH_SPACES).max(1.0) as usize;
    let height_run = (space * LINE_RUN_HEIGHT_SPACES).max(1.0) as usize;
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
                        erased[base + cleared] = true;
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
                        erased[cleared * w + col] = true;
                    }
                }
                run = 0;
            }
        }
    }
    erased
}

/// Re-bridges ink the erasure cut through: an erased pixel restores
/// when, scanning outward along an axis, the first non-erased pixels
/// on both sides are ink — a notehead fused to a line carries its own
/// ink on both faces of the line's erased band. The scan skips only
/// erased pixels, and only for a line's thickness: staff and ledger
/// lines render a few pixels tall, while the other runs the eraser
/// removes (stems, barlines) run for spaces — those must stay erased,
/// and their length is what the skip cap walls off. Pixels with paper
/// just past the band on either side stay erased, so lines still
/// cannot chain objects together, and white pixels the eraser never
/// touched (a ring's hole) cannot be re-inked by a wall flanking it.
///
/// One pass leaves a thick band's rows referencing each other's
/// erasure — a 2-row band deadlocks, each row's both-sides check
/// wanting the other restored first — so iterate to a fixed point.
pub(crate) fn bridge_erased(ink: &mut [bool], erased: &[bool], w: usize, h: usize, space: f32) {
    // How far the scan may skip consecutive erased pixels, in px: a
    // printed line's thickness with headroom.
    let max_skip = ((space * 0.25).ceil() as usize).max(1);
    // Outward scan along one axis: the first non-erased pixel's ink.
    // Returns `None` when the skip cap or the border is hit first.
    fn face(
        ink: &[bool],
        erased: &[bool],
        max_skip: usize,
        mut pos: isize,
        step: isize,
    ) -> Option<bool> {
        for _ in 0..=max_skip {
            pos += step;
            if pos < 0 || pos >= ink.len() as isize {
                return None;
            }
            if !erased[pos as usize] {
                return Some(ink[pos as usize]);
            }
        }
        None
    }
    let stride = w as isize;
    loop {
        let mut restored = false;
        for row in 1..h.saturating_sub(1) {
            for col in 1..w.saturating_sub(1) {
                let index = row * w + col;
                if ink[index] || !erased[index] {
                    continue;
                }
                let vertical = face(ink, erased, max_skip, index as isize, stride)
                    .zip(face(ink, erased, max_skip, index as isize, -stride))
                    .is_some_and(|(a, b)| a && b);
                let horizontal = face(ink, erased, max_skip, index as isize, 1)
                    .zip(face(ink, erased, max_skip, index as isize, -1))
                    .is_some_and(|(a, b)| a && b);
                if vertical || horizontal {
                    ink[index] = true;
                    restored = true;
                }
            }
        }
        if !restored {
            break;
        }
    }
}

/// Whether an object is a line fragment rather than a symbol: wider
/// than a few noteheads or taller than a notehead stack, or thinner
/// than half a space in either direction. Run erasure removes whole
/// lines, but a line crossing another loses a slice and can survive
/// as exactly this shape.
/// Flood-fills the mask into objects (4-neighbour), dropping specks
/// smaller than half a staff space across. Every larger component is
/// kept — beamed groups and tall stacks are legitimate homes for
/// noteheads, so line-like *shapes* are not filtered here (the
/// windowed snap filters them for its nearest-blob contest; the
/// global map classifies instead). Also returns a per-pixel owner
/// map: for each mask pixel, the index of its object in the returned
/// list, or `u32::MAX` for ink that belonged to a dropped speck or
/// no component at all — head detection needs it to attribute eroded
/// cores and hole walls to objects.
pub(crate) fn components(
    ink: &[bool],
    w: usize,
    h: usize,
    space: f32,
) -> (Vec<InkObject>, Vec<u32>) {
    let min_pixels = ((space * 0.5) * (space * 0.5)).max(4.0) as usize;
    let mut seen = vec![false; w * h];
    let mut owner = vec![u32::MAX; w * h];
    let mut objects: Vec<InkObject> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    for seed in 0..w * h {
        if !ink[seed] || seen[seed] {
            continue;
        }
        let mut object = InkObject {
            x0: i32::MAX,
            y0: i32::MAX,
            x1: i32::MIN,
            y1: i32::MIN,
            pixels: Vec::new(),
        };
        stack.clear();
        stack.push(seed);
        seen[seed] = true;
        while let Some(current) = stack.pop() {
            let cx = (current % w) as i32;
            let cy = (current / w) as i32;
            object.x0 = object.x0.min(cx);
            object.y0 = object.y0.min(cy);
            object.x1 = object.x1.max(cx);
            object.y1 = object.y1.max(cy);
            object.pixels.push((cx, cy));
            for (dx, dy) in [(1_i32, 0), (-1, 0), (0, 1), (0, -1)] {
                let nx = cx + dx;
                let ny = cy + dy;
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                let neighbour = (ny as usize) * w + nx as usize;
                if ink[neighbour] && !seen[neighbour] {
                    seen[neighbour] = true;
                    stack.push(neighbour);
                }
            }
        }
        if object.pixels.len() >= min_pixels {
            let index = objects.len() as u32;
            for &(x, y) in &object.pixels {
                owner[(y as usize) * w + x as usize] = index;
            }
            objects.push(object);
        }
    }
    (objects, owner)
}

/// Detects noteheads among the objects, directly from ink.
///
/// Filled heads: erode the erased mask with a notehead-scale
/// ellipse — a solid head keeps a core of survivors, while stems,
/// ring arcs, and line stubs vanish; each surviving core claims its
/// object (via the owner map) and its centroid becomes the head
/// centre. Hollow heads: flood the white pixels of the *pre-erasure*
/// mask from the region border; unreached areas are holes, and a
/// hole of notehead scale is a ring's counter, its centroid the head
/// centre. An object claimed as hollow has its filled heads dropped
/// — bridging can thicken a ring enough to grow a small core, but
/// the hole is the stronger evidence.
///
/// Accidentals are the classic false positives and are gated by
/// shape: a flat's bowl or a sharp's counters sit below a rising
/// stroke longer than half a space, and naturals' counters are
/// taller than wide. Title text and other off-staff ink are gated by
/// position: `staff_rows` (the staff line rows in canvas pixels)
/// must bracket the head centre within ±3 spaces — empty
/// `staff_rows` skips the gate (tests, and callers without staff
/// geometry).
/// Whether a hollow candidate's local ink window really looks like a
/// notehead ring rather than the counter of a time-signature digit or
/// a letter: notehead-sized, mostly ring wall (low fill), with an open
/// centre. Real half/whole heads measure ~1.3 spaces wide, ~1.2 tall,
/// fill <= 0.41 and centre fill <= 0.43 on this book; a time-signature
/// "4" fragment reads fill 0.57/centre 0.52 or is tiny (0.7 spaces).
fn hollow_head_window_ok(pixels: &[(i32, i32)], space: f32) -> bool {
    if pixels.is_empty() {
        return false;
    }
    let (mut min_x, mut min_y, mut max_x, mut max_y) =
        (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for &(x, y) in pixels {
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    let width = (max_x - min_x + 1) as f32;
    let height = (max_y - min_y + 1) as f32;
    if width < space * 0.95 || height < space * 0.70 {
        return false;
    }
    let fill = pixels.len() as f32 / (width * height);
    // A real ring carries substantial wall ink (measured 0.30–0.45 on
    // this book). A thin curved slur/tie arc can enclose a hole whose
    // bounding box fits the head scale but whose wall fill is only
    // 0.18–0.23 — a starved crescent, not a notehead. Keep the floor
    // below every real ring (lowest measured 0.299, false arcs 0.234).
    if !(0.26..=0.86).contains(&fill) {
        return false;
    }
    // A time signature's stacked digits ("2/4") can seal into one tall
    // counter spanning both numerals: notehead-wide but ~1.2× taller
    // than wide and far bulkier than a real ring (fill 0.52 vs a
    // half note's 0.31–0.40; even a stem-fattened ring is taller than
    // wide only at fill ≤ 0.4). Real rings are either wider than tall
    // or thin-walled; a tall, chunky ring is a glyph stack, not a head.
    if height > width * 1.1 && fill > 0.5 {
        return false;
    }
    let box_w = max_x - min_x + 1;
    let box_h = max_y - min_y + 1;
    let cx0 = min_x + box_w / 4;
    let cx1 = max_x - box_w / 4;
    let cy0 = min_y + box_h / 4;
    let cy1 = max_y - box_h / 4;
    let centre_area = ((cx1 - cx0 + 1).max(1) * (cy1 - cy0 + 1).max(1)) as f32;
    let centre_ink = pixels
        .iter()
        .filter(|&&(x, y)| x >= cx0 && x <= cx1 && y >= cy0 && y <= cy1)
        .count() as f32;
    centre_ink / centre_area <= 0.65
}

/// Detects heads in a band's masks: filled heads from erosion-core
/// clusters, hollow heads from enclosed holes. Also returns every
/// filled-head core a gate rejected, with the gate's name — the fusion
/// diagnostic. Coordinates stay in the window-local pixels the masks
/// use.
pub(crate) fn detect_heads_with_rejects(
    masks: &Masks,
    space: f32,
    objects: &[InkObject],
    owner: &[u32],
    staff_rows: &[f32],
    clef_zone: f32,
) -> (Vec<Head>, Vec<RejectedCore>) {
    let w = masks.w;
    let h = masks.h;
    let mut heads: Vec<Head> = Vec::new();
    let mut rejects: Vec<RejectedCore> = Vec::new();
    let mut hollow_claimed = vec![false; objects.len()];

    // Filled heads: erosion survivors. Heads that share an object —
    // a beamed group's heads reconnected by the bridged beam row, a
    // head and its neighbour's stem stub — still keep *disjoint*
    // cores, because a full element fits only inside each head. So
    // cores are grouped by pixel connectivity, never by object: one
    // connected core cluster, one head candidate.
    let offsets = erode_offsets(space);
    let cores = erode_with(&masks.ink, w, h, &offsets);
    // A head's core is the valid-centre region — most of the
    // element's own area. Junk cores (text junctions, clef curls) are
    // tiny slivers. The floor must scale with the element, not with
    // space²: integer truncation of the radii makes small bands'
    // cores a much smaller fraction of space² than large bands'.
    let core_min = (offsets.len() / 8).max(4);
    // The clef zone arrives in detection's own (window-local)
    // coordinates: the first four spaces of every system hold the
    // clefs, key signature, and time signature — ink whose cores and
    // counters pass every shape gate (a clef ball *is* head-scale;
    // a time signature's lobes are counter-scale). No engraved score
    // places a notehead there — clef, key, and meter alone run past
    // five spaces — so heads simply may not live in it.
    let mut cluster_seen = vec![false; w * h];
    let mut stack: Vec<usize> = Vec::new();
    for seed in 0..w * h {
        if !cores[seed] || cluster_seen[seed] {
            continue;
        }
        let mut cluster: Vec<(i32, i32)> = Vec::new();
        let (mut sum_x, mut sum_y) = (0.0_f32, 0.0_f32);
        stack.clear();
        stack.push(seed);
        cluster_seen[seed] = true;
        while let Some(current) = stack.pop() {
            let cx = (current % w) as i32;
            let cy = (current / w) as i32;
            cluster.push((cx, cy));
            sum_x += cx as f32;
            sum_y += cy as f32;
            for (dx, dy) in [(1_i32, 0), (-1, 0), (0, 1), (0, -1)] {
                let nx = cx + dx;
                let ny = cy + dy;
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                let neighbour = (ny as usize) * w + nx as usize;
                if cores[neighbour] && !cluster_seen[neighbour] {
                    cluster_seen[neighbour] = true;
                    stack.push(neighbour);
                }
            }
        }
        let n = cluster.len() as f32;
        let (cx, cy) = (sum_x / n, sum_y / n);
        // The object the cluster's ink belongs to, by majority of its
        // pixels (a core is fully inside one object; the vote only
        // tolerates border pixels whose neighbour ink was unowned).
        let mut votes: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
        for &(x, y) in &cluster {
            let object_index = owner[(y as usize) * w + x as usize];
            if object_index != u32::MAX {
                *votes.entry(object_index).or_default() += 1;
            }
        }
        let Some((object_index, _)) = votes
            .into_iter()
            .min_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)))
        else {
            continue;
        };
        let core_w = cluster.iter().map(|&(x, _)| x).max().unwrap_or(0)
            - cluster.iter().map(|&(x, _)| x).min().unwrap_or(0)
            + 1;
        let core_h = cluster.iter().map(|&(_, y)| y).max().unwrap_or(0)
            - cluster.iter().map(|&(_, y)| y).min().unwrap_or(0)
            + 1;
        // Core shape gates, all measured on cores across this
        // score's bands. A notehead is slanted: its core runs
        // ~0.6 space wide and at least half as tall as wide.
        //  - wider than 0.8 space: the bass clef's curl (a solid
        //    blob nearly a space across) — real cores never exceed
        //    ~0.7 space because the head's slant shrinks the common
        //    region.
        //  - less than half as tall as wide: a whole rest, a flat
        //    slab whose core is long and thin where a slanted head's
        //    core keeps ~0.65+ h/w.
        //  - taller than 1.3 spaces or smaller than the area floor:
        //    symbol fragments and text junctions.
        let slab = core_h * 2 < core_w;
        let mut reject = |reason| {
            rejects.push(RejectedCore {
                cx,
                cy,
                core_w,
                core_h,
                area: cluster.len(),
                reason,
            });
        };
        if cluster.len() < core_min {
            reject(CoreReject::TooSmall);
            continue;
        }
        if core_w as f32 > space * 0.8 {
            reject(CoreReject::TooWide);
            continue;
        }
        if slab {
            reject(CoreReject::Slab);
            continue;
        }
        if core_h as f32 > space * 1.3 {
            reject(CoreReject::TooTall);
            continue;
        }
        if cx < clef_zone {
            reject(CoreReject::ClefZone);
            continue;
        }
        if !within_staff_band(cy, space, staff_rows) {
            reject(CoreReject::OffStaff);
            continue;
        }
        if !on_staff_grid(cy, space, staff_rows) {
            reject(CoreReject::OffGrid);
            continue;
        }
        let pixels = head_window(&objects[object_index as usize], cx, cy, space);
        if window_too_tall(&pixels) {
            reject(CoreReject::WindowTooTall);
            continue;
        }
        if !filled_head_window_ok(&pixels) {
            reject(CoreReject::SparseWindow);
            continue;
        }
        heads.push(Head {
            object_index: object_index as usize,
            pixels,
            cx,
            cy,
            kind: HeadKind::Filled,
            matched: false,
        });
    }

    // Hollow heads: enclosed white holes of a *sealed* pre-erasure
    // mask — the original with antialiasing gray counted as ink. The
    // seal matters twice over: erasure would let a ring sitting on a
    // staff line leak its interior into the open staff through the
    // white the erasure leaves (the line merely dents the hole in
    // the original), and thin ring walls that render a pixel or two
    // of antialiasing gray — under no ink threshold that also serves
    // stems and beams — would leak sideways through the gap. Sealing
    // closes those gaps without touching true white: paper between
    // separate symbols stays open, so a hole found on the sealed
    // mask is a hole the ring itself walls in, its bounds a pixel
    // smaller where the fringe hugged it. The ink that walls the
    // hole in (majority vote over the hole's border, via the
    // post-erasure owner map) owns the head's pixels — ties, ledger
    // lines, and beams can be part of that object without
    // disqualifying the ring they touched.
    let mut sealed = sealed_mask(&masks.original, &masks.weak);
    // A hairline closing seals the one-or-two-pixel slit some printing
    // leaves where a ring wall meets a stem, so the counter reads as
    // one enclosed hole again. A 3×3 close, though, swallows any hole
    // narrower than its kernel — precisely the lobe of a half note
    // printed on a staff line. Whitelist-revert: remember the holes of
    // the *unclosed* seal, run the closing, then take back every
    // closing-added pixel that sat inside one of those holes. The
    // closing may aid a wall, never fill an interior.
    let pre_holes = enclosed_holes(&sealed, w, h);
    let mut sheltered = vec![false; w * h];
    for hole in &pre_holes {
        for &(x, y) in &hole.pixels {
            sheltered[y as usize * w + x as usize] = true;
        }
    }
    let mut closed = sealed.clone();
    close_hairline_gaps(&mut closed, w, h);
    sealed = closed;
    for (index, pixel) in sealed.iter_mut().enumerate() {
        if *pixel && sheltered[index] {
            *pixel = false; // closing filled a pre-existing hole; undo
        }
    }
    // Staff lines can cut a ring's interior in two; rejoin those
    // lobes before gating, or half notes printed on a line vanish.
    let holes = merge_line_split_holes(enclosed_holes(&sealed, w, h), &sealed, w, h, space);
    for hole in holes {
        let Hole {
            pixels,
            cx,
            cy,
            x0: hole_x0,
            y0: hole_y0,
            x1: hole_x1,
            y1: hole_y1,
            area,
        } = hole;
        let hole_w = (hole_x1 - hole_x0 + 1) as f32;
        let hole_h = (hole_y1 - hole_y0 + 1) as f32;
        if area < space * space * HOLE_MIN_AREA_SPACES2
            || area > space * space * HOLE_MAX_AREA_SPACES2
            || hole_w < space * HOLE_MIN_WIDTH_SPACES
            || hole_w > space * HOLE_MAX_WIDTH_SPACES
            || hole_h < space * HOLE_MIN_HEIGHT_SPACES
            || hole_h > space * HOLE_MAX_HEIGHT_SPACES
            // Rings are wider than tall; the tall thin counters of
            // naturals and time signatures fail this.
            || hole_h > hole_w
            || flanked_by_rising_stroke(
                &masks.original,
                w,
                h,
                hole_x0,
                hole_x1,
                hole_y0,
                space,
            )
            || !within_staff_band(cy, space, staff_rows)
            || !on_staff_grid(cy, space, staff_rows)
        {
            continue;
        }
        if cx < clef_zone {
            continue;
        }
        // Which object walls this hole in? The ink pixels touching
        // it, majority vote (a hole at a bridged line seam can touch
        // two). Ties go to the lower object index so the result
        // doesn't depend on hash order.
        let mut votes: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
        for &(x, y) in &pixels {
            for (nx, ny) in [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)] {
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                let object_index = owner[(ny as usize) * w + nx as usize];
                if object_index != u32::MAX {
                    *votes.entry(object_index).or_default() += 1;
                }
            }
        }
        let Some((object_index, _)) = votes
            .into_iter()
            .min_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)))
        else {
            continue;
        };
        let ring = head_window(&objects[object_index as usize], cx, cy, space);
        if window_too_tall(&ring) {
            continue;
        }
        // Claim the object even when the ring gate rejects it: its
        // filled cores are the same glyph, not noteheads.
        hollow_claimed[object_index as usize] = true;
        if !hollow_head_window_ok(&ring, space) {
            continue;
        }
        heads.push(Head {
            object_index: object_index as usize,
            pixels: ring,
            cx,
            cy,
            kind: HeadKind::Hollow,
            matched: false,
        });
    }

    // A ring thick enough to grow an erosion core is still a hollow
    // head — the hole is the stronger evidence.
    heads.retain(|head| !(head.kind == HeadKind::Filled && hollow_claimed[head.object_index]));
    heads.sort_by_key(|head| head.object_index);
    (heads, rejects)
}

/// Whether a candidate head centre sits where noteheads live: within
/// ±3 spaces of some staff line row (a head's own staff plus two
/// ledger lines beyond it). Title text, dynamics, and instrument
/// names live further out and must not become heads. No known rows
/// (tests) skips the gate.
fn within_staff_band(cy: f32, space: f32, staff_rows: &[f32]) -> bool {
    if staff_rows.is_empty() {
        return true;
    }
    // Judge each staff on its own five lines. A grand staff's flattened
    // row list spans from the treble's top line to the bass's bottom
    // line, which would admit the inter-staff gap — where lyrics live.
    // Their glyph counters (the bowls of "o"/"e"/"m") are notehead-sized
    // holes and used to become ghost highlights on words.
    if staff_rows.len() >= 5 && staff_rows.len() % 5 == 0 {
        for chunk in staff_rows.chunks_exact(5) {
            let top = chunk.iter().cloned().fold(f32::MAX, f32::min);
            let bottom = chunk.iter().cloned().fold(f32::MIN, f32::max);
            if cy >= top - space * 3.0 && cy <= bottom + space * 3.0 {
                return true;
            }
        }
        return false;
    }
    let top = staff_rows.iter().cloned().fold(f32::MAX, f32::min);
    let bottom = staff_rows.iter().cloned().fold(f32::MIN, f32::max);
    cy >= top - space * 3.0 && cy <= bottom + space * 3.0
}

/// Whether a candidate head centre sits on the staff's diatonic grid:
/// a line or a space, extending beyond the staff by ledger rows. Real
/// noteheads (filled and hollow) sit on this half-space lattice; the
/// enclosed loop of a down-stem eighth-note flag sits between rows
/// (measured ~0.22–0.25 space off grid) and used to become a false
/// hollow head that recovery lit as an extra note.
const STAFF_GRID_TOLERANCE_SPACES: f32 = 0.12;

fn on_staff_grid(cy: f32, space: f32, staff_rows: &[f32]) -> bool {
    if staff_rows.is_empty() {
        return true;
    }
    if space <= 0.0 {
        return true;
    }
    let mut best: Option<f32> = None;
    let mut consider = |top: f32, bottom: f32, staff_space: f32| {
        if staff_space <= 0.0 {
            return;
        }
        if cy < top - staff_space * 3.0 || cy > bottom + staff_space * 3.0 {
            return;
        }
        let step = staff_space * 0.5;
        let lattice = ((cy - top) / step).round();
        let residual = (cy - (top + lattice * step)).abs() / staff_space;
        best = Some(best.map_or(residual, |current: f32| current.min(residual)));
    };
    if staff_rows.len() >= 5 && staff_rows.len() % 5 == 0 {
        for chunk in staff_rows.chunks_exact(5) {
            let top = chunk.iter().cloned().fold(f32::MAX, f32::min);
            let bottom = chunk.iter().cloned().fold(f32::MIN, f32::max);
            consider(top, bottom, (bottom - top) / 4.0);
        }
    } else {
        let top = staff_rows.iter().cloned().fold(f32::MAX, f32::min);
        let bottom = staff_rows.iter().cloned().fold(f32::MIN, f32::max);
        consider(top, bottom, space);
    }
    best.is_some_and(|residual| residual <= STAFF_GRID_TOLERANCE_SPACES)
}

/// Whether ink rises *out of* the hole — glyph stroke, not ring
/// company. Two checks, both anchored on the hole's top row:
///
/// Columns just outside the counter: a ring's walls top out within
/// a third of a space of the hole (a staff line may join them), and
/// a stem reaching a full space or more above is legitimate company.
/// Only the in-between run — an accidental's or time-signature
/// digit's stroke outstacking its counter by a fraction of a space —
/// rejects.
///
/// The counter's own columns: a ring's top wall arcs away within a
/// third of a space, and stems never cross them (a stem runs beside
/// the ring, outside the counter), so any long ink above the hole
/// on its own columns is the glyph itself — a flat's ascender flows
/// up out of the counter's left wall, a clef ball's tail out of its
/// crown. That cannot be judged by run length alone (an ascender is
/// as tall as a stem), hence the separate zone.
fn flanked_by_rising_stroke(
    ink: &[bool],
    w: usize,
    h: usize,
    x0: i32,
    x1: i32,
    top: i32,
    space: f32,
) -> bool {
    let low = (space * 0.3) as i32;
    let high = (space * 1.05) as i32;
    let run_above = |col: i32| -> i32 {
        if col < 0 || col >= w as i32 || top < 1 || top >= h as i32 {
            return 0;
        }
        let c = col as usize;
        if !ink[(top - 1) as usize * w + c] {
            return 0;
        }
        let mut run = 1;
        let mut y = top - 2;
        while y >= 0 && ink[y as usize * w + c] {
            run += 1;
            y -= 1;
        }
        run
    };
    for col in [x0 - 1, x1 + 1] {
        let run = run_above(col);
        if run > low && run <= high {
            return true;
        }
    }
    for col in x0..=x1 {
        if run_above(col) > high {
            return true;
        }
    }
    false
}

/// Minimum ink fill of a filled-head window. A printed filled notehead
/// covers roughly 0.6–0.8 of its own window; an eighth-note flag is a
/// tapered curved stroke whose thick crown can survive head-scale
/// erosion, yet its window is only ~0.25–0.35 ink. Hollow rings are
/// judged by [`hollow_head_window_ok`] and never reach this gate. Also
/// used after the uniform-measure warp (which can squeeze a window
/// horizontally) before a detected head is allowed to light as a ghost
/// or orphan.
const FILLED_HEAD_MIN_FILL: f32 = 0.38;

/// Whether a filled-head candidate's ink window is dense enough to be a
/// notehead. See [`FILLED_HEAD_MIN_FILL`].
pub(crate) fn filled_head_window_ok(pixels: &[(i32, i32)]) -> bool {
    let Some((min_x, min_y)) = pixels
        .iter()
        .copied()
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
    else {
        return false;
    };
    let Some((max_x, max_y)) = pixels
        .iter()
        .copied()
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
    else {
        return false;
    };
    let area = ((max_x - min_x + 1) as f32 * (max_y - min_y + 1) as f32).max(1.0);
    pixels.len() as f32 / area >= FILLED_HEAD_MIN_FILL
}

/// The object's pixels within a head-scale window around a centre —
/// the head's own ink for recolor, excluding the rest of whatever the
/// object fused with (stems keep their stub, beams their corner, a
/// second's partner stays dark). The window is generous: a slanted
/// head spans ~1.3 × 1.0 spaces, and half a space of reach keeps the
/// whole head inside it.
fn head_window(object: &InkObject, cx: f32, cy: f32, space: f32) -> Vec<(i32, i32)> {
    // Horizontal reach stays generous (stems and slanted tips sit a
    // little right of the head); vertical reach is just over half a
    // space. A diatonic second stacks noteheads half a space apart
    // with their tips only a head-radius from each other, so a taller
    // window swallowed the neighbouring heads' edges — a filled third
    // stack's middle head then read "too tall" and vanished from the
    // detected heads (D4+F4+A4 left F4 with no ink spot).
    let reach_x = (space * 0.75) as i32;
    let reach_y = (space * 0.55).max(2.0) as i32;
    let wx0 = cx as i32 - reach_x;
    let wx1 = cx as i32 + reach_x;
    let wy0 = cy as i32 - reach_y;
    let wy1 = cy as i32 + reach_y;
    object
        .pixels
        .iter()
        .filter(|&&(x, y)| x >= wx0 && x <= wx1 && y >= wy0 && y <= wy1)
        .copied()
        .collect()
}

/// Builds a head from a known notehead centre — the vector-PDF path.
///
/// A born-digital score already knows where every notehead is; this
/// finds the ink object hosting that point and returns the same head
/// window the raster detector would have produced, so matching,
/// recolor and chord completion all see one uniform head type. Only
/// the *placement* is vector-proven here; the pixels are still real
/// ink.
pub(crate) fn head_from_center(
    objects: &[InkObject],
    cx: f32,
    cy: f32,
    space: f32,
) -> Option<Head> {
    let reach = (space * 0.6).max(2.0);
    let mut best: Option<(usize, f32)> = None;
    for (index, object) in objects.iter().enumerate() {
        // Cheap bbox reject first: the centre must be near the object.
        if cx < object.x0 as f32 - reach
            || cx > object.x1 as f32 + reach
            || cy < object.y0 as f32 - reach
            || cy > object.y1 as f32 + reach
        {
            continue;
        }
        let distance = object
            .pixels
            .iter()
            .map(|&(x, y)| {
                let dx = x as f32 - cx;
                let dy = y as f32 - cy;
                dx * dx + dy * dy
            })
            .fold(f32::INFINITY, f32::min);
        if distance <= reach * reach && best.is_none_or(|(_, best)| distance < best) {
            best = Some((index, distance));
        }
    }
    let (object_index, _) = best?;
    let pixels = head_window(&objects[object_index], cx, cy, space);
    if pixels.is_empty() {
        return None;
    }
    let (min_x, min_y) = pixels
        .iter()
        .copied()
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))?;
    let (max_x, max_y) = pixels
        .iter()
        .copied()
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))?;
    let area = ((max_x - min_x + 1) * (max_y - min_y + 1)).max(1) as f32;
    let fill = pixels.len() as f32 / area;
    let kind = if fill >= 0.5 {
        HeadKind::Filled
    } else {
        HeadKind::Hollow
    };
    Some(Head {
        object_index,
        pixels,
        cx,
        cy,
        kind,
        matched: false,
    })
}

/// Rejects heads whose ink window is markedly taller than wide — the
/// pixel signature of glyphs that pose as noteheads in every system's
/// header, where beat-1 notes live and a false match would highlight
/// clef or key ink instead of the note. A real notehead is a slanted
/// oval: even with a stem stub sharing the window it stays at most
/// ~1.15× taller than wide. The bass clef's ball gathers its two
/// dots into a window ~1.3× taller than wide; a flat's bowl and stem
/// reach ~1.7. Measured across this score's 14 bands.
///
/// A chord's inner head has its stem running THROUGH the window —
/// up past the top note and down past the bottom — so the stem's
/// sliver spans the window's full height and pushes a plain head
/// past the gate (a 27×33 window, 1.22×, on the 956.63s dyad's
/// upper head). Glyph ascenders and dots run one way only: a flat's
/// stem never reaches the bowl's bottom row, the bass clef's dots
/// never reach its top row. Columns inked from the window's top row
/// to its bottom row are a passing stem; drop them and measure the
/// head's own box. Head pixels are distinct coordinates, so a
/// column's pixel count equals the window height exactly when it
/// spans every row.
fn window_too_tall(pixels: &[(i32, i32)]) -> bool {
    let Some((min_x, min_y)) = pixels
        .iter()
        .copied()
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
    else {
        return false;
    };
    let Some((max_x, max_y)) = pixels
        .iter()
        .copied()
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
    else {
        return false;
    };
    let w = (max_x - min_x + 1) as f32;
    let h = (max_y - min_y + 1) as f32;
    if h <= w * 1.2 {
        return false;
    }
    let width = (max_x - min_x + 1) as usize;
    let mut column = vec![0_u32; width];
    for &(x, _) in pixels {
        column[(x - min_x) as usize] += 1;
    }
    let span = (max_y - min_y + 1) as u32;
    let through: Vec<bool> = column.iter().map(|&n| n == span).collect();
    if !through.iter().any(|&t| t) {
        return true;
    }
    let mut rest_min_x = i32::MAX;
    let mut rest_min_y = i32::MAX;
    let mut rest_max_x = i32::MIN;
    let mut rest_max_y = i32::MIN;
    for &(x, y) in pixels {
        if through[(x - min_x) as usize] {
            continue;
        }
        rest_min_x = rest_min_x.min(x);
        rest_min_y = rest_min_y.min(y);
        rest_max_x = rest_max_x.max(x);
        rest_max_y = rest_max_y.max(y);
    }
    if rest_min_x == i32::MAX {
        return true;
    }
    let w = (rest_max_x - rest_min_x + 1) as f32;
    let h = (rest_max_y - rest_min_y + 1) as f32;
    h > w * 1.2
}

/// The erosion element: offsets of a notehead-scale ellipse.
fn erode_offsets(space: f32) -> Vec<(i32, i32)> {
    let rx = (space * ERODE_RX_SPACES) as i32;
    let ry = (space * ERODE_RY_SPACES) as i32;
    let mut offsets: Vec<(i32, i32)> = Vec::new();
    for dy in -ry..=ry {
        for dx in -rx..=rx {
            let fx = dx as f32 / rx.max(1) as f32;
            let fy = dy as f32 / ry.max(1) as f32;
            if fx * fx + fy * fy <= 1.0 {
                offsets.push((dx, dy));
            }
        }
    }
    offsets
}

/// The mask eroded by the given element: true where a full element
/// centred on the pixel is ink. Bordered pixels can't host a full
/// element and come out false.
fn erode_with(ink: &[bool], w: usize, h: usize, offsets: &[(i32, i32)]) -> Vec<bool> {
    let mut survival = vec![false; w * h];
    let ry = offsets.iter().map(|&(_, dy)| dy.abs()).max().unwrap_or(0);
    let rx = offsets.iter().map(|&(dx, _)| dx.abs()).max().unwrap_or(0);
    for y in ry..h as i32 - ry {
        for x in rx..w as i32 - rx {
            let mut fits = true;
            for &(dx, dy) in offsets {
                if !ink[((y + dy) as usize) * w + (x + dx) as usize] {
                    fits = false;
                    break;
                }
            }
            survival[(y as usize) * w + x as usize] = fits;
        }
    }
    survival
}

/// One enclosed white region of the mask.
struct Hole {
    pixels: Vec<(i32, i32)>,
    cx: f32,
    cy: f32,
    /// Bounding box, inclusive.
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    /// Pixel count — the area gate works in these units.
    area: f32,
}

/// The pre-erasure ink mask with its antialiasing fringe sealed as
/// ink. Hole-finding runs on this: a thin ring wall that renders a
/// pixel or two of gray — under no ink threshold that also serves
/// stems and beams — still walls its interior in, while true white
/// (paper between separate symbols) stays white. Sealing only ever
/// adds ink, so it can shrink or merge holes but never invent one.
fn sealed_mask(ink: &[bool], weak: &[bool]) -> Vec<bool> {
    let mut sealed = ink.to_vec();
    for (pixel, &gray) in sealed.iter_mut().zip(weak) {
        *pixel |= gray;
    }
    sealed
}

/// Binary closing with a 3×3 square, additions only: dilation fills
/// every white pixel that has an ink neighbour, erosion then takes
/// back every pixel it grew unless its whole neighbourhood stayed
/// ink — a slit one or two pixels wide between two ink masses seals,
/// while open paper and outlines never shrink. The result is a
/// strict superset of the input (closing is extensive), so hole
/// finding sees exactly the holes it saw before plus counters whose
/// only leak was a hairline slit. Callers that must not let the
/// closing swallow an existing small hole use a whitelist-revert
/// (seal the slit, then undo any closing-added pixel inside a hole
/// the unclosed mask already had).
fn close_hairline_gaps(ink: &mut [bool], w: usize, h: usize) {
    let mut grown = ink.to_vec();
    for y in 0..h {
        for x in 0..w {
            let index = y * w + x;
            if ink[index] {
                continue;
            }
            let mut near = false;
            'scan: for dy in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx < 0
                        || ny < 0
                        || nx >= w as i32
                        || ny >= h as i32
                        || !ink[(ny as usize) * w + nx as usize]
                    {
                        continue;
                    }
                    near = true;
                    break 'scan;
                }
            }
            if near {
                grown[index] = true;
            }
        }
    }
    for y in 0..h {
        for x in 0..w {
            let index = y * w + x;
            if !grown[index] || ink[index] {
                continue;
            }
            let mut solid = true;
            for dy in -1_i32..=1 {
                for dx in -1_i32..=1 {
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                        solid = false;
                        break;
                    }
                    if !grown[(ny as usize) * w + nx as usize] {
                        solid = false;
                        break;
                    }
                }
                if !solid {
                    break;
                }
            }
            if solid {
                ink[index] = true;
            }
        }
    }
}

/// White regions the border-connected flood cannot reach: holes
/// fully walled by ink (a ring's counter, a bowl, crossed strokes).
fn enclosed_holes(ink: &[bool], w: usize, h: usize) -> Vec<Hole> {
    // Reachability flood from every border white pixel.
    let mut reachable = vec![false; w * h];
    let mut stack: Vec<usize> = Vec::new();
    for x in 0..w {
        for &y in &[0, h - 1] {
            let index = y * w + x;
            if !ink[index] && !reachable[index] {
                reachable[index] = true;
                stack.push(index);
            }
        }
    }
    for y in 0..h {
        for &x in &[0, w - 1] {
            let index = y * w + x;
            if !ink[index] && !reachable[index] {
                reachable[index] = true;
                stack.push(index);
            }
        }
    }
    while let Some(current) = stack.pop() {
        let cx = (current % w) as i32;
        let cy = (current / w) as i32;
        for (dx, dy) in [(1_i32, 0), (-1, 0), (0, 1), (0, -1)] {
            let nx = cx + dx;
            let ny = cy + dy;
            if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                continue;
            }
            let neighbour = (ny as usize) * w + nx as usize;
            if !ink[neighbour] && !reachable[neighbour] {
                reachable[neighbour] = true;
                stack.push(neighbour);
            }
        }
    }

    // Unreached white = holes. Label them.
    let mut holes: Vec<Hole> = Vec::new();
    let mut seen = vec![false; w * h];
    for seed in 0..w * h {
        if ink[seed] || reachable[seed] || seen[seed] {
            continue;
        }
        let mut pixels: Vec<(i32, i32)> = Vec::new();
        let (mut sum_x, mut sum_y) = (0.0_f32, 0.0_f32);
        stack.clear();
        stack.push(seed);
        seen[seed] = true;
        while let Some(current) = stack.pop() {
            let cx = (current % w) as i32;
            let cy = (current / w) as i32;
            pixels.push((cx, cy));
            sum_x += cx as f32;
            sum_y += cy as f32;
            for (dx, dy) in [(1_i32, 0), (-1, 0), (0, 1), (0, -1)] {
                let nx = cx + dx;
                let ny = cy + dy;
                if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                    continue;
                }
                let neighbour = (ny as usize) * w + nx as usize;
                if !ink[neighbour] && !reachable[neighbour] && !seen[neighbour] {
                    seen[neighbour] = true;
                    stack.push(neighbour);
                }
            }
        }
        let n = pixels.len() as f32;
        holes.push(Hole {
            cx: sum_x / n,
            cy: sum_y / n,
            x0: pixels.iter().map(|&(x, _)| x).min().unwrap_or(0),
            y0: pixels.iter().map(|&(_, y)| y).min().unwrap_or(0),
            x1: pixels.iter().map(|&(x, _)| x).max().unwrap_or(0),
            y1: pixels.iter().map(|&(_, y)| y).max().unwrap_or(0),
            area: n,
            pixels,
        });
    }
    holes
}

/// Rejoins holes a staff line cut in two. Engravings often run the
/// staff line straight through a hollow head's interior: the line —
/// ink in the sealed mask — splits the ring's white into an upper
/// and a lower lobe, each too short for the hole-height gate, and
/// the half note goes undetected. Two holes rejoin when the ink
/// between them is line-thin and is *staff-line ink*: its
/// contiguous runs at every gap row extend past the pair's combined
/// width on both sides (ink that stops at the ring — a tie-end, a
/// dot, a stem passing between two stacked interiors — does not).
/// Merged holes pool pixels, bounds, area, and centroid, so the
/// normal gates then judge one whole interior.
fn merge_line_split_holes(
    holes: Vec<Hole>,
    sealed: &[bool],
    w: usize,
    h: usize,
    space: f32,
) -> Vec<Hole> {
    // Staff lines are ~0.15 space thick; allow the seal's fringe.
    let max_gap_rows = (space * 0.3).ceil() as i32;
    // The separating run must continue this far past the pair. Ledger
    // lines are short — they barely overhang the notehead they cross —
    // so half a space rejected every hollow head printed on a ledger
    // line (C4 on the fermata chord split into two half-heads). A
    // small overhang still separates a line from a ring wall, while
    // the contiguous-run test below rejects walls that don't run
    // across the pair's full width.
    let run_margin = (space * 0.15).ceil() as i32;
    let max_area = space * space * HOLE_MAX_AREA_SPACES2;
    let max_width = space * HOLE_MAX_WIDTH_SPACES;
    let max_height = space * HOLE_MAX_HEIGHT_SPACES;
    let mut holes = holes;
    loop {
        let mut merge: Option<(usize, usize)> = None;
        'pair: for i in 0..holes.len() {
            for j in (i + 1)..holes.len() {
                let (a, b) = (&holes[i], &holes[j]);
                // Only ring-counter lobes take part. A staff space
                // enclosed between two strokes is also a hole split
                // from its neighbour by the staff line — and it shares
                // most of its width with a half note's counter sitting
                // beside it. Letting that space into the pairing
                // swallows the ring's lobes before they can rejoin,
                // and the notehead vanishes (the half note printed on
                // the middle line beside its own stem). Ring counters
                // and their merges stay inside the hole-size gates;
                // staff spaces and wider white pockets do not.
                let size_ok = |h: &Hole| {
                    (h.area as f32) <= max_area
                        && (h.x1 - h.x0 + 1) as f32 <= max_width
                        && (h.y1 - h.y0 + 1) as f32 <= max_height
                };
                if !size_ok(a) || !size_ok(b) {
                    continue;
                }
                // Vertical order; the gap is the ink rows strictly
                // between the two interiors.
                let (top, bot) = if a.y1 < b.y0 {
                    (a, b)
                } else if b.y1 < a.y0 {
                    (b, a)
                } else {
                    continue;
                };
                let gap = bot.y0 - top.y1 - 1;
                if gap < 1 || gap > max_gap_rows {
                    continue;
                }
                let merged_area = a.area + b.area;
                let merged_width = (a.x1.max(b.x1) - a.x0.min(b.x0) + 1) as f32;
                let merged_height = (a.y1.max(b.y1) - a.y0.min(b.y0) + 1) as f32;
                if (merged_area as f32) > max_area
                    || merged_width > max_width
                    || merged_height > max_height
                {
                    continue;
                }
                // Lobes of one interior share most of their width.
                let overlap = a.x1.min(b.x1) - a.x0.max(b.x0) + 1;
                let smaller = (a.x1 - a.x0 + 1).min(b.x1 - b.x0 + 1);
                if overlap * 2 < smaller {
                    continue;
                }
                // Every gap row must carry one contiguous ink run
                // through the pair's x-span that continues beyond it
                // on both sides — the staff line leaving the head.
                let (ux0, ux1) = (a.x0.min(b.x0), a.x1.max(b.x1));
                let centre = (ux0 + ux1) / 2;
                for y in top.y1 + 1..bot.y0 {
                    if y < 0 || y >= h as i32 {
                        continue;
                    }
                    let row = y as usize * w;
                    let mut x = centre;
                    while x >= 0 && sealed[row + x as usize] {
                        x -= 1;
                    }
                    if x > ux0 - run_margin {
                        continue 'pair;
                    }
                    let mut x = centre;
                    while x < w as i32 && sealed[row + x as usize] {
                        x += 1;
                    }
                    if x < ux1 + run_margin {
                        continue 'pair;
                    }
                }
                merge = Some((i, j));
                break 'pair;
            }
        }
        let Some((i, j)) = merge else {
            return holes;
        };
        let b = holes.swap_remove(j);
        let a = holes.swap_remove(i);
        let mut pixels = a.pixels;
        pixels.extend(b.pixels);
        let n = pixels.len() as f32;
        let (sum_x, sum_y) = pixels.iter().fold((0.0_f32, 0.0_f32), |(sx, sy), &(x, y)| {
            (sx + x as f32, sy + y as f32)
        });
        holes.push(Hole {
            cx: sum_x / n,
            cy: sum_y / n,
            x0: a.x0.min(b.x0),
            y0: a.y0.min(b.y0),
            x1: a.x1.max(b.x1),
            y1: a.y1.max(b.y1),
            area: a.area + b.area,
            pixels,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    const INK: Rgba<u8> = Rgba([20, 20, 20, 255]);
    const PAPER: Rgba<u8> = Rgba([255, 255, 255, 255]);

    fn fill_rect(canvas: &mut RgbaImage, x0: i64, y0: i64, x1: i64, y1: i64) {
        for y in y0..=y1 {
            for x in x0..=x1 {
                canvas.put_pixel(x as u32, y as u32, INK);
            }
        }
    }

    fn fill_ellipse(canvas: &mut RgbaImage, cx: f32, cy: f32, rx: f32, ry: f32) {
        for (x, y, pixel) in canvas.enumerate_pixels_mut() {
            let dx = (x as f32 - cx) / rx;
            let dy = (y as f32 - cy) / ry;
            if dx * dx + dy * dy <= 1.0 {
                *pixel = INK;
            }
        }
    }

    fn clear_ellipse(canvas: &mut RgbaImage, cx: f32, cy: f32, rx: f32, ry: f32) {
        for (x, y, pixel) in canvas.enumerate_pixels_mut() {
            let dx = (x as f32 - cx) / rx;
            let dy = (y as f32 - cy) / ry;
            if dx * dx + dy * dy <= 1.0 {
                *pixel = PAPER;
            }
        }
    }

    /// Five staff lines every 8 rows (space = 8) across the canvas.
    fn staff_lines(canvas: &mut RgbaImage) {
        for y in [10, 18, 26, 34, 42] {
            fill_rect(canvas, 0, y, 239, y);
        }
    }

    #[test]
    fn a_head_cut_by_a_thick_staff_line_still_hosts_a_core() {
        // Staff lines render ~2 px thick at real print DPI, and the
        // line through a head's middle erases the head's own rows
        // with it. Bridging that checks only immediate neighbours
        // deadlocks — each erased row's both-sides check wants the
        // other restored first — so the head stays split into two
        // slab halves, no erosion core fits, and the head is never
        // detected: the never-lit chord head. The bridge must see
        // past the whole erased band.
        let mut canvas = RgbaImage::from_pixel(240, 60, PAPER);
        // Line rows 10–11 are one thick staff line; the rest are
        // ordinary 1 px lines.
        for y in [10, 11, 18, 26, 34, 42] {
            fill_rect(&mut canvas, 0, y, 239, y);
        }
        // Filled head centred on the thick line — small enough that
        // neither half alone hosts the erosion element.
        fill_ellipse(&mut canvas, 50.0, 10.5, 4.0, 3.0);

        let (_, heads) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 60,
            },
            8.0,
            &[],
            32.0,
        );
        assert_eq!(heads.len(), 1, "the cut head is detected: {heads:?}");
        let (cx, cy) = (heads[0].cx, heads[0].cy);
        assert!(
            (cx - 50.0).abs() < 1.5 && (cy - 10.5).abs() < 1.5,
            "head centred on the healed ink: ({cx}, {cy})"
        );
        // The line's bare stretches stay erased: one head object, no
        // band-wide chain.
        let (objects, _) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 60,
            },
            8.0,
            &[],
            32.0,
        );
        assert_eq!(objects.len(), 1, "only the head object: {objects:?}");
    }

    #[test]
    fn extraction_isolates_heads_from_lines_beams_and_stems() {
        // A real band's ink mix: filled head with an up-stem on a
        // staff line, hollow head on a lower line, a beam, a
        // barline, and a staccato dot. Heads, beams, and dots must
        // come out head-scale (or vanish as specks); the barline is
        // the one intentional survivor as a tall object — line
        // erasure cuts it into segments at the staff-line crossings
        // and bridging re-inks the crossings (flanked above and below
        // by barline segments), so it stays whole. Classification,
        // not elimination, decides what it is.
        let mut canvas = RgbaImage::from_pixel(240, 60, PAPER);
        staff_lines(&mut canvas);
        fill_ellipse(&mut canvas, 50.0, 18.0, 4.0, 3.0);
        fill_rect(&mut canvas, 54, 4, 54, 15); // up-stem through the head
        fill_ellipse(&mut canvas, 120.0, 34.0, 4.0, 3.0);
        clear_ellipse(&mut canvas, 120.0, 34.0, 2.0, 1.0);
        fill_rect(&mut canvas, 100, 6, 160, 8); // beam
        fill_rect(&mut canvas, 200, 2, 200, 50); // barline
        fill_ellipse(&mut canvas, 80.0, 10.0, 1.2, 1.2); // staccato dot

        let (objects, _heads) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 60,
            },
            8.0,
            &[],
            32.0,
        );
        assert_eq!(
            objects.len(),
            3,
            "two heads + the re-bridged barline: {objects:?}"
        );

        let filled = objects
            .iter()
            .find(|o| o.centroid().0 < 60.0 && (o.centroid().1 - 18.0).abs() < 3.0)
            .expect("filled head object");
        assert!(
            filled.width() <= 10.0 && filled.height() <= 8.0,
            "filled head stays head-scale: {filled:?}"
        );

        let hollow = objects
            .iter()
            .find(|o| o.centroid().0 > 100.0 && (o.centroid().1 - 34.0).abs() < 3.0)
            .expect("hollow head object");
        // The ring must not include its own hole: the centre the
        // line erased stays out of the pixel list.
        assert!(
            !hollow.pixels.contains(&(120, 34)),
            "ring centre must stay hollow: {hollow:?}"
        );

        let barline = objects
            .iter()
            .find(|o| o.width() < 3.0 && o.height() > 40.0)
            .expect("barline object");
        assert_eq!(barline.x0, 200, "barline stays at its own x");
    }

    #[test]
    fn objects_carry_exact_pixels() {
        // The recolor contract: an object's pixel list is exactly the
        // dark pixels inside its bounds — recoloring the list paints
        // the whole symbol, never past it.
        let mut canvas = RgbaImage::from_pixel(60, 40, PAPER);
        fill_ellipse(&mut canvas, 30.0, 20.0, 5.0, 3.5);
        let (objects, _heads) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 60,
                h: 40,
            },
            8.0,
            &[],
            32.0,
        );
        assert_eq!(objects.len(), 1);
        let object = &objects[0];
        let mut dark = 0_usize;
        for y in object.y0..=object.y1 {
            for x in object.x0..=object.x1 {
                let pixel = canvas.get_pixel(x as u32, y as u32);
                if (i32::from(pixel[0]) + i32::from(pixel[1]) + i32::from(pixel[2])) / 3
                    < INK_AVERAGE
                {
                    dark += 1;
                    assert!(
                        object.pixels.contains(&(x, y)),
                        "dark pixel ({x},{y}) missing from the object"
                    );
                }
            }
        }
        assert_eq!(object.pixels.len(), dark, "object pixels == dark pixels");
        let (cx, cy) = object.centroid();
        assert!((cx - 30.0).abs() < 1.0 && (cy - 20.0).abs() < 1.0);
    }

    #[test]
    fn band_offset_lands_objects_in_canvas_coordinates() {
        // Extraction runs per band on a shared canvas: coordinates
        // must come back in canvas space, not band-local.
        let mut canvas = RgbaImage::from_pixel(100, 40, PAPER);
        fill_ellipse(&mut canvas, 70.0, 20.0, 5.0, 3.5);
        let (objects, _heads) = extract_objects(
            &canvas,
            Region {
                x: 40,
                y: 0,
                w: 60,
                h: 40,
            },
            8.0,
            &[],
            32.0,
        );
        assert_eq!(objects.len(), 1);
        let (cx, cy) = objects[0].centroid();
        assert!((cx - 70.0).abs() < 1.5, "centroid x {cx} in canvas space");
        assert!((cy - 20.0).abs() < 1.0);
    }

    #[test]
    fn a_ring_on_a_line_crossing_its_interior_is_one_head() {
        // Engravings often run the staff line straight through a
        // hollow head's interior, splitting its white into two lobes.
        // The ring is still ONE notehead: detection must rejoin the
        // lobes (the gap between them is line-thick ink that
        // continues past the ring on both sides — staff-line
        // evidence) and place a single hollow head at the ring's
        // centre. Missing it is the user's "half notes with a line
        // through them aren't picked up"; emitting both lobes as
        // separate heads is the same defect picked up wrong.
        let mut canvas = RgbaImage::from_pixel(240, 60, PAPER);
        staff_lines(&mut canvas);
        fill_ellipse(&mut canvas, 120.0, 34.0, 5.0, 3.5);
        clear_ellipse(&mut canvas, 120.0, 34.0, 2.5, 1.6);
        // The clear wiped the line inside the interior; redraw the
        // crossing, as an engraving that runs lines through hollow
        // heads leaves it.
        fill_rect(&mut canvas, 118, 34, 122, 34);
        let (_objects, heads) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 60,
            },
            8.0,
            &[],
            32.0,
        );
        let hollows: Vec<_> = heads
            .iter()
            .filter(|h| h.kind == HeadKind::Hollow)
            .collect();
        assert_eq!(hollows.len(), 1, "one merged head, got {heads:?}");
        assert!(
            (hollows[0].cy - 34.0).abs() < 1.5,
            "centred on the ring, not on a lobe: {}",
            hollows[0].cy
        );
        assert!((hollows[0].cx - 120.0).abs() < 2.0);
    }

    #[test]
    fn solid_and_ring_heads_are_detected_with_kinds() {
        // One filled head on a staff line, one hollow head on a
        // lower line, at engraved proportions (a head is ~1.25 × 0.9
        // staff spaces). Detection must find both, with the right
        // kinds and centres — this is the placement ground truth the
        // whole object-map approach rests on.
        let mut canvas = RgbaImage::from_pixel(240, 60, PAPER);
        staff_lines(&mut canvas);
        fill_ellipse(&mut canvas, 50.0, 18.0, 5.0, 3.5);
        fill_ellipse(&mut canvas, 120.0, 34.0, 5.0, 3.5);
        clear_ellipse(&mut canvas, 120.0, 34.0, 2.5, 1.2);
        let (objects, heads) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 60,
            },
            8.0,
            &[],
            32.0,
        );
        assert_eq!(heads.len(), 2, "both heads detected: {heads:?}");

        let filled = heads
            .iter()
            .find(|h| h.kind == HeadKind::Filled)
            .expect("filled");
        assert!((filled.cx - 50.0).abs() < 2.0, "filled cx {}", filled.cx);
        assert!((filled.cy - 18.0).abs() < 2.0, "filled cy {}", filled.cy);
        let hollow = heads
            .iter()
            .find(|h| h.kind == HeadKind::Hollow)
            .expect("hollow");
        assert!((hollow.cx - 120.0).abs() < 2.0, "hollow cx {}", hollow.cx);
        assert!((hollow.cy - 34.0).abs() < 2.0, "hollow cy {}", hollow.cy);
        assert!(
            objects[hollow.object_index].pixels.contains(&(118, 32)),
            "the hollow head's object carries exact ring pixels"
        );
    }

    #[test]
    fn stems_dots_and_beams_produce_no_heads() {
        // Non-note ink that survives extraction must not become
        // noteheads: an eroded stem keeps no core, a staccato dot is
        // dropped as a speck, a beam is erased as a line.
        let mut canvas = RgbaImage::from_pixel(240, 60, PAPER);
        staff_lines(&mut canvas);
        fill_rect(&mut canvas, 60, 4, 60, 40); // stem, 36px tall
        fill_ellipse(&mut canvas, 90.0, 10.0, 1.2, 1.2); // staccato dot
        fill_rect(&mut canvas, 100, 6, 160, 8); // beam
        let (_objects, heads) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 60,
            },
            8.0,
            &[],
            32.0,
        );
        assert!(heads.is_empty(), "no heads in stem/dot/beam ink: {heads:?}");
    }

    #[test]
    fn a_flat_sign_is_not_a_hollow_head() {
        // The classic false positive: a flat's bowl encloses a
        // head-scale hole, but the flat's object is ascender-tall —
        // far beyond ring scale — so the hole must be rejected.
        let mut canvas = RgbaImage::from_pixel(240, 60, PAPER);
        staff_lines(&mut canvas);
        // Ascender: a tall thin stroke; bowl at its foot.
        fill_rect(&mut canvas, 80, 12, 82, 30);
        fill_ellipse(&mut canvas, 84.0, 32.0, 4.0, 3.0);
        clear_ellipse(&mut canvas, 84.0, 32.0, 2.0, 1.0);
        let (_objects, heads) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 60,
            },
            8.0,
            &[],
            32.0,
        );
        assert!(
            !heads.iter().any(|h| h.kind == HeadKind::Hollow),
            "a flat's bowl must not claim a hollow head: {heads:?}"
        );
    }

    #[test]
    fn a_chord_heads_through_stem_does_not_trip_the_tall_gate() {
        // An oval head with a stem passing the window's full height
        // at its right edge: the stem alone makes the window too
        // tall, but the head is a plain slanted oval.
        let space = 20.0_f32;
        let reach = (space * 0.75) as i32;
        let mut pixels: Vec<(i32, i32)> = Vec::new();
        for y in -reach..=reach {
            for x in -reach..=reach {
                let fx = x as f32 / (space * 0.48);
                let fy = y as f32 / (space * 0.52);
                if fx * fx + fy * fy <= 1.0 {
                    pixels.push((x, y));
                }
            }
        }
        // The head oval alone passes.
        assert!(!window_too_tall(&pixels), "plain oval head");
        // A through-stem at the right edge, spanning the window.
        let stem: Vec<(i32, i32)> = (-reach..=reach)
            .flat_map(|y| [(reach - 3, y), (reach - 2, y), (reach - 1, y)])
            .filter(|p| !pixels.contains(p))
            .collect();
        let mut with_stem = pixels.clone();
        with_stem.extend(stem);
        let (min_x, _) = with_stem.iter().fold((i32::MAX, 0), |a, p| (a.0.min(p.0), 0));
        let (max_x, _) = with_stem.iter().fold((i32::MIN, 0), |a, p| (a.0.max(p.0), 0));
        let (_, min_y) = with_stem.iter().fold((0, i32::MAX), |a, p| (0, a.1.min(p.1)));
        let (_, max_y) = with_stem.iter().fold((0, i32::MIN), |a, p| (0, a.1.max(p.1)));
        assert!(
            (max_y - min_y + 1) as f32 > (max_x - min_x + 1) as f32 * 1.2,
            "the through-stem window really is too tall before the stem is dropped"
        );
        assert!(
            !window_too_tall(&with_stem),
            "a through-stem is not the head's height"
        );
        // A flat-like ascender (one-sided stem, bowl at its foot)
        // still trips the gate.
        let mut flat: Vec<(i32, i32)> = Vec::new();
        for y in -reach..=(reach - 6) {
            flat.push((-reach + 4, y));
            flat.push((-reach + 5, y));
        }
        for y in (reach - 14)..=reach {
            for x in (-reach + 2)..=(reach - 6) {
                let fx = (x - (-reach + 8)) as f32 / 9.0;
                let fy = (y - (reach - 5)) as f32 / 7.0;
                if fx * fx + fy * fy <= 1.0 {
                    flat.push((x, y));
                }
            }
        }
        assert!(window_too_tall(&flat), "flat bowl + ascender stays rejected");
    }

    #[test]
    fn ink_outside_the_staff_band_is_not_a_head() {
        // Title text above a system grows erosion cores just fine —
        // it is thick ink. The staff-position gate must reject it
        // when staff rows are known, and admit it (detection can't
        // know better) when they are not. The staff sits low in the
        // canvas so the glyph is ~4 spaces above the top line; the
        // glyph itself is head-scale, so only position can reject it.
        let mut canvas = RgbaImage::from_pixel(240, 100, PAPER);
        for y in [40, 48, 56, 64, 72] {
            fill_rect(&mut canvas, 0, y, 239, y);
        }
        fill_ellipse(&mut canvas, 70.0, 4.0, 4.0, 3.5); // a bold glyph blob

        let staff_rows = [40.0, 48.0, 56.0, 64.0, 72.0];
        let (_objects, heads) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 100,
            },
            8.0,
            &staff_rows,
            32.0,
        );
        assert!(
            heads.is_empty(),
            "ink four spaces above the top line must not be a head: {heads:?}"
        );

        let (_objects, ungated) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 100,
            },
            8.0,
            &[],
            32.0,
        );
        assert_eq!(
            ungated.len(),
            1,
            "without staff rows the gate skips and the stroke is detected"
        );
    }

    #[test]
    fn hollow_window_gate_rejects_glyph_counters_but_keeps_notehead_rings() {
        // The gate reads the local head window: a real half-note ring is
        // head-sized with thin walls and an open centre; a time-signature
        // counter is a chunky tall ring (fill 0.64), and a filled glyph
        // fragment is solid (fill 1.0). Both are notehead-scale at the
        // hole stage — only the window fill/shape separates them.
        let space = 10.0_f32;
        let mut ring = Vec::new();
        for y in 0..12 {
            for x in 0..13 {
                let dx = x as f32 - 6.0;
                let dy = y as f32 - 5.5;
                if (dx / 6.2).powi(2) + (dy / 5.6).powi(2) <= 1.0
                    && (dx / 3.8).powi(2) + (dy / 3.2).powi(2) > 1.0
                {
                    ring.push((x, y));
                }
            }
        }
        assert!(
            hollow_head_window_ok(&ring, space),
            "a real ring window passes"
        );

        // A time-signature digit's fused counter: taller than wide,
        // wall fill 0.64 — must not light as a half note.
        let mut digit_counter = Vec::new();
        for y in 0..13 {
            for x in 0..11 {
                let dx = x as f32 - 5.0;
                let dy = y as f32 - 6.0;
                if (dx / 5.5).powi(2) + (dy / 6.5).powi(2) <= 1.0
                    && (dx / 2.6).powi(2) + (dy / 3.1).powi(2) > 1.0
                {
                    digit_counter.push((x, y));
                }
            }
        }
        assert!(
            !hollow_head_window_ok(&digit_counter, space),
            "a tall chunky glyph counter is rejected"
        );

        let solid: Vec<(i32, i32)> = (0..11)
            .flat_map(|y| (0..11).map(move |x| (x, y)))
            .collect();
        assert!(
            !hollow_head_window_ok(&solid, space),
            "a filled head-sized glyph fragment is not a ring"
        );

        // A thin slur/tie crescent: head-scale box, but only a sparse
        // 2-pixel arc inside (wall fill 0.20). It is not a ring.
        let mut crescent = Vec::new();
        for x in 0..16 {
            let y = ((x - 8) * (x - 8)) / 6;
            crescent.push((x, 6 + y));
            crescent.push((x, 7 + y));
        }
        assert!(
            !hollow_head_window_ok(&crescent, space),
            "a thin slur arc is rejected as a ring"
        );

        // Tiny counters fail the head-size floor even before shape.
        let tiny = [(0, 0), (1, 0), (0, 1), (1, 1), (2, 2), (3, 2)];
        assert!(!hollow_head_window_ok(&tiny, space));
    }

    #[test]
    fn stacked_hollow_chord_heads_close_together_are_both_kept() {
        // The medley's consecutive-second chord half notes print as two
        // hollow rings within 0.85 spaces of each other in one fused
        // object (a shared stem/overlapping walls). The pair-fragment
        // rejection that dropped time-signature counters also dropped
        // these real stacked heads, leaving their notes inkless. The
        // window gate rejects glyph counters without discarding the pair.
        let mut canvas = RgbaImage::from_pixel(240, 60, PAPER);
        fill_ellipse(&mut canvas, 120.0, 25.0, 4.5, 2.8);
        clear_ellipse(&mut canvas, 120.0, 25.0, 2.0, 1.0);
        fill_ellipse(&mut canvas, 120.0, 31.0, 4.5, 2.8);
        clear_ellipse(&mut canvas, 120.0, 31.0, 2.0, 1.0);
        // Shared stem joins the two rings into one fused object.
        fill_rect(&mut canvas, 124, 24, 125, 32);
        let (_objects, heads) = extract_objects(
            &canvas,
            Region {
                x: 0,
                y: 0,
                w: 240,
                h: 60,
            },
            8.0,
            &[],
            32.0,
        );
        let hollows: Vec<_> = heads
            .iter()
            .filter(|h| h.kind == HeadKind::Hollow)
            .collect();
        assert_eq!(
            hollows.len(),
            2,
            "both stacked hollow chord heads survive: {heads:?}"
        );
        assert!(
            hollows.iter().any(|h| (h.cy - 25.0).abs() < 2.0)
                && hollows.iter().any(|h| (h.cy - 31.0).abs() < 2.0),
            "one head on each stacked pitch row: {hollows:?}"
        );
    }

    #[test]
    fn eighth_note_flag_window_is_not_a_filled_head() {
        // The report's eighth-note flag window: a solid crown tapering
        // into a curved tail (strip pixels, 22×23, fill 0.267). Its
        // erosion core can pass the head-scale gates, but the window is
        // too sparse to be a filled notehead.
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
        let mut flag = Vec::new();
        for (y, row) in rows.iter().enumerate() {
            for (x, cell) in row.chars().enumerate() {
                if cell == '#' {
                    flag.push((x as i32, y as i32));
                }
            }
        }
        assert!(!filled_head_window_ok(&flag), "a flag is not a filled head");

        let mut head = Vec::new();
        for y in 0..18 {
            for x in 0..26 {
                let dx = (x as f32 - 12.5) / 12.0;
                let dy = (y as f32 - 8.5) / 8.0;
                if dx * dx + dy * dy <= 1.0 {
                    head.push((x, y));
                }
            }
        }
        assert!(filled_head_window_ok(&head), "a solid head passes");
    }
    #[test]
    fn staff_grid_rejects_a_flag_loop_between_diatonic_rows() {
        let rows = [10.0_f32, 18.0, 26.0, 34.0, 42.0]; // space = 8
        let space = 8.0_f32;
        assert!(on_staff_grid(10.0, space, &rows), "staff line");
        assert!(on_staff_grid(14.0, space, &rows), "space between lines");
        assert!(on_staff_grid(6.0, space, &rows), "ledger space above");
        assert!(on_staff_grid(46.0, space, &rows), "ledger row below");
        assert!(on_staff_grid(14.8, space, &rows), "within engraving tolerance");
        assert!(
            !on_staff_grid(16.0, space, &rows),
            "flag loop sits a quarter space off the note-row lattice"
        );
        assert!(!on_staff_grid(12.0, space, &rows));
        assert!(on_staff_grid(16.0, space, &[]), "no staff geometry skips the gate");
    }

}
