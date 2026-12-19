//! The export pipeline as a job: one score PDF plus one recording in,
//! an annotated video out — the same transcribe → extract → align →
//! compose chain the CLI drives, packaged with typed progress events
//! and a cancellation check between phases so a queue (or a GUI) can
//! run many jobs and stop them.
//!
//! [`run_job`] is the single-job entry point; [`queue::ExportQueue`]
//! runs a FIFO of them on worker threads with bounded parallelism.

pub mod queue;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::Serialize;

use scoreline_alignment::AlignmentError;
use scoreline_audio_features::AudioError;
use scoreline_compositing::{compose_video, ComposeParams, ComposeStats, CompositingError};
use scoreline_core::{
    Color, FallingStyle, Rect, RenderConfig, StyleType, Theme, TimeoutTextStyle,
    DEFAULT_TIMEOUT_TEXT_SCALE,
};
use scoreline_pdf_input::{default_omr_backend, transcribe_score, PdfInputError, TranscribeOptions};
use scoreline_sheet::{
    notes_with_printed_durations_with, SheetError, SheetLayer, StripOptions, DEFAULT_BAND,
};

/// One export: score PDF + recording → annotated video at `output`.
#[derive(Debug, Clone)]
pub struct ExportJob {
    /// The sheet-music PDF to transcribe.
    pub score: PathBuf,
    /// The artist's recording (audio or video file).
    pub recording: PathBuf,
    /// Where the annotated video is written.
    pub output: PathBuf,
    /// Sheet-scroll (the default) or falling notes.
    pub style: StyleType,
    /// Composition time window, `(start, end)` seconds; `None`
    /// composites the whole recording.
    pub window: Option<(f64, f64)>,
    /// PDF rasterization / OMR options (DPI, cache).
    pub transcribe: TranscribeOptions,
    /// Look overrides for the sheet band — colors, fades, smoke.
    /// `None` keeps the default theme (white paper, black ink, mint
    /// highlights, hard edges).
    pub theme: Option<Theme>,
    /// Band region override, normalized 0.0–1.0. `None` keeps the
    /// default full-width band across the top 45% of the frame.
    pub band: Option<Rect>,
    /// Band opacity override. `None` keeps 1.0; below 1.0 the whole
    /// band (paper and ink) lets the video through.
    pub opacity: Option<f32>,
    /// Re-layout measures to widths proportional to their printed
    /// duration, so every measure reads the same size. On by default;
    /// off restores the engraved spacing.
    pub uniform_measures: bool,
    /// Draft mode: decode the source downscaled to fit this box (aspect
    /// preserved) and encode `ultrafast`/higher-CRF. `None` renders full
    /// quality — the settings loop's quick look-check is the only setter.
    pub preview: Option<(u32, u32)>,
    /// Requested delivery frame size, px. `None` keeps the source size.
    pub output_size: Option<(u32, u32)>,
    /// Region of the source video to export, normalized 0.0–1.0.
    pub crop: Option<Rect>,
    /// Falling-notes visual variant (keyboard + note styling).
    pub falling_style: FallingStyle,
    /// Optional replacement background layer (image or video) drawn
    /// instead of the recording's video picture.
    pub background: Option<PathBuf>,
    /// Seconds from the start of the rendered video after which the
    /// visualization fades out and `timeout_text` takes its place.
    /// `None` disables the timeout.
    pub timeout_sec: Option<f32>,
    /// Promo text shown after the timeout (newlines separate paragraphs).
    pub timeout_text: String,
    /// Size multiplier for the timeout promo text (`1.0` = default).
    pub timeout_text_scale: f32,
    /// Font treatment for the timeout promo text.
    pub timeout_text_style: TimeoutTextStyle,
    /// Color of the timeout promo text.
    pub timeout_text_color: Color,
}

impl Default for ExportJob {
    fn default() -> Self {
        ExportJob {
            score: PathBuf::new(),
            recording: PathBuf::new(),
            output: PathBuf::new(),
            style: StyleType::Horizontal,
            window: None,
            transcribe: TranscribeOptions {
                omr: default_omr_backend(),
                ..TranscribeOptions::default()
            },
            theme: None,
            band: None,
            opacity: None,
            uniform_measures: true,
            preview: None,
            output_size: None,
            crop: None,
            falling_style: FallingStyle::Classic,
            background: None,
            timeout_sec: None,
            timeout_text: String::new(),
            timeout_text_scale: DEFAULT_TIMEOUT_TEXT_SCALE,
            timeout_text_style: TimeoutTextStyle::Bold,
            timeout_text_color: Color::WHITE,
        }
    }
}

/// What happened inside a job, in order. Structured rather than
/// pre-formatted so callers (CLI, GUI) present it their own way.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub enum Progress {
    /// Rasterizing + OMR-ing the PDF (minutes on a cold OMR cache).
    TranscribeStarted,
    /// The score's note count and written length, seconds.
    Transcribed { notes: usize, score_seconds: f64 },
    /// Decoding the recording's audio into chroma frames.
    ExtractStarted,
    Extracted {
        sample_rate: u32,
        seconds: f64,
        frames: usize,
        hop_ms: f64,
    },
    /// Banded DTW.
    AlignStarted,
    /// Overall alignment confidence (0.0–1.0).
    Aligned { confidence: f64 },
    /// Painting + re-encoding the overlay. `sheet` is true for the
    /// sheet-scroll band, false for falling notes.
    ComposeStarted { sheet: bool },
    Composed {
        frames: u64,
        seconds: f64,
        size: (u32, u32),
    },
}

