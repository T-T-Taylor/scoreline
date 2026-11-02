//! Compositing: the falling-notes visualization over the artist's video.
//!
//! The crate owns two things and stays out of everything else's business:
//!
//! * [`blend`] — the pixel math of putting an (opaque, straight-alpha)
//!   video frame *under* the renderer's (premultiplied) overlay.
//! * [`compose`] — the pipeline glue: probe → decode → lay out → GPU paint
//!   → blend → encode, with the original audio passed through untouched.
//!
//! `scoreline-video-io` and `scoreline-render` stay dumb: decoding/encoding
//! knows nothing about notes; the renderer knows nothing about video. All
//! timestamps crossing this crate are **seconds (f64)**, as everywhere in
//! Scoreline.

pub mod blend;
pub mod compose;

pub use blend::overlay_onto;
pub use compose::{ComposeParams, ComposeStats, compose_video};

use scoreline_render::RenderError;
use scoreline_video_io::VideoError;

/// Errors surfaced by compositing: video I/O, GPU rendering, and this
/// crate's own blend/window contract violations.
#[derive(Debug, thiserror::Error)]
pub enum CompositingError {
    #[error("video i/o: {0}")]
    Video(#[from] VideoError),

    #[error("rendering the overlay: {0}")]
    Render(#[from] RenderError),

    #[error("overlay buffer is {overlay} bytes but the base frame is {base}")]
    LengthMismatch {
        base: usize,
        overlay: usize,
    },

    #[error("invalid composition window {start}…{end} s: need 0 ≤ start ≤ end")]
    InvalidWindow { start: f64, end: f64 },
}
