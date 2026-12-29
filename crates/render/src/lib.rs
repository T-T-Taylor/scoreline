//! wgpu render engine: `AlignedTimeline` → animated note visualization.
//!
//! Division of labor:
//!
//! * [`layout`] is **pure CPU math** — one function per [`StyleType`] that
//!   turns a timeline snapshot at time `now` into pixel-space note quads.
//!   That is where every style lives, and it is exhaustively unit-testable
//!   without a GPU.
//! * [`renderer`] is a dumb **instanced-quad painter** on wgpu — it never
//!   interprets music data, only positions/colors from the layout.
//!
//! Conventions (Falling style, handoff §4.6):
//! * The strike line sits at "now". A note's *bottom* edge (its leading
//!   edge, since notes fall downward) crosses the line exactly at
//!   `audio_start`. Everything above the line is future, everything below
//!   it is past.
//! * The sounding segment is drawn in `Theme::active_color` so players
//!   see which chord is current.
//! * Pitch range maps linearly across the region (piano range by default).
//!
//! Headless usage ([`renderer::Renderer`]) renders into an offscreen RGBA
//! texture and optionally reads pixels back — no window required, which is
//! both the test harness and the seed of the export path (Step 10 keeps
//! this and pipes frames to ffmpeg).

pub mod layout;
pub mod renderer;

pub use layout::{NoteQuad, QuadKind, QuadLook, QuadShape, StyleContext, falling_quads};
pub use renderer::{Frame, RenderError, Renderer};
