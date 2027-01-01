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
use scoreline_audio_features::{AudioError, ChromaFeatures};
use scoreline_compositing::{compose_video, ComposeParams, ComposeStats, CompositingError};
use scoreline_core::{
    Color, CropKeyframe, FallingStyle, Rect, RenderConfig, StyleType, Theme, TimeoutTextStyle,
    DEFAULT_TIMEOUT_TEXT_SCALE, DEFAULT_TIMEOUT_TEXT_X, DEFAULT_TIMEOUT_TEXT_Y,
};
use scoreline_pdf_input::{
    default_omr_backend, transcribe_score_variants, PdfInputError, ScoreVariants,
    TranscribeOptions, TranscribedScore,
};
use scoreline_sheet::{
    notes_with_printed_durations_and_recovery, SheetError, SheetLayer, SheetStrip, StripOptions,
    DEFAULT_BAND,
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
    /// Band opacity override. `None` keeps the 0.7 default; below 1.0
    /// the whole band (paper and ink) lets the video through.
    pub opacity: Option<f32>,
    /// Re-layout measures to widths proportional to their printed
    /// duration, so every measure reads the same size. On by default;
    /// off restores the engraved spacing.
    pub uniform_measures: bool,
    /// Explicit user override: keep the best-effort alignment even when
    /// the note-level reliability guard fails.
    pub allow_unreliable_alignment: bool,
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
            allow_unreliable_alignment: false,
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

/// Where a recording that performs only an excerpt sits on the printed
/// score. Stored alongside a prepared alignment so callers can tell the
/// user (and their logs) that the whole PDF is not being performed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreExcerptInfo {
    /// Score-time start of the first played note.
    pub score_start: f64,
    /// Score-time end of the last played note.
    pub score_end: f64,
    /// How many score notes the excerpt contains.
    pub notes: usize,
}

/// The final score timeline, sheet strip and alignment after repeat-
/// variant selection and the reliability guard. When the recording
/// performs only a contiguous excerpt of the score, `notes`, `strip`,
/// and `aligned` are narrowed to that excerpt and `excerpt` says where
/// it sits; `score` remains the full chosen transcription so note/ink
/// identity lookups and measure metadata stay intact.
pub struct PreparedAlignment {
    /// The chosen score (repeat-expanded or straight-through written
    /// order), with page images attached.
    pub score: TranscribedScore,
    /// Notes with printed durations, ready for alignment/sheet lighting
    /// (only the played excerpt when `excerpt` is set).
    pub notes: Vec<scoreline_core::NoteEvent>,
    /// Sheet strip built for the chosen score (cropped to the played
    /// measures when `excerpt` is set).
    pub strip: SheetStrip,
    /// The final alignment of `notes` to the recording, on the printed
    /// score's clock (`score_time_offset` carries an excerpt's rebase).
    pub aligned: scoreline_alignment::AlignmentResult,
    /// Set when the recording performs only a contiguous excerpt of the
    /// score rather than the whole piece.
    pub excerpt: Option<ScoreExcerptInfo>,
}

/// Chooses between a score's repeat-expanded and straight-through
/// timelines by aligning each candidate to the recording and comparing
/// confidence, then builds the printed-duration notes/strip for the
/// winner, aligns it, and enforces the note-level reliability guard.
///
/// When the whole-score alignment fails the guard, a recording that
/// performs only a contiguous excerpt of the score is detected and
/// aligned on its own (cropped strip, excerpt-only notes). If no
/// excerpt explains the recording either, the whole-score failure is
/// returned.
///
/// Sheet music frequently marks repeats "optional"; a recording may play
/// the repeat or skip it. Aligning the wrong timeline stretches or
/// compresses the whole piece, so both are tried against the actual
/// audio. Repeat-free scores have a single candidate and skip the
/// comparison pass.
pub fn prepare_alignment(
    variants: ScoreVariants,
    chroma: &ChromaFeatures,
    strip_options: &StripOptions,
) -> Result<PreparedAlignment, ExportError> {
    prepare_alignment_with_options(variants, chroma, strip_options, false)
}

