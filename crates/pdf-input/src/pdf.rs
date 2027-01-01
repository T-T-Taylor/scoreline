//! PDF rasterization: pdfium (loaded at runtime) draws each page into a
//! PNG sized for OMR.
//!
//! pdfium-render dlopens `libpdfium.so` — it is never linked at build
//! time, so the library is a runtime concern: `SCORELINE_PDFIUM_LIB`
//! wins, then a dev checkout's own copy under `testdata/lib`, then the
//! loader path. Machines with none of those get
//! [`PdfInputError::PdfiumUnavailable`].

use std::path::{Path, PathBuf};

use pdfium_render::prelude::*;

use crate::PdfInputError;

/// One notation-font glyph on a page, in page-image pixels.
///
/// A born-digital score (Finale, Sibelius, Dorico, MuseScore) prints
/// noteheads as glyphs of a notation font, not as scanned blobs. The
/// PDF content stream carries each glyph's exact position and its ink
/// box, so a vector score never needs optical head detection: the
/// noteheads are known to the pixel. This is also how a dynamics mark
/// ("F" in Times) can never be mistaken for a low notehead — it is a
/// different font.
#[derive(Debug, Clone, PartialEq)]
pub struct PageGlyph {
    /// Glyph ink-box centre, page-image x / y (y increases downward).
    pub x: f32,
    pub y: f32,
    /// Ink box, page-image pixels, y increasing downward.
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    /// Embedded font name, e.g. `AAAAAB+Maestro`.
    pub font: String,
    /// The glyph's Unicode mapping (informational; maps are unreliable
    /// across notation fonts, geometry is not).
    pub symbol: char,
}

/// The notation fonts whose glyphs can be noteheads. Names are matched
/// as substrings because PDF embeds subset them (`AAAAAB+Maestro`).
const NOTATION_FONTS: [&str; 12] = [
    "Maestro",
    "Engraver",
    "Opus",
    "Sonata",
    "Bravura",
    "Petaluma",
    "Emmentaler",
    "MScore",
    "Leland",
    "Leipzig",
    "Sebastian",
    "Finale",
];

/// Whether a PDF font carries song lyrics (FinaleLyrics, Lyrics, ...).
/// Lyric lines set under the staves can clear the title height gate and
/// sit in the page's top third on continuation pages; they are never
/// movement titles.
pub fn is_lyric_font(font: &str) -> bool {
    font.to_ascii_lowercase().contains("lyric")
}

/// Whether a PDF font is a music-notation font.
pub fn is_notation_font(font: &str) -> bool {
    let lower = font.to_ascii_lowercase();
    // Finale ships its text faces with the same vendor prefix as its
    // music faces ("FinaleLyrics", "FinaleText", "FinaleNumbers").
    // "FinaleLyrics" matched the generic "Finale" entry and its round
    // letter bowls ("o", "e", "m") passed the notehead glyph gate as
    // hollow heads — lyrics light up as ghost notes. A text face is
    // never a notation font however it is branded.
    const TEXT_FACES: [&str; 6] = ["lyric", "text", "number", "script", "chord", "fret"];
    if TEXT_FACES.iter().any(|tag| lower.contains(tag)) {
        return false;
    }
    NOTATION_FONTS.iter().any(|name| {
        lower.contains(&name.to_ascii_lowercase())
    })
}

