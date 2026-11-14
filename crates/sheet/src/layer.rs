//! The sheet layer: what a viewer sees, per frame.
//!
//! The band shows the strip scrolled so that the current position sits
//! at a fixed fraction of the band's width (one third from the left —
//! two thirds of the band is read-ahead). On top, every note that is
//! sounding *right now* has its ink recolored to its track color: the
//! Synthesia-lit-keys treatment the user asked for — the note changes
//! color outright, it is not tinted. A faint playhead line marks the
//! anchor column.
//!
//! The draw is pure CPU over RGBA buffers: no GPU, no renderer — the
//! compositing path and the real-time preview call the same function.

use scoreline_core::{AlignedTimeline, Color, Rect, RenderConfig};
use scoreline_pdf_input::TranscribedScore;

use crate::scroll::{ScrollKnot, ScrollMap};
use crate::strip::{build_strip, MeasureBox, NoteSpot, NoteSpotOrigin, SheetError, SheetStrip};

/// Fraction of the band's width the playhead sits at. One third from
/// the left: two thirds of the band ahead of the music, one third
/// behind it.
pub const PLAYHEAD_FRACTION: f32 = 1.0 / 3.0;

/// The default normalized band for sheet-scroll mode: full width, top
/// 45% of the frame — the printed music sits above, the artist's
/// video stays visible below it.
pub const DEFAULT_BAND: Rect = Rect::new(0.0, 0.0, 1.0, 0.45);

/// Width of the playhead line, px.
const PLAYHEAD_LINE_WIDTH: f32 = 2.0;

/// How strongly the playhead line shows (0.0–1.0 against the paper).
const PLAYHEAD_LINE_STRENGTH: f32 = 0.35;

/// Floor for a highlight's audio window: three 30fps video frames.
/// The alignment can produce zero- or sub-frame-length windows for
/// very short notes (or imperfect alignment); without a floor such
/// notes fall between rendered frame times and never light up. Two
/// frames still misses one of every few renders when frame sampling
/// lands near the window edges — three guarantees at least one
/// rendered frame time lands inside.
const MIN_VISIBLE_SECONDS: f64 = 3.0 / 30.0;

/// One highlightable note: its aligned audio window plus where it sits
/// on the strip.
#[derive(Debug, Clone, PartialEq)]
pub struct Highlight {
    /// Audio (recording) time the note starts sounding.
    pub audio_start: f64,
    /// Audio time the note stops sounding (window floored to
    /// [`MIN_VISIBLE_SECONDS`] so short notes still render).
    pub audio_end: f64,
    /// Where the note sits on the strip.
    pub spot: NoteSpot,
}

/// A screen-space recolor region for one frame: the bounding box
/// gates per-row pixel work. A spot with head pixels recolors by
/// exact membership — the screen pixel maps to a strip pixel, and
/// only pixels that ARE the head's ink recolor. A spot without them
/// (an unproven prediction) does not light at all: there is no ink
/// to recolor, and painting the ellipse would color whatever
/// notation — a key signature, a beam — happens to sit there.
#[derive(Debug, Clone)]
struct ActiveBox {
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    /// The head's ink, encoded `(strip_row * strip_width + strip_col)`
    /// and sorted — binary-search membership per screen pixel.
    pixels: Vec<i64>,
    color: Color,
}

/// The ready-to-draw sheet view: strip pixels, scroll map, and the
/// per-note highlight windows, built once per run.
#[derive(Debug, Clone, PartialEq)]
pub struct SheetLayer {
    strip: SheetStrip,
    scroll: ScrollMap,
    /// Highlights sorted by `audio_start` — binary-searchable per frame.
    highlights: Vec<Highlight>,
    /// Longest audio window among the highlights; bounds the backward
    /// scan for still-sounding notes.
    max_window: f64,
    /// Per strip row: does it sit on a staff line? The line-color
    /// override (theme `line_color`) paints exactly these rows.
    line_rows: Vec<bool>,
    /// The detection-proven scroll anchors fed to the map — diagnostic
    /// exposure for the anchor audit's merge replay.
    anchors: Vec<ScrollKnot>,
}

impl SheetLayer {
    /// Builds the layer: strip from the transcribed score's pages,
    /// scroll map from the alignment's warp path, highlights matched to
    /// the score's notes by `(score_start, pitch, track)` — the exact
    /// identity triple the alignment preserves.
    pub fn build(
        score: &TranscribedScore,
        timeline: &AlignedTimeline,
        staves_per_system: usize,
    ) -> Result<SheetLayer, SheetError> {
        let strip = build_strip(score, staves_per_system)?;
        Self::build_with_strip(score, timeline, strip)
    }

