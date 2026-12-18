//! Staff-system detection on rasterized page images.
//!
//! Everything here works the way a human eyeball does, in three passes:
//!
//! 1. **Staff lines** are the only near-page-width dark runs in the
//!    image, so every row whose longest dark run is close to the page's
//!    longest dark run *is* a staff line (notation, text, and dynamics
//!    never get that wide).
//! 2. **Staves** are groups of five consecutive lines separated by the
//!    staff space; **systems** are `staves_per_system` consecutive
//!    staves (the MusicXML `<staves>` count — 2 for a piano grand
//!    staff).
//! 3. **Barlines** are thin columns that are dark for (almost) the
//!    system's full height. Stems, noteheads, and accidentals never
//!    span the whole system; braces are far too wide to pass the
//!    thin-column test.
//!
//! The conventions this trusts (all standard engraved output): systems
//! start with a vertical line at their left edge, and every measure
//! ends with a barline — so per system, *barline count − 1 = measure
//! count*, and measure *i* sits between barlines *i* and *i + 1*.

use scoreline_pdf_input::PageImage;

/// One five-line staff as detected: the row of each line, top to
/// bottom, and the space between adjacent lines (px).
#[derive(Debug, Clone, PartialEq)]
pub struct Staff {
    /// The five line rows, top → bottom.
    pub lines: [f32; 5],
    /// Median gap between adjacent lines — the engraver's staff space.
    pub space: f32,
}

/// One system (a row of the page containing whole measures): its
/// staves, the barline columns, and the image rows its strip band
/// occupies.
#[derive(Debug, Clone, PartialEq)]
pub struct System {
    /// The system's staves, top → bottom.
    pub staves: Vec<Staff>,
    /// Barline column centers, left → right. The first one is the
    /// system's left edge; each following one ends a measure.
    pub barlines: Vec<f32>,
    /// First band row of the slice this system is cropped from.
    pub band_top: f32,
    /// One-past-last band row of the slice.
    pub band_bottom: f32,
    /// The system's staff height (top staff line to bottom staff line
    /// of its last staff) — the yardstick for every pad and box here.
    pub staff_height: f32,
}

impl System {
    /// Measure boxes between this system's barlines, as
    /// `(left, right)` column pairs. The first measure's box starts at
    /// the system barline (clef/key/time live inside it — the beat
    /// fraction accepts that bias).
    pub fn measure_boxes(&self) -> Vec<(f32, f32)> {
        self.barlines
            .windows(2)
            .map(|pair| (pair[0], pair[1]))
            .collect()
    }
}

/// A pixel dark enough to be printed ink. Notation ink at 300 DPI is
/// well under 100/255 per channel; this leaves generous room for the
/// anti-aliased halo while rejecting paper.
const INK_THRESHOLD: u8 = 150;

/// A staff-line row's longest dark run, as a fraction of the page's
/// longest dark run anywhere. Staff lines define the maximum; anything
/// within 25% of it is a line, everything else (text, beams, notes) is
/// not.
const LINE_RUN_FRACTION: f32 = 0.75;

/// Maximum gap between consecutive rows of one detected line (a 300-DPI
/// line is ~2–4 px thick).
const LINE_ROW_GAP: i32 = 3;

/// Maximum gap between consecutive lines of one staff, in units of the
/// median staff space. Within a staff it's exactly 1.0; a sliver more
/// tolerates slightly bowed scans.
const STAFF_GAP_TOLERANCE: f32 = 1.9;

/// How much room above the top staff line (and below the bottom one)
/// the strip band keeps, in staff heights — ledger lines, beams, and
/// close expression text live there.
const BAND_PAD_STAFF_HEIGHTS: f32 = 1.1;

/// A column is a barline only if it is dark along at least this
/// fraction of the system's height. 0.97 tolerates a pixel of dropout
/// in thin lines without letting stems through (they span one staff,
/// not the system).
const BARLINE_COVERAGE: f32 = 0.97;

/// A barline cluster is at most this wide (px at 300 DPI: thin barline
/// 2–4 px, final thick barline 8–12 px; braces are 15+ px and excluded).
const BARLINE_MAX_WIDTH: f32 = 14.0;

/// Two barline clusters whose centers sit within this many px are one
/// barline: a dropout splitting a single stroke, or the two strokes of
/// a double barline (final / repeat). Real measures run hundreds of px,
/// so this can never fuse two distinct barlines.
const BARLINE_MERGE_GAP: f32 = 20.0;

