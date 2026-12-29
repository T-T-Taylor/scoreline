//! Style layout math: `AlignedTimeline` → pixel-space note quads.
//!
//! Everything here is **pure CPU math** — no GPU, no wgpu — so styles are
//! exhaustively unit-testable. The renderer draws whatever quads it is
//! handed, without interpreting music data.
//!
//! Coordinate system: image pixels, origin top-left, y grows downward.
//! Colors are straight (non-premultiplied) alpha from core config; the
//! renderer premultiplies at draw time.

use scoreline_core::{
    effect_seed, flicker, highlight_tint, rainbow_color, AlignedNoteEvent, AlignedTimeline, Color,
    FallingStyle, HighlightEffect, Rect, RenderConfig, Theme, FIRE_AMBER, FIRE_FLAME, FIRE_GOLD,
    SPARKLE_WARM,
};

/// Lowest pitch mapped across the region (piano range: A0).
pub const MIN_PITCH: u8 = 21;
/// Highest pitch mapped across the region (piano range: C8).
pub const MAX_PITCH: u8 = 108;
/// Number of white keys across the piano range (A0…C8).
pub const WHITE_KEY_COUNT: usize = 52;

/// Fraction of the region height the strike line / keyboard top sits at.
/// Everything above the line is the musical future; below it is the
/// keyboard.
const STRIKE_LINE_FRACTION: f32 = 0.85;
/// Seconds of look-ahead that fit between the region top and the strike
/// line, at `speed_multiplier = 1.0`.
const LOOKAHEAD_SECONDS: f32 = 3.4;
/// How strongly a currently-sounding note's body glows toward the active
/// color (0.0 = none).
const ACTIVE_GLOW: f32 = 0.35;

/// Black-key proportions relative to a white key.
const BLACK_KEY_WIDTH_FRACTION: f32 = 0.60;
const BLACK_KEY_HEIGHT_FRACTION: f32 = 0.62;

/// What a quad depicts. Only meaningful to layouts (and future style tests);
/// the renderer paints all quads the same way, honoring their [`QuadLook`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum QuadKind {
    /// Static guide element (e.g. the strike line).
    Guide,
    /// Opaque backing behind the keyboard.
    KeyboardBack,
    /// One white piano key (unlit).
    KeyboardWhite,
    /// One black piano key (unlit), drawn over the white keys.
    KeyboardBlack,
    /// A pressed key's highlight, drawn over the keybed.
    KeyLit,
    /// Soft halo behind a note bar (neon and Rousseau variants).
    NoteGlow,
    /// A note's un-played (future) or sounding body.
    NoteBody,
    /// Faint octave lane guide in the falling area.
    LaneGuide,
    /// A tiny drifting spark (Rousseau variant).
    Spark,
}

/// How a quad's pixels are shaped inside its bounding box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuadShape {
    /// Hard-edged rectangle — the original quad contract.
    Rect,
    /// Rounded rectangle with an optional soft edge and vertical shade.
    Rounded,
    /// Soft elliptical glow: full color at the center, fading to the box's
    /// edges as `(1 - r)^2`. Premultiplied in the shader.
    Glow,
}

/// Shape, edge softness and shading for one quad.
///
/// Geometry stays in [`NoteQuad`]; this only affects how the renderer paints
/// the box. `corner` and `feather` are fractions of the box's shorter side
/// (so layouts stay resolution-independent). `gradient` shades a rounded
/// quad vertically: positive darkens the top toward `1.0` at the bottom,
/// negative keeps the top at `1.0` and darkens the bottom. `0.0` is flat.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadLook {
    pub shape: QuadShape,
    pub corner: f32,
    pub feather: f32,
    pub gradient: f32,
}

impl QuadLook {
    /// Hard, flat rectangle.
    pub const RECT: Self = Self {
        shape: QuadShape::Rect,
        corner: 0.0,
        feather: 0.0,
        gradient: 0.0,
    };

    /// Rounded rectangle with a soft edge and vertical shading.
    pub const fn rounded(corner: f32, feather: f32, gradient: f32) -> Self {
        Self { shape: QuadShape::Rounded, corner, feather, gradient }
    }

    /// Soft elliptical glow filling the whole box.
    pub const fn glow() -> Self {
        Self { shape: QuadShape::Glow, corner: 0.0, feather: 1.0, gradient: 0.0 }
    }
}

impl Default for QuadLook {
    fn default() -> Self {
        Self::RECT
    }
}

/// One drawable rectangle, in output-frame pixels.
///
/// Laid out by a style function; the renderer paints it with its [`QuadLook`].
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
    /// Optional rounded/glow shape and shading.
    pub look: QuadLook,
}

impl NoteQuad {
    /// Fully-opaque helper for tests.
    pub fn opaque(x: f32, y: f32, width: f32, height: f32, color: Color, kind: QuadKind) -> Self {
        Self { x, y, width, height, color, kind, look: QuadLook::RECT }
    }

    /// Empty flat quad used as a struct-update base by layout literals.
    pub const fn flat() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            color: Color::TRANSPARENT,
            kind: QuadKind::Guide,
            look: QuadLook::RECT,
        }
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

    /// The strike line's y coordinate, px — also the top edge of the
    /// keyboard.
    pub fn strike_line_y(&self) -> f32 {
        let region = self.region();
        region.y + region.height * STRIKE_LINE_FRACTION
    }
}

/// Whether `pitch` is a white key (C, D, E, F, G, A, B).
pub fn is_white_key(pitch: u8) -> bool {
    matches!(pitch % 12, 0 | 2 | 4 | 5 | 7 | 9 | 11)
}

/// Number of white keys in `MIN_PITCH..pitch`.
///
/// For a white key this is its zero-based white-key index (A0 → 0,
/// C8 → 51). For a black key it equals the index of the white key
/// immediately to its left plus one — the boundary it straddles.
pub fn white_keys_below(pitch: u8) -> usize {
    (MIN_PITCH..pitch.min(MAX_PITCH + 1))
        .filter(|p| is_white_key(*p))
        .count()
}

/// Key width/height and position on the keyboard, in region pixels.
/// Deterministic per-note seed shared with the browser preview.
fn note_effect_seed(note: &AlignedNoteEvent) -> f64 {
    effect_seed(
        note.audio_start,
        f64::from(note.pitch) + f64::from(note.track) * 13.0 + 1.0,
    )
}

/// Color of a sounding note's body under the theme's light-up effect.
/// `Glow` keeps the original blend toward `active_color`; the animated
/// effects replace that color outright.
fn note_effect_color(theme: &Theme, base: Color, note: &AlignedNoteEvent, now: f64) -> Color {
    if theme.highlight_effect == HighlightEffect::Glow {
        base.lerp(theme.active_color, ACTIVE_GLOW)
    } else {
        highlight_tint(
            theme.highlight_effect,
            base,
            theme.active_color,
            now,
            note_effect_seed(note),
            false,
        )
    }
}

/// Halo color behind a sounding note under each effect.
fn note_effect_glow(theme: &Theme, note: &AlignedNoteEvent, now: f64) -> Color {
    let seed = note_effect_seed(note);
    let base = theme.falling_color(note.track);
    match theme.highlight_effect {
        HighlightEffect::Glow => base,
        HighlightEffect::Fire => FIRE_FLAME.lerp(FIRE_GOLD, 0.35 * flicker(now, seed + 1.3)),
        HighlightEffect::Sparkle => {
            base.lerp(theme.active_color, 0.35).lerp(SPARKLE_WARM, 0.5)
        }
        HighlightEffect::Rainbow => rainbow_color(now + 0.12, seed),
    }
}

/// Color of a pressed key under the theme's light-up effect.
fn key_effect_color(theme: &Theme, track: u16, pitch: u8, now: f64) -> Color {
    let base = theme.falling_color(track);
    if theme.highlight_effect == HighlightEffect::Glow {
        return base;
    }
    let seed = effect_seed(f64::from(pitch), f64::from(track) * 13.0 + 5.0);
    highlight_tint(
        theme.highlight_effect,
        base,
        theme.active_color,
        now,
        seed,
        false,
    )
}

/// Fire dressing over a sounding note: hot core layers, side flame
/// tongues licking upward, and embers lifting off the bar.
#[allow(clippy::too_many_arguments)]
fn fire_dressing(
    quads: &mut Vec<NoteQuad>,
    region: Rect,
    x: f32,
    note_w: f32,
    top: f32,
    bottom: f32,
    alpha: f32,
    now: f64,
    seed: f64,
) {
    let h = bottom - top;
    if h <= 0.0 {
        return;
    }
    // Inner flame core, narrower and brighter as the flicker peaks.
    let f = flicker(now, seed + 0.7);
    let core_w = note_w * (0.52 + 0.14 * f);
    let core_x =
        x + (note_w - core_w) * 0.5 + (now * 13.0 + seed).sin() as f32 * note_w * 0.05;
    push_clamped(
        quads,
        NoteQuad {
            x: core_x,
            y: top + h * 0.06,
            width: core_w,
            height: h * 0.82,
            color: Color { a: alpha * 0.60, ..FIRE_FLAME },
            kind: QuadKind::NoteGlow,
            ..NoteQuad::flat()
        },
        region,
    );
    // White-gold heat at the leading (bottom) end.
    let hot_w = note_w * (0.28 + 0.10 * flicker(now, seed + 2.3));
    let hot_h = h * (0.42 + 0.16 * flicker(now, seed + 4.1));
    push_clamped(
        quads,
        NoteQuad {
            x: x + (note_w - hot_w) * 0.5,
            y: bottom - hot_h,
            width: hot_w,
            height: hot_h,
            color: Color { a: alpha * 0.85, ..FIRE_GOLD },
            kind: QuadKind::NoteGlow,
            ..NoteQuad::flat()
        },
        region,
    );

    // Flame tongues licking up both sides, concentrated near the bottom.
    for i in 0..4 {
        let fi = f64::from(i);
        let n = flicker(now + fi * 0.13, seed + fi * 1.37 + 2.0);
        let tongue_h = (h * (0.16 + 0.26 * n)).max(3.0);
        let tongue_w = note_w * (0.20 + 0.12 * n);
        let left = i % 2 == 0;
        let jitter = (now as f32 * 6.3 + i as f32 * 2.1 + seed as f32).sin() * note_w * 0.18;
        let tx = if left {
            x - tongue_w * 0.55 + jitter * 0.4
        } else {
            x + note_w - tongue_w * 0.45 - jitter * 0.4
        };
        let ty = bottom - tongue_h - h * 0.06 * i as f32;
        let color = if left { FIRE_FLAME } else { FIRE_AMBER };
        push_clamped(
            quads,
            NoteQuad {
                x: tx,
                y: ty,
                width: tongue_w,
                height: tongue_h,
                color: Color { a: alpha * (0.50 + 0.30 * n), ..color },
                kind: QuadKind::NoteGlow,
                ..NoteQuad::flat()
            },
            region,
        );
    }

    // Embers lifting off the note.
    let ember = (note_w * 0.14).clamp(1.5, 4.0);
    for i in 0..5 {
        let fi = f64::from(i);
        let rise = (now * (0.75 + 0.11 * fi) + seed * 0.37 + fi * 0.23).rem_euclid(1.0) as f32;
        let ex = x
            + note_w
                * (0.10
                    + 0.80 * ((seed as f32 * 0.61 + i as f32 * 1.91 + rise * 4.0).sin().abs()));
        let ey = bottom - rise * (h + 26.0);
        let size = ember * (1.0 - 0.55 * rise);
        let color = if i % 3 == 0 { FIRE_GOLD } else { FIRE_AMBER };
        push_clamped(
            quads,
            NoteQuad {
                x: ex - size * 0.5,
                y: ey - size * 0.5,
                width: size,
                height: size,
                color: Color { a: alpha * (1.0 - rise) * 0.9, ..color },
                kind: QuadKind::NoteGlow,
                ..NoteQuad::flat()
            },
            region,
        );
    }
}

