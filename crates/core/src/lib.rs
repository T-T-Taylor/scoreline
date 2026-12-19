//! Foundational types shared by every Scoreline crate.
//!
//! This crate is deliberately dependency-light (only `serde`): it is the
//! common vocabulary that the input pipeline, alignment core, render engine
//! and video I/O all speak.

pub mod config;
pub mod effect;
pub mod types;

pub use config::{
    Color, CropKeyframe, DEFAULT_TIMEOUT_SEC, DEFAULT_TIMEOUT_TEXT_SCALE, DEFAULT_TIMEOUT_TEXT_X,
    DEFAULT_TIMEOUT_TEXT_Y, FallingStyle, HighlightEffect, Rect, RenderConfig, SplitLayout,
    StyleType, Theme, TIMEOUT_TEXT_SCALE_MAX, TIMEOUT_TEXT_SCALE_MIN, TimeoutTextStyle,
    VariantSet, crop_at,
};
pub use effect::{
    effect_seed, fire_color, fire_palette, flicker, highlight_tint, hsv_color, rainbow_color,
    rainbow_palette, sparkle_color, sparkle_palette, FIRE_AMBER, FIRE_EMBER, FIRE_FLAME,
    FIRE_GOLD, SPARKLE_WARM,
};
pub use types::{
    AlignedNoteEvent, AlignedTimeline, MeasureSpan, NoteEvent, SheetNoteMeta, pitch_name,
};
