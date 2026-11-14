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

use scoreline_core::AlignedTimeline;

use crate::strip::MeasureBox;

/// A burst: the playhead leaves a segment this many times faster than
/// it entered it. Below that, ordinary accelerando is left alone —
/// only the crawl→run snap gets a glide ramp.
const GLIDE_RAMP_RATIO: f64 = 3.0;
/// Ramp time, as a fraction of the burst segment's duration. Large
/// enough that the acceleration edge spans several rendered frames:
/// a ramp the eye cannot see is no ramp at all, and the pinned
/// segment average sets the core speed either way.
const GLIDE_RAMP_FRACTION: f64 = 0.35;
/// Floor on a ramp's duration. At 30 fps anything under ~0.1 s
/// collapses back into a single-frame jump — exactly the defect this
/// smoothing exists to remove.
const GLIDE_RAMP_MIN_S: f64 = 0.12;
/// Velocity steps in each ramp. A step is one linear segment; six
/// steps shape a readable S-curve without fragmenting the segment.
const GLIDE_RAMP_STEPS: usize = 6;
/// Below this velocity, ratios divide by noise instead of by motion.
const GLIDE_EPS_PX_PER_S: f64 = 0.05;
/// The crawl feeding a burst lifts early: the last part of the crawl
/// (this fraction of it, at least) accelerates toward the run instead
/// of holding crawl speed until the burst's first frame.
const GLIDE_PRE_TAIL_FRACTION: f64 = 0.20;
/// Floor on the pre-tail's duration, same reasoning as the ramp floor.
const GLIDE_PRE_TAIL_MIN_S: f64 = 0.10;
/// The pre-tail climbs to this multiple of the crawl's speed (capped
/// at half the run's speed), so the seam into the entry ramp is a
/// continuation, not a second discontinuity.
const GLIDE_PRE_TAIL_LIFT: f64 = 2.5;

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
        let mut candidates: Vec<(ScrollKnot, bool)> = Vec::with_capacity(edges.len() + anchors.len());
        candidates.extend(edges.into_iter().map(|knot| (knot, true)));
        candidates.extend(anchors.iter().map(|&knot| (knot, false)));
        candidates.sort_by(|a, b| a.0.time.partial_cmp(&b.0.time).unwrap_or(std::cmp::Ordering::Equal));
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
            let x = if note_xs.len() >= 2 {
                let mut sorted = note_xs;
                sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let middle = sorted.len() / 2;
                if sorted.len() % 2 == 1 {
                    sorted[middle]
                } else {
                    (sorted[middle - 1] + sorted[middle]) * 0.5
                }
            } else {
                // Regular furthest-wins: one anchor (or only edges).
                advancing
                    .iter()
                    .map(|(knot, _)| knot.x)
                    .fold(f32::NEG_INFINITY, f32::max)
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
        // Crawl→burst glide: split each abrupt speed-up into stepped
        // acceleration ramps, keeping every anchor exactly on its
        // (time, x). Affects no knot the merge produced — it only
        // inserts interior knots.
        let knots = smooth_burst_glides(&knots);
        ScrollMap { knots }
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
        let upper = knots.partition_point(|knot| knot.x < x).max(1);
        let (left, right) = (knots[upper - 1], knots[upper]);
        let span = right.x - left.x;
        if span <= 0.0 {
            return left.time;
        }
        let frac = f64::from(((x - left.x) / span).clamp(0.0, 1.0));
        left.time + (right.time - left.time) * frac
    }
}

