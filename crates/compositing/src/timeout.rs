//! Teaser timeout: fade the visualization out after a set time and show
//! custom promo text in its place.
//!
//! Pure CPU and deterministic. The same timing and text layout constants
//! drive the browser preview (`Editor.svelte`), so what the artist sees
//! while scrubbing is what the export renders.
//!
//! Timing contract: once the output timeline passes `timeout_sec`, the
//! visualization fades out over [`TIMEOUT_FADE_SECONDS`] while the text
//! fades in (starting a little later so the message reads clearly as
//! the notes disappear). The recording's video and audio keep playing.

use ab_glyph::{point, Font, FontRef, Glyph, PxScale, ScaleFont};
use scoreline_core::{Color, TimeoutTextStyle, TIMEOUT_TEXT_SCALE_MAX, TIMEOUT_TEXT_SCALE_MIN};

/// Seconds the visualization takes to fade out after the timeout starts.
pub const TIMEOUT_FADE_SECONDS: f32 = 1.5;

/// Fraction of the fade window that passes before the promo text starts
/// fading in.
const TEXT_START_FRACTION: f32 = 0.35;

/// Embedded sans fonts: DejaVu Sans Bold and DejaVu Sans, Bitstream
/// Vera license (see `assets/DejaVuSans-Bold.LICENSE.txt` and
/// `assets/DejaVuSans.LICENSE.txt`).
const FONT_BOLD_BYTES: &[u8] = include_bytes!("../assets/DejaVuSans-Bold.ttf");
const FONT_REGULAR_BYTES: &[u8] = include_bytes!("../assets/DejaVuSans.ttf");

/// Synthetic oblique slant: horizontal shift per pixel above the baseline.
const ITALIC_SLANT: f32 = 0.2;

fn font_bytes(style: TimeoutTextStyle) -> &'static [u8] {
    if style.is_bold() {
        FONT_BOLD_BYTES
    } else {
        FONT_REGULAR_BYTES
    }
}

// Layout constants — mirrored in `frontend/src/lib/Editor.svelte`.
const FONT_HEIGHT_FRACTION: f32 = 0.058;
const FONT_MAX: f32 = 88.0;
const FONT_MIN_INITIAL: f32 = 16.0;
const FONT_MIN_SHRUNK: f32 = 10.0;
const LINE_HEIGHT_MULT: f32 = 1.25;
const PAD_X_MULT: f32 = 0.7;
const PAD_Y_MULT: f32 = 0.55;
const MAX_TEXT_WIDTH_FRACTION: f32 = 0.80;
const MAX_CARD_WIDTH_FRACTION: f32 = 0.94;
const MAX_CARD_HEIGHT_FRACTION: f32 = 0.86;
const SHRINK_STEP: f32 = 0.86;
const CARD_RADIUS_MULT: f32 = 0.35;
const CARD_COLOR: (u8, u8, u8) = (10, 10, 14);
const CARD_ALPHA: f32 = 0.62;

/// How much of the visualization and promo text to draw at one instant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeoutPhase {
    /// Opacity multiplier for the note/sheet visualization (1 → 0).
    pub overlay_alpha: f32,
    /// Opacity of the promo text/card (0 → 1).
    pub text_alpha: f32,
}

impl Default for TimeoutPhase {
    fn default() -> Self {
        Self { overlay_alpha: 1.0, text_alpha: 0.0 }
    }
}

fn smoothstep(p: f32) -> f32 {
    let p = p.clamp(0.0, 1.0);
    p * p * (3.0 - 2.0 * p)
}

