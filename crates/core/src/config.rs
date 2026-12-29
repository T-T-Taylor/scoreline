//! Render configuration: styles, themes, split-test variants.
//!
//! Themes and render configs are (de)serializable JSON so users can share
//! style presets as files in `assets/themes/`. Colors accept `#RRGGBB` /
//! `#RRGGBBAA` / `#RGB` hex strings or `[r, g, b, a]` float arrays.

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

/// RGBA color with components in 0.0–1.0 (sRGB, alpha premultiplied nowhere —
/// plain straight alpha; the render engine premultiplies where needed).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Opaque color from RGB components.
    pub const fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self::new(r, g, b, 1.0)
    }

    pub const BLACK: Color = Color::rgb(0.0, 0.0, 0.0);
    pub const WHITE: Color = Color::rgb(1.0, 1.0, 1.0);
    pub const TRANSPARENT: Color = Color::new(0.0, 0.0, 0.0, 0.0);

    /// As `[r, g, b, a]`, the array shape wgpu uniforms expect.
    pub const fn rgba(self) -> [f32; 4] {
        [self.r, self.g, self.b, self.a]
    }

    /// Linear interpolation toward `other`; `t` is clamped to 0.0–1.0.
    pub fn lerp(self, other: Color, t: f32) -> Color {
        let t = t.clamp(0.0, 1.0);
        Color::new(
            self.r + (other.r - self.r) * t,
            self.g + (other.g - self.g) * t,
            self.b + (other.b - self.b) * t,
            self.a + (other.a - self.a) * t,
        )
    }

    /// `#RRGGBB`, or `#RRGGBBAA` when alpha isn't exactly 1.0.
    pub fn to_hex(self) -> String {
        let to = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        if self.a == 1.0 {
            format!("#{:02X}{:02X}{:02X}", to(self.r), to(self.g), to(self.b))
        } else {
            format!(
                "#{:02X}{:02X}{:02X}{:02X}",
                to(self.r),
                to(self.g),
                to(self.b),
                to(self.a)
            )
        }
    }

    /// Parses `#RGB`, `#RRGGBB`, or `#RRGGBBAA` — the inverse of
    /// [`to_hex`](Self::to_hex), and what CLI flags take.
    pub fn from_hex(s: &str) -> Option<Self> {
        parse_hex_color(s)
    }
}

impl Default for Color {
    fn default() -> Self {
        Self::TRANSPARENT
    }
}

impl Serialize for Color {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ColorVisitor;
        impl<'de> de::Visitor<'de> for ColorVisitor {
            type Value = Color;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("#RRGGBB(AA) hex string or [r, g, b, (a)] float array")
            }

            fn visit_str<E: de::Error>(self, s: &str) -> Result<Color, E> {
                parse_hex_color(s)
                    .ok_or_else(|| E::invalid_value(de::Unexpected::Str(s), &self))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Color, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                let r = seq.next_element::<f32>()?.unwrap_or(0.0);
                let g = seq.next_element::<f32>()?.unwrap_or(0.0);
                let b = seq.next_element::<f32>()?.unwrap_or(0.0);
                let a = seq.next_element::<f32>()?.unwrap_or(1.0);
                Ok(Color::new(r, g, b, a))
            }
        }
        deserializer.deserialize_any(ColorVisitor)
    }
}

/// Parses `#RGB`, `#RRGGBB` and `#RRGGBBAA` (case-insensitive, `#` required).
fn parse_hex_color(s: &str) -> Option<Color> {
    let s = s.trim().strip_prefix('#')?;
    let byte_at = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).ok();
    match s.len() {
        3 => {
            // 3-digit shorthand: "F0A" → "FF00AA" (nibble × 17).
            let nibble = |i: usize| {
                s.get(i..i + 1)
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                    .map(|v| v * 17)
            };
            Some(Color::rgb(
                nibble(0)? as f32 / 255.0,
                nibble(1)? as f32 / 255.0,
                nibble(2)? as f32 / 255.0,
            ))
        }
        6 => Some(Color::rgb(
            byte_at(0)? as f32 / 255.0,
            byte_at(2)? as f32 / 255.0,
            byte_at(4)? as f32 / 255.0,
        )),
        8 => Some(Color::new(
            byte_at(0)? as f32 / 255.0,
            byte_at(2)? as f32 / 255.0,
            byte_at(4)? as f32 / 255.0,
            byte_at(6)? as f32 / 255.0,
        )),
        _ => None,
    }
}

