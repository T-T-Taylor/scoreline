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
/// the renderer paints all quads the same way.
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
    /// Soft halo behind a note bar (neon variant).
    NoteGlow,
    /// A note's un-played (future) or sounding body.
    NoteBody,
    /// Faint octave lane guide in the falling area.
    LaneGuide,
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
/// variants (`classic`, `neon`, `minimal`) restyle the keybed, note bars
/// and guides; `theme.show_line` toggles the strike line independently.
///
/// Notes already scrolled out of the region are omitted; partially visible
/// notes are clipped to the region.
pub fn falling_quads(ctx: &StyleContext) -> Vec<NoteQuad> {
    let region = ctx.region();
    if region.width <= 0.0 || region.height <= 0.0 {
        return Vec::new();
    }
    let style = ctx.config.falling_style;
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
        });

        let gap = match style {
            FallingStyle::Classic => (white_w * 0.045).clamp(0.0, 1.5),
            FallingStyle::Neon => (white_w * 0.06).clamp(0.6, 1.8),
            FallingStyle::Minimal => (white_w * 0.03).clamp(0.0, 1.0),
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
            };
            quads.push(NoteQuad {
                x: ix,
                y: iy,
                width: iw,
                height: ih,
                color: fill,
                kind: QuadKind::KeyboardWhite,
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
                });
                quads.push(NoteQuad {
                    x: region.x,
                    y: key_top - 1.5,
                    width: region.width,
                    height: 3.0,
                    color: theme.grid_color,
                    kind: QuadKind::Guide,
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
                });
            }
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
        for style in [FallingStyle::Classic, FallingStyle::Neon, FallingStyle::Minimal] {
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
            signatures.push((quads.len(), bodies[0].width, quads[0].color));
        }
        // Each variant differs visibly.
        assert_ne!(signatures[0], signatures[1]);
        assert_ne!(signatures[1], signatures[2]);
        assert_ne!(signatures[0], signatures[2]);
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
}