/// Sparkle dressing over a sounding note: tiny twinkling crosses that
/// drift upward along the bar, appearing and vanishing with the flicker.
#[allow(clippy::too_many_arguments)]
fn sparkle_dressing(
    quads: &mut Vec<NoteQuad>,
    region: Rect,
    x: f32,
    note_w: f32,
    top: f32,
    bottom: f32,
    alpha: f32,
    now: f64,
    seed: f64,
) {
    let h = bottom - top;
    if h <= 0.0 {
        return;
    }
    let size = (note_w * 0.16).clamp(1.5, 4.5);
    for i in 0..5 {
        let fi = f64::from(i);
        let tw = flicker(now + fi * 0.27, seed + fi * 2.17 + 1.0);
        if tw < 0.30 {
            continue;
        }
        let drift =
            (now * (0.35 + 0.07 * fi) + seed * 0.41 + fi * 0.19).rem_euclid(1.0) as f32;
        let sx = x
            + note_w
                * (0.05
                    + 0.90 * ((seed as f32 * 0.53 + i as f32 * 1.73 + drift * 3.1).sin().abs()));
        let sy = bottom - drift * h;
        let s = size * (0.55 + 0.55 * tw);
        let color = Color { a: alpha * tw, ..SPARKLE_WARM };
        push_clamped(
            quads,
            NoteQuad {
                x: sx - s,
                y: sy - s * 0.2,
                width: s * 2.0,
                height: s * 0.4,
                color,
                kind: QuadKind::NoteGlow,
                ..NoteQuad::flat()
            },
            region,
        );
        push_clamped(
            quads,
            NoteQuad {
                x: sx - s * 0.2,
                y: sy - s,
                width: s * 0.4,
                height: s * 2.0,
                color,
                kind: QuadKind::NoteGlow,
                ..NoteQuad::flat()
            },
            region,
        );
    }
}

/// Rainbow dressing: a slender white-hot core down the note's centre so
/// the hue-cycled body reads as glowing rather than merely painted.
fn rainbow_dressing(
    quads: &mut Vec<NoteQuad>,
    region: Rect,
    x: f32,
    note_w: f32,
    top: f32,
    bottom: f32,
    alpha: f32,
) {
    let core_w = (note_w * 0.30).max(1.0);
    push_clamped(
        quads,
        NoteQuad {
            x: x + (note_w - core_w) * 0.5,
            y: top,
            width: core_w,
            height: bottom - top,
            color: Color { a: alpha * 0.35, ..Color::WHITE },
            kind: QuadKind::NoteGlow,
            ..NoteQuad::flat()
        },
        region,
    );
}

/// The pixel box of one piano key (`height` is the black-key height for
/// sharps).
struct KeyBox {
    x: f32,
    width: f32,
    height: f32,
}

fn key_box(pitch: u8, region: Rect, key_top: f32, white_w: f32) -> KeyBox {
    let kb_h = (region.y + region.height - key_top).max(1.0);
    if is_white_key(pitch) {
        let index = white_keys_below(pitch);
        KeyBox {
            x: region.x + index as f32 * white_w,
            width: white_w,
            height: kb_h,
        }
    } else {
        let boundary = white_keys_below(pitch);
        let width = white_w * BLACK_KEY_WIDTH_FRACTION;
        KeyBox {
            x: region.x + boundary as f32 * white_w - width * 0.5,
            width,
            height: kb_h * BLACK_KEY_HEIGHT_FRACTION,
        }
    }
}

fn clamp_to_region(quad: &mut NoteQuad, region: Rect) {
    let left = quad.x.max(region.x);
    let right = (quad.x + quad.width).min(region.x + region.width);
    let top = quad.y.max(region.y);
    let bottom = (quad.y + quad.height).min(region.y + region.height);
    quad.x = left;
    quad.y = top;
    quad.width = (right - left).max(0.0);
    quad.height = (bottom - top).max(0.0);
}

fn non_empty(quad: &NoteQuad) -> bool {
    quad.width > 0.0 && quad.height > 0.0
}