/// Detects every staff system on a page image, top to bottom.
pub fn detect_systems(image: &PageImage, staves_per_system: usize) -> Vec<System> {
    let staves_per_system = staves_per_system.max(1);
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 {
        return Vec::new();
    }

    // Pass 1: per-row longest dark run.
    let mut longest_run_per_row = vec![0_i32; height];
    for (y, row) in longest_run_per_row.iter_mut().enumerate() {
        let mut run = 0_i32;
        let mut best = 0_i32;
        for x in 0..width {
            if is_dark(&image.rgba, width, x, y) {
                run += 1;
                best = best.max(run);
            } else {
                run = 0;
            }
        }
        *row = best;
    }
    let page_max = longest_run_per_row.iter().copied().max().unwrap_or(0);
    if page_max < 40 {
        // No plausible staff line anywhere (blank/blank-ish page).
        return Vec::new();
    }
    let threshold = (page_max as f32 * LINE_RUN_FRACTION) as i32;

    // Pass 2: cluster qualifying rows into line centers.
    let mut line_rows: Vec<f32> = Vec::new();
    let mut cluster: Vec<usize> = Vec::new();
    let mut cluster_end: i64 = -10;
    for (y, longest) in longest_run_per_row.iter().enumerate() {
        if *longest >= threshold {
            if (y as i64 - cluster_end) <= i64::from(LINE_ROW_GAP) && !cluster.is_empty() {
                cluster.push(y);
            } else {
                flush_cluster(&mut cluster, &mut line_rows);
                cluster.push(y);
            }
            cluster_end = y as i64;
        }
    }
    flush_cluster(&mut cluster, &mut line_rows);
    if line_rows.len() < 5 {
        return Vec::new();
    }

    // Pass 3: lines → staves by the median gap.
    let mut gaps: Vec<f32> = line_rows.windows(2).map(|pair| pair[1] - pair[0]).collect();
    gaps.retain(|gap| *gap > 0.0);
    let space = median(gaps.as_ref()).unwrap_or(20.0);
    let staff_gap_limit = space * STAFF_GAP_TOLERANCE;
    let mut staves: Vec<Staff> = Vec::new();
    let mut group: Vec<f32> = vec![line_rows[0]];
    for pair in line_rows.windows(2) {
        if pair[1] - pair[0] <= staff_gap_limit {
            group.push(pair[1]);
        } else {
            if group.len() == 5 {
                staves.push(staff_of(&group, space));
            }
            group = vec![pair[1]];
        }
    }
    if group.len() == 5 {
        staves.push(staff_of(&group, space));
    }

    // Pass 4: staves → systems, `staves_per_system` at a time. A
    // trailing incomplete group means a line was missed — it is dropped
    // rather than mis-grouped.
    let mut systems = Vec::new();
    for group in staves.chunks(staves_per_system) {
        if group.len() != staves_per_system {
            break;
        }
        let top = group[0].lines[0];
        let bottom = group[group.len() - 1].lines[4];
        let staff_height = bottom - top;
        let barlines = detect_barlines(image, top, bottom);

        // Band rows: padded, clamped to the page. Neighbor overlap is
        // resolved below, pairwise.
        let pad = staff_height * BAND_PAD_STAFF_HEIGHTS;
        systems.push(System {
            staves: group.to_vec(),
            barlines,
            band_top: (top - pad).max(0.0),
            band_bottom: (bottom + pad).min(height as f32),
            staff_height,
        });
    }
    // Fair cut between consecutive bands: the midpoint of the gap.
    for index in 1..systems.len() {
        let (previous_slice, current_slice) = systems.split_at_mut(index);
        let previous = previous_slice.last_mut().expect("index - 1 exists");
        let system = &mut current_slice[0];
        let midpoint = (previous.band_bottom + system.band_top) / 2.0;
        previous.band_bottom = previous.band_bottom.min(midpoint);
        system.band_top = system.band_top.max(previous.band_bottom);
    }
    systems
}

