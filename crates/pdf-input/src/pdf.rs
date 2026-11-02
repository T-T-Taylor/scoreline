//! PDF rasterization: pdfium (loaded at runtime) draws each page into a
//! PNG sized for OMR.
//!
//! pdfium-render dlopens `libpdfium.so` — it is never linked at build
//! time, so the library is a runtime concern: put it on the loader path or
//! point `SCORELINE_PDFIUM_LIB` at the file. Machines without it get
//! [`PdfInputError::PdfiumUnavailable`].

use std::path::{Path, PathBuf};

use pdfium_render::prelude::*;

use crate::PdfInputError;

/// Binds pdfium, preferring an explicit library file from
/// `SCORELINE_PDFIUM_LIB`, then the system loader path.
fn bind_pdfium() -> Result<Pdfium, PdfInputError> {
    let bindings = match std::env::var("SCORELINE_PDFIUM_LIB") {
        Ok(path) if !path.is_empty() => Pdfium::bind_to_library(&path),
        _ => Pdfium::bind_to_system_library(),
    };
    bindings
        .map(Pdfium::new)
        .map_err(|error| PdfInputError::PdfiumUnavailable(error.to_string()))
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