/// Falling-style layout: notes descend onto a piano keyboard.
///
/// A note's *bottom* edge (its leading edge, since notes fall downward)
/// reaches the keyboard top exactly at `audio_start`; its body extends
/// upward by `duration × px_per_second`. Notes stop at the keyboard and
/// the matching keys light up while their notes sound. Three visual
/// variants (`classic`, `neon`, `minimal`, `rousseau`) restyle the keybed,
/// note bars and guides; `theme.show_line` toggles the strike line
/// independently. `rousseau` has its own taller console geometry and is
/// documented on [`rousseau_quads`].
///
/// Notes already scrolled out of the region are omitted; partially visible
/// notes are clipped to the region.
pub fn falling_quads(ctx: &StyleContext) -> Vec<NoteQuad> {
    let region = ctx.region();
    if region.width <= 0.0 || region.height <= 0.0 {
        return Vec::new();
    }
    let style = ctx.config.falling_style;
    if style == FallingStyle::Rousseau {
        return rousseau_quads(ctx);
    }
    let pps = ctx.px_per_second();
    let line_y = ctx.strike_line_y();
    let keyboard_bottom = region.y + region.height;
    let key_top = line_y.min(keyboard_bottom);
    let kb_h = (keyboard_bottom - key_top).max(0.0);
    let white_w = region.width / WHITE_KEY_COUNT as f32;
    let opacity = ctx.config.opacity.clamp(0.0, 1.0);
    let theme = &ctx.config.theme;
    let mut quads: Vec<NoteQuad> = Vec::with_capacity(64 + ctx.timeline.notes.len() * 2);

    // Palette per variant. `key_gap` shows through between white keys and
    // forms the keyboard's outer frame.
    let (keyboard_back, key_gap, white_key, black_key, note_inset_white, note_inset_black) =
        match style {
            FallingStyle::Classic => (
                Color::rgb(0.055, 0.055, 0.075),
                Color::rgb(0.075, 0.075, 0.10),
                Color::rgb(0.95, 0.95, 0.92),
                Color::rgb(0.065, 0.065, 0.09),
                0.90,
                0.90,
            ),
            FallingStyle::Neon => (
                Color::rgb(0.015, 0.015, 0.03),
                Color::rgb(0.19, 0.19, 0.28),
                Color::rgb(0.055, 0.055, 0.095),
                Color::rgb(0.01, 0.01, 0.02),
                0.86,
                0.90,
            ),
            FallingStyle::Minimal => (
                Color::rgb(0.08, 0.08, 0.10),
                Color::rgb(0.13, 0.13, 0.16),
                Color::rgb(0.955, 0.955, 0.945),
                Color::rgb(0.13, 0.13, 0.16),
                0.62,
                0.68,
            ),
            FallingStyle::Rousseau => unreachable!("handled by rousseau_quads"),
        };

    // Which keys are pressed right now: last sounding note per pitch
    // wins (the timeline is sorted by onset, so later notes overwrite).
    let mut lit: Vec<Option<u16>> = vec![None; usize::from(MAX_PITCH - MIN_PITCH + 1)];
    for note in &ctx.timeline.notes {
        if note.audio_start <= ctx.now && ctx.now < note.audio_end {
            let pitch = note.pitch.clamp(MIN_PITCH, MAX_PITCH);
            lit[usize::from(pitch - MIN_PITCH)] = Some(note.track);
        }
    }

    // --- Keyboard -----------------------------------------------------
    if kb_h > 0.0 {
        // Backing/gap color: the whole keybed rectangle.
        quads.push(NoteQuad {
            x: region.x,
            y: key_top,
            width: region.width,
            height: kb_h,
            color: if style == FallingStyle::Neon {
                key_gap
            } else {
                keyboard_back
            },
            kind: QuadKind::KeyboardBack,
            ..NoteQuad::flat()
        });

        let gap = match style {
            FallingStyle::Classic => (white_w * 0.045).clamp(0.0, 1.5),
            FallingStyle::Neon => (white_w * 0.06).clamp(0.6, 1.8),
            FallingStyle::Minimal => (white_w * 0.03).clamp(0.0, 1.0),
            FallingStyle::Rousseau => unreachable!("handled by rousseau_quads"),
        };

        // White keys (unlit), then black keys over them.
        for pitch in MIN_PITCH..=MAX_PITCH {
            if !is_white_key(pitch) {
                continue;
            }
            let index = white_keys_below(pitch);
            let x = region.x + index as f32 * white_w;
            let lit_track = lit[usize::from(pitch - MIN_PITCH)];
            // Classic recolors the pressed white key outright; neon and
            // minimal draw a dedicated lit overlay after the keybed.
            let fill = match (style, lit_track) {
                (FallingStyle::Classic, Some(track)) => {
                    key_effect_color(theme, track, pitch, ctx.now)
                }
                _ => white_key,
            };
            // Classic keys are full height; neon/minimal inset slightly so
            // the backing reads as a frame around the keybed.
            let (ix, iw, iy, ih) = match style {
                FallingStyle::Classic => (
                    x + gap * 0.5,
                    (white_w - gap).max(0.0),
                    key_top,
                    kb_h,
                ),
                FallingStyle::Neon => (
                    x + gap,
                    (white_w - gap * 2.0).max(0.0),
                    key_top + 1.0,
                    (kb_h - 1.0).max(0.0),
                ),
                FallingStyle::Minimal => (
                    x + gap * 0.5,
                    (white_w - gap).max(0.0),
                    key_top,
                    (kb_h - 1.0).max(0.0),
                ),
                FallingStyle::Rousseau => unreachable!("handled by rousseau_quads"),
            };
            quads.push(NoteQuad {
                x: ix,
                y: iy,
                width: iw,
                height: ih,
                color: fill,
                kind: QuadKind::KeyboardWhite,
                ..NoteQuad::flat()
            });
        }
        for pitch in MIN_PITCH..=MAX_PITCH {
            if is_white_key(pitch) {
                continue;
            }
            let key = key_box(pitch, region, key_top, white_w);
            let lit_track = lit[usize::from(pitch - MIN_PITCH)];
            let base = black_key;
            let fill = match lit_track {
                Some(track) => {
                    let color = key_effect_color(theme, track, pitch, ctx.now);
                    match style {
                        FallingStyle::Minimal => color,
                        _ => color.lerp(Color::WHITE, 0.08),
                    }
                }
                None => base,
            };
            quads.push(NoteQuad {
                x: key.x,
                y: key_top,
                width: key.width,
                height: key.height,
                color: fill,
                kind: QuadKind::KeyboardBlack,
                ..NoteQuad::flat()
            });
        }

        // Lit-key overlays: visible glow + bright bar. For classic the key
        // fill was already recolored above; neon/minimal get explicit
        // overlays so the pressed key reads clearly over dark keys.
        if style != FallingStyle::Classic {
            for pitch in MIN_PITCH..=MAX_PITCH {
                let Some(track) = lit[usize::from(pitch - MIN_PITCH)] else {
                    continue;
                };
                let key = key_box(pitch, region, key_top, white_w);
                let color = key_effect_color(theme, track, pitch, ctx.now);
                if style == FallingStyle::Neon {
                    let pad = (white_w * 0.20).max(1.0);
                    let glow = Color { a: 0.30, ..color };
                    quads.push(NoteQuad {
                        x: key.x - pad,
                        y: key_top - pad * 0.4,
                        width: key.width + pad * 2.0,
                        height: key.height + pad * 0.4,
                        color: glow,
                        kind: QuadKind::KeyLit,
                        ..NoteQuad::flat()
                    });
                    quads.push(NoteQuad {
                        x: key.x,
                        y: key_top,
                        width: key.width,
                        height: key.height,
                        color: if is_white_key(pitch) {
                            Color { a: 0.82, ..color }
                        } else {
                            color.lerp(Color::WHITE, 0.18)
                        },
                        kind: QuadKind::KeyLit,
                        ..NoteQuad::flat()
                    });
                } else {
                    // Minimal: a bright cap on the pressed key.
                    let cap_h = (key.height * 0.82).max(1.0);
                    quads.push(NoteQuad {
                        x: key.x,
                        y: key_top,
                        width: key.width,
                        height: cap_h,
                        color,
                        kind: QuadKind::KeyLit,
                        ..NoteQuad::flat()
                    });
                }
            }
        }
    }

    // --- Guides -------------------------------------------------------
    // Neon lanes at octave boundaries (C keys) from the top of the region
    // down to the keyboard.
    if style == FallingStyle::Neon && key_top > region.y {
        let lane_w = (white_w * 0.045).clamp(1.0, 2.5);
        let guide_color = Color { a: 0.16, ..theme.grid_color };
        for pitch in [24u8, 36, 48, 60, 72, 84, 96] {
            let x = region.x + white_keys_below(pitch) as f32 * white_w - lane_w * 0.5;
            if x > region.x && x + lane_w < region.x + region.width {
                quads.push(NoteQuad {
                    x,
                    y: region.y,
                    width: lane_w,
                    height: key_top - region.y,
                    color: guide_color,
                    kind: QuadKind::LaneGuide,
                    ..NoteQuad::flat()
                });
            }
        }
    }

    // Strike line at the keyboard's top edge, unless the user turned it
    // off. Neon gets a soft halo; minimal stays hairline-thin.
    if theme.show_line {
        match style {
            FallingStyle::Neon => {
                let glow = Color { a: 0.30, ..theme.grid_color };
                quads.push(NoteQuad {
                    x: region.x,
                    y: key_top - 4.5,
                    width: region.width,
                    height: 9.0,
                    color: glow,
                    kind: QuadKind::Guide,
                    ..NoteQuad::flat()
                });
                quads.push(NoteQuad {
                    x: region.x,
                    y: key_top - 1.5,
                    width: region.width,
                    height: 3.0,
                    color: theme.grid_color,
                    kind: QuadKind::Guide,
                    ..NoteQuad::flat()
                });
            }
            FallingStyle::Minimal => {
                quads.push(NoteQuad {
                    x: region.x,
                    y: key_top - 1.0,
                    width: region.width,
                    height: 2.0,
                    color: theme.grid_color,
                    kind: QuadKind::Guide,
                    ..NoteQuad::flat()
                });
            }
            FallingStyle::Classic => {
                quads.push(NoteQuad {
                    x: region.x,
                    y: key_top - 1.5,
                    width: region.width,
                    height: 3.0,
                    color: theme.grid_color,
                    kind: QuadKind::Guide,
                    ..NoteQuad::flat()
                });
            }
            FallingStyle::Rousseau => unreachable!("handled by rousseau_quads"),
        }
    }

    // --- Notes --------------------------------------------------------
    if ctx.timeline.notes.is_empty() {
        return quads;
    }

    for note in &ctx.timeline.notes {
        let pitch = note.pitch.clamp(MIN_PITCH, MAX_PITCH);
        let key = key_box(pitch, region, key_top, white_w);
        let note_w = key.width
            * if is_white_key(pitch) {
                note_inset_white
            } else {
                note_inset_black
            };
        let x = key.x + (key.width - note_w) * 0.5;

        // Image-space vertical placement from the strike-line convention:
        // y_bottom corresponds to audio_start, y_top to audio_end. Notes
        // stop at the keyboard top.
        let y_bottom = line_y + ((ctx.now - note.audio_start) as f32) * pps;
        let y_top = line_y + ((ctx.now - note.audio_end) as f32) * pps;
        if y_top >= key_top || y_bottom <= region.y {
            continue;
        }
        let top = y_top.max(region.y);
        let bottom = y_bottom.min(key_top);
        if !(bottom > top) {
            continue;
        }

        let base = theme.falling_color(note.track);
        let alpha = base.a * opacity;
        let sounding = note.audio_start <= ctx.now;
        let painted = if sounding {
            note_effect_color(theme, base, note, ctx.now)
        } else {
            base
        };
        let effect_glow = if sounding && theme.highlight_effect != HighlightEffect::Glow {
            Some(note_effect_glow(theme, note, ctx.now))
        } else {
            None
        };

        if style == FallingStyle::Neon {
            let pad = (white_w * 0.20).max(1.0);
            let glow = NoteQuad {
                x: x - pad,
                y: top - pad * 0.5,
                width: note_w + pad * 2.0,
                height: (bottom - top) + pad * 0.5,
                color: Color {
                    a: alpha * if sounding { 0.42 } else { 0.26 },
                    ..effect_glow.unwrap_or(base)
                },
                kind: QuadKind::NoteGlow,
                ..NoteQuad::flat()
            };
            push_clamped(&mut quads, glow, region);
        } else if let Some(glow_color) = effect_glow {
            // Classic/minimal have no built-in note halo; effects bring
            // their own soft glow so fire/sparkle/rainbow read clearly.
            let pad = (white_w * 0.18).max(1.0);
            let glow = NoteQuad {
                x: x - pad,
                y: top - pad * 0.5,
                width: note_w + pad * 2.0,
                height: (bottom - top) + pad * 0.5,
                color: Color { a: alpha * 0.34, ..glow_color },
                kind: QuadKind::NoteGlow,
                ..NoteQuad::flat()
            };
            push_clamped(&mut quads, glow, region);
        }

        let body = NoteQuad {
            x,
            y: top,
            width: note_w,
            height: bottom - top,
            color: Color { a: alpha, ..painted },
            kind: QuadKind::NoteBody,
            ..NoteQuad::flat()
        };
        push_clamped(&mut quads, body, region);

        if sounding {
            let seed = note_effect_seed(note);
            match theme.highlight_effect {
                HighlightEffect::Glow => {}
                HighlightEffect::Fire => fire_dressing(
                    &mut quads, region, x, note_w, top, bottom, alpha, ctx.now, seed,
                ),
                HighlightEffect::Sparkle => sparkle_dressing(
                    &mut quads, region, x, note_w, top, bottom, alpha, ctx.now, seed,
                ),
                HighlightEffect::Rainbow => {
                    rainbow_dressing(&mut quads, region, x, note_w, top, bottom, alpha)
                }
            }
        }
    }

    quads
}

/// Deterministic pseudo-random in `0.0..1.0` for Rousseau sparks and
/// wisps. Mirrored by `rousseauRand` in the browser preview.
fn rousseau_rand(seed: f64, i: u32, salt: f64) -> f32 {
    let x = ((seed + 1.0) * 12.9898
        + f64::from(i + 1) * 78.233
        + salt * 37.719)
        .sin()
        * 43758.5453;
    (x - x.floor()) as f32
}

