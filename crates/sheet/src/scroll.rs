//! The scroll map: recording time → strip pixels.
//!
//! The chain is two piecewise-linear maps composed:
//!
//! * **alignment warp** — audio seconds → score seconds. The warp path
//!   `(score_frame, audio_frame)` from DTW is the authority here: it
//!   covers rest-only measures and held-note spans where no note
//!   anchors exist, and it carries the artist's rubato. One lookup
//!   table per score frame; ±1 frame of resolution (≈10 ms) is far
//!   below what the eye can track.
//! * **measure boxes** — score seconds → strip x. Each measure's start
//!   time anchors its box's left edge; in between, the strip scrolls
//!   linearly, which matches how note positions are laid out (beat
//!   fraction across the box).
//!
//! The result is monotone by construction: the warp is monotone (DTW
//! disorder is checked at alignment time), boxes advance left-to-right.

use scoreline_core::{AlignedTimeline, MeasureSpan};

use crate::strip::MeasureBox;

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
    /// Builds the map from the strip's measure boxes, the score's
    /// merged measure spans (same global ids), and the alignment's warp
    /// path.
    ///
    /// Boxes without a matching span (detection or transcription
    /// misses) are skipped; a timeline without a warp path falls back
    /// to a global tempo ratio, mapping score time → audio time by one
    /// linear stretch.
    pub fn build(
        measures: &[MeasureBox],
        spans: &[MeasureSpan],
        timeline: &AlignedTimeline,
    ) -> ScrollMap {
        let span_of = |id: u32| {
            spans
                .binary_search_by(|span| span.measure.cmp(&id))
                .ok()
                .map(|index| &spans[index])
        };

        // Score frame → audio frame lookup from the warp path. The hop
        // is derived from the path itself so the map never needs to
        // know the chroma config: ±1 frame (~10 ms) is invisible here.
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
        if hop > 0.0 {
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

        // Score time → audio time: exact through the warp table, else
        // one global stretch (score duration → audio duration).
        let score_duration = spans
            .last()
            .map_or(0.0, |span| span.start_time + span.duration);
        let stretch = if score_duration > 0.0 {
            timeline.audio_duration / score_duration
        } else {
            1.0
        };
        let audio_time_of = |score_time: f64| -> f64 {
            if !audio_at.is_empty() && hop > 0.0 {
                let frame = ((score_time / hop).round() as usize).min(audio_at.len() - 1);
                audio_at[frame]
            } else {
                score_time * stretch
            }
        };

        // Anchors: each measure's start lands at its box's left edge.
        // Enforce monotone audio times (clip) so lerp stays a function.
        let mut knots: Vec<ScrollKnot> = Vec::with_capacity(measures.len() + 1);
        let mut last_time = 0.0_f64;
        for measure_box in measures {
            let Some(span) = span_of(measure_box.measure) else {
                continue;
            };
            let time = audio_time_of(span.start_time).max(last_time);
            last_time = time;
            knots.push(ScrollKnot {
                time,
                x: measure_box.x0,
            });
        }
        // The end anchor: the last box's right edge at its measure's
        // end, so the strip rests after playing out, not at the final
        // barline.
        if let Some(last_box) = measures.last() {
            if let Some(span) = span_of(last_box.measure) {
                let time = audio_time_of(span.start_time + span.duration).max(last_time);
                knots.push(ScrollKnot {
                    time,
                    x: last_box.x1,
                });
            }
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_core::AlignedNoteEvent;

    fn span(measure: u32, start: f64, duration: f64) -> MeasureSpan {
        MeasureSpan {
            measure,
            start_time: start,
            duration,
            length_q: 4.0,
        }
    }

    fn box_at(measure: u32, x0: f32, x1: f32) -> MeasureBox {
        MeasureBox { measure, x0, x1 }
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
        let measures = vec![box_at(0, 0.0, 200.0), box_at(1, 200.0, 400.0)];
        let spans = vec![span(0, 0.0, 2.0), span(1, 2.0, 2.0)];
        let timeline = identity_timeline(4);
        let map = ScrollMap::build(&measures, &spans, &timeline);

        assert_eq!(map.x_at(0.0), 0.0);
        assert_eq!(map.x_at(2.0), 200.0, "second barline at its own time");
        assert_eq!(map.x_at(1.0), 100.0, "mid-measure is linear");
        assert_eq!(map.x_at(4.0), 400.0, "end anchor at the last barline");
        assert_eq!(map.x_at(9.0), 400.0, "clamped after the end");
        assert_eq!(map.x_at(-1.0), 0.0, "clamped before the start");
    }

    #[test]
    fn stretched_warp_slows_the_scroll_by_the_ratio() {
        // Warp doubles: every score second takes two audio seconds.
        // audio_duration = max audio frame + 1 = 9 → hop exactly 1.0.
        let warp: Vec<(usize, usize)> = (0..5).map(|frame| (frame, frame * 2)).collect();
        let timeline = AlignedTimeline::new(Vec::new(), 9.0, 44_100, warp);
        let measures = vec![box_at(0, 0.0, 100.0), box_at(1, 100.0, 200.0)];
        let spans = vec![span(0, 0.0, 2.0), span(1, 2.0, 2.0)];
        let map = ScrollMap::build(&measures, &spans, &timeline);

        // Score 2s ≈ audio 4s → the second measure opens there.
        let x = map.x_at(4.0);
        assert!((x - 100.0).abs() <= 1.0, "2s score at 2× warp = 4s audio: {x}");
        // And the score's end (4s → 8s audio) reaches the end anchor.
        assert!((map.x_at(8.0) - 200.0).abs() <= 1.0);
    }

    #[test]
    fn missing_warp_falls_back_to_a_global_stretch() {
        let timeline = AlignedTimeline::new(Vec::new(), 8.0, 44_100, vec![]);
        let measures = vec![box_at(0, 0.0, 100.0), box_at(1, 100.0, 200.0)];
        let spans = vec![span(0, 0.0, 2.0), span(1, 2.0, 2.0)];
        let map = ScrollMap::build(&measures, &spans, &timeline);

        // Score 4s total stretched to 8s audio: score 2s lands at 4s.
        assert!((map.x_at(4.0) - 100.0).abs() <= 1.0);
        assert!((map.x_at(8.0) - 200.0).abs() <= 1.0);
    }

    #[test]
    fn boxes_without_spans_are_skipped() {
        let timeline = identity_timeline(9);
        let measures = vec![box_at(0, 0.0, 100.0), box_at(1, 100.0, 200.0), box_at(2, 200.0, 300.0)];
        let spans = vec![span(0, 0.0, 4.0), span(2, 4.0, 4.0)];
        let map = ScrollMap::build(&measures, &spans, &timeline);

        // Measure 1's span is missing: measure 2's box anchors at 4s.
        assert!((map.x_at(4.0) - 200.0).abs() <= 1.0, "{}", map.x_at(4.0));
        assert!((map.x_at(8.0) - 300.0).abs() <= 1.0);
    }

    #[test]
    fn empty_inputs_return_zero_x() {
        let timeline = identity_timeline(1);
        let map = ScrollMap::build(&[], &[], &timeline);
        assert_eq!(map.x_at(1.0), 0.0);
    }

    #[test]
    fn warp_disorder_is_flattened_monotone() {
        // A path that locally jumps backward in audio time: the map
        // must clip, never go backward.
        let warp: Vec<(usize, usize)> = vec![(0, 0), (1, 3), (2, 2), (3, 5), (4, 6)];
        let timeline = AlignedTimeline::new(Vec::new(), 6.0, 44_100, warp);
        let measures = vec![box_at(0, 0.0, 100.0), box_at(1, 100.0, 200.0), box_at(2, 200.0, 300.0)];
        let spans = vec![span(0, 0.0, 2.0), span(1, 2.0, 2.0), span(2, 4.0, 2.0)];
        let map = ScrollMap::build(&measures, &spans, &timeline);

        let mut last = f64::NEG_INFINITY;
        for knot in &map.knots {
            assert!(knot.time >= last, "knots must not go backward: {knot:?}");
            last = knot.time;
        }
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
}
