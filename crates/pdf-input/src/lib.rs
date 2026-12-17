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
pub mod staffs;

use std::path::{Path, PathBuf};

use scoreline_core::{MeasureSpan, NoteEvent, SheetNoteMeta};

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
    /// A rendered page image couldn't be decoded back to pixels.
    #[error("page image: {0}")]
    Image(String),
    /// The selected OMR command isn't installed (or isn't on `PATH`).
    /// `pip install oemer` provides the default; `AUDIVERIS_BIN` or
    /// `audiveris` on `PATH` provides the other backend.
    #[error("OMR tool unavailable: {0}")]
    OmerUnavailable(String),
    /// The selected OMR engine ran but exited with an error on `page`.
    #[error("OMR failed on page {}: {}", page + 1, message)]
    OmerFailed { page: usize, message: String },
    /// Saving a rendered page image failed.
    #[error("rendering page {} failed: {}", page + 1, message)]
    PdfiumRender { page: usize, message: String },
    /// The OMR engine exited cleanly but produced no MusicXML for `page`.
    #[error("OMR produced no MusicXML for page {}", page + 1)]
    OmerNoOutput { page: usize },
    /// oemer's MusicXML couldn't be parsed.
    #[error("transcribed MusicXML: {0}")]
    MusicXml(#[from] MusicXmlError),
}

/// Which OMR engine turns a page image into MusicXML.
///
/// `oemer` is the historical default (pure Python, installable with
/// `pip install oemer`). Audiveris is a Java OMR engine whose note and
/// measure recognition is markedly stronger on engraved PDFs; it ships
/// as a desktop application but runs headless with `-batch -export`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum OmrBackend {
    /// The `oemer` console script on `PATH`.
    #[default]
    Oemer,
    /// The Audiveris launcher at this path (see
    /// [`audiveris_command`] for the `AUDIVERIS_BIN`/`PATH` lookup).
    Audiveris(PathBuf),
}

impl OmrBackend {
    /// Stable cache-directory suffix: different engines never share a
    /// cached transcript.
    pub fn cache_suffix(&self) -> &'static str {
        match self {
            Self::Oemer => "oemer",
            Self::Audiveris(_) => "audiveris",
        }
    }
}

/// The Audiveris launcher to use when the CLI asks for that backend:
/// `AUDIVERIS_BIN` if set, otherwise `audiveris` on `PATH`.
pub fn audiveris_command() -> PathBuf {
    std::env::var_os("AUDIVERIS_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("audiveris"))
}

/// The engine a plain CLI run should use: Audiveris when its launcher is
/// configured (`AUDIVERIS_BIN`) or on `PATH`, otherwise oemer. Audiveris
/// is markedly stronger on engraved PDFs; oemer keeps the pipeline
/// usable on machines without Java.
pub fn default_omr_backend() -> OmrBackend {
    if omr::audiveris_available() {
        OmrBackend::Audiveris(audiveris_command())
    } else {
        OmrBackend::Oemer
    }
}

/// Per-page OMR progress, emitted by the transcription pipeline as each
/// page starts and finishes. `page` is 0-based; `seconds` on `Finished`
/// is the wall time that page's OMR took (0.0 for cache hits).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PageProgress {
    Started { page: usize, pages: usize },
    Finished { page: usize, pages: usize, seconds: f64 },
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
    /// derived from the PDF's bytes, the DPI and the engine (see
    /// [`cache_key`]), so a different score, rendering resolution or
    /// OMR engine never reads a stale entry. A hit skips the
    /// minutes-long OMR call for that page; cache *write* failures are
    /// silently ignored — the cache is an optimization, not a
    /// requirement.
    pub cache_dir: Option<PathBuf>,
    /// Which OMR engine to run.
    pub omr: OmrBackend,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        Self {
            dpi: 300,
            deskew: false,
            cache_dir: None,
            omr: OmrBackend::default(),
        }
    }
}

/// A rasterized score page: the pixels the sheet-scroll view composes
/// from, in RGBA8 (row-major, 4 bytes per pixel).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageImage {
    /// Image width, px.
    pub width: u32,
    /// Image height, px.
    pub height: u32,
    /// RGBA8 pixels, `width × height × 4` bytes.
    pub rgba: Vec<u8>,
}

