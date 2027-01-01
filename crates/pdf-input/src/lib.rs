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

mod meter;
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

impl TranscribedScore {
    /// Score-clock times where titled movements/songs begin: the first
    /// printed note on each page that carries a title above its first
    /// system. Pages with titles but no staff content (cover, copyright,
    /// ending note) are skipped. Sorted and deduplicated.
    pub fn movement_starts(&self) -> Vec<f64> {
        let mut starts: Vec<f64> = self
            .pages
            .iter()
            .filter(|page| page.title.is_some())
            .filter_map(|page| {
                page.notes
                    .iter()
                    .map(|note| note.start_time)
                    .fold(None, |minimum: Option<f64>, time| {
                        Some(minimum.map_or(time, |current| current.min(time)))
                    })
            })
            .collect();
        starts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut deduped: Vec<f64> = Vec::with_capacity(starts.len());
        for start in starts {
            if deduped
                .last()
                .is_none_or(|last: &f64| (start - *last).abs() > 1e-3)
            {
                deduped.push(start);
            }
        }
        deduped
    }
}

/// The score transcribing a PDF can produce: repeat-expanded and, when
/// the printed repeat structure actually changes the timeline, the
/// straight-through written order. A recording may perform the repeat or
/// skip it; the alignment pipeline picks whichever matches the audio.
/// Page images are held only on `expanded` initially so the two variants
/// never duplicate hundreds of megabytes of pixels. Call
/// [`ScoreVariants::into_selected`] once the choice is made; selecting
/// `straight` transfers the images over.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreVariants {
    /// Repeats expanded in played order (the historical behavior).
    pub expanded: TranscribedScore,
    /// Written order with no repeat expansion, present only when repeats
    /// would have changed the notes/measures timeline.
    pub straight: Option<TranscribedScore>,
}

impl ScoreVariants {
    /// Consumes the pair and returns the chosen score, moving the page
    /// images from `expanded` onto `straight` when the straight-through
    /// timeline is selected. Requesting `straight` when it is absent
    /// falls back to `expanded`.
    pub fn into_selected(mut self, straight: bool) -> TranscribedScore {
        if straight {
            if let Some(mut chosen) = self.straight.take() {
                debug_assert_eq!(chosen.pages.len(), self.expanded.pages.len());
                for (destination, source) in chosen.pages.iter_mut().zip(self.expanded.pages.iter_mut()) {
                    if destination.image.is_none() {
                        destination.image = source.image.take();
                    }
                }
                return chosen;
            }
        }
        self.expanded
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

    let scratch = ScratchDir::new()?;

    let result = transcribe_with_scratch(pdf_path, options, scratch.path(), false, &mut |_| {});
    result.map(|variants| variants.expanded.notes)
}

/// A unique per-run OMR scratch directory, removed on drop (including
/// early errors and panics). It must never be shared by concurrent
/// transcriptions: the API builds preview bundles on blocking threads
/// within one process, and both `render_pages` and the OMR backends use
/// fixed file names inside it (`page-1.png`, `audiveris-page-1/`, …).
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Result<Self, PdfInputError> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "scoreline-omr-{}-{}-{}",
            std::process::id(),
            nanos,
            unique
        ));
        std::fs::create_dir_all(&path).map_err(|error| {
            PdfInputError::OmerUnavailable(format!("can't create scratch dir: {error}"))
        })?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        // Best-effort cleanup; leftover temp files are harmless.
        let _ = std::fs::remove_dir_all(&self.0);
    }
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
    transcribe_score_variants_with_progress(pdf_path, options, on_page)
        .map(|variants| variants.expanded)
}

