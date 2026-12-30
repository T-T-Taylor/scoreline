//! Scoreline's core algorithm: aligns score notes to an artist's actual
//! recording with DTW.
//!
//! # How it works
//!
//! 1. [`score_chroma::synthesized_score_chroma`] renders the score's notes as
//!    pitch-class occupancy on the *audio feature frame grid* (same
//!    `hop_time`), so score and audio frames advance at the same wall-clock
//!    rate.
//! 2. A global coarse DP over block-level chroma and recording attacks finds
//!    the performance's overall position without an identity-diagonal band
//!    (medley tempos drift far from the printed clock).
//! 3. A guided full-resolution DTW with cosine distance refines inside a
//!    corridor around that coarse warp, with slope-constrained steps and a
//!    hold step for sustains/pauses. When movement starts are supplied,
//!    [`dtw::align_with_movements`] partitions score movements and recording
//!    slices at inter-movement pauses, so a song's notes cannot map onto the
//!    previous song's final chord or pause.
//! 4. The warp path remaps each note's score time into audio time
//!    (`AlignedTimeline`). Onset-timing refinement then pins note starts to
//!    the recording's attacks (and holds unmatched groups out of unprinted
//!    material), collapses/heals pathological windows, and reports per-note
//!    confidence plus overall confidence from the path's mean cost.
//!
//! The engine never panics: degenerate inputs fall back to an identity
//! mapping marked with worst-case confidence rather than erroring out.
//!
//! # Example
//!
//! ```no_run
//! use scoreline_alignment::{align, AlignmentOptions};
//! use scoreline_core::NoteEvent;
//!
//! // Your score source (scoreline-midi-input / scoreline-pdf-input) hands
//! // over notes in score time:
//! let notes = vec![
//!     NoteEvent {
//!         pitch: 60,
//!         start_time: 0.0,
//!         end_time: 0.5,
//!         velocity: 100,
//!         track: 0,
//!         instrument: None,
//!     },
//! ];
//!
//! // The artist's actual recording:
//! let chroma = scoreline_audio_features::extract_chroma_file("recording.wav")?;
//!
//! let result = align(&notes, &chroma, AlignmentOptions::default())?;
//! println!("overall confidence: {:.2}", result.overall_confidence());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub mod dtw;
pub mod score_chroma;

/// Minimum overall confidence for an alignment to be trusted by the
/// preview/export pipelines. Below this the score and recording almost
/// certainly do not match (wrong piece, unreadable transcription, or a
/// recording with no matching music), so the pipeline reports a clear
/// error instead of rendering nonsensical highlights. The engine itself
/// still returns low-confidence results so callers and tests can inspect
/// them.
pub const MIN_RELIABLE_CONFIDENCE: f64 = 0.40;

/// Median per-note confidence floor. Per-note confidence asks whether
/// this note's own pitch class actually sounds around its mapped time;
/// a genuine match gives most notes a strong reading, while a wrong
/// piece or compressed excerpt leaves the median low even when the DTW
/// path cost looks acceptable.
pub const MIN_RELIABLE_MEDIAN_NOTE_CONFIDENCE: f64 = 0.50;

/// Minimum share of distinct printed onsets whose aligned start must
/// land within 60 ms of a detected recording attack. A correct
/// alignment pins almost every onset to the performance's strikes
/// (~0.98 on matched piano recordings); wrong-piece or excerpt-only
/// alignments are near a coin flip (~0.5).
pub const MIN_RELIABLE_ONSET_ALIGNMENT: f64 = 0.70;

/// Minimum share of aligned notes whose pitch class must be among the
/// recording's three strongest chroma bins at the note's midpoint.
/// Matched recordings sit near 0.86; same-key wrong music still lands
/// around 0.6 because the pitch-class vocabulary overlaps.
pub const MIN_RELIABLE_PITCH_TOP3: f64 = 0.70;

/// Lowest plausible audio-span / score-span ratio for a trusted
/// alignment (the performance plays the score at least this fast).
/// A match far outside this band is the tempo-corrupted shape of a
/// wrong recording window or wrong-piece match, even when its note
/// metrics happen to pass on tonal music.
pub const MIN_RELIABLE_TEMPO_RATIO: f64 = 0.25;

/// Highest plausible audio-span / score-span ratio for a trusted
/// alignment (the performance plays the score at most this slowly).
/// Matched piano recordings sit around 1–2×; a 5× stretch means the
/// path is spreading the score across unrelated music instead of the
/// actual performance.
pub const MAX_RELIABLE_TEMPO_RATIO: f64 = 4.0;

pub use dtw::{
    align, align_with_movements, align_with_movements_in_window,
    align_with_movements_recovering_omissions, audio_attacks, audio_attacks_with_onsets,
    chroma_flux, find_recording_window, find_score_excerpt, AlignmentError, AlignmentOptions,
    AlignmentQuality, AlignmentResult, RecordingWindow, ScoreExcerpt,
};
pub use score_chroma::{box_smooth, note_chroma_pattern, synthesized_score_chroma};