    /// Like [`SheetLayer::build`], but reuses an already-built strip —
    /// the printed-duration pass builds one to read head fill from, and
    /// rebuilding would double the strip work.
    pub fn build_with_strip(
        score: &TranscribedScore,
        timeline: &AlignedTimeline,
        mut strip: SheetStrip,
    ) -> Result<SheetLayer, SheetError> {

        // (score_start, pitch, track) → sheet row.
        let mut spot_of: std::collections::HashMap<(u64, u8, u16), usize> =
            std::collections::HashMap::with_capacity(score.notes.len());
        for (index, note) in score.notes.iter().enumerate() {
            spot_of.insert(
                (note.start_time.to_bits(), note.pitch, note.track),
                index,
            );
        }

        // Interior scroll anchors: detection-proven head positions
        // (head ink, ink-snapped spots, or shape-gated chord
        // completions — all riding printed ink) paired with the moment
        // their note sounds. Predictions are excluded — their x is the
        // linear beat fraction itself, the very assumption the anchors
        // exist to replace.
        let anchors: Vec<ScrollKnot> = timeline
            .notes
            .iter()
            .filter_map(|aligned| {
                let index = spot_of
                    .get(&(
                        aligned.score_start.to_bits(),
                        aligned.pitch,
                        aligned.track,
                    ))?;
                let spot = strip.notes.get(*index)?.as_ref()?;
                match spot.origin {
                    NoteSpotOrigin::HeadInk
                    | NoteSpotOrigin::SnappedInk
                    | NoteSpotOrigin::ChordInk
                    | NoteSpotOrigin::ProvenInk => Some(ScrollKnot {
                        time: aligned.audio_start,
                        x: spot.x,
                    }),
                    NoteSpotOrigin::Prediction => None,
                }
            })
            .collect();
        let scroll = ScrollMap::build_with_anchors(&strip.measures, timeline, &anchors);

        let mut highlights = Vec::with_capacity(timeline.notes.len());
        let mut max_window = 0.0_f64;
        for aligned in &timeline.notes {
            let key = (aligned.score_start.to_bits(), aligned.pitch, aligned.track);
            if let Some(index) = spot_of.get(&key) {
                if let Some(Some(spot)) = strip.notes.get(*index) {
                    // Only proven notehead ink lights: a pixel-less
                    // prediction has no ink of its own, and recoloring
                    // by region would paint whatever notation sits at
                    // the guessed position — key signatures, beams,
                    // empty staff. Unproven notes stay dark (the chord
                    // rule is served by completion minting shape-proven
                    // ink upstream, not by lighting guesses here).
                    if spot.pixels.is_empty() {
                        continue;
                    }
                    // A window shorter than a rendered video frame can
                    // fall between frame times and never light up.
                    // Very short notes get a floor of three 30fps
                    // frames — a quick blink, but a seen one.
                    let audio_end = aligned
                        .audio_end
                        .max(aligned.audio_start + MIN_VISIBLE_SECONDS);
                    highlights.push(Highlight {
                        audio_start: aligned.audio_start,
                        audio_end,
                        spot: spot.clone(),
                    });
                    max_window = max_window.max(audio_end - aligned.audio_start);
                }
            }
        }
        Self::adopt_orphan_heads(&mut highlights, &mut strip.heads, &mut max_window);
        Self::adopt_untimed_ghost_heads(&mut highlights, &strip, &scroll, &mut max_window);
        highlights.sort_by(|a, b| {
            a.audio_start
                .partial_cmp(&b.audio_start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Staff-line rows: every band's detected line rows, ±1 px of
        // antialiasing. Bands are staff-anchored, so the rows agree
        // across the whole strip.
        let mut line_rows = vec![false; strip.height as usize];
        for rows in &strip.staff_rows {
            for &row in rows {
                let centre = row.round() as i64;
                for delta in -1..=1 {
                    let row = centre + delta;
                    if row >= 0 && (row as usize) < line_rows.len() {
                        line_rows[row as usize] = true;
                    }
                }
            }
        }

        Ok(SheetLayer {
            strip,
            scroll,
            highlights,
            max_window,
            line_rows,
            anchors,
        })
    }

    /// Chord adoption: a printed notehead the transcription missed
    /// lights with the chord that sounds it.
    ///
    /// The transcriber drops the tucked-in member of a printed
    /// second-cluster more often than any other head — the medley's
    /// final chord transcribed six of its seven printed rings — while
    /// the strip's own head detection still finds the orphan (an
    /// unmatched head). A chord sounds as one and must read as one,
    /// so an orphaned head pitch-adjacent to a lit member (within a
    /// space in y, inside the chord's printed cluster in x) rides that
    /// member's window with its exact ink. Orphans beyond the cluster
    /// are detection noise — clef fragments, double detections — and
    /// stay dark.
    fn adopt_orphan_heads(
        highlights: &mut Vec<Highlight>,
        heads: &mut [crate::ink::Head],
        max_window: &mut f64,
    ) {
        // A head is claimed when the strip matcher paired it to a
        // score note — the `matched` flag, not an ellipse overlap.
        // Fused-second chords ride a mate's tall window (fused-first
        // heads sit inside each other's half-size boxes), so a
        // geometric claim paints a neighbour's ink as taken; the
        // matcher's own pairing is the truth.
        let orphans: Vec<usize> = heads
            .iter()
            .enumerate()
            .filter(|(_, head)| !head.matched)
            .map(|(index, _)| index)
            .collect();
        if orphans.is_empty() {
            return;
        }
        // Chords = highlights sharing a bit-identical audio start (one
        // onset's members map to the same audio instant).
        let mut chords: std::collections::BTreeMap<u64, Vec<usize>> =
            std::collections::BTreeMap::new();
        for (index, highlight) in highlights.iter().enumerate() {
            chords
                .entry(highlight.audio_start.to_bits())
                .or_default()
                .push(index);
        }
        let mut adopted: std::collections::HashSet<(i64, i64)> =
            std::collections::HashSet::new();
        for members in chords.values() {
            for &or_head in &orphans {
                let hcx = heads[or_head].cx;
                let hcy = heads[or_head].cy;
                let key = (hcx.round() as i64, hcy.round() as i64);
                if adopted.contains(&key) {
                    continue;
                }
                // The nearest member in y wins; the cluster gates keep
                // distant strangers out.
                let nearest = members.iter().copied().min_by(|&a, &b| {
                    let da = (highlights[a].spot.y - hcy).abs();
                    let db = (highlights[b].spot.y - hcy).abs();
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                });
                let Some(member) = nearest else {
                    continue;
                };
                let spot = &highlights[member].spot;
                let dx = (spot.x - hcx).abs();
                let dy = (spot.y - hcy).abs();
                if dx > spot.half_w * 2.0 || dy > spot.half_h * 2.5 {
                    continue;
                }
                let mut pixels = heads[or_head].pixels.clone();
                pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
                adopted.insert(key);
                // Adopted: the head is no longer anybody's to take —
                // the ghost pass must not re-adopt it with a scroll
                // window of its own.
                heads[or_head].matched = true;
                let audio_start = highlights[member].audio_start;
                // The orphan holds for as long as the chord's members
                // on its *own* track. A piano chord's hands sound the
                // same onset but release independently, and an orphan
                // riding the far hand's release would hold a strip head
                // past its own voice's end (m9's and m10's second
                // treble heads carried the bass's longer window).
                let track = highlights[member].spot.track;
                let audio_end = members
                    .iter()
                    .filter(|&&index| highlights[index].spot.track == track)
                    .map(|&index| highlights[index].audio_end)
                    .fold(f64::NEG_INFINITY, f64::max);
                highlights.push(Highlight {
                    audio_start,
                    audio_end,
                    spot: NoteSpot {
                        x: hcx,
                        y: hcy,
                        half_w: spot.half_w,
                        half_h: spot.half_h,
                        pixels,
                        // The chord vouches: same rule as completion.
                        origin: NoteSpotOrigin::ChordInk,
                        track: spot.track,
                    },
                });
                *max_window = (*max_window).max(audio_end - audio_start);
            }
        }
    }    /// Detected noteheads the score never transcribed: a single-note
    /// onset — not a chord's tucked-in member, which
    /// [`Self::adopt_orphan_heads`] covers — that the OMR dropped
    /// from the sheet but the strip's head detection still found
    /// (m4's B3, and the handful of other single notes that print
    /// with no sheet row). The note sounds in the recording, so it
    /// must light; there is simply no score row to ride.
    ///
    /// Its column inside its measure box fixes its place on the strip;
    /// the scroll map the playhead follows — the same piecewise map the
    /// user watches — turns that column and its value run into audio
    /// instants, so the ghost lights exactly when the playhead reaches
    /// it and releases when it reaches the next column. Its value runs
    /// to the next printed column on the same staff (staves are ~6
    /// spaces apart, so a 4.5-space y window keeps the search on the
    /// ghost's own staff) or to the measure's end.
    fn adopt_untimed_ghost_heads(
        highlights: &mut Vec<Highlight>,
        strip: &SheetStrip,
        scroll: &ScrollMap,
        max_window: &mut f64,
    ) {
        // A head is claimed by the strip's own pairing — `matched`
        // (set by the matcher or the orphan adoption above) — not by
        // whether it sits inside a spot's half-size ellipse. The
        // ellipse is a head-scale reach: a fused-second head rides
        // its mate's tall window and "inside" there paints real ink
        // as taken. The matcher's pairing is the truth.
        for head in &strip.heads {
            if head.matched {
                continue;
            }
            let Some(box_) = strip
                .measures
                .iter()
                .find(|b| head.cx >= b.x0 && head.cx < b.x1)
            else {
                continue;
            };
            let span = box_.x1 - box_.x0;
            if span <= 0.0 {
                continue;
            }
            // Value: the run of horizontal ink to the next head on the
            // same staff (staves sit ~6 spaces apart, so a 4.5-space y
            // window keeps the search on the ghost's own staff). A
            // chord prints its members a pixel or a space apart on one
            // column, so the next column must be past a
            // half-space offset or the mate's itself — the chord
            // releases at the next onset, not at its own right edge —
            // and heads in the same cluster share that release. Real
            // columns can print past the barline — a measure-final
            // note releases at the next measure's onset, not at the
            // bar edge — so the measure's end is only the fallback for
            // a strip's last lone head. Space from the band's own
            // staff lines.
            let space = strip
                .staff_rows
                .get(box_.band)
                .and_then(|rows| rows.first().map(|top| rows[1] - top))
                .unwrap_or(21.0);
            let next_x = strip
                .heads
                .iter()
                .filter(|other| other.cx > head.cx + space * 0.55)
                .filter(|other| (other.cy - head.cy).abs() <= 4.5 * space)
                .map(|other| other.cx)
                .reduce(f32::min)
                .unwrap_or(box_.x1);
            let value_x = (next_x - head.cx).max(space * 0.25);
            let audio_start = scroll.t_at(head.cx);
            let audio_end = scroll
                .t_at(head.cx + value_x)
                .max(audio_start + MIN_VISIBLE_SECONDS);

            let mut pixels = head.pixels.clone();
            pixels.sort_unstable_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            let (min_x, min_y) = pixels
                .iter()
                .copied()
                .reduce(|acc, p| (acc.0.min(p.0), acc.1.min(p.1)))
                .unwrap_or((0, 0));
            let (max_x, max_y) = pixels
                .iter()
                .copied()
                .reduce(|acc, p| (acc.0.max(p.0), acc.1.max(p.1)))
                .unwrap_or((0, 0));
            highlights.push(Highlight {
                audio_start,
                audio_end,
                spot: NoteSpot {
                    x: head.cx,
                    y: head.cy,
                    half_w: f32::max(1.0, ((max_x - min_x) as f32 + 1.0) * 0.5),
                    half_h: f32::max(1.0, ((max_y - min_y) as f32 + 1.0) * 0.5),
                    pixels,
                    origin: NoteSpotOrigin::ChordInk,
                    track: 0,
                },
            });
            *max_window = (*max_window).max(audio_end - audio_start);
        }
    }

    /// The underlying strip (geometry + pixels) — for probes and tests.
    pub fn strip(&self) -> &SheetStrip {
        &self.strip
    }

    /// Strip x the playhead sits at for audio time `now` — the scroll
    /// map's raw answer, for diagnostics and cross-checks.
    pub fn playhead_x_at(&self, now: f64) -> f64 {
        f64::from(self.scroll.x_at(now))
    }

    /// The scroll map's anchors — audio time / strip x — for
    /// diagnostics.
    pub fn scroll_knots(&self) -> &[ScrollKnot] {
        self.scroll.knots()
    }

    /// Notes that carry highlight geometry, of all aligned notes.
    pub fn highlighted_notes(&self) -> usize {
        self.highlights.len()
    }

    /// The highlight windows — each note's aligned audio span plus its
    /// strip spot — for probes that verify the rendered video (which
    /// notes must be mint at a given time, and where on screen).
    pub fn highlights(&self) -> &[Highlight] {
        &self.highlights
    }

    /// The strip's measure boxes — the box-edge scroll candidates the
    /// map merges with the note anchors. Diagnostic: the anchor audit
    /// re-plays the merge to read crawl-burst windows against the raw
    /// candidates.
    pub fn measure_boxes(&self) -> &[MeasureBox] {
        &self.strip.measures
    }

    /// The raw detection-proven anchors the scroll map merged with the
    /// box edges — the map's knot inputs, before any windowing.
    pub fn scroll_anchor_inputs(&self) -> &[ScrollKnot] {
        &self.anchors
    }

    /// Draws the sheet band over `frame` (RGBA8, `canvas` pixels) for
    /// audio time `now`. `band` is the normalized screen region the
    /// sheet occupies — everything outside it is left untouched.
    pub fn draw(&self, frame: &mut [u8], canvas: (u32, u32), band: Rect, now: f64, config: &RenderConfig) {
        let (canvas_w, canvas_h) = canvas;
        let bx = (band.x * canvas_w as f32).round().max(0.0) as u32;
        let by = (band.y * canvas_h as f32).round().max(0.0) as u32;
        let bw = ((band.width * canvas_w as f32).round() as u32)
            .min(canvas_w.saturating_sub(bx))
            .max(1);
        let bh = ((band.height * canvas_h as f32).round() as u32)
            .min(canvas_h.saturating_sub(by))
            .max(1);

        let scale = bh as f32 / self.strip.height as f32;
        let inv_scale = 1.0 / scale.max(1e-6);
        // Strip x at the band's left edge: the playhead's strip position
        // minus the read-ahead the anchor fraction implies.
        let playhead_x = scroll_px(bx, bw, PLAYHEAD_FRACTION);
        let scroll_left = self.scroll.x_at(now) - (playhead_x - bx as f32) * inv_scale;

        // Notes sounding now, as screen-space boxes.
        let theme = &config.theme;
        let strip_w = self.strip.width as i64;
        let mut active: Vec<ActiveBox> = Vec::with_capacity(8);
        let upper = self
            .highlights
            .partition_point(|highlight| highlight.audio_start <= now);
        let cutoff = now - self.max_window;
        let lower = self.highlights[..upper]
            .partition_point(|highlight| highlight.audio_start <= cutoff);
        for highlight in &self.highlights[lower..upper] {
            if highlight.audio_end <= now {
                continue;
            }
            let spot = &highlight.spot;
            let x0 = playhead_screen_x(spot.x - spot.half_w, bx, scroll_left, scale);
            let x1 = playhead_screen_x(spot.x + spot.half_w, bx, scroll_left, scale);
            let y0 = by as f32 + (spot.y - spot.half_h) * scale;
            let y1 = by as f32 + (spot.y + spot.half_h) * scale;
            // The spot's head pixels arrive row-sorted; lexicographic
            // (row, col) order maps directly onto sorted strip keys.
            let pixels: Vec<i64> = spot
                .pixels
                .iter()
                .map(|&(x, y)| i64::from(y) * strip_w + i64::from(x))
                .collect();
            active.push(ActiveBox {
                x0,
                x1,
                y0,
                y1,
                pixels,
                color: theme.track_color(spot.track),
            });
        }

        let opacity = config.opacity.clamp(0.0, 1.0);
        let strip_h = self.strip.height;
        // Strip pixels per screen pixel per axis, rounded up: the
        // footprint an exact-pixel membership check must cover.
        let footprint = (inv_scale.ceil() as i64).max(1);

        // Style inks. The strip raster is black ink on white paper;
        // ink coverage (1 − min channel) recolors every pixel into
        // theme colors while keeping its printed shape. The paper
        // layer's own alpha lets the video show through the paper
        // while the ink stays strong.
        let paper = theme.paper_color;
        let ink = theme.ink_color;
        let line = theme.line_color.unwrap_or(theme.ink_color);
        let paper_alpha = theme.paper_opacity.clamp(0.0, 1.0);
        let fade = theme.edge_fade.clamp(0.0, 0.45);
        let smoke = theme.smoke.clamp(0.0, 1.0);
        let fade_px = (fade * bh as f32).max(1.0);

        for row in by..by + bh {
            let strip_row = ((row - by) as f32 * inv_scale) as u32;
            let outside_vertically = strip_row >= strip_h;
            // Edge fade: smoothstep from the band's top/bottom edges
            // into the core, so the paper melts into the video instead
            // of ending in a hard line.
            let mut weight = opacity;
            let mut fade_frac = 1.0_f32;
            if fade > 0.0 {
                let from_top = (row - by + 1) as f32 / fade_px;
                let from_bottom = (by + bh - row) as f32 / fade_px;
                fade_frac = from_top.min(from_bottom).clamp(0.0, 1.0);
                fade_frac = fade_frac * fade_frac * (3.0 - 2.0 * fade_frac);
                weight *= fade_frac;
            }
            // Boxes covering this row (there are only a few).
            let mut row_boxes: Vec<&ActiveBox> = Vec::with_capacity(active.len());
            for active_box in &active {
                if (row as f32) >= active_box.y0.floor() && (row as f32) < active_box.y1.ceil() {
                    row_boxes.push(active_box);
                }
            }
            for col in bx..bx + bw {
                let strip_col = (scroll_left + (col - bx) as f32 * inv_scale) as i64;
                // Smoke: value noise thins the paper (everywhere a
                // little, in the fade zone a lot) so the band breathes
                // like fog instead of sitting as a flat rectangle.
                let mut paper_a = paper_alpha;
                let mut row_weight = weight;
                if smoke > 0.0 {
                    let n = noise2(col as f32 / 24.0, row as f32 / 24.0);
                    paper_a *= 1.0 - smoke * 0.3 * n;
                    row_weight *= 1.0 - smoke * 0.5 * n * (1.0 - fade_frac);
                }
                let mut coverage = 0.0_f32;
                let mut accent: Option<Color> = None;
                let line_row = !outside_vertically && self.line_rows[strip_row.min(strip_h - 1) as usize];
                if !outside_vertically && strip_col >= 0 && strip_col < strip_w {
                    let index = ((strip_row as i64 * strip_w + strip_col) * 4) as usize;
                    let (r, g, b) = (
                        self.strip.rgba[index],
                        self.strip.rgba[index + 1],
                        self.strip.rgba[index + 2],
                    );
                    coverage = 1.0 - r.min(g).min(b) as f32 / 255.0;
                    // Highlight: exact head-pixel membership, exactly
                    // as before — only the ink it wins changes color.
                    for active_box in &row_boxes {
                        if (col as f32) >= active_box.x0.floor()
                            && (col as f32) < active_box.x1.ceil()
                        {
                            // Hard gate: no proven pixels, no
                            // recolor. (The layer build already drops
                            // pixel-less predictions; this keeps the
                            // invariant local.)
                            if active_box.pixels.is_empty() {
                                continue;
                            }
                            // The screen pixel covers a small
                            // rectangle of strip pixels (one per
                            // axis, rounded up). It recolors when
                            // ANY strip pixel under it is the
                            // head's ink — at 1:1 one pixel, at
                            // the usual 0.8× band scale a 2×2
                            // block, in shrunken test canvases
                            // more.
                            let mut hit = false;
                            for drow in 0..footprint {
                                for dcol in 0..footprint {
                                    let key = i64::from(strip_row + drow as u32)
                                        * strip_w
                                        + strip_col
                                        + dcol;
                                    if active_box.pixels.binary_search(&key).is_ok() {
                                        hit = true;
                                        break;
                                    }
                                }
                                if hit {
                                    break;
                                }
                            }
                            if hit {
                                accent = Some(active_box.color);
                                break;
                            }
                        }
                    }
                }
                let ink_color = accent.unwrap_or(if line_row { line } else { ink });
                // The convex blend: ink at full band weight, paper at
                // its own alpha, the video showing through whatever is
                // left. With default colors and no fade this is the
                // old `frame × (1−opacity) + band × opacity`.
                let a_ink = row_weight * coverage;
                let a_paper = row_weight * paper_a * (1.0 - coverage);
                let keep = 1.0 - a_ink - a_paper;
                let out = (row as usize * canvas_w as usize + col as usize) * 4;
                let mut or = ink_color.r * 255.0 * a_ink
                    + paper.r * 255.0 * a_paper
                    + f32::from(frame[out]) * keep;
                let mut og = ink_color.g * 255.0 * a_ink
                    + paper.g * 255.0 * a_paper
                    + f32::from(frame[out + 1]) * keep;
                let mut ob = ink_color.b * 255.0 * a_ink
                    + paper.b * 255.0 * a_paper
                    + f32::from(frame[out + 2]) * keep;

                // The playhead line, over everything.
                if (col as f32) >= playhead_x && (col as f32) < playhead_x + PLAYHEAD_LINE_WIDTH {
                    let grid = &config.theme.grid_color;
                    or = lerp_channel(or, grid.r, PLAYHEAD_LINE_STRENGTH);
                    og = lerp_channel(og, grid.g, PLAYHEAD_LINE_STRENGTH);
                    ob = lerp_channel(ob, grid.b, PLAYHEAD_LINE_STRENGTH);
                }

                frame[out] = or.round().clamp(0.0, 255.0) as u8;
                frame[out + 1] = og.round().clamp(0.0, 255.0) as u8;
                frame[out + 2] = ob.round().clamp(0.0, 255.0) as u8;
                frame[out + 3] = 255;
            }
        }
    }
}

/// Smooth deterministic value noise in [0, 1): a hashed integer
/// lattice with bilinear smoothing — the smoke behind the notes.
fn noise2(x: f32, y: f32) -> f32 {
    let xi = x.floor();
    let yi = y.floor();
    let xf = x - xi;
    let yf = y - yi;
    let lattice = |ix: i32, iy: i32| -> f32 {
        let mut n = ix
            .wrapping_mul(374761393)
            .wrapping_add(iy.wrapping_mul(668265263));
        n = (n ^ (n >> 13)).wrapping_mul(1274126177);
        n ^= n >> 16;
        (n & 0xFFFF) as f32 / 65535.0
    };
    let (ix, iy) = (xi as i32, yi as i32);
    let u = xf * xf * (3.0 - 2.0 * xf);
    let v = yf * yf * (3.0 - 2.0 * yf);
    let a = lattice(ix, iy);
    let b = lattice(ix + 1, iy);
    let c = lattice(ix, iy + 1);
    let d = lattice(ix + 1, iy + 1);
    a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v
}

fn scroll_px(bx: u32, bw: u32, fraction: f32) -> f32 {
    bx as f32 + bw as f32 * fraction
}

/// Screen x of a strip x for this frame's scroll position.
fn playhead_screen_x(strip_x: f32, bx: u32, scroll_left: f32, scale: f32) -> f32 {
    bx as f32 + (strip_x - scroll_left) * scale
}

/// Blends one f32 channel toward a `Color` channel (0.0–1.0) by `alpha`.
fn lerp_channel(from: f32, to: f32, alpha: f32) -> f32 {
    from + (to * 255.0 - from) * alpha
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_core::{MeasureSpan, NoteEvent, SheetNoteMeta};

    /// A 2-measure one-staff page, synthetic but detection-friendly:
    /// five lines, two barlines, and a notehead-sized blob under each
    /// note's spot (note 1 sits one space below the bottom line, note 2
    /// right on it — the blob fuses with the staff line there, which
    /// is the case the snap's bridge logic exists for). With no blobs
    /// the recolor tests used to pass by lighting the staff line a
    /// too-big box reached — the defect they exist to catch.
    fn tiny_page() -> PageImage {
        let width = 300_usize;
        let height = 60_usize;
        let mut rgba = vec![255_u8; width * height * 4];
        let fill = |x: usize, y: usize, rgba: &mut [u8]| {
            let index = (y * width + x) * 4;
            rgba[index] = 20;
            rgba[index + 1] = 20;
            rgba[index + 2] = 20;
            rgba[index + 3] = 255;
        };
        for line in 0..5 {
            for x in 0..width {
                fill(x, 10 + line * 10, &mut rgba); // lines at 10,20,30,40,50
            }
        }
        for x in [20, 160, 300 - 1] {
            for y in 10..50 {
                fill(x, y, &mut rgba);
            }
        }
        // Notehead blobs (axis-aligned ellipses) at the two notes'
        // positions: ~x=105 (8.5 spaces past the first measure box —
        // outside the header false-positive zone, where real
        // engraving also keeps the system's first notehead) and
        // ~x=230 (halfway through measure 2), on the bottom staff
        // line. Note 0's beat-0 prediction sits at its measure box's
        // left edge, left of every head — the system-start case the
        // matcher's extension rule exists for.
        for (cx, cy) in [(105_usize, 50_usize), (230, 50)] {
            for y in (cy - 4)..=(cy + 4) {
                for x in (cx - 6)..=(cx + 6) {
                    let dx = (x as f32 - cx as f32) / 6.0;
                    let dy = (y as f32 - cy as f32) / 4.0;
                    if dx * dx + dy * dy <= 1.0 {
                        fill(x, y, &mut rgba);
                    }
                }
            }
        }
        PageImage {
            width: width as u32,
            height: height as u32,
            rgba,
        }
    }

    fn tiny_score() -> TranscribedScore {
        let note = |pitch, start, track| NoteEvent {
            pitch,
            start_time: start,
            end_time: start + 1.0,
            velocity: 100,
            track,
            instrument: None,
        };
        let meta = |measure, step, octave| SheetNoteMeta {
            page: 0,
            measure,
            staff: 1,
            step,
            alter: 0,
            octave,
            bottom_line_diatonic: 30, // treble: bottom line = E4
            position_q: 0.0,
            measure_len_q: 4.0,
        };
        TranscribedScore {
            notes: vec![note(60, 0.0, 0), note(64, 4.0, 0)],
            sheet: vec![meta(0, 0, 4), meta(1, 2, 4)],
            pages: vec![scoreline_pdf_input::PageTranscription {
                image: Some(tiny_page()),
                notes: Vec::new(),
                sheet: Vec::new(),
                measures: vec![
                    MeasureSpan { measure: 0, start_time: 0.0, duration: 4.0, length_q: 4.0 },
                    MeasureSpan { measure: 1, start_time: 4.0, duration: 4.0, length_q: 4.0 },
                ],
            }],
            measures: vec![
                MeasureSpan { measure: 0, start_time: 0.0, duration: 4.0, length_q: 4.0 },
                MeasureSpan { measure: 1, start_time: 4.0, duration: 4.0, length_q: 4.0 },
            ],
            staves_per_system: 1,
        }
    }

    fn aligned(score_start: f64, track: u16) -> AlignedNoteEvent {
        AlignedNoteEvent {
            pitch: if score_start < 2.0 { 60 } else { 64 },
            audio_start: score_start,
            audio_end: score_start + 1.0,
            score_start,
            score_end: score_start + 1.0,
            velocity: 100,
            track,
            confidence: 1.0,
        }
    }

    use scoreline_core::AlignedNoteEvent;
    use scoreline_pdf_input::PageImage;

    #[test]
    fn build_matches_highlights_by_score_identity() {
        let score = tiny_score();
        let timeline = AlignedTimeline::new(vec![aligned(0.0, 0), aligned(4.0, 0)], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");
        assert_eq!(layer.strip().measures.len(), 2, "two boxes");
        assert_eq!(layer.highlighted_notes(), 2, "both aligned notes matched");
    }

    #[test]
    fn a_chord_adopts_its_untranscribed_second() {
        // The medley's final chord: the transcriber dropped the
        // tucked-in member of a printed second-cluster, and the strip
        // detected the orphan ring no score note claims. The chord
        // sounds as one, so the orphan rides the chord's window with
        // its exact ink; a head outside any chord's cluster stays
        // dark.
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Hollow,
            matched,
        };
        let spot = |x: f32, y: f32| NoteSpot {
            x,
            y,
            half_w: 14.0,
            half_h: 10.5,
            pixels: vec![(5, 5), (6, 5)],
            origin: NoteSpotOrigin::HeadInk,
            track: 1,
        };
        let highlight = |x: f32, y: f32, start: f64| Highlight {
            audio_start: start,
            audio_end: start + 3.0,
            spot: spot(x, y),
        };
        let mut highlights = vec![
            highlight(100.0, 100.0, 10.0), // chord member
            highlight(100.0, 121.0, 10.0), // chord member a step up
            highlight(300.0, 100.0, 5.0),  // an earlier note elsewhere
        ];
        let mut heads = vec![
            head(100.0, 100.0, true), // claimed by the first member
            head(119.0, 110.5, false), // the untranscribed second, tucked right
            head(150.0, 400.0, false), // far from every chord — noise
        ];
        let mut max_window = 3.0;
        SheetLayer::adopt_orphan_heads(&mut highlights, &mut heads, &mut max_window);
        assert_eq!(
            highlights.len(),
            4,
            "one orphan adopted: {highlights:?}"
        );
        let adopted = &highlights[3];
        assert_eq!(adopted.audio_start, 10.0, "rides the chord's window");
        assert_eq!(adopted.audio_end, 13.0);
        assert_eq!(adopted.spot.x, 119.0, "sits on the orphan head");
        assert_eq!(adopted.spot.pixels.len(), 5, "recolors the head's exact ink");
        assert!((max_window - 3.0).abs() < 1e-9, "window unchanged");
    }

    #[test]
    fn a_lone_untranscribed_head_still_lights() {
        // The OMR dropped a single note — not a chord's tucked-in
        // member, but a whole onset the sheet prints with no score
        // row (m4's B3). The ghost pass gives it a window from the
        // scroll map itself: the playhead reaches its printed column
        // at `t_at`, and the run of ink to the measure's end bounds
        // its release.
        let head = |cx: f32, cy: f32, matched: bool| crate::ink::Head {
            object_index: 0,
            pixels: vec![(0, 0), (1, 0), (2, 0), (0, 1), (1, 1)],
            cx,
            cy,
            kind: crate::ink::HeadKind::Filled,
            matched,
        };
        let claimed = NoteSpot {
            x: 100.0,
            y: 50.0,
            half_w: 16.0,
            half_h: 12.0,
            pixels: vec![(5, 5), (6, 5)],
            origin: NoteSpotOrigin::HeadInk,
            track: 0,
        };
        let highlights = vec![Highlight {
            audio_start: 0.0,
            audio_end: 1.0,
            spot: claimed.clone(),
        }];
        // Identity score→audio map (score_hop 1.0 s): a measure spanning
        // score 0..4 maps linearly onto audio 0..4, so every t_at below
        // is exact.
        let timeline = AlignedTimeline::new(
            vec![aligned(0.0, 0), aligned(4.0, 0)],
            10.0,
            44_100,
            vec![],
        )
        .with_score_map((0..=10).map(|f| f as f64).collect(), 1.0);
        let boxed = crate::strip::MeasureBox {
            measure: 0,
            x0: 0.0,
            x1: 400.0,
            score_start: 0.0,
            score_end: 4.0,
            band: 0,
        };
        let strip = SheetStrip {
            rgba: Vec::new(),
            width: 400,
            height: 60,
            measures: vec![boxed],
            measure_runs: vec![crate::strip::MeasureRun {
                measure: 0,
                system: 0,
                x0: 0.0,
                x1: 400.0,
            }],
            notes: vec![Some(claimed)],
            skipped_notes: 0,
            ink_snapped: 0,
            inkless_notes: 0,
            heads_matched: 1,
            chord_completed: 0,
            self_proved: 0,
            rescued: 0,
            unmatched_heads: 1,
            rejected_cores: Vec::new(),
            objects: Vec::new(),
            heads: vec![
                head(100.0, 50.0, true), // claimed by the score note
                head(250.0, 50.0, false), // the untranscribed ghost
            ],
            staff_rows: vec![vec![40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0]],
            note_space: vec![Some(10.0)],
        };
        let scroll = ScrollMap::build_with_anchors(&strip.measures, &timeline, &[]);
        let mut highlights = highlights;
        let mut max_window = 1.0; // the claimed note's own span
        SheetLayer::adopt_untimed_ghost_heads(&mut highlights, &strip, &scroll, &mut max_window);
        assert_eq!(highlights.len(), 2, "ghost adopted: {highlights:?}");
        let ghost = &highlights[1];
        assert_eq!(ghost.spot.x, 250.0, "sits on the ghost head");
        assert_eq!(ghost.spot.pixels.len(), 5, "recolors the head's exact ink");
        // Ghost at x 250/400 of the 4-second measure, releasing at the
        // measure's end (no next head to the right).
        assert!((ghost.audio_start - 2.5).abs() < 1e-6, "start via scroll: {}", ghost.audio_start);
        assert!((ghost.audio_end - 4.0).abs() < 1e-6, "release via scroll: {}", ghost.audio_end);
        assert!((max_window - 1.5).abs() < 1e-9, "max window grows to the ghost's span");
    }

    #[test]
    fn zero_length_window_still_lights_up() {
        // The alignment can hand back audio_end == audio_start for very
        // short notes. The note must still flash: the layer floors the
        // window at two 30fps frames so a rendered frame time inside it
        // exists.
        let score = tiny_score();
        let mut event = aligned(0.0, 0);
        event.audio_end = event.audio_start; // degenerate window
        let timeline = AlignedTimeline::new(vec![event], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");

        let (w, h) = (120_u32, 90_u32);
        let mut frame = vec![0_u8; (w * h * 4) as usize];
        let config = RenderConfig::default();
        // One 30fps frame past the note's start — with the floor the
        // window covers it; without, `now >= audio_end` skips the note.
        layer.draw(&mut frame, (w, h), Rect::new(0.0, 0.0, 1.0, 0.5), 1.0 / 30.0, &config);
        let any_accent = frame[..45 * w as usize * 4]
            .chunks(4)
            .any(|px| px[0] < 120 && px[1] > 150 && px[2] > 100);
        assert!(any_accent, "zero-length window must still highlight at its start");
    }

    #[test]
    fn draw_recolors_sounding_ink_and_leaves_paper() {
        let score = tiny_score();
        let timeline = AlignedTimeline::new(vec![aligned(0.0, 0)], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");

        let (w, h) = (120_u32, 90_u32);
        let mut frame = vec![0_u8; (w * h * 4) as usize]; // black canvas
        let config = RenderConfig::default();
        layer.draw(&mut frame, (w, h), Rect::new(0.0, 0.0, 1.0, 0.5), 0.5, &config);

        // The band is 45 rows tall. Somewhere in it the note's ink is
        // now mint (track 0 #41D1A7): green high, red modest — a hue
        // neither the paper (255,255,255) nor the raw ink (20,20,20)
        // can produce.
        let any_accent = frame[..45 * w as usize * 4]
            .chunks(4)
            .any(|px| px[0] < 120 && px[1] > 150 && px[2] > 100);
        assert!(any_accent, "sounding note's ink must show the track color");

        // Below the band the video shows through untouched.
        assert!(
            frame[70 * w as usize * 4..].chunks(4).all(|px| px[..3] == [0, 0, 0]),
            "rows below the band stay video"
        );
    }

    #[test]
    fn draw_scrolls_with_time_and_keeps_the_video_below() {
        let score = tiny_score();
        let timeline = AlignedTimeline::new(vec![aligned(100.0, 0)], 10.0, 44_100, vec![]);
        let layer = SheetLayer::build(&score, &timeline, 1).expect("builds");
        let (w, h) = (60_u32, 30_u32);
        let mut frame = vec![7_u8; (w * h * 4) as usize];
        let config = RenderConfig::default();
        layer.draw(&mut frame, (w, h), Rect::new(0.0, 0.0, 1.0, 0.5), 0.0, &config);

        // Band rows show paper (bright); rows below stay video (7).
        let band_pixels = &frame[..15 * w as usize * 4];
        let paper = band_pixels
            .chunks(4)
            .filter(|px| px[0] > 200 && px[1] > 200 && px[2] > 200)
            .count();
        assert!(paper > w as usize * 5, "band is mostly paper: {paper}");
        assert!(
            frame[20 * w as usize * 4..]
                .chunks(4)
                .all(|px| px[0] == 7 && px[1] == 7 && px[2] == 7),
            "below the band, the video is untouched"
        );
    }
}