/// Where a UI element sits on screen, normalized 0.0–1.0 (fractions of the
/// output frame, origin top-left).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self { x, y, width, height }
    }

    /// True when this is a finite, non-empty normalized rectangle inside
    /// 0.0–1.0 (the tiny slack absorbs decimal rounding at the edges).
    pub fn is_valid_crop(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.x >= -1e-5
            && self.y >= -1e-5
            && self.width > 0.0
            && self.height > 0.0
            && self.x + self.width <= 1.0 + 1e-4
            && self.y + self.height <= 1.0 + 1e-4
    }
}

impl Default for Rect {
    fn default() -> Self {
        Self::new(0.0, 0.0, 1.0, 1.0)
    }
}

/// One crop/output-frame position at a point on the recording's source
/// timeline. Between neighbouring keyframes the frame glides linearly;
/// before the first and after the last it holds that endpoint's rectangle.
///
/// `time` is in recording seconds, not clip-window output seconds, so a
/// keyframe stays pinned to the same action when the clip range changes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CropKeyframe {
    pub time: f64,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl CropKeyframe {
    /// Builds a keyframe from a normalized rectangle.
    pub const fn new(time: f64, rect: Rect) -> Self {
        Self {
            time,
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }

    /// The normalized rectangle captured by this keyframe.
    pub const fn rect(self) -> Rect {
        Rect::new(self.x, self.y, self.width, self.height)
    }

    /// True when the timestamp is finite and non-negative and the
    /// rectangle is a valid normalized crop.
    pub fn is_valid(&self) -> bool {
        self.time.is_finite() && self.time >= 0.0 && self.rect().is_valid_crop()
    }
}

/// Resolves the output-frame crop at `time` (recording seconds).
///
/// `keyframes` must be sorted by ascending [`CropKeyframe::time`]. An
/// empty list falls back to the static `base` rectangle (or the full
/// frame when that is absent too). With keyframes, `base` is ignored:
/// the first/last keyframe is held outside the keyframed span and each
/// pair in between is linearly interpolated.
pub fn crop_at(base: Option<Rect>, keyframes: &[CropKeyframe], time: f64) -> Rect {
    let Some(first) = keyframes.first() else {
        return base.unwrap_or_default();
    };
    let last = keyframes[keyframes.len() - 1];
    if !time.is_finite() || time <= first.time {
        return first.rect();
    }
    if time >= last.time {
        return last.rect();
    }
    for pair in keyframes.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if time >= a.time && time <= b.time {
            let span = b.time - a.time;
            let t = if span > 0.0 {
                ((time - a.time) / span) as f32
            } else {
                1.0
            };
            return Rect::new(
                a.x + (b.x - a.x) * t,
                a.y + (b.y - a.y) * t,
                a.width + (b.width - a.width) * t,
                a.height + (b.height - a.height) * t,
            );
        }
    }
    last.rect()
}

/// Visual variant for the falling-notes style: how the keyboard and note
/// bars are drawn. Serialized lowercase (`classic`, `neon`, `minimal`,
/// `rousseau`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FallingStyle {
    /// Classic piano: ivory white keys, dark sharps, solid note bars.
    #[default]
    Classic,
    /// Dark neon keys with glowing notes, lane guides and a haloed
    /// strike line.
    Neon,
    /// Minimal flat keys and slimmer, quieter note bars.
    Minimal,
    /// Concert-hall look in the style of Rousseau's piano visualizations:
    /// a transparent stage over the recording, rounded falling bars, a
    /// glossy keybed, and a colored bloom with white-hot cores and
    /// drifting sparks where notes meet the keys. Follows track and
    /// right/left hand colors like the other falling styles.
    Rousseau,
}

impl FallingStyle {
    /// Every variant, in the order the UI lists them.
    pub const ALL: [FallingStyle; 4] = [
        FallingStyle::Classic,
        FallingStyle::Neon,
        FallingStyle::Minimal,
        FallingStyle::Rousseau,
    ];

