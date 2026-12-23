//! The cheap pre-OMR gate: does a rendered page carry staff lines?
//!
//! oemer assumes every page has music; on a page without staves its
//! staff-line postprocessing crashes (`max()` over an empty staff list
//! — cover, title and copyright pages in published score books).
//! `page_has_staves` screens each rendered page before OMR so those
//! pages skip it entirely and contribute no notes.

use std::path::Path;

/// Whether the page image shows at least one full staff: thin dark
/// rows spanning nearly the full width, appearing in groups (5 lines
/// per staff, usually several systems per page).
///
/// Requiring *thin* rows — mostly dark with mostly light rows a
/// couple of pixels away — rules out cover art (broad dark regions
/// are not thin lines), and requiring a full staff's worth of them
/// rules out decorative rules and image edges. An unreadable image
/// defaults to `true`: let oemer try and surface its own error rather
/// than silently dropping a page the detector couldn't read.
pub fn page_has_staves(image_path: &Path) -> bool {
    let Ok(decoded) = image::open(image_path) else {
        return true;
    };
    let gray = decoded.into_luma8();
    let (width, height) = (gray.width() as usize, gray.height() as usize);
    if width == 0 || height < 8 {
        return true;
    }
    let dark = 128_u8;
    let raw = gray.as_raw();
    let row_dark_fraction = |y: usize| -> f32 {
        let row = &raw[y * width..y * width + width];
        let dark_count = row.iter().filter(|&&pixel| pixel < dark).count();
        dark_count as f32 / width as f32
    };
    let fractions: Vec<f32> = (0..height).map(row_dark_fraction).collect();

    // Count *lines*, not rows: consecutive thin-dark rows are one
    // physical line (its thickness in pixels), so a 3 px-thick rule
    // contributes one line, not three. One staff carries 5 lines; a
    // page with any music has at least that.
    let mut lines = 0_usize;
    let mut in_line = false;
    for y in 2..height - 4 {
        let thin_dark = fractions[y] > 0.6 && fractions[y - 2] < 0.15 && fractions[y + 2] < 0.15;
        match (thin_dark, in_line) {
            (true, false) => {
                lines += 1;
                in_line = true;
            }
            (false, _) => in_line = false,
            (true, true) => {}
        }
    }
    lines >= 5
}

