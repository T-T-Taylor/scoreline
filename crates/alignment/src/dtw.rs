//! Banded DTW over chroma frames with cosine distance.
//!
//! Window: a Sakoe-Chiba band that follows the **identity-scaled diagonal**
//! — cell `(i, j)` (audio frame `i`, score frame `j`) is admissible iff
//! `|j − target(i)| ≤ w` with `target(i) = round(i·(m−1)/(n−1))`. A plain
//! `|i − j| ≤ w` band would break whenever the performance is globally
//! faster or slower than the score (any tempo ratio ≠ 1 drifts off-diagonal).

use scoreline_audio_features::ChromaFeatures;
use scoreline_core::{AlignedNoteEvent, AlignedTimeline, NoteEvent};

use crate::score_chroma::{box_smooth, note_chroma_pattern, synthesized_score_chroma};

/// Alignment knobs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlignmentOptions {
    /// Half-width of the DTW band in frames (`w`); each audio row admits
    /// `2w + 1` score columns. 500 frames ≈ ±5.8 s of deviation from the
    /// identity-scaled diagonal at 11.6 ms hops.
    pub band_half_width: usize,
    /// ± frames of box smoothing applied to the synthesized score chroma
    /// (tolerates small onset jitter between notation and performance).
    pub score_smoothing_half_frames: usize,
}

impl Default for AlignmentOptions {
    fn default() -> Self {
        Self {
            band_half_width: 500,
            score_smoothing_half_frames: 1,
        }
    }
}

/// Alignment outcome: the timeline plus statistics the GUI can surface.
#[derive(Debug, Clone, PartialEq)]
pub struct AlignmentResult {
    pub timeline: AlignedTimeline,
    /// Mean cosine cost along the warp path: 0 = flawless, 1 = garbage.
    /// `1 − mean_path_cost` is a practical overall-confidence score.
    pub mean_path_cost: f64,
}

