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
    const DEV_LIBRARY: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "\\..\\..\\testdata\\lib\\pdfium.dll");
    #[cfg(not(windows))]
    const DEV_LIBRARY: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/lib/libpdfium.so");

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
            .map_err(|error| PdfInputError::PdfiumRender { page: index as usize, message: error.to_string() })?;
        images.push(path);
    }
    Ok(images)
}
