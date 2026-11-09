//! Scoreline's core algorithm: aligns score notes to an artist's actual
//! recording with DTW.
//!
//! # How it works (handoff §4.5)
//!
//! 1. [`score_chroma::synthesized_score_chroma`] renders the score's notes as
//!    pitch-class occupancy on the *audio feature frame grid* (same
//!    `hop_time`), so score and audio frames advance at the same wall-clock
//!    rate.
//! 2. [`dtw::align`] runs a Sakoe-Chiba-band-limited DTW over the two chroma
//!    streams with cosine distance. The band follows the *identity-scaled
//!    diagonal* (`|j − i·m/n| ≤ w`), so a performance that is globally faster
//!    or slower than the score stays in-band — a plain `|i − j| ≤ w` band
//!    would fail for any tempo ratio ≠ 1.
//! 3. The warp path remaps each note's score time into audio time
//!    (`AlignedTimeline`), with per-note confidences from the per-frame cost
//!    and an overall confidence from the path's mean cost.
//!
//! The engine never panics: degenerate inputs (e.g. a band too small for the
//! two lengths) fall back to an identity mapping marked with worst-case
//! confidence rather than erroring out.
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

pub use dtw::{align, audio_attacks, chroma_flux, AlignmentError, AlignmentOptions, AlignmentResult};
pub use score_chroma::{box_smooth, note_chroma_pattern, synthesized_score_chroma};