    /// Parses a request value (`classic`, `neon`, `minimal`, `rousseau`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "classic" => Some(FallingStyle::Classic),
            "neon" => Some(FallingStyle::Neon),
            "minimal" => Some(FallingStyle::Minimal),
            "rousseau" | "concert" => Some(FallingStyle::Rousseau),
            _ => None,
        }
    }

    /// Wire/CLI name (`classic`, `neon`, `minimal`, `rousseau`).
    pub fn as_str(self) -> &'static str {
        match self {
            FallingStyle::Classic => "classic",
            FallingStyle::Neon => "neon",
            FallingStyle::Minimal => "minimal",
            FallingStyle::Rousseau => "rousseau",
        }
    }
}

/// The note visualization style. Serialized lowercase so CLI flags match
/// JSON exactly (`--style falling`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StyleType {
    /// Synthesia-style vertical waterfall; notes descend onto a strike line.
    Falling,
    /// Sheet-scroll: the printed notation re-flowed into one long
    /// horizontal strip that glides right-to-left under a fixed
    /// playhead (a third in from the band's left edge); the notes
    /// sounding right now have their printed ink recolored to their
    /// track color. Needs a [`crate::types::SheetNoteMeta`]-carrying
    /// transcription (see `scoreline-sheet`).
    Horizontal,
    /// Static piano-roll grid; notes light up in place.
    PianoRoll,
    /// Minimal expanding circles at pitch positions.
    Pulse,
}

impl StyleType {
    /// Every style, in the order the UI lists them.
    pub const ALL: [StyleType; 4] = [
        StyleType::Falling,
        StyleType::Horizontal,
        StyleType::PianoRoll,
        StyleType::Pulse,
    ];
}

/// Animated light-up effect applied to sounding notes, pressed keys, and
/// highlighted sheet noteheads. Serialized lowercase so JSON/CLI values
/// match exactly (`glow`, `fire`, `sparkle`, `rainbow`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HighlightEffect {
    /// Blend toward the active color (falling notes) or keep the track
    /// color (pressed keys and sheet heads) — the original behavior.
    #[default]
    Glow,
    /// Sounding notes burn with flickering ember/flame colors.
    Fire,
    /// Sounding notes twinkle toward warm white with drifting sparks.
    Sparkle,
    /// Sounding notes sweep through the hue wheel.
    Rainbow,
}

impl HighlightEffect {
    /// Every variant, in the order the UI lists them.
    pub const ALL: [HighlightEffect; 4] = [
        HighlightEffect::Glow,
        HighlightEffect::Fire,
        HighlightEffect::Sparkle,
        HighlightEffect::Rainbow,
    ];

    /// Parses a JSON/CLI value (`glow`, `fire`, `sparkle`, `rainbow`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "glow" | "color" => Some(HighlightEffect::Glow),
            "fire" | "flame" => Some(HighlightEffect::Fire),
            "sparkle" | "sparkles" => Some(HighlightEffect::Sparkle),
            "rainbow" => Some(HighlightEffect::Rainbow),
            _ => None,
        }
    }

    /// Wire/CLI name (`glow`, `fire`, `sparkle`, `rainbow`).
    pub fn as_str(self) -> &'static str {
        match self {
            HighlightEffect::Glow => "glow",
            HighlightEffect::Fire => "fire",
            HighlightEffect::Sparkle => "sparkle",
            HighlightEffect::Rainbow => "rainbow",
        }
    }
}