/// Evaluates the timeout fade at `now` (output-timeline seconds).
///
/// `None` (or a negative/non-finite timeout) leaves the visualization
/// fully opaque and never shows text.
pub fn timeout_phase(now: f64, timeout_sec: Option<f32>) -> TimeoutPhase {
    let Some(timeout) = timeout_sec else {
        return TimeoutPhase::default();
    };
    if !timeout.is_finite() || timeout < 0.0 || !now.is_finite() {
        return TimeoutPhase::default();
    }
    let elapsed = now - f64::from(timeout);
    if elapsed <= 0.0 {
        return TimeoutPhase::default();
    }
    let p = (elapsed / f64::from(TIMEOUT_FADE_SECONDS)).clamp(0.0, 1.0) as f32;
    let overlay_alpha = 1.0 - smoothstep(p);
    let text_p = ((p - TEXT_START_FRACTION) / (1.0 - TEXT_START_FRACTION)).clamp(0.0, 1.0);
    TimeoutPhase {
        overlay_alpha,
        text_alpha: smoothstep(text_p),
    }
}

struct LineLayout {
    text: String,
    width: f32,
}

struct TextLayout {
    font_size: f32,
    line_height: f32,
    pad_y: f32,
    lines: Vec<LineLayout>,
    card: (f32, f32, f32, f32),
    radius: f32,
}

