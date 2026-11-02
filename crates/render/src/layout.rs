//! Style layout math: `AlignedTimeline` → pixel-space note quads.
//!
//! Everything here is **pure CPU math** — no GPU, no wgpu — so styles are
//! exhaustively unit-testable. The renderer draws whatever quads it is
//! handed, without interpreting music data.
//!
//! Coordinate system: image pixels, origin top-left, y grows downward.
//! Colors are straight (non-premultiplied) alpha from core config; the
//! renderer premultiplies at draw time.

use scoreline_core::{AlignedTimeline, Color, Rect, RenderConfig};

/// Lowest pitch mapped across the region (piano range: A0).
pub const MIN_PITCH: u8 = 21;
/// Highest pitch mapped across the region (piano range: C8).
pub const MAX_PITCH: u8 = 108;

/// Fraction of the region height the strike line sits at. Everything above
/// the line is the musical future, below it the past.
const STRIKE_LINE_FRACTION: f32 = 0.85;
/// Seconds of look-ahead that fit between the region top and the strike
/// line, at `speed_multiplier = 1.0`.
const LOOKAHEAD_SECONDS: f32 = 3.4;
/// How strongly a currently-sounding note's body glows toward the active
/// color (0.0 = none).
const ACTIVE_GLOW: f32 = 0.35;

/// What a quad depicts. Only meaningful to layouts (and future style tests);
/// the renderer paints all quads the same way.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuadKind {
    /// Static guide element (e.g. the strike line).
    Guide,
    /// A note's un-played (future) body.
    NoteBody,
    /// The already-struck, currently-sounding segment of a note.
    SoundingTip,
}

/// One drawable rectangle, in output-frame pixels.
///
/// Laid out by a style function; the renderer just paints it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoteQuad {
    /// Left edge, px.
    pub x: f32,
    /// Top edge, px (y grows downward — image space).
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// Straight-alpha color to draw with.
    pub color: Color,
    pub kind: QuadKind,
}

impl NoteQuad {
    /// Fully-opaque helper for tests.
    pub fn opaque(x: f32, y: f32, width: f32, height: f32, color: Color, kind: QuadKind) -> Self {
        Self { x, y, width, height, color, kind }
    }
}

/// One style evaluation's inputs: everything needed to place notes at an
/// instant in time.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleContext<'a> {
    pub timeline: &'a AlignedTimeline,
    pub config: &'a RenderConfig,
    /// Output frame size, px.
    pub canvas: (f32, f32),
    /// Audio time rendered at the strike line ("now"), seconds.
    pub now: f64,
}

impl StyleContext<'_> {
    /// The visualization region, resolved to canvas pixels:
    /// `(x, y, width, height)`.
    pub fn region(&self) -> Rect {
        let (w, h) = self.canvas;
        let r = self.config.position;
        Rect::new(r.x * w, r.y * h, r.width * w, r.height * h)
    }

    /// Pixels one second of audio occupies, scaled by the config's speed
    /// multiplier. Anchored to `LOOKAHEAD_SECONDS` of future fitting above
    /// the strike line at multiplier 1.0.
    pub fn px_per_second(&self) -> f32 {
        let region = self.region();
        region.height * STRIKE_LINE_FRACTION / LOOKAHEAD_SECONDS
            * self.config.speed_multiplier.max(0.0)
    }

    /// The strike line's y coordinate, px.
    pub fn strike_line_y(&self) -> f32 {
        let region = self.region();
        region.y + region.height * STRIKE_LINE_FRACTION
    }
}