/// Colors for one visualization. JSON themes use hex strings, e.g.
/// `{ "background": "#0E0E13", "note_colors": ["#41D1A7", ...] }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    /// Canvas behind the notes (full screen or overlay region).
    pub background: Color,
    /// One color per source track; index cycles if tracks exceed the list.
    pub note_colors: Vec<Color>,
    /// When true, falling notes and their lit keys color by hand instead
    /// of by `note_colors`: the upper staff (track index 0, i.e. track %
    /// 16 == 0) uses `right_hand_color`, lower staves use
    /// `left_hand_color`. Sheet mode keeps `note_colors`.
    pub falling_hand_colors: bool,
    /// Right-hand color for falling notes when `falling_hand_colors` is
    /// on (upper staff / track 0).
    pub right_hand_color: Color,
    /// Left-hand color for falling notes when `falling_hand_colors` is
    /// on (lower staff / track 1).
    pub left_hand_color: Color,
    /// Color for the currently-sounding part of a note.
    pub active_color: Color,
    /// Animated light-up effect for sounding notes, pressed keys, and
    /// highlighted sheet heads (`glow` keeps the plain color behavior).
    pub highlight_effect: HighlightEffect,
    /// Piano-roll / grid line color — the sheet playhead and the
    /// falling-notes strike line.
    pub grid_color: Color,
    /// Whether the playhead / strike line is drawn at all. Off leaves
    /// the sheet scrolling and highlighting (or the notes falling) with
    /// no vertical marker.
    pub show_line: bool,
    /// Paper color behind the printed staff (sheet mode).
    pub paper_color: Color,
    /// How opaque the paper itself is, 0.0–1.0 — below 1.0 the video
    /// shows through the paper while the ink stays strong. Applied on
    /// top of the band's global [`RenderConfig::opacity`].
    pub paper_opacity: f32,
    /// Printed ink color (staff lines, noteheads, text). Black by
    /// default; white ink over a dark paper inverts the sheet.
    pub ink_color: Color,
    /// Staff-line ink override. `None` keeps the ink color — the
    /// usual black-and-white sheet. Setting it (e.g. white) with black
    /// note ink keeps the rules readable over a colored paper.
    pub line_color: Option<Color>,
    /// Fraction of the band height feathered at the top and bottom
    /// edges, 0.0–0.45 — the band melts into the video instead of
    /// ending in a hard line.
    pub edge_fade: f32,
    /// Smoke: value-noise modulation of the paper, 0.0–1.0. At 0 the
    /// paper is flat; higher values thin the paper unevenly (strongest
    /// inside the edge fade) so the band breathes like fog rather than
    /// sitting as a hard rectangle.
    pub smoke: f32,
}

impl Theme {
    /// Color assigned to `track`, cycling through `note_colors` and falling
    /// back to `active_color` when no colors are defined at all.
    pub fn track_color(&self, track: u16) -> Color {
        match self.note_colors.len() {
            0 => self.active_color,
            n => self.note_colors[(track as usize) % n],
        }
    }

    /// Color for a falling note (and its lit key). With
    /// `falling_hand_colors` on, staff 1 / track 0 is the right hand and
    /// lower staves are the left hand (MusicXML tracks are
    /// `part * 16 + (staff - 1)`); otherwise this is [`Self::track_color`].
    pub fn falling_color(&self, track: u16) -> Color {
        if self.falling_hand_colors {
            if track % 16 == 0 {
                self.right_hand_color
            } else {
                self.left_hand_color
            }
        } else {
            self.track_color(track)
        }
    }
}

impl Default for Theme {
    /// Default dark theme: near-black background, one accent color
    /// shared by every track — both hands of a piano score highlight
    /// in the same color (per-hand colors are a per-video choice:
    /// list more colors in `note_colors` and tracks cycle through
    /// them). Sheet mode stays classic: white paper, black ink.
    fn default() -> Self {
        let hex = |s: &str| parse_hex_color(s).unwrap();
        Self {
            background: hex("#0E0E13"),
            note_colors: vec![hex("#41D1A7")], // mint green, all tracks
            falling_hand_colors: false,
            right_hand_color: hex("#41D1A7"), // mint green
            left_hand_color: hex("#6EC1E4"),  // sky blue
            active_color: Color::WHITE,
            highlight_effect: HighlightEffect::Glow,
            grid_color: hex("#26262F"),
            show_line: true,
            paper_color: Color::WHITE,
            paper_opacity: 1.0,
            ink_color: Color::BLACK,
            line_color: None,
            edge_fade: 0.3,
            smoke: 0.0,
        }
    }
}

/// Default number of seconds after which the teaser timeout starts
/// fading the visualization (used by the editor when the feature is
/// switched on).
pub const DEFAULT_TIMEOUT_SEC: f32 = 30.0;

