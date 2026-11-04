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

use std::path::{Path, PathBuf};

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
    /// Optional OMR cache directory. Results are stored under a key
    /// derived from the PDF's bytes and the DPI (see [`cache_key`]), so a
    /// different score or rendering resolution never reads a stale entry.
    /// A hit skips the minutes-long oemer call for that page; cache
    /// *write* failures are silently ignored — the cache is an
    /// optimization, not a requirement.
    pub cache_dir: Option<PathBuf>,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        Self {
            dpi: 300,
            deskew: false,
            cache_dir: None,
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

    // The per-page cache directory for this exact PDF at this exact DPI.
    let cache_dir = options
        .cache_dir
        .as_ref()
        .map(|dir| dir.join(cache_key(pdf_path, options.dpi)));

    let mut merged = Vec::new();
    // Where the next page's timeline begins: the previous page's last end.
    let mut page_offset = 0.0_f64;
    for (page, image) in images.iter().enumerate() {
        let xml_path = match cache_dir.as_deref().and_then(|dir| cached_xml(dir, page)) {
            Some(cached) => cached,
            None => {
                let xml_path = omr::transcribe_page(image, page, scratch, options.deskew)?;
                if let Some(dir) = &cache_dir {
                    store_xml(dir, page, &xml_path);
                }
                xml_path
            }
        };
        let xml = std::fs::read_to_string(&xml_path).map_err(|error| {
            PdfInputError::OmerFailed {
                page,
                message: format!("can't read oemer output {}: {error}", xml_path.display()),
            }
        })?;

        let mut notes = musicxml::notes_from_musicxml(&xml)?;
        // The page's own length, in its local times — captured before
        // the page's notes are shifted, or the offset compounds into
        // itself and every following page's timeline inflates.
        let page_length = notes
            .iter()
            .map(|note| note.end_time)
            .fold(0.0_f64, f64::max);
        for note in &mut notes {
            note.start_time += page_offset;
            note.end_time += page_offset;
        }
        page_offset += page_length;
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

/// FNV-1a 64 over the PDF's bytes with the DPI folded in — a stable,
/// std-only content key for the [`TranscribeOptions::cache_dir`] layout
/// (`<cache_dir>/<key>/page-NNN.xml`). Exposed so tooling can answer
/// "is this score's OMR already cached?" without running the pipeline.
/// Cache entries for a different score (or a different rasterization of
/// the same score) can never collide by luck.
pub fn cache_key(pdf_path: &Path, dpi: u32) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut absorb = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    };
    // An unreadable PDF hashes as empty; `render_pages` fails on it
    // before any cache interaction, so the shared key never matters.
    for byte in std::fs::read(pdf_path).unwrap_or_default() {
        absorb(byte);
    }
    for byte in dpi.to_le_bytes() {
        absorb(byte);
    }
    format!("{hash:016x}")
}

/// The cached MusicXML for `page`, when present.
fn cached_xml(cache_dir: &Path, page: usize) -> Option<PathBuf> {
    let path = cache_dir.join(format!("page-{:03}.xml", page + 1));
    path.is_file().then_some(path)
}

/// Copies oemer's result into the cache. Best-effort: a cache that can't
/// be written costs a re-transcription next run, nothing worse.
fn store_xml(cache_dir: &Path, page: usize, xml_path: &Path) {
    if std::fs::create_dir_all(cache_dir).is_ok() {
        let _ = std::fs::copy(xml_path, cache_dir.join(format!("page-{:03}.xml", page + 1)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_pdf(contents: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "scoreline-cache-key-{}-{:p}.pdf",
            std::process::id(),
            contents.as_ptr()
        ));
        std::fs::write(&path, contents).expect("writes temp pdf");
        path
    }

    #[test]
    fn cache_key_is_stable_per_content_and_dpi() {
        let pdf = temp_pdf(b"%PDF-1.4 fake");
        let other = temp_pdf(b"%PDF-1.4 fake but different");

        let a = cache_key(&pdf, 300);
        assert_eq!(a, cache_key(&pdf, 300), "same content + dpi → same key");

        assert_ne!(a, cache_key(&other, 300), "different content → different key");
        assert_ne!(a, cache_key(&pdf, 200), "different dpi → different key");

        let _ = std::fs::remove_file(&pdf);
        let _ = std::fs::remove_file(&other);
    }

    #[test]
    fn cache_round_trip_per_page() {
        let dir = std::env::temp_dir()
            .join(format!("scoreline-cache-roundtrip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("cache dir");

        assert!(cached_xml(&dir, 0).is_none(), "nothing cached yet");

        let xml = dir.join("source.xml");
        std::fs::write(&xml, "<score-partwise/>").expect("writes xml");
        store_xml(&dir, 0, &xml);

        let cached = cached_xml(&dir, 0).expect("page 1 now cached");
        assert!(cached.ends_with("page-001.xml"));
        assert!(cached_xml(&dir, 1).is_none(), "page 2 untouched");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
