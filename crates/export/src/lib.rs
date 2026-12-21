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
    Color, CropKeyframe, FallingStyle, Rect, RenderConfig, StyleType, Theme, TimeoutTextStyle,
    DEFAULT_TIMEOUT_TEXT_SCALE, DEFAULT_TIMEOUT_TEXT_X, DEFAULT_TIMEOUT_TEXT_Y,
};
use scoreline_pdf_input::{
    default_omr_backend, transcribe_score_variants, PdfInputError, ScoreVariants,
    TranscribedScore, TranscribeOptions,
};
use scoreline_sheet::{
    notes_with_printed_durations_with, SheetError, SheetLayer, SheetStrip, StripOptions, DEFAULT_BAND,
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
    /// Moving output-frame keyframes (recording seconds). Non-empty
    /// keyframes take precedence over `crop` and glide the crop frame
    /// between keyed positions.
    pub crop_keyframes: Vec<CropKeyframe>,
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
    /// Normalized horizontal centre of the promo card (`0.5` = centered).
    pub timeout_text_x: f32,
    /// Normalized vertical centre of the promo card (`0.5` = centered).
    pub timeout_text_y: f32,
    /// Video encoder override: `"auto"` (NVENC if usable, else libx264),
    /// `"libx264"`, or `"h264_nvenc"`. `None` keeps the FFmpeg default.
    pub encoder_codec: Option<String>,
    /// Thread cap per software encode; `None` lets the encoder choose.
    pub encoder_threads: Option<u32>,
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
            crop_keyframes: Vec::new(),
            falling_style: FallingStyle::Classic,
            background: None,
            timeout_sec: None,
            timeout_text: String::new(),
            timeout_text_scale: DEFAULT_TIMEOUT_TEXT_SCALE,
            timeout_text_style: TimeoutTextStyle::Bold,
            timeout_text_color: Color::WHITE,
            timeout_text_x: DEFAULT_TIMEOUT_TEXT_X,
            timeout_text_y: DEFAULT_TIMEOUT_TEXT_Y,
            encoder_codec: None,
            encoder_threads: None,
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
    #[error(
        "could not reliably align the score to the recording ({details}) \
         — check that the PDF and recording are the same piece, that the \
         recording performs the whole score (not just an excerpt), and that \
         the music is audible"
    )]
    UnreliableAlignment { details: String },
    #[error("cancelled")]
    Cancelled,
}

/// Rejects alignments that fail the note-level reliability guard. Raw
/// DTW path cost alone let a wrong-piece / excerpt-compressed alignment
/// through at 0.53 confidence while half its notes were unsupported by
/// the recording; see [`scoreline_alignment::AlignmentQuality`].
fn check_alignment_quality(
    quality: &scoreline_alignment::AlignmentQuality,
) -> Result<(), ExportError> {
    if quality.failures().is_empty() {
        return Ok(());
    }
    Err(ExportError::UnreliableAlignment {
        details: quality.summary(),
    })
}

/// The final score timeline, sheet strip and alignment after repeat-
/// variant selection and the reliability guard.
pub struct PreparedAlignment {
    /// The chosen score (repeat-expanded or straight-through written
    /// order), with page images attached.
    pub score: TranscribedScore,
    /// Notes with printed durations, ready for alignment/sheet lighting.
    pub notes: Vec<scoreline_core::NoteEvent>,
    /// Sheet strip built for the chosen score.
    pub strip: SheetStrip,
    /// The final alignment of `notes` to the recording.
    pub aligned: scoreline_alignment::AlignmentResult,
}

/// Chooses between a score's repeat-expanded and straight-through
/// timelines by aligning each candidate to the recording and comparing
/// confidence, then builds the printed-duration notes/strip for the
/// winner, aligns it, and enforces the minimum-confidence guard.
///
/// Sheet music frequently marks repeats "optional"; a recording may play
/// the repeat or skip it. Aligning the wrong timeline stretches or
/// compresses the whole piece, so both are tried against the actual
/// audio. Repeat-free scores have a single candidate and skip the
/// comparison pass.
pub fn prepare_alignment(
    variants: ScoreVariants,
    chroma: &scoreline_audio_features::ChromaFeatures,
    strip_options: &StripOptions,
) -> Result<PreparedAlignment, ExportError> {
    let best_straight = choose_straight_variant(&variants, chroma)?;
    let score = variants.into_selected(best_straight);
    // Printed-duration truth: hollow heads (+ dots) override OMR's
    // duration splits before alignment, so windows, the DTW reference,
    // and the highlights all follow what's actually printed.
    let (notes, strip) =
        notes_with_printed_durations_with(&score, score.staves_per_system, strip_options)?;
    if notes.is_empty() {
        return Err(ExportError::NoNotes);
    }
    let aligned = scoreline_alignment::align_with_movements(
        &notes,
        chroma,
        Default::default(),
        &score.movement_starts(),
    )?;
    let quality = aligned.quality(chroma);
    check_alignment_quality(&quality)?;
    Ok(PreparedAlignment {
        score,
        notes,
        strip,
        aligned,
    })
}