/// Default size multiplier for the timeout promo text.
pub const DEFAULT_TIMEOUT_TEXT_SCALE: f32 = 1.0;
/// Default horizontal centre of the timeout promo card (`0.5` = centered).
pub const DEFAULT_TIMEOUT_TEXT_X: f32 = 0.5;
/// Default vertical centre of the timeout promo card (`0.5` = centered).
pub const DEFAULT_TIMEOUT_TEXT_Y: f32 = 0.5;
/// Smallest accepted timeout promo text size multiplier.
pub const TIMEOUT_TEXT_SCALE_MIN: f32 = 0.25;
/// Largest accepted timeout promo text size multiplier.
pub const TIMEOUT_TEXT_SCALE_MAX: f32 = 4.0;

/// Font treatment for the teaser timeout's promo text. Serialized
/// kebab-case (`bold`, `regular`, `italic`, `bold-italic`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum TimeoutTextStyle {
    #[default]
    Bold,
    Regular,
    Italic,
    BoldItalic,
}

impl TimeoutTextStyle {
    /// Every variant, in the order the UI derives them.
    pub const ALL: [TimeoutTextStyle; 4] = [
        TimeoutTextStyle::Bold,
        TimeoutTextStyle::Regular,
        TimeoutTextStyle::Italic,
        TimeoutTextStyle::BoldItalic,
    ];

    /// Parses a request/CLI/DB value (`bold`, `regular`, `italic`,
    /// `bold-italic`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().replace('_', "-").as_str() {
            "bold" => Some(TimeoutTextStyle::Bold),
            "regular" | "normal" => Some(TimeoutTextStyle::Regular),
            "italic" => Some(TimeoutTextStyle::Italic),
            "bold-italic" | "bolditalic" => Some(TimeoutTextStyle::BoldItalic),
            _ => None,
        }
    }

    /// Wire/CLI/DB name (`bold`, `regular`, `italic`, `bold-italic`).
    pub fn as_str(self) -> &'static str {
        match self {
            TimeoutTextStyle::Bold => "bold",
            TimeoutTextStyle::Regular => "regular",
            TimeoutTextStyle::Italic => "italic",
            TimeoutTextStyle::BoldItalic => "bold-italic",
        }
    }

    /// Whether glyphs use the bold font face.
    pub fn is_bold(self) -> bool {
        matches!(self, TimeoutTextStyle::Bold | TimeoutTextStyle::BoldItalic)
    }

    /// Whether glyphs are slanted.
    pub fn is_italic(self) -> bool {
        matches!(self, TimeoutTextStyle::Italic | TimeoutTextStyle::BoldItalic)
    }
}

/// Complete configuration for one rendered variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RenderConfig {
    pub style: StyleType,
    pub theme: Theme,
    /// Screen region the visualization occupies (normalized 0.0–1.0).
    pub position: Rect,
    /// Global opacity of the note layer, 0.0–1.0.
    pub opacity: f32,
    /// Visual motion multiplier — scroll/waterfall speed, 1.0 = natural.
    pub speed_multiplier: f32,
    /// Falling-notes visual variant (keyboard + note styling).
    pub falling_style: FallingStyle,
    /// Seconds from the start of the rendered video after which the
    /// visualization fades out and `timeout_text` takes its place.
    /// `None` disables the timeout.
    pub timeout_sec: Option<f32>,
    /// Text shown after the timeout (newlines separate paragraphs).
    pub timeout_text: String,
    /// Size multiplier for the timeout promo text (`1.0` = default).
    pub timeout_text_scale: f32,
    /// Font treatment for the timeout promo text.
    pub timeout_text_style: TimeoutTextStyle,
    /// Color of the timeout promo text.
    pub timeout_text_color: Color,
    /// Horizontal centre of the promo card, normalized 0.0–1.0 of the
    /// output frame (`0.5` = centered).
    pub timeout_text_x: f32,
    /// Vertical centre of the promo card, normalized 0.0–1.0 of the
    /// output frame (`0.5` = centered).
    pub timeout_text_y: f32,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self {
            style: StyleType::Falling,
            theme: Theme::default(),
            position: Rect::default(),
            opacity: 0.7,
            speed_multiplier: 1.0,
            falling_style: FallingStyle::Classic,
            timeout_sec: None,
            timeout_text: String::new(),
            timeout_text_scale: DEFAULT_TIMEOUT_TEXT_SCALE,
            timeout_text_style: TimeoutTextStyle::Bold,
            timeout_text_color: Color::WHITE,
            timeout_text_x: DEFAULT_TIMEOUT_TEXT_X,
            timeout_text_y: DEFAULT_TIMEOUT_TEXT_Y,
        }
    }
}

