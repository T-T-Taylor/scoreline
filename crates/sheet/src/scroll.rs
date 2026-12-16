//! The scroll map: recording time → strip pixels.
//!
//! The chain is two piecewise-linear maps composed:
//!
//! * **alignment warp** — score seconds → audio seconds. The
//!   alignment exports the mapping its note windows were built with
//!   (score frame → audio seconds, on the extractor's own frame
//!   clock); that is the authority. It covers rest-only measures and
//!   held-note spans where no note anchors exist, and it carries the
//!   artist's rubato — and because it is the *same* mapping the
//!   highlights use, the playhead cannot trail or outrun the lights.
//!   Hand-built timelines without a map derive one from the warp path
//!   on a duration-per-frame clock (test fidelity only).
//! * **measure boxes** — strip x → score seconds. Each box carries its
//!   score-time window (the strip builder derives it from the merged
//!   measure spans), so a box's left edge is a knot at its segment's
//!   start; between knots the strip scrolls linearly, matching how
//!   note positions are laid out (beat fraction across the box).
//!
//! The result is monotone by construction: the warp is monotone (DTW
//! disorder is checked at alignment time), boxes advance left-to-right.
//!
//! A final interpolation stage keeps the *position* of every anchor
//! exact while making the *motion* continuous: noteheads printed on
//! the strip do not sit at linear beat fractions (engraving spaces by
//! context), so the exact anchor curve has sharp velocity changes.
//! A monotone cubic Hermite curve through the merged knots keeps
//! each anchor's position at its sounding instant at ordinary tempos
//! — the playhead is on each head when it sounds — while its C1
//! velocity turns a pinball snap into a short accel/decel. Sampling
//! that curve on the map's own grid keeps `x_at`/`t_at`
//! piecewise-linear inverses. A final
//! velocity cap keeps a genuinely fast run (a 16th-note flourish, a
//! skipped printed measure) from strobing across the band: the paper
//! may trail the exact anchor by a notehead during the burst, then
//! catch up — a bounded, readable lag instead of a 60-px frame jump.
//!
//! No anchor is leaned toward the box clock. When the OMR merges
//! printed measures and drops one's notes, the surviving notes keep
//! their aligned onsets and their printed columns: the score must
//! cross the unplayed measure quickly to arrive on the sounding note
//! with the audio, not linger a measure behind and then skip ahead.
//! The cubic paces that crossing; it does not postpone it.

use scoreline_core::AlignedTimeline;

use crate::strip::MeasureBox;

/// The scroll map's own sample rate. The hermite curve through the
/// anchors is sampled on this grid and the samples are kept as the
/// map's knots, so the piecewise-linear map approximates the curve
/// everywhere and passes through every anchor exactly (anchor times are
/// emitted as knots). 60 samples/s is comfortably past the 30 fps
/// render grid, so no frame ever steps over a knot interior the curve
/// decided to place.
const SCROLL_SAMPLE_HZ: f64 = 60.0;
/// Hard ceiling on paper speed, strip px per second. Ordinary scrolling
/// is 100–200 px/s; a fast 16th run is 400–700. Above ~1100 the paper
/// crosses a whole notehead per 30 fps frame and reads as a jump. The
/// limiter spreads such a burst over the surrounding time and trails
/// the exact anchor for a few frames instead of strobing.
const SCROLL_MAX_PX_S: f64 = 1100.0;
/// Ceiling on paper acceleration, strip px/s². Bounds the snap into and
/// out of a burst: 12 000 reaches full speed in ~0.09 s, fast enough
/// for any musical run but too slow for a single-frame teleport.
const SCROLL_MAX_ACCEL_PX_S2: f64 = 12_000.0;
/// Critically-damped tracking gains for the pacing pass (position,
/// velocity). The feed-forward term follows the target's own speed; the
/// feedback terms pull back any accumulated lag without overshoot.
const SCROLL_TRACK_POSITION: f64 = 50.0;
const SCROLL_TRACK_VELOCITY: f64 = 18.0;

/// One scroll anchor: at audio time `.0` the playhead is at strip x `.1`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollKnot {
    /// Audio (recording) time, seconds.
    pub time: f64,
    /// Strip x at that moment, px.
    pub x: f32,
}

/// Audio time → strip x, piecewise-linear through measure anchors.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrollMap {
    knots: Vec<ScrollKnot>,
}

impl ScrollMap {
    /// The anchors — audio time / strip x pairs — for diagnostics.
    pub fn knots(&self) -> &[ScrollKnot] {
        &self.knots
    }
    /// Builds the map from the strip's measure boxes — each already
    /// carrying its score-time window — and the alignment's warp path.
    ///
    /// A timeline without a warp path falls back to a global tempo
    /// ratio, mapping score time → audio time by one linear stretch.
    pub fn build(boxes: &[MeasureBox], timeline: &AlignedTimeline) -> ScrollMap {
        Self::build_with_anchors(boxes, timeline, &[])
    }

