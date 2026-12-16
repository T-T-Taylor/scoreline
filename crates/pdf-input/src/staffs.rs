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
}