/// A set of configurations rendered together for A/B split testing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VariantSet {
    pub variants: Vec<RenderConfig>,
    pub layout: SplitLayout,
}

impl Default for VariantSet {
    fn default() -> Self {
        Self {
            variants: vec![RenderConfig::default()],
            layout: SplitLayout::default(),
        }
    }
}

/// How split-test variants share the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SplitLayout {
    #[default]
    SideBySide,
    Stacked,
    Tabbed,
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f32 = 1e-4;

    #[test]
    fn hex_color_parse_variants() {
        let c = parse_hex_color("#41D1A7").unwrap();
        assert!((c.r - 0x41 as f32 / 255.0).abs() < EPS);
        assert!((c.b - 0xA7 as f32 / 255.0).abs() < EPS);
        assert_eq!(c.a, 1.0);

        let a = parse_hex_color("#41D1A780").unwrap();
        assert!((a.a - 0x80 as f32 / 255.0).abs() < EPS);

        // Lowercase and 3-digit shorthand.
        let b = parse_hex_color("#f0a").unwrap();
        assert!((b.r - 1.0).abs() < EPS);
        assert!((b.b - 0xAA as f32 / 255.0).abs() < EPS);

        assert!(parse_hex_color("41D1A7").is_none());
        assert!(parse_hex_color("#XYZZZY").is_none());
    }

    #[test]
    fn hex_color_round_trip() {
        for hex in ["#41D1A7", "#FFC94B", "#0E0E13", "#41D1A780"] {
            assert_eq!(parse_hex_color(hex).unwrap().to_hex(), hex);
        }
    }

    #[test]
    fn color_accepts_float_array_too() {
        let c: Color = serde_json::from_str("[1.0, 0.5, 0.0, 0.25]").unwrap();
        assert_eq!(c.a, 0.25);
        // Missing alpha means opaque.
        let o: Color = serde_json::from_str("[1.0, 0.5, 0.0]").unwrap();
        assert_eq!(o.a, 1.0);
    }

    #[test]
    fn colors_serialize_as_hex_strings() {
        let json = serde_json::to_string(&Theme::default()).unwrap();
        assert!(json.contains("\"background\":\"#0E0E13\""), "got {json}");
        assert!(json.contains("\"note_colors\":[\"#41D1A7\""), "got {json}");
    }

    #[test]
    fn missing_theme_fields_fill_from_default() {
        let theme: Theme = serde_json::from_str("{\"background\": \"#101010\"}").unwrap();
        assert_eq!(theme.background, parse_hex_color("#101010").unwrap());
        assert_eq!(theme.note_colors, Theme::default().note_colors);
        // Themes saved before the line toggle existed keep the line on.
        assert!(theme.show_line);
        // Themes saved before light-up effects existed glow as before.
        assert_eq!(theme.highlight_effect, HighlightEffect::Glow);
        // Themes saved before falling hand colors existed keep one track
        // color until the user turns the feature on.
        assert!(!theme.falling_hand_colors);
        assert_eq!(theme.right_hand_color, Theme::default().right_hand_color);
        assert_eq!(theme.left_hand_color, Theme::default().left_hand_color);
    }

    #[test]
    fn highlight_effect_parses_and_round_trips() {
        for effect in HighlightEffect::ALL {
            assert_eq!(HighlightEffect::parse(effect.as_str()), Some(effect));
            let json = serde_json::to_string(&effect).unwrap();
            assert_eq!(json, format!("\"{}\"", effect.as_str()));
            assert_eq!(serde_json::from_str::<HighlightEffect>(&json).unwrap(), effect);
        }
        assert_eq!(HighlightEffect::default(), HighlightEffect::Glow);
        assert_eq!(HighlightEffect::parse("FLAME"), Some(HighlightEffect::Fire));
        assert_eq!(HighlightEffect::parse("comet"), None);

        let theme: Theme =
            serde_json::from_str("{\"background\": \"#101010\", \"highlight_effect\": \"fire\"}")
                .unwrap();
        assert_eq!(theme.highlight_effect, HighlightEffect::Fire);
    }

    #[test]
    fn falling_style_parses_and_round_trips() {
        for style in FallingStyle::ALL {
            assert_eq!(FallingStyle::parse(style.as_str()), Some(style));
            let json = serde_json::to_string(&style).unwrap();
            assert_eq!(json, format!("\"{}\"", style.as_str()));
            assert_eq!(serde_json::from_str::<FallingStyle>(&json).unwrap(), style);
        }
        assert_eq!(FallingStyle::parse("NEON"), Some(FallingStyle::Neon));
        assert_eq!(FallingStyle::parse("rousseau"), Some(FallingStyle::Rousseau));
        assert_eq!(FallingStyle::parse("concert"), Some(FallingStyle::Rousseau));
        assert_eq!(FallingStyle::parse("sparkle"), None);
        assert_eq!(FallingStyle::default(), FallingStyle::Classic);
    }

    #[test]
    fn track_color_cycles() {
        let theme = Theme::default();
        let first = theme.track_color(0);
        let seventh = theme.track_color(6);
        assert_eq!(first, seventh, "6 defined colors must cycle on track 6");
    }

    #[test]
    fn every_track_shares_the_single_default_accent() {
        // Both hands of a piano score highlight in one color by
        // default — the per-staff rainbow read as noise.
        let theme = Theme::default();
        let accent = theme.track_color(0);
        for track in [1_u16, 2, 16, 17] {
            assert_eq!(
                theme.track_color(track),
                accent,
                "track {track} must share the accent"
            );
        }
    }

    #[test]
    fn falling_hand_colors_apply_only_when_enabled() {
        let right = parse_hex_color("#FF0000").unwrap();
        let left = parse_hex_color("#0000FF").unwrap();
        let theme = Theme {
            falling_hand_colors: true,
            right_hand_color: right,
            left_hand_color: left,
            note_colors: vec![parse_hex_color("#00FF00").unwrap()],
            ..Theme::default()
        };
        assert_eq!(
            theme.falling_color(0),
            right,
            "staff 1 / track 0 = right hand"
        );
        assert_eq!(
            theme.falling_color(16),
            right,
            "part 1 staff 1 = right hand"
        );
        assert_eq!(theme.falling_color(1), left, "staff 2 / track 1 = left hand");
        assert_eq!(
            theme.falling_color(17),
            left,
            "part 1 staff 2 = left hand"
        );

        let off = Theme {
            falling_hand_colors: false,
            ..theme
        };
        assert_eq!(off.falling_color(0), parse_hex_color("#00FF00").unwrap());
        assert_eq!(off.falling_color(1), parse_hex_color("#00FF00").unwrap());
    }

    #[test]
    fn render_config_full_json_round_trip() {
        let json = r##"{
            "style": "pulse",
            "theme": {"background": "#000000", "note_colors": ["#FF0000"]},
            "position": {"x": 0.5, "y": 0.5, "width": 0.5, "height": 0.25},
            "opacity": 0.8,
            "speed_multiplier": 1.5
        }"##;
        let cfg: RenderConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.style, StyleType::Pulse);
        assert_eq!(cfg.position, Rect::new(0.5, 0.5, 0.5, 0.25));
        // Older configs without timeout fields keep the feature off
        // and use the default text styling.
        assert_eq!(cfg.timeout_sec, None);
        assert!(cfg.timeout_text.is_empty());
        assert_eq!(cfg.timeout_text_scale, 1.0);
        assert_eq!(cfg.timeout_text_style, TimeoutTextStyle::Bold);
        assert_eq!(cfg.timeout_text_color, Color::WHITE);
        assert_eq!(cfg.timeout_text_x, 0.5);
        assert_eq!(cfg.timeout_text_y, 0.5);

        let json2 = serde_json::to_string(&cfg).unwrap();
        assert_eq!(cfg, serde_json::from_str::<RenderConfig>(&json2).unwrap());

        let with_timeout = RenderConfig {
            timeout_sec: Some(30.0),
            timeout_text: "More at example.com".into(),
            timeout_text_scale: 1.5,
            timeout_text_style: TimeoutTextStyle::BoldItalic,
            timeout_text_color: Color::from_hex("#FFD166").unwrap(),
            timeout_text_x: 0.25,
            timeout_text_y: 0.75,
            ..cfg
        };
        let json3 = serde_json::to_string(&with_timeout).unwrap();
        assert_eq!(
            with_timeout,
            serde_json::from_str::<RenderConfig>(&json3).unwrap()
        );
        assert_eq!(DEFAULT_TIMEOUT_SEC, 30.0);
        for style in TimeoutTextStyle::ALL {
            assert_eq!(TimeoutTextStyle::parse(style.as_str()), Some(style));
            let json = serde_json::to_string(&style).unwrap();
            assert_eq!(json, format!("\"{}\"", style.as_str()));
            assert_eq!(serde_json::from_str::<TimeoutTextStyle>(&json).unwrap(), style);
        }
        assert_eq!(TimeoutTextStyle::parse("NORMAL"), Some(TimeoutTextStyle::Regular));
        assert_eq!(TimeoutTextStyle::parse("sparkle"), None);
        assert!(TimeoutTextStyle::Bold.is_bold() && !TimeoutTextStyle::Bold.is_italic());
        assert!(TimeoutTextStyle::Italic.is_italic() && !TimeoutTextStyle::Italic.is_bold());
        assert!(TimeoutTextStyle::BoldItalic.is_bold() && TimeoutTextStyle::BoldItalic.is_italic());
    }

    #[test]
    fn crop_keyframes_round_trip_and_interpolate() {
        let base = Rect::new(0.1, 0.2, 0.3, 0.4);
        assert_eq!(crop_at(Some(base), &[], 12.0), base);
        assert_eq!(crop_at(None, &[], 12.0), Rect::default());

        let start = CropKeyframe::new(2.0, Rect::new(0.0, 0.0, 0.5, 1.0));
        let end = CropKeyframe::new(6.0, Rect::new(0.5, 0.0, 0.5, 1.0));
        let keyframes = [start, end];

        // Serialized shape stays flat and matches the web client.
        let json = serde_json::to_value(start).unwrap();
        assert_eq!(json["time"], 2.0);
        assert_eq!(json["x"], 0.0);
        assert_eq!(json["y"], 0.0);
        assert_eq!(json["width"], 0.5);
        assert_eq!(json["height"], 1.0);
        assert_eq!(serde_json::from_value::<CropKeyframe>(json).unwrap(), start);
        assert!(start.is_valid());

        // Hold the endpoints outside the keyframed span.
        assert_eq!(crop_at(Some(base), &keyframes, 0.0), start.rect());
        assert_eq!(crop_at(Some(base), &keyframes, 2.0), start.rect());
        assert_eq!(crop_at(Some(base), &keyframes, 6.0), end.rect());
        assert_eq!(crop_at(Some(base), &keyframes, 99.0), end.rect());

        // Linear glide through the middle.
        let mid = crop_at(Some(base), &keyframes, 4.0);
        assert!((mid.x - 0.25).abs() < EPS, "got {mid:?}");
        assert!((mid.y - 0.0).abs() < EPS, "got {mid:?}");
        assert!((mid.width - 0.5).abs() < EPS, "got {mid:?}");
        assert!((mid.height - 1.0).abs() < EPS, "got {mid:?}");

        let quarter = crop_at(Some(base), &keyframes, 3.0);
        assert!((quarter.x - 0.125).abs() < EPS, "got {quarter:?}");

        // Invalid timestamps or rectangles are rejected by validation.
        assert!(!CropKeyframe::new(-0.1, Rect::default()).is_valid());
        assert!(!CropKeyframe::new(f64::NAN, Rect::default()).is_valid());
        assert!(!CropKeyframe::new(1.0, Rect::new(0.8, 0.0, 0.5, 1.0)).is_valid());
        assert!(!CropKeyframe::new(1.0, Rect::new(0.0, 0.0, 0.0, 1.0)).is_valid());
    }

    #[test]
    fn variant_set_defaults() {
        let set = VariantSet::default();
        assert_eq!(set.layout, SplitLayout::SideBySide);
        assert_eq!(set.variants.len(), 1);
        let json = serde_json::to_string(&set).unwrap();
        assert_eq!(set, serde_json::from_str::<VariantSet>(&json).unwrap());
    }
}