/// Normalizes line endings and runs of whitespace, trims the whole text,
/// and splits explicit paragraphs. Empty lines inside the text survive as
/// spacing.
fn normalize_paragraphs(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split('\n')
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

fn measure_line(font: &FontRef<'_>, text: &str, font_size: f32) -> f32 {
    let scaled = font.as_scaled(PxScale::from(font_size));
    let mut width = 0.0_f32;
    let mut previous: Option<ab_glyph::GlyphId> = None;
    for ch in text.chars() {
        let id = font.glyph_id(ch);
        if let Some(prev) = previous {
            width += scaled.kern(prev, id);
        }
        width += scaled.h_advance(id);
        previous = Some(id);
    }
    width
}

fn wrap_lines(
    font: &FontRef<'_>,
    paragraphs: &[String],
    font_size: f32,
    max_width: f32,
) -> Vec<LineLayout> {
    let mut lines = Vec::new();
    for paragraph in paragraphs {
        if paragraph.is_empty() {
            lines.push(LineLayout { text: String::new(), width: 0.0 });
            continue;
        }
        let mut current = String::new();
        for word in paragraph.split(' ') {
            if current.is_empty() {
                current.push_str(word);
                continue;
            }
            let candidate = format!("{current} {word}");
            if measure_line(font, &candidate, font_size) > max_width {
                let width = measure_line(font, &current, font_size);
                lines.push(LineLayout {
                    text: std::mem::take(&mut current),
                    width,
                });
                current.push_str(word);
            } else {
                current = candidate;
            }
        }
        if !current.is_empty() {
            let width = measure_line(font, &current, font_size);
            lines.push(LineLayout { text: current, width });
        }
    }
    lines
}

/// Places one card axis at the requested normalized centre while keeping
/// the whole card inside the canvas. Oversized cards fall back to a
/// centered clip instead of pinning to the left/top edge.
fn placed_axis(canvas: f32, card: f32, center_norm: f32) -> f32 {
    let extent = canvas - card;
    if extent <= 0.0 {
        extent * 0.5
    } else {
        let center = if center_norm.is_finite() {
            center_norm.clamp(0.0, 1.0)
        } else {
            0.5
        };
        (center * canvas - card * 0.5).clamp(0.0, extent)
    }
}

fn layout_timeout_text(
    text: &str,
    canvas_w: f32,
    canvas_h: f32,
    scale: f32,
    style: TimeoutTextStyle,
    text_x: f32,
    text_y: f32,
) -> Option<TextLayout> {
    if canvas_w <= 0.0 || canvas_h <= 0.0 {
        return None;
    }
    let paragraphs = normalize_paragraphs(text);
    if paragraphs.is_empty() {
        return None;
    }
    let font = FontRef::try_from_slice(font_bytes(style)).ok()?;
    let max_text_width = canvas_w * MAX_TEXT_WIDTH_FRACTION;
    let max_card_width = canvas_w * MAX_CARD_WIDTH_FRACTION;
    let max_card_height = canvas_h * MAX_CARD_HEIGHT_FRACTION;
    let scale = if scale.is_finite() {
        scale.clamp(TIMEOUT_TEXT_SCALE_MIN, TIMEOUT_TEXT_SCALE_MAX)
    } else {
        1.0
    };
    let base_size = (canvas_h * FONT_HEIGHT_FRACTION).clamp(FONT_MIN_INITIAL, FONT_MAX);
    let mut font_size = (base_size * scale).max(1.0);

    for _ in 0..48 {
        let lines = wrap_lines(&font, &paragraphs, font_size, max_text_width);
        let line_height = font_size * LINE_HEIGHT_MULT;
        let pad_x = font_size * PAD_X_MULT;
        let pad_y = font_size * PAD_Y_MULT;
        let widest = lines
            .iter()
            .map(|line| line.width)
            .fold(0.0_f32, f32::max);
        let card_w = widest + pad_x * 2.0;
        let card_h = lines.len() as f32 * line_height + pad_y * 2.0;
        if (card_w <= max_card_width && card_h <= max_card_height)
            || font_size <= FONT_MIN_SHRUNK
        {
            let card_x = placed_axis(canvas_w, card_w, text_x);
            let card_y = placed_axis(canvas_h, card_h, text_y);
            let radius = (font_size * CARD_RADIUS_MULT)
                .min(card_w * 0.5)
                .min(card_h * 0.5);
            return Some(TextLayout {
                font_size,
                line_height,
                pad_y,
                lines,
                card: (card_x, card_y, card_w, card_h),
                radius,
            });
        }
        font_size = (font_size * SHRINK_STEP).max(FONT_MIN_SHRUNK);
    }
    None
}

/// Pre-rendered premultiplied RGBA overlay for the timeout text and its
/// rounded backing card, cropped to the card's bounding box.
///
/// Build once per output size, then [`TimeoutOverlay::draw`] it on each
/// frame with the phase's `text_alpha`.
#[derive(Debug, Clone)]
pub struct TimeoutOverlay {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    /// Premultiplied RGBA8 pixels for the bounding box, tight rows.
    pixels: Vec<u8>,
}

impl TimeoutOverlay {
    /// Lays out and rasterizes `text` for a `canvas`-sized frame. Returns
    /// `None` for empty text or a zero-sized canvas.
    ///
    /// `scale` multiplies the default font size (clamped to the
    /// supported 0.25–4.0 range); `style` picks bold/regular plus a
    /// synthetic oblique for italics; `color` tints the glyphs (default
    /// white). `position` is the card's normalized centre
    /// `(x, y)` inside the output frame (`(0.5, 0.5)` = centered).
    pub fn new(
        text: &str,
        canvas: (u32, u32),
        scale: f32,
        style: TimeoutTextStyle,
        color: Color,
        position: (f32, f32),
    ) -> Option<Self> {
        let (canvas_w, canvas_h) = canvas;
        if canvas_w == 0 || canvas_h == 0 {
            return None;
        }
        let layout = layout_timeout_text(
            text,
            canvas_w as f32,
            canvas_h as f32,
            scale,
            style,
            position.0,
            position.1,
        )?;
        let (cx, cy, cw, ch) = layout.card;
        // A 2 px margin covers the rounded-corner anti-aliasing.
        let min_x = (cx.floor() as i32 - 2).clamp(0, canvas_w as i32) as u32;
        let min_y = (cy.floor() as i32 - 2).clamp(0, canvas_h as i32) as u32;
        let max_x = ((cx + cw).ceil() as i32 + 2).clamp(0, canvas_w as i32) as u32;
        let max_y = ((cy + ch).ceil() as i32 + 2).clamp(0, canvas_h as i32) as u32;
        if max_x <= min_x || max_y <= min_y {
            return None;
        }
        let bw = max_x - min_x;
        let bh = max_y - min_y;
        let mut pixels = vec![0_u8; bw as usize * bh as usize * 4];

        // Rounded backing card.
        for row in 0..bh {
            let py = (min_y + row) as f32 + 0.5;
            for col in 0..bw {
                let px = (min_x + col) as f32 + 0.5;
                let coverage = rounded_rect_coverage(px, py, cx, cy, cw, ch, layout.radius);
                if coverage > 0.0 {
                    let offset = (row as usize * bw as usize + col as usize) * 4;
                    blend_premultiplied(
                        &mut pixels[offset..offset + 4],
                        CARD_COLOR.0,
                        CARD_COLOR.1,
                        CARD_COLOR.2,
                        coverage * CARD_ALPHA,
                    );
                }
            }
        }

        // Glyph ink, one line at a time, centered in the card.
        let font = FontRef::try_from_slice(font_bytes(style)).ok()?;
        let scale = PxScale::from(layout.font_size);
        let scaled = font.as_scaled(scale);
        let ascent = scaled.ascent();
        let descent = scaled.descent();
        let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let (text_r, text_g, text_b) = (to_u8(color.r), to_u8(color.g), to_u8(color.b));
        let text_opacity = color.a.clamp(0.0, 1.0);
        let italic = style.is_italic();
        let center_x = cx + cw * 0.5;
        for (line_index, line) in layout.lines.iter().enumerate() {
            if line.text.is_empty() {
                continue;
            }
            let line_center_y =
                cy + layout.pad_y + layout.line_height * (line_index as f32 + 0.5);
            let baseline = line_center_y + (ascent + descent) * 0.5;
            let mut caret_x = center_x - line.width * 0.5;
            let mut previous: Option<ab_glyph::GlyphId> = None;
            for ch in line.text.chars() {
                let id = font.glyph_id(ch);
                if let Some(prev) = previous {
                    caret_x += scaled.kern(prev, id);
                }
                let glyph: Glyph = id.with_scale_and_position(scale, point(caret_x, baseline));
                if let Some(outlined) = font.outline_glyph(glyph) {
                    let bounds = outlined.px_bounds();
                    outlined.draw(|gx, gy, coverage| {
                        let raw_x = bounds.min.x.floor() as i32 + gx as i32;
                        let y = bounds.min.y.floor() as i32 + gy as i32;
                        // Synthetic oblique: shear right above the baseline.
                        let x = if italic {
                            raw_x + ((baseline - (y as f32 + 0.5)) * ITALIC_SLANT).round() as i32
                        } else {
                            raw_x
                        };
                        if x < min_x as i32
                            || y < min_y as i32
                            || x >= max_x as i32
                            || y >= max_y as i32
                        {
                            return;
                        }
                        let a = coverage.clamp(0.0, 1.0);
                        if a <= 0.0 {
                            return;
                        }
                        let col = (x - min_x as i32) as usize;
                        let row = (y - min_y as i32) as usize;
                        let offset = (row * bw as usize + col) * 4;
                        blend_premultiplied(
                            &mut pixels[offset..offset + 4],
                            text_r,
                            text_g,
                            text_b,
                            a * text_opacity,
                        );
                    });
                }
                caret_x += scaled.h_advance(id);
                previous = Some(id);
            }
        }

        Some(Self {
            x: min_x,
            y: min_y,
            width: bw,
            height: bh,
            pixels,
        })
    }

    /// Blends the overlay onto an opaque RGBA frame at `alpha` (0–1).
    pub fn draw(&self, frame: &mut [u8], canvas: (u32, u32), alpha: f32) {
        let alpha = alpha.clamp(0.0, 1.0);
        if alpha <= 0.0 || self.width == 0 || self.height == 0 {
            return;
        }
        let (canvas_w, canvas_h) = (canvas.0 as usize, canvas.1 as usize);
        let frame_stride = canvas_w * 4;
        if frame.len() < frame_stride * canvas_h {
            return;
        }
        for row in 0..self.height as usize {
            let fy = self.y as usize + row;
            if fy >= canvas_h {
                break;
            }
            let frame_row = fy * frame_stride + self.x as usize * 4;
            let overlay_row = row * self.width as usize * 4;
            for col in 0..self.width as usize {
                let fx = self.x as usize + col;
                if fx >= canvas_w {
                    break;
                }
                let o = overlay_row + col * 4;
                let src_alpha8 = self.pixels[o + 3];
                if src_alpha8 == 0 {
                    continue;
                }
                let sa = (f32::from(src_alpha8) * alpha).round() as u32;
                if sa == 0 {
                    continue;
                }
                let f = frame_row + col * 4;
                let coverage = 255 - sa;
                for channel in 0..3 {
                    let src =
                        (f32::from(self.pixels[o + channel]) * alpha).round() as u32;
                    let base = u32::from(frame[f + channel]);
                    frame[f + channel] =
                        (src + (base * coverage + 127) / 255).min(255) as u8;
                }
                // The base video is opaque, so the result stays opaque.
                frame[f + 3] = 255;
            }
        }
    }
}

/// Convenience: build and draw the timeout overlay in one call.
pub fn draw_timeout_text(
    frame: &mut [u8],
    canvas: (u32, u32),
    text: &str,
    alpha: f32,
    scale: f32,
    style: TimeoutTextStyle,
    color: Color,
    position: (f32, f32),
) {
    if let Some(overlay) = TimeoutOverlay::new(text, canvas, scale, style, color, position) {
        overlay.draw(frame, canvas, alpha);
    }
}

/// Scales a premultiplied RGBA8 overlay by `alpha` (0–1), fading the
/// whole overlay uniformly (used for the falling-notes GPU overlay).
pub fn fade_premultiplied(overlay: &mut [u8], alpha: f32) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha >= 1.0 {
        return;
    }
    if alpha <= 0.0 {
        overlay.fill(0);
        return;
    }
    for px in overlay.chunks_exact_mut(4) {
        for channel in px {
            *channel = (f32::from(*channel) * alpha).round() as u8;
        }
    }
}