/// Extracts every notation-font glyph on every page, in page-image
/// pixels at `dpi`.
///
/// Returns one empty list per page for a scanned PDF (no text layer) or
/// a PDF with no notation fonts, so callers can fall back to raster
/// detection without treating this as an error.
pub fn page_glyphs(pdf_path: &Path, dpi: u32) -> Result<Vec<Vec<PageGlyph>>, PdfInputError> {
    let pdfium = bind_pdfium()?;
    let document = pdfium.load_pdf_from_file(pdf_path, None)?;
    let mut pages = Vec::with_capacity(document.pages().len() as usize);
    for index in 0..document.pages().len() {
        let page = document.pages().get(index)?;
        // Rotated pages render rotated but text coordinates stay in
        // unrotated page space; skip the fast path there and let the
        // raster detector place heads. (Straight PDF scores are the
        // overwhelming case.)
        if !matches!(page.rotation(), Ok(PdfPageRenderRotation::None)) {
            pages.push(Vec::new());
            continue;
        }
        let page_width = page.width().value;
        let page_height = page.height().value;
        if page_width <= 0.0 || page_height <= 0.0 {
            pages.push(Vec::new());
            continue;
        }
        // The rasterizer pins the target width; height follows the same
        // uniform scale.
        let target_width = (page_width * dpi as f32 / 72.0).round().max(1000.0);
        let scale = target_width / page_width;
        let Ok(text) = page.text() else {
            pages.push(Vec::new());
            continue;
        };
        let mut glyphs = Vec::new();
        for ch in text.chars().iter() {
            let font = ch.font_name();
            if !is_notation_font(&font) {
                continue;
            }
            let Ok(bounds) = ch.tight_bounds() else {
                continue;
            };
            let (left, right) = (bounds.left().value * scale, bounds.right().value * scale);
            // PDF text coordinates have y increasing upward; page
            // images have it increasing downward.
            let top = (page_height - bounds.top().value) * scale;
            let bottom = (page_height - bounds.bottom().value) * scale;
            let (top, bottom) = (top.min(bottom), top.max(bottom));
            if right <= left || bottom <= top {
                continue;
            }
            glyphs.push(PageGlyph {
                x: (left + right) * 0.5,
                y: (top + bottom) * 0.5,
                left,
                top,
                right,
                bottom,
                font,
                symbol: ch.unicode_char().unwrap_or('\u{fffd}'),
            });
        }
        pages.push(glyphs);
    }
    Ok(pages)
}

/// Extracts each page's printed *title* — the large text line a
/// songbook prints above the first system — in page order.
///
/// A title page opens a new song (movement): the strip keeps that
/// page's clef/key/time header instead of splicing its first system
/// into the previous song's run. Detection reads the PDF's text layer,
/// so scanned PDFs return one `None` per page (the strip then keeps
/// cutting repeated headers as before). A title is a large glyph line
/// (≥ 1.3% of the page height — body text and side notes run ~0.9%,
/// titles ~2%) in the page's top third.
pub fn page_titles(pdf_path: &Path, dpi: u32) -> Result<Vec<Option<String>>, PdfInputError> {
    let pdfium = bind_pdfium()?;
    let document = pdfium.load_pdf_from_file(pdf_path, None)?;
    let mut pages = Vec::with_capacity(document.pages().len() as usize);
    for index in 0..document.pages().len() {
        let page = document.pages().get(index)?;
        if !matches!(page.rotation(), Ok(PdfPageRenderRotation::None)) {
            pages.push(None);
            continue;
        }
        let page_width = page.width().value;
        let page_height = page.height().value;
        if page_width <= 0.0 || page_height <= 0.0 {
            pages.push(None);
            continue;
        }
        let target_width = (page_width * dpi as f32 / 72.0).round().max(1000.0);
        let scale = target_width / page_width;
        let Ok(text) = page.text() else {
            pages.push(None);
            continue;
        };
        // (left, right, top, bottom, symbol) in page-image pixels.
        let mut glyphs: Vec<(f32, f32, f32, f32, char)> = Vec::new();
        for ch in text.chars().iter() {
            let font = ch.font_name();
            if is_notation_font(&font) || is_lyric_font(&font) {
                continue;
            }
            let Ok(bounds) = ch.tight_bounds() else {
                continue;
            };
            let (left, right) = (bounds.left().value * scale, bounds.right().value * scale);
            let top = (page_height - bounds.top().value) * scale;
            let bottom = (page_height - bounds.bottom().value) * scale;
            let (top, bottom) = (top.min(bottom), top.max(bottom));
            if right <= left || bottom <= top {
                continue;
            }
            glyphs.push((left, right, top, bottom, ch.unicode_char().unwrap_or(' ')));
        }
        pages.push(find_title(&glyphs, page_height * scale));
    }
    Ok(pages)
}