/// One transcribed page: its raster image, the notes it contributed
/// (already shifted onto the score's timeline), their sheet-geometry
/// sidecar, and the page's own measure spans.
#[derive(Debug, Clone, PartialEq)]
pub struct PageTranscription {
    /// The rendered page (loaded only when the caller collects pages —
    /// see [`transcribe_score`]).
    pub image: Option<PageImage>,
    /// This page's notes on the score timeline (not page-local).
    pub notes: Vec<NoteEvent>,
    /// Sheet placement, 1:1 with [`PageTranscription::notes`]. Measures
    /// and staff numbers are page-local; `page` is filled in.
    pub sheet: Vec<SheetNoteMeta>,
    /// This page's measures, on the page's local clock.
    pub measures: Vec<MeasureSpan>,
    /// Notation-font glyphs on this page, in page-image pixels. Empty
    /// for a scanned PDF or a PDF without a notation text layer; the
    /// strip then falls back to raster head detection. See
    /// [`pdf::page_glyphs`].
    pub glyphs: Vec<crate::pdf::PageGlyph>,
    /// The page's printed title, when the PDF's text layer carries one
    /// above the first system (see [`pdf::page_titles`]). `Some` marks
    /// a song/movement start: the strip keeps this page's first system
    /// header (clef, key, time) so the new song reads as a new start.
    pub title: Option<String>,
}

/// A fully transcribed PDF: merged notes for alignment, plus everything
/// the sheet-scroll view needs to rebuild the printed music as one long
/// staff strip.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscribedScore {
    /// All pages' notes merged on the score timeline, sorted by start.
    pub notes: Vec<NoteEvent>,
    /// Sheet placement, 1:1 with [`TranscribedScore::notes`].
    pub sheet: Vec<SheetNoteMeta>,
    /// Per-page transcriptions, in page order.
    pub pages: Vec<PageTranscription>,
    /// Every measure of the score, in order, on the merged timeline
    /// (`measure` ids are global here; page-local in
    /// [`PageTranscription::measures`]).
    pub measures: Vec<MeasureSpan>,
    /// The most staves per system any page declared (`<staves>`) — how
    /// the sheet view groups detected staff lines into systems.
    pub staves_per_system: usize,
}

/// Transcribes the whole PDF: render → OMR per page → MusicXML → notes,
/// merged sequentially in page order. See the crate docs for the
/// runtime-optional dependency model.
pub fn pdf_to_notes(
    pdf_path: impl AsRef<Path>,
    options: &TranscribeOptions,
) -> Result<Vec<NoteEvent>, PdfInputError> {
    let pdf_path = pdf_path.as_ref();

    let scratch = std::env::temp_dir().join(format!("scoreline-omr-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).map_err(|error| {
        PdfInputError::OmerUnavailable(format!("can't create scratch dir: {error}"))
    })?;

    let result = transcribe_with_scratch(pdf_path, options, &scratch, false, &mut |_| {});

    // Best-effort cleanup; leftover temp files are harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    result.map(|score| score.notes)
}

/// Like [`pdf_to_notes`], but keeps everything: the page images the
/// sheet-scroll view re-flows, the per-note sheet-geometry sidecar, and
/// the measure spans that anchor scrolling. Page images are loaded into
/// memory (roughly `dpi² × A4 × 4` bytes per page — ~100 MB for three
/// 300-DPI pages), so notes-only callers should stick to
/// [`pdf_to_notes`].
/// Like [`transcribe_score`], but reports [`PageProgress`] for every
/// OMR page as it starts and finishes — the hook behind the service's
/// live-preview progress bar. Progress is fire-and-forget: the callback
/// must never block for long, and pipeline failures still surface as
/// the returned `Err`, not through the hook.
pub fn transcribe_score_with_progress(
    pdf_path: impl AsRef<Path>,
    options: &TranscribeOptions,
    on_page: &mut dyn FnMut(PageProgress),
) -> Result<TranscribedScore, PdfInputError> {
    let pdf_path = pdf_path.as_ref();

    let scratch = std::env::temp_dir().join(format!("scoreline-omr-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).map_err(|error| {
        PdfInputError::OmerUnavailable(format!("can't create scratch dir: {error}"))
    })?;

    let result = transcribe_with_scratch(pdf_path, options, &scratch, true, on_page);

    let _ = std::fs::remove_dir_all(&scratch);
    result
}

pub fn transcribe_score(
    pdf_path: impl AsRef<Path>,
    options: &TranscribeOptions,
) -> Result<TranscribedScore, PdfInputError> {
    transcribe_score_with_progress(pdf_path, options, &mut |_| {})
}