/// [`prepare_alignment`] with an explicit `allow_unreliable_alignment`
/// override: when set and no candidate passes the reliability guard,
/// the best-scoring alignment (whole-score or localized recording
/// window) is returned instead of failing.
pub fn prepare_alignment_with_options(
    variants: ScoreVariants,
    chroma: &ChromaFeatures,
    strip_options: &StripOptions,
    allow_unreliable_alignment: bool,
) -> Result<PreparedAlignment, ExportError> {
    let best_straight = choose_straight_variant(&variants, chroma)?;
    let mut score = variants.into_selected(best_straight);
    // Printed-duration truth: hollow heads (+ dots) override OMR's
    // duration splits before alignment, so windows, the DTW reference,
    // and the highlights all follow what's actually printed. Detected
    // noteheads the OMR dropped are recovered into the score here too,
    // so DTW places the printed run instead of jumping the next chord
    // early (highlights/playhead running ahead of the recording).
    let staves_per_system = score.staves_per_system;
    let (notes, strip) = notes_with_printed_durations_and_recovery(
        &mut score,
        staves_per_system,
        strip_options,
    )?;
    if notes.is_empty() {
        return Err(ExportError::NoNotes);
    }
    let movements = score.movement_starts();
    let measure_spans: Vec<(f64, f64)> = score
        .measures
        .iter()
        .map(|measure| (measure.start_time, measure.start_time + measure.duration))
        .collect();
    let aligned = scoreline_alignment::align_with_movements_recovering_omissions(
        &notes,
        chroma,
        Default::default(),
        &movements,
        &measure_spans,
    )?;
    let quality = aligned.quality(chroma);
    let full_failure = check_alignment_quality(&quality).err();
    let full_details = match &full_failure {
        Some(ExportError::UnreliableAlignment { details }) => details.clone(),
        _ => String::new(),
    };
    let opening_unreliable = full_failure.is_none() && opening_is_unreliable(&score, &aligned);
    if full_failure.is_none() && !opening_unreliable {
        return Ok(finish_prepared(score, notes, strip, aligned, None));
    }
    let full_score = reliability_sum(&quality);
    let full_available = full_failure.is_none();
    // The recording may carry unrelated audio before/after the piece
    // (another song in a sneak-peek medley, a spoken walkthrough). The
    // global alignment stretches the score over all of it and fails the
    // gate; locate the contiguous audio window that actually performs
    // the score and align just that window.
    let mut window_candidate: Option<scoreline_alignment::AlignmentResult> = None;
    let mut window_score = f64::NEG_INFINITY;
    if !full_available {
        if let Some(window) =
            scoreline_alignment::find_recording_window(&notes, chroma, Default::default())
        {
            let window_aligned = scoreline_alignment::align_with_movements_in_window(
                &notes,
                chroma,
                Default::default(),
                &movements,
                &window,
            )?;
            let window_quality = window_aligned.quality(chroma);
            if window_quality.failures().is_empty() {
                return Ok(finish_prepared(score, notes, strip, window_aligned, None));
            }
            window_score = reliability_sum(&window_quality);
            window_candidate = Some(window_aligned);
        }
    }
    // Keep the full alignment available when a weak-looking opening
    // turns out to be a legitimate quiet measure rather than a false
    // start replaced by a later excerpt.
    let (strip_for_excerpt, strip_for_full) = if full_available {
        (strip.clone(), Some(strip))
    } else if allow_unreliable_alignment {
        (strip.clone(), Some(strip))
    } else {
        (strip, None)
    };
    match prepare_excerpt(&score, &notes, strip_for_excerpt, chroma, &movements)? {
        Some((excerpt_notes, excerpt_strip, excerpt_aligned, excerpt)) => {
            if full_available {
                let excerpt_quality = excerpt_aligned.quality(chroma);
                let excerpt_score = reliability_sum(&excerpt_quality);
                if !excerpt_quality.failures().is_empty()
                    || excerpt_score <= full_score + OPENING_FALLBACK_MIN_GAIN
                {
                    return Ok(finish_prepared(
                        score,
                        notes,
                        strip_for_full.expect("full alignment keeps its strip"),
                        aligned,
                        None,
                    ));
                }
            }
            Ok(finish_prepared(
                score,
                excerpt_notes,
                excerpt_strip,
                excerpt_aligned,
                Some(excerpt),
            ))
        }
        None if full_available => Ok(finish_prepared(
            score,
            notes,
            strip_for_full.expect("full alignment keeps its strip"),
            aligned,
            None,
        )),
        None if allow_unreliable_alignment => {
            let fallback_strip = strip_for_full.expect("override keeps its strip");
            if let Some(window_aligned) = window_candidate {
                if window_score > full_score {
                    return Ok(finish_prepared(
                        score,
                        notes,
                        fallback_strip,
                        window_aligned,
                        None,
                    ));
                }
            }
            Ok(finish_prepared(score, notes, fallback_strip, aligned, None))
        }
        None => Err(ExportError::UnreliableAlignment {
            details: full_details,
        }),
    }
}

/// Wraps a chosen alignment in [`PreparedAlignment`], folding recovered
/// orphan tie starts into their held stop notes afterwards (only for a
/// whole-score/window alignment, where `score` and `strip` are 1:1).
fn finish_prepared(
    mut score: TranscribedScore,
    mut notes: Vec<scoreline_core::NoteEvent>,
    mut strip: SheetStrip,
    mut aligned: scoreline_alignment::AlignmentResult,
    excerpt: Option<ScoreExcerptInfo>,
) -> PreparedAlignment {
    if excerpt.is_none() {
        fold_orphan_tie_recoveries(&mut score, &mut strip, &mut aligned);
        notes = score.notes.clone();
    }
    PreparedAlignment {
        score,
        notes,
        strip,
        aligned,
        excerpt,
    }
}