/// Detects barline columns for one system's row span.
fn detect_barlines(image: &PageImage, top: f32, bottom: f32) -> Vec<f32> {    let width = image.width as usize;
    let y0 = top.round().max(0.0) as usize;
    let y1 = (bottom.round() as usize).min(image.height as usize);
    if y1 <= y0 + 4 {
        return Vec::new();
    }
    let span = (y1 - y0) as f32;
    let need = (span * BARLINE_COVERAGE) as usize;

    // Column dark counts over the system's rows.
    let mut dark = vec![0_usize; width];
    for y in y0..y1 {
        for (x, slot) in dark.iter_mut().enumerate() {
            if is_dark(&image.rgba, width, x, y) {
                *slot += 1;
            }
        }
    }

    // Cluster consecutive qualifying columns.
    let mut clusters: Vec<(usize, usize)> = Vec::new(); // (first, last) inclusive
    for (x, count) in dark.iter().enumerate() {
        if *count >= need {
            match clusters.last_mut() {
                Some(last) if last.1 + 1 == x => last.1 = x,
                _ => clusters.push((x, x)),
            }
        }
    }

    // A double barline (thin + thick: final or repeat) is two ink
    // strokes a few px apart, and a dropout inside one stroke can split
    // even a single barline. Merge clusters whose centers sit closer
    // than one stroke-gap — real measures are never that narrow.
    let mut bounds: Vec<(usize, usize)> = Vec::new(); // (first, last) columns
    let mut fused: Vec<bool> = Vec::new(); // bounds extended by merging?
    let center = |span: (usize, usize)| (span.0 + span.1) as f32 / 2.0;
    for cluster in clusters {
        if let Some(index) = bounds.len().checked_sub(1) {
            if center(cluster) - center(bounds[index]) <= BARLINE_MERGE_GAP {
                bounds[index].1 = cluster.1;
                fused[index] = true;
                continue;
            }
        }
        bounds.push(cluster);
        fused.push(false);
    }

    // Keep thin single strokes; fused spans stay even when wider than
    // one stroke, since a fused double barline legitimately is.
    let mut barlines = Vec::new();
    for ((first, last), was_fused) in bounds.iter().zip(&fused) {
        let width = (*last - *first + 1) as f32;
        if *was_fused || width <= BARLINE_MAX_WIDTH {
            barlines.push((*first + *last) as f32 / 2.0);
        }
    }
    barlines
}

/// Finds where the clef–key–time lead-in of a system's first measure
/// ends: the first header-scale ink gap after the system's left edge,
/// scanning ink that is *not* a staff line. Engravers leave the
/// lead-in before the first notehead, so beat 1 does not sit at the
/// barline — note spots in the first box spread from here instead.
///
/// Returns `from_x` unchanged when no header-scale gap appears before
/// `to_x` (the box is all ink, or its gaps are mid-measure stretches —
/// a bare box with no header; no safe place to cut).
pub fn lead_in_end(image: &PageImage, system: &System, from_x: f32, to_x: f32) -> f32 {
    let width = image.width as usize;
    let x0 = (from_x.round().max(0.0) as usize).min(width);
    let x1 = (to_x.round() as usize).clamp(x0, width);
    if x1 <= x0 + 4 {
        return from_x;
    }

    // Staff-line rows to ignore (±1 for anti-aliasing), over a narrow
    // band around the staves themselves. Everything that makes up a
    // system's lead-in — brace, clefs, key and time signatures —
    // crosses the staff rows proper; measure labels and titles sit a
    // space or more above the top line and must stay out of the
    // profile: their gap to the brace is wide and would cut the
    // lead-in in the margin left of the brace, stranding the first
    // beat far from any ink.
    let space = system.staves[0].space;
    let reach = (0.4 * space).round() as usize;
    let top = (system.staves[0].lines[0].round() as i64 - reach as i64)
        .clamp(0, i64::from(image.height) - 1) as usize;
    let bottom = (system.staves[system.staves.len() - 1].lines[4].round() as i64
        + reach as i64)
        .clamp(0, i64::from(image.height) - 1) as usize;
    if bottom <= top + 4 {
        return from_x;
    }
    let mut is_line_row = vec![false; bottom - top + 1];
    for staff in &system.staves {
        for line in &staff.lines {
            let row = line.round() as i64 - top as i64;
            for offset in -1..=1 {
                let row = row + offset;
                if (0..is_line_row.len() as i64).contains(&row) {
                    is_line_row[row as usize] = true;
                }
            }
        }
    }

    // Column profile: any ink outside the staff lines.
    let dark = |x: usize| -> bool {
        (top..=bottom).any(|y| {
            !is_line_row[y - top] && is_dark(&image.rgba, width, x, y)
        })
    };

    // Walk the glyph clusters; the first gap wider than 1.5 staff
    // spaces ends the lead-in — but only if the gap is header-scale.
    // The header's own glyphs chain tightly: brace→clef ~1 space,
    // clef→key ~1.1, key→time ~1.7 — all under 1.5 except key→time,
    // which is fine to end on (a time signature right of the cut
    // survives the crop, which is exactly the meter-change case).
    // Header→first-note gaps run wider still (~2.2). A stretch wider
    // than gap_max is not a header at all: it's a bare measure whose
    // first note sits far in (a lone whole note after the barline),
    // and cutting at it would strand that note right of its own box
    // edge.
    let gap_allow = system.staves[0].space * 1.5;
    let gap_max = system.staves[0].space * 6.0;
    let mut last_ink: Option<usize> = None;
    for x in x0..x1 {
        if dark(x) {
            if let Some(previous) = last_ink {
                let gap = x - previous;
                if gap > gap_max as usize {
                    return from_x;
                }
                if gap > gap_allow as usize {
                    return (previous + x) as f32 / 2.0;
                }
            }
            last_ink = Some(x);
        }
    }
    from_x
}