/// Falling-style layout: notes descend onto the strike line.
///
/// A note's *bottom* edge (its leading edge, since notes fall downward)
/// crosses the line exactly at `audio_start`; its body extends upward by
/// `duration × px_per_second`. While sounding, the segment between the line
/// and the note's bottom edge is drawn in `Theme::active_color`, and the
/// body above the line glows toward it.
///
/// Notes already scrolled out of the region are omitted; partially visible
/// notes are clipped to the region.
pub fn falling_quads(ctx: &StyleContext) -> Vec<NoteQuad> {
    let region = ctx.region();
    if region.width <= 0.0 || region.height <= 0.0 {
        return Vec::new();
    }
    let pps = ctx.px_per_second();
    let line_y = ctx.strike_line_y();
    let opacity = ctx.config.opacity.clamp(0.0, 1.0);
    let theme = &ctx.config.theme;

    // The strike line first, so notes draw on top of it.
    let mut quads = vec![NoteQuad {
        x: region.x,
        y: line_y - 1.5,
        width: region.width,
        height: 3.0,
        color: theme.grid_color,
        kind: QuadKind::Guide,
    }];
    if ctx.timeline.notes.is_empty() {
        return quads;
    }

    // Pitch → x: linear across the piano range, equal widths.
    let pitch_count = f32::from(MAX_PITCH - MIN_PITCH + 1);
    let pitch_width = region.width / pitch_count;
    let x_at = |pitch: u8| {
        let clamped = pitch.clamp(MIN_PITCH, MAX_PITCH);
        region.x + f32::from(clamped - MIN_PITCH) * pitch_width
    };

    // Timeline notes are sorted by audio_start, so iterations paint
    // later-sounding (closer) notes on top.
    let bottom_limit = region.y + region.height;
    for note in &ctx.timeline.notes {
        // Image-space vertical placement from the strike-line convention:
        // y_bottom corresponds to audio_start, y_top to audio_end.
        let y_bottom = line_y + ((ctx.now - note.audio_start) as f32) * pps;
        let y_top = line_y + ((ctx.now - note.audio_end) as f32) * pps;
        // Fully scrolled past the region, or never yet in view?
        if y_top >= bottom_limit || y_bottom <= region.y {
            continue;
        }

        let base = theme.track_color(note.track);
        let alpha = base.a * opacity;

        if note.audio_end <= ctx.now {
            // Fully played: the whole note sits below the line and keeps
            // falling until it leaves the region bottom.
            let top = y_top.max(region.y);
            let bottom = y_bottom.min(bottom_limit);
            if bottom > top {
                quads.push(NoteQuad {
                    kind: QuadKind::NoteBody,
                    color: Color { a: alpha, ..base },
                    x: x_at(note.pitch),
                    y: top,
                    width: pitch_width,
                    height: bottom - top,
                });
            }
            continue;
        }

        // Future (or sounding) note: body above the line, tip below it.
        let mut painted = base;
        if note.audio_start <= ctx.now {
            painted = painted.lerp(theme.active_color, ACTIVE_GLOW);
        }
        let body_top = y_top.max(region.y);
        let body_bottom = y_bottom.min(line_y);
        if body_bottom > body_top {
            quads.push(NoteQuad {
                kind: QuadKind::NoteBody,
                color: Color { a: alpha, ..painted },
                x: x_at(note.pitch),
                y: body_top,
                width: pitch_width,
                height: body_bottom - body_top,
            });
        }

        // Sounding tip between the line and the note's leading edge.
        if note.audio_start <= ctx.now {
            let tip_top = line_y.max(region.y);
            let tip_bottom = y_bottom.min(bottom_limit);
            if tip_bottom > tip_top {
                quads.push(NoteQuad {
                    kind: QuadKind::SoundingTip,
                    color: Color { a: alpha, ..theme.active_color },
                    x: x_at(note.pitch),
                    y: tip_top,
                    width: pitch_width,
                    height: tip_bottom - tip_top,
                });
            }
        }
    }

    quads
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_core::{AlignedNoteEvent, AlignedTimeline};

    const CANVAS: (f32, f32) = (640.0, 640.0);

    fn aligned_note(pitch: u8, start: f64, end: f64, track: u16) -> AlignedNoteEvent {
        AlignedNoteEvent {
            pitch,
            audio_start: start,
            audio_end: end,
            score_start: start,
            score_end: end,
            velocity: 100,
            track,
            confidence: 1.0,
        }
    }

    fn timeline(notes: Vec<AlignedNoteEvent>) -> AlignedTimeline {
        AlignedTimeline::new(notes, 60.0, 44_100, vec![])
    }

    fn ctx<'a>(timeline: &'a AlignedTimeline, config: &'a RenderConfig, now: f64) -> StyleContext<'a> {
        StyleContext { timeline, config, canvas: CANVAS, now }
    }

    fn region_percentage(x: f32, y: f32, width: f32, height: f32) -> RenderConfig {
        RenderConfig {
            position: Rect::new(x, y, width, height),
            ..RenderConfig::default()
        }
    }

    fn bottom(quad: &NoteQuad) -> f32 {
        quad.y + quad.height
    }

    #[test]
    fn strike_line_and_speed_basics() {
        let timeline = timeline(vec![]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 0.0);
        assert!((context.strike_line_y() - 640.0 * 0.85).abs() < 1e-3);
        assert!((context.px_per_second() - 640.0 * 0.25).abs() < 1e-3);
    }

    #[test]
    fn future_note_sits_above_the_strike_line() {
        let timeline = timeline(vec![aligned_note(60, 1.0, 1.5, 0)]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 0.0);
        let line = context.strike_line_y();
        let pps = context.px_per_second();
        let quads = falling_quads(&context);

        // Only guide + body (nothing sounding yet).
        assert_eq!(quads.len(), 2, "{quads:?}");
        // Bottom edge at strike − look-ahead, top edge duration further up.
        let body = &quads[1];
        assert_eq!(body.kind, QuadKind::NoteBody);
        assert!((bottom(body) - (line - 1.0 * pps)).abs() < 1e-2);
        assert!((body.y - (line - 1.5 * pps)).abs() < 1e-2);
        assert!((body.color.r - 0x41 as f32 / 255.0).abs() < 1e-3, "track 0 = mint");
    }

    #[test]
    fn sounding_note_spawns_active_tip_below_the_line() {
        let timeline = timeline(vec![aligned_note(60, 1.0, 1.5, 0)]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 1.2);
        let line = context.strike_line_y();
        let pps = context.px_per_second();
        let quads = falling_quads(&context);

        let tip = quads.iter().find(|q| q.kind == QuadKind::SoundingTip).expect("tip");
        assert!((tip.y - line).abs() < 1e-2);
        assert!((bottom(tip) - (line + 0.2 * pps)).abs() < 1e-2, "{tip:?}");
        assert!((tip.color.r - 1.0).abs() < 1e-3, "tip uses active (white)");

        let body = quads.iter().find(|q| q.kind == QuadKind::NoteBody).expect("body");
        // Body glows 35% toward active but keeps its track hue.
        assert!(body.color.r > 0x41 as f32 / 255.0, "brightened: {body:?}");
    }

    #[test]
    fn played_note_keeps_falling_until_it_leaves_the_region() {
        let timeline = timeline(vec![aligned_note(60, 10.0, 10.5, 0)]);
        let config = RenderConfig::default();

        // 0.4 s after the strike while still played → shown as tip;
        // check the boundary-right-after case instead (now just past end).
        let context = ctx(&timeline, &config, 10.9);
        let line = context.strike_line_y();
        let pps = context.px_per_second();
        let region = context.region();
        let quads = falling_quads(&context);
        let body = quads
            .iter()
            .find(|q| q.kind == QuadKind::NoteBody)
            .expect("still visible");
        // Top = audio_end position; bottom clipped at the region limit.
        assert!((body.y - (line + 0.4 * pps)).abs() < 1e-2, "{body:?}");
        assert!((bottom(body) - (region.y + region.height)).abs() < 1e-2, "{body:?}");

        // 0.7 s past its end: top has fallen beyond the region → omitted.
        let gone = ctx(&timeline, &config, 11.2);
        let quads = falling_quads(&gone);
        assert!(
            quads.iter().all(|q| q.kind == QuadKind::Guide),
            "note fully out: {quads:?}"
        );
    }

    #[test]
    fn invisible_notes_are_omitted() {
        let timeline = timeline(vec![
            aligned_note(60, 0.0, 0.5, 0),   // fully scrolled out well before now?
            aligned_note(64, 3.0, 3.5, 0),   // 1.6 s ahead — in view
            aligned_note(66, 30.0, 30.5, 0), // far future
        ]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 3.4);
        let quads = falling_quads(&context);
        let bodies: Vec<_> = quads.iter().filter(|q| q.kind == QuadKind::NoteBody).collect();
        assert_eq!(bodies.len(), 1, "only the in-view note should render: {quads:?}");
    }

    #[test]
    fn pitches_map_linearly_across_the_region() {
        let timeline = timeline(vec![
            aligned_note(21, 1.0, 1.5, 0),
            aligned_note(108, 1.0, 1.5, 1),
        ]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 0.0);
        let quads = falling_quads(&context);
        let bodies: Vec<&NoteQuad> = quads
            .iter()
            .filter(|q| q.kind == QuadKind::NoteBody)
            .collect();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(bodies[0].x.abs() < 1e-3, "pitch 21 at region left edge");
        assert!(
            (bodies[1].x + bodies[1].width - 640.0).abs() < 1e-3,
            "pitch 108 flush with region right edge"
        );
    }

    #[test]
    fn notes_stay_inside_a_subregion() {
        let config = region_percentage(0.5, 0.5, 0.5, 0.5);
        let timeline = timeline(vec![aligned_note(60, 0.0, 1.0, 0)]);
        let context = ctx(&timeline, &config, 0.25);
        let region = context.region();
        for quad in falling_quads(&context) {
            assert!(quad.x >= region.x - 0.5, "x {quad:?}");
            assert!(quad.y >= region.y - 0.5, "y {quad:?}");
            assert!(quad.x + quad.width <= region.x + region.width + 0.5, "{quad:?}");
            assert!(quad.y + quad.height <= region.y + region.height + 0.5, "{quad:?}");
        }
    }

    #[test]
    fn opacity_and_speed_multiplier_apply() {
        let timeline = timeline(vec![aligned_note(60, 1.0, 1.5, 0)]);
        let single = falling_quads(&ctx(&timeline, &RenderConfig::default(), 0.0));
        let single_body = single.iter().find(|q| q.kind == QuadKind::NoteBody).unwrap();

        let halved_config = RenderConfig {
            opacity: 0.5,
            ..RenderConfig::default()
        };
        let halved = falling_quads(&ctx(&timeline, &halved_config, 0.0));
        let halved_body = halved.iter().find(|q| q.kind == QuadKind::NoteBody).unwrap();
        assert!((halved_body.color.a - 0.5).abs() < 1e-3, "alpha halved: {halved_body:?}");

        let doubled_config = RenderConfig {
            opacity: 0.5,
            speed_multiplier: 2.0,
            ..RenderConfig::default()
        };
        let fast = falling_quads(&ctx(&timeline, &doubled_config, 0.0));
        let fast_body = fast.iter().find(|q| q.kind == QuadKind::NoteBody).unwrap();
        assert!((fast_body.height - 2.0 * single_body.height).abs() < 1e-2);

        // Zero speed freezes notes at the line; 0-height quads disappear.
        let frozen_config = RenderConfig {
            speed_multiplier: 0.0,
            ..RenderConfig::default()
        };
        let frozen = falling_quads(&ctx(&timeline, &frozen_config, 0.0));
        let count = frozen.iter().filter(|q| q.kind == QuadKind::NoteBody).count();
        assert_eq!(count, 0, "notes at the line should collapse to nothing");
    }

    #[test]
    fn empty_notes_and_degenerate_regions_are_harmless() {
        let empty = timeline(vec![]);
        let default_config = RenderConfig::default();
        let context = ctx(&empty, &default_config, 0.0);
        assert_eq!(falling_quads(&context).len(), 1, "just the strike line");

        let config = region_percentage(0.0, 0.0, 0.0, 0.5);
        let notes = timeline(vec![aligned_note(60, 0.0, 0.5, 0)]);
        let context = ctx(&notes, &config, 0.0);
        assert!(falling_quads(&context).is_empty());
    }
}
