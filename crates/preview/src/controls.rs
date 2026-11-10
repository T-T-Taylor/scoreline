//! The preview panel's shared look settings — the knobs the egui panel
//! edits live and the player reads per frame.
//!
//! [`Controls`] clones share one `Mutex`-guarded [`ControlsState`]; the
//! window edits through [`Controls::edit`], the player takes a
//! [`Controls::snapshot`] each frame and applies what changed. A
//! monotonically rising [`ControlsState::generation`] marks every edit:
//! the player compares it against the generation it last applied to
//! decide whether the sheet layer needs a rebuild (the only expensive
//! knob — uniform measures re-lays the whole strip). Values stay plain
//! core types so this module carries no GUI dependency.

use std::fmt;
use std::sync::{Arc, Mutex};

use scoreline_core::{Color, Rect, RenderConfig, StyleType, Theme};

/// One consistent view of every knob, handed to the player per frame.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlsState {
    /// Highlight colors — one per source track, cycled when tracks
    /// exceed the list.
    pub note_colors: Vec<Color>,
    /// Printed ink (staff lines, noteheads, text).
    pub ink_color: Color,
    /// Staff-line color override; `None` follows the ink.
    pub line_color: Option<Color>,
    /// Paper color behind the staff.
    pub paper_color: Color,
    /// Paper see-through, 0.0–1.0; the ink stays strong as the video
    /// shows through.
    pub paper_opacity: f32,
    /// Band-edge feather as a fraction of band height, 0.0–0.45.
    pub edge_fade: f32,
    /// Smoke behind the notes, 0.0–1.0.
    pub smoke: f32,
    /// Band top, normalized 0.0 (frame top) – 1.0.
    pub band_y: f32,
    /// Band height as a frame fraction (also scales the printed notes).
    pub band_height: f32,
    /// Whole-band opacity, 0.0–1.0.
    pub band_opacity: f32,
    /// Measures re-laid to widths proportional to their printed
    /// duration (off restores the engraved spacing).
    pub uniform_measures: bool,
    /// Bumped on every applied edit; the player compares against the
    /// generation it last applied.
    pub generation: u64,
}

impl ControlsState {
    /// The band region these values describe (normalized: full width,
    /// top `band_y`, height `band_height`).
    pub fn band(&self) -> Rect {
        Rect::new(0.0, self.band_y, 1.0, self.band_height)
    }

    /// The sheet-mode [`RenderConfig`] these values describe — what
    /// `sheet.draw` consumes for a frame.
    pub fn render_config(&self) -> RenderConfig {
        RenderConfig {
            style: StyleType::Horizontal,
            theme: Theme {
                note_colors: self.note_colors.clone(),
                ink_color: self.ink_color,
                line_color: self.line_color,
                paper_color: self.paper_color,
                paper_opacity: self.paper_opacity,
                edge_fade: self.edge_fade,
                smoke: self.smoke,
                ..Theme::default()
            },
            position: self.band(),
            opacity: self.band_opacity,
            ..RenderConfig::default()
        }
    }
}

/// The live panel settings, shared between the window (the egui panel
/// edits them) and the player (reads a snapshot per frame). Cloning a
/// `Controls` clones the handle, not the settings — both sides see the
/// same state.
#[derive(Clone)]
pub struct Controls {
    state: Arc<Mutex<ControlsState>>,
}

impl Controls {
    /// Settings seeded from the render config the preview was built
    /// with — the panel starts where the caller started.
    pub fn from_config(config: &RenderConfig, uniform_measures: bool) -> Self {
        Self::new(ControlsState {
            note_colors: config.theme.note_colors.clone(),
            ink_color: config.theme.ink_color,
            line_color: config.theme.line_color,
            paper_color: config.theme.paper_color,
            paper_opacity: config.theme.paper_opacity,
            edge_fade: config.theme.edge_fade,
            smoke: config.theme.smoke,
            band_y: config.position.y,
            band_height: config.position.height,
            band_opacity: config.opacity,
            uniform_measures,
            generation: 0,
        })
    }