#[allow(clippy::too_many_arguments)]
fn rousseau_glow(
    quads: &mut Vec<NoteQuad>,
    region: Rect,
    cx: f32,
    cy: f32,
    width: f32,
    height: f32,
    color: Color,
    alpha: f32,
    kind: QuadKind,
) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.002 || width <= 0.0 || height <= 0.0 {
        return;
    }
    push_clamped(
        quads,
        NoteQuad {
            x: cx - width * 0.5,
            y: cy - height * 0.5,
            width,
            height,
            color: Color { a: alpha, ..color },
            kind,
            look: QuadLook::glow(),
            ..NoteQuad::flat()
        },
        region,
    );
}

#[allow(clippy::too_many_arguments)]
fn rousseau_rounded(
    quads: &mut Vec<NoteQuad>,
    region: Rect,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    color: Color,
    kind: QuadKind,
    corner: f32,
    feather: f32,
    gradient: f32,
) {
    if color.a <= 0.002 || width <= 0.0 || height <= 0.0 {
        return;
    }
    push_clamped(
        quads,
        NoteQuad {
            x,
            y,
            width,
            height,
            color,
            kind,
            look: QuadLook::rounded(corner, feather, gradient),
            ..NoteQuad::flat()
        },
        region,
    );
}

/// Rousseau-style falling notes: a transparent concert overlay with a dim
/// console of glossy keys, rounded pill-shaped bars, and a bloom with
/// curling sparks where notes meet the keybed. The recording (or chosen
/// background layer) stays visible behind the notes and in the footer
/// below the keybed.
///
/// Notes keep the standard strike-line timing and geometry, but rest a
/// small gap above the keybed's thin strike line; the bloom bridges that
/// gap while a note sounds. Bars, pressed keys and the bloom use the
/// selected track colors — or the right/left hand colors when
/// `Theme.falling_hand_colors` is on — with white-hot cores under the
/// default `glow` effect; `fire`, `sparkle` and `rainbow` still recolor
/// the glow.
fn rousseau_quads(ctx: &StyleContext) -> Vec<NoteQuad> {
    let region = ctx.region();
    if region.width <= 0.0 || region.height <= 0.0 {
        return Vec::new();
    }
    let white_w = region.width / WHITE_KEY_COUNT as f32;
    let opacity = ctx.config.opacity.clamp(0.0, 1.0);
    let bar_alpha = (opacity * 1.22).clamp(0.0, 1.0);
    let theme = &ctx.config.theme;
    let now = ctx.now;

    // Rousseau's piano is a tall console with a clear footer below the
    // keys (the recording/background stays visible there). Derive its
    // height from key width (keys stay about seven times taller than wide,
    // like a real piano) while keeping it bounded in short or portrait
    // frames.
    let footer_h = region.height * 0.14;
    let kb_h = (white_w * 7.0)
        .min(region.height * 0.26)
        .max(region.height * 0.12)
        .min((region.height - footer_h - 1.0).max(region.height * 0.10));
    let keyboard_bottom = region.y + region.height - footer_h;
    let key_top = (keyboard_bottom - kb_h).max(region.y);
    let key_region = Rect::new(
        region.x,
        region.y,
        region.width,
        (keyboard_bottom - region.y).max(1.0),
    );
    let line_y = key_top;
    let pps = ((line_y - region.y).max(0.0) / LOOKAHEAD_SECONDS)
        * ctx.config.speed_multiplier.max(0.0);

    let rail_h = (white_w * 0.12).clamp(1.5, 3.5);
    let frame_h = rail_h * 1.25;
    let note_gap = white_w * 0.30;
    let note_floor = (key_top - frame_h - note_gap).max(region.y + 1.0);
    let note_w = white_w * 0.64;

    // Fixed unlit keybed; note bars, lit keys and glow follow the selected
    // track or right/left hand colors.
    const KEY_BASE: Color = Color::rgb(0.455, 0.445, 0.505);

    let mut quads: Vec<NoteQuad> =
        Vec::with_capacity(820 + ctx.timeline.notes.len() * 2);

    // --- Guides -------------------------------------------------------
    // No full-frame backdrop: the recording/background shows through the
    // stage and footer, and only the guides, keyboard, notes and glow paint.
    let frame_top = key_top - frame_h;
    let lane_w = (white_w * 0.045).clamp(1.0, 2.5);
    if frame_top > region.y {
        for pitch in [24u8, 36, 48, 60, 72, 84, 96] {
            let x = region.x + white_keys_below(pitch) as f32 * white_w - lane_w * 0.5;
            if x > region.x + 1.0 && x + lane_w < region.x + region.width - 1.0 {
                quads.push(NoteQuad {
                    x,
                    y: region.y,
                    width: lane_w,
                    height: frame_top - region.y,
                    color: Color::new(0.55, 0.58, 0.74, 0.12),
                    kind: QuadKind::LaneGuide,
                    ..NoteQuad::flat()
                });
            }
        }
    }

    // Which keys are pressed right now: the last sounding note per pitch
    // wins, matching the other falling styles.
    let mut lit: Vec<Option<&AlignedNoteEvent>> =
        vec![None; usize::from(MAX_PITCH - MIN_PITCH + 1)];
    for note in &ctx.timeline.notes {
        if note.audio_start <= now && now < note.audio_end {
            let pitch = note.pitch.clamp(MIN_PITCH, MAX_PITCH);
            lit[usize::from(pitch - MIN_PITCH)] = Some(note);
        }
    }

    // --- Keyboard -----------------------------------------------------
    if kb_h > 0.0 {
        // Dark console frame just above the keys, then the thin pale
        // strike line (unless the user hid it).
        rousseau_rounded(
            &mut quads,
            region,
            region.x,
            frame_top,
            region.width,
            frame_h,
            Color::new(0.012, 0.012, 0.017, 0.985),
            QuadKind::KeyboardBack,
            0.0,
            0.0,
            0.2,
        );
        if theme.show_line {
            quads.push(NoteQuad {
                x: region.x,
                y: key_top - rail_h * 0.95,
                width: region.width,
                height: (rail_h * 0.62).max(1.0),
                color: Color::new(0.80, 0.82, 0.95, 0.82),
                kind: QuadKind::Guide,
                ..NoteQuad::flat()
            });
        }
        rousseau_rounded(
            &mut quads,
            region,
            region.x,
            key_top,
            region.width,
            kb_h,
            Color::new(0.018, 0.018, 0.024, 1.0),
            QuadKind::KeyboardBack,
            0.0,
            0.0,
            0.0,
        );

        let gap = (white_w * 0.055).clamp(0.7, 2.0);
        for pitch in MIN_PITCH..=MAX_PITCH {
            if !is_white_key(pitch) {
                continue;
            }
            let index = white_keys_below(pitch);
            let x = region.x + index as f32 * white_w + gap * 0.5;
            rousseau_rounded(
                &mut quads,
                region,
                x,
                key_top,
                (white_w - gap).max(0.0),
                kb_h,
                KEY_BASE,
                QuadKind::KeyboardWhite,
                0.04,
                0.012,
                0.13,
            );
        }
        for pitch in MIN_PITCH..=MAX_PITCH {
            if is_white_key(pitch) {
                continue;
            }
            let key = key_box(pitch, key_region, key_top, white_w);
            rousseau_rounded(
                &mut quads,
                region,
                key.x,
                key_top,
                key.width,
                key.height,
                Color::new(0.075, 0.075, 0.100, 1.0),
                QuadKind::KeyboardBlack,
                0.12,
                0.025,
                -0.48,
            );
        }

        // Lit keys: colored halo underneath, then a luminous cap in the
        // selected track/hand color with a bright crown at the top.
        let mut lit_keys: Vec<(u8, KeyBox, Color)> = Vec::new();
        for pitch in MIN_PITCH..=MAX_PITCH {
            let Some(note) = lit[usize::from(pitch - MIN_PITCH)] else {
                continue;
            };
            let key = key_box(pitch, key_region, key_top, white_w);
            let color = key_effect_color(theme, note.track, pitch, now);
            let pad = white_w * 0.20;
            rousseau_rounded(
                &mut quads,
                region,
                key.x - pad,
                key_top - pad * 0.35,
                key.width + pad * 2.0,
                key.height + pad * 0.35,
                Color { a: 0.38, ..color },
                QuadKind::KeyLit,
                0.12,
                0.45,
                0.0,
            );
            lit_keys.push((pitch, key, color));
        }
        for (pitch, key, color) in &lit_keys {
            let white = is_white_key(*pitch);
            let (x, w) = if white {
                (
                    region.x + white_keys_below(*pitch) as f32 * white_w + gap * 0.5,
                    (white_w - gap).max(0.0),
                )
            } else {
                (key.x, key.width)
            };
            rousseau_rounded(
                &mut quads,
                region,
                x,
                key_top + 0.3,
                w,
                (key.height - 0.6).max(0.0),
                Color { a: 0.97, ..*color },
                QuadKind::KeyLit,
                if white { 0.05 } else { 0.12 },
                0.025,
                if white { -0.32 } else { -0.30 },
            );
            let cx = key.x + key.width * 0.5;
            rousseau_glow(
                &mut quads,
                region,
                cx,
                key_top + kb_h * 0.05,
                key.width.max(white_w) * 1.9,
                kb_h * 0.40,
                color.lerp(Color::WHITE, 0.45),
                0.95,
                QuadKind::KeyLit,
            );
        }
    }

    // --- Falling notes -----------------------------------------------
    struct ActiveNote {
        cx: f32,
        key_w: f32,
        note_w: f32,
        seed: f64,
        release: f32,
        age_secs: f64,
        glow_color: Color,
    }
    let mut active: Vec<ActiveNote> = Vec::new();

    for note in &ctx.timeline.notes {
        let pitch = note.pitch.clamp(MIN_PITCH, MAX_PITCH);
        let key = key_box(pitch, key_region, key_top, white_w);
        let x = key.x + (key.width - note_w) * 0.5;
        let y_bottom = line_y + ((now - note.audio_start) as f32) * pps;
        let y_top = line_y + ((now - note.audio_end) as f32) * pps;
        if y_top >= note_floor || y_bottom <= region.y {
            continue;
        }
        let top = y_top.max(region.y);
        let bottom = y_bottom.min(note_floor);
        if !(bottom > top) {
            continue;
        }
        let bar_h = bottom - top;
        let cx = x + note_w * 0.5;
        let seed = note_effect_seed(note);
        let base = theme.falling_color(note.track);
        if !(note.audio_start <= now && now < note.audio_end) {
            rousseau_glow(
                &mut quads,
                region,
                cx,
                top + bar_h * 0.5,
                note_w * 2.1,
                bar_h + note_w * 1.4,
                base,
                opacity * 0.07,
                QuadKind::NoteGlow,
            );
            rousseau_rounded(
                &mut quads,
                region,
                x,
                top,
                note_w,
                bar_h,
                Color { a: bar_alpha, ..base },
                QuadKind::NoteBody,
                0.30,
                0.02,
                0.36,
            );
            continue;
        }

        let body_base = note_effect_color(theme, base, note, now);
        let glow_color = note_effect_glow(theme, note, now);
        rousseau_rounded(
            &mut quads,
            region,
            x,
            top,
            note_w,
            bar_h,
            Color { a: bar_alpha, ..body_base },
            QuadKind::NoteBody,
            0.30,
            0.02,
            0.34,
        );
        let remaining = (note.audio_end - now).max(0.0) as f32;
        active.push(ActiveNote {
            cx,
            key_w: key.width,
            note_w,
            seed,
            release: (remaining / 0.09).clamp(0.0, 1.0),
            age_secs: (now - note.audio_start).max(0.0),
            glow_color,
        });
    }

    // --- Bloom, smoke wisps, sparks ----------------------------------
    for item in &active {
        let cx = item.cx;
        let nw = item.note_w;
        let seed = item.seed;
        let release = item.release;
        let glow_alpha = opacity * release;
        if glow_alpha <= 0.002 {
            continue;
        }
        let glow_color = item.glow_color;
        let hot = Color::WHITE;
        let bloom_color = glow_color.lerp(Color::WHITE, 0.28);
        let spark_color = glow_color.lerp(Color::WHITE, 0.60);
        let wisp_color = glow_color.lerp(Color::WHITE, 0.20);

        // Wide bloom around the contact point, stacked white-hot cores up
        // the lower bar, and a bright spot right where the bar dissolves.
        // First a broad colored haze so the sparks sit in smoke-like bloom.
        rousseau_glow(
            &mut quads,
            region,
            cx,
            note_floor - nw * 0.9,
            nw * 11.5,
            nw * 8.6,
            glow_color,
            glow_alpha * 0.32,
            QuadKind::NoteGlow,
        );
        rousseau_glow(
            &mut quads,
            region,
            cx,
            note_floor - nw * 0.35,
            nw * 7.6,
            nw * 7.2,
            bloom_color,
            glow_alpha * 0.72,
            QuadKind::NoteGlow,
        );
        rousseau_glow(
            &mut quads,
            region,
            cx,
            key_top - rail_h * 0.35,
            item.key_w.max(white_w) * 4.6,
            kb_h * 1.25,
            bloom_color,
            glow_alpha * 0.82,
            QuadKind::NoteGlow,
        );
        rousseau_glow(
            &mut quads,
            region,
            cx,
            key_top - rail_h * 0.55,
            white_w * 5.2,
            (rail_h * 8.0).max(7.0),
            hot,
            glow_alpha * 1.0,
            QuadKind::NoteGlow,
        );
        rousseau_glow(
            &mut quads,
            region,
            cx,
            note_floor + nw * 0.10,
            nw * 3.4,
            nw * 5.6,
            hot,
            glow_alpha * 0.95,
            QuadKind::NoteGlow,
        );
        rousseau_glow(
            &mut quads,
            region,
            cx,
            note_floor - nw * 0.25,
            nw * 2.0,
            nw * 3.6,
            hot,
            glow_alpha * 0.95,
            QuadKind::NoteGlow,
        );
        rousseau_glow(
            &mut quads,
            region,
            cx,
            note_floor + nw * 0.05,
            nw * 4.2,
            nw * 3.2,
            hot,
            glow_alpha * 0.85,
            QuadKind::NoteGlow,
        );

        // Onset burst: a brief wide flash as the bar first lands.
        let age = item.age_secs as f32;
        if age < 0.16 {
            let burst = 1.0 - age / 0.16;
            rousseau_glow(
                &mut quads,
                region,
                cx,
                note_floor - nw * 0.20,
                nw * 9.0,
                nw * 6.4,
                glow_color.lerp(Color::WHITE, 0.35),
                glow_alpha * burst * 0.50,
                QuadKind::NoteGlow,
            );
        }

        // Smoke wisps: large, faint, slowly curling upward from the key.
        for i in 0..4u32 {
            let life = 2.3 + rousseau_rand(seed, i, 11.0) * 1.8;
            let phase = rousseau_rand(seed, i, 12.0);
            let raw = now / f64::from(life) + f64::from(phase);
            let u = (raw - raw.floor()) as f32;
            let env = (std::f32::consts::PI * u).sin().max(0.0);
            let sway = (u * 6.0 + phase * 6.2832).sin()
                * nw
                * (0.5 + 1.5 * u)
                + (rousseau_rand(seed, i, 13.0) - 0.5) * nw * 1.4;
            let rise = u * nw * (2.5 + rousseau_rand(seed, i, 14.0) * 4.5);
            let w = nw * (1.4 + rousseau_rand(seed, i, 15.0) * 1.4) * (0.8 + 0.5 * u);
            let h = nw * (2.4 + rousseau_rand(seed, i, 16.0) * 3.0);
            rousseau_glow(
                &mut quads,
                region,
                cx + sway,
                note_floor - nw * 0.5 - rise,
                w,
                h,
                wisp_color,
                glow_alpha * 0.13 * env,
                QuadKind::NoteGlow,
            );
        }

        // Drifting sparks: tight bright dots swirling up from the strike,
        // with a soft halo on every fifth one.
        for i in 0..80u32 {
            let life = 0.40 + rousseau_rand(seed, i, 21.0) * 0.95;
            let phase = rousseau_rand(seed, i, 22.0);
            let raw = item.age_secs / f64::from(life) + f64::from(phase);
            let u = (raw - raw.floor()) as f32;
            let spread = rousseau_rand(seed, i, 23.0);
            let amp = rousseau_rand(seed, i, 24.0);
            let freq = 0.7 + rousseau_rand(seed, i, 25.0) * 1.6;
            let swirl = (u * freq * 6.2832 + phase * 6.2832).sin()
                * nw
                * (0.50 + 2.3 * u)
                * (0.35 + amp * 0.65);
            let lateral =
                (rousseau_rand(seed, i, 26.0) - 0.5) * nw * 2.4 * (1.0 - 0.45 * u);
            let rise = u.powf(1.05) * nw * (1.1 + spread * 4.0);
            let size = nw * (0.075 + spread * 0.15) * (0.8 + 0.45 * (1.0 - u));
            let env = (std::f32::consts::PI * u).sin().max(0.0).powf(0.35);
            let twinkle = 0.72
                + 0.28
                    * (now * (15.0 + f64::from(spread) * 9.0)
                        + f64::from(phase) * 6.2832)
                        .sin() as f32;
            let alpha =
                (glow_alpha * 1.35 * env * twinkle.clamp(0.0, 1.0)).clamp(0.0, 1.0);
            let sx = cx + swirl + lateral;
            let sy = note_floor - nw * 0.15 - rise;
            if i % 5 == 0 {
                rousseau_glow(
                    &mut quads,
                    region,
                    sx,
                    sy,
                    size * 4.6,
                    size * 4.6,
                    spark_color,
                    alpha * 0.26,
                    QuadKind::Spark,
                );
            }
            rousseau_rounded(
                &mut quads,
                region,
                sx - size * 0.5,
                sy - size * 0.5,
                size,
                size,
                Color { a: alpha, ..spark_color },
                QuadKind::Spark,
                0.5,
                0.08,
                0.0,
            );
        }
    }

    quads
}

