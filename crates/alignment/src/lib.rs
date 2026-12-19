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

pub use dtw::{
    align, align_with_movements, audio_attacks, audio_attacks_with_onsets, chroma_flux, AlignmentError, AlignmentOptions,
    AlignmentResult,
};
pub use score_chroma::{box_smooth, note_chroma_pattern, synthesized_score_chroma};
