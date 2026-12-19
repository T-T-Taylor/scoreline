//! Foundational types shared by every Scoreline crate.
//!
//! This crate is deliberately dependency-light (only `serde`): it is the
//! common vocabulary that the input pipeline, alignment core, render engine
//! and video I/O all speak.

pub mod config;
pub mod types;

pub use config::{
    Color, DEFAULT_TIMEOUT_SEC, DEFAULT_TIMEOUT_TEXT_SCALE, FallingStyle, Rect, RenderConfig,
    SplitLayout, StyleType, Theme, TIMEOUT_TEXT_SCALE_MAX, TIMEOUT_TEXT_SCALE_MIN,
    TimeoutTextStyle, VariantSet,
};
pub use types::{
    AlignedNoteEvent, AlignedTimeline, MeasureSpan, NoteEvent, SheetNoteMeta, pitch_name,
};
