//! FFmpeg decode/encode plumbing for Scoreline.
//!
//! Three responsibilities (handoff §4.8):
//!
//! * **probe** — container/stream metadata: durations, dimensions, frame
//!   rate, codecs.
//! * **decode** — `VideoDecoder` yields [`VideoFrame`]s (tight RGBA8 +
//!   seconds timestamps) from a file's first video stream, with seeking.
//!   Audio decode is *not* here: chroma extraction owns symphonia (Step 3).
//! * **encode** — `VideoEncoder` turns RGBA8 frames into an H.264 (or any
//!   requested codec) video file, and can pass the original audio track
//!   through untouched while muxing — the compositing step (Step 7) needs
//!   exactly that: overlay frames over unchanged performance footage.
//!
//! All timestamps crossing this crate are **seconds (f64)**; the framing
//! matches `crates/render`'s `Frame` contract (premultiplied RGBA8,
//! tight-packed, top row first).

pub mod decode;
pub mod encode;
pub mod probe;

pub use decode::{VideoDecoder, VideoFrame};
pub use encode::{VideoEncoder, VideoEncoderOptions};
pub use probe::{MediaType, MediaInfo, StreamInfo};

/// Errors surfaced by the module. FFmpeg's own errors carry strings.
#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("ffmpeg: {0}")]
    Ffmpeg(String),

    #[error("'{0}' has no video stream")]
    NoVideoStream(String),

    #[error("'{0}' has no audio stream")]
    NoAudioStream(String),

    #[error("frame width/height {width}x{height} do not fit the encoder's {expected_width}x{expected_height}")]
    SizeMismatch {
        width: u32,
        height: u32,
        expected_width: u32,
        expected_height: u32,
    },
}