/// Folds a recovered printed tie-start chord into the held note its
/// orphan tie stop already created.
///
/// The OMR sometimes keeps only a tie's stop segment (the MusicXML
/// `<tie type="stop"/>` whose start it dropped); recovery then adds
/// the unmatched printed onset chord as a fresh score note before
/// alignment. DTW needs those separate printed onsets to build its
/// warp, but left as two consecutive notes the recovery onset lands
/// ahead of the recording's single strike (the 208.33 s C5+G5 report:
/// onset light at 208.12 s, audio attack at 208.63 s). Once the warp
/// is settled, move the onset note's window to the stop's aligned
/// attack and keep the stop's held end, then drop the stop note and
/// its continuation head so the tie lights once, at the attack, on
/// its printed onset head.
fn fold_orphan_tie_recoveries(
    score: &mut TranscribedScore,
    strip: &mut SheetStrip,
    aligned: &mut scoreline_alignment::AlignmentResult,
) {
    if score.notes.len() != strip.notes.len() || score.notes.len() != aligned.timeline.notes.len() {
        return;
    }
    const TIE_JOIN_EPS_S: f64 = 0.05;
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for stop in 0..score.notes.len() {
        let Some(meta) = score.sheet.get(stop) else {
            continue;
        };
        if !meta.orphan_tie_stop {
            continue;
        }
        let stop_note = &score.notes[stop];
        let onset = (0..stop).rev().find(|&index| {
            let note = &score.notes[index];
            let Some(onset_meta) = score.sheet.get(index) else {
                return false;
            };
            !onset_meta.orphan_tie_stop
                && note.pitch == stop_note.pitch
                && note.track == stop_note.track
                && note.start_time < stop_note.start_time - 1e-4
                && (note.end_time - stop_note.start_time).abs() <= TIE_JOIN_EPS_S
        });
        if let Some(onset) = onset {
            pairs.push((onset, stop));
        }
    }
    if pairs.is_empty() {
        return;
    }
    let find_aligned = |notes: &[scoreline_core::AlignedNoteEvent],
                        note: &scoreline_core::NoteEvent|
     -> Option<usize> {
        notes.iter().position(|aligned_note| {
            aligned_note.score_start.to_bits() == note.start_time.to_bits()
                && aligned_note.pitch == note.pitch
                && aligned_note.track == note.track
        })
    };
    let mut remove_aligned: Vec<usize> = Vec::new();
    for &(onset, stop) in &pairs {
        let onset_note = score.notes[onset].clone();
        let stop_note = score.notes[stop].clone();
        score.notes[onset].end_time = score.notes[onset].end_time.max(stop_note.end_time);
        if let (Some(onset_ai), Some(stop_ai)) = (
            find_aligned(&aligned.timeline.notes, &onset_note),
            find_aligned(&aligned.timeline.notes, &stop_note),
        ) {
            let stop_aligned = aligned.timeline.notes[stop_ai].clone();
            let onset_confidence = aligned.timeline.notes[onset_ai].confidence;
            let target = &mut aligned.timeline.notes[onset_ai];
            target.score_end = stop_aligned.score_end;
            // When the recording strikes the onset separately — a tie
            // that begins on the last eighth before a barline and holds
            // across it, where the onset aligned with strong pitch
            // confidence and the continuation stop is only the held
            // tail — keep the onset's own strike and extend its light
            // through the stop's held end. Only a phantom onset (weak
            // confidence, ahead of the recording's single strike at the
            // stop) moves onto the stop's attack.
            if stop_aligned.confidence > onset_confidence + 0.15 {
                target.audio_start = stop_aligned.audio_start;
            }
            target.audio_end = stop_aligned.audio_end;
            target.confidence = target.confidence.max(stop_aligned.confidence);
            remove_aligned.push(stop_ai);
        }
    }
    remove_aligned.sort_unstable();
    remove_aligned.dedup();
    for index in remove_aligned.into_iter().rev() {
        aligned.timeline.notes.remove(index);
    }
    aligned.timeline.notes.sort_by(|a, b| {
        a.audio_start
            .partial_cmp(&b.audio_start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut stops: Vec<usize> = pairs.iter().map(|&(_, stop)| stop).collect();
    stops.sort_unstable();
    stops.dedup();
    for index in stops.into_iter().rev() {
        score.notes.remove(index);
        if index < score.sheet.len() {
            score.sheet.remove(index);
        }
        if index < strip.notes.len() {
            strip.notes.remove(index);
        }
        if index < strip.note_space.len() {
            strip.note_space.remove(index);
        }
    }
}

/// Result of aligning one candidate excerpt slice (still on the
/// excerpt's shifted clock; `prepare_excerpt` rebases it).
struct ExcerptFit {
    first_note: usize,
    end_note: usize,
    offset: f64,
    aligned: scoreline_alignment::AlignmentResult,
}

/// Confidence floor below which a boundary onset in the *untrimmed*
/// padded candidate is treated as padding to try trimming.
const EXCERPT_BOUNDARY_WEAK_CONFIDENCE: f32 = 0.25;
/// At most this many onset groups are tried for trimming at each edge
/// (one coarse block of padding can hold only a handful).
const EXCERPT_TRIM_MAX_ONSETS: usize = 2;
/// Trimming a weak boundary onset is kept only when it improves the
/// combined quality score by this much over keeping it (unless keeping
/// it fails the reliability guard outright).
const EXCERPT_TRIM_MIN_GAIN: f64 = 0.04;
/// Matches the highlight QA's isolated-strike audit.
const EXCERPT_ATTACK_ISOLATION_S: f64 = 0.25;
const EXCERPT_ATTACK_LIGHT_TOLERANCE_S: f64 = 0.15;

fn onset_groups(notes: &[scoreline_core::NoteEvent]) -> Vec<(f64, usize, usize)> {
    let mut groups: Vec<(f64, usize, usize)> = Vec::new();
    for (index, note) in notes.iter().enumerate() {
        match groups.last_mut() {
            Some((start, _, end)) if (note.start_time - *start).abs() <= 1e-6 => *end = index + 1,
            _ => groups.push((note.start_time, index, index + 1)),
        }
    }
    groups
}

fn count_distinct_onsets(notes: &[scoreline_core::NoteEvent]) -> usize {
    onset_groups(notes).len()
}

fn isolated_unlit_attacks(timeline: &scoreline_core::AlignedTimeline) -> usize {
    let attacks = &timeline.audio_attack_times;
    let mut unlit = 0_usize;
    for (index, &attack) in attacks.iter().enumerate() {
        let isolated = attacks.iter().enumerate().all(|(other_index, &other)| {
            other_index == index || (other - attack).abs() > EXCERPT_ATTACK_ISOLATION_S
        });
        if !isolated {
            continue;
        }
        if !timeline
            .notes
            .iter()
            .any(|note| (note.audio_start - attack).abs() <= EXCERPT_ATTACK_LIGHT_TOLERANCE_S)
        {
            unlit += 1;
        }
    }
    unlit
}

/// Sum of the four note-level reliability metrics (each higher is
/// better). Used to compare two alignments that both pass the guard.
fn reliability_sum(quality: &scoreline_alignment::AlignmentQuality) -> f64 {
    quality.confidence
        + quality.median_note_confidence
        + quality.onset_alignment_rate.unwrap_or(0.0)
        + quality.pitch_top3_rate.unwrap_or(0.0)
}

/// Combined ranking for candidate excerpt slices: all four reliability
/// metrics count positively, uncovered isolated strikes count against.
fn excerpt_fit_score(
    quality: &scoreline_alignment::AlignmentQuality,
    aligned: &scoreline_alignment::AlignmentResult,
) -> f64 {
    reliability_sum(quality) - 0.25 * isolated_unlit_attacks(&aligned.timeline) as f64
}

fn align_shifted_slice(
    slice: &[scoreline_core::NoteEvent],
    offset: f64,
    chroma: &ChromaFeatures,
    movements: &[f64],
) -> Result<scoreline_alignment::AlignmentResult, ExportError> {
    let shifted: Vec<scoreline_core::NoteEvent> = slice
        .iter()
        .map(|note| {
            let mut shifted = note.clone();
            shifted.start_time -= offset;
            shifted.end_time -= offset;
            shifted
        })
        .collect();
    let last_end = slice
        .iter()
        .map(|note| note.end_time)
        .fold(offset, f64::max);
    let mut shifted_movements: Vec<f64> = movements
        .iter()
        .copied()
        .filter(|&time| time >= offset - 1e-6 && time <= last_end + 1e-6)
        .map(|time| (time - offset).max(0.0))
        .collect();
    shifted_movements.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    shifted_movements.dedup_by(|a, b| (*a - *b).abs() <= 1e-6);
    Ok(scoreline_alignment::align_with_movements(
        &shifted,
        chroma,
        Default::default(),
        &shifted_movements,
    )?)
}

/// Minimum gain in the combined excerpt-fit score needed to keep extra
/// leading onset groups that the coarse open-begin search skipped.
const EXCERPT_EXTEND_MIN_GAIN: f64 = 0.02;
/// When a globally reliable whole-score alignment still puts the
/// opening measure on unsupported audio, an excerpt alignment must beat
/// it by this combined-score margin before the leading material is
/// treated as a false start / unperformed intro.
const OPENING_FALLBACK_MIN_GAIN: f64 = 0.02;

/// Does the first printed measure fail note-level support even though
/// the alignment passed the global gate? A false start followed by a
/// pause and a resumption partway through the score can leave one bad
/// measure inside hundreds of good notes, invisible to whole-piece
/// medians; the first measure is where a recording can silently start
/// on the wrong note, so it is checked on its own.
fn opening_is_unreliable(
    score: &TranscribedScore,
    aligned: &scoreline_alignment::AlignmentResult,
) -> bool {
    let Some(first) = score.measures.first() else {
        return false;
    };
    if first.duration <= 0.0 {
        return false;
    }
    let end = first.start_time + first.duration;
    let mut confidences: Vec<f32> = aligned
        .timeline
        .notes
        .iter()
        .filter(|note| note.score_start < end - 1e-6)
        .map(|note| note.confidence.clamp(0.0, 1.0))
        .collect();
    if confidences.len() < 3 {
        return false;
    }
    confidences.sort_by(|a, b| a.total_cmp(b));
    let median = f64::from(confidences[confidences.len() / 2]);
    median < scoreline_alignment::MIN_RELIABLE_MEDIAN_NOTE_CONFIDENCE
}

/// Picks the best full-resolution alignment among the padded excerpt
/// candidate and (when the outer padded onsets are unsupported by the
/// recording) trims of up to two boundary onset groups at either edge.
fn fit_excerpt(
    notes: &[scoreline_core::NoteEvent],
    chroma: &ChromaFeatures,
    movements: &[f64],
    span: &scoreline_alignment::ScoreExcerpt,
    measures: &[scoreline_core::MeasureSpan],
) -> Result<Option<ExcerptFit>, ExportError> {
    let candidate = &notes[span.first_note..span.end_note];
    if candidate.len() < 4 {
        return Ok(None);
    }
    let groups = onset_groups(candidate);
    if groups.len() < 3 {
        return Ok(None);
    }
    let baseline_offset = candidate[0].start_time;
    let baseline_aligned = align_shifted_slice(candidate, baseline_offset, chroma, movements)?;
    let baseline_quality = baseline_aligned.quality(chroma);
    let baseline_ok = baseline_quality.failures().is_empty();
    let baseline_score = if baseline_ok {
        excerpt_fit_score(&baseline_quality, &baseline_aligned)
    } else {
        f64::NEG_INFINITY
    };
    let mut boundary_confidence: std::collections::HashMap<u64, f32> =
        std::collections::HashMap::new();
    for note in &baseline_aligned.timeline.notes {
        let entry = boundary_confidence
            .entry(note.score_start.to_bits())
            .or_insert(0.0);
        if note.confidence > *entry {
            *entry = note.confidence;
        }
    }
    let weak = |start_time: f64| -> bool {
        let local = start_time - baseline_offset;
        boundary_confidence
            .get(&local.to_bits())
            .copied()
            .unwrap_or(0.0)
            < EXCERPT_BOUNDARY_WEAK_CONFIDENCE
    };
    let mut start_trim_onsets = 0_usize;
    for (start_time, _, _) in groups.iter().take(EXCERPT_TRIM_MAX_ONSETS) {
        if *start_time < span.core_start_time - 1e-9 && weak(*start_time) {
            start_trim_onsets += 1;
        } else {
            break;
        }
    }
    let mut end_trim_onsets = 0_usize;
    for (start_time, _, _) in groups.iter().rev().take(EXCERPT_TRIM_MAX_ONSETS) {
        if *start_time >= span.core_end_time - 1e-9 && weak(*start_time) {
            end_trim_onsets += 1;
        } else {
            break;
        }
    }

    struct Candidate {
        fit: ExcerptFit,
        score: f64,
    }

    let mut trim_best: Option<Candidate> = None;
    if start_trim_onsets > 0 || end_trim_onsets > 0 {
        for trim_start in 0..=start_trim_onsets {
            for trim_end in 0..=end_trim_onsets {
                if trim_start == 0 && trim_end == 0 {
                    continue;
                }
                let start_rel = if trim_start == 0 {
                    0
                } else {
                    groups[trim_start - 1].2
                };
                let end_rel = if trim_end == 0 {
                    candidate.len()
                } else {
                    groups[groups.len() - trim_end].1
                };
                if end_rel <= start_rel || end_rel - start_rel < 4 {
                    continue;
                }
                let first_note = span.first_note + start_rel;
                let end_note = span.first_note + end_rel;
                let slice = &notes[first_note..end_note];
                if count_distinct_onsets(slice) < 3 {
                    continue;
                }
                let offset = slice[0].start_time;
                let aligned = align_shifted_slice(slice, offset, chroma, movements)?;
                let quality = aligned.quality(chroma);
                if !quality.failures().is_empty() {
                    continue;
                }
                let score = excerpt_fit_score(&quality, &aligned);
                if trim_best
                    .as_ref()
                    .is_none_or(|current| score > current.score)
                {
                    trim_best = Some(Candidate {
                        fit: ExcerptFit {
                            first_note,
                            end_note,
                            offset,
                            aligned,
                        },
                        score,
                    });
                }
            }
        }
    }
    // A coarse open-begin search can land one onset group late when the
    // recording opens on a slow or softly voiced chord; try restoring a
    // few earlier printed onset groups when they fit and improve the
    // combined reliability score.
    let mut extension_best: Option<Candidate> = None;
    let all_groups = onset_groups(notes);
    let span_start_time = notes.get(span.first_note).map(|note| note.start_time);
    // Never extend backward across a barline: a coarse search landing
    // mid-measure can recover an earlier beat of the same measure, but
    // the previous measure is a different phrase (and may belong to a
    // false start that the recording never replayed). The barline is
    // also the natural cut for the cropped sheet strip.
    let measure_floor = span_start_time.and_then(|start| {
        measures
            .iter()
            .filter(|measure| {
                measure.duration > 0.0
                    && measure.start_time <= start + 1e-6
                    && start < measure.start_time + measure.duration - 1e-6
            })
            .map(|measure| measure.start_time)
            .fold(None, |current: Option<f64>, value| {
                Some(current.map_or(value, |existing| existing.max(value)))
            })
    });
    if let (Some(span_group), Some(measure_floor)) = (
        all_groups
            .iter()
            .position(|(_, start_index, _)| *start_index == span.first_note),
        measure_floor,
    ) {
        for extend in 1..=EXCERPT_TRIM_MAX_ONSETS {
            if span_group < extend {
                break;
            }
            let first_note = all_groups[span_group - extend].1;
            if notes[first_note].start_time < measure_floor - 1e-6 {
                break;
            }
            let slice = &notes[first_note..span.end_note];
            if slice.len() < 4 || count_distinct_onsets(slice) < 3 {
                continue;
            }
            let offset = slice[0].start_time;
            let aligned = align_shifted_slice(slice, offset, chroma, movements)?;
            let quality = aligned.quality(chroma);
            if !quality.failures().is_empty() {
                continue;
            }
            let score = excerpt_fit_score(&quality, &aligned);
            if extension_best
                .as_ref()
                .is_none_or(|current| score > current.score)
            {
                extension_best = Some(Candidate {
                    fit: ExcerptFit {
                        first_note,
                        end_note: span.end_note,
                        offset,
                        aligned,
                    },
                    score,
                });
            }
        }
    }

    let trim_kept = if baseline_ok {
        trim_best.filter(|candidate| candidate.score >= baseline_score + EXCERPT_TRIM_MIN_GAIN)
    } else {
        trim_best
    };
    let current: Option<Candidate> = if baseline_ok {
        let trim_score = trim_kept.as_ref().map(|candidate| candidate.score);
        if trim_score.is_some_and(|score| score > baseline_score) {
            trim_kept
        } else {
            Some(Candidate {
                fit: ExcerptFit {
                    first_note: span.first_note,
                    end_note: span.end_note,
                    offset: baseline_offset,
                    aligned: baseline_aligned,
                },
                score: baseline_score,
            })
        }
    } else {
        trim_kept
    };
    match (current, extension_best) {
        (Some(current), Some(extension))
            if extension.score > current.score + EXCERPT_EXTEND_MIN_GAIN =>
        {
            Ok(Some(extension.fit))
        }
        (Some(current), _) => Ok(Some(current.fit)),
        (None, Some(extension)) => Ok(Some(extension.fit)),
        (None, None) => Ok(None),
    }
}

/// Aligns a recording against just the contiguous excerpt of the score
/// it performs. Returns `None` when no excerpt candidate matches the
/// recording reliably, leaving the caller's whole-score failure intact.
fn prepare_excerpt(
    score: &TranscribedScore,
    notes: &[scoreline_core::NoteEvent],
    mut strip: SheetStrip,
    chroma: &ChromaFeatures,
    movements: &[f64],
) -> Result<
    Option<(
        Vec<scoreline_core::NoteEvent>,
        SheetStrip,
        scoreline_alignment::AlignmentResult,
        ScoreExcerptInfo,
    )>,
    ExportError,
> {
    let Some(span) = scoreline_alignment::find_score_excerpt(notes, chroma, Default::default())
    else {
        return Ok(None);
    };
    let Some(fit) = fit_excerpt(notes, chroma, movements, &span, &score.measures)? else {
        return Ok(None);
    };
    let slice = &notes[fit.first_note..fit.end_note];
    let offset = fit.offset;
    let mut aligned = fit.aligned;
    // Rebase the excerpt alignment onto the printed score's clock so
    // strip measure boxes, spot identity, and the scroll map all share
    // one coordinate system.
    let original_start: std::collections::HashMap<(u64, u8, u16), f64> = slice
        .iter()
        .map(|note| {
            (
                ((note.start_time - offset).to_bits(), note.pitch, note.track),
                note.start_time,
            )
        })
        .collect();
    for note in &mut aligned.timeline.notes {
        let key = (note.score_start.to_bits(), note.pitch, note.track);
        if let Some(&start) = original_start.get(&key) {
            note.score_start = start;
        } else {
            note.score_start += offset;
        }
        note.score_end += offset;
    }
    aligned.timeline.score_time_offset = offset;

    let first_start = slice[0].start_time;
    let last_start = slice
        .iter()
        .map(|note| note.start_time)
        .fold(first_start, f64::max);
    let measure_ids: Vec<u32> = score
        .measures
        .iter()
        .filter(|measure| {
            measure.start_time + measure.duration > first_start + 1e-9
                && measure.start_time <= last_start + 1e-6
        })
        .map(|measure| measure.measure)
        .collect();
    if !measure_ids.is_empty() {
        let _ = strip.crop_to_measures(&measure_ids);
    }
    let score_end = slice
        .iter()
        .map(|note| note.end_time)
        .fold(first_start, f64::max);
    Ok(Some((
        slice.to_vec(),
        strip,
        aligned,
        ScoreExcerptInfo {
            score_start: first_start,
            score_end,
            notes: slice.len(),
        },
    )))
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
        excerpt: _excerpt,
    } = prepare_alignment_with_options(
        variants,
        &chroma,
        &strip_options,
        job.allow_unreliable_alignment,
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
                opacity: job.opacity.unwrap_or(0.7),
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
                opacity: job.opacity.unwrap_or(0.7),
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
                    value += (std::f64::consts::TAU * frequency * k as f64 * t).sin() / k as f64;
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
    fn excerpt_fit_trims_padded_boundary_notes_but_keeps_played_ones() {
        let pitches = [
            60u8, 62, 64, 65, 67, 69, 71, 72, 74, 76, 77, 79, 81, 79, 77, 76, 74, 72, 71, 69,
        ];
        let score: Vec<NoteEvent> = pitches
            .iter()
            .enumerate()
            .map(|(k, &pitch)| note(pitch, 0.45 * k as f64, 0.45 * k as f64 + 0.45))
            .collect();
        let excerpt_notes: Vec<NoteEvent> = score[6..16]
            .iter()
            .map(|n| {
                note(
                    n.pitch,
                    n.start_time - score[6].start_time,
                    n.end_time - score[6].start_time,
                )
            })
            .collect();
        let chroma = extract_chroma(
            &render_harmonic(&excerpt_notes),
            RATE,
            ChromaOptions::default(),
        );
        let span = scoreline_alignment::find_score_excerpt(&score, &chroma, Default::default())
            .expect("candidate span");
        let fit = fit_excerpt(&score, &chroma, &[], &span, &[])
            .unwrap()
            .expect("excerpt must fit");
        assert_eq!(
            (fit.first_note, fit.end_note),
            (6, 16),
            "padding must be trimmed to the played notes"
        );
        assert!(
            fit.aligned.quality(&chroma).failures().is_empty(),
            "trimmed excerpt must pass the reliability guard"
        );
    }

    #[test]
    fn excerpt_fit_recovers_an_earlier_onset_inside_the_same_measure() {
        let pitches = [
            60u8, 64, 67, 72, 62, 65, 69, 74, 53, 57, 60, 65, 55, 59, 62, 67,
        ];
        let score: Vec<NoteEvent> = pitches
            .iter()
            .enumerate()
            .map(|(k, &pitch)| note(pitch, 0.5 * k as f64, 0.5 * k as f64 + 0.5))
            .collect();
        let measures: Vec<scoreline_core::MeasureSpan> = (0..4)
            .map(|m| scoreline_core::MeasureSpan {
                measure: m,
                start_time: 2.0 * m as f64,
                duration: 2.0,
                length_q: 4.0,
            })
            .collect();
        // Recording starts at measure 2 (note index 4). Fabricate a coarse
        // candidate that landed two onsets late (index 6, still inside the
        // same measure); fit_excerpt must restore an earlier onset group.
        let played: Vec<NoteEvent> = score[4..16]
            .iter()
            .map(|n| {
                note(
                    n.pitch,
                    n.start_time - score[4].start_time,
                    n.end_time - score[4].start_time,
                )
            })
            .collect();
        let chroma = extract_chroma(&render_harmonic(&played), RATE, ChromaOptions::default());
        let span = scoreline_alignment::ScoreExcerpt {
            first_note: 6,
            end_note: 16,
            score_start: score[6].start_time,
            score_end: score[15].end_time,
            core_start_time: score[6].start_time,
            core_end_time: score[15].end_time,
        };
        let fit = fit_excerpt(&score, &chroma, &[], &span, &measures)
            .unwrap()
            .expect("excerpt must fit");
        assert_eq!(
            fit.first_note, 5,
            "an earlier onset in the same measure must be recovered"
        );
        assert_eq!(fit.end_note, 16);
    }

    #[test]
    fn a_weak_opening_measure_is_flagged_even_when_the_whole_piece_passes() {
        let score = TranscribedScore {
            notes: Vec::new(),
            sheet: Vec::new(),
            pages: Vec::new(),
            measures: vec![scoreline_core::MeasureSpan {
                measure: 0,
                start_time: 0.0,
                duration: 1.5,
                length_q: 3.0,
            }],
            staves_per_system: 1,
        };
        let make_note = |pitch: u8, start: f64, confidence: f32| scoreline_core::AlignedNoteEvent {
            pitch,
            audio_start: 10.0 + start,
            audio_end: 10.0 + start + 0.5,
            score_start: start,
            score_end: start + 0.5,
            velocity: 100,
            track: 0,
            confidence,
        };
        let weak = scoreline_core::AlignedTimeline::new(
            vec![
                make_note(60, 0.0, 0.1),
                make_note(64, 0.0, 0.15),
                make_note(67, 0.5, 0.2),
                make_note(72, 1.0, 0.9),
            ],
            20.0,
            44_100,
            Vec::new(),
        );
        assert!(opening_is_unreliable(
            &score,
            &scoreline_alignment::AlignmentResult {
                timeline: weak,
                mean_path_cost: 0.2,
            }
        ));
        let strong = scoreline_core::AlignedTimeline::new(
            vec![
                make_note(60, 0.0, 0.8),
                make_note(64, 0.0, 0.85),
                make_note(67, 0.5, 0.9),
                make_note(72, 1.0, 0.95),
            ],
            20.0,
            44_100,
            Vec::new(),
        );
        assert!(!opening_is_unreliable(
            &score,
            &scoreline_alignment::AlignmentResult {
                timeline: strong,
                mean_path_cost: 0.2,
            }
        ));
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
    fn recovered_tie_start_folds_onto_the_stops_attack_after_alignment() {
        // The OMR dropped the printed tie-start chord (recovered as a
        // fresh note at 60.376) but kept its stop note at 61.0. DTW
        // placed the recovered onset at 208.12 s, ahead of the single
        // 208.63 s attack. Folding after alignment must move the
        // onset light to 208.63 s, keep the stop's held end, and drop
        // the continuation note/head without disturbing later notes.
        use scoreline_core::{AlignedNoteEvent, AlignedTimeline, SheetNoteMeta};
        use scoreline_sheet::{NoteSpot, NoteSpotOrigin, SheetStrip};

        let note = |pitch, start, end| NoteEvent {
            pitch,
            start_time: start,
            end_time: end,
            velocity: 100,
            track: 0,
            instrument: None,
        };
        let meta = |orphan_tie_stop| SheetNoteMeta {
            page: 0,
            measure: 0,
            staff: 1,
            step: 0,
            alter: 0,
            octave: 5,
            bottom_line_diatonic: 30,
            position_q: 0.0,
            measure_len_q: 4.0,
            orphan_tie_stop,
        };
        let spot = |x| NoteSpot {
            x,
            y: 40.0,
            half_w: 6.0,
            half_h: 4.0,
            pixels: vec![(0, 0)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let aligned =
            |pitch, score_start, score_end, audio_start, audio_end, confidence| AlignedNoteEvent {
                pitch,
                audio_start,
                audio_end,
                score_start,
                score_end,
                velocity: 100,
                track: 0,
                confidence,
            };
        let mut score = TranscribedScore {
            notes: vec![
                note(72, 60.376, 61.0),
                note(72, 61.0, 63.25),
                note(60, 63.25, 63.8),
            ],
            sheet: vec![meta(false), meta(true), meta(false)],
            pages: Vec::new(),
            measures: Vec::new(),
            staves_per_system: 1,
        };
        let mut strip = SheetStrip {
            rgba: Vec::new(),
            width: 320,
            height: 60,
            measures: Vec::new(),
            measure_runs: Vec::new(),
            notes: vec![Some(spot(100.0)), Some(spot(200.0)), Some(spot(300.0))],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 2,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 0,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: Vec::new(),
            staff_rows: Vec::new(),
            note_space: vec![Some(10.0), Some(10.0), Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let mut aligned = scoreline_alignment::AlignmentResult {
            timeline: AlignedTimeline::new(
                vec![
                    aligned(72, 60.376, 61.0, 208.124, 208.631, 0.22),
                    aligned(72, 61.0, 63.25, 208.631, 210.999, 0.96),
                    aligned(60, 63.25, 63.8, 210.999, 214.0, 0.9),
                ],
                523.0,
                44_100,
                Vec::new(),
            ),
            mean_path_cost: 0.2,
        };
        fold_orphan_tie_recoveries(&mut score, &mut strip, &mut aligned);

        assert_eq!(score.notes.len(), 2, "continuation note folded away");
        assert_eq!(score.sheet.len(), 2);
        assert_eq!(strip.notes.len(), 2, "spots stay 1:1 with score notes");
        assert_eq!(strip.note_space.len(), 2);
        assert_eq!(score.notes[0].end_time, 63.25, "held tie end kept");
        assert_eq!(strip.notes[0].as_ref().expect("onset spot").x, 100.0);
        assert_eq!(aligned.timeline.notes.len(), 2);
        let onset = &aligned.timeline.notes[0];
        assert_eq!(onset.audio_start, 208.631, "moved onto the recorded attack");
        assert_eq!(onset.audio_end, 210.999, "keeps the stop's held window");
        assert_eq!(onset.score_end, 63.25);
        assert_eq!(aligned.timeline.notes[1].audio_start, 210.999);
    }

    #[test]
    fn recovered_tie_start_keeps_its_own_attack_when_the_recording_strikes_it() {
        // A tie that begins on the last eighth of a measure and holds
        // across the barline: the recording has a real attack at the
        // onset (208.124 s) and another part sounding at the downbeat
        // (208.631 s), while the held pitch continues through the stop.
        // Folding must keep the onset's own strike, extend its light to
        // the stop's held end, and drop the continuation note/head.
        use scoreline_core::{AlignedNoteEvent, AlignedTimeline, SheetNoteMeta};
        use scoreline_sheet::{NoteSpot, NoteSpotOrigin, SheetStrip};

        let note = |pitch, start, end| NoteEvent {
            pitch,
            start_time: start,
            end_time: end,
            velocity: 100,
            track: 0,
            instrument: None,
        };
        let meta = |orphan_tie_stop| SheetNoteMeta {
            page: 0,
            measure: 0,
            staff: 1,
            step: 0,
            alter: 0,
            octave: 5,
            bottom_line_diatonic: 30,
            position_q: 0.0,
            measure_len_q: 4.0,
            orphan_tie_stop,
        };
        let spot = |x| NoteSpot {
            x,
            y: 40.0,
            half_w: 6.0,
            half_h: 4.0,
            pixels: vec![(0, 0)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let aligned =
            |pitch, score_start, score_end, audio_start, audio_end, confidence| AlignedNoteEvent {
                pitch,
                audio_start,
                audio_end,
                score_start,
                score_end,
                velocity: 100,
                track: 0,
                confidence,
            };
        let mut score = TranscribedScore {
            notes: vec![
                note(72, 60.376, 61.0),
                note(72, 61.0, 63.25),
            ],
            sheet: vec![meta(false), meta(true)],
            pages: Vec::new(),
            measures: Vec::new(),
            staves_per_system: 1,
        };
        let mut strip = SheetStrip {
            rgba: Vec::new(),
            width: 320,
            height: 60,
            measures: Vec::new(),
            measure_runs: Vec::new(),
            notes: vec![Some(spot(100.0)), Some(spot(200.0))],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 1,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 0,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: Vec::new(),
            staff_rows: Vec::new(),
            note_space: vec![Some(10.0), Some(10.0)],
            sliced_bands: Vec::new(),
            band_headers: Vec::new(),
        };
        let mut timeline = AlignedTimeline::new(
            vec![
                aligned(72, 60.376, 61.0, 208.124, 208.631, 0.8),
                aligned(72, 61.0, 63.25, 208.631, 210.999, 0.5),
            ],
            523.0,
            44_100,
            Vec::new(),
        );
        timeline.audio_attack_times = vec![208.124, 208.631, 210.999];
        let mut aligned = scoreline_alignment::AlignmentResult {
            timeline,
            mean_path_cost: 0.2,
        };
        fold_orphan_tie_recoveries(&mut score, &mut strip, &mut aligned);

        assert_eq!(score.notes.len(), 1, "continuation note folded away");
        assert_eq!(strip.notes.len(), 1, "spots stay 1:1 with score notes");
        assert_eq!(score.notes[0].end_time, 63.25, "held tie end kept");
        assert_eq!(strip.notes[0].as_ref().expect("onset spot").x, 100.0);
        let onset = &aligned.timeline.notes[0];
        assert_eq!(onset.audio_start, 208.124, "keeps the real onset attack");
        assert_eq!(onset.audio_end, 210.999, "holds through the stop's end");
        assert_eq!(onset.score_end, 63.25);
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