/// Cross-fades `frame` (already painted with the visualization) back
/// toward `before` (the same frame without it) by `alpha` (0–1). Used
/// for the sheet band, whose paper/ink/playhead draw directly onto the
/// video frame.
pub fn fade_toward(frame: &mut [u8], before: &[u8], alpha: f32) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha >= 1.0 {
        return;
    }
    for (px, original) in frame
        .chunks_exact_mut(4)
        .zip(before.chunks_exact(4))
    {
        if alpha <= 0.0 {
            px.copy_from_slice(original);
            continue;
        }
        for channel in 0..4 {
            let a = f32::from(original[channel]);
            let b = f32::from(px[channel]);
            px[channel] = (a + (b - a) * alpha).round() as u8;
        }
    }
}

/// Anti-aliased coverage (0–1) for the point `(px, py)` inside a rounded
/// rectangle whose top-left is `(x, y)` with size `(w, h)` and corner
/// radius `r`.
fn rounded_rect_coverage(
    px: f32,
    py: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
) -> f32 {
    let half_w = w * 0.5;
    let half_h = h * 0.5;
    let cx = x + half_w;
    let cy = y + half_h;
    let dx = ((px - cx).abs() - (half_w - r)).max(0.0);
    let dy = ((py - cy).abs() - (half_h - r)).max(0.0);
    let distance = (dx * dx + dy * dy).sqrt() - r;
    (0.5 - distance).clamp(0.0, 1.0)
}

