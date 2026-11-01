//! Score-side chroma: `NoteEvent`s → synthesized chroma frames.
//!
//! Built on the **audio feature frame grid** (same `hop_time`), so score and
//! audio frames advance at the same wall-clock rate and the DTW warp path can
//! express tempo differences directly.
//!
//! Occupancy semantics: a note contributes to frames whose time falls in
//! `[start_time, end_time)` — the same exclusive-end rule the alignment core
//! and preview use for `active_at`.

use scoreline_core::NoteEvent;

/// Synthesizes score chroma as pitch-class occupancy over `frames` hops.
///
/// Each sounding note adds 1 to its pitch-class bin per frame (occupancy
/// weight, not velocity, so synthesized frames stay comparable in shape to
/// spectral chroma). `hop_time` maps frames to score seconds; times outside
/// `[0, frames × hop_time)` clamp to the edge frames.
pub fn synthesized_score_chroma(
    notes: &[NoteEvent],
    hop_time: f64,
    total_frames: usize,
) -> Vec<[f32; 12]> {
    let mut frames = vec![[0.0_f32; 12]; total_frames];
    if total_frames == 0 || hop_time <= 0.0 {
        return frames;
    }

    for note in notes {
        if note.end_time <= note.start_time {
            continue;
        }
        // Frame f is active iff `start ≤ f·hop < end`:
        //   first = ceil(start/hop), last-exclusive = ceil(end/hop).
        let first = (note.start_time / hop_time).ceil().clamp(0.0, total_frames as f64) as usize;
        let last_excl = (note.end_time / hop_time).ceil().clamp(0.0, total_frames as f64) as usize;
        for frame in &mut frames[first..last_excl] {
            frame[(note.pitch % 12) as usize] += 1.0;
        }
    }

    frames
}

/// Centers a moving-average box filter over each frame (±`half_width`
/// frames, edge-clamped). Used to tolerate small onset jitter between score
/// and performance; alignment remaps through the warp path, so a half-frame
/// boundary bias is far below the frame resolution.
pub fn box_smooth(frames: &mut [[f32; 12]], half_width: usize) {
    if half_width == 0 || frames.is_empty() {
        return;
    }
    let smoothed: Vec<[f32; 12]> = (0..frames.len())
        .map(|i| {
            let lo = i.saturating_sub(half_width);
            let hi = (i + half_width + 1).min(frames.len());
            let count = hi - lo;
            let mut acc = [0.0_f32; 12];
            for window_frame in &frames[lo..hi] {
                for (a, &b) in acc.iter_mut().zip(window_frame.iter()) {
                    *a += b;
                }
            }
            acc.map(|v| v / count as f32)
        })
        .collect();
    frames.copy_from_slice(&smoothed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(pitch: u8, start: f64, end: f64) -> NoteEvent {
        NoteEvent {
            pitch,
            start_time: start,
            end_time: end,
            velocity: 100,
            track: 0,
            instrument: None,
        }
    }

    #[test]
    fn occupancy_spans_active_frames() {
        // hop 0.5 s → 4 frames: 0.0, 0.5, 1.0, 1.5.
        let notes = [note(60, 0.25, 1.25)]; // occupies frames 1, 2 (times 0.5, 1.0)
        let frames = synthesized_score_chroma(&notes, 0.5, 4);
        assert_eq!(frames[0][0], 0.0, "before onset");
        assert_eq!(frames[1][0], 1.0, "occupied while sounding");
        assert_eq!(frames[2][0], 1.0);
        assert_eq!(frames[3][0], 0.0, "end is exclusive");
    }

    #[test]
    fn two_pitches_accumulate_to_separate_bins() {
        let notes = [note(60, 0.0, 1.0), note(64, 0.0, 1.0)];
        let frames = synthesized_score_chroma(&notes, 0.5, 2);
        assert_eq!(frames[0][0], 1.0, "C4 → bin 0");
        assert_eq!(frames[0][4], 1.0, "E4 → bin 4");
    }

    #[test]
    fn clamps_out_of_range_times() {
        let notes = [note(60, -2.0, 10.0)];
        let frames = synthesized_score_chroma(&notes, 0.5, 4);
        for frame in &frames {
            assert_eq!(frame[0], 1.0);
        }
    }

    #[test]
    fn smoothing_spreads_and_averages() {
        let mut frames = vec![[0.0; 12]; 3];
        frames[1][4] = 9.0;
        box_smooth(&mut frames, 1);
        assert!((frames[0][4] - 4.5).abs() < 1e-6, "half of center weight");
        assert!((frames[1][4] - 3.0).abs() < 1e-6, "9 / 3 frames");
        assert!((frames[2][4] - 4.5).abs() < 1e-6);
    }

    #[test]
    fn empty_inputs_produce_empty_output() {
        assert!(synthesized_score_chroma(&[], 0.5, 0).is_empty());
        assert!(synthesized_score_chroma(&[note(60, 0.0, 1.0)], 0.5, 0).is_empty());
    }
}