/// The band's ink extent in page x: leftmost and rightmost columns
/// holding any dark pixel across the band's rows. Staff lines span
/// exactly the engraved system width, so this hugs the music — the
/// page's side margins (and any dead white a short last system left)
/// fall outside it.
pub fn band_ink_extent(image: &PageImage, band_top: f32, band_bottom: f32) -> (f32, f32) {
    let width = image.width as usize;
    let y0 = (band_top.round().max(0.0) as usize).min(image.height as usize - 1);
    let y1 = (band_bottom.round() as usize).clamp(y0 + 1, image.height as usize);
    let dark = |x: usize| -> bool { (y0..y1).any(|y| is_dark(&image.rgba, width, x, y)) };
    let mut left = None;
    let mut right = None;
    for x in 0..width {
        if dark(x) {
            if left.is_none() {
                left = Some(x);
            }
            right = Some(x);
        }
    }
    (
        left.map_or(0.0, |x| x as f32),
        right.map_or(width as f32 - 1.0, |x| x as f32),
    )
}

/// Where a repeated header should be cut from a system band: the same
/// mid-gap [`lead_in_end`] finds, except when that final glyph cluster
/// is a *time signature* — engravers print the meter only where it
/// changes, so a system whose lead-in ends in the tall two-digit
/// glyph starts a new meter and the glyph must survive the cut (the
/// crop then starts at the glyph itself). Returns the page x to crop
/// from, or `None` when there is no safe cut (no header-scale gap —
/// keep the whole band).
///
/// The height test reads ink on the *top staff only*: time signatures
/// stack two digits across the whole staff (~4 spaces), a key
/// accidental's glyph runs ~2 (stem above the loop), a clef is wide
/// (~2.7 spaces) — the height gate separates the meter from the
/// accidental, the width gate from the clef.
pub fn header_cut(image: &PageImage, system: &System, from_x: f32, to_x: f32) -> Option<f32> {
    let lead_end = lead_in_end(image, system, from_x, to_x);
    if lead_end <= from_x + 1.0 {
        return None;
    }
    let width = image.width as usize;
    let space = system.staves[0].space;

    // The top staff's ink rows, staff lines excluded — the same
    // profile lead_in_end reads, narrowed to the top staff so a low
    // ledger note under the bottom staff can't stretch a cluster.
    let reach = (0.4 * space).round() as usize;
    let top = (system.staves[0].lines[0].round() as i64 - reach as i64)
        .clamp(0, i64::from(image.height) - 1) as usize;
    let bottom = (system.staves[0].lines[4].round() as i64 + reach as i64)
        .clamp(0, i64::from(image.height) - 1) as usize;
    if bottom <= top + 4 {
        return Some(lead_end);
    }
    let mut is_line_row = vec![false; bottom - top + 1];
    for line in &system.staves[0].lines {
        let row = line.round() as i64 - top as i64;
        for offset in -1..=1 {
            let row = row + offset;
            if (0..is_line_row.len() as i64).contains(&row) {
                is_line_row[row as usize] = true;
            }
        }
    }
    let dark = |x: usize| -> bool {
        (top..=bottom).any(|y| {
            !is_line_row[y - top] && is_dark(&image.rgba, width, x, y)
        })
    };

    // Walk right→left from the lead-in's end, collecting the final
    // glyph cluster (gaps between its columns stay under half a
    // space — the digits of a time signature stack vertically with no
    // horizontal gap at all; accidentals in a key signature sit
    // tighter still) and its ink rows for the height test.
    let cluster_gap = (0.55 * space) as usize;
    let x1 = (lead_end.round() as usize).min(width.saturating_sub(1));
    let x0 = (from_x.round() as usize).min(x1);
    let mut cursor = x1;
    while cursor > x0 && !dark(cursor) {
        cursor -= 1;
    }
    if cursor == x0 && !dark(cursor) {
        return Some(lead_end);
    }
    // Scanning right→left, the first dark column is the cluster's
    // right edge; glyph_left below tracks its left edge.
    let glyph_right = cursor;
    let mut glyph_left = cursor;
    let mut glyph_rows: Vec<usize> = Vec::new();
    let mut gap = 0_usize;
    loop {
        if dark(cursor) {
            gap = 0;
            glyph_left = cursor;
            glyph_rows.extend(
                (top..=bottom)
                    .filter(|&y| !is_line_row[y - top] && is_dark(&image.rgba, width, cursor, y)),
            );
        } else {
            gap += 1;
            if gap > cluster_gap {
                break;
            }
        }
        if cursor == x0 {
            break;
        }
        cursor -= 1;
    }

    // Tall *and narrow* cluster = time signature: keep the glyph, crop
    // from it. The height gate separates the stacked digits (a full
    // staff, ~4 spaces) from a key accidental (~2 — the flat's stem
    // rides well above its loop but falls short of the staff's top);
    // the width gate separates them from a tall clef in a keyless
    // header — a clef is the final cluster there and must not survive
    // the cut.
    let min_row = glyph_rows.iter().min().copied().unwrap_or(top);
    let max_row = glyph_rows.iter().max().copied().unwrap_or(top);
    let height = (max_row - min_row) as f32;
    let cluster_width = (glyph_right - glyph_left) as f32;
    if glyph_rows.len() > 2 && height >= 2.8 * space && cluster_width <= 1.3 * space {
        Some(glyph_left as f32)
    } else {
        Some(lead_end)
    }
}