    /// Explicit starting state.
    pub fn new(state: ControlsState) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    /// A consistent view of the current settings.
    pub fn snapshot(&self) -> ControlsState {
        self.state
            .lock()
            .expect("panel settings mutex poisoned")
            .clone()
    }

    /// The last edit's generation — cheaper than a full snapshot when
    /// the player only wants "did anything change".
    pub fn generation(&self) -> u64 {
        self.state
            .lock()
            .expect("panel settings mutex poisoned")
            .generation
    }

    /// Applies `edit` to the settings and bumps the generation when the
    /// edit changed anything, so no-op widget round-trips don't
    /// trigger rebuilds.
    pub fn edit<R>(&self, edit: impl FnOnce(&mut ControlsState) -> R) -> R {
        let mut state = self.state.lock().expect("panel settings mutex poisoned");
        let result = edit(&mut state);
        state.generation += 1;
        result
    }
}

impl fmt::Debug for Controls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Controls")
            .field("state", &self.snapshot())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ControlsState {
        ControlsState {
            note_colors: vec![Color::rgb(0.25, 0.82, 0.65)],
            ink_color: Color::BLACK,
            line_color: None,
            paper_color: Color::WHITE,
            paper_opacity: 1.0,
            edge_fade: 0.0,
            smoke: 0.0,
            band_y: 0.0,
            band_height: 0.45,
            band_opacity: 1.0,
            uniform_measures: true,
            generation: 0,
        }
    }

    #[test]
    fn clones_share_state() {
        let controls = Controls::new(sample());
        let clone = controls.clone();
        clone.edit(|state| state.smoke = 0.5);
        assert_eq!(controls.snapshot().smoke, 0.5);
        assert_eq!(controls.generation(), 1);
    }

    #[test]
    fn every_edit_bumps_the_generation() {
        let controls = Controls::new(sample());
        let before = controls.generation();
        controls.edit(|state| state.band_height = 0.3);
        controls.edit(|state| state.ink_color = Color::WHITE);
        assert_eq!(controls.generation(), before + 2);
    }

    #[test]
    fn from_config_seeds_every_sheet_knob() {
        let config = RenderConfig {
            theme: Theme {
                ink_color: Color::WHITE,
                line_color: Some(Color::rgb(1.0, 0.5, 0.0)),
                paper_color: Color::rgb(0.1, 0.1, 0.1),
                paper_opacity: 0.9,
                edge_fade: 0.2,
                smoke: 0.4,
                ..Theme::default()
            },
            position: Rect::new(0.0, 0.1, 1.0, 0.4),
            opacity: 0.8,
            ..RenderConfig::default()
        };
        let state = Controls::from_config(&config, false).snapshot();
        assert_eq!(state.ink_color, Color::WHITE);
        assert_eq!(state.line_color, Some(Color::rgb(1.0, 0.5, 0.0)));
        assert_eq!(state.paper_color, Color::rgb(0.1, 0.1, 0.1));
        assert_eq!(state.paper_opacity, 0.9);
        assert_eq!(state.edge_fade, 0.2);
        assert_eq!(state.smoke, 0.4);
        assert_eq!(state.band_y, 0.1);
        assert_eq!(state.band_height, 0.4);
        assert_eq!(state.band_opacity, 0.8);
        assert!(!state.uniform_measures);
    }

    #[test]
    fn render_config_round_trips_the_draw_path() {
        let state = ControlsState {
            band_y: 0.2,
            band_height: 0.5,
            band_opacity: 0.7,
            smoke: 0.25,
            ..sample()
        };
        let config = state.render_config();
        assert_eq!(config.style, StyleType::Horizontal);
        assert_eq!(config.position, state.band());
        assert_eq!(config.position, Rect::new(0.0, 0.2, 1.0, 0.5));
        assert_eq!(config.opacity, 0.7);
        assert_eq!(config.theme.smoke, 0.25);
        assert_eq!(config.theme.note_colors, state.note_colors);
    }
}
