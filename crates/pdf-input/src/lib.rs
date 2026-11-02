//! Sheet-music PDF input: rasterizes a PDF's pages, transcribes each page
//! with the [oemer](https://github.com/BreezeWhite/oemer) OMR subprocess,
//! and parses the resulting MusicXML into [`NoteEvent`]s.
//!
//! The pipeline is a chain of three replaceable stages:
//!
//! 1. [`pdf::render_pages`] — pdfium (dynamically loaded at runtime) draws
//!    each page at a chosen DPI into a PNG.
//! 2. [`omr::transcribe_page`] — the `oemer` command-line tool turns one
//!    page image into MusicXML. Deskewing is disabled by default: PDF
//!    renders are inherently straight, and oemer's docs suggest disabling
//!    it when the input can't be skewed.
//! 3. [`musicxml::notes_from_musicxml`] — pure parsing into note events,
//!    fully unit-tested offline.
//!
//! External dependencies are *runtime-optional*: a machine without the
//! pdfium library or without oemer installed gets a precise
//! [`PdfInputError`] (`PdfiumUnavailable` / `OmerUnavailable`) instead of a
//! build failure, and tests skip gracefully — the same convention as the
//! GPU and fixture-dependent tests elsewhere in the workspace. Set
//! `SCORELINE_PDFIUM_LIB` to the library file's path when pdfium isn't on
//! the default loader path.
//!
//! Multi-page scores are transcribed page by page and merged sequentially
//! in time: page *n*'s notes start after page *n−1*'s last note ends. Each
//! page keeps its own tempo map.

pub mod musicxml;
pub mod omr;
pub mod pdf;

use std::path::Path;

use scoreline_core::NoteEvent;

use crate::musicxml::MusicXmlError;
use pdfium_render::prelude::PdfiumError;

/// Everything the PDF→notes pipeline can fail with.
#[derive(Debug, thiserror::Error)]
pub enum PdfInputError {
    /// The pdfium shared library couldn't be found or loaded. Install it
    /// (e.g. from the `pypdfium2` wheel or the pdfium-binaries releases)
    /// and point `SCORELINE_PDFIUM_LIB` at the file, or put it on the
    /// loader path.
    #[error("pdfium library unavailable: {0}")]
    PdfiumUnavailable(String),
    /// pdfium refused to open or render the document.
    #[error("pdf error: {0}")]
    Pdf(#[from] PdfiumError),
    /// The `oemer` command isn't installed (or isn't on `PATH`).
    /// `pip install oemer` provides it.
    #[error("oemer OMR tool unavailable: {0}")]
    OmerUnavailable(String),
    /// oemer ran but exited with an error on `page`.
    #[error("oemer failed on page {}: {}", page + 1, message)]
    OmerFailed { page: usize, message: String },
    /// Saving a rendered page image failed.
    #[error("rendering page {} failed: {}", page + 1, message)]
    PdfiumRender { page: usize, message: String },
    /// oemer exited cleanly but produced no MusicXML for `page`.
    #[error("oemer produced no MusicXML for page {}", page + 1)]
    OmerNoOutput { page: usize },
    /// oemer's MusicXML couldn't be parsed.
    #[error("transcribed MusicXML: {0}")]
    MusicXml(#[from] MusicXmlError),
}

/// How a PDF is turned into page images and OMR calls.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscribeOptions {
    /// Rasterization DPI for page images. oemer's models are trained on
    /// roughly 2000-px-wide images; 300 DPI of an A4 page lands in that
    /// range.
    pub dpi: u32,
    /// Let oemer deskew page images. Off by default — pdfium renders are
    /// straight, and deskewing costs time and can misfire on clean input.
    pub deskew: bool,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        Self {
            dpi: 300,
            deskew: false,
        }
    }
}

/// Transcribes the whole PDF: render → OMR per page → MusicXML → notes,
/// merged sequentially in page order. See the crate docs for the
/// runtime-optional dependency model.
pub fn pdf_to_notes(
    pdf_path: impl AsRef<Path>,
    options: &TranscribeOptions,
) -> Result<Vec<NoteEvent>, PdfInputError> {
    let pdf_path = pdf_path.as_ref();

    let scratch = std::env::temp_dir()
        .join(format!("scoreline-omr-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).map_err(|error| {
        PdfInputError::OmerUnavailable(format!("can't create scratch dir: {error}"))
    })?;

    let result = transcribe_with_scratch(pdf_path, options, &scratch);

    // Best-effort cleanup; leftover temp files are harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// The pipeline proper, against a caller-provided scratch directory so
/// tests can inspect the intermediates.
fn transcribe_with_scratch(
    pdf_path: &Path,
    options: &TranscribeOptions,
    scratch: &Path,
) -> Result<Vec<NoteEvent>, PdfInputError> {
    let images = pdf::render_pages(pdf_path, options.dpi, scratch)?;

    let mut merged = Vec::new();
    // Where the next page's timeline begins: the previous page's last end.
    let mut page_offset = 0.0_f64;
    for (page, image) in images.iter().enumerate() {
        let xml_path = omr::transcribe_page(image, page, scratch, options.deskew)?;
        let xml = std::fs::read_to_string(&xml_path).map_err(|error| {
            PdfInputError::OmerFailed {
                page,
                message: format!("can't read oemer output {}: {error}", xml_path.display()),
            }
        })?;

        let mut notes = musicxml::notes_from_musicxml(&xml)?;
        for note in &mut notes {
            note.start_time += page_offset;
            note.end_time += page_offset;
        }
        page_offset += notes.iter().map(|note| note.end_time).fold(0.0_f64, f64::max);
        merged.append(&mut notes);
    }

    merged.sort_by(|a, b| {
        a.start_time
            .partial_cmp(&b.start_time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.pitch.cmp(&b.pitch))
    });
    Ok(merged)
}