/// The pipeline proper, against a caller-provided scratch directory so
/// tests can inspect the intermediates. `collect_images` decides whether
/// page pixels are kept in the result (see [`transcribe_score`]).
fn transcribe_with_scratch(
    pdf_path: &Path,
    options: &TranscribeOptions,
    scratch: &Path,
    collect_images: bool,
    on_page: &mut dyn FnMut(PageProgress),
) -> Result<TranscribedScore, PdfInputError> {
    let images = pdf::render_pages(pdf_path, options.dpi, scratch)?;
    // Born-digital scores carry their noteheads as positioned glyphs;
    // a scanned PDF returns empty lists and the strip uses raster
    // detection. Never fatal: this is an optimization with a fallback.
    let glyphs: Vec<Vec<pdf::PageGlyph>> = if collect_images {
        pdf::page_glyphs(pdf_path, options.dpi).unwrap_or_else(|_| vec![Vec::new(); images.len()])
    } else {
        Vec::new()
    };
    // Song titles mark movement starts; only the full transcript needs
    // them (the strip keeps those pages' clef/time headers).
    let titles: Vec<Option<String>> = if collect_images {
        pdf::page_titles(pdf_path, options.dpi).unwrap_or_else(|_| vec![None; images.len()])
    } else {
        Vec::new()
    };

    // The per-page cache directory for this exact PDF at this exact DPI.
    let cache_dir = options
        .cache_dir
        .as_ref()
        .map(|dir| dir.join(cache_key_for(pdf_path, options.dpi, &options.omr)));

    // Notes and their sheet metas move as one list — every sort below
    // must sort the pairs, or the sidecar desyncs from its notes.
    let mut merged: Vec<(NoteEvent, SheetNoteMeta)> = Vec::new();
    let mut pages: Vec<PageTranscription> = Vec::with_capacity(images.len());
    let mut measures: Vec<MeasureSpan> = Vec::new();
    // Where the next page's timeline begins: the previous page's last end.
    let mut page_offset = 0.0_f64;
    // Measures renumber across pages (pages restart at 0).
    let mut measure_offset = 0_u32;
    // Staves per system: the widest declaration across pages.
    let mut staves_per_system = 1_usize;

    for (page, image_path) in images.iter().enumerate() {
        // oemer assumes every page carries staff lines and crashes in
        // its own postprocessing when none are found — a `max()` over
        // an empty staff list on cover, title and copyright pages.
        // Pages the cheap detector reads as staff-less skip OMR
        // entirely and contribute no notes; their images still reach
        // the strip builder, whose own detector sees the same empty
        // system set there.
        let xml_path = if !staffs::page_has_staves(image_path) {
            on_page(PageProgress::Finished {
                page,
                pages: images.len(),
                seconds: 0.0,
            });
            None
        } else {
            Some(match cache_dir.as_deref().and_then(|dir| cached_xml(dir, page)) {
                Some(cached) => {
                    // A cache hit is instant work — report it as a finished
                    // page with zero seconds so progress bars jump, not stall.
                    on_page(PageProgress::Finished {
                        page,
                        pages: images.len(),
                        seconds: 0.0,
                    });
                    cached
                }
                None => {
                    on_page(PageProgress::Started {
                        page,
                        pages: images.len(),
                    });
                    let started = std::time::Instant::now();
                    let xml_path = match &options.omr {
                        OmrBackend::Oemer => {
                            omr::transcribe_page(image_path, page, scratch, options.deskew)?
                        }
                        OmrBackend::Audiveris(program) => {
                            omr::transcribe_page_audiveris(image_path, page, scratch, program)?
                        }
                    };
                    if let Some(dir) = &cache_dir {
                        store_xml(dir, page, &xml_path);
                    }
                    on_page(PageProgress::Finished {
                        page,
                        pages: images.len(),
                        seconds: started.elapsed().as_secs_f64(),
                    });
                    xml_path
                }
            })
        };

        // Staff-less pages transcribe to nothing: no notes, no sheet
        // metas, no measures — the timeline simply doesn't advance.
        let (mut page_notes, mut page_sheet, mut page_measures, page_length) = match xml_path {
            Some(xml_path) => {
                let xml = std::fs::read_to_string(&xml_path).map_err(|error| {
                    PdfInputError::OmerFailed {
                        page,
                        message: format!("can't read oemer output {}: {error}", xml_path.display()),
                    }
                })?;

                let parsed = musicxml::parse_musicxml(&xml)?;

                staves_per_system = staves_per_system.max(parsed.staves);
                // The page's own length, in its local times — captured
                // before the page's notes are shifted, or the offset
                // compounds into itself and every following page's
                // timeline inflates.
                let page_length = parsed
                    .notes
                    .iter()
                    .map(|note| note.end_time)
                    .fold(0.0_f64, f64::max);
                (parsed.notes, parsed.sheet, parsed.measures, page_length)
            }
            None => (Vec::new(), Vec::new(), Vec::new(), 0.0),
        };

        for (note, meta) in page_notes.iter_mut().zip(&mut page_sheet) {
            note.start_time += page_offset;
            note.end_time += page_offset;
            meta.page = page as u16;
        }

        // Played occurrences number sequentially in played order (the
        // expansion lists a written measure once per pass, each with
        // its own played window) — the strip's runs and boxes then
        // stay time-ordered, which the scroll map needs. Notes map
        // back through their written page-local id, which lands them
        // on the first occurrence's printed columns — the same ink
        // every pass prints.
        for (index, span) in page_measures.iter().enumerate() {
            let global = MeasureSpan {
                measure: measure_offset + index as u32,
                start_time: span.start_time + page_offset,
                duration: span.duration,
                length_q: span.length_q,
            };
            measures.push(global);
        }
        measure_offset += page_measures.len() as u32;

        let image = if collect_images {
            let decoded = image::open(image_path).map_err(|error| {
                PdfInputError::Image(format!("can't decode page {}: {error}", page + 1))
            })?;
            let rgba = decoded.to_rgba8();
            Some(PageImage {
                width: rgba.width(),
                height: rgba.height(),
                rgba: rgba.into_raw(),
            })
        } else {
            None
        };

        merged.extend(page_notes.iter().cloned().zip(page_sheet.iter().copied()));
        pages.push(PageTranscription {
            image,
            notes: page_notes,
            sheet: page_sheet,
            measures: page_measures,
            glyphs: glyphs.get(page).cloned().unwrap_or_default(),
            title: titles.get(page).cloned().flatten(),
        });

        page_offset += page_length;
    }

    merged.sort_by(|(a, _), (b, _)| {
        a.start_time
            .partial_cmp(&b.start_time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.pitch.cmp(&b.pitch))
    });

    Ok(TranscribedScore {
        notes: merged.iter().map(|(note, _)| note.clone()).collect(),
        sheet: merged.iter().map(|(_, meta)| *meta).collect(),
        pages,
        measures,
        staves_per_system,
    })
}