impl AlignmentResult {
    pub fn overall_confidence(&self) -> f64 {
        (1.0 - self.mean_path_cost).clamp(0.0, 1.0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AlignmentError {
    #[error("score contains no notes to align")]
    NoNotes,

    #[error("audio features contain no frames")]
    NoAudioFrames,

    #[error("audio features carry no time information (hop_time = 0)")]
    NoFrameClock,
}

/// Aligns score notes to audio chroma features, producing an
/// [`AlignedTimeline`] with per-note confidences and the raw warp path.
///
/// Per-note confidence answers "was this pitch actually played around
/// the note's aligned time": the note's own harmonic chroma pattern vs
/// the audio mix (best over a ±3-frame neighborhood). It stays robust
/// when the performance's voicing or arrangement differs from the
/// printed score — a full-mix comparison would punish those mismatches
/// as if the note itself were missing. On a matched pair (see the
/// `harmonic_performance_scores_high_per_note_presence` test) the
/// metric confirms the vast majority of notes.
pub fn align(
    notes: &[NoteEvent],
    audio: &ChromaFeatures,
    options: AlignmentOptions,
) -> Result<AlignmentResult, AlignmentError> {
    if notes.is_empty() {
        return Err(AlignmentError::NoNotes);
    }
    if audio.frames.is_empty() {
        return Err(AlignmentError::NoAudioFrames);
    }
    if audio.hop_time <= 0.0 {
        return Err(AlignmentError::NoFrameClock);
    }

    let hop = audio.hop_time;
    // Score frame grid at the audio frame rate; the warp path maps between
    // the two time axes and thus carries any tempo differences.
    let score_duration = notes.iter().map(|n| n.end_time).fold(0.0_f64, f64::max);
    let score_frames = ((score_duration / hop).ceil() as usize).max(1);

    let mut score = synthesized_score_chroma(notes, hop, score_frames);
    box_smooth(&mut score, options.score_smoothing_half_frames);

    let dtw = run_dtw(&audio.frames, &score, options.band_half_width);
    let note_map = build_note_map(&dtw.warp, score_frames, hop);

    let mut aligned_notes = Vec::with_capacity(notes.len());
    for note in notes {
        let score_start = frame_of(note.start_time, hop, score_frames);
        let score_end = frame_of(note.end_time, hop, score_frames).max(score_start);
        let audio_start = note_map.audio_time_at(score_start);
        let audio_end = note_map.audio_time_at(score_end).max(audio_start);

        // Confidence: does the audio actually sound like THIS note
        // around its mapped midpoint? The note's own chroma pattern vs
        // the audio mix answers "was this pitch played here" directly,
        // and stays robust when the performance's voicing differs from
        // the printed arrangement — a full-mix comparison would punish
        // those differences as if the note itself were missing. The
        // ±3-frame neighborhood (~±32 ms) tolerates warp jitter below
        // note granularity.
        let midpoint_frame = (score_start + score_end) / 2;
        let audio_frame = note_map
            .audio_frames[midpoint_frame]
            .round()
            .clamp(0.0, audio.frames.len() as f64 - 1.0) as usize;
        let pattern = note_chroma_pattern(note.pitch);
        let neighborhood = 3_usize;
        let confidence = (0..=2 * neighborhood)
            .map(|offset| {
                let frame = (audio_frame + offset).saturating_sub(neighborhood)
                    .min(audio.frames.len() - 1);
                1.0 - cosine_cost(&audio.frames[frame], &pattern)
            })
            .fold(0.0_f64, f64::max);

        aligned_notes.push(AlignedNoteEvent {
            pitch: note.pitch,
            audio_start,
            audio_end,
            score_start: note.start_time,
            score_end: note.end_time,
            velocity: note.velocity,
            track: note.track,
            confidence: confidence as f32,
        });
    }

    let warp_path = dtw
        .warp
        .iter()
        .map(|(audio_frame, score_frame)| (*score_frame, *audio_frame))
        .collect();

    // The score→audio map the note windows were just built with, on
    // the extractor's own hop clock. Exported so consumers (the sheet
    // scroll) index the same mapping instead of re-deriving a clock
    // from the path and audio_duration — a derived hop disagrees with
    // this one and desyncs the playhead from the lights.
    let score_to_audio: Vec<f64> = note_map
        .audio_frames
        .iter()
        .map(|audio_frame| audio_frame * hop)
        .collect();

    Ok(AlignmentResult {
        timeline: AlignedTimeline::new(
            aligned_notes,
            audio.audio_duration,
            audio.sample_rate,
            warp_path,
        )
        .with_score_map(score_to_audio, hop),
        mean_path_cost: dtw.mean_cost,
    })
}

/// Score-time → frame index, clamped to the frame grid.
fn frame_of(time: f64, hop_time: f64, total_frames: usize) -> usize {
    if total_frames == 0 {
        return 0;
    }
    ((time / hop_time).round().max(0.0) as usize).min(total_frames - 1)
}

/// Cosine distance between chroma frames: 0 = identical, 1 = uncorrelated.
/// All-zero vs all-zero is a match (both sides silent); one silent side and
/// one sounding side is a maximal mismatch.
fn cosine_cost(a: &[f32; 12], b: &[f32; 12]) -> f64 {
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 && nb == 0.0 {
        0.0
    } else if na == 0.0 || nb == 0.0 {
        1.0
    } else {
        1.0 - (dot / (na * nb)).clamp(0.0, 1.0) as f64
    }
}

/// A finished warp path in `(audio frame, score frame)` order, start→end.
struct Warp {
    warp: Vec<(usize, usize)>,
    mean_cost: f64,
}

/// Runs the banded DTW and backtracks the optimal path.
fn run_dtw(audio: &[[f32; 12]], score: &[[f32; 12]], band_half_width: usize) -> Warp {
    let n = audio.len();
    let m = score.len();
    let band = band_half_width.max(1);

    // Fixed physical row capacity; logical windows are clamped subsets.
    let window = (2 * band + 1).min(m).max(1);
    let lo = |i: usize| target_frame(i, n, m).saturating_sub(band);
    let hi = |i: usize| (target_frame(i, n, m) + band).min(m.saturating_sub(1));

    let mut acc = vec![f32::INFINITY; n * window];
    let mut from = vec![0_u8; n * window];
    const DIAG: u8 = 0;
    const UP: u8 = 1;
    const LEFT: u8 = 2;
    const START: u8 = 3;

    for i in 0..n {
        let (lo_i, hi_i) = (lo(i), hi(i));
        for (j_rel, j) in (lo_i..=hi_i).enumerate() {
            let cost = cosine_cost(&audio[i], &score[j]) as f32;
            let idx = i * window + j_rel;

            if i == 0 && j == 0 {
                acc[idx] = cost;
                from[idx] = START;
                continue;
            }

            let (mut best, mut dir) = (f32::INFINITY, DIAG);
            // left: same row, previous score frame
            if j_rel > 0 {
                let value = acc[idx - 1];
                if value < best {
                    best = value;
                    dir = LEFT;
                }
            }
            // up / diag: previous audio row (only cells inside its window)
            if i > 0 {
                let (lo_prev, hi_prev) = (lo(i - 1), hi(i - 1));
                if j >= lo_prev && j <= hi_prev {
                    let value = acc[(i - 1) * window + (j - lo_prev)];
                    if value < best {
                        best = value;
                        dir = UP;
                    }
                }
                if j > lo_prev && j - 1 <= hi_prev {
                    let value = acc[(i - 1) * window + (j - 1 - lo_prev)];
                    if value < best {
                        best = value;
                        dir = DIAG;
                    }
                }
            }

            if best.is_finite() {
                acc[idx] = best + cost;
                from[idx] = dir;
            }
        }
    }

    let (last_i, last_j) = (n - 1, m - 1);
    let corner_in_band = last_j >= lo(last_i) && last_j <= hi(last_i);
    let end_index = corner_in_band
        .then(|| last_i * window + (last_j - lo(last_i)))
        .filter(|&idx| acc[idx].is_finite());

    // The corner must be in-band and reachable for an optimal path.
    let Some(end_index) = end_index else {
        return Warp {
            warp: trivial_warp(n, m),
            mean_cost: 1.0,
        };
    };
    let end_cost = acc[end_index];

    // Walk the backpointers from the corner back to the start cell.
    let mut path: Vec<(usize, usize)> = Vec::with_capacity(n + m);
    let (mut i, mut j) = (last_i, last_j);
    loop {
        let direction = from[i * window + (j - lo(i))];
        path.push((i, j));
        match direction {
            START => break,
            UP => i -= 1,
            LEFT => j -= 1,
            _ => (i, j) = (i - 1, j - 1), // DIAG
        }
    }
    path.reverse();

    Warp {
        mean_cost: (end_cost / path.len() as f32) as f64,
        warp: path,
    }
}

/// Serial fallback when the band made the corner unreachable: identity map
/// sampled uniformly between the two frame grids.
fn trivial_warp(n: usize, m: usize) -> Vec<(usize, usize)> {
    let steps = (n + m).max(2) - 1;
    (0..=steps)
        .map(|s| {
            (
                (s * (n - 1) / steps).min(n - 1),
                (s * (m - 1) / steps).min(m - 1),
            )
        })
        .collect()
}

/// Identity diagonal sample point for audio frame `i` on the score grid.
fn target_frame(i: usize, n: usize, m: usize) -> usize {
    if n <= 1 {
        0
    } else {
        (i as f64 * (m - 1) as f64 / (n - 1) as f64).round() as usize
    }
}

/// Score-frame → audio-frame mapping extracted from the warp path, with gaps
/// filled by linear interpolation between anchored frames.
struct NoteMap {
    audio_frames: Vec<f64>,
    hop: f64,
}

impl NoteMap {
    fn audio_time_at(&self, score_frame: usize) -> f64 {
        self.audio_frames[score_frame] * self.hop
    }
}

fn build_note_map(warp: &[(usize, usize)], score_frames: usize, hop: f64) -> NoteMap {
    // Aggregate: a score frame can appear in several path cells (a vertical
    // run); average the audio frames they map to.
    let (mut sums, mut counts) = (vec![0.0_f64; score_frames], vec![0_u32; score_frames]);
    for &(audio_frame, score_frame) in warp {
        sums[score_frame] += audio_frame as f64;
        counts[score_frame] += 1;
    }
    let mut mapped: Vec<Option<f64>> = sums
        .iter()
        .zip(&counts)
        .map(|(sum, count)| (*count > 0).then(|| sum / f64::from(*count)))
        .collect();

    // Frames before the first anchor and after the last follow their edge.
    let first = mapped.iter().position(|v| v.is_some()).unwrap_or(0);
    let first_value = mapped[first].unwrap_or(0.0);
    mapped[..first].fill(Some(first_value));
    let last = mapped.iter().rposition(|v| v.is_some()).unwrap_or(first);
    let last_value = mapped[last].unwrap_or(first_value);
    mapped[last + 1..].fill(Some(last_value));

    // Interpolate anchored stretches so every frame maps and monotonicity
    // survives (anchors are already non-decreasing in audio frames).
    let mut prev_anchor = first;
    for frame in first..=last {
        let Some(current) = mapped[frame] else {
            continue;
        };
        for gap_frame in prev_anchor + 1..frame {
            let t = (gap_frame - prev_anchor) as f64 / (frame - prev_anchor) as f64;
            mapped[gap_frame] = Some(
                mapped[prev_anchor].unwrap_or(0.0) + (current - mapped[prev_anchor].unwrap_or(0.0)) * t,
            );
        }
        prev_anchor = frame;
    }

    NoteMap {
        audio_frames: mapped.into_iter().map(|v| v.unwrap_or(0.0)).collect(),
        hop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_audio_features::{ChromaFeatures, ChromaOptions, extract_chroma};
    use std::f64::consts::TAU;

    const RATE: u32 = 44_100;
    /// One hop at window 2048 / hop 512 @ 44.1 kHz, for tolerance math.
    const HOP_SECS: f64 = 512.0 / 44_100.0;

    /// Equal-tempered frequency for MIDI `pitch`, A4 = 440 Hz.
    fn freq(pitch: u8) -> f64 {
        440.0 * ((f64::from(pitch) - 69.0) / 12.0).exp2()
    }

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

    /// Renders each note as a sine tone at exactly its own start/end times.
    /// This *is* the ground truth: whatever times go in, chroma extraction
    /// sees audio that sounds then.
    fn render_sines(notes: &[NoteEvent]) -> Vec<f32> {
        let rate = f64::from(RATE);
        let total = notes.iter().map(|n| n.end_time).fold(0.0, f64::max);
        let mut samples = vec![0.0_f32; (total * rate).ceil() as usize];
        let fade = 0.005 * rate; // 5 ms ramps; inaudible to chroma, no clicks
        for note in notes {
            let frequency = freq(note.pitch);
            let first = (note.start_time * rate).floor() as usize;
            let last_excl = ((note.end_time * rate).ceil() as usize).min(samples.len());
            for (offset, sample) in samples[first..last_excl].iter_mut().enumerate() {
                let i = first + offset;
                let envelope_in =
                    ((i as f64 - note.start_time * rate) / fade).clamp(0.0, 1.0);
                let envelope_out =
                    ((note.end_time * rate - i as f64) / fade).clamp(0.0, 1.0);
                let envelope = envelope_in.min(envelope_out);
                *sample += (envelope * (TAU * frequency * i as f64 / rate).sin()) as f32;
            }
        }
        samples
    }

    fn chroma_of(samples: &[f32]) -> ChromaFeatures {
        extract_chroma(samples, RATE, ChromaOptions::default())
    }

    /// Diatonic melody spanning 4 s, changing note every 0.5 s.
    fn melody() -> Vec<NoteEvent> {
        [60u8, 62, 64, 65, 67, 69, 71, 72]
            .iter()
            .enumerate()
            .map(|(k, &pitch)| note(pitch, 0.5 * k as f64, 0.5 * k as f64 + 0.5))
            .collect()
    }

    /// Renders notes as a piano-ish tone: fundamental plus harmonics
    /// (k = 2, 3, 4, 5 at 1/k amplitude) so the audio carries the
    /// harmonic content real recordings have — the confidence metric's
    /// honest control condition.
    fn render_harmonic(notes: &[NoteEvent], rate: u32) -> Vec<f32> {
        let rate = f64::from(rate);
        let total = notes.iter().map(|n| n.end_time).fold(0.0, f64::max);
        let mut samples = vec![0.0_f32; (total * rate).ceil() as usize];
        let fade = 0.005 * rate;
        for note in notes {
            let frequency = freq(note.pitch);
            let first = (note.start_time * rate).floor() as usize;
            let last_excl = ((note.end_time * rate).ceil() as usize).min(samples.len());
            for (offset, sample) in samples[first..last_excl].iter_mut().enumerate() {
                let i = first + offset;
                let t = i as f64 / rate;
                let envelope_in = ((i as f64 / rate - note.start_time) / fade).clamp(0.0, 1.0);
                let envelope_out = ((note.end_time - i as f64 / rate) / fade).clamp(0.0, 1.0);
                let envelope = envelope_in.min(envelope_out);
                let mut value = 0.0_f64;
                for k in 1..=5_u32 {
                    value += (TAU * frequency * k as f64 * t).sin() / k as f64;
                }
                *sample += (envelope * value) as f32;
            }
        }
        samples
    }

    #[test]
    fn harmonic_performance_scores_high_per_note_presence() {
        // Control for the presence-confidence metric: a performance
        // that matches the score exactly (harmonic-rich tones, 8%
        // tempo stretch) must yield high per-note confidence —
        // otherwise "did this note sound?" is measuring noise.
        let score = melody();
        const STRETCH: f64 = 1.08;
        let performance: Vec<NoteEvent> = score
            .iter()
            .map(|n| note(n.pitch, STRETCH * n.start_time, STRETCH * n.end_time))
            .collect();
        let chroma = chroma_of(&render_harmonic(&performance, RATE));

        let result = align(&score, &chroma, AlignmentOptions::default()).unwrap();
        let strong = result
            .timeline
            .notes
            .iter()
            .filter(|n| n.confidence > 0.6)
            .count();
        assert!(
            strong >= score.len() * 9 / 10,
            "only {strong}/{} notes above 0.6 on a matched pair",
            score.len()
        );
        for aligned in &result.timeline.notes {
            assert!(
                (aligned.audio_start - STRETCH * aligned.score_start).abs() < 0.06,
                "pitch {}: start {:.3}, expected {:.3}",
                aligned.pitch,
                aligned.audio_start,
                STRETCH * aligned.score_start
            );
        }
    }

    #[test]
    fn exact_performance_recovers_score_times() {
        let score = melody();
        let chroma = chroma_of(&render_sines(&score));
        let result = align(&score, &chroma, AlignmentOptions::default()).unwrap();

        assert_eq!(result.timeline.notes.len(), score.len());
        assert_eq!(result.timeline.sample_rate, RATE);
        assert!((result.timeline.audio_duration - 4.0).abs() < 1e-9);

        assert!(
            result.overall_confidence() > 0.6,
            "mean path cost {:.3}",
            result.mean_path_cost
        );
        // ~5 frames of slack; transition transients alone are ~2 frames wide.
        const TOLERANCE: f64 = 0.06;
        for aligned in &result.timeline.notes {
            assert!(
                (aligned.audio_start - aligned.score_start).abs() < TOLERANCE,
                "pitch {}: recovered start {:.3}s, score {:.3}s",
                aligned.pitch,
                aligned.audio_start,
                aligned.score_start
            );
            assert!(
                (aligned.duration() - 0.5).abs() < TOLERANCE,
                "pitch {}: duration {:.3}s",
                aligned.pitch,
                aligned.duration()
            );
            assert!(
                aligned.confidence > 0.7,
                "pitch {}: mid-note confidence {:.2}",
                aligned.pitch,
                aligned.confidence
            );
        }
        // Recovered onsets stay in order and keep the melody's spacing.
        let pairs = result
            .timeline
            .notes
            .windows(2)
            .all(|w| w[0].audio_start < w[1].audio_start);
        assert!(pairs, "aligned onsets must stay sorted by time");
    }

    #[test]
    fn slower_performance_is_warped_into_place() {
        // Score with a 0.4 s silent lead-in, then the melody.
        let score: Vec<NoteEvent> = [60u8, 62, 64, 65, 67, 69, 71, 72]
            .iter()
            .enumerate()
            .map(|(k, &pitch)| {
                note(pitch, 0.4 + 0.5 * k as f64, 0.4 + 0.5 * k as f64 + 0.5)
            })
            .collect();

        // "Artist" performance: everything uniformly 10% slower (rubato-lite).
        const STRETCH: f64 = 1.1;
        let performance: Vec<NoteEvent> = score
            .iter()
            .map(|n| note(n.pitch, STRETCH * n.start_time, STRETCH * n.end_time))
            .collect();
        let chroma = chroma_of(&render_sines(&performance));

        let result = align(&score, &chroma, AlignmentOptions::default()).unwrap();
        assert!(
            result.overall_confidence() > 0.55,
            "mean path cost {:.3}",
            result.mean_path_cost
        );

        // Every note lands on its stretched real time, not on score time.
        const TOLERANCE: f64 = 0.06; // ~5 frames
        let mut recovered_starts = Vec::new();
        for note in &score {
            let aligned = result
                .timeline
                .notes
                .iter()
                .find(|a| a.pitch == note.pitch && a.score_start == note.start_time)
                .expect("score note must appear in the timeline");
            let truth = STRETCH * note.start_time;
            assert!(
                (aligned.audio_start - truth).abs() < TOLERANCE,
                "pitch {}: recovered {:.3}s, performed at {:.3}s",
                aligned.pitch,
                aligned.audio_start,
                truth
            );
            recovered_starts.push(aligned.audio_start);
        }

        // The 10% stretch itself is recovered: measured span ≈ 1.1× score span.
        let score_span = score.last().unwrap().end_time - score.first().unwrap().start_time;
        let audio_span = result.timeline.notes.last().unwrap().audio_end
            - result.timeline.notes.first().unwrap().audio_start;
        let measured = audio_span / score_span;
        assert!(
            (measured - STRETCH).abs() < 0.08,
            "recovered stretch {measured:.3}, expected ≈ {STRETCH}"
        );

        // Warp path is monotone, covers both grids, and spans corner to corner.
        let hop = chroma.hop_time;
        let score_dur = score.iter().map(|n| n.end_time).fold(0.0, f64::max);
        let m = ((score_dur / hop).ceil() as usize).max(1);
        let warp = &result.timeline.warp_path;
        assert_eq!(warp.first().copied(), Some((0, 0)));
        assert_eq!(warp.last().copied(), Some((m - 1, chroma.frames.len() - 1)));
        assert!(warp.len() >= chroma.frames.len().max(m));
        for pair in warp.windows(2) {
            assert!(pair[1].0 >= pair[0].0 && pair[1].1 >= pair[0].1, "warp {pair:?}");
        }
        assert!(
            recovered_starts.windows(2).all(|w| w[0] < w[1]),
            "warped onsets must stay in performance order"
        );
    }

    #[test]
    fn wrong_melody_scores_low_confidence() {
        // Same rhythm, but pitch classes disjoint from the score's.
        let audio_score: Vec<NoteEvent> = [61u8, 63, 66, 68, 70, 73, 75, 78]
            .iter()
            .enumerate()
            .map(|(k, &pitch)| note(pitch, 0.5 * k as f64, 0.5 * k as f64 + 0.5))
            .collect();
        let chroma = chroma_of(&render_sines(&audio_score));

        let result = align(&melody(), &chroma, AlignmentOptions::default()).unwrap();
        assert!(
            result.overall_confidence() < 0.35,
            "mismatched melodies must score poorly: cost {:.3}",
            result.mean_path_cost
        );
    }

    #[test]
    fn pitch_class_confidence_discriminates() {
        let audio = chroma_of(&render_sines(&[note(60, 0.0, 1.0)])); // a pure C4

        let good = align(
            &[note(60, 0.0, 1.0)],
            &audio,
            AlignmentOptions::default(),
        )
        .unwrap();
        let bad = align(
            &[note(61, 0.0, 1.0)], // C# score against C audio
            &audio,
            AlignmentOptions::default(),
        )
        .unwrap();

        assert!(
            good.timeline.notes[0].confidence > 0.8,
            "{:?}",
            good.timeline.notes[0].confidence
        );
        assert!(
            bad.timeline.notes[0].confidence < 0.4,
            "{:?}",
            bad.timeline.notes[0].confidence
        );
    }

    #[test]
    fn degenerate_inputs_are_errors_not_crashes() {
        let chroma = chroma_of(&vec![0.0_f32; RATE as usize]); // silence, frames exist
        let melody = vec![note(60, 0.0, 1.0)];
        let options = AlignmentOptions::default();

        assert!(matches!(
            align(&[], &chroma, options),
            Err(AlignmentError::NoNotes)
        ));

        let frameless = ChromaFeatures {
            frames: Vec::new(),
            hop_time: HOP_SECS,
            sample_rate: RATE,
            audio_duration: 0.0,
            options: ChromaOptions::default(),
        };
        assert!(matches!(
            align(&melody, &frameless, options),
            Err(AlignmentError::NoAudioFrames)
        ));

        let clockless = ChromaFeatures {
            frames: vec![[0.0; 12]; 10],
            hop_time: 0.0,
            sample_rate: RATE,
            audio_duration: 1.0,
            options: ChromaOptions::default(),
        };
        assert!(matches!(
            align(&melody, &clockless, options),
            Err(AlignmentError::NoFrameClock)
        ));
    }

    #[test]
    fn scaled_diagonal_targets_track_length_ratio() {
        assert_eq!(target_frame(0, 10, 20), 0);
        assert_eq!(target_frame(5, 10, 20), 11, "round(5·19/9) = 10.56");
        assert_eq!(target_frame(9, 10, 20), 19);
        assert_eq!(target_frame(5, 20, 10), 2, "round(5·9/19) = 2.37");
        assert_eq!(target_frame(7, 1, 30), 0, "single audio frame pins at 0");
    }

    #[test]
    fn trivial_warp_is_monotone_identity() {
        let warp = trivial_warp(10, 20);
        assert_eq!(warp.first().copied(), Some((0, 0)));
        assert_eq!(warp.last().copied(), Some((9, 19)));
        for pair in warp.windows(2) {
            assert!(
                pair[1].0 - pair[0].0 <= 1 && pair[1].1 - pair[0].1 <= 1,
                "fallback path {pair:?} must not skip frames"
            );
        }
    }

    #[test]
    fn tiny_band_still_produces_finite_path() {
        // 10× length ratio with band 1: the scaled diagonal still admits a
        // full path, so the DP finishes with zero cost (constant chroma).
        let warp = run_dtw(&vec![[0.0; 12]; 100], &[[0.0; 12]; 10], 1);
        assert!(warp.mean_cost < 0.01, "cost {:.3}", warp.mean_cost);
        assert_eq!(warp.warp.first().copied(), Some((0, 0)));
        assert_eq!(warp.warp.last().copied(), Some((99, 9)));
    }
}
