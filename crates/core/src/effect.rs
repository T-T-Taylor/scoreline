//! Deterministic light-up effect helpers shared by the falling-notes
//! layout and the sheet highlighter.
//!
//! Every helper is a pure function of audio time and a per-note seed, so
//! export frames and the browser preview show the same fire flicker,
//! sparkle twinkle, and rainbow sweep with no random state. The browser
//! mirrors these formulas in `frontend/src/lib/Editor.svelte`.
//!
//! `*_palette` variants quantize the time-varying color to a small fixed
//! set so sprite-cached sheet highlights stay bounded; the continuous
//! variants are used where each frame paints fresh quads.

use crate::config::{Color, HighlightEffect};

/// Deep ember at the base of a flame.
pub const FIRE_EMBER: Color = Color::rgb(0.58, 0.09, 0.02);
/// Main orange flame body.
pub const FIRE_FLAME: Color = Color::rgb(1.0, 0.32, 0.04);
/// Hot amber flame.
pub const FIRE_AMBER: Color = Color::rgb(1.0, 0.64, 0.12);
/// White-gold flame core / sparks.
pub const FIRE_GOLD: Color = Color::rgb(1.0, 0.88, 0.50);
/// Warm white used by the sparkle effect.
pub const SPARKLE_WARM: Color = Color::rgb(1.0, 0.95, 0.72);

/// Deterministic per-note seed from two scalars (e.g. onset + pitch).
/// Mirrored by `effectSeed` in the browser preview.
pub fn effect_seed(a: f64, b: f64) -> f64 {
    (a * 2.173 + b * 4.319).rem_euclid(11.0)
}

/// Smooth deterministic flicker in `0.0..=1.0` (a sum of three
/// incommensurate sines, so it never repeats on a short loop).
pub fn flicker(now: f64, seed: f64) -> f32 {
    let t = now as f32;
    let s = seed as f32;
    let v = 0.5
        + 0.24 * (t * 11.3 + s * 2.17).sin()
        + 0.16 * (t * 17.7 + s * 4.31).sin()
        + 0.10 * (t * 29.1 + s * 7.73).sin();
    v.clamp(0.0, 1.0)
}

/// Continuous flame color: ember → orange → amber → white-gold as the
/// flicker rises.
pub fn fire_color(now: f64, seed: f64) -> Color {
    let f = flicker(now, seed);
    if f < 0.35 {
        FIRE_EMBER.lerp(FIRE_FLAME, f / 0.35)
    } else if f < 0.7 {
        FIRE_FLAME.lerp(FIRE_AMBER, (f - 0.35) / 0.35)
    } else {
        FIRE_AMBER.lerp(FIRE_GOLD, (f - 0.7) / 0.3)
    }
}

/// Quantized four-step flame palette for cached sprite tints.
pub fn fire_palette(now: f64, seed: f64) -> Color {
    let index = ((flicker(now, seed) * 3.999) as usize).min(3);
    [FIRE_EMBER, FIRE_FLAME, FIRE_AMBER, FIRE_GOLD][index]
}

/// Continuous sparkle color: the sounding color blended toward warm
/// white as the twinkle peaks.
pub fn sparkle_color(base: Color, active: Color, now: f64, seed: f64) -> Color {
    let glow = base.lerp(active, 0.35);
    let f = flicker(now, seed);
    glow.lerp(SPARKLE_WARM, 0.25 + 0.65 * f)
}

/// Quantized four-step sparkle palette for cached sprite tints.
pub fn sparkle_palette(base: Color, active: Color, now: f64, seed: f64) -> Color {
    let index = ((flicker(now, seed) * 3.999) as usize).min(3);
    let glow = base.lerp(active, 0.35);
    const AMOUNTS: [f32; 4] = [0.25, 0.45, 0.65, 0.85];
    glow.lerp(SPARKLE_WARM, AMOUNTS[index])
}

/// Continuous hue-cycling rainbow color.
pub fn rainbow_color(now: f64, seed: f64) -> Color {
    let hue = (now * 0.42 + seed * 0.091).rem_euclid(1.0) as f32;
    hsv_color(hue, 0.85, 1.0)
}

/// Quantized 24-step hue wheel for cached sprite tints.
pub fn rainbow_palette(now: f64, seed: f64) -> Color {
    const STEPS: f64 = 24.0;
    let hue = ((now * 0.42 + seed * 0.091).rem_euclid(1.0) * STEPS).floor() / STEPS;
    hsv_color(hue as f32, 0.85, 1.0)
}