/// Detects each staff system's vertical span (top staff line to bottom
/// staff line) in page-image pixels, top to bottom.
///
/// This is the lightweight sibling of the sheet crate's full system
/// detector: only the horizontal staff lines are needed, to group a
/// page's printed time signatures by system. A page whose staff lines
/// can't be grouped cleanly into `staves_per_system` staves returns an
/// empty list (the caller then leaves the OMR transcript untouched).
pub(crate) fn staff_system_bands(image_path: &Path, staves_per_system: usize) -> Vec<(f32, f32)> {
    let staves_per_system = staves_per_system.max(1);
    let Ok(decoded) = image::open(image_path) else {
        return Vec::new();
    };
    let gray = decoded.into_luma8();
    let (width, height) = (gray.width() as usize, gray.height() as usize);
    if width == 0 || height < 8 {
        return Vec::new();
    }
    let raw = gray.as_raw();
    let mut longest = vec![0_usize; height];
    for (y, slot) in longest.iter_mut().enumerate() {
        let row = &raw[y * width..(y + 1) * width];
        let mut run = 0_usize;
        let mut best = 0_usize;
        for &pixel in row {
            if pixel < 150 {
                run += 1;
                best = best.max(run);
            } else {
                run = 0;
            }
        }
        *slot = best;
    }
    let page_max = longest.iter().copied().max().unwrap_or(0);
    if page_max < 40 {
        return Vec::new();
    }
    let threshold = (page_max as f32 * 0.75) as usize;
    let mut line_rows: Vec<f32> = Vec::new();
    let mut cluster: Vec<usize> = Vec::new();
    let mut cluster_end: i64 = -10;
    let flush = |cluster: &mut Vec<usize>, line_rows: &mut Vec<f32>| {
        if !cluster.is_empty() {
            let centre = cluster.iter().sum::<usize>() as f32 / cluster.len() as f32;
            line_rows.push(centre);
            cluster.clear();
        }
    };
    for (y, &best) in longest.iter().enumerate() {
        if best >= threshold {
            if (y as i64 - cluster_end) <= 3 && !cluster.is_empty() {
                cluster.push(y);
            } else {
                flush(&mut cluster, &mut line_rows);
                cluster.push(y);
            }
            cluster_end = y as i64;
        }
    }
    flush(&mut cluster, &mut line_rows);
    if line_rows.len() < 5 {
        return Vec::new();
    }
    let mut gaps: Vec<f32> = line_rows
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .filter(|gap| *gap > 0.0)
        .collect();
    if gaps.is_empty() {
        return Vec::new();
    }
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let space = gaps[gaps.len() / 2].max(1.0);
    let gap_limit = space * 1.9;
    let mut staves: Vec<(f32, f32)> = Vec::new();
    let mut group: Vec<f32> = vec![line_rows[0]];
    for pair in line_rows.windows(2) {
        if pair[1] - pair[0] <= gap_limit {
            group.push(pair[1]);
        } else {
            if group.len() == 5 {
                staves.push((group[0], group[4]));
            }
            group = vec![pair[1]];
        }
    }
    if group.len() == 5 {
        staves.push((group[0], group[4]));
    }
    staves
        .chunks(staves_per_system)
        .filter(|chunk| chunk.len() == staves_per_system)
        .map(|chunk| (chunk[0].0, chunk[chunk.len() - 1].1))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbaImage;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn save(image: &RgbaImage) -> std::path::PathBuf {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "scoreline-staffs-{}-{}.png",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        image.save(&path).unwrap();
        path
    }

    fn white(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_pixel(width, height, image::Rgba([255, 255, 255, 255]))
    }

    /// `lines`: (y, thickness) full-width dark bars on white.
    fn with_bars(width: u32, height: u32, bars: &[(u32, u32)]) -> RgbaImage {
        let mut image = white(width, height);
        for &(y, thickness) in bars {
            for dy in 0..thickness {
                for x in 0..width {
                    image.put_pixel(x, y + dy, image::Rgba([20, 20, 20, 255]));
                }
            }
        }
        image
    }

    #[test]
    fn a_page_with_staffs_passes() {
        // Two systems of five lines each, 3 px thick, 20 px apart.
        let mut bars = Vec::new();
        for system in 0..2 {
            for line in 0..5 {
                bars.push((100 + system * 200 + line * 20, 3));
            }
        }
        let path = save(&with_bars(800, 1100, &bars));
        assert!(page_has_staves(&path));
    }

    #[test]
    fn a_blank_page_fails() {
        let path = save(&white(800, 1100));
        assert!(!page_has_staves(&path));
    }

    #[test]
    fn text_like_pages_fail() {
        // Sparse dark specks (text) never reach the row threshold.
        let mut image = white(800, 1100);
        for y in (50..1000).step_by(30) {
            for x in (60..740).step_by(7) {
                image.put_pixel(x, y, image::Rgba([40, 40, 40, 255]));
            }
        }
        let path = save(&image);
        assert!(!page_has_staves(&path));
    }

    #[test]
    fn cover_art_fails() {
        // A broad dark region (cover photo): dark rows lack light
        // rows two pixels away, so nothing counts as a thin line.
        let mut image = white(800, 1100);
        for y in 500..1100 {
            for x in 0..800 {
                image.put_pixel(x, y, image::Rgba([60, 60, 60, 255]));
            }
        }
        let path = save(&image);
        assert!(!page_has_staves(&path));
    }

    #[test]
    fn decorative_rules_fail() {
        // Three thin full-width rules: under a full staff's five.
        let bars = [(100, 2), (300, 2), (900, 2)];
        let path = save(&with_bars(800, 1100, &bars));
        assert!(!page_has_staves(&path));
    }

    #[test]
    fn system_bands_group_two_staves_per_system() {
        // Two grand-staff systems: five lines per staff, 20 px apart
        // inside a staff, 100 px between the two staves of a system,
        // and a wider gap between systems.
        let mut bars = Vec::new();
        for system in 0..2u32 {
            let top = 100 + system * 500;
            for line in 0..5u32 {
                bars.push((top + line * 20, 3));
            }
            for line in 0..5u32 {
                bars.push((top + 200 + line * 20, 3));
            }
        }
        let path = save(&with_bars(800, 1200, &bars));
        let bands = staff_system_bands(&path, 2);
        assert_eq!(bands.len(), 2);
        assert!((bands[0].0 - 101.0).abs() < 2.0);
        assert!((bands[0].1 - 381.0).abs() < 2.0);
        assert!((bands[1].0 - 601.0).abs() < 2.0);
        assert!((bands[1].1 - 881.0).abs() < 2.0);
    }
}
