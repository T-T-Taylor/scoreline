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

/// How a note's energy folds into pitch classes, modeling a piano
/// tone's harmonic series. The k-th harmonic sits at 12·log2(k)
/// semitones above the fundamental: k = 2, 4, 8 double back into the
/// fundamental's class, k = 3, 6 land a fifth up (+7), k = 5 a major
/// third up (+4), k = 7 just under a minor seventh (+10). Partial
/// amplitude falls off roughly 1/k, and the audio extractor measures
/// each partial's *power* (≈1/k²), so class weights are the 1/k² sums:
/// fundamental 1.328, +7 ≈ 0.139, +4 = 0.04, +10 ≈ 0.02. Cosine
/// distance is scale-free — these shape the synth vectors to match the
/// audio's harmonic-rich direction instead of pure occupancy.
const HARMONIC_FOLDING: [(usize, f32); 4] = [
    (0, 1.0 + 0.25 + 0.0625 + 0.015625), // k = 1, 2, 4, 8
    (7, 1.0 / 9.0 + 1.0 / 36.0),         // k = 3, 6
    (4, 1.0 / 25.0),                     // k = 5
    (10, 1.0 / 49.0),                    // k = 7
];

/// Synthesizes score chroma as harmonic-aware pitch-class occupancy
/// over `frames` hops.
///
/// Each sounding note adds its [`HARMONIC_FOLDING`] pattern to its
/// pitch-class bin per frame (occupancy weight, not velocity, so
/// synthesized frames stay comparable in shape to spectral chroma).
/// `hop_time` maps frames to score seconds; times outside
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
        let pattern = note_chroma_pattern(note.pitch);
        for frame in &mut frames[first..last_excl] {
            for (bin, &weight) in frame.iter_mut().zip(&pattern) {
                *bin += weight;
            }
        }
    }

    frames
}

/// A single note's chroma contribution: its pitch class shaded by the
/// harmonic folding above. Used both by the bulk synthesis and by
/// per-note confidence in the alignment core ("does the audio sound
/// like this note here?").
pub fn note_chroma_pattern(pitch: u8) -> [f32; 12] {
    let class = (pitch % 12) as usize;
    let mut pattern = [0.0_f32; 12];
    for &(shift, weight) in &HARMONIC_FOLDING {
        pattern[(class + shift) % 12] += weight;
    }
    pattern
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
        assert!(
            (frames[1][0] - 1.328_125).abs() < 1e-5,
            "occupied while sounding (fundamental-class weight)"
        );
        assert_eq!(frames[1][0], frames[2][0]);
        assert_eq!(frames[3][0], 0.0, "end is exclusive");
    }

    #[test]
    fn a_note_folds_into_its_harmonic_classes() {
        // C4 (class 0): fundamentals land in bin 0, third harmonic in
        // bin 7, fifth in bin 4, seventh in bin 10 — the 1/k² pattern.
        let notes = [note(60, 0.0, 1.0)];
        let frames = synthesized_score_chroma(&notes, 0.5, 2);
        let frame = frames[0];
        assert!((frame[0] - 1.328_125).abs() < 1e-5, "k = 1, 2, 4, 8");
        assert!((frame[7] - (1.0 / 9.0 + 1.0 / 36.0)).abs() < 1e-5, "k = 3, 6");
        assert!((frame[4] - 0.04).abs() < 1e-5, "k = 5");
        assert!((frame[10] - 1.0 / 49.0).abs() < 1e-5, "k = 7");
        // Nothing anywhere else.
        let stray: f32 = frame.iter().enumerate().filter(|(i, _)| ![0, 4, 7, 10].contains(i)).map(|(_, v)| v).sum();
        assert_eq!(stray, 0.0);
    }

    #[test]
    fn two_pitches_accumulate_to_separate_bins() {
        let notes = [note(60, 0.0, 1.0), note(64, 0.0, 1.0)];
        let frames = synthesized_score_chroma(&notes, 0.5, 2);
        assert!((frames[0][0] - 1.328_125).abs() < 1e-5, "C4 → bin 0");
        // E4's fundamental class (4) plus C4's fifth-harmonic fold-in.
        assert!(
            (frames[0][4] - (1.328_125 + 0.04)).abs() < 1e-5,
            "E4 → bin 4 (+ C4's k = 5 tail)"
        );
    }

    #[test]
    fn clamps_out_of_range_times() {
        let notes = [note(60, -2.0, 10.0)];
        let frames = synthesized_score_chroma(&notes, 0.5, 4);
        for frame in &frames {
            assert!((frame[0] - 1.328_125).abs() < 1e-5);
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