fn push_clamped(quads: &mut Vec<NoteQuad>, mut quad: NoteQuad, region: Rect) {
    clamp_to_region(&mut quad, region);
    if non_empty(&quad) {
        quads.push(quad);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_core::{AlignedNoteEvent, AlignedTimeline, FallingStyle};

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

    fn notes(quads: &[NoteQuad]) -> Vec<&NoteQuad> {
        quads.iter().filter(|q| q.kind == QuadKind::NoteBody).collect()
    }

    fn guides(quads: &[NoteQuad]) -> Vec<&NoteQuad> {
        quads.iter().filter(|q| q.kind == QuadKind::Guide).collect()
    }

    fn keys(quads: &[NoteQuad], kind: QuadKind) -> Vec<&NoteQuad> {
        quads.iter().filter(|q| q.kind == kind).collect()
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
    fn keyboard_has_every_white_and_black_key() {
        let timeline = timeline(vec![]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 0.0);
        let quads = falling_quads(&context);
        let white = keys(&quads, QuadKind::KeyboardWhite);
        let black = keys(&quads, QuadKind::KeyboardBlack);
        assert_eq!(white.len(), 52, "A0…C8 has 52 white keys");
        assert_eq!(black.len(), 36, "A0…C8 has 36 black keys");
        // Keybed covers the region below the strike line.
        let line = context.strike_line_y();
        for quad in white.iter().chain(black.iter()) {
            assert!((quad.y - line).abs() < 1.01, "key starts at line: {quad:?}");
            assert!(
                quad.y + quad.height <= CANVAS.1 + 1e-3,
                "key inside region: {quad:?}"
            );
        }
        // A0 is the leftmost white key, C8 flush with the right edge
        // (small inter-key gaps are allowed).
        let left = white.iter().map(|q| q.x).fold(f32::INFINITY, f32::min);
        let right = white
            .iter()
            .map(|q| q.x + q.width)
            .fold(0.0_f32, f32::max);
        assert!(left < 2.0, "leftmost key near 0: {left}");
        assert!((CANVAS.0 - right) < 2.0, "rightmost key near right edge: {right}");
        // Black keys are shorter than white keys.
        assert!(black.iter().all(|b| b.height < line * 0.0 + (CANVAS.1 - line)));
    }

    #[test]
    fn notes_are_centered_on_their_keyboard_keys() {
        let timeline = timeline(vec![
            aligned_note(60, 1.0, 1.5, 0), // C4 white
            aligned_note(61, 1.0, 1.5, 0), // C#4 black
        ]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 0.0);
        let quads = falling_quads(&context);
        let bodies = notes(&quads);
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        let white_w = CANVAS.0 / WHITE_KEY_COUNT as f32;
        let c4_x = white_keys_below(60) as f32 * white_w;
        let c4_center = c4_x + white_w * 0.5;
        let body_c4 = &bodies[0];
        assert!((body_c4.x + body_c4.width * 0.5 - c4_center).abs() < 1e-2);
        assert!(body_c4.x >= c4_x && body_c4.x + body_c4.width <= c4_x + white_w + 1e-3);
        // Black key sits on the C/D boundary with a narrower bar.
        let boundary = (white_keys_below(60) + 1) as f32 * white_w;
        let body_cs = &bodies[1];
        assert!((body_cs.x + body_cs.width * 0.5 - boundary).abs() < 1e-2);
        assert!(body_cs.width < body_c4.width);
    }

    #[test]
    fn future_note_sits_above_the_keyboard() {
        let timeline = timeline(vec![aligned_note(60, 1.0, 1.5, 0)]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 0.0);
        let line = context.strike_line_y();
        let pps = context.px_per_second();
        let quads = falling_quads(&context);
        let bodies = notes(&quads);
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        let body = bodies[0];
        assert!((bottom(body) - (line - 1.0 * pps)).abs() < 1e-2);
        assert!((body.y - (line - 1.5 * pps)).abs() < 1e-2);
        assert!((body.color.r - 0x41 as f32 / 255.0).abs() < 1e-3, "track 0 = mint");
    }

    #[test]
    fn sounding_note_lights_its_key_and_stops_at_the_keyboard() {
        let timeline = timeline(vec![aligned_note(60, 1.0, 1.5, 0)]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 1.2);
        let line = context.strike_line_y();
        let pps = context.px_per_second();
        let quads = falling_quads(&context);

        // Body glows toward active and ends at the strike line instead of
        // continuing below it.
        let bodies = notes(&quads);
        assert_eq!(bodies.len(), 1);
        let body = bodies[0];
        assert!((bottom(body) - line).abs() < 1e-2, "{body:?}");
        // 0.3 s of the note remains at now=1.2 (ends at 1.5).
        assert!((body.y - (line - 0.3 * pps)).abs() < 1e-2, "{body:?}");
        assert!(body.color.r > 0x41 as f32 / 255.0, "brightened: {body:?}");
        assert!(
            quads.iter().all(|q| !(q.kind == QuadKind::NoteBody && q.y >= line - 1e-3)),
            "no note body below the line"
        );

        // C4's white key is recolored to the track color.
        let white_w = CANVAS.0 / WHITE_KEY_COUNT as f32;
        let c4_left = white_keys_below(60) as f32 * white_w;
        let lit = quads.iter().find(|q| {
            q.kind == QuadKind::KeyboardWhite
                && q.x >= c4_left - 1.0
                && q.x + q.width <= c4_left + white_w + 1.0
        });
        let lit = lit.expect("C4 key");
        assert!((lit.color.r - 0x41 as f32 / 255.0).abs() < 1e-3, "lit key mint: {lit:?}");
    }

    #[test]
    fn played_note_disappears_at_the_keyboard() {
        let timeline = timeline(vec![aligned_note(60, 10.0, 10.5, 0)]);
        let config = RenderConfig::default();
        // Just after its end the note has fully crossed the keyboard top.
        let gone = ctx(&timeline, &config, 10.6);
        let quads = falling_quads(&gone);
        assert!(notes(&quads).is_empty(), "note fully landed: {quads:?}");
        // And the key is no longer lit.
        let white_w = CANVAS.0 / WHITE_KEY_COUNT as f32;
        let c4_left = white_keys_below(60) as f32 * white_w;
        let key = quads
            .iter()
            .find(|q| q.kind == QuadKind::KeyboardWhite && (q.x - c4_left).abs() < 2.0)
            .expect("C4 key");
        assert!(key.color.r > 0.9, "key back to ivory: {key:?}");
    }

    #[test]
    fn invisible_notes_are_omitted() {
        let timeline = timeline(vec![
            aligned_note(60, 0.0, 0.5, 0),   // fully scrolled out
            aligned_note(64, 3.0, 3.5, 0),   // 1.6 s ahead — in view
            aligned_note(66, 30.0, 30.5, 0), // far future
        ]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 3.4);
        let quads = falling_quads(&context);
        let bodies = notes(&quads);
        assert_eq!(bodies.len(), 1, "only the in-view note should render: {quads:?}");
    }

    #[test]
    fn pitches_map_across_the_keyboard() {
        let timeline = timeline(vec![
            aligned_note(21, 1.0, 1.5, 0),
            aligned_note(108, 1.0, 1.5, 1),
        ]);
        let config = RenderConfig::default();
        let context = ctx(&timeline, &config, 0.0);
        let quads = falling_quads(&context);
        let bodies = notes(&quads);
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(bodies[0].x < 5.0, "A0 near region left edge");
        assert!(
            bodies[1].x + bodies[1].width > 630.0,
            "C8 near region right edge"
        );
    }

    #[test]
    fn notes_and_keys_stay_inside_a_subregion() {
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
        let single_body = notes(&single)[0];

        let halved_config = RenderConfig {
            opacity: 0.5,
            ..RenderConfig::default()
        };
        let halved = falling_quads(&ctx(&timeline, &halved_config, 0.0));
        let halved_body = notes(&halved)[0];
        assert!((halved_body.color.a - 0.5).abs() < 1e-3, "alpha halved: {halved_body:?}");

        let doubled_config = RenderConfig {
            opacity: 0.5,
            speed_multiplier: 2.0,
            ..RenderConfig::default()
        };
        let fast = falling_quads(&ctx(&timeline, &doubled_config, 0.0));
        let fast_body = notes(&fast)[0];
        assert!((fast_body.height - 2.0 * single_body.height).abs() < 1e-2);

        // Zero speed freezes notes at the line; 0-height quads disappear.
        let frozen_config = RenderConfig {
            speed_multiplier: 0.0,
            ..RenderConfig::default()
        };
        let frozen = falling_quads(&ctx(&timeline, &frozen_config, 0.0));
        assert_eq!(notes(&frozen).len(), 0, "notes at the line collapse to nothing");
    }

    #[test]
    fn falling_hand_colors_recolor_notes_and_lit_keys_when_enabled() {
        let timeline = timeline(vec![
            aligned_note(60, 1.0, 1.5, 0), // right hand, track 0
            aligned_note(48, 1.1, 1.5, 1), // left hand, track 1
        ]);
        let right = Color::from_hex("#FF0000").unwrap();
        let left = Color::from_hex("#0000FF").unwrap();
        let theme = scoreline_core::Theme {
            falling_hand_colors: true,
            right_hand_color: right,
            left_hand_color: left,
            ..scoreline_core::Theme::default()
        };
        let config = RenderConfig {
            theme,
            falling_style: FallingStyle::Neon,
            ..RenderConfig::default()
        };
        let quads = falling_quads(&ctx(&timeline, &config, 0.0));
        let bodies = notes(&quads);
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(
            bodies.iter().any(|q| q.color.r == right.r && q.color.a == 0.7),
            "right-hand note is red: {bodies:?}"
        );
        assert!(
            bodies.iter().any(|q| q.color.b == left.b && q.color.a == 0.7),
            "left-hand note is blue: {bodies:?}"
        );

        // Sounding notes recolor their pressed keys with the same hand colors.
        let sounding = falling_quads(&ctx(&timeline, &config, 1.2));
        let lit = keys(&sounding, QuadKind::KeyLit);
        assert!(
            lit.iter().any(|q| q.color.r > 0.9 && q.color.b < 0.1),
            "right-hand key lit red: {lit:?}"
        );
        assert!(
            lit.iter().any(|q| q.color.b > 0.9 && q.color.r < 0.1),
            "left-hand key lit blue: {lit:?}"
        );

        // With the toggle off both hands return to the track palette.
        let off = RenderConfig {
            theme: scoreline_core::Theme {
                falling_hand_colors: false,
                ..config.theme.clone()
            },
            ..config
        };
        let plain = falling_quads(&ctx(&timeline, &off, 0.0));
        let plain_bodies = notes(&plain);
        assert_eq!(plain_bodies.len(), 2);
        let track = scoreline_core::Theme::default().track_color(0);
        assert!(plain_bodies
            .iter()
            .all(|q| q.color.r == track.r && q.color.g == track.g && q.color.b == track.b));
    }

    #[test]
    fn strike_line_obeys_the_show_line_toggle() {
        let timeline = timeline(vec![aligned_note(60, 1.0, 1.5, 0)]);
        let shown = falling_quads(&ctx(&timeline, &RenderConfig::default(), 0.0));
        assert!(!guides(&shown).is_empty(), "line drawn by default");

        let hidden_config = RenderConfig {
            theme: scoreline_core::Theme {
                show_line: false,
                ..scoreline_core::Theme::default()
            },
            ..RenderConfig::default()
        };
        let hidden = falling_quads(&ctx(&timeline, &hidden_config, 0.0));
        assert!(guides(&hidden).is_empty(), "no line when toggled off");
        // The keyboard and notes remain.
        assert!(!notes(&hidden).is_empty());
        assert!(!keys(&hidden, QuadKind::KeyboardWhite).is_empty());
    }

    #[test]
    fn falling_variants_restyle_without_changing_musical_geometry() {
        let timeline = timeline(vec![aligned_note(60, 1.0, 1.5, 0)]);
        let mut signatures = Vec::new();
        for style in FallingStyle::ALL {
            let config = RenderConfig {
                falling_style: style,
                ..RenderConfig::default()
            };
            let quads = falling_quads(&ctx(&timeline, &config, 1.2));
            let bodies = notes(&quads);
            assert_eq!(bodies.len(), 1, "{style:?}: one note body");
            let key_count = keys(&quads, QuadKind::KeyboardWhite).len();
            assert_eq!(key_count, 52, "{style:?}: full keyboard");
            if style == FallingStyle::Neon {
                assert!(quads.iter().any(|q| q.kind == QuadKind::NoteGlow));
                assert!(!keys(&quads, QuadKind::LaneGuide).is_empty());
            }
            if style == FallingStyle::Rousseau {
                assert!(!keys(&quads, QuadKind::Spark).is_empty());
                assert!(
                    !quads.iter().any(|q| q.x <= 0.0
                        && q.y <= 0.0
                        && q.x + q.width >= CANVAS.0
                        && q.y + q.height >= CANVAS.1),
                    "Rousseau leaves the stage transparent"
                );
            }
            signatures.push((quads.len(), bodies[0].width, quads[0].color));
        }
        // Every variant differs visibly.
        for i in 0..signatures.len() {
            for j in i + 1..signatures.len() {
                assert_ne!(signatures[i], signatures[j], "variants {i} and {j} collide");
            }
        }
    }

    #[test]
    fn empty_notes_and_degenerate_regions_are_harmless() {
        let empty = timeline(vec![]);
        let default_config = RenderConfig::default();
        let context = ctx(&empty, &default_config, 0.0);
        let quads = falling_quads(&context);
        assert_eq!(guides(&quads).len(), 1, "just the strike line guide");
        assert!(!keys(&quads, QuadKind::KeyboardWhite).is_empty());

        let config = region_percentage(0.0, 0.0, 0.0, 0.5);
        let notes_tl = timeline(vec![aligned_note(60, 0.0, 0.5, 0)]);
        let context = ctx(&notes_tl, &config, 0.0);
        assert!(falling_quads(&context).is_empty());
    }

    fn effect_config(effect: HighlightEffect) -> RenderConfig {
        RenderConfig {
            theme: scoreline_core::Theme {
                highlight_effect: effect,
                ..scoreline_core::Theme::default()
            },
            ..RenderConfig::default()
        }
    }

    #[test]
    fn light_up_effects_animate_sounding_notes_and_keys() {
        let timeline = timeline(vec![aligned_note(60, 1.0, 1.5, 0)]);
        let base = scoreline_core::Theme::default().track_color(0);
        let white_w = CANVAS.0 / WHITE_KEY_COUNT as f32;
        let c4_left = white_keys_below(60) as f32 * white_w;

        for effect in HighlightEffect::ALL {
            let config = effect_config(effect);
            let quads = falling_quads(&ctx(&timeline, &config, 1.2));
            let bodies = notes(&quads);
            assert_eq!(bodies.len(), 1, "{effect:?}: body count unchanged");
            let body = bodies[0];
            match effect {
                HighlightEffect::Glow => {
                    assert!(body.color.r > base.r, "glow blends toward active: {body:?}");
                    let key = quads
                        .iter()
                        .find(|q| q.kind == QuadKind::KeyboardWhite
                            && q.x >= c4_left - 1.0
                            && q.x + q.width <= c4_left + white_w + 1.0)
                        .expect("C4 key");
                    assert!((key.color.r - base.r).abs() < 1e-3, "glow key stays track color");
                }
                HighlightEffect::Fire => {
                    assert!(
                        body.color.r > body.color.b + 0.35 && body.color.r >= body.color.g,
                        "fire body is ember/orange: {:?}",
                        body.color
                    );
                    let key = quads
                        .iter()
                        .find(|q| q.kind == QuadKind::KeyboardWhite
                            && q.x >= c4_left - 1.0
                            && q.x + q.width <= c4_left + white_w + 1.0)
                        .expect("C4 key");
                    assert!(key.color.r > key.color.b + 0.25, "fire key burns: {:?}", key.color);
                    let glow_count = quads
                        .iter()
                        .filter(|q| q.kind == QuadKind::NoteGlow)
                        .count();
                    assert!(glow_count >= 6, "fire adds core, tongues, embers: {glow_count}");
                }
                HighlightEffect::Sparkle => {
                    assert!(
                        body.color.r > base.r && body.color.g >= base.g,
                        "sparkle brightens toward warm white: {:?}",
                        body.color
                    );
                    assert!(
                        quads.iter().any(|q| q.kind == QuadKind::NoteGlow),
                        "sparkle adds twinkle quads"
                    );
                }
                HighlightEffect::Rainbow => {
                    assert_ne!(body.color, base);
                    assert!(
                        (body.color.r - base.r).abs()
                            + (body.color.g - base.g).abs()
                            + (body.color.b - base.b).abs()
                            > 0.3,
                        "rainbow replaces the mint body: {:?}",
                        body.color
                    );
                }
            }

            // Same time → same quads; later time animates the effect.
            let again = falling_quads(&ctx(&timeline, &config, 1.2));
            assert_eq!(quads, again, "{effect:?} must be deterministic");
            let later = falling_quads(&ctx(&timeline, &config, 1.26));
            let later_body = notes(&later)[0];
            if effect != HighlightEffect::Glow {
                assert_ne!(body.color, later_body.color, "{effect:?} must animate");
            }
        }
    }

    #[test]
    fn light_up_effects_leave_future_notes_untouched() {
        let timeline = timeline(vec![aligned_note(60, 1.0, 1.5, 0)]);
        let base = scoreline_core::Theme::default().track_color(0);
        // Before the onset the note is still falling: no effect dressing.
        let future = falling_quads(&ctx(&timeline, &effect_config(HighlightEffect::Fire), 0.5));
        let bodies = notes(&future);
        assert_eq!(bodies.len(), 1);
        assert!((bodies[0].color.r - base.r).abs() < 1e-4, "future note keeps track color");
        assert!(bodies[0].color.g > bodies[0].color.b, "still mint, not fire");
        assert!(
            future.iter().all(|q| q.kind != QuadKind::NoteGlow),
            "no fire dressing on future notes"
        );
    }

    #[test]
    fn rousseau_style_paints_transparent_concert_overlay_and_white_hot_bloom() {
        let timeline = timeline(vec![
            aligned_note(60, 1.0, 1.5, 0),
            aligned_note(48, 1.05, 1.5, 1),
        ]);
        let config = RenderConfig {
            falling_style: FallingStyle::Rousseau,
            ..RenderConfig::default()
        };
        let quads = falling_quads(&ctx(&timeline, &config, 1.2));

        // No opaque stage: the recording/background shows through behind
        // the notes and in the footer below the keys.
        assert!(
            !quads.iter().any(|q| q.x <= 0.0
                && q.y <= 0.0
                && q.x + q.width >= CANVAS.0
                && q.y + q.height >= CANVAS.1),
            "Rousseau must not paint a full-frame backdrop"
        );
        assert!(
            !quads.iter().any(|q| q.x <= 1.0 && q.y <= 1.0),
            "top-left stage corner stays transparent: {:?}",
            quads
                .iter()
                .filter(|q| q.x <= 1.0 && q.y <= 1.0)
                .collect::<Vec<_>>()
        );

        // Tall, dim lavender console keys — not the classic ivory keybed.
        let white = keys(&quads, QuadKind::KeyboardWhite);
        let black = keys(&quads, QuadKind::KeyboardBlack);
        assert_eq!(white.len(), 52);
        assert_eq!(black.len(), 36);
        for key in &white {
            assert_eq!(key.look.shape, QuadShape::Rounded, "rounded key: {key:?}");
            assert!(key.color.r < 0.6 && key.color.b > key.color.r, "dim cool key: {key:?}");
        }
        let key_top = white.iter().map(|k| k.y).fold(f32::INFINITY, f32::min);
        let kb_h = white[0].height;
        assert!(
            (kb_h / (CANVAS.0 / 52.0) - 7.0).abs() < 0.01,
            "Rousseau keys stay about seven times taller than wide: {kb_h}"
        );
        let key_bottom = key_top + kb_h;
        assert!(key_bottom < CANVAS.1 - 10.0, "clear footer below the keys");

        // Notes rest just above the keybed as rounded bars in the selected
        // track color, blended toward the active color while sounding.
        let mint = config.theme.track_color(0);
        let sounding_tint = mint.lerp(config.theme.active_color, ACTIVE_GLOW);
        let bodies = notes(&quads);
        assert_eq!(bodies.len(), 2);
        for body in &bodies {
            assert_eq!(body.look.shape, QuadShape::Rounded);
            assert!((body.look.corner - 0.30).abs() < 1e-4);
            assert!(body.look.gradient > 0.3, "bar frosts from dark to light");
            assert!(bottom(body) <= key_top - 2.0, "note stops above the strike line");
            assert!((body.color.r - sounding_tint.r).abs() < 1e-4, "track color r: {body:?}");
            assert!((body.color.g - sounding_tint.g).abs() < 1e-4, "track color g: {body:?}");
            assert!((body.color.b - sounding_tint.b).abs() < 1e-4, "track color b: {body:?}");
            assert!((body.color.a - 0.854).abs() < 1e-3, "0.7 opacity × 1.22 bar boost");
        }

        // Pressed keys stay inside the keybed (never spill into the footer)
        // and light up in the selected color with a bright crown.
        let lit_round: Vec<&NoteQuad> = quads
            .iter()
            .filter(|q| q.kind == QuadKind::KeyLit && q.look.shape == QuadShape::Rounded)
            .collect();
        let caps: Vec<&&NoteQuad> = lit_round.iter().filter(|q| q.color.a > 0.9).collect();
        assert_eq!(caps.len(), 2, "lit key caps drawn");
        for cap in &caps {
            assert!(bottom(cap) <= key_bottom + 0.02, "lit cap inside keybed: {cap:?}");
            assert!((cap.color.r - mint.r).abs() < 1e-4, "lit key uses track color: {cap:?}");
            assert!((cap.color.g - mint.g).abs() < 1e-4, "lit key uses track color: {cap:?}");
            assert!((cap.color.b - mint.b).abs() < 1e-4, "lit key uses track color: {cap:?}");
        }
        let glows: Vec<&NoteQuad> = keys(&quads, QuadKind::NoteGlow);
        assert!(glows.len() >= 12, "bloom layers for both sounding notes");
        assert!(
            glows.iter().any(|q| q.look.shape == QuadShape::Glow
                && q.color.r > 0.98
                && q.color.g > 0.98
                && q.color.a > 0.5),
            "white-hot bloom cores present"
        );
        assert!(
            glows.iter().any(|q| q.look.shape == QuadShape::Glow
                && (q.color.r - mint.r).abs() < 1e-4
                && (q.color.g - mint.g).abs() < 1e-4
                && (q.color.b - mint.b).abs() < 1e-4
                && q.color.a > 0.2),
            "bloom haze carries the selected track color"
        );
        let sparks = keys(&quads, QuadKind::Spark);
        assert!(sparks.len() > 100, "drifting sparks: {}", sparks.len());
        assert!(sparks.iter().any(|s| s.look.shape == QuadShape::Rounded && s.look.corner == 0.5));
        assert!(sparks.iter().any(|s| s.look.shape == QuadShape::Glow), "spark halos");
        assert!(!keys(&quads, QuadKind::LaneGuide).is_empty());
        assert!(!guides(&quads).is_empty(), "pale strike line drawn by default");

        // Same instant is deterministic; later time animates the dressing.
        assert_eq!(quads, falling_quads(&ctx(&timeline, &config, 1.2)));
        let later = falling_quads(&ctx(&timeline, &config, 1.26));
        assert_ne!(quads, later, "sparks and bloom animate");

        // Future notes fall in the selected track color and carry no bloom
        // or sparks yet.
        let future = falling_quads(&ctx(&timeline, &config, 0.5));
        let future_bodies = notes(&future);
        assert_eq!(future_bodies.len(), 2);
        for body in &future_bodies {
            assert!((body.color.r - mint.r).abs() < 1e-4, "future bar r: {body:?}");
            assert!((body.color.g - mint.g).abs() < 1e-4, "future bar g: {body:?}");
            assert!((body.color.b - mint.b).abs() < 1e-4, "future bar b: {body:?}");
        }
        assert!(future.iter().all(|q| q.kind != QuadKind::Spark && q.kind != QuadKind::KeyLit));

        // The strike line obeys the same toggle as the other styles.
        let hidden = RenderConfig {
            theme: scoreline_core::Theme {
                show_line: false,
                ..config.theme.clone()
            },
            ..config.clone()
        };
        let no_line = falling_quads(&ctx(&timeline, &hidden, 1.2));
        assert!(guides(&no_line).is_empty());
        assert_eq!(keys(&no_line, QuadKind::KeyboardWhite).len(), 52);

        // Highlight effects recolor Rousseau's bars and glows.
        let fire = RenderConfig {
            theme: scoreline_core::Theme {
                highlight_effect: HighlightEffect::Fire,
                ..config.theme.clone()
            },
            ..config.clone()
        };
        let fire_quads = falling_quads(&ctx(&timeline, &fire, 1.2));
        let fire_body = notes(&fire_quads)[0];
        assert!(fire_body.color.r > fire_body.color.b + 0.3, "fire body warm: {fire_body:?}");
        let rainbow = RenderConfig {
            theme: scoreline_core::Theme {
                highlight_effect: HighlightEffect::Rainbow,
                ..config.theme.clone()
            },
            ..config.clone()
        };
        let rainbow_quads = falling_quads(&ctx(&timeline, &rainbow, 1.2));
        assert_ne!(notes(&rainbow_quads)[0].color, quads_body_color(&quads));
    }

    #[test]
    fn rousseau_style_follows_track_and_hand_colors() {
        let timeline = timeline(vec![
            aligned_note(60, 1.0, 1.5, 0),
            aligned_note(48, 1.0, 1.5, 1),
        ]);
        let red = Color::rgb(0.95, 0.25, 0.15);
        let blue = Color::rgb(0.15, 0.35, 0.95);
        let green = Color::rgb(0.10, 0.85, 0.35);
        let purple = Color::rgb(0.65, 0.20, 0.90);
        let close = |a: Color, b: Color| {
            (a.r - b.r).abs() < 1e-4
                && (a.g - b.g).abs() < 1e-4
                && (a.b - b.b).abs() < 1e-4
        };
        let config = RenderConfig {
            falling_style: FallingStyle::Rousseau,
            theme: scoreline_core::Theme {
                note_colors: vec![red, blue],
                right_hand_color: green,
                left_hand_color: purple,
                falling_hand_colors: false,
                ..scoreline_core::Theme::default()
            },
            ..RenderConfig::default()
        };

        // Hand colors off: each track falls and lights in its track color.
        let future = falling_quads(&ctx(&timeline, &config, 0.5));
        let future_bodies = notes(&future);
        assert_eq!(future_bodies.len(), 2);
        assert!(close(future_bodies[0].color, red), "track 1 future bar: {:?}", future_bodies[0]);
        assert!(close(future_bodies[1].color, blue), "track 2 future bar: {:?}", future_bodies[1]);

        let sounding = falling_quads(&ctx(&timeline, &config, 1.2));
        let bodies = notes(&sounding);
        assert!(close(bodies[0].color, red.lerp(Color::WHITE, ACTIVE_GLOW)));
        assert!(close(bodies[1].color, blue.lerp(Color::WHITE, ACTIVE_GLOW)));
        let caps: Vec<&NoteQuad> = sounding
            .iter()
            .filter(|q| {
                q.kind == QuadKind::KeyLit
                    && q.look.shape == QuadShape::Rounded
                    && q.color.a > 0.9
            })
            .collect();
        // Caps are emitted low pitch to high: track 2 (pitch 48), then track 1 (60).
        assert_eq!(caps.len(), 2);
        assert!(close(caps[0].color, blue), "track 2 lit key: {:?}", caps[0]);
        assert!(close(caps[1].color, red), "track 1 lit key: {:?}", caps[1]);
        let glows = keys(&sounding, QuadKind::NoteGlow);
        assert!(glows.iter().any(|q| close(q.color, red)), "red bloom haze present");
        assert!(glows.iter().any(|q| close(q.color, blue)), "blue bloom haze present");

        // Hand colors on: staff 1 / track 0 is the right hand (green);
        // lower staves are the left hand (purple). Track colors no longer apply.
        let hands = RenderConfig {
            theme: scoreline_core::Theme {
                falling_hand_colors: true,
                ..config.theme.clone()
            },
            ..config.clone()
        };
        let future = falling_quads(&ctx(&timeline, &hands, 0.5));
        let future_bodies = notes(&future);
        assert!(close(future_bodies[0].color, green), "right-hand future bar: {:?}", future_bodies[0]);
        assert!(close(future_bodies[1].color, purple), "left-hand future bar: {:?}", future_bodies[1]);

        let sounding = falling_quads(&ctx(&timeline, &hands, 1.2));
        let bodies = notes(&sounding);
        assert!(close(bodies[0].color, green.lerp(Color::WHITE, ACTIVE_GLOW)));
        assert!(close(bodies[1].color, purple.lerp(Color::WHITE, ACTIVE_GLOW)));
        let caps: Vec<&NoteQuad> = sounding
            .iter()
            .filter(|q| {
                q.kind == QuadKind::KeyLit
                    && q.look.shape == QuadShape::Rounded
                    && q.color.a > 0.9
            })
            .collect();
        assert_eq!(caps.len(), 2);
        assert!(close(caps[0].color, purple), "left-hand lit key: {:?}", caps[0]);
        assert!(close(caps[1].color, green), "right-hand lit key: {:?}", caps[1]);
        let glows = keys(&sounding, QuadKind::NoteGlow);
        assert!(glows.iter().any(|q| close(q.color, green)), "right-hand bloom haze present");
        assert!(glows.iter().any(|q| close(q.color, purple)), "left-hand bloom haze present");
    }

    fn quads_body_color(quads: &[NoteQuad]) -> Color {
        notes(quads)[0].color
    }

    #[test]
    fn rousseau_style_stays_inside_portrait_and_subregions() {
        let portrait = (360.0_f32, 640.0_f32);
        let portrait_timeline = timeline(vec![aligned_note(60, 0.0, 1.0, 0)]);
        let config = RenderConfig {
            falling_style: FallingStyle::Rousseau,
            ..RenderConfig::default()
        };
        let context = StyleContext {
            timeline: &portrait_timeline,
            config: &config,
            canvas: portrait,
            now: 0.4,
        };
        let quads = falling_quads(&context);
        for quad in &quads {
            assert!(quad.x >= -1e-3 && quad.y >= -1e-3, "inside portrait: {quad:?}");
            assert!(
                quad.x + quad.width <= portrait.0 + 1e-3
                    && quad.y + quad.height <= portrait.1 + 1e-3,
                "inside portrait: {quad:?}"
            );
        }
        assert_eq!(keys(&quads, QuadKind::KeyboardWhite).len(), 52);
        assert!(!keys(&quads, QuadKind::Spark).is_empty());

        // Sub-region placement: every quad stays within the region.
        let sub = RenderConfig {
            falling_style: FallingStyle::Rousseau,
            position: Rect::new(0.5, 0.25, 0.5, 0.5),
            ..RenderConfig::default()
        };
        let context = StyleContext {
            timeline: &portrait_timeline,
            config: &sub,
            canvas: CANVAS,
            now: 0.4,
        };
        let region = context.region();
        for quad in falling_quads(&context) {
            assert!(quad.x >= region.x - 0.5, "x {quad:?}");
            assert!(quad.y >= region.y - 0.5, "y {quad:?}");
            assert!(quad.x + quad.width <= region.x + region.width + 0.5, "{quad:?}");
            assert!(quad.y + quad.height <= region.y + region.height + 0.5, "{quad:?}");
        }

        // Empty timeline: the guides and keyboard still render safely.
        let empty = timeline(vec![]);
        let empty_quads = falling_quads(&ctx(&empty, &config, 0.0));
        assert_eq!(keys(&empty_quads, QuadKind::KeyboardWhite).len(), 52);
        assert_eq!(keys(&empty_quads, QuadKind::KeyboardBlack).len(), 36);
        assert!(notes(&empty_quads).is_empty());
        assert!(empty_quads.iter().all(|q| q.width.is_finite() && q.height.is_finite()));
    }
}