    /// Builds the map with detection-proven interior anchors: strip
    /// positions of noteheads the pixel detector found, each paired
    /// with the audio moment its note sounds. Between box edges the
    /// printed notes do not sit at linear beat fractions (engraving
    /// spaces by context, and a box's left edge starts at the barline
    /// while its first head sits past the clef and key signature), so
    /// a purely linear sweep reaches each printed head at the wrong
    /// moment — lights run ahead of the playhead, then the scroll
    /// races to catch up. Anchors put the playhead on each proven
    /// head exactly when that note sounds; predictions are excluded
    /// (their x is the linear fraction itself, unproven against ink).
    pub fn build_with_anchors(
        boxes: &[MeasureBox],
        timeline: &AlignedTimeline,
        anchors: &[ScrollKnot],
    ) -> ScrollMap {
        // Score time → audio time. The alignment exports the mapping
        // its own note windows were built with — on the extractor's
        // frame clock — and that is authoritative: deriving a hop from
        // the path and audio_duration disagrees with it (tail padding
        // alone skews the clock several percent), and a playhead on
        // the wrong clock trails notes that have already lit.
        //
        // Without the exported map (hand-built timelines), derive a
        // hop from the path itself so the map never needs to know the
        // chroma config: ±1 frame (~10 ms) is invisible there.
        let max_audio = timeline
            .warp_path
            .iter()
            .map(|&(_, audio)| audio)
            .max()
            .unwrap_or(0);
        let hop = if max_audio > 0 {
            timeline.audio_duration / (max_audio + 1) as f64
        } else {
            0.0
        };
        let max_score = timeline
            .warp_path
            .iter()
            .map(|&(score, _)| score)
            .max()
            .unwrap_or(0);
        let mut audio_at: Vec<f64> = Vec::new();
        if hop > 0.0 && timeline.audio_at_score(0.0).is_none() {
            audio_at.resize(max_score + 1, f64::NAN);
            for &(score, audio) in &timeline.warp_path {
                let time = audio as f64 * hop;
                let slot = &mut audio_at[score.min(max_score)];
                if slot.is_nan() || *slot > time {
                    *slot = time;
                }
            }
            // Fill unsampled frames from their nearest sampled left
            // neighbor (warp holds within repeated frames).
            let mut last = 0.0_f64;
            for slot in &mut audio_at {
                if slot.is_nan() {
                    *slot = last;
                } else {
                    last = *slot;
                }
            }
        }

        // Else one global stretch (score duration → audio duration).
        let score_duration = boxes
            .last()
            .map_or(0.0, |box_| box_.score_end.max(box_.score_start));
        let stretch = if score_duration > 0.0 {
            timeline.audio_duration / score_duration
        } else {
            1.0
        };
        let audio_time_of = |score_time: f64| -> f64 {
            if let Some(time) = timeline.audio_at_score(score_time) {
                return time;
            }
            if !audio_at.is_empty() && hop > 0.0 {
                let frame = ((score_time / hop).round() as usize).min(audio_at.len() - 1);
                audio_at[frame]
            } else {
                score_time * stretch
            }
        };

        // Anchors: each box's left edge at its segment's start, then a
        // final end anchor at the last box's right edge so the strip
        // rests after playing out, not at the final barline. Audio
        // times are clipped monotone so lerp stays a function.
        let mut edges: Vec<ScrollKnot> = Vec::with_capacity(boxes.len() + 1);
        let mut last_time = 0.0_f64;
        for measure_box in boxes {
            let time = audio_time_of(measure_box.score_start).max(last_time);
            last_time = time;
            edges.push(ScrollKnot {
                time,
                x: measure_box.x0,
            });
        }
        if let Some(last_box) = boxes.last() {
            let time = audio_time_of(last_box.score_end).max(last_time);
            edges.push(ScrollKnot {
                time,
                x: last_box.x1,
            });
        }

        // Merge box edges with the detection anchors and enforce
        // monotonicity in both axes. Within a ~frame-wide window the
        // furthest x wins: a first-beat anchor sits well past its
        // box's left edge (which is at the barline, before the clef
        // and key signature), and keeping both would scroll those
        // pixels in zero time. Anchors that do not advance x (an
        // onset whose printed head is shared with an earlier one) are
        // dropped — there is no better position the print can offer.
        //
        // When several note anchors land in the same instant but
        // point at heads far apart — a dyad whose members print a
        // measure apart because one head was matched a beat off — no
        // single x is right. The furthest-wins rule parked the
        // playhead on the extreme and every other member lit a whole
        // measure *behind* it. The conflicting note anchors instead
        // sit the playhead at their median: real chords share a head
        // column, so their median is the chord's own x (the common
        // case is untouched), and a stray member is only as far off
        // as half its own spread.
        const MERGE_WINDOW_S: f64 = 0.025;
        const MIN_STEP_PX: f32 = 0.5;
        let mut candidates: Vec<(ScrollKnot, bool)> =
            Vec::with_capacity(edges.len() + anchors.len());
        candidates.extend(edges.into_iter().map(|knot| (knot, true)));
        candidates.extend(anchors.iter().map(|&knot| (knot, false)));
        candidates.sort_by(|a, b| {
            a.0.time
                .partial_cmp(&b.0.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // A rewind floor: how far back a knot must jump to count as a
        // repeat boundary rather than a stray anchor. A shared head
        // sits within a notehead of its neighbor; a repeat jumps back
        // at least a full printed measure. The median box width is
        // that measure's footprint.
        let mut widths: Vec<f32> = boxes
            .iter()
            .map(|box_| box_.x1 - box_.x0)
            .filter(|width| *width > 1.0)
            .collect();
        widths.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let rewind_floor = widths
            .get(widths.len() / 2)
            .copied()
            .unwrap_or(120.0)
            .max(60.0);

        let mut knots: Vec<ScrollKnot> = Vec::with_capacity(candidates.len());
        let mut index = 0;
        while index < candidates.len() {
            // One arrival group: every candidate whose time falls
            // inside this window.
            let window_end = candidates[index].0.time + MERGE_WINDOW_S;
            let mut last_in_group = index;
            while last_in_group + 1 < candidates.len()
                && candidates[last_in_group + 1].0.time < window_end
            {
                last_in_group += 1;
            }
            let group = &candidates[index..=last_in_group];
            let last_x = knots.last().map_or(f32::NEG_INFINITY, |knot| knot.x);
            // Repeat boundary: a box edge whose x jumps back past a
            // full measure is the playhead returning to the section
            // start — the printed strip stays single-pass, the
            // playhead scrolls back and walks it again. Keep the
            // rewind (the following pass advances from there) instead
            // of dropping it as non-advancing.
            let rewind = group
                .iter()
                .filter(|(knot, edge)| *edge && knot.x < last_x - rewind_floor)
                .map(|(knot, _)| knot.x)
                .fold(f32::INFINITY, f32::min);
            if rewind.is_finite() {
                let time = group
                    .iter()
                    .filter(|(knot, edge)| *edge && knot.x < last_x - rewind_floor)
                    .map(|(knot, _)| knot.time)
                    .fold(f64::INFINITY, f64::min)
                    .max(knots.last().map_or(f64::NEG_INFINITY, |knot| knot.time));
                // Hold the paper at the section end until the boundary
                // instant, then jump back: two knots at one instant
                // make the switch exact — x_at reads the old column up
                // to the boundary and the rewound one from it on.
                knots.push(ScrollKnot { time, x: last_x });
                knots.push(ScrollKnot { time, x: rewind });
                index = last_in_group + 1;
                continue;
            }
            let advancing: Vec<&(ScrollKnot, bool)> = group
                .iter()
                .filter(|(knot, _)| knot.x > last_x + MIN_STEP_PX)
                .collect();
            if advancing.is_empty() {
                index = last_in_group + 1;
                continue;
            }
            // The note anchors of the group (box edges excluded from
            // the median — a lone first-beat note must rule over its
            // barline edge, not compromise with it).
            let note_xs: Vec<f32> = advancing
                .iter()
                .filter(|(_, edge)| !*edge)
                .map(|(knot, _)| knot.x)
                .collect();
            let x = if note_xs.is_empty() {
                // Only box edges in this window: the furthest wins.
                advancing
                    .iter()
                    .map(|(knot, _)| knot.x)
                    .fold(f32::NEG_INFINITY, f32::max)
            } else if note_xs.len() == 1 {
                // A lone note owns its instant even when the next
                // measure's barline falls inside the merge window and
                // sits to its right. Taking the max there parked the
                // playhead past the note, and the stranded re-pin then
                // lit it early (1:57's last run note).
                note_xs[0]
            } else {
                let mut sorted = note_xs;
                sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let middle = sorted.len() / 2;
                if sorted.len() % 2 == 1 {
                    sorted[middle]
                } else {
                    (sorted[middle - 1] + sorted[middle]) * 0.5
                }
            };
            // The arrival's time: the latest advancing candidate in
            // the window (groups only move forward, so this is monotone).
            let time = advancing
                .iter()
                .map(|(knot, _)| knot.time)
                .fold(f64::NEG_INFINITY, f64::max)
                .max(knots.last().map_or(f64::NEG_INFINITY, |knot| knot.time));
            knots.push(ScrollKnot { time, x });
            index = last_in_group + 1;
        }
        // Pace the exact curve so the *motion* reads as scrolling. The
        // merged knots pin the playhead to every proven head, and those
        // pins force paper velocity to `Δprint_x / Δaudio_time` — a
        // crawl across a gap, then a fast run when a dense passage
        // sounds. A monotone cubic through the same knots keeps every
        // anchor position exact (the playhead is on each head when it
        // sounds) and turns the speed steps into a continuous
        // accel/decel.
        // Pace the curve per monotone stretch. The rewind makes the
        // timeline run backwards in x, and both pacing stages assume
        // monotone input — the smoother clamps every sample to the
        // running maximum and the velocity tracker never moves back.
        // Each stretch is paced on its own; the joins are the
        // boundary's own hold-then-jump pairs.
        let mut paced: Vec<ScrollKnot> = Vec::with_capacity(knots.len() * 2);
        let mut segment_start = 0;
        for index in 1..knots.len() {
            if knots[index].x < knots[index - 1].x {
                paced.extend(smooth_velocity_curve(&knots[segment_start..index]));
                segment_start = index;
            }
        }
        paced.extend(smooth_velocity_curve(&knots[segment_start..]));
        ScrollMap { knots: paced }
    }

    /// Holds the paper on the final printed event: from `time` onward
    /// the playhead stays at `x` instead of scrolling on to the last
    /// barline. A final chord sustains through the recording's tail;
    /// scrolling past it leaves the last note behind the reader and
    /// the video ends on empty paper.
    pub fn hold_from(&mut self, time: f64, x: f32) {
        self.knots.retain(|knot| knot.time < time - 1e-9);
        let x = self.knots.last().map_or(x, |knot| x.max(knot.x));
        self.knots.push(ScrollKnot { time, x });
    }

    /// Strip x of the playhead at audio time `t`, px.
    pub fn x_at(&self, t: f64) -> f32 {
        let knots = &self.knots;
        if knots.is_empty() {
            return 0.0;
        }
        if t <= knots[0].time {
            return knots[0].x;
        }
        let last = knots[knots.len() - 1];
        if t >= last.time {
            return last.x;
        }
        // Binary search for the knot pair straddling `t`.
        let upper = knots.partition_point(|knot| knot.time < t).max(1);
        let (left, right) = (knots[upper - 1], knots[upper]);
        let span = right.time - left.time;
        if span <= 0.0 {
            return right.x;
        }
        let frac = ((t - left.time) / span).clamp(0.0, 1.0) as f32;
        left.x + (right.x - left.x) * frac
    }

    /// Audio time whose playhead sits at strip x `x`, px — the inverse
    /// of [`ScrollMap::x_at`]. Knots advance monotonically in both
    /// axes, so the segment walk is a function. This is what ghost-note
    /// windows (and any strip-position-derived timing) must use: the
    /// map the playhead actually follows, so a highlight starting at a
    /// printed column lights exactly when the playhead reaches it.
    /// The time the paper last sits on column `x` at or before `t`.
    ///
    /// With repeats the map runs backwards, so a column is read once
    /// per pass. The honest reading for a stranded light near `t` is
    /// *this pass's* crossing — the first visit belongs to an earlier
    /// pass and would drag the light seconds back into it. Linear
    /// scan: stranded groups are rare.
    pub fn t_at_before(&self, x: f32, t: f64) -> f64 {
        let knots = &self.knots;
        if knots.is_empty() {
            return 0.0;
        }
        let horizon = t + 0.05;
        let target = f64::from(x);
        let mut best: Option<f64> = None;
        for pair in knots.windows(2) {
            let (left, right) = (pair[0], pair[1]);
            if left.time > horizon {
                break;
            }
            let (x0, x1) = (f64::from(left.x), f64::from(right.x));
            if (x0 - target) * (x1 - target) <= 0.0 && x0 != x1 {
                let frac = ((target - x0) / (x1 - x0)).clamp(0.0, 1.0);
                let crossing = left.time + (right.time - left.time) * frac;
                if crossing <= horizon {
                    best = Some(crossing);
                }
            }
        }
        best.unwrap_or_else(|| self.t_at(x))
    }

    pub fn t_at(&self, x: f32) -> f64 {
        let knots = &self.knots;
        if knots.is_empty() {
            return 0.0;
        }
        if x <= knots[0].x {
            return knots[0].time;
        }
        let last = knots[knots.len() - 1];
        if x >= last.x {
            return last.time;
        }
        // The map runs backwards at repeat boundaries, so x is not
        // sorted and cannot be binary-searched. The honest reading of
        // a column is the print order's: the first time the paper
        // reaches it.
        let mut previous = &knots[0];
        for knot in &knots[1..] {
            if previous.x < x && knot.x >= x {
                let span = knot.x - previous.x;
                if span <= 0.0 {
                    return knot.time;
                }
                let frac = f64::from(((x - previous.x) / span).clamp(0.0, 1.0));
                return previous.time + (knot.time - previous.time) * frac;
            }
            previous = knot;
        }
        return knots[knots.len() - 1].time;
    }
}

/// Paces the exact anchor curve so the paper's motion reads as
/// scrolling rather than pinball, without moving any anchor.
///
/// The merged knots force the playhead onto every proven notehead, so
/// paper velocity is `Δprint_x / Δaudio_time` — a few dozen px/s while
/// a note is held, then well over a thousand the instant a dense run
/// sounds. A piecewise-linear map changes speed in a single frame at
/// each anchor; the eye reads that as a snap. A monotone cubic Hermite
/// curve through the same knots keeps every anchor *position* exact at
/// its sounding instant (so the playhead is on the head when it
/// sounds), while its continuous slope turns each speed change into a
/// short accel/decel. The curve is sampled on the map's own grid, so
/// `x_at`/`t_at` remain piecewise-linear inverses. The final pacing
/// pass (see [`cap_scroll_velocity`]) bounds speed and acceleration;
/// at ordinary tempos it leaves the anchors on their instants, and
/// during a burst it trades a notehead of lag for a readable scroll.
///
/// Slopes are Fritsch–Carlson limited: the interpolant cannot overshoot
/// between knots, so a printed measure crossed quickly (one the
/// performance skips) is traversed monotonically and never runs the
/// paper backwards.
fn smooth_velocity_curve(knots: &[ScrollKnot]) -> Vec<ScrollKnot> {
    if knots.len() < 3 {
        return knots.to_vec();
    }
    let n = knots.len();
    // Secant slopes, then Fritsch–Carlson's monotone Hermite slopes.
    let mut h = vec![0.0_f64; n - 1];
    let mut delta = vec![0.0_f64; n - 1];
    for i in 0..n - 1 {
        h[i] = knots[i + 1].time - knots[i].time;
        if h[i] > 0.0 {
            delta[i] = f64::from(knots[i + 1].x - knots[i].x) / h[i];
        }
    }
    let mut m = vec![0.0_f64; n];
    m[0] = delta[0];
    m[n - 1] = delta[n - 2];
    for i in 1..n - 1 {
        // A direction change (a repeat boundary's rewind) is a cusp:
        // the averaged slope would point the wrong way and overshoot
        // the jump in both directions. The playhead stops, jumps, and
        // accelerates out.
        if delta[i - 1] * delta[i] < 0.0 {
            m[i] = 0.0;
            continue;
        }
        m[i] = (delta[i - 1] + delta[i]) * 0.5;
    }
    for i in 0..n - 1 {
        if delta[i].abs() <= 1e-12 {
            m[i] = 0.0;
            m[i + 1] = 0.0;
            continue;
        }
        let alpha = m[i] / delta[i];
        let beta = m[i + 1] / delta[i];
        let radius = alpha * alpha + beta * beta;
        if radius > 9.0 {
            let scale = 3.0 / radius.sqrt();
            m[i] = scale * alpha * delta[i];
            m[i + 1] = scale * beta * delta[i];
        }
    }

    let samples: usize = h
        .iter()
        .map(|dt| ((dt * SCROLL_SAMPLE_HZ).ceil() as usize).max(1))
        .sum();
    let mut out = Vec::with_capacity(samples + 1);
    let mut last_x = f32::NEG_INFINITY;
    for i in 0..n - 1 {
        let dt = h[i];
        if dt <= 0.0 {
            continue;
        }
        let steps = ((dt * SCROLL_SAMPLE_HZ).ceil() as usize).max(1);
        let (t0, x0) = (knots[i].time, f64::from(knots[i].x));
        let x1 = f64::from(knots[i + 1].x);
        for step in 0..steps {
            let u = step as f64 / steps as f64;
            let u2 = u * u;
            let u3 = u2 * u;
            let x = (2.0 * u3 - 3.0 * u2 + 1.0) * x0
                + (u3 - 2.0 * u2 + u) * dt * m[i]
                + (-2.0 * u3 + 3.0 * u2) * x1
                + (u3 - u2) * dt * m[i + 1];
            // Monotone by construction; clamp the last bit of rounding
            // so `x_at`/`t_at` stay invertible.
            let x = (x as f32).max(last_x);
            out.push(ScrollKnot {
                time: t0 + dt * u,
                x,
            });
            last_x = x;
        }
    }
    // The final anchor, exactly.
    let last = *knots.last().expect("len >= 3");
    let x = last.x.max(last_x);
    out.push(ScrollKnot { time: last.time, x });
    cap_scroll_velocity(&out)
}

/// Bounds the paper's speed and acceleration without moving the strip's
/// endpoints.
///
/// The exact anchor curve can demand 1500–1800 px/s for a few frames
/// (a fast flourish, the crossing of a printed measure the performance
/// skipped). At 30 fps that is 50–60 px per frame — the paper jumps a
/// whole notehead instead of scrolling. This is a second-order tracker
/// on the exact curve: a feed-forward term follows the target's local
/// speed, critically-damped feedback pulls back any lag, and velocity
/// and acceleration are both clamped. The paper may trail an anchor by
/// a notehead during a burst, then catch up over the next half-second;
/// it is monotone and never teleports.
fn cap_scroll_velocity(knots: &[ScrollKnot]) -> Vec<ScrollKnot> {
    if knots.len() < 3 {
        return knots.to_vec();
    }
    let t0 = knots[0].time;
    let t1 = knots.last().expect("len >= 3").time;
    let duration = t1 - t0;
    if !duration.is_finite() || duration <= 0.0 {
        return knots.to_vec();
    }
    let n = ((duration * SCROLL_SAMPLE_HZ).ceil() as usize).max(2) + 1;
    let dt = duration / (n as f64 - 1.0);
    let target: Vec<f64> = (0..n)
        .map(|index| f64::from(lerp_at(knots, t0 + index as f64 * dt)))
        .collect();

    let mut out = Vec::with_capacity(n);
    let mut x = target[0];
    // Start at the target's own local speed: a steady passage is then
    // tracked exactly from frame zero instead of ramping up from rest.
    let mut v = if n > 1 {
        let ahead = ((0.12 * SCROLL_SAMPLE_HZ) as usize).min(n - 1).max(1);
        ((target[ahead] - target[0]) / (ahead as f64 * dt)).clamp(0.0, SCROLL_MAX_PX_S)
    } else {
        0.0
    };
    let mut last_x = f64::NEG_INFINITY;
    for index in 0..n {
        let time = t0 + index as f64 * dt;
        let goal = target[index];
        if index == 0 {
            out.push(ScrollKnot {
                time,
                x: goal as f32,
            });
            last_x = goal;
            continue;
        }
        // Feed-forward: the exact curve's own speed over the next fifth of
        // a second, not just the next sample. Seeing the burst coming
        // lets the paper start accelerating before it, so it arrives at
        // the far column with the audio instead of a beat late.
        const LOOKAHEAD_S: f64 = 0.12;
        let ahead = (index + (LOOKAHEAD_S * SCROLL_SAMPLE_HZ) as usize).min(n - 1);
        let goal_v = if ahead > index {
            ((target[ahead] - goal) / ((ahead - index) as f64 * dt)).clamp(0.0, SCROLL_MAX_PX_S)
        } else {
            0.0
        };
        let accel = (SCROLL_TRACK_POSITION * (goal - x) + SCROLL_TRACK_VELOCITY * (goal_v - v))
            .clamp(-SCROLL_MAX_ACCEL_PX_S2, SCROLL_MAX_ACCEL_PX_S2);
        v = (v + accel * dt).clamp(0.0, SCROLL_MAX_PX_S);
        x = (x + v * dt).max(last_x);
        last_x = x;
        out.push(ScrollKnot { time, x: x as f32 });
    }
    // The tracker starts on the first anchor and converges to the last;
    // force the exact endpoints (the strip's lead-in and trailing paper)
    // without introducing a backwards step. No sample may pass the
    // strip's final x — an overshoot there is paper past the last bar.
    out[0].x = knots[0].x;
    let last = *knots.last().expect("len >= 3");
    for knot in &mut out {
        if knot.x > last.x {
            knot.x = last.x;
        }
    }
    out[n - 1].x = last.x;
    out
}

/// Strip x of the piecewise-linear curve `knots` at audio time `t` —
/// the `x_at` lerp without the map wrapper, kept for sampling.
fn lerp_at(knots: &[ScrollKnot], t: f64) -> f32 {
    if knots.is_empty() {
        return 0.0;
    }
    if t <= knots[0].time {
        return knots[0].x;
    }
    let last = knots[knots.len() - 1];
    if t >= last.time {
        return last.x;
    }
    let upper = knots.partition_point(|knot| knot.time < t).max(1);
    let (left, right) = (knots[upper - 1], knots[upper]);
    let span = right.time - left.time;
    if span <= 0.0 {
        return right.x;
    }
    let frac = f64::clamp((t - left.time) / span, 0.0, 1.0) as f32;
    left.x + (right.x - left.x) * frac
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_core::AlignedNoteEvent;

    fn box_at(measure: u32, x0: f32, x1: f32, score_start: f64, score_end: f64) -> MeasureBox {
        MeasureBox {
            measure,
            x0,
            x1,
            score_start,
            score_end,
            band: 0,
        }
    }

    /// Identity warp: audio time == score time. `seconds` frames at a
    /// derived hop of exactly 1.0 s (`audio_duration = max_frame + 1`),
    /// so test expectations stay exact — provided the map is asked
    /// about times inside the frame grid (a score_end on the final
    /// frame's *index* closes the end anchor; give `seconds = end + 1`).
    fn identity_timeline(seconds: usize) -> AlignedTimeline {
        let warp: Vec<(usize, usize)> = (0..seconds).map(|frame| (frame, frame)).collect();
        AlignedTimeline::new(Vec::new(), seconds as f64, 44_100, warp)
    }

    fn assert_advance(raw: &[ScrollKnot], msg: &str) {
        assert!(
            raw.windows(2)
                .all(|pair| pair[0].time < pair[1].time && pair[0].x <= pair[1].x),
            "{msg}: knots must advance in time and x: {:?}",
            raw
        );
    }

    #[test]
    fn the_final_event_holds_the_playhead_through_the_tail() {
        // A last chord sustains for seconds past its onset; the paper
        // must stay on it rather than scroll on to the barline.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(5);
        let mut map = ScrollMap::build(&measures, &timeline);
        map.hold_from(3.0, 350.0);
        for t in [3.0, 3.5, 4.0, 9.0] {
            assert!(
                (f64::from(map.x_at(t)) - 350.0).abs() < 1e-2,
                "playhead holds at {t}s: {}",
                map.x_at(t)
            );
        }
    }

    #[test]
    fn identity_warp_maps_measures_to_their_own_times() {
        // Measures at 0–2s and 2–4s; boxes 200 px apart per measure. A
        // five-frame warp leaves score 4s inside the grid so the end
        // anchor closes a perfectly straight line, which the smoother
        // must preserve bit-for-bit.
        let measures = vec![
            box_at(0, 0.0, 200.0, 0.0, 2.0),
            box_at(1, 200.0, 400.0, 2.0, 4.0),
        ];
        let timeline = identity_timeline(5);
        let map = ScrollMap::build(&measures, &timeline);

        let x_at = |t: f64| f64::from(map.x_at(t));
        for t in 0..=80 {
            assert!(
                (x_at(t as f64 / 20.0) - 100.0 * t as f64 / 20.0).abs() < 2.0,
                "straight line must survive pacing at t={}",
                t as f64 / 20.0
            );
        }
        assert!(
            (x_at(9.0) - 400.0).abs() < 1e-2,
            "clamped after the end: {}",
            x_at(9.0)
        );
        assert!(
            x_at(-1.0) < 1e-2,
            "clamped before the start: {}",
            x_at(-1.0)
        );
    }

    #[test]
    fn a_merged_measure_spreads_its_time_across_its_boxes() {
        // One 6s measure spanning three printed boxes, each 100 px.
        // Straight in both axes → preserved exactly.
        let measures = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(0, 100.0, 200.0, 2.0, 4.0),
            box_at(0, 200.0, 300.0, 4.0, 6.0),
        ];
        let timeline = identity_timeline(7);
        let map = ScrollMap::build(&measures, &timeline);

        for t in 0..=60 {
            let t = t as f64 / 10.0;
            let expect = 50.0 * t;
            assert!(
                (f64::from(map.x_at(t)) - expect).abs() < 2.0,
                "linear spread at {t}: {} vs {expect}",
                map.x_at(t)
            );
        }
    }

    #[test]
    fn stretched_warp_slows_the_scroll_by_the_ratio() {
        // Warp doubles: every score second takes two audio seconds.
        // audio_duration = max audio frame + 1 = 9 → hop exactly 1.0.
        let warp: Vec<(usize, usize)> = (0..5).map(|frame| (frame, frame * 2)).collect();
        let timeline = AlignedTimeline::new(Vec::new(), 9.0, 44_100, warp);
        let measures = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(1, 100.0, 200.0, 2.0, 4.0),
        ];
        let map = ScrollMap::build(&measures, &timeline);

        // Score 2s ≈ audio 4s → the second measure opens there.
        let x = map.x_at(4.0);
        assert!(
            (x - 100.0).abs() <= 1.0,
            "2s score at 2× warp = 4s audio: {x}"
        );
        // And the score's end (4s → 8s audio) reaches the end anchor.
        assert!((map.x_at(8.0) - 200.0).abs() <= 1.0);
    }

    #[test]
    fn a_repeat_scrolls_the_playhead_back_for_the_second_pass() {
        // m1..m3 print once; the section m1..m2 plays a second pass —
        // its boxes share the printed columns but carry the later
        // played window. The playhead must jump back at the boundary,
        // walk the section again, then continue into m4's columns.
        let measures = vec![
            box_at(0, 0.0, 300.0, 0.0, 1.0),
            box_at(1, 300.0, 600.0, 1.0, 2.0),
            box_at(2, 600.0, 900.0, 2.0, 3.0),
            // Second pass of m1..m2: same printed columns.
            box_at(3, 0.0, 300.0, 3.0, 4.0),
            box_at(4, 300.0, 600.0, 4.0, 5.0),
            // Post-repeat music continues from the printed position.
            box_at(5, 900.0, 1200.0, 5.0, 6.0),
        ];
        let map = ScrollMap::build(&measures, &identity_timeline(8));

        // Just past the boundary the playhead is back at the section's
        // start — the jump is exact, not a glide.
        let x = map.x_at(3.2);
        assert!(x > 0.0 && x < 300.0, "jump lands on the section: {x}");
        // Mid second pass it is still on the repeated columns (the
        // tracker may run a notehead past a knot, but never back into
        // the post-repeat print).
        let x = map.x_at(4.0);
        assert!(x < 600.0, "second pass stays on the section: {x}");
        // Between the passes the paper sits at the section's end (m3's
        // columns — an edges-only map holds the left edge).
        let end_of_first = map.x_at(2.5);
        assert!(
            (550.0..650.0).contains(&end_of_first),
            "before the boundary the paper is on the printed continue: {end_of_first}"
        );
        // After the repeat the playhead walks the printed continuation.
        let x = map.x_at(5.5);
        assert!(
            x > 850.0,
            "post-repeat music advances past the section: {x}"
        );
    }

    #[test]
    fn missing_warp_falls_back_to_a_global_stretch() {
        let timeline = AlignedTimeline::new(Vec::new(), 8.0, 44_100, vec![]);
        let measures = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(1, 100.0, 200.0, 2.0, 4.0),
        ];
        let map = ScrollMap::build(&measures, &timeline);

        // Score 4s total stretched to 8s audio: score 2s lands at 4s.
        assert!((map.x_at(4.0) - 100.0).abs() <= 1.0);
        assert!((map.x_at(8.0) - 200.0).abs() <= 1.0);
    }