/// Source-over blend of a straight color at `alpha` onto a premultiplied
/// RGBA pixel.
fn blend_premultiplied(pixel: &mut [u8], r: u8, g: u8, b: u8, alpha: f32) {
    let sa = alpha.clamp(0.0, 1.0);
    if sa <= 0.0 {
        return;
    }
    let inv = 1.0 - sa;
    for (channel, src) in [r, g, b].into_iter().enumerate() {
        let out = f32::from(src) * sa + f32::from(pixel[channel]) * inv;
        pixel[channel] = out.round().clamp(0.0, 255.0) as u8;
    }
    pixel[3] = (sa * 255.0 + f32::from(pixel[3]) * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_is_disabled_by_default() {
        assert_eq!(timeout_phase(0.0, None), TimeoutPhase::default());
        assert_eq!(timeout_phase(100.0, None), TimeoutPhase::default());
        assert_eq!(timeout_phase(100.0, Some(-1.0)), TimeoutPhase::default());
        assert_eq!(
            timeout_phase(100.0, Some(f32::NAN)),
            TimeoutPhase::default()
        );
    }

    #[test]
    fn timeout_fades_notes_out_and_text_in() {
        // Before / at the timeout: untouched notes, no text.
        assert_eq!(timeout_phase(29.9, Some(30.0)), TimeoutPhase::default());
        assert_eq!(timeout_phase(30.0, Some(30.0)), TimeoutPhase::default());

        // Mid-fade (p = 0.5): smoothstep(0.5) = 0.5, text has begun.
        let mid = timeout_phase(30.75, Some(30.0));
        assert!((mid.overlay_alpha - 0.5).abs() < 1e-5, "got {mid:?}");
        assert!(mid.text_alpha > 0.0 && mid.text_alpha < 0.5, "got {mid:?}");

        // Text starts a little after the fade begins.
        let early = timeout_phase(30.2, Some(30.0));
        assert!(early.overlay_alpha < 1.0);
        assert_eq!(early.text_alpha, 0.0);

        // Fade window over: notes gone, text fully visible.
        let done = timeout_phase(31.5, Some(30.0));
        assert_eq!(done.overlay_alpha, 0.0);
        assert_eq!(done.text_alpha, 1.0);
        let later = timeout_phase(60.0, Some(30.0));
        assert_eq!(later.overlay_alpha, 0.0);
        assert_eq!(later.text_alpha, 1.0);
    }

    #[test]
    fn text_layout_wraps_and_stays_in_the_frame() {
        let layout = layout_timeout_text(
            "The rest of the sheet music is available at tonioli.com",
            1920.0,
            1080.0,
            1.0,
            TimeoutTextStyle::Bold,
            0.5,
            0.5,
        )
        .expect("layout");
        assert!(!layout.lines.is_empty());
        assert!(
            layout.lines.len() >= 2,
            "a long promo line wraps instead of overflowing: {:?}",
            layout.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
        let (x, y, w, h) = layout.card;
        assert!(x >= 0.0 && y >= 0.0);
        assert!((x + w) <= 1920.0 + 1e-3);
        assert!((y + h) <= 1080.0 + 1e-3);
        for line in &layout.lines {
            assert!(line.width <= 1920.0 * MAX_TEXT_WIDTH_FRACTION + 1e-3);
        }
    }

    #[test]
    fn text_layout_keeps_explicit_lines_and_skips_empty_text() {
        assert!(
            layout_timeout_text(
                "   \n  ",
                640.0,
                360.0,
                1.0,
                TimeoutTextStyle::Bold,
                0.5,
                0.5,
            )
            .is_none()
        );
        let layout = layout_timeout_text(
            "First line\nSecond line",
            1280.0,
            720.0,
            1.0,
            TimeoutTextStyle::Bold,
            0.5,
            0.5,
        )
        .expect("layout");
        let texts: Vec<&str> = layout.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["First line", "Second line"]);
    }

    #[test]
    fn overlay_draws_card_and_white_text_on_dark_frame() {
        let canvas = (320, 180);
        let mut frame = vec![0_u8; 320 * 180 * 4];
        for pixel in frame.as_chunks_mut::<4>().0 {
            *pixel = [20, 50, 90, 255];
        }
        let overlay = TimeoutOverlay::new(
            "More at example.com",
            canvas,
            1.0,
            TimeoutTextStyle::Bold,
            Color::WHITE,
            (0.5, 0.5),
        )
        .expect("overlay");
        overlay.draw(&mut frame, canvas, 1.0);

        // Corners stay untouched video.
        let corner = &frame[..4];
        assert_eq!(corner, &[20, 50, 90, 255]);
        // Somewhere in the middle there is bright glyph ink and the card
        // darkened the video behind it.
        let mut bright = 0;
        let mut darkened = 0;
        for (index, pixel) in frame.chunks_exact(4).enumerate() {
            let x = index % 320;
            let y = index / 320;
            if !(60..260).contains(&x) || !(40..140).contains(&y) {
                continue;
            }
            if pixel[0] > 190 && pixel[1] > 190 && pixel[2] > 190 {
                bright += 1;
            }
            if pixel[2] < 70 && pixel[0] < 18 && pixel[1] < 30 {
                darkened += 1;
            }
        }
        assert!(bright > 30, "expected white text pixels, got {bright}");
        assert!(darkened > 100, "expected the dark card, got {darkened}");

        // At zero alpha the overlay is a no-op.
        let mut untouched = vec![0_u8; 320 * 180 * 4];
        for pixel in untouched.as_chunks_mut::<4>().0 {
            *pixel = [20, 50, 90, 255];
        }
        overlay.draw(&mut untouched, canvas, 0.0);
        assert!(untouched.chunks_exact(4).all(|p| p == [20, 50, 90, 255]));
    }

    #[test]
    fn text_scale_style_and_color_are_applied() {
        let normal = layout_timeout_text(
            "Promo",
            1920.0,
            1080.0,
            1.0,
            TimeoutTextStyle::Bold,
            0.5,
            0.5,
        )
        .expect("normal layout");
        let big = layout_timeout_text(
            "Promo",
            1920.0,
            1080.0,
            2.0,
            TimeoutTextStyle::Regular,
            0.5,
            0.5,
        )
        .expect("big layout");
        assert!(
            (big.font_size - normal.font_size * 2.0).abs() < 1e-3,
            "2x scale doubles the base font size: {} vs {}",
            normal.font_size,
            big.font_size
        );
        assert!(big.card.2 <= 1920.0 && big.card.3 <= 1080.0);

        let canvas = (320, 180);
        let mut red_frame = vec![0_u8; 320 * 180 * 4];
        for pixel in red_frame.as_chunks_mut::<4>().0 {
            *pixel = [20, 50, 90, 255];
        }
        let red_overlay = TimeoutOverlay::new(
            "Promo",
            canvas,
            1.5,
            TimeoutTextStyle::Italic,
            Color::from_hex("#FF0000").unwrap(),
            (0.5, 0.5),
        )
        .expect("red italic overlay");
        red_overlay.draw(&mut red_frame, canvas, 1.0);
        let mut red_pixels = 0;
        for pixel in red_frame.chunks_exact(4) {
            if pixel[0] > 180 && pixel[1] < 80 && pixel[2] < 80 {
                red_pixels += 1;
            }
        }
        assert!(red_pixels > 20, "expected red italic text pixels, got {red_pixels}");

        // Every style renders non-empty ink; italic output differs from
        // its upright counterpart.
        let render = |style: TimeoutTextStyle| {
            let mut frame = vec![15_u8; 320 * 180 * 4];
            for pixel in frame.as_chunks_mut::<4>().0 {
                *pixel = [20, 50, 90, 255];
            }
            let overlay =
                TimeoutOverlay::new("Slanted", canvas, 1.0, style, Color::WHITE, (0.5, 0.5))
                    .unwrap();
            overlay.draw(&mut frame, canvas, 1.0);
            frame
        };
        let upright = render(TimeoutTextStyle::Bold);
        let italic = render(TimeoutTextStyle::BoldItalic);
        let regular = render(TimeoutTextStyle::Regular);
        let differing = upright
            .chunks_exact(4)
            .zip(italic.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(differing > 20, "italic should slant the text, differs at {differing} pixels");
        assert_ne!(upright, regular);
    }

    #[test]
    fn text_position_moves_the_card_and_clamps_it_inside_the_frame() {
        let canvas = (1920.0, 1080.0);
        let centered = layout_timeout_text(
            "Promo",
            canvas.0,
            canvas.1,
            1.0,
            TimeoutTextStyle::Bold,
            0.5,
            0.5,
        )
        .expect("centered");
        let (cx, cy, cw, ch) = centered.card;
        assert!((cx + cw * 0.5 - canvas.0 * 0.5).abs() < 1e-3);
        assert!((cy + ch * 0.5 - canvas.1 * 0.5).abs() < 1e-3);

        // Moving to (0.3, 0.2) centers the card there.
        let moved = layout_timeout_text(
            "Promo",
            canvas.0,
            canvas.1,
            1.0,
            TimeoutTextStyle::Bold,
            0.3,
            0.2,
        )
        .expect("moved");
        let (mx, my, mw, mh) = moved.card;
        assert!((mx + mw * 0.5 - canvas.0 * 0.3).abs() < 1e-3);
        assert!((my + mh * 0.5 - canvas.1 * 0.2).abs() < 1e-3);

        // A centre at the frame edge keeps the whole card visible.
        let edge = layout_timeout_text(
            "Promo",
            canvas.0,
            canvas.1,
            1.0,
            TimeoutTextStyle::Bold,
            1.0,
            0.0,
        )
        .expect("edge");
        let (ex, ey, ew, eh) = edge.card;
        assert!((ex + ew - canvas.0).abs() < 1e-3, "card right edge stays inside");
        assert!(ey.abs() < 1e-3, "card top edge stays inside");
        assert!(ex >= 0.0 && ey + eh <= canvas.1 + 1e-3);

        // Invalid coordinates fall back to the centered layout.
        let fallback = layout_timeout_text(
            "Promo",
            canvas.0,
            canvas.1,
            1.0,
            TimeoutTextStyle::Bold,
            f32::NAN,
            f32::INFINITY,
        )
        .expect("fallback");
        assert!((fallback.card.0 - cx).abs() < 1e-3);
        assert!((fallback.card.1 - cy).abs() < 1e-3);

        // The overlay rasterizer draws the moved card where requested.
        let small = (320u32, 180u32);
        let mut frame = vec![0_u8; 320 * 180 * 4];
        for pixel in frame.as_chunks_mut::<4>().0 {
            *pixel = [20, 50, 90, 255];
        }
        let overlay = TimeoutOverlay::new(
            "Promo",
            small,
            1.0,
            TimeoutTextStyle::Bold,
            Color::WHITE,
            (0.25, 0.75),
        )
        .expect("moved overlay");
        overlay.draw(&mut frame, small, 1.0);
        let mut left_bright = 0;
        let mut right_bright = 0;
        for (index, pixel) in frame.chunks_exact(4).enumerate() {
            let x = index % 320;
            if pixel[0] > 185 && pixel[1] > 185 && pixel[2] > 185 {
                if x < 160 {
                    left_bright += 1;
                } else {
                    right_bright += 1;
                }
            }
        }
        assert!(
            left_bright > 20 && right_bright == 0,
            "moved promo should sit in the left half: left={left_bright}, right={right_bright}"
        );
    }

    #[test]
    fn fade_helpers_scale_and_crossfade() {
        let mut overlay = vec![200, 100, 50, 100, 0, 255, 128, 64];
        fade_premultiplied(&mut overlay, 0.5);
        assert_eq!(overlay, vec![100, 50, 25, 50, 0, 128, 64, 32]);
        fade_premultiplied(&mut overlay, 0.0);
        assert!(overlay.iter().all(|&b| b == 0));

        let before = vec![20, 40, 60, 255, 10, 20, 30, 255];
        let mut frame = vec![220, 240, 255, 255, 10, 20, 30, 255];
        fade_toward(&mut frame, &before, 0.5);
        assert_eq!(frame, vec![120, 140, 158, 255, 10, 20, 30, 255]);
        fade_toward(&mut frame, &before, 0.0);
        assert_eq!(frame, before);
    }
}