fn flush_cluster(cluster: &mut Vec<usize>, out: &mut Vec<f32>) {
    if cluster.is_empty() {
        return;
    }
    let sum: usize = cluster.iter().sum();
    out.push(sum as f32 / cluster.len() as f32);
    cluster.clear();
}

fn staff_of(group: &[f32], space: f32) -> Staff {
    let mut lines = [0.0_f32; 5];
    lines.copy_from_slice(&group[..5]);
    Staff {
        lines,
        space: space.max(1.0),
    }
}

pub(crate) fn is_dark(rgba: &[u8], width: usize, x: usize, y: usize) -> bool {
    let index = (y * width + x) * 4;
    let (r, g, b) = (rgba[index], rgba[index + 1], rgba[index + 2]);
    (u16::from(r) + u16::from(g) + u16::from(b)) / 3 < u16::from(INK_THRESHOLD)
}

/// Snap a band's header cut so the crop does not slice a glyph, as the
/// QA slice check reads it: a column is a slice risk when it carries a
/// dark vertical run of five or more rows (letters, noteheads, stems,
/// accidentals — not the 3-4 px staff lines or a ledger dash). Both
/// columns left of the cut must be risk-free. When the desired cut
/// carries ink, or sits in a hole/gap inside one tight word, the cut
/// backs up to that cluster's left edge; clusters bridge small
/// horizontal gaps only between ink sharing the same vertical band, so
/// a lyric line beside a clef does not chain into the header above it.
/// If the resulting edge still leaves a neighbour's ink in the two QA
/// columns, the cut steps left past that neighbour's cluster too. `None`
/// when the walk swallows the whole search reach — the caller keeps its
/// best cut and the QA slice check reports it.
pub(crate) fn nearest_gap_column(
    image: &PageImage,
    system: &System,
    zone_top: f32,
    zone_bottom: f32,
    desired: f32,
) -> Option<f32> {
    let width = image.width as usize;
    let top = (zone_top.round().max(0.0) as usize).min(image.height as usize - 1);
    let bottom = (zone_bottom.round() as usize).clamp(top + 1, image.height as usize);
    // Staff-line rows to ignore (±1 for anti-aliasing): the lines run
    // the system's full width, so they cross every candidate column
    // and would chain every glyph into one endless cluster. They are
    // also too thin to trip the QA slice check (a cut is reported only
    // when the columns left of it carry a dark run of 5+ rows).
    let mut is_line_row = vec![false; bottom - top];
    for staff in &system.staves {
        for line in &staff.lines {
            let row = line.round() as i64 - top as i64;
            for offset in -1..=1 {
                let row = row + offset;
                if (0..is_line_row.len() as i64).contains(&row) {
                    is_line_row[row as usize] = true;
                }
            }
        }
    }
    let pixel_dark = |x: usize, y: usize| -> bool {
        if is_line_row[y - top] {
            return false;
        }
        let index = (y * width + x) * 4;
        let mean = (u32::from(image.rgba[index])
            + u32::from(image.rgba[index + 1])
            + u32::from(image.rgba[index + 2]))
            / 3;
        mean < 250
    };
    // A column is a slice risk when it carries a dark vertical run of
    // five or more rows — the exact test the QA slice report applies
    // to the two columns left of a crop (notehead/stem/letter faces,
    // not the 3-4 px staff lines or a 2 px ledger dash).
    let risky = |x: usize| -> bool {
        let mut run = 0_usize;
        for y in top..bottom {
            if pixel_dark(x, y) {
                run += 1;
                if run >= 5 {
                    return true;
                }
            } else {
                run = 0;
            }
        }
        false
    };
    // Mark the non-staff ink rows of a column into a row set. Row
    // overlap is what distinguishes a glyph's own strokes (all share
    // its vertical band) from an unrelated neighbour sitting in the
    // same horizontal gap — a clef above a lyric line must not chain
    // the lyric into the header just because the two are a few pixels
    // apart horizontally.
    let solid_dark = |x: usize, y: usize| -> bool {
        if is_line_row[y - top] {
            return false;
        }
        let index = (y * width + x) * 4;
        let mean = (u32::from(image.rgba[index])
            + u32::from(image.rgba[index + 1])
            + u32::from(image.rgba[index + 2]))
            / 3;
        mean < 150
    };
    let mark_rows = |x: usize, rows: &mut [bool]| {
        for y in top..bottom {
            if solid_dark(x, y) {
                rows[y - top] = true;
            }
        }
    };
    let rows_overlap = |x: usize, rows: &[bool], vertical_tolerance: usize| -> bool {
        for y in top..bottom {
            if solid_dark(x, y) {
                let lo = (y - top).saturating_sub(vertical_tolerance);
                let hi = (y - top + vertical_tolerance).min(rows.len() - 1);
                if rows[lo..=hi].iter().any(|&b| b) {
                    return true;
                }
            }
        }
        false
    };
    let space = system.staves[0].space;
    let cluster_gap = (0.25 * space).max(1.0) as i64;
    let vertical_tolerance = (0.5 * space).round().max(2.0) as usize;
    let start = (desired.round() as i64).clamp(0, width as i64 - 1) as usize;
    // Walk left from `from` to the left edge of the tight glyph/word
    // cluster that contains it, bridging small horizontal gaps only
    // when the next ink shares the cluster's vertical band.
    let cluster_left_of = |from: usize| -> usize {
        let mut rows = vec![false; bottom - top];
        mark_rows(from, &mut rows);
        let mut left = from;
        let mut cursor = from as i64 - 1;
        let reach = ((bottom - top) as f32 * 0.45) as i64;
        let mut gap = 0_i64;
        while cursor >= 0 && (from as i64 - cursor) <= reach {
            let x = cursor as usize;
            if risky(x) {
                if gap > 0 && !rows_overlap(x, &rows, vertical_tolerance) {
                    break;
                }
                mark_rows(x, &mut rows);
                left = x;
                gap = 0;
            } else {
                gap += 1;
                if gap > cluster_gap {
                    break;
                }
            }
            cursor -= 1;
        }
        left
    };
    // QA-clean: the two columns left of the cut must carry no tall
    // dark run (otherwise the QA reports a glyph sliced at the edge,
    // even when only an antialias fringe of the previous glyph reaches
    // them).
    let qa_clean = |cut: usize| -> bool {
        (1..=2).all(|back| cut < back || !risky(cut - back))
    };
    let nearest_risky_left = |from: usize, limit: i64| -> Option<usize> {
        let mut x = from as i64;
        while x >= 0 && from as i64 - x <= limit {
            if risky(x as usize) {
                return Some(x as usize);
            }
            x -= 1;
        }
        None
    };
    let nearest_risky_right = |from: usize, limit: i64| -> Option<usize> {
        let mut x = from as i64;
        while x < width as i64 && x - from as i64 <= limit {
            if risky(x as usize) {
                return Some(x as usize);
            }
            x += 1;
        }
        None
    };

    let mut cut = if risky(start) {
        cluster_left_of(start)
    } else {
        // A white column can still be a hole inside a glyph or the gap
        // between letters of one word. If ink close on both sides
        // shares a vertical band, the column belongs to that cluster:
        // back up to its left edge rather than slicing the word.
        let left_ink = nearest_risky_left(start.saturating_sub(1), cluster_gap);
        let right_ink = nearest_risky_right(start + 1, cluster_gap);
        match (left_ink, right_ink) {
            (Some(left), Some(right)) => {
                let mut rows = vec![false; bottom - top];
                mark_rows(left, &mut rows);
                if rows_overlap(right, &rows, vertical_tolerance) {
                    cluster_left_of(start)
                } else {
                    start
                }
            }
            _ => start,
        }
    };
    // If the cut is too close to ink on its left, the QA reads the
    // crop as a sliced glyph. Back up past that neighbour's cluster
    // (keeping it whole) rather than leaving a fringe behind.
    let reach = ((bottom - top) as f32 * 0.45) as i64;
    loop {
        if qa_clean(cut) {
            break;
        }
        let Some(left) = nearest_risky_left(cut.saturating_sub(1), 2) else {
            break;
        };
        let next = cluster_left_of(left);
        if next >= cut {
            break;
        }
        if (start as i64 - next as i64) > reach {
            // Refuse walks that swallowed the whole reach: that is not
            // a glyph cluster, it is a chain the profile can't split.
            break;
        }
        cut = next;
    }
    if (start as i64 - cut as i64) > reach && cut != start {
        return None;
    }
    Some(cut as f32)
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

    /// Draws a synthetic grand-staff page: two staves of five lines
    /// each, N systems stacked vertically, barlines between measures,
    /// and a title far above the first system.
    fn synthetic_page(systems: usize, measures: usize) -> PageImage {
        let width = 800_usize;
        let (space, line_gap) = (10_usize, 2_usize); // 2-px lines, 10-px spaces
        let staff_height = (line_gap + space) * 4; // line 0 → line 4
        // The inter-staff gap is clearly larger than the line gap —
        // that's the distinction the staff grouping keys on.
        let staff_pitch = staff_height + 40;
        let system_height = staff_pitch + staff_height + 30; // both staves + gap
        let height = 120 + systems * system_height + 60;
        let mut rgba = vec![255_u8; width * height * 4];

        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
            rgba[index + 3] = 255;
        };

        for system in 0..systems {
            let top = 120 + system * system_height;
            for staff in 0..2 {
                for line in 0..5 {
                    let y = top + (line_gap + space) * line + staff * staff_pitch;
                    for x in 40..width - 40 {
                        fill(x, y, &mut rgba);
                    }
                }
            }
            // Barlines: system-start barline plus one per measure,
            // spanning the system's full staff height.
            let bottom = top + staff_pitch + staff_height;
            for measure in 0..=measures {
                let x = 40 + measure * 100;
                for y in top..=bottom {
                    fill(x, y, &mut rgba);
                }
            }
        }
        // A "title" that is wide but not page-wide.
        for x in 200..500 {
            for y in 30..44 {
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
    fn finds_systems_lines_and_measure_boxes() {
        let image = synthetic_page(3, 4); // start barline + 4 measure ends
        let systems = detect_systems(&image, 2);
        assert_eq!(systems.len(), 3, "all systems found: {systems:?}");
        for system in &systems {
            assert_eq!(system.staves.len(), 2, "grand staff: {system:?}");
            assert_eq!(system.staves[0].lines.len(), 5);
            assert_eq!(system.barlines.len(), 5, "start + 4 ends: {system:?}");
            let boxes = system.measure_boxes();
            assert_eq!(boxes.len(), 4, "one box per measure: {boxes:?}");
            assert!(boxes[0].0 < boxes[0].1);
        }
        // Systems are ordered top to bottom and their bands never
        // overlap.
        for pair in systems.windows(2) {
            assert!(pair[0].band_bottom <= pair[1].band_top + 1.0);
        }
    }

    #[test]
    fn barline_coverage_rejects_stems_and_braces() {
        let image = synthetic_page(1, 2);
        // A tall-but-wide brace column: spans the system, too wide.
        let width = image.width as usize;
        let mut rgba = image.rgba.clone();
        for y in 120..190 {
            for x in 300..320 {
                let index = (y * width + x) * 4;
                rgba[index] = 20;
                rgba[index + 1] = 20;
                rgba[index + 2] = 20;
            }
        }
        let systems = detect_systems(&PageImage { width: image.width, height: image.height, rgba }, 2);
        assert_eq!(systems.len(), 1);
        let first = systems[0].barlines.first().copied().unwrap_or(0.0);
        let last = systems[0].barlines.last().copied().unwrap_or(0.0);
        assert!((last - first).abs() > 100.0, "brace must not split measures");
    }

    #[test]
    fn single_staff_pages_work() {
        let image = synthetic_page(2, 3);
        // Same page, but grouped one staff per system: the detector
        // pairs staves per the caller's count, not the drawing's.
        let systems = detect_systems(&image, 1);
        assert_eq!(systems.len(), 4, "each staff its own system: {systems:?}");
        assert!(systems.iter().all(|system| system.staves.len() == 1));
    }

    #[test]
    fn lead_in_ends_at_the_first_wide_gap() {
        // Clef-ish ink hugging the left edge, a key-signature blob,
        // then a wide gap before the first notehead.
        let image = synthetic_page(1, 2);
        let width = image.width as usize;
        let mut rgba = image.rgba.clone();
        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
        };
        // System 1 spans rows 120..256; staves' line rows near 120..168
        // and 160..208 (pitched 40px apart). Ink between the lines:
        for y in 122..256 {
            if y % 12 < 5 {
                continue; // leave the staff-line neighborhood alone
            }
            for x in 50..60 {
                fill(x, y, &mut rgba); // clef-ish
            }
            for x in 70..76 {
                fill(x, y, &mut rgba); // key-ish
            }
            // notehead at 120..130, after a ~44px gap
            for x in 120..130 {
                fill(x, y, &mut rgba);
            }
        }
        let inked = PageImage { width: image.width, height: image.height, rgba };
        let systems = detect_systems(&inked, 2);
        assert_eq!(systems.len(), 1);
        let system = &systems[0];
        let end = super::lead_in_end(&inked, system, 40.0, 140.0);
        assert!(
            (94.0..120.0).contains(&end),
            "lead-in must end in the gap before the notehead: {end}"
        );
    }

    #[test]
    fn a_split_double_barline_fuses_into_one() {
        // A final double barline (thin stroke, 3-px gap, thick stroke)
        // drawn as two clusters — as engravers print it, and as a
        // dropout would split it.
        let image = synthetic_page(1, 2);
        let width = image.width as usize;
        let mut rgba = image.rgba.clone();
        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
        };
        // Between the last two real barlines (at 140 and 240): thin
        // stroke at 190, thick stroke at 205–210, over the system's
        // full row span (120..256).
        for y in 120..256 {
            fill(190, y, &mut rgba);
            for x in 205..211 {
                fill(x, y, &mut rgba);
            }
        }
        let systems = detect_systems(&PageImage { width: image.width, height: image.height, rgba }, 2);
        assert_eq!(systems.len(), 1);
        let barlines: Vec<f32> = systems[0]
            .barlines
            .iter()
            .copied()
            .filter(|x| *x > 150.0 && *x < 230.0)
            .collect();
        assert_eq!(
            barlines.len(),
            1,
            "thin+thick 15 px apart must fuse: {barlines:?}"
        );
        assert!(
            (barlines[0] - 200.0).abs() <= 1.0,
            "fused center spans both strokes: {barlines:?}"
        );
    }

    #[test]
    fn blank_pages_yield_nothing() {
        let blank = PageImage {
            width: 400,
            height: 300,
            rgba: vec![255; 400 * 300 * 4],
        };
        assert!(detect_systems(&blank, 2).is_empty());
    }

    #[test]
    fn gap_snap_does_not_chain_a_lyric_into_the_clef_above_it() {
        let image = synthetic_page(1, 2);
        let width = image.width as usize;
        let mut rgba = image.rgba.clone();
        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
        };
        // Header clef high on the staff, then a lyric letter two pixels
        // to its right but on a disjoint vertical band.
        for y in 130..160 {
            for x in 55..=62 {
                fill(x, y, &mut rgba);
            }
        }
        for y in 180..195 {
            for x in 65..=75 {
                fill(x, y, &mut rgba);
            }
        }
        let page = PageImage { width: image.width, height: image.height, rgba };
        let systems = detect_systems(&page, 2);
        let system = &systems[0];
        let cut = nearest_gap_column(&page, system, 100.0, 300.0, 70.0)
            .expect("a clean glyph edge exists");
        assert_eq!(cut, 65.0, "cut lands at the lyric's left edge, not the clef's");
        // The two columns left of the crop carry no tall ink (QA-clean).
        for x in 63..65 {
            let mut run = 0;
            for y in 100..300 {
                let dark = {
                    let index = (y * width + x) * 4;
                    (u16::from(page.rgba[index])
                        + u16::from(page.rgba[index + 1])
                        + u16::from(page.rgba[index + 2]))
                        / 3
                        < 150
                };
                run = if dark { run + 1 } else { 0 };
                assert!(run < 5, "column {x} left of cut has a tall ink run");
            }
        }
    }
}