    #[test]
    fn empty_inputs_return_zero_x() {
        let timeline = identity_timeline(1);
        let map = ScrollMap::build(&[], &timeline);
        assert_eq!(map.x_at(1.0), 0.0);
    }

    #[test]
    fn warp_disorder_is_flattened_monotone() {
        // A path that locally jumps backward in audio time: the map
        // must clip, never go backward — no backward time or x.
        let warp: Vec<(usize, usize)> = vec![(0, 0), (1, 3), (2, 2), (3, 5), (4, 6)];
        let timeline = AlignedTimeline::new(Vec::new(), 6.0, 44_100, warp);
        let measures = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(1, 100.0, 200.0, 2.0, 4.0),
            box_at(2, 200.0, 300.0, 4.0, 6.0),
        ];
        let map = ScrollMap::build(&measures, &timeline);
        let mut last = f64::NEG_INFINITY;
        let mut last_x = f32::NEG_INFINITY;
        for knot in &map.knots {
            assert!(knot.time >= last, "no backward knot times: {knot:?}");
            assert!(knot.x >= last_x, "no backward strip positions: {knot:?}");
            last = knot.time;
            last_x = knot.x;
        }
    }

    #[test]
    fn the_smoother_still_uses_the_alignments_own_frame_clock() {
        // The map must stay on the alignment's extractor clock — the
        // same `score_to_audio` table the highlight windows were built
        // from. The knots now live on a uniform sample grid, so assert
        // the *curve*: at the extractor's answer for score 1.0s, the
        // playhead sits within a bounded lean of the second barline.
        let hop = 512.0 / 44_100.0;
        let warp: Vec<(usize, usize)> = (0..800).map(|frame| (frame * 689 / 800, frame)).collect();
        let score_to_audio: Vec<f64> = (0..=689).map(|frame| frame as f64 * hop).collect();
        let timeline = AlignedTimeline::new(Vec::new(), 9.288, 44_100, warp)
            .with_score_map(score_to_audio, hop);
        let measures = vec![
            box_at(0, 0.0, 100.0, 0.0, 1.0),
            box_at(1, 100.0, 200.0, 1.0, 2.0),
        ];
        let map = ScrollMap::build(&measures, &timeline);

        // Score 1.0s → frame 86 → 86 × hop seconds on the extractor
        // clock. The playhead must be at the second measure's start
        // then (a re-derived clock would be 1/35000 s off — undetectable
        // in a pixel, but the principle matters for long clocks).
        let t = 86.0 * hop;
        let x = f64::from(map.x_at(t));
        assert!(
            (x - 100.0).abs() < 60.0,
            "playhead should be near the second barline at {t}s, was {x}"
        );
    }

    #[test]
    fn anchors_put_the_playhead_near_printed_heads_at_sound_time() {
        // The exact map put the playhead *on* each head; smoothing
        // rounds that elbow into an S-curve, paying a bounded position
        // lean for the velocity break. The head is still met — within
        // a fraction of a measure — and the reversed head still cannot
        // rewind the scroll.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(5);
        let anchors = vec![
            ScrollKnot {
                time: 1.0,
                x: 350.0,
            },
            ScrollKnot {
                time: 3.0,
                x: 100.0,
            },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);

        let at = f64::from(map.x_at(1.0));
        assert!(
            (at - 350.0).abs() < 60.0,
            "playhead should meet the printed head column near its moment: {at}"
        );
        let after = map.x_at(3.0);
        assert!(
            after > map.x_at(1.0),
            "the reversed head cannot rewind the scroll"
        );
        assert_advance(map.knots(), "anchored map");
    }

    #[test]
    fn t_at_inverts_x_at_across_the_whole_map() {
        // `t_at` is the inverse map the ghost pass must rely on: a
        // head at strip x lights at the audio time whose playhead
        // sits there. Over every knot span the two segment lerps are
        // exact inverses, so composing them must recover any interior
        // time, on any slope of a smoothed map.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(5);
        let anchors = vec![
            ScrollKnot {
                time: 1.0,
                x: 350.0,
            },
            ScrollKnot {
                time: 3.0,
                x: 100.0,
            },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);

        let (t0, t1) = (map.knots()[0].time, map.knots().last().unwrap().time);
        for t in (0..=100).map(|i| t0 + (t1 - t0) * i as f64 / 100.0) {
            let round = map.t_at(map.x_at(t));
            assert!(
                (round - t).abs() < 1e-2,
                "t_at(x_at({t})) = {round}, not near {t}"
            );
        }
    }

    #[test]
    fn a_skipped_printed_measure_is_crossed_at_the_sounding_time() {
        // Four two-second measures, 100px each. The anchors follow the
        // box clock through the first two measures. Then the OMR drops
        // measure 1's notes and prints the surviving content in measure
        // 2's columns: 75px past the last good head, only 0.1s later.
        // The *performance* skipped the printed measure, so the score
        // must cross it quickly and arrive on the landing head when it
        // sounds. Leaning the anchor back toward the box clock would
        // keep the paper a measure behind the music.
        let boxes = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(1, 100.0, 200.0, 2.0, 4.0),
            box_at(2, 200.0, 300.0, 4.0, 6.0),
            box_at(3, 300.0, 400.0, 6.0, 8.0),
        ];
        let timeline = identity_timeline(10);
        let anchors = vec![
            ScrollKnot { time: 0.5, x: 25.0 },
            ScrollKnot { time: 1.0, x: 50.0 },
            ScrollKnot { time: 1.5, x: 75.0 },
            ScrollKnot {
                time: 2.5,
                x: 125.0,
            },
            ScrollKnot {
                time: 3.0,
                x: 150.0,
            },
            ScrollKnot {
                time: 3.5,
                x: 175.0,
            },
            // The slip: the next printed head is most of a box away
            // but sounds a tenth of a second later.
            ScrollKnot {
                time: 3.6,
                x: 250.0,
            },
            ScrollKnot {
                time: 3.8,
                x: 275.0,
            },
            ScrollKnot {
                time: 4.0,
                x: 300.0,
            },
            ScrollKnot {
                time: 4.5,
                x: 325.0,
            },
            ScrollKnot {
                time: 5.0,
                x: 350.0,
            },
            ScrollKnot {
                time: 5.5,
                x: 375.0,
            },
            ScrollKnot {
                time: 6.0,
                x: 400.0,
            },
        ];
        let map = ScrollMap::build_with_anchors(&boxes, &timeline, &anchors);
        assert_advance(map.knots(), "slipped map");

        // The playhead reaches the landing head through a paced burst: it
        // may trail by a fraction of the jump for a few frames, then
        // must be on the head before the next printed event.
        for (t, x, tolerance) in [(3.6, 250.0, 20.0), (3.8, 275.0, 10.0), (4.0, 300.0, 10.0)] {
            let at = f64::from(map.x_at(t));
            assert!(
                (at - x).abs() < tolerance,
                "playhead at {t}s should reach the sounding head {x}, was {at}"
            );
        }
        // The crossing is fast, but it never runs the paper backwards
        // and never exceeds the speed cap.
        assert_advance(map.knots(), "crossed map");
        let peak = map
            .knots()
            .windows(2)
            .map(|pair| {
                let dt = pair[1].time - pair[0].time;
                if dt > 0.0 {
                    f64::from(pair[1].x - pair[0].x) / dt
                } else {
                    0.0
                }
            })
            .fold(0.0_f64, f64::max);
        assert!(peak <= SCROLL_MAX_PX_S + 1.0, "speed cap: {peak}");
    }

    #[test]
    fn an_early_but_even_cluster_keeps_its_timing() {
        // A whole passage can sound a second earlier than its printed
        // boxes say. The anchors are dense and consistent, so the map
        // must follow them rather than pad the passage back to the box
        // clock.
        let boxes = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(1, 100.0, 200.0, 2.0, 4.0),
            box_at(2, 200.0, 300.0, 4.0, 6.0),
            box_at(3, 300.0, 400.0, 6.0, 8.0),
        ];
        let timeline = identity_timeline(10);
        let mut anchors = Vec::new();
        for x in (75..=400).step_by(25) {
            let x = x as f32;
            anchors.push(ScrollKnot {
                time: f64::from(x) / 50.0 - 1.0,
                x,
            });
        }
        let map = ScrollMap::build_with_anchors(&boxes, &timeline, &anchors);
        assert_advance(map.knots(), "early cluster map");

        let t = map.t_at(250.0);
        assert!(
            (t - 4.0).abs() < 0.2,
            "even early anchors were pushed to the box clock: t_at(250) = {t}"
        );
    }

    #[test]
    fn a_fast_note_inside_one_measure_keeps_its_timing() {
        // A head engraved wide inside its own measure can arrive much
        // sooner than the box clock's linear beat fraction predicts.
        // That is spacing (or a syncopation); the anchor keeps its
        // timing.
        let boxes = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(1, 100.0, 200.0, 2.0, 4.0),
            box_at(2, 200.0, 300.0, 4.0, 6.0),
            box_at(3, 300.0, 400.0, 6.0, 8.0),
        ];
        let timeline = identity_timeline(10);
        let anchors = vec![
            ScrollKnot { time: 0.5, x: 25.0 },
            ScrollKnot { time: 1.0, x: 50.0 },
            ScrollKnot { time: 1.5, x: 75.0 },
            ScrollKnot {
                time: 2.0,
                x: 100.0,
            },
            ScrollKnot {
                time: 2.05,
                x: 125.0,
            },
            // 60px further right, 0.1s later, but still inside m1.
            ScrollKnot {
                time: 2.15,
                x: 185.0,
            },
            ScrollKnot {
                time: 3.5,
                x: 225.0,
            },
            ScrollKnot {
                time: 4.0,
                x: 250.0,
            },
            ScrollKnot {
                time: 4.5,
                x: 275.0,
            },
            ScrollKnot {
                time: 5.0,
                x: 300.0,
            },
            ScrollKnot {
                time: 5.5,
                x: 325.0,
            },
            ScrollKnot {
                time: 6.0,
                x: 350.0,
            },
            ScrollKnot {
                time: 6.5,
                x: 375.0,
            },
            ScrollKnot {
                time: 7.0,
                x: 400.0,
            },
        ];
        let map = ScrollMap::build_with_anchors(&boxes, &timeline, &anchors);
        assert_advance(map.knots(), "inner-measure fast note");

        let t = map.t_at(185.0);
        assert!(
            t < 2.7,
            "inner-measure note was pushed to the box clock: t_at(185) = {t}"
        );
    }

    #[test]
    fn a_simultaneous_wide_chord_shares_one_arrival() {
        // Two chord members can print far apart yet sound together.
        // The merge medians their columns, so the chord has one
        // arrival rather than two a half-second apart.
        let boxes = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(1, 100.0, 200.0, 2.0, 4.0),
            box_at(2, 200.0, 300.0, 4.0, 6.0),
            box_at(3, 300.0, 400.0, 6.0, 8.0),
        ];
        let timeline = identity_timeline(10);
        let anchors = vec![
            ScrollKnot { time: 0.5, x: 50.0 },
            ScrollKnot { time: 1.0, x: 75.0 },
            ScrollKnot {
                time: 2.5,
                x: 110.0,
            },
            ScrollKnot {
                time: 2.5,
                x: 190.0,
            },
            ScrollKnot {
                time: 3.5,
                x: 225.0,
            },
            ScrollKnot {
                time: 4.0,
                x: 250.0,
            },
            ScrollKnot {
                time: 4.5,
                x: 275.0,
            },
            ScrollKnot {
                time: 5.0,
                x: 300.0,
            },
            ScrollKnot {
                time: 5.5,
                x: 325.0,
            },
            ScrollKnot {
                time: 6.0,
                x: 350.0,
            },
            ScrollKnot {
                time: 6.5,
                x: 375.0,
            },
            ScrollKnot {
                time: 7.0,
                x: 400.0,
            },
        ];
        let map = ScrollMap::build_with_anchors(&boxes, &timeline, &anchors);
        assert_advance(map.knots(), "wide chord");

        let at = map.x_at(2.5);
        assert!(
            at > 140.0,
            "wide chord was split into a late arrival: x_at(2.5) = {at}"
        );
    }

    #[test]
    fn first_beat_anchor_replaces_its_box_edge_not_double_booked() {
        // A first beat at score 4 sounds at 4 with its head 160px past
        // the barline (clef + key signature sit between them). The
        // anchor must win the instant — the playhead bends toward the
        // printed head, not the barline — and the map keeps advancing.
        let measures = vec![
            box_at(0, 0.0, 400.0, 0.0, 4.0),
            box_at(1, 400.0, 800.0, 4.0, 8.0),
        ];
        let timeline = identity_timeline(9);
        let anchors = vec![ScrollKnot {
            time: 4.0,
            x: 560.0,
        }];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let knots = map.knots();
        assert_advance(knots, "first-beat map");
        let at = f64::from(map.x_at(4.0));
        assert!(
            (at - 560.0).abs() < 40.0,
            "playhead should lean toward the first-beat head, was {at}"
        );
    }

    #[test]
    fn a_lone_note_beats_the_next_barline_edge() {
        // The last note of a measure sounds as the next barline falls
        // in the merge window, and that barline sits to its right.
        // The note must own the instant; taking the furthest x parked
        // the playhead past it and the stranded rule lit it early.
        let measures = vec![
            box_at(0, 0.0, 200.0, 0.0, 2.0),
            box_at(1, 200.0, 400.0, 2.0, 4.0),
        ];
        let timeline = identity_timeline(5);
        let anchors = vec![ScrollKnot {
            time: 2.0,
            x: 190.0,
        }];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let at = f64::from(map.x_at(2.0));
        assert!(
            at <= 195.0,
            "the note owns its instant, not the next barline: {at}"
        );
    }

    #[test]
    fn anchors_without_x_advance_are_dropped() {
        // Two onsets sharing one printed head: the second anchor's x
        // barely moves, so it cannot add a stall after the first.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(5);
        let anchors = vec![
            ScrollKnot {
                time: 1.0,
                x: 200.0,
            },
            ScrollKnot {
                time: 2.0,
                x: 200.25,
            },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        // The playhead rolls on through the second onset rather than
        // stopping to respect a head it already passed.
        assert!(
            map.x_at(2.0) > map.x_at(1.6),
            "a shared head must not stall the scroll: {:?}",
            map.knots()
        );
        assert_advance(map.knots(), "shared-head map");
    }

    #[test]
    fn conflicting_same_time_anchors_use_their_median() {
        // A dyad whose members print 200px apart: the median sits the
        // playhead between them, and the smooth curve still passes
        // their shared moment in the middle of the spread.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(5);
        let anchors = vec![
            ScrollKnot {
                time: 1.0,
                x: 100.0,
            },
            ScrollKnot {
                time: 1.0,
                x: 300.0,
            },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let at = f64::from(map.x_at(1.0));
        assert!(
            (at - 200.0).abs() < 50.0,
            "playhead should divide the conflict, was {at}"
        );
        assert_advance(map.knots(), "median map");
    }

    #[test]
    fn a_real_chord_keeps_its_shared_column() {
        // A chord's members print at the same head column; the median
        // is that column, so the playhead lands on the chord.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(5);
        let anchors = vec![
            ScrollKnot {
                time: 1.0,
                x: 200.1,
            },
            ScrollKnot {
                time: 1.0,
                x: 200.4,
            },
            ScrollKnot {
                time: 1.0,
                x: 200.2,
            },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let at = f64::from(map.x_at(1.0));
        assert!(
            (at - 200.2).abs() < 25.0,
            "median keeps the chord, playhead was {at}"
        );
    }

    #[test]
    fn active_notes_helper_still_works_with_real_notes() {
        // Guard the timeline contract the highlighter relies on.
        let notes = vec![AlignedNoteEvent {
            pitch: 60,
            audio_start: 1.0,
            audio_end: 2.0,
            score_start: 1.0,
            score_end: 2.0,
            velocity: 100,
            track: 0,
            confidence: 1.0,
        }];
        let timeline = AlignedTimeline::new(notes, 10.0, 44_100, vec![]);
        assert_eq!(timeline.active_at(1.5).len(), 1);
        assert!(timeline.active_at(2.5).is_empty());
    }

    #[test]
    fn crawl_into_run_stays_smooth_and_reaches_the_run() {
        // The single worst artifact: a 40 px/s crawl snaps into a
        // 960 px/s dense run. The run's travel is real music, and the
        // playhead must be on each proven head when it sounds — so the
        // curve cannot buy a lower peak by arriving late. It keeps both
        // anchors within a notehead, caps the speed, and turns the 24×
        // velocity step into a continuous accel/decel instead.
        let measures = vec![box_at(0, 0.0, 1000.0, 0.0, 10.0)];
        let timeline = identity_timeline(11);
        let anchors = vec![
            ScrollKnot {
                time: 2.0,
                x: 100.0,
            },
            ScrollKnot {
                time: 4.0,
                x: 140.0,
            }, // crawl exit
            ScrollKnot {
                time: 4.5,
                x: 620.0,
            }, // run entry
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let knots = map.knots();
        assert_advance(knots, "crawl-into-run");

        // Total travel is exactly preserved.
        let walked = map.x_at(10.0) - map.x_at(0.0);
        assert!(
            (walked - 1000.0).abs() < 1.0,
            "whole-strip travel kept: {walked}"
        );

        // The pacing tracker sees the run coming and starts moving during
        // the held crawl exit, so the run entry is reached with the
        // audio; the held note may sit a fraction of a space behind the
        // playhead while that happens.
        for (t, x, tolerance) in [(4.0, 140.0, 40.0), (4.5, 620.0, 40.0)] {
            let at = f64::from(map.x_at(t));
            assert!(
                (at - x).abs() < tolerance,
                "playhead must reach the sounding head at {t}s: {at} vs {x}"
            );
        }

        // The run still moves; the peak is capped so it cannot strobe.
        let peak = knots
            .windows(2)
            .map(|pair| {
                let dt = pair[1].time - pair[0].time;
                if dt > 0.0 {
                    (pair[1].x - pair[0].x) as f64 / dt
                } else {
                    0.0
                }
            })
            .fold(0.0_f64, f64::max);
        assert!(peak > 150.0, "the run still moves: {peak}");
        assert!(peak <= SCROLL_MAX_PX_S + 1.0, "run is paced: {peak}");
    }

    #[test]
    fn even_scroll_is_not_reshaped() {
        // Identical segment speeds form a single straight line; the
        // pacing tracker follows it within a fraction of a pixel.
        let measures = vec![box_at(0, 0.0, 1000.0, 0.0, 10.0)];
        let timeline = identity_timeline(11);
        let anchors = vec![
            ScrollKnot {
                time: 2.0,
                x: 200.0,
            },
            ScrollKnot {
                time: 4.0,
                x: 400.0,
            },
            ScrollKnot {
                time: 6.0,
                x: 600.0,
            },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        for t in 0..=100 {
            let t = t as f64 / 10.0;
            let expect = 100.0 * t;
            assert!(
                (f64::from(map.x_at(t)) - expect).abs() < 2.0,
                "steady scroll must stay straight at {t}: {} vs {expect}",
                map.x_at(t)
            );
        }
    }

    #[test]
    fn smoothed_map_still_inverts_and_stays_monotone() {
        // The smoother inserts knots and deviates from the anchors, but
        // the map must keep piecewise-linear inversion on the *whole*
        // domain and stay monotone in both axes.
        let measures = vec![box_at(0, 0.0, 1000.0, 0.0, 10.0)];
        let timeline = identity_timeline(11);
        let anchors = vec![
            ScrollKnot { time: 2.0, x: 90.0 },
            ScrollKnot {
                time: 4.0,
                x: 130.0,
            },
            ScrollKnot {
                time: 4.5,
                x: 610.0,
            },
            ScrollKnot {
                time: 8.0,
                x: 900.0,
            },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let knots = map.knots();
        assert_advance(knots, "smoothed map");

        let (t0, t1) = (knots[0].time, knots.last().unwrap().time);
        for t in (0..=200).map(|s| t0 + (t1 - t0) * s as f64 / 200.0) {
            let round = map.t_at(map.x_at(t));
            assert!(
                (round - t).abs() < 1e-2,
                "t_at(x_at({t})) = {round}, not near {t}"
            );
        }
    }

    #[test]
    fn smoothing_pins_the_two_endpoints_exactly() {
        // The very first frame must put the playhead on the first
        // measure and the last must rest at the strip's end: the
        // smoother's mirrored boundary keeps both bit-exact even when
        // the interior is moving fast.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(5);
        let anchors = vec![ScrollKnot {
            time: 1.0,
            x: 350.0,
        }];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        assert_eq!(map.x_at(0.0), 0.0, "start pinned");
        let end = map.knots().last().unwrap().x;
        assert_eq!(map.x_at(4.0), end, "end pinned to the last knot");
    }
}