/// Crawl→burst smoothing. An anchored map can hold a long, slow
/// segment (a gap with no notes sounds leaves the playhead coasting
/// at ~40 px/s) immediately followed by a dense run that forces
/// 400–700 px/s the instant its first note sounds. That single
/// velocity discontinuity reads as a pause and then a jump.
///
/// The burst segment's average speed is pinned by its two end anchors
/// — the run really does sound that fast — so its peak cannot drop.
/// What *can* go is the hard edge: split the burst into a stepped
/// S-curve that accelerates in from the crawl's own speed and brakes
/// out toward the following segment's, keeping every anchor exactly
/// on its (time, x). The map stays piecewise-linear with strictly
/// advancing knots, so all three of `x_at`, `t_at`, and their
/// inversion keep holding. Each ramp keeps its trapezoid area exactly
/// (midpoint velocities over equal steps).
fn smooth_burst_glides(knots: &[ScrollKnot]) -> Vec<ScrollKnot> {
    if knots.len() < 3 {
        return knots.to_vec();
    }
    let seg_vel = |a: &ScrollKnot, b: &ScrollKnot| -> f64 {
        let dt = b.time - a.time;
        if dt <= 0.0 {
            0.0
        } else {
            (b.x - a.x) as f64 / dt
        }
    };
    let mut out: Vec<ScrollKnot> = Vec::with_capacity(knots.len() + 16);
    out.push(knots[0]);
    // Seam velocity handed to the burst's entry ramp when the crawl
    // before it already began lifting (set by the pre-tail below).
    let mut lifted: Option<f64> = None;
    for i in 1..knots.len() - 1 {
        let prev = &knots[i - 1];
        let cur = &knots[i];
        let next = &knots[i + 1];
        let v_in = seg_vel(prev, cur);
        let v_out = seg_vel(cur, next);
        let dt = next.time - cur.time;
        let burst = dt > 0.0
            && v_out >= GLIDE_RAMP_RATIO * v_in.max(GLIDE_EPS_PX_PER_S)
            && next.x > cur.x;
        let v_start = lifted.take().unwrap_or(v_in);
        if !burst {
            out.push(*cur);
            // A crawl whose next segment is a burst lifts early: lay
            // an accelerating tail into the crawl so the pickup starts
            // while the held note still sounds, not on the burst's
            // first frame. The tail climbs to ``v_lift`` and hands it
            // to the entry ramp as its starting speed.
            if i + 2 < knots.len() && dt > 0.0 && next.x > cur.x {
                let after = seg_vel(next, &knots[i + 2]);
                let crawl = v_out.max(GLIDE_EPS_PX_PER_S);
                if after >= GLIDE_RAMP_RATIO * crawl && knots[i + 2].x > next.x {
                    let t_p = (GLIDE_PRE_TAIL_FRACTION * dt)
                        .max(GLIDE_PRE_TAIL_MIN_S)
                        .min(dt / 2.0);
                    let v_lift = (GLIDE_PRE_TAIL_LIFT * crawl).min(after / 2.0).max(crawl);
                    let tail_px = (crawl + v_lift) / 2.0 * t_p;
                    let span = f64::from(next.x - cur.x);
                    // The crawl's front must keep positive headroom, or
                    // the lift would stall it into a freeze.
                    if t_p > 0.0 && span > tail_px * 1.5 {
                        let v_front = (span - tail_px) / (dt - t_p);
                        let steps = GLIDE_RAMP_STEPS;
                        let dt_p = t_p / steps as f64;
                        let mut t = cur.time + (dt - t_p);
                        let mut x = f64::from(cur.x) + v_front * (dt - t_p);
                        // The final half-step is implied by the straight
                        // line into the exact ``next`` anchor (pushed at
                        // the next iteration), keeping it bit-exact.
                        for k in 1..steps {
                            let vel = crawl + (v_lift - crawl) * (k as f64 - 0.5) / steps as f64;
                            t += dt_p;
                            x += vel * dt_p;
                            out.push(ScrollKnot { time: t, x: x as f32 });
                        }
                        lifted = Some(v_lift);
                    }
                }
            }
            continue;
        }
        // A true spike also brakes out the far side of the run; a run
        // that keeps its speed into the next segment only accelerates.
        let v_after = if i + 2 < knots.len() {
            seg_vel(next, &knots[i + 2])
        } else {
            v_out
        };
        let spike = v_out >= GLIDE_RAMP_RATIO * v_after.max(GLIDE_EPS_PX_PER_S);
        let x_total = f64::from(next.x - cur.x);
        let t_e = (GLIDE_RAMP_FRACTION * dt)
            .max(GLIDE_RAMP_MIN_S)
            .min(dt / 2.0);
        let t_x = if spike { t_e } else { 0.0 };
        let mut t_f = dt - t_e - t_x;
        if t_f < -1e-6 {
            out.push(*cur);
            continue;
        }
        t_f = t_f.max(0.0);
        // The flat core that covers the distance the two ramps do not.
        let v_flat =
            (x_total - v_start * t_e / 2.0 - v_after * t_x / 2.0) / (t_e / 2.0 + t_f + t_x / 2.0);
        if !v_flat.is_finite() || v_flat <= v_start + GLIDE_EPS_PX_PER_S {
            out.push(*cur);
            continue;
        }
        out.push(*cur);
        let steps = GLIDE_RAMP_STEPS;
        let dt_e = t_e / steps as f64;
        let mut t = cur.time;
        let mut x = f64::from(cur.x);
        // Ramp in: step velocities climb from the seam the crawl left
        // off at (crawl speed when no pre-tail ran) to the core.
        for k in 1..=steps {
            let vel = v_start + (v_flat - v_start) * (k as f64 - 0.5) / steps as f64;
            t += dt_e;
            x += vel * dt_e;
            out.push(ScrollKnot { time: t, x: x as f32 });
        }
        // The run itself at its (slightly raised) average speed. Only
        // keep this knot when a positive-length core separates it from
        // the entry ramp; without one the flat segment ends exactly on
        // the original ``next`` anchor (duplicating its time).
        t += t_f;
        x += v_flat * t_f;
        if t_x > 0.0 && t_f > 0.0 {
            out.push(ScrollKnot { time: t, x: x as f32 });
        }
        // Ramp out: brake toward the next segment's speed. The final
        // step's endpoint is the original ``next`` knot, pushed after
        // the loop so its (time, x) is bit-exact.
        if t_x > 0.0 {
            let dt_x = t_x / steps as f64;
            for k in 1..steps {
                let vel = v_flat - (v_flat - v_after) * (k as f64 - 0.5) / steps as f64;
                t += dt_x;
                x += vel * dt_x;
                out.push(ScrollKnot { time: t, x: x as f32 });
            }
        }
    }
    out.push(*knots.last().expect("len > 0"));
    out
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
    /// so test expectations stay exact.
    fn identity_timeline(seconds: usize) -> AlignedTimeline {
        let warp: Vec<(usize, usize)> = (0..seconds).map(|frame| (frame, frame)).collect();
        AlignedTimeline::new(Vec::new(), seconds as f64, 44_100, warp)
    }

    #[test]
    fn identity_warp_maps_measures_to_their_own_times() {
        // Measures at 0–2s and 2–4s; boxes 200 px apart per measure.
        let measures = vec![
            box_at(0, 0.0, 200.0, 0.0, 2.0),
            box_at(1, 200.0, 400.0, 2.0, 4.0),
        ];
        let timeline = identity_timeline(4);
        let map = ScrollMap::build(&measures, &timeline);

        assert_eq!(map.x_at(0.0), 0.0);
        assert_eq!(map.x_at(2.0), 200.0, "second barline at its own time");
        assert_eq!(map.x_at(1.0), 100.0, "mid-measure is linear");
        assert_eq!(map.x_at(4.0), 400.0, "end anchor at the last barline");
        assert_eq!(map.x_at(9.0), 400.0, "clamped after the end");
        assert_eq!(map.x_at(-1.0), 0.0, "clamped before the start");
    }

    #[test]
    fn a_merged_measure_spreads_its_time_across_its_boxes() {
        // One 6s measure spanning three printed boxes: interior knots
        // interpolate between the measure's own start and end.
        let measures = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(0, 100.0, 200.0, 2.0, 4.0),
            box_at(0, 200.0, 300.0, 4.0, 6.0),
        ];
        let timeline = identity_timeline(6);
        let map = ScrollMap::build(&measures, &timeline);

        assert_eq!(map.x_at(0.0), 0.0);
        assert_eq!(map.x_at(2.0), 100.0, "interior barline at its segment time");
        assert_eq!(map.x_at(6.0), 300.0, "end anchor past the merged run");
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
        assert!((x - 100.0).abs() <= 1.0, "2s score at 2× warp = 4s audio: {x}");
        // And the score's end (4s → 8s audio) reaches the end anchor.
        assert!((map.x_at(8.0) - 200.0).abs() <= 1.0);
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
        // must clip, never go backward.
        let warp: Vec<(usize, usize)> = vec![(0, 0), (1, 3), (2, 2), (3, 5), (4, 6)];
        let timeline = AlignedTimeline::new(Vec::new(), 6.0, 44_100, warp);
        let measures = vec![
            box_at(0, 0.0, 100.0, 0.0, 2.0),
            box_at(1, 100.0, 200.0, 2.0, 4.0),
            box_at(2, 200.0, 300.0, 4.0, 6.0),
        ];
        let map = ScrollMap::build(&measures, &timeline);

        let mut last = f64::NEG_INFINITY;
        for knot in &map.knots {
            assert!(knot.time >= last, "knots must not go backward: {knot:?}");
            last = knot.time;
        }
    }

    #[test]
    fn knots_follow_the_alignments_own_frame_clock() {
        // The alignment's extractor clock (here 11.61 ms per frame,
        // 512/44100) differs from the clock a path re-derivation
        // computes (audio_duration / max audio frame = 8.0 / 800 =
        // 10 ms). The exported score map is authoritative: a knot at
        // score 2.0s must land on the map's answer (frame 172 ≈
        // 1.997s), not the re-derived clock's (frame 200 = 2.0s on a
        // hop that also converts audio frames wrong). A playhead on
        // the wrong clock trailed the highlights by a quarter second
        // — measures lit before the scroll reached them, and the
        // scroll sped through the next box to catch up.
        let hop = 512.0 / 44_100.0;
        let warp: Vec<(usize, usize)> = (0..800)
            .map(|frame| (frame * 689 / 800, frame))
            .collect();
        let score_to_audio: Vec<f64> = (0..=689)
            .map(|frame| frame as f64 * hop)
            .collect();
        let timeline =
            AlignedTimeline::new(Vec::new(), 9.288, 44_100, warp)
                .with_score_map(score_to_audio, hop);
        let measures = vec![
            box_at(0, 0.0, 100.0, 0.0, 1.0),
            box_at(1, 100.0, 200.0, 1.0, 2.0),
        ];
        let map = ScrollMap::build(&measures, &timeline);

        // Score 1.0s → frame round(1.0/0.011610) = 86 → 86 × hop =
        // 0.9985s. The re-derived clock would answer 800/800-grid
        // frames: (1.0/0.01 → frame 100) → 100 × 0.01 = 1.0s — close
        // here by construction, but the second knot exposes it:
        let knot1 = map.knots[1].time;
        let expected1 = 86.0 * hop;
        assert!(
            (knot1 - expected1).abs() < 1e-9,
            "knot must sit on the extractor clock: {knot1} vs {expected1}"
        );
        // Score 2.0s → frame 172 → 1.99696s on the extractor clock;
        // the re-derived table put this at 2.0s (a 3ms error here, a
        // quarter-second one on the real score's longer clock).
        let knot2 = map.knots[2].time;
        assert!(
            (knot2 - 172.0 * hop).abs() < 1e-9,
            "second knot on the extractor clock too: {knot2}"
        );
    }

    #[test]
    fn anchors_put_the_playhead_on_printed_heads_at_sound_time() {
        // One 400px box spanning score 0-4s. A head the detector found
        // sits 200px in — but it is the SECOND beat (score 2s), not
        // the linear midpoint's time... on a linear sweep it would be
        // reached at the same moment here; the anchor's real job is
        // visible with a second, LATER-sounding head before it in x:
        // the print placed an early-sounding note far right (engraving
        // spacing), so linear time↔x disagrees with the print.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(4);
        // Head at x=350 sounds at 1.0s; head at x=100 sounds at 3.0s.
        let anchors = vec![
            ScrollKnot { time: 1.0, x: 350.0 },
            ScrollKnot { time: 3.0, x: 100.0 },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);

        // At 1.0s the playhead is ON the first head; the linear map
        // would put it at x=100.
        assert_eq!(map.x_at(1.0), 350.0);
        // The reversed head (x=100 at t=3.0) cannot rewind the scroll
        // and is dropped; the playhead continues toward the box end.
        assert_eq!(map.x_at(3.0), 400.0);
        let knots = map.knots();
        assert!(
            knots.windows(2).all(|pair| pair[0].x < pair[1].x && pair[0].time <= pair[1].time),
            "knots must advance in both x and time: {knots:?}"
        );
    }

    #[test]
    fn t_at_inverts_x_at_across_the_whole_map() {
        // `t_at` is the inverse map the ghost pass must rely on: a
        // head at strip x lights at the audio time whose playhead
        // sits there. Over every knot span, x_at's segment lerp and
        // t_at's segment lerp are exact inverses, so composing them
        // must recover any interior time — on both slopes of an
        // anchored map (a first-beat anchor changes the segment slope
        // after it, exposing any inversion error as a discontinuity
        // at the knot).
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(4);
        let anchors = vec![
            ScrollKnot { time: 1.0, x: 350.0 },
            ScrollKnot { time: 3.0, x: 100.0 },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        assert_eq!(map.knots()[1].x, 350.0, "the kept anchor splits the slope");

        // The map's domain runs to its last knot: past it `x_at`
        // saturates at the final x and no inverse can reach further.
        // Sample densely inside, interior and at knot edges alike.
        let (t0, t1) = (map.knots()[0].time, map.knots().last().unwrap().time);
        let (x0, x1) = (map.knots()[0].x, map.knots().last().unwrap().x);
        for t in (0..=100).map(|i| t0 + (t1 - t0) * i as f64 / 100.0) {
            let round = map.t_at(map.x_at(t));
            assert!(
                (round - t).abs() < 1e-2,
                "t_at(x_at({t})) = {round}, not near {t}"
            );
        }
        // And the inverse direction: any x within the playhead's range
        // round-trips to its own time.
        for x in (0..=100).map(|i| x0 + (x1 - x0) * i as f32 / 100.0) {
            let round = map.x_at(map.t_at(x));
            assert!(
                (round - x).abs() < 1.0,
                "x_at(t_at({x})) = {round}, not near {x}"
            );
        }
    }

    #[test]
    fn first_beat_anchor_replaces_its_box_edge_not_double_booked() {
        // A first beat at score 0 sounds at 0 with its head 160px past
        // the box's left edge (the edge sits at the barline, before
        // clef + key signature). The anchor must replace the edge —
        // keeping both would scroll 160px in zero time, a visible
        // twitch at the measure start.
        let measures = vec![
            box_at(0, 0.0, 400.0, 0.0, 4.0),
            box_at(1, 400.0, 800.0, 4.0, 8.0),
        ];
        let timeline = identity_timeline(8);
        let anchors = vec![ScrollKnot { time: 4.0, x: 560.0 }];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let knots = map.knots();
        // No zero-duration segments anywhere.
        assert!(
            knots.windows(2).all(|pair| pair[1].time > pair[0].time),
            "zero-duration knot pair: {knots:?}"
        );
        // The m1 anchor won the tie over the m1 left edge.
        assert!(
            knots.iter().any(|knot| knot.time == 4.0 && knot.x == 560.0),
            "anchor must survive the merge: {knots:?}"
        );
    }

    #[test]
    fn anchors_without_x_advance_are_dropped() {
        // Two onsets sharing one printed head (a repeated note
        // engraved once): the second anchor cannot move the playhead
        // and is dropped rather than stalling the scroll.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(4);
        let anchors = vec![
            ScrollKnot { time: 1.0, x: 200.0 },
            ScrollKnot { time: 2.0, x: 200.25 },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        assert!(
            !map.knots().iter().any(|knot| knot.time == 2.0),
            "stalled anchor must be dropped: {:?}",
            map.knots()
        );
    }

    #[test]
    fn conflicting_same_time_anchors_use_their_median() {
        // Two notes sound at the same instant but their printed heads
        // sit 200px apart (a dyad whose members were matched a beat
        // apart). Furthest-wins parked the playhead on the extreme and
        // the other member lit a full measure behind it. The median
        // sits the playhead between them so neither member is more
        // than half the spread off.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(4);
        let anchors = vec![
            ScrollKnot { time: 1.0, x: 100.0 },
            ScrollKnot { time: 1.0, x: 300.0 },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        assert_eq!(map.x_at(1.0), 200.0, "playhead divides the conflict");
        // Monotone in both axes still holds.
        let knots = map.knots();
        assert!(
            knots
                .windows(2)
                .all(|pair| pair[0].x < pair[1].x && pair[0].time <= pair[1].time),
            "knots must advance: {knots:?}"
        );
    }

    #[test]
    fn a_real_chord_keeps_its_shared_column() {
        // A chord's members print at the same head column; their
        // median is that column, so the median rule changes nothing
        // for the common case — the playhead lands on the chord.
        let measures = vec![box_at(0, 0.0, 400.0, 0.0, 4.0)];
        let timeline = identity_timeline(4);
        let anchors = vec![
            ScrollKnot { time: 1.0, x: 200.1 },
            ScrollKnot { time: 1.0, x: 200.4 },
            ScrollKnot { time: 1.0, x: 200.2 },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let x = map.x_at(1.0);
        assert!((x - 200.2).abs() <= 0.2, "median keeps the chord: {x}");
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
    fn crawl_into_run_gets_a_glide_ramp_with_anchors_intact() {
        // A crawl (40px over 2s = 20 px/s) snaps into a dense run
        // (480px over 0.5s = 960 px/s). The anchors cannot move — but
        // the single 48× velocity discontinuity must dissolve into a
        // stepped ramp.
        let measures = vec![box_at(0, 0.0, 1000.0, 0.0, 10.0)];
        let timeline = identity_timeline(10);
        let anchors = vec![
            ScrollKnot { time: 2.0, x: 100.0 },
            ScrollKnot { time: 4.0, x: 140.0 }, // crawl exit
            ScrollKnot { time: 4.5, x: 620.0 }, // run start (burst entry)
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let knots = map.knots();

        // Both anchors survive bit-exact.
        assert!(knots.contains(&ScrollKnot { time: 4.0, x: 140.0 }));
        assert!(knots.contains(&ScrollKnot { time: 4.5, x: 620.0 }));
        assert_eq!(map.x_at(4.0), 140.0, "anchor hit at its own moment");
        assert_eq!(map.x_at(4.5), 620.0, "run edge hit at its own moment");

        // The burst segment was subdivided into a ramp.
        let interior = knots
            .iter()
            .filter(|knot| knot.time > 4.0 && knot.time < 4.5)
            .count();
        assert!(interior >= 4, "burst should be subdivided: {knots:?}");

        // The crawl feeding the burst lifts before the run: its front
        // stays at crawl speed while its tail accelerates toward it.
        let early = f64::from(map.x_at(3.5) - map.x_at(2.5));
        let late = f64::from(map.x_at(4.0) - map.x_at(3.6)) / 0.4;
        assert!(early < 20.0, "crawl front stays at crawl speed: {early}");
        assert!(late > 25.0, "crawl tail lifts toward the run: {late}");

        // Monotone in both axes, and total travel unchanged.
        assert!(knots
            .windows(2)
            .all(|pair| pair[0].x < pair[1].x && pair[0].time < pair[1].time));
        let (t0, t1) = (4.0, 4.5);
        let walked = map.x_at(t1) - map.x_at(t0);
        assert!((walked - 480.0).abs() < 1e-2, "traversed span preserved: {walked}");
    }

    #[test]
    fn even_scroll_is_not_subdivided() {
        // Identical segment speeds are not a burst: no glide knots.
        let measures = vec![box_at(0, 0.0, 1000.0, 0.0, 10.0)];
        let timeline = identity_timeline(10);
        let anchors = vec![
            ScrollKnot { time: 2.0, x: 200.0 },
            ScrollKnot { time: 4.0, x: 400.0 },
            ScrollKnot { time: 6.0, x: 600.0 },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        assert_eq!(
            map.knots().len(),
            5,
            "no interior glide knots for a steady scroll: {:?}",
            map.knots()
        );
        for knot in map.knots() {
            assert!(
                (knot.time == 0.0
                    || knot.time == 2.0
                    || knot.time == 4.0
                    || knot.time == 6.0
                    || knot.time == 9.0),
                "unexpected knot: {knot:?}"
            );
        }
    }

    #[test]
    fn glided_map_still_inverts_and_stays_monotone() {
        // The glide inserts knots; the map must keep piecewise-linear
        // inversion on the *whole* domain, exactly as before.
        let measures = vec![box_at(0, 0.0, 1000.0, 0.0, 10.0)];
        let timeline = identity_timeline(10);
        let anchors = vec![
            ScrollKnot { time: 2.0, x: 90.0 },
            ScrollKnot { time: 4.0, x: 130.0 },
            ScrollKnot { time: 4.5, x: 610.0 },
            ScrollKnot { time: 8.0, x: 900.0 },
        ];
        let map = ScrollMap::build_with_anchors(&measures, &timeline, &anchors);
        let knots = map.knots();
        assert!(knots.len() >= 8, "ramps added interior knots: {knots:?}");

        let (t0, t1) = (knots[0].time, knots.last().unwrap().time);
        for t in (0..=200).map(|s| t0 + (t1 - t0) * s as f64 / 200.0) {
            let round = map.t_at(map.x_at(t));
            assert!(
                (round - t).abs() < 1e-2,
                "t_at(x_at({t})) = {round}, not near {t}"
            );
        }
    }
}
