//! Compositing: the visualization overlay over the artist's video.
//!
//! The crate owns two things and stays out of everything else's business:
//!
//! * [`blend`] — the pixel math of putting an (opaque, straight-alpha)
//!   video frame *under* the renderer's (premultiplied) overlay.
//! * [`compose`] — the pipeline glue: probe → decode → lay out → paint
//!   → blend → encode, with the original audio passed through untouched.
//!   Two paint paths, per render style: the falling-notes overlay
//!   painted by the GPU renderer, and the sheet-scroll band drawn on
//!   the CPU by [`scoreline_sheet::SheetLayer`] — no GPU in that path.
//!
//! `scoreline-video-io` and `scoreline-render` stay dumb: decoding/encoding
//! knows nothing about notes; the renderer knows nothing about video. All
//! timestamps crossing this crate are **seconds (f64)**, as everywhere in
//! Scoreline.

pub mod blend;
pub mod compose;
pub mod timeout;

pub use blend::overlay_onto;
pub use compose::{ComposeParams, ComposeStats, compose_video, music_frame_state};
pub use timeout::{
    TIMEOUT_FADE_SECONDS, TimeoutOverlay, TimeoutPhase, fade_premultiplied, fade_toward,
    timeout_phase,
};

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

    #[error("invalid output size {width}×{height}: dimensions must be 2–8192 px")]
    InvalidOutputSize { width: u32, height: u32 },

    #[error("invalid crop region x={x} y={y} w={width} h={height}: must be finite and inside 0–1")]
    InvalidCrop { x: f32, y: f32, width: f32, height: f32 },

    #[error(
        "invalid crop keyframe #{index} at t={time}s (x={x} y={y} w={width} h={height}): time must be finite and ≥ 0 and the region finite, inside 0–1, with positive size"
    )]
    InvalidCropKeyframe {
        index: usize,
        time: f64,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    },

    #[error(
        "style `horizontal` needs a sheet layer — build one from the transcribed score and alignment (SheetLayer::build) and pass it in ComposeParams::sheet"
    )]
    SheetLayerMissing,

    #[error("background layer: {0}")]
    Background(String),
}