/// Picks a page's title line among its non-notation glyphs: glyphs
/// clustered by vertical overlap, then the tallest line that clears the
/// title height gate and sits in the top third of the page.
fn find_title(glyphs: &[(f32, f32, f32, f32, char)], page_height: f32) -> Option<String> {
    struct Line {
        top: f32,
        bottom: f32,
        height: f32,
        glyphs: Vec<(f32, f32, char)>,
    }
    let mut lines: Vec<Line> = Vec::new();
    for &(left, right, top, bottom, symbol) in glyphs {
        let height = bottom - top;
        let center = (top + bottom) * 0.5;
        let line = lines.iter_mut().find(|line| {
            let line_center = (line.top + line.bottom) * 0.5;
            let span = line.height.max(height);
            (line_center - center).abs() <= 0.5 * span && (line.top - top).abs() <= 0.45 * span
        });
        match line {
            Some(line) => {
                line.top = line.top.min(top);
                line.bottom = line.bottom.max(bottom);
                line.height = (line.bottom - line.top).max(line.height);
                line.glyphs.push((left, right, symbol));
            }
            None => lines.push(Line {
                top,
                bottom,
                height,
                glyphs: vec![(left, right, symbol)],
            }),
        }
    }
    let title = lines
        .into_iter()
        .filter(|line| {
            let center = (line.top + line.bottom) * 0.5;
            line.height >= 0.013 * page_height && center <= 0.35 * page_height
        })
        .max_by(|a, b| {
            a.height
                .partial_cmp(&b.height)
                .unwrap_or(std::cmp::Ordering::Equal)
        })?;
    let height = title.height.max(1.0);
    let mut chars = title.glyphs;
    chars.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut text = String::new();
    let mut last_right: Option<f32> = None;
    for (left, right, symbol) in chars {
        if let Some(previous) = last_right {
            if left - previous > 0.25 * height && !symbol.is_whitespace() && !text.ends_with(' ') {
                text.push(' ');
            }
        }
        text.push(symbol);
        last_right = Some(last_right.map_or(right, |previous| previous.max(right)));
    }
    let text = text.trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Binds pdfium, in order: an explicit library file from
/// `SCORELINE_PDFIUM_LIB`, a dev checkout's own copy under
/// `testdata/lib` (the workspace fixture, gitignored), then the system
/// loader path.
fn bind_pdfium() -> Result<Pdfium, PdfInputError> {
    match std::env::var("SCORELINE_PDFIUM_LIB") {
        Ok(path) if !path.is_empty() => {
            return Pdfium::bind_to_library(&path)
                .map(Pdfium::new)
                .map_err(|error| PdfInputError::PdfiumUnavailable(error.to_string()));
        }
        _ => {}
    }
    if let Some(dev) = dev_library() {
        match Pdfium::bind_to_library(&dev).map(Pdfium::new) {
            Ok(pdfium) => return Ok(pdfium),
            Err(error) => eprintln!(
                "scoreline-pdf-input: {dev:?} exists but won't load ({error}); trying the system loader"
            ),
        }
    }
    Pdfium::bind_to_system_library()
        .map(Pdfium::new)
        .map_err(|error| PdfInputError::PdfiumUnavailable(error.to_string()))
}

/// The dev checkout's pdfium copy: under the workspace's own
/// `testdata/lib`, i.e. two ancestor directories above this crate's
/// manifest dir. The path is baked in at build time and only *used*
/// when the file exists at run time — shipped binaries built from a dev
/// checkout simply fall through if the fixture isn't there.
fn dev_library() -> Option<PathBuf> {
    #[cfg(windows)]
    const DEV_LIBRARY: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "\\..\\..\\testdata\\lib\\pdfium.dll"
    );
    #[cfg(not(windows))]
    const DEV_LIBRARY: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../testdata/lib/libpdfium.so"
    );

    if Path::new(DEV_LIBRARY).is_file() {
        Some(PathBuf::from(DEV_LIBRARY))
    } else {
        None
    }
}

