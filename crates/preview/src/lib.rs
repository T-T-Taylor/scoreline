//! Scoreline's real-time preview: the aligned falling-notes overlay
//! played live over the artist's recording — video frames from the
//! decode, audio from the speaker, one shared clock.
//!
//! # Architecture
//!
//! * [`clock`] — the pure, unit-tested sync core: a sample-accurate
//!   playback clock (device samples consumed → media time), a linear
//!   resampler for device/media rate mismatches, and the lock-free ring
//!   buffer the audio callback drains.
//! * [`audio`] — the cpal output thread (runtime-optional: without an
//!   audio device the preview runs silent on the wall clock).
//! * [`player`] — the frame loop: decode → lay out → paint → present,
//!   paced by the clock.
//! * [`window`] — the winit window the frames present into, with the
//!   egui look panel drawn over the video.
//! * [`controls`] — the look settings shared between the panel and the
//!   player loop.
//! * [`playback`] — the pause switch shared by the panel, player and
//!   audio callback.
//! * [`feedback`] — freeze-and-file issue reports / feature requests,
//!   written locally and optionally posted to the hosted API.
//!
//! Hardware absence degrades, never crashes: no adapter →
//! [`PreviewError::NoAdapter`], no audio device → silent playback,
//! no display → the window can't open. Tests skip cleanly the same way
//! the GPU and fixture tests elsewhere in the workspace do.

pub mod audio;
pub mod clock;
pub mod controls;
pub mod feedback;
pub mod playback;
pub mod player;
pub mod window;

use std::fmt;

/// Everything the preview can fail with.
#[derive(Debug)]
pub enum PreviewError {
    /// No GPU adapter (headless machine) — offscreen paths skip on this,
    /// and a live window can't exist without one.
    NoAdapter,
    /// No usable audio output device; silent preview still works.
    NoAudio(String),
    /// The recording's audio track couldn't be decoded — the preview
    /// needs something to play; this is a hard stop, not silent mode.
    AudioDecode(String),
    /// The render engine failed beyond "no adapter".
    Render(String),
    /// The source video couldn't be decoded or its frames composited.
    Video(String),
    /// A frame wasn't composed correctly for the presenter.
    Compose(String),
    /// The presenter (e.g. the window) failed to show a frame.
    Present(String),
}

impl fmt::Display for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PreviewError::NoAdapter => write!(f, "no GPU adapter available"),
            PreviewError::NoAudio(reason) => {
                write!(f, "no audio output — preview runs silently: {reason}")
            }
            PreviewError::AudioDecode(reason) => {
                write!(f, "can't decode the recording's audio: {reason}")
            }
            PreviewError::Render(reason) => write!(f, "render error: {reason}"),
            PreviewError::Video(reason) => write!(f, "video error: {reason}"),
            PreviewError::Compose(reason) => write!(f, "compose error: {reason}"),
            PreviewError::Present(reason) => write!(f, "present error: {reason}"),
        }
    }
}

impl std::error::Error for PreviewError {}