/// The default OMR cache location: per-user cache dir (`XDG_CACHE_HOME`
/// or `~/.cache` on Linux, `%LOCALAPPDATA%` on Windows) + `scoreline/omr`.
/// `None` when no user cache dir can be resolved — callers fall back to
/// no caching. Shared by the CLI and the GUI so both warm the same cache.
pub fn default_cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))?;
    Some(base.join("scoreline").join("omr"))
}

/// FNV-1a 64 over the PDF's bytes with the DPI folded in — a stable,
/// std-only content key for the [`TranscribeOptions::cache_dir`] layout
/// (`<cache_dir>/<key>/page-NNN.xml`). Exposed so tooling can answer
/// "is this score's OMR already cached?" without running the pipeline.
/// Cache entries for a different score (or a different rasterization of
/// the same score) can never collide by luck.
pub fn cache_key(pdf_path: &Path, dpi: u32) -> String {
    cache_key_for(pdf_path, dpi, &OmrBackend::Oemer)
}

/// [`cache_key`] with the OMR engine folded in: an Audiveris transcript
/// must never be read as an oemer one (their measure models differ).
pub fn cache_key_for(pdf_path: &Path, dpi: u32, omr: &OmrBackend) -> String {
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
    for byte in omr.cache_suffix().bytes() {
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
        let _ = std::fs::copy(
            xml_path,
            cache_dir.join(format!("page-{:03}.xml", page + 1)),
        );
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

        assert_ne!(
            a,
            cache_key(&other, 300),
            "different content → different key"
        );
        assert_ne!(a, cache_key(&pdf, 200), "different dpi → different key");
        assert_ne!(
            a,
            cache_key_for(
                &pdf,
                300,
                &OmrBackend::Audiveris(PathBuf::from("audiveris"))
            ),
            "different OMR engine → different key"
        );

        let _ = std::fs::remove_file(&pdf);
        let _ = std::fs::remove_file(&other);
    }

    #[test]
    fn cache_round_trip_per_page() {
        let dir =
            std::env::temp_dir().join(format!("scoreline-cache-roundtrip-{}", std::process::id()));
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