/// Renders every page of `pdf_path` into PNGs inside `scratch`, sized to
/// `dpi`, and returns the image paths in page order.
///
/// OMR models are trained on roughly 2000-px-wide images; at 300 DPI an
/// A4 page renders ≈2480 px wide, which lands in that range.
pub fn render_pages(
    pdf_path: &Path,
    dpi: u32,
    scratch: &Path,
) -> Result<Vec<PathBuf>, PdfInputError> {
    let pdfium = bind_pdfium()?;
    let document = pdfium.load_pdf_from_file(pdf_path, None)?;
    let page_count = document.pages().len();

    let mut images = Vec::with_capacity(page_count as usize);
    for index in 0..page_count {
        let page = document.pages().get(index)?;
        // Points are 1/72 inch: scale to the requested DPI.
        let target_width = (page.width().value * dpi as f32 / 72.0).round() as i32;
        let config = PdfRenderConfig::new()
            .set_target_width(target_width.max(1000))
            .render_annotations(false);
        let bitmap = page.render_with_config(&config)?;
        let path = scratch.join(format!("page-{}.png", index + 1));
        bitmap
            .as_image()
            .save(&path)
            .map_err(|error| PdfInputError::PdfiumRender {
                page: index as usize,
                message: error.to_string(),
            })?;
        images.push(path);
    }
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::{find_title, is_lyric_font, is_notation_font};

    #[test]
    fn notation_fonts_exclude_finale_text_faces() {
        assert!(is_notation_font("AAAAAB+Maestro"));
        assert!(is_notation_font("AAAAAB+FinaleMaestro"));
        assert!(!is_notation_font("AAAAAC+FinaleLyrics"));
        assert!(!is_notation_font("AAAAAD+FinaleText"));
        assert!(!is_notation_font("TimesNewRoman"));
    }

    #[test]
    fn lyric_fonts_are_not_title_candidates() {
        assert!(is_lyric_font("AAAAAC+FinaleLyrics"));
        assert!(is_lyric_font("TimesNewRoman-Lyrics"));
        assert!(!is_lyric_font("TimesNewRomanPSMT"));
        assert!(!is_lyric_font("AAAAAB+Maestro"));
    }

    #[test]
    fn a_large_title_line_is_found_and_smaller_lines_are_ignored() {
        // A letter page at 300 dpi is ~3300 px tall.
        let page_height = 3300.0;
        let mut glyphs = Vec::new();
        // Side notes at the top: ~32 px tall (0.97% of the page).
        for (i, ch) in "Side Notes about the carol".chars().enumerate() {
            let x = 180.0 + i as f32 * 22.0;
            glyphs.push((x, x + 18.0, 240.0, 272.0, ch));
        }
        // The title line: 68 px tall (2.1%), in the top third. Word
        // gaps are wider than the 0.25·height word-space threshold.
        let mut x = 1000.0;
        for ch in "The First Noel".chars() {
            if ch == ' ' {
                x += 34.0;
                continue;
            }
            glyphs.push((x, x + 28.0, 620.0, 688.0, ch));
            x += 34.0;
        }
        // A footer: tall enough, but below the top third.
        for (i, ch) in "Footer".chars().enumerate() {
            let x = 800.0 + i as f32 * 60.0;
            glyphs.push((x, x + 28.0, 3050.0, 3120.0, ch));
        }
        assert_eq!(
            find_title(&glyphs, page_height).as_deref(),
            Some("The First Noel")
        );
    }

    #[test]
    fn a_page_with_only_body_text_has_no_title() {
        let glyphs: Vec<(f32, f32, f32, f32, char)> = "Allegro"
            .chars()
            .enumerate()
            .map(|(i, ch)| {
                let x = 500.0 + i as f32 * 22.0;
                (x, x + 18.0, 500.0, 532.0, ch)
            })
            .collect();
        assert_eq!(find_title(&glyphs, 3300.0), None);
    }
}