/// Like [`transcribe_score_with_progress`], but returns both the
/// repeat-expanded and straight-through scores when they differ so the
/// caller can choose the one matching the recording.
pub fn transcribe_score_variants_with_progress(
    pdf_path: impl AsRef<Path>,
    options: &TranscribeOptions,
    on_page: &mut dyn FnMut(PageProgress),
) -> Result<ScoreVariants, PdfInputError> {
    let pdf_path = pdf_path.as_ref();

    let scratch = ScratchDir::new()?;

    transcribe_with_scratch(pdf_path, options, scratch.path(), true, on_page)
}

/// [`transcribe_score_variants_with_progress`] without a progress hook.
pub fn transcribe_score_variants(
    pdf_path: impl AsRef<Path>,
    options: &TranscribeOptions,
) -> Result<ScoreVariants, PdfInputError> {
    transcribe_score_variants_with_progress(pdf_path, options, &mut |_| {})
}

pub fn transcribe_score(
    pdf_path: impl AsRef<Path>,
    options: &TranscribeOptions,
) -> Result<TranscribedScore, PdfInputError> {
    transcribe_score_with_progress(pdf_path, options, &mut |_| {})
}


fn decode_page_image(
    image_path: &Path,
    page: usize,
    collect_images: bool,
) -> Result<Option<PageImage>, PdfInputError> {
    if !collect_images {
        return Ok(None);
    }
    let decoded = image::open(image_path)
        .map_err(|error| PdfInputError::Image(format!("can't decode page {}: {error}", page + 1)))?;
    let rgba = decoded.to_rgba8();
    Ok(Some(PageImage {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    }))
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
) -> Result<ScoreVariants, PdfInputError> {
    let images = pdf::render_pages(pdf_path, options.dpi, scratch)?;
    // Born-digital scores carry their noteheads as positioned glyphs;
    // a scanned PDF returns empty lists and the strip uses raster
    // detection. Never fatal: this is an optimization with a fallback.
    let glyphs: Vec<Vec<pdf::PageGlyph>> = if collect_images {
        pdf::page_glyphs(pdf_path, options.dpi).unwrap_or_else(|_| vec![Vec::new(); images.len()])
    } else {
        Vec::new()
    };
    // Song titles mark movement starts; the strip keeps those pages'
    // clef/time headers, and the multi-page repeat expansion resets its
    // repeat section at each title boundary (a backward repeat on a
    // continuation page jumps back to the song's start, not the page's).
    let titles: Vec<Option<String>> =
        pdf::page_titles(pdf_path, options.dpi).unwrap_or_else(|_| vec![None; images.len()]);

    // The per-page cache directory for this exact PDF at this exact DPI.
    let cache_dir = options
        .cache_dir
        .as_ref()
        .map(|dir| dir.join(cache_key_for(pdf_path, options.dpi, &options.omr)));

    // First pass: transcribe every page into written (unexpanded)
    // material, reporting progress in page order. Repeat expansion is
    // deferred until all pages are parsed so a repeat section spanning a
    // page turn (forward sign on one page, backward sign on the next;
    // or a backward sign jumping to the movement's start) replays the
    // right measures instead of only the current page's.
    let mut written_pages: Vec<Option<musicxml::WrittenPage>> =
        Vec::with_capacity(images.len());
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
        let written = match xml_path {
            Some(xml_path) => {
                let xml = std::fs::read_to_string(&xml_path).map_err(|error| {
                    PdfInputError::OmerFailed {
                        page,
                        message: format!("can't read oemer output {}: {error}", xml_path.display()),
                    }
                })?;
                let mut written = musicxml::parse_musicxml_written(&xml)?;
                // Born-digital PDFs carry their printed time signatures
                // in the text layer. When the OCR'd MusicXML misread one
                // (a printed 9/8 becoming 6/8), correct it before the
                // timing repairs bound the page by the wrong bar length.
                if let Some(page_glyphs) = glyphs.get(page).filter(|page| !page.is_empty()) {
                    let bands = staffs::staff_system_bands(image_path, written.staves.max(1));
                    let printed = meter::printed_meters(page_glyphs, &bands);
                    if printed.iter().any(|meters| !meters.is_empty()) {
                        let page_width = image::image_dimensions(image_path)
                            .ok()
                            .map(|(width, _)| width as f32);
                        written = musicxml::parse_musicxml_written_with_printed_meters(
                            &xml,
                            &printed,
                            page_width,
                        )?;
                    }
                }
                staves_per_system = staves_per_system.max(written.staves);
                Some(written)
            }
            None => None,
        };
        written_pages.push(written);
    }

    // Straight-through variant: every page in written order with no
    // repeat expansion. Built from the borrowed written pages before the
    // expanded builder consumes them; page images attach later if this
    // variant wins. The timeline concatenates pages exactly like a
    // repeat-free score.
    let straight = {
        let mut straight_merged: Vec<(NoteEvent, SheetNoteMeta)> = Vec::new();
        let mut straight_pages: Vec<PageTranscription> = Vec::with_capacity(images.len());
        let mut straight_measures: Vec<MeasureSpan> = Vec::new();
        let mut straight_offset = 0.0_f64;
        let mut straight_measure_offset = 0_u32;
        for page in 0..images.len() {
            let (mut page_notes, mut page_sheet, page_measures) =
                match written_pages[page].as_ref() {
                    Some(written) => (
                        written.notes.clone(),
                        written.sheet.clone(),
                        written.measures.clone(),
                    ),
                    None => (Vec::new(), Vec::new(), Vec::new()),
                };
            let page_length = page_notes
                .iter()
                .map(|note| note.end_time)
                .fold(0.0_f64, f64::max);
            for (note, meta) in page_notes.iter_mut().zip(&mut page_sheet) {
                note.start_time += straight_offset;
                note.end_time += straight_offset;
                meta.page = page as u16;
            }
            for (index, span) in page_measures.iter().enumerate() {
                straight_measures.push(MeasureSpan {
                    measure: straight_measure_offset + index as u32,
                    start_time: span.start_time + straight_offset,
                    duration: span.duration,
                    length_q: span.length_q,
                });
            }
            straight_measure_offset += page_measures.len() as u32;
            straight_merged.extend(page_notes.iter().cloned().zip(page_sheet.iter().copied()));
            straight_pages.push(PageTranscription {
                image: None,
                notes: page_notes,
                sheet: page_sheet,
                measures: page_measures,
                glyphs: glyphs.get(page).cloned().unwrap_or_default(),
                title: titles.get(page).cloned().flatten(),
            });
            straight_offset += page_length;
        }
        straight_merged.sort_by(|(a, _), (b, _)| {
            a.start_time
                .partial_cmp(&b.start_time)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.pitch.cmp(&b.pitch))
        });
        TranscribedScore {
            notes: straight_merged.iter().map(|(note, _)| note.clone()).collect(),
            sheet: straight_merged.iter().map(|(_, meta)| *meta).collect(),
            pages: straight_pages,
            measures: straight_measures,
            staves_per_system,
        }
    };

    // Notes and their sheet metas move as one list — every sort below
    // must sort the pairs, or the sidecar desyncs from its notes.
    let mut merged: Vec<(NoteEvent, SheetNoteMeta)> = Vec::new();
    let mut pages: Vec<PageTranscription> = Vec::with_capacity(images.len());
    let mut measures: Vec<MeasureSpan> = Vec::new();
    // Where the next movement's timeline begins.
    let mut page_offset = 0.0_f64;
    // Played measure ids are global and ascend in played order.
    let mut measure_offset = 0_u32;

    // A titled page starts a new movement; repeat expansion never loops
    // across a title, so a backward repeat on a continuation page with
    // no forward sign on that page returns to the movement's first page.
    let mut movements: Vec<(usize, usize)> = Vec::new();
    let mut movement_start = 0usize;
    for page in 1..images.len() {
        if titles.get(page).and_then(|title| title.as_ref()).is_some() {
            movements.push((movement_start, page));
            movement_start = page;
        }
    }
    if movement_start < images.len() {
        movements.push((movement_start, images.len()));
    }

    for (range_start, range_end) in movements {
        // Concatenate this movement's written measures/repeats across
        // its pages and expand once, so repeats can cross page turns.
        let mut concat_repeats: Vec<musicxml::MeasureRepeat> = Vec::new();
        let mut measure_refs: Vec<(usize, usize)> = Vec::new();
        let mut page_base: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::new();
        for page in range_start..range_end {
            let Some(written) = written_pages[page].as_ref() else {
                continue;
            };
            page_base.insert(page, concat_repeats.len());
            let count = written.measures.len().min(written.repeats.len());
            for index in 0..count {
                concat_repeats.push(written.repeats[index].clone());
                measure_refs.push((page, index));
            }
        }
        let played_global = musicxml::build_played_sequence(&concat_repeats);
        let mut played_per_page: Vec<usize> = Vec::new();
        for page in range_start..range_end {
            let Some(written) = written_pages[page].as_ref() else {
                continue;
            };
            let Some(&base) = page_base.get(&page) else {
                continue;
            };
            for local in musicxml::build_played_sequence(&written.repeats) {
                played_per_page.push(base + local);
            }
        }
        let cross_page = played_global != played_per_page;

        if !cross_page {
            for page in range_start..range_end {
                let (mut page_notes, mut page_sheet, page_measures, page_length) =
                    match written_pages[page].take() {
                        Some(written) => {
                            let parsed = musicxml::expand_written_page(&written);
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

                // Played occurrences number sequentially in played order
                // (the expansion lists a written measure once per pass,
                // each with its own played window) — the strip's runs and
                // boxes then stay time-ordered, which the scroll map needs.
                // Notes map back through their written page-local id, which
                // lands them on the first occurrence's printed columns — the
                // same ink every pass prints.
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

                let image = decode_page_image(&images[page], page, collect_images)?;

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
            continue;
        }

        // Cross-page repeat: replay the expanded movement timeline across
        // its pages. Each printed page still owns its occurrences for the
        // strip geometry, but their global measure ids follow played order.
        let page_count = range_end - range_start;
        let mut page_notes_sheet: Vec<Vec<(NoteEvent, SheetNoteMeta)>> =
            (0..page_count).map(|_| Vec::new()).collect();
        let mut page_local_measures: Vec<Vec<MeasureSpan>> =
            (0..page_count).map(|_| Vec::new()).collect();
        let mut page_global_measures: Vec<Vec<MeasureSpan>> =
            (0..page_count).map(|_| Vec::new()).collect();
        let mut notes_by_measure: Vec<std::collections::HashMap<u32, Vec<usize>>> = (0..page_count)
            .map(|_| std::collections::HashMap::new())
            .collect();
        for page in range_start..range_end {
            let slot = page - range_start;
            let Some(written) = written_pages[page].as_ref() else {
                continue;
            };
            for (index, meta) in written.sheet.iter().enumerate() {
                notes_by_measure[slot]
                    .entry(meta.measure)
                    .or_default()
                    .push(index);
            }
        }

        let movement_offset = page_offset;
        let mut cursor = movement_offset;
        let mut global_measure = measure_offset;
        let mut notes_end = movement_offset;
        for &written_global in &played_global {
            let Some(&(page, local)) = measure_refs.get(written_global) else {
                continue;
            };
            let slot = page - range_start;
            let Some(written) = written_pages[page].as_ref() else {
                continue;
            };
            let Some(measure) = written.measures.get(local) else {
                continue;
            };
            let shift = cursor - measure.start_time;
            if let Some(indexes) = notes_by_measure[slot].get(&measure.measure) {
                for &index in indexes {
                    let mut note = written.notes[index].clone();
                    note.start_time += shift;
                    note.end_time += shift;
                    notes_end = notes_end.max(note.end_time);
                    let mut meta = written.sheet[index];
                    meta.page = page as u16;
                    page_notes_sheet[slot].push((note.clone(), meta));
                    merged.push((note, meta));
                }
            }
            page_local_measures[slot].push(MeasureSpan {
                measure: measure.measure,
                start_time: cursor - movement_offset,
                duration: measure.duration,
                length_q: measure.length_q,
            });
            page_global_measures[slot].push(MeasureSpan {
                measure: global_measure,
                start_time: cursor,
                duration: measure.duration,
                length_q: measure.length_q,
            });
            global_measure += 1;
            cursor += measure.duration;
        }

        for page in range_start..range_end {
            let slot = page - range_start;
            let mut pairs = std::mem::take(&mut page_notes_sheet[slot]);
            pairs.sort_by(|(a, _), (b, _)| {
                a.start_time
                    .partial_cmp(&b.start_time)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.pitch.cmp(&b.pitch))
                    .then(a.track.cmp(&b.track))
            });
            let page_notes: Vec<NoteEvent> = pairs.iter().map(|(note, _)| note.clone()).collect();
            let page_sheet: Vec<SheetNoteMeta> = pairs.iter().map(|(_, meta)| *meta).collect();
            measures.extend(std::mem::take(&mut page_global_measures[slot]));
            let image = decode_page_image(&images[page], page, collect_images)?;
            pages.push(PageTranscription {
                image,
                notes: page_notes,
                sheet: page_sheet,
                measures: std::mem::take(&mut page_local_measures[slot]),
                glyphs: glyphs.get(page).cloned().unwrap_or_default(),
                title: titles.get(page).cloned().flatten(),
            });
        }
        measure_offset = global_measure;
        page_offset = notes_end.max(movement_offset);
    }

    merged.sort_by(|(a, _), (b, _)| {
        a.start_time
            .partial_cmp(&b.start_time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.pitch.cmp(&b.pitch))
    });

    let expanded = TranscribedScore {
        notes: merged.iter().map(|(note, _)| note.clone()).collect(),
        sheet: merged.iter().map(|(_, meta)| *meta).collect(),
        pages,
        measures,
        staves_per_system,
    };
    // Keep the straight variant only when repeat expansion actually
    // changed the timeline (notes, measures, or total length). Repeat
    // signs with nothing repeated leave the two identical; don't keep a
    // duplicate score around.
    let last_end = |score: &TranscribedScore| {
        score
            .notes
            .iter()
            .map(|note| note.end_time)
            .fold(0.0_f64, f64::max)
    };
    let differs = straight.notes.len() != expanded.notes.len()
        || straight.measures.len() != expanded.measures.len()
        || (last_end(&straight) - last_end(&expanded)).abs() > 1e-6;
    Ok(ScoreVariants {
        expanded,
        straight: differs.then_some(straight),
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

/// The cached MusicXML for `page`, when present and non-empty. (Writers
/// install cache entries with an atomic rename, so an empty or partial
/// file means a corrupt leftover and is treated as a miss.)
fn cached_xml(cache_dir: &Path, page: usize) -> Option<PathBuf> {
    let path = cache_dir.join(format!("page-{:03}.xml", page + 1));
    let complete = std::fs::metadata(&path)
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false);
    complete.then_some(path)
}

/// Copies an OMR result into the cache atomically (temp file + rename)
/// so concurrent transcriptions of the same score never read a
/// half-written page. Best-effort: a cache that can't be written costs
/// a re-transcription next run, nothing worse.
fn store_xml(cache_dir: &Path, page: usize, xml_path: &Path) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if std::fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    let final_path = cache_dir.join(format!("page-{:03}.xml", page + 1));
    let tmp_path = cache_dir.join(format!(
        ".page-{:03}.{}.{}.tmp",
        page + 1,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    if std::fs::copy(xml_path, &tmp_path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return;
    }
    if std::fs::rename(&tmp_path, &final_path).is_err() {
        // Windows cannot rename over an existing file; drop the old
        // entry and retry. (Unix replaces atomically on the first try.)
        let _ = std::fs::remove_file(&final_path);
        if std::fs::rename(&tmp_path, &final_path).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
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
    fn scratch_dirs_are_unique_and_removed_on_drop() {
        let a = ScratchDir::new().expect("scratch a");
        let b = ScratchDir::new().expect("scratch b");
        assert_ne!(a.path(), b.path(), "concurrent runs must not share scratch");
        let path_a = a.path().to_path_buf();
        let path_b = b.path().to_path_buf();
        drop(a);
        drop(b);
        assert!(!path_a.exists(), "scratch is cleaned up on drop");
        assert!(!path_b.exists(), "scratch is cleaned up on drop");
    }

    #[test]
    fn omr_cache_round_trips_atomically_and_ignores_empty_entries() {
        let dir = std::env::temp_dir().join(format!(
            "scoreline-omr-cache-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cache = dir.join("cache");
        let source = dir.join("result.xml");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&source, b"<score-partwise/>").unwrap();

        assert!(cached_xml(&cache, 0).is_none());
        store_xml(&cache, 0, &source);
        let hit = cached_xml(&cache, 0).expect("stored page is a cache hit");
        assert_eq!(std::fs::read(&hit).unwrap(), b"<score-partwise/>");

        // Rewriting replaces the entry without leaving temp files behind.
        std::fs::write(&source, b"<score-partwise version=\"4.0\"/>").unwrap();
        store_xml(&cache, 0, &source);
        assert_eq!(
            std::fs::read(cached_xml(&cache, 0).unwrap()).unwrap(),
            b"<score-partwise version=\"4.0\"/>"
        );
        let names: Vec<String> = std::fs::read_dir(&cache)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect();
        assert_eq!(names, vec!["page-001.xml".to_string()]);

        // A zero-byte leftover from an older writer is a miss, not a hit.
        std::fs::write(cache.join("page-002.xml"), b"").unwrap();
        assert!(cached_xml(&cache, 1).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
    fn empty_score_with_pages(images: Vec<Option<PageImage>>) -> TranscribedScore {
        TranscribedScore {
            notes: Vec::new(),
            sheet: Vec::new(),
            pages: images
                .into_iter()
                .enumerate()
                .map(|(index, image)| PageTranscription {
                    image,
                    notes: Vec::new(),
                    sheet: Vec::new(),
                    measures: Vec::new(),
                    glyphs: Vec::new(),
                    title: (index == 0).then(|| "Song".to_string()),
                })
                .collect(),
            measures: Vec::new(),
            staves_per_system: 1,
        }
    }

    #[test]
    fn selecting_straight_variant_moves_page_images() {
        let page = |fill: u8| PageImage {
            width: 1,
            height: 1,
            rgba: vec![fill, fill, fill, 255],
        };
        let expanded = empty_score_with_pages(vec![Some(page(1)), Some(page(2))]);
        let straight = empty_score_with_pages(vec![None, None]);
        let variants = ScoreVariants {
            expanded,
            straight: Some(straight),
        };
        let chosen = variants.into_selected(true);
        assert_eq!(chosen.pages.len(), 2);
        assert_eq!(chosen.pages[0].image.as_ref().map(|img| img.rgba[0]), Some(1));
        assert_eq!(chosen.pages[1].image.as_ref().map(|img| img.rgba[0]), Some(2));
        assert_eq!(chosen.pages[0].title.as_deref(), Some("Song"));

        // Without a straight alternative the request falls back to expanded.
        let expanded = empty_score_with_pages(vec![Some(page(3))]);
        let fallback = ScoreVariants {
            expanded,
            straight: None,
        }
        .into_selected(true);
        assert_eq!(fallback.pages[0].image.as_ref().map(|img| img.rgba[0]), Some(3));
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