/// Compares a score's repeat-expanded and straight-through candidates
/// against the recording and returns `true` when the straight-through
/// timeline fits better. Repeat-free scores (no straight candidate)
/// always return `false`.
pub fn choose_straight_variant(
    variants: &ScoreVariants,
    chroma: &scoreline_audio_features::ChromaFeatures,
) -> Result<bool, ExportError> {
    let best_confidence = if variants.expanded.notes.is_empty() {
        0.0
    } else {
        scoreline_alignment::align_with_movements(
            &variants.expanded.notes,
            chroma,
            Default::default(),
            &variants.expanded.movement_starts(),
        )?
        .overall_confidence()
    };
    let Some(straight) = variants.straight.as_ref() else {
        return Ok(false);
    };
    if straight.notes.is_empty() {
        return Ok(false);
    }
    let confidence = scoreline_alignment::align_with_movements(
        &straight.notes,
        chroma,
        Default::default(),
        &straight.movement_starts(),
    )?
    .overall_confidence();
    Ok(confidence > best_confidence + 1e-6)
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
    let variants = transcribe_score_variants(&job.score, &job.transcribe)?;
    let (primary_notes, primary_seconds) = {
        let score = &variants.expanded;
        (
            score.notes.len(),
            score
                .notes
                .iter()
                .map(|note| note.end_time)
                .fold(0.0_f64, f64::max),
        )
    };
    on_progress(Progress::Transcribed {
        notes: primary_notes,
        score_seconds: primary_seconds,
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
    let strip_options = StripOptions {
        uniform_measures: job.uniform_measures,
    };
    let PreparedAlignment {
        score,
        notes: _notes,
        strip,
        aligned,
    } = prepare_alignment(variants, &chroma, &strip_options)?;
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
                timeout_text_x: job.timeout_text_x,
                timeout_text_y: job.timeout_text_y,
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
                timeout_text_x: job.timeout_text_x,
                timeout_text_y: job.timeout_text_y,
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
        encoder: scoreline_video_io::VideoEncoderOptions {
            codec: job.encoder_codec.clone(),
            threads: job.encoder_threads,
            ..match job.preview {
                Some(_) => scoreline_video_io::VideoEncoderOptions {
                    preset: Some("ultrafast".into()),
                    crf: Some(28),
                    ..scoreline_video_io::VideoEncoderOptions::default()
                },
                None => scoreline_video_io::VideoEncoderOptions::default(),
            }
        },
        decode_size: job.preview,
        output_size: job.output_size,
        crop: job.crop,
        crop_keyframes: job.crop_keyframes.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_audio_features::{extract_chroma, ChromaOptions};
    use scoreline_core::NoteEvent;
    use scoreline_pdf_input::ScoreVariants;

    const RATE: u32 = 44_100;

    fn note(pitch: u8, start: f64, end: f64) -> NoteEvent {
        NoteEvent {
            pitch,
            start_time: start,
            end_time: end,
            velocity: 100,
            track: 0,
            instrument: None,
        }
    }

    fn render_harmonic(notes: &[NoteEvent]) -> Vec<f32> {
        let rate = f64::from(RATE);
        let total = notes.iter().map(|n| n.end_time).fold(0.0_f64, f64::max);
        let mut samples = vec![0.0_f32; (total * rate).ceil() as usize];
        for note in notes {
            let frequency = 440.0 * ((f64::from(note.pitch) - 69.0) / 12.0).exp2();
            let first = (note.start_time * rate).floor() as usize;
            let last = ((note.end_time * rate).ceil() as usize).min(samples.len());
            for (offset, sample) in samples[first..last].iter_mut().enumerate() {
                let i = first + offset;
                let t = i as f64 / rate;
                let attack = ((t - note.start_time) / 0.005).clamp(0.0, 1.0);
                let release = ((note.end_time - t) / 0.005).clamp(0.0, 1.0);
                let envelope = attack.min(release);
                let mut value = 0.0;
                for k in 1..=5 {
                    value += (std::f64::consts::TAU * frequency * k as f64 * t).sin()
                        / k as f64;
                }
                *sample += (envelope * value) as f32;
            }
        }
        samples
    }

    fn melody() -> Vec<NoteEvent> {
        [60u8, 62, 64, 65, 67, 69, 71, 72]
            .iter()
            .enumerate()
            .map(|(k, &pitch)| note(pitch, 0.5 * k as f64, 0.5 * k as f64 + 0.5))
            .collect()
    }

    fn score_with_notes(notes: Vec<NoteEvent>) -> TranscribedScore {
        TranscribedScore {
            notes,
            sheet: Vec::new(),
            pages: Vec::new(),
            measures: Vec::new(),
            staves_per_system: 1,
        }
    }

    #[test]
    fn optional_repeat_variant_follows_the_recording() {
        let written = melody();
        let mut expanded_notes = written.clone();
        expanded_notes.extend(
            written
                .iter()
                .map(|n| note(n.pitch, n.start_time + 4.0, n.end_time + 4.0)),
        );

        // Recording performs the printed page once (skips the optional
        // repeat): straight-through must win.
        let once_samples = render_harmonic(&written);
        let once_chroma = extract_chroma(&once_samples, RATE, ChromaOptions::default());
        let variants_once = ScoreVariants {
            expanded: score_with_notes(expanded_notes.clone()),
            straight: Some(score_with_notes(written.clone())),
        };
        assert!(
            choose_straight_variant(&variants_once, &once_chroma).unwrap(),
            "a written-once performance must select the straight-through score"
        );

        // Recording performs the repeat: the expanded timeline must win.
        let mut twice_notes = written.clone();
        twice_notes.extend(
            written
                .iter()
                .map(|n| note(n.pitch, n.start_time + 4.0, n.end_time + 4.0)),
        );
        let twice_samples = render_harmonic(&twice_notes);
        let twice_chroma = extract_chroma(&twice_samples, RATE, ChromaOptions::default());
        let variants_twice = ScoreVariants {
            expanded: score_with_notes(expanded_notes),
            straight: Some(score_with_notes(written)),
        };
        assert!(
            !choose_straight_variant(&variants_twice, &twice_chroma).unwrap(),
            "a performance that plays the repeat must keep the expanded score"
        );
    }

    #[test]
    fn reliability_gate_rejects_weak_note_level_evidence() {
        let good = scoreline_alignment::AlignmentQuality {
            confidence: 0.78,
            mean_note_confidence: 0.66,
            median_note_confidence: 0.78,
            weak_note_fraction: 0.22,
            onset_alignment_rate: Some(0.98),
            pitch_top3_rate: Some(0.86),
            score_span_seconds: 71.0,
            audio_span_seconds: 86.0,
        };
        assert!(check_alignment_quality(&good).is_ok());

        // Measured on the public "Dives and Lazarus" mismatch: raw DTW
        // confidence passed the old 0.40 floor while the tracker ran
        // ~2.5x ahead of the recording.
        let excerpt_compressed = scoreline_alignment::AlignmentQuality {
            confidence: 0.53,
            mean_note_confidence: 0.42,
            median_note_confidence: 0.30,
            weak_note_fraction: 0.50,
            onset_alignment_rate: Some(0.48),
            pitch_top3_rate: Some(0.57),
            score_span_seconds: 52.5,
            audio_span_seconds: 35.3,
        };
        let error = check_alignment_quality(&excerpt_compressed).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("could not reliably align the score to the recording"));
        assert!(message.contains("not just an excerpt"));
        assert!(message.contains("median note confidence 0.30"));
        assert!(message.contains("48% of printed onsets on recorded attacks"));

        // The milder failure mode (wrong piece with a luckier path)
        // still has to be caught by onset/pitch evidence.
        let wrong_piece = scoreline_alignment::AlignmentQuality {
            confidence: 0.625,
            mean_note_confidence: 0.52,
            median_note_confidence: 0.564,
            weak_note_fraction: 0.38,
            onset_alignment_rate: Some(0.53),
            pitch_top3_rate: Some(0.66),
            score_span_seconds: 52.5,
            audio_span_seconds: 45.5,
        };
        assert!(check_alignment_quality(&wrong_piece).is_err());
    }

    #[test]
    fn repeat_free_score_never_selects_straight() {
        let chroma = extract_chroma(&render_harmonic(&melody()), RATE, ChromaOptions::default());
        let variants = ScoreVariants {
            expanded: score_with_notes(melody()),
            straight: None,
        };
        assert!(!choose_straight_variant(&variants, &chroma).unwrap());
    }
}