/// Cooperative cancellation: the token is checked between a job's
/// phases, so a cancel stops the job at the next phase boundary (a
/// running compose still finishes). Clone and hand out freely; all
/// clones share the flag.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// Requests cancellation on every clone of this token.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Why a job failed. Source errors keep their crate's meaning; a job
/// also fails when its score transcribed to nothing, or when it was
/// cancelled (reported distinctly so queues can tell the two apart).
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("transcribing the score: {0}")]
    Transcribe(#[from] PdfInputError),
    #[error("the score transcribed to no notes — is this really sheet music?")]
    NoNotes,
    #[error("extracting audio features: {0}")]
    Extract(#[from] AudioError),
    #[error("aligning: {0}")]
    Align(#[from] AlignmentError),
    #[error("compositing: {0}")]
    Compose(#[from] CompositingError),
    #[error("building the sheet layer: {0}")]
    Sheet(#[from] SheetError),
    #[error("cancelled")]
    Cancelled,
}

/// Runs one export to completion, reporting [`Progress`] events as it
/// goes. Cancels between phases when `cancel` says so — the phase in
/// flight is never interrupted, only the next one never starts.
pub fn run_job(
    job: &ExportJob,
    cancel: &CancelToken,
    on_progress: &mut dyn FnMut(Progress),
) -> Result<ComposeStats, ExportError> {
    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }

    on_progress(Progress::TranscribeStarted);
    let score = transcribe_score(&job.score, &job.transcribe)?;
    // Printed-duration truth: hollow heads (+ dots) override OMR's
    // duration splits before alignment, so windows, the DTW reference,
    // and the highlights all follow what's actually printed.
    let strip_options = StripOptions {
        uniform_measures: job.uniform_measures,
    };
    let (notes, strip) =
        notes_with_printed_durations_with(&score, score.staves_per_system, &strip_options)?;
    if notes.is_empty() {
        return Err(ExportError::NoNotes);
    }
    on_progress(Progress::Transcribed {
        notes: notes.len(),
        score_seconds: notes
            .iter()
            .map(|note| note.end_time)
            .fold(0.0_f64, f64::max),
    });

    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    on_progress(Progress::ExtractStarted);
    let chroma = scoreline_audio_features::extract_chroma_file(&job.recording)?;
    on_progress(Progress::Extracted {
        sample_rate: chroma.sample_rate,
        seconds: chroma.audio_duration,
        frames: chroma.frame_count(),
        hop_ms: chroma.hop_time * 1000.0,
    });

    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    on_progress(Progress::AlignStarted);
    let aligned = scoreline_alignment::align_with_movements(
        &notes,
        &chroma,
        Default::default(),
        &score.movement_starts(),
    )?;
    let confidence = aligned.overall_confidence();
    on_progress(Progress::Aligned { confidence });

    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    on_progress(Progress::ComposeStarted {
        sheet: job.style == StyleType::Horizontal,
    });
    // Sheet mode (the default) builds its layer from the score and the
    // alignment's warp path; falling mode composites full-canvas.
    let (config, sheet) = if job.style == StyleType::Horizontal {
        let layer = SheetLayer::build_with_strip(&score, &aligned.timeline, strip)?;
        (
            RenderConfig {
                style: StyleType::Horizontal,
                position: job.band.unwrap_or(DEFAULT_BAND),
                theme: job.theme.clone().unwrap_or_default(),
                opacity: job.opacity.unwrap_or(1.0),
                timeout_sec: job.timeout_sec,
                timeout_text: job.timeout_text.clone(),
                timeout_text_scale: job.timeout_text_scale,
                timeout_text_style: job.timeout_text_style,
                timeout_text_color: job.timeout_text_color,
                ..RenderConfig::default()
            },
            Some(layer),
        )
    } else {
        (
            RenderConfig {
                style: StyleType::Falling,
                position: Rect::default(),
                theme: job.theme.clone().unwrap_or_default(),
                opacity: job.opacity.unwrap_or(1.0),
                falling_style: job.falling_style,
                timeout_sec: job.timeout_sec,
                timeout_text: job.timeout_text.clone(),
                timeout_text_scale: job.timeout_text_scale,
                timeout_text_style: job.timeout_text_style,
                timeout_text_color: job.timeout_text_color,
                ..RenderConfig::default()
            },
            None,
        )
    };
    // Draft mode trades resolution and encoder effort for turnaround;
    // everything upstream (OMR, alignment) is identical to delivery.
    let params = ComposeParams {
        config,
        sheet,
        window: job.window,
        encoder: match job.preview {
            Some(_) => scoreline_video_io::VideoEncoderOptions {
                preset: Some("ultrafast".into()),
                crf: Some(28),
                ..scoreline_video_io::VideoEncoderOptions::default()
            },
            None => scoreline_video_io::VideoEncoderOptions::default(),
        },
        decode_size: job.preview,
        output_size: job.output_size,
        crop: job.crop,
        background: job.background.clone(),
    };
    let stats = compose_video(&job.recording, &job.output, &aligned.timeline, params)?;
    on_progress(Progress::Composed {
        frames: stats.frames_written,
        seconds: stats.seconds,
        size: stats.size,
    });
    Ok(stats)
}