/// HSV (`h` in turns, `s`/`v` 0–1) to straight-alpha RGB.
pub fn hsv_color(h: f32, s: f32, v: f32) -> Color {
    let h = h.rem_euclid(1.0) * 6.0;
    let sector = h.floor() as i32;
    let f = h - sector as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    let (r, g, b) = match sector.rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    Color::rgb(r, g, b)
}

/// Effect tint for a lit element (sounding note, pressed key, or
/// highlighted sheet head). `Glow` returns the base color unchanged;
/// callers that blend toward the active color for glow do that
/// themselves so keys and sheet heads keep their track color.
///
/// `quantized` picks the bounded `*_palette` variants for sprite-cached
/// browser sheet highlights.
pub fn highlight_tint(
    effect: HighlightEffect,
    base: Color,
    active: Color,
    now: f64,
    seed: f64,
    quantized: bool,
) -> Color {
    match effect {
        HighlightEffect::Glow => base,
        HighlightEffect::Fire => {
            if quantized {
                fire_palette(now, seed)
            } else {
                fire_color(now, seed)
            }
        }
        HighlightEffect::Sparkle => {
            if quantized {
                sparkle_palette(base, active, now, seed)
            } else {
                sparkle_color(base, active, now, seed)
            }
        }
        HighlightEffect::Rainbow => {
            if quantized {
                rainbow_palette(now, seed)
            } else {
                rainbow_color(now, seed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flicker_stays_in_range_and_moves_with_time() {
        let mut min = f32::INFINITY;
        let mut max = f32::NEG_INFINITY;
        for step in 0..200 {
            let t = step as f64 * 0.037;
            let v = flicker(t, 3.17);
            assert!((0.0..=1.0).contains(&v), "flicker out of range: {v}");
            min = min.min(v);
            max = max.max(v);
        }
        assert!(max - min > 0.4, "flicker should animate, span {min}..{max}");
    }

    #[test]
    fn fire_and_rainbow_change_over_time_deterministically() {
        let a = fire_color(1.0, 2.0);
        let b = fire_color(1.13, 2.0);
        assert_eq!(fire_color(1.0, 2.0), a, "pure function");
        assert!(
            (a.r - b.r).abs() + (a.g - b.g).abs() + (a.b - b.b).abs() > 0.01,
            "fire animates"
        );
        assert!(a.r >= a.g && a.g >= a.b, "fire stays warm: {a:?}");
        let r1 = rainbow_color(0.0, 0.0);
        let r2 = rainbow_color(0.7, 0.0);
        assert!((r1.r - r2.r).abs() + (r1.g - r2.g).abs() + (r1.b - r2.b).abs() > 0.2);
    }

    #[test]
    fn palette_tints_have_few_distinct_values() {
        let mut seen = Vec::new();
        for step in 0..300 {
            let color = fire_palette(step as f64 * 0.05, 1.3);
            let hex = color.to_hex();
            if !seen.contains(&hex) {
                seen.push(hex);
            }
        }
        assert_eq!(seen.len(), 4, "four fire palette colors: {seen:?}");
        let mut seen = Vec::new();
        for step in 0..900 {
            let color = rainbow_palette(step as f64 * 0.05, 0.0);
            let hex = color.to_hex();
            if !seen.contains(&hex) {
                seen.push(hex);
            }
        }
        assert!(seen.len() <= 24, "bounded rainbow wheel: {}", seen.len());
    }

    #[test]
    fn highlight_tint_routes_each_effect() {
        let base = Color::rgb(0.25, 0.82, 0.65);
        let active = Color::WHITE;
        let glow = highlight_tint(HighlightEffect::Glow, base, active, 1.0, 0.5, false);
        assert_eq!(glow, base, "glow leaves the base color to the caller");
        let fire = highlight_tint(HighlightEffect::Fire, base, active, 1.0, 0.5, false);
        assert!(fire.r > fire.b, "fire is warm: {fire:?}");
        let sparkle = highlight_tint(HighlightEffect::Sparkle, base, active, 1.0, 0.5, false);
        assert!(sparkle.r > base.r, "sparkle brightens toward warm white");
        let rainbow = highlight_tint(HighlightEffect::Rainbow, base, active, 1.0, 0.5, false);
        assert_ne!(rainbow, base);
    }
}
