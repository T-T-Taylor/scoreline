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

/// Whether a PDF font is a music-notation font.
pub fn is_notation_font(font: &str) -> bool {
    NOTATION_FONTS.iter().any(|name| {
        font.to_ascii_lowercase()
            .contains(&name.to_ascii_lowercase())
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
