//! The sheet-scroll view — the product's original vision.
//!
//! The score's *actual printed notation*, re-flowed: staff systems
//! detected on the page images, stacked into one long horizontal strip,
//! and scrolled right-to-left under a fixed playhead as the recording
//! plays, with sounding notes recolored so a viewer can read along.
//!
//! The pipeline:
//!
//! 1. [`detect`] finds staff systems, staff lines, and barlines on each
//!    page image (pure pixel work — eyeball-verified via the
//!    `audit_probe` and `crop_probe` examples).
//! 2. [`strip`] re-flows the systems into one uniform-height strip and
//!    computes the pixel geometry of every measure and note on it.
//! 3. [`scroll`] maps recording time → strip x through the alignment's
//!    warp path, so scrolling tracks the artist's rubato, not a
//!    constant speed.
//! 4. [`layer`] draws a frame: the scrolled band, the recolor highlight
//!    on sounding notes, and the playhead line.
//!
//! Everything downstream (compositing export, real-time preview) calls
//! the same [`SheetLayer::draw`] — pure CPU, no GPU in this path.

pub mod detect;
pub mod duration;
pub mod ink;
pub mod layer;
pub mod qa;
pub mod scroll;
pub mod strip;

pub use duration::{
    notes_with_printed_durations, notes_with_printed_durations_and_recovery,
    notes_with_printed_durations_with,
};
pub use ink::{Head, HeadKind, InkObject};
pub use layer::{DEFAULT_BAND, Highlight, SheetLayer, PLAYHEAD_FRACTION};
pub use scroll::{ScrollKnot, ScrollMap};
pub use strip::{
    BandHeader, MeasureBox, NoteSpot, NoteSpotOrigin, RejectedCore, SheetError, SheetStrip,
    StripOptions,
};
