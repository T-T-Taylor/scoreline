//! Coarse-to-fine DTW over chroma frames with cosine distance, plus
//! onset-level timing refinement.
//!
//! Coarse pass: block-level presence/attack dynamic programming finds an
//! unconstrained global path through the recording (no diagonal band), so
//! medleys whose tempo drifts far from the printed clock stay aligned.
//! Fine pass: full-resolution DTW refines inside a corridor around that
//! coarse warp.
//!
//! Steps: slope-constrained {(1,1), (2,1), (1,2)} plus an audio-advance /
//! score-hold `(1,0)` step for sustains and pauses. The corridor keeps
//! the hold from becoming a free stall; the slope bound keeps local tempo
//! within 2× of the score. Movement-aware alignment (`align_with_movements`)
//! segments recording slices at inter-movement pauses so adjacent songs
//! never share a note boundary.

use scoreline_audio_features::ChromaFeatures;
use scoreline_core::{AlignedNoteEvent, AlignedTimeline, NoteEvent};

use crate::score_chroma::{box_smooth, note_chroma_pattern, synthesized_score_chroma};

/// Alignment knobs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlignmentOptions {
    /// Base half-width of the guided DTW corridor around the coarse warp,
    /// in frames. The guided pass clamps it to at most 128 frames (~1.5 s
    /// at 11.6 ms hops) and widens it only if the endpoint is unreachable.
    pub band_half_width: usize,
    /// ± frames of box smoothing applied to the synthesized score chroma
    /// (tolerates small onset jitter between notation and performance).
    pub score_smoothing_half_frames: usize,
    /// Onset-level timing repair after the warp: shift competition finds
    /// onsets whose aligned time is provably right or provably off, then
    /// re-derives every unproven onset by interpolation between those
    /// proven points. Disable to see the raw warp's note times
    /// (diagnostics and A/B measurement).
    pub refine_locks: bool,
}

impl Default for AlignmentOptions {
    fn default() -> Self {
        Self {
            band_half_width: 500,
            score_smoothing_half_frames: 1,
            refine_locks: true,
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

    /// Computes the robust reliability statistics described on
    /// [`AlignmentQuality`].
    pub fn quality(&self, audio: &ChromaFeatures) -> AlignmentQuality {
        let notes = &self.timeline.notes;
        let confidence = self.overall_confidence();
        let count = notes.len();
        if count == 0 {
            return AlignmentQuality {
                confidence,
                mean_note_confidence: 0.0,
                median_note_confidence: 0.0,
                weak_note_fraction: 1.0,
                onset_alignment_rate: None,
                pitch_top3_rate: None,
                score_span_seconds: 0.0,
                audio_span_seconds: 0.0,
            };
        }

        let mut confidences: Vec<f32> = notes
            .iter()
            .map(|note| note.confidence.clamp(0.0, 1.0))
            .collect();
        let mean_note_confidence = confidences
            .iter()
            .map(|value| f64::from(*value))
            .sum::<f64>()
            / count as f64;
        confidences.sort_by(|a, b| a.total_cmp(b));
        let median_note_confidence = f64::from(confidences[count / 2]);
        let weak_note_fraction = confidences
            .iter()
            .filter(|value| **value < WEAK_NOTE_CONFIDENCE)
            .count() as f64
            / count as f64;

        // Chord members share one printed onset; judge the onset by the
        // earliest mapped note start among them.
        let attacks = &self.timeline.audio_attack_times;
        let onset_alignment_rate = if attacks.is_empty() {
            None
        } else {
            let mut sorted: Vec<&AlignedNoteEvent> = notes.iter().collect();
            sorted.sort_by(|a, b| a.score_start.total_cmp(&b.score_start));
            let mut starts: Vec<f64> = Vec::new();
            let mut current_onset: Option<i64> = None;
            for note in sorted {
                let onset = (note.score_start * 1e4).round() as i64;
                if current_onset != Some(onset) {
                    current_onset = Some(onset);
                    starts.push(note.audio_start);
                } else if let Some(last) = starts.last_mut() {
                    *last = last.min(note.audio_start);
                }
            }
            let hits = starts
                .iter()
                .filter(|&&start| {
                    let index = attacks.partition_point(|&attack| attack < start);
                    let after = attacks
                        .get(index)
                        .is_some_and(|&attack| (attack - start).abs() <= ONSET_HIT_TOLERANCE_S);
                    let before = index
                        .checked_sub(1)
                        .and_then(|previous| attacks.get(previous))
                        .is_some_and(|&attack| (attack - start).abs() <= ONSET_HIT_TOLERANCE_S);
                    after || before
                })
                .count();
            Some(hits as f64 / starts.len().max(1) as f64)
        };

        let pitch_top3_rate = if audio.frames.is_empty() || audio.hop_time <= 0.0 {
            None
        } else {
            let hits = notes
                .iter()
                .filter(|note| {
                    let midpoint = (note.audio_start + note.audio_end) * 0.5;
                    let frame_index = (midpoint / audio.hop_time).max(0.0).floor() as usize;
                    let frame = &audio.frames[frame_index.min(audio.frames.len() - 1)];
                    let pitch_class = usize::from(note.pitch % 12);
                    let value = frame[pitch_class];
                    if !(value > 0.0) {
                        return false;
                    }
                    frame.iter().filter(|&&other| other > value).count() < PITCH_PRESENT_TOP_BINS
                })
                .count();
            Some(hits as f64 / count as f64)
        };

        let score_start = notes
            .iter()
            .map(|note| note.score_start)
            .fold(f64::INFINITY, f64::min);
        let score_end = notes
            .iter()
            .map(|note| note.score_end)
            .fold(f64::NEG_INFINITY, f64::max);
        let audio_start = notes
            .iter()
            .map(|note| note.audio_start)
            .fold(f64::INFINITY, f64::min);
        let audio_end = notes
            .iter()
            .map(|note| note.audio_end)
            .fold(f64::NEG_INFINITY, f64::max);

        AlignmentQuality {
            confidence,
            mean_note_confidence,
            median_note_confidence,
            weak_note_fraction,
            onset_alignment_rate,
            pitch_top3_rate,
            score_span_seconds: (score_end - score_start).max(0.0),
            audio_span_seconds: (audio_end - audio_start).max(0.0),
        }
    }
}

/// Per-note confidence below which a note is weak evidence that its
/// pitch actually sounded at the mapped instant.
const WEAK_NOTE_CONFIDENCE: f32 = 0.3;
/// How far a note start may sit from a detected recording attack and
/// still count as landing on the strike. Covers refinement jitter and
/// the attack detector's frame quantization.
const ONSET_HIT_TOLERANCE_S: f64 = 0.06;
/// Number of strongest recording chroma bins that count as "present".
const PITCH_PRESENT_TOP_BINS: usize = 3;

/// A robust second opinion on an alignment. Raw DTW path cost alone
/// over-rates wrong-piece or excerpt-only alignments on tonal music:
/// two recordings in the same key share most pitch classes, so a path
/// can look cheap while placing notes at the wrong instants. These
/// statistics ask what a listener hears instead:
///
/// * Does each individual note sound where it was placed?
///   ([`Self::median_note_confidence`], [`Self::weak_note_fraction`])
/// * Do the printed onsets land on the recording's own strikes?
///   ([`Self::onset_alignment_rate`])
/// * Is the note's pitch class prominent in the recording when it is
///   supposed to sound? ([`Self::pitch_top3_rate`])
///
/// Matched piano recordings measured ~0.78 median note confidence, ~0.98
/// onset alignment and ~0.86 top-3 pitch agreement; wrong-piece and
/// excerpt-compressed alignments measured ~0.30–0.56, ~0.48–0.53 and
/// ~0.57–0.66 respectively even when the raw DTW confidence passed.
#[derive(Debug, Clone, PartialEq)]
pub struct AlignmentQuality {
    /// Raw DTW path confidence (`1 - mean_path_cost`).
    pub confidence: f64,
    /// Mean of the per-note presence confidences.
    pub mean_note_confidence: f64,
    /// Median per-note presence confidence — robust to a few quiet
    /// notes a performance legitimately omits.
    pub median_note_confidence: f64,
    /// Share of notes whose per-note confidence is below 0.3.
    pub weak_note_fraction: f64,
    /// Share of distinct score onsets whose aligned start sits within
    /// 60 ms of a detected recording attack. `None` when the timeline
    /// carries no attack list.
    pub onset_alignment_rate: Option<f64>,
    /// Share of notes whose pitch class is among the recording's three
    /// strongest chroma bins at the note's aligned midpoint. `None`
    /// when the features carry no frames.
    pub pitch_top3_rate: Option<f64>,
    /// Score seconds spanned by the aligned notes.
    pub score_span_seconds: f64,
    /// Audio seconds spanned by the aligned notes.
    pub audio_span_seconds: f64,
}

impl AlignmentQuality {
    /// Plain-language reasons this alignment cannot be trusted to drive
    /// sheet highlights or falling notes. Empty means it passes the
    /// reliability guard.
    pub fn failures(&self) -> Vec<String> {
        let mut failures = Vec::new();
        if self.confidence < crate::MIN_RELIABLE_CONFIDENCE {
            failures.push(format!(
                "overall confidence {:.2} is below {:.2}",
                self.confidence,
                crate::MIN_RELIABLE_CONFIDENCE
            ));
        }
        if self.median_note_confidence < crate::MIN_RELIABLE_MEDIAN_NOTE_CONFIDENCE {
            failures.push(format!(
                "median note confidence {:.2} is below {:.2}",
                self.median_note_confidence,
                crate::MIN_RELIABLE_MEDIAN_NOTE_CONFIDENCE
            ));
        }
        if let Some(rate) = self.onset_alignment_rate {
            if rate < crate::MIN_RELIABLE_ONSET_ALIGNMENT {
                failures.push(format!(
                    "only {:.0}% of printed onsets land on a recorded attack (need {:.0}%)",
                    rate * 100.0,
                    crate::MIN_RELIABLE_ONSET_ALIGNMENT * 100.0
                ));
            }
        }
        if let Some(rate) = self.pitch_top3_rate {
            if rate < crate::MIN_RELIABLE_PITCH_TOP3 {
                failures.push(format!(
                    "only {:.0}% of notes have their pitch class prominent in the recording (need {:.0}%)",
                    rate * 100.0,
                    crate::MIN_RELIABLE_PITCH_TOP3 * 100.0
                ));
            }
        }
        if self.score_span_seconds > 0.0 && self.audio_span_seconds > 0.0 {
            let ratio = self.audio_span_seconds / self.score_span_seconds;
            if !(crate::MIN_RELIABLE_TEMPO_RATIO..=crate::MAX_RELIABLE_TEMPO_RATIO)
                .contains(&ratio)
            {
                failures.push(format!(
                    "tempo ratio {ratio:.1}x is outside the plausible {:.2}–{:.1}x range \
                     (audio {:.1}s vs score {:.1}s)",
                    crate::MIN_RELIABLE_TEMPO_RATIO,
                    crate::MAX_RELIABLE_TEMPO_RATIO,
                    self.audio_span_seconds,
                    self.score_span_seconds
                ));
            }
        }
        failures
    }

    /// One-line metric summary for logs and error messages.
    pub fn summary(&self) -> String {
        let mut summary = format!(
            "confidence {:.2}, median note confidence {:.2}, {:.0}% of notes weak",
            self.confidence,
            self.median_note_confidence,
            self.weak_note_fraction * 100.0
        );
        if let Some(rate) = self.onset_alignment_rate {
            summary.push_str(&format!(
                ", {:.0}% of printed onsets on recorded attacks",
                rate * 100.0
            ));
        }
        if let Some(rate) = self.pitch_top3_rate {
            summary.push_str(&format!(", {:.0}% pitch agreement", rate * 100.0));
        }
        summary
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
///
/// After the warp, onset-level timing repair
/// ([`AlignmentOptions::refine_locks`]) re-times notes between
/// provable points: shift competition locks onsets that are locally
/// optimal and confident, promotes onsets a clear shift beats, and
/// interpolates everything between — so a sparse or repeated stretch
/// that let the warp slide cannot leave notes lighting early or late.
/// Duplicate score notes (one printed note transcribed twice) are
/// merged first: they would double a pitch's weight in the synthesized
/// reference.
pub fn align(
    notes: &[NoteEvent],
    audio: &ChromaFeatures,
    options: AlignmentOptions,
) -> Result<AlignmentResult, AlignmentError> {
    align_with_movements(notes, audio, options, &[])
}

/// [`align`] with known song/movement start times (score seconds).
///
/// A printed medley or songbook recording usually pauses between
/// movements while the score timeline runs straight through. Without
/// those pauses as structural anchors, a global warp can let the next
/// movement's opening steal the previous movement's final-chord attack
/// and then stretch the pause inside the next phrase: its first notes
/// light while the previous song is still sounding. When both the score
/// movements and the recording's inter-movement pauses are available,
/// each movement group is aligned into its own audio slice instead of
/// across a pause. The caller supplies movement starts from the score
/// metadata; an empty slice keeps the single-movement global alignment.
pub fn align_with_movements(
    notes: &[NoteEvent],
    audio: &ChromaFeatures,
    options: AlignmentOptions,
    movement_starts: &[f64],
) -> Result<AlignmentResult, AlignmentError> {
    align_with_movements_impl(notes, audio, options, movement_starts, false)
}

fn align_with_movements_impl(
    notes: &[NoteEvent],
    audio: &ChromaFeatures,
    options: AlignmentOptions,
    movement_starts: &[f64],
    recovery_mode: bool,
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

    // Duplicate identity — same pitch, track, and score start — is one
    // printed note transcribed twice (the transcriber does this under
    // ties and dense chords). The duplicate doubles the note's weight
    // in the synthesized chroma, corrupting both the DTW reference and
    // any per-onset verification built on it, and highlights the same
    // spot either way. Keep one; the longest end wins.
    let mut deduped: Vec<NoteEvent> = Vec::with_capacity(notes.len());
    let mut slot_of: std::collections::HashMap<(u64, u8, u16), usize> =
        std::collections::HashMap::new();
    for note in notes {
        let key = (note.start_time.to_bits(), note.pitch, note.track);
        match slot_of.get(&key) {
            Some(&slot) => deduped[slot].end_time = deduped[slot].end_time.max(note.end_time),
            None => {
                slot_of.insert(key, deduped.len());
                deduped.push(note.clone());
            }
        }
    }
    let notes: &[NoteEvent] = &deduped;

    let hop = audio.hop_time;
    // Score frame grid at the audio frame rate; the warp path maps between
    // the two time axes and thus carries any tempo differences.
    let score_duration = notes.iter().map(|n| n.end_time).fold(0.0_f64, f64::max);
    let score_frames = ((score_duration / hop).ceil() as usize).max(1);

    let mut score = synthesized_score_chroma(notes, hop, score_frames);
    box_smooth(&mut score, options.score_smoothing_half_frames);
    let mut score_onsets = vec![false; score_frames];
    for note in notes {
        let f = frame_of(note.start_time, hop, score_frames);
        score_onsets[f] = true;
    }

    // Find where the score's performance actually lives in the
    // recording. A spoken introduction, a title card, or a spoken
    // outro is not music: aligning the score across it maps every note
    // onto non-musical material. An open-begin/open-end coarse path
    // picks the audio region that best matches the whole score.
    let (region_start_frame, region_end_frame, trailing_non_music) =
        detect_music_region(audio, hop);
    let region_len = region_end_frame.saturating_sub(region_start_frame);
    let offset_frames = region_start_frame;
    let offset_time = offset_frames as f64 * hop;

    // The recording can keep sounding after the last played note: a
    // piano's final chord rings, a room hums, an applause tail starts.
    // Pinning the warp's end to the file's end forces the final notes
    // to stretch across that non-performance tail (the medley's last
    // three measures landed 6.5 s late). End the alignment at the last
    // played attack plus the final note's printed duration instead, and
    // let the final note's light own the decay afterwards.
    let last_note_start = notes.iter().map(|n| n.start_time).fold(0.0_f64, f64::max);
    let slice_frames = &audio.frames[region_start_frame..region_end_frame];
    let slice_energies = if audio.energies.len() == audio.frames.len() {
        &audio.energies[region_start_frame..region_end_frame]
    } else {
        &[][..]
    };
    let slice_onset_strength = if audio.onset_strength.len() == audio.frames.len() {
        &audio.onset_strength[region_start_frame..region_end_frame]
    } else {
        &[][..]
    };
    let audio_end_frame = alignment_end_frame(
        slice_frames,
        slice_energies,
        hop,
        score_duration - last_note_start,
    );
    let frames = &slice_frames[..audio_end_frame];
    let trimmed_audio_end = audio_end_frame as f64 * hop;

    // Global coarse-to-fine alignment. The old single full-resolution
    // DTW carried a band around the identity diagonal; that cannot follow
    // a medley whose performance drifts tens of seconds from the printed
    // clock (tempo changes between songs) and it is not allowed to hold
    // one side through a long pause. The coarse pass weighs a score block
    // against every audio block (no diagonal band), using presence of the
    // score's pitches in the audio and the recording's own attacks; the
    // full-resolution pass then refines inside a narrow corridor around
    // that coarse warp, with holds allowed for sustains and pauses.
    //
    // When the score has movement starts and the recording has pauses
    // between movements, the two segmentations anchor each group of
    // movements to its own audio slice. That structurally forbids the
    // next movement's first notes from mapping onto the previous
    // movement's final-chord attack/decay and pause.
    let trimmed_energies = if slice_energies.len() == slice_frames.len() {
        &slice_energies[..audio_end_frame]
    } else {
        &[][..]
    };
    let trimmed_onset_strength = if slice_onset_strength.len() == slice_frames.len() {
        &slice_onset_strength[..audio_end_frame]
    } else {
        &[][..]
    };
    let attack_times_rel =
        audio_attacks_with_onsets(frames, trimmed_energies, trimmed_onset_strength, hop);
    let attack_frames: Vec<usize> = attack_times_rel
        .iter()
        .map(|time| ((time / hop).round().max(0.0) as usize).min(frames.len().saturating_sub(1)))
        .collect();
    let attack_flags = attack_flags_for(frames.len(), &attack_frames);
    // The guided pass's onset-mismatch price reads the same onset list
    // as the stage-2 assignment — every real strike (including soft
    // notes over a ringing chord) counts, and decay ripples do not.
    let detail_attacks = attack_frames.clone();
    let detail_attack_flags = attack_flags_for(frames.len(), &detail_attacks);
    let peak_block = peak_block_energy(trimmed_energies);
    let guided_band = options.band_half_width.clamp(32, GUIDED_BAND_FRAMES);

    let fit = try_segmented_warp(
        frames,
        trimmed_energies,
        &attack_frames,
        &attack_flags,
        &detail_attack_flags,
        &score,
        &score_onsets,
        hop,
        notes,
        movement_starts,
        peak_block,
        guided_band,
        recovery_mode,
    )
    .unwrap_or_else(|| {
        let warp = align_frames_to_score(
            frames,
            trimmed_energies,
            &attack_flags,
            &detail_attack_flags,
            &score,
            &score_onsets,
            peak_block,
            guided_band,
            recovery_mode,
        )
        .unwrap_or_else(|| run_dtw(frames, &score, options.band_half_width));
        WarpFit {
            warp: warp.warp,
            mean_cost: warp.mean_cost,
            segments: None,
        }
    });

    let note_map = build_note_map(&fit.warp, score_frames, hop);

    let mut aligned_notes = Vec::with_capacity(notes.len());
    for note in notes {
        let score_start = frame_of(note.start_time, hop, score_frames);
        let score_end = frame_of(note.end_time, hop, score_frames).max(score_start);
        let midpoint_frame = (score_start + score_end) / 2;
        let (audio_start, audio_end, midpoint_audio_frame) = if let Some(segments) = &fit.segments {
            let seg_index = segments
                .partition_point(|segment| segment.score_end <= score_start)
                .min(segments.len() - 1);
            let segment = &segments[seg_index];
            let local_len = segment.score_end - segment.score_start;
            let local_start = score_start
                .saturating_sub(segment.score_start)
                .min(local_len - 1);
            let audio_start = segment.map.audio_time_at(local_start);
            let audio_end = if score_end >= segment.score_end {
                segment.end_audio_time
            } else {
                let local_end = score_end
                    .saturating_sub(segment.score_start)
                    .min(local_len - 1);
                segment.map.audio_time_at(local_end)
            }
            .max(audio_start);
            let local_mid = midpoint_frame
                .saturating_sub(segment.score_start)
                .min(local_len - 1);
            (audio_start, audio_end, segment.map.audio_frames[local_mid])
        } else {
            let audio_start = note_map.audio_time_at(score_start);
            let audio_end = note_map.audio_time_at(score_end).max(audio_start);
            let frame = note_map.audio_frames[midpoint_frame];
            (audio_start, audio_end, frame)
        };

        // Confidence: does the audio actually sound like THIS note
        // around its mapped midpoint? The note's own chroma pattern vs
        // the audio mix answers "was this pitch played here" directly,
        // and stays robust when the performance's voicing differs from
        // the printed arrangement — a full-mix comparison would punish
        // those differences as if the note itself were missing. The
        // ±3-frame neighborhood (~±32 ms) tolerates warp jitter below
        // note granularity.
        let audio_frame = midpoint_audio_frame
            .round()
            .clamp(0.0, frames.len() as f64 - 1.0) as usize;
        let pattern = note_chroma_pattern(note.pitch);
        let neighborhood = 3_usize;
        let confidence = (0..=2 * neighborhood)
            .map(|offset| {
                let frame = (audio_frame + offset)
                    .saturating_sub(neighborhood)
                    .min(frames.len() - 1);
                1.0 - cosine_cost(&frames[frame], &pattern)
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

    // Onset-level timing repair: the warp is globally optimal in DTW's
    // cost, but its errors are local — sparse or repeated stretches
    // slide freely, and pinned endpoints smear an offset into the
    // opening. Shift competition finds onsets whose time is provably
    // right or provably off and interpolates the rest between them,
    // iterating until the field is stable.
    let warp_path: Vec<(usize, usize)> = fit
        .warp
        .iter()
        .map(|(audio_frame, score_frame)| (*score_frame, *audio_frame))
        .collect();

    // The score→audio map the note windows were just built with, on
    // the extractor's own hop clock. Exported so consumers (the sheet
    // scroll) index the same mapping instead of re-deriving a clock
    // from the path and audio_duration — a derived hop disagrees with
    // this one and desyncs the playhead from the lights. The refine
    // corrections ride it too, so the playhead shares the repaired
    // clock — one clock for lights and playhead.
    let mut score_to_audio: Vec<f64> = if let Some(segments) = &fit.segments {
        let mut map = vec![0.0_f64; score_frames];
        for segment in segments {
            let length = segment.score_end - segment.score_start;
            for local in 0..length {
                map[segment.score_start + local] = segment.map.audio_frames[local] * hop;
            }
        }
        map
    } else {
        note_map
            .audio_frames
            .iter()
            .map(|audio_frame| audio_frame * hop)
            .collect()
    };

    let refine_segments: Vec<f64> = if let Some(segments) = &fit.segments {
        let mut bounds: Vec<f64> = segments
            .iter()
            .map(|segment| segment.score_start as f64 * hop)
            .collect();
        if let Some(last) = segments.last() {
            bounds.push(last.score_end as f64 * hop);
        }
        bounds
    } else {
        Vec::new()
    };
    if options.refine_locks {
        refine_note_timing(
            &mut aligned_notes,
            &mut score_to_audio,
            frames,
            trimmed_energies,
            trimmed_onset_strength,
            hop,
            options.score_smoothing_half_frames,
            &refine_segments,
            movement_starts,
            false,
        );
    }

    // Held chords whose score extent the warp teleported over (see
    // `heal_collapsed_windows`) — honest durations, starts untouched.
    let segment_bounds: Vec<usize> = fit
        .segments
        .as_ref()
        .map(|segments| {
            let mut bounds: Vec<usize> =
                segments.iter().map(|segment| segment.score_start).collect();
            if let Some(last) = segments.last() {
                bounds.push(last.score_end);
            }
            bounds
        })
        .unwrap_or_default();
    heal_collapsed_windows(
        &mut aligned_notes,
        &score_to_audio,
        hop,
        trimmed_audio_end,
        &segment_bounds,
    );

    // The trimmed tail is the final chord's own decay. Keep that chord
    // lit for the whole tail (the printed fermata owns it), even though
    // it is no longer aligned note content. The scroll already holds
    // the paper on the last column from the same onset. When a real
    // non-music outro was trimmed, the final light stops at the music's
    // end instead of hanging over the spoken outro.
    let extend_last = trailing_non_music || audio_end_frame < region_len;
    if extend_last {
        let target_rel = if trailing_non_music {
            region_len as f64 * hop
        } else {
            audio.audio_duration - offset_time
        };
        let last_start = aligned_notes
            .iter()
            .map(|note| note.score_start)
            .fold(0.0_f64, f64::max);
        for note in &mut aligned_notes {
            if (note.score_start - last_start).abs() <= 1e-9 {
                note.audio_end = note.audio_end.max(target_rel);
            }
        }
    }

    // Rebase the slice's relative clock onto the recording's absolute
    // clock. Every surface that consumes the timeline (preview, sheet,
    // export) speaks absolute audio seconds.
    for note in &mut aligned_notes {
        note.audio_start += offset_time;
        note.audio_end += offset_time;
    }
    if !score_to_audio.is_empty() {
        for value in &mut score_to_audio {
            *value += offset_time;
        }
    }
    let warp_path: Vec<(usize, usize)> = warp_path
        .into_iter()
        .map(|(score_frame, audio_frame)| (score_frame, audio_frame + offset_frames))
        .collect();

    // The recording's own onset list, rebased; attacks that belong to a
    // trimmed outro are dropped so QA does not chase speech strikes.
    let mut attack_times: Vec<f64> = attack_times_rel
        .into_iter()
        .map(|time| time + offset_time)
        .collect();
    let music_start = aligned_notes
        .iter()
        .map(|note| note.audio_start)
        .fold(offset_time, f64::min)
        .clamp(0.0, audio.audio_duration);
    let music_end = if trailing_non_music {
        (region_end_frame as f64 * hop).min(audio.audio_duration)
    } else {
        audio.audio_duration
    };
    if trailing_non_music {
        // The performance ends with the music; no light may outlive it
        // into the spoken outro (one frame of alignment slack otherwise
        // lingers past the boundary).
        for note in &mut aligned_notes {
            note.audio_end = note.audio_end.min(music_end).max(note.audio_start);
        }
        attack_times.retain(|time| *time < music_end - hop * 0.5);
    }

    Ok(AlignmentResult {
        timeline: AlignedTimeline::new(
            aligned_notes,
            audio.audio_duration,
            audio.sample_rate,
            warp_path,
        )
        .with_score_map(score_to_audio, hop)
        .with_audio_attacks(attack_times)
        .with_music_span(music_start, music_end),
        mean_path_cost: fit.mean_cost,
    })
}

/// A contiguous run of notes (indices into the caller's sorted note
/// list) that a recording performs when it covers only an excerpt of
/// the printed score.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreExcerpt {
    /// Inclusive first note index in the caller's note slice. Includes
    /// one coarse block of padding at each edge when such padding
    /// contains notes.
    pub first_note: usize,
    /// Exclusive end note index.
    pub end_note: usize,
    /// First included note's score-time start.
    pub score_start: f64,
    /// Latest score-time end among the included notes.
    pub score_end: f64,
    /// Start of the unpadded coarse path window (score seconds); notes
    /// starting before it are padding candidates the full-resolution
    /// pass decides whether to keep.
    pub core_start_time: f64,
    /// End of the unpadded coarse path window (score seconds); notes
    /// starting at or after it are padding candidates.
    pub core_end_time: f64,
}

/// Locates which contiguous stretch of the score a partial recording
/// performs. This is a coarse, global, open-begin/open-end search over
/// the same block-level chroma/attack costs as the full alignment: the
/// score may start and end anywhere, while the recording's music span
/// is consumed end to end. It only nominates a candidate span — callers
/// must still align that slice at full resolution and run the normal
/// reliability guard, because same-key wrong music can nominate a span
/// that does not actually explain the recording.
///
/// `notes` must be in ascending start-time order (transcription's
/// order), and `options` should match the full alignment's smoothing.
pub fn find_score_excerpt(
    notes: &[NoteEvent],
    audio: &ChromaFeatures,
    options: AlignmentOptions,
) -> Option<ScoreExcerpt> {
    let hop = audio.hop_time;
    if notes.len() < 4
        || audio.frames.is_empty()
        || hop <= 0.0
        || audio.energies.len() != audio.frames.len()
        || notes
            .windows(2)
            .any(|pair| pair[1].start_time < pair[0].start_time)
    {
        return None;
    }
    let score_duration = notes
        .iter()
        .map(|note| note.end_time)
        .fold(0.0_f64, f64::max);
    if score_duration <= 0.0 {
        return None;
    }
    let score_frames = ((score_duration / hop).ceil() as usize).max(1);
    let mut score = synthesized_score_chroma(notes, hop, score_frames);
    box_smooth(&mut score, options.score_smoothing_half_frames);
    let mut score_onsets = vec![false; score_frames];
    for note in notes {
        let frame = frame_of(note.start_time, hop, score_frames);
        score_onsets[frame] = true;
    }

    // The recording's music span: the same trimming the full alignment
    // uses so spoken intros/outros cannot consume the excerpt search.
    let (region_start_frame, region_end_frame, _) = detect_music_region(audio, hop);
    let region_len = region_end_frame.saturating_sub(region_start_frame);
    if region_len < 8 {
        return None;
    }
    let slice_frames = &audio.frames[region_start_frame..region_end_frame];
    let slice_energies = &audio.energies[region_start_frame..region_end_frame];
    let slice_onset_strength = if audio.onset_strength.len() == audio.frames.len() {
        &audio.onset_strength[region_start_frame..region_end_frame]
    } else {
        &[][..]
    };
    let final_span = notes
        .iter()
        .map(|note| (note.end_time - note.start_time).max(0.0))
        .fold(0.0_f64, f64::max)
        .min(4.0);
    let audio_end_frame = alignment_end_frame(slice_frames, slice_energies, hop, final_span);
    let frames = &slice_frames[..audio_end_frame];
    let energies = &slice_energies[..audio_end_frame];
    let onset_strength = if slice_onset_strength.len() == slice_frames.len() {
        &slice_onset_strength[..audio_end_frame]
    } else {
        &[][..]
    };
    if frames.is_empty() || energies.len() != frames.len() {
        return None;
    }
    let attack_times = audio_attacks_with_onsets(frames, energies, onset_strength, hop);
    let attack_frames: Vec<usize> = attack_times
        .iter()
        .map(|time| ((time / hop).round().max(0.0) as usize).min(frames.len().saturating_sub(1)))
        .collect();
    let attack_flags = attack_flags_for(frames.len(), &attack_frames);
    let peak_block = peak_block_energy(energies);

    // Block-level features, at the same resolution and weighting as the
    // full coarse path.
    let n = frames.len();
    let m = score.len();
    let na = n.div_ceil(COARSE_BLOCK);
    let ns = m.div_ceil(COARSE_BLOCK);
    if na == 0 || ns == 0 {
        return None;
    }
    let mut ca = vec![[0.0_f32; 12]; na];
    let mut ca_energy = vec![0.0_f32; na];
    let mut ca_attack = vec![false; na];
    for b in 0..na {
        let lo = b * COARSE_BLOCK;
        let hi = (lo + COARSE_BLOCK).min(n);
        let mut sum = [0.0_f32; 12];
        let mut weight = 0.0_f32;
        let mut energy_sum = 0.0_f32;
        let mut attacked = false;
        for i in lo..hi {
            let w = energies[i].max(1e-3);
            for k in 0..12 {
                sum[k] += frames[i][k] * w;
            }
            weight += w;
            energy_sum += energies[i];
            if attack_flags[i] {
                attacked = true;
            }
        }
        if weight > 0.0 {
            for value in &mut sum {
                *value /= weight;
            }
        }
        ca[b] = unit(&sum);
        ca_energy[b] = energy_sum / (hi - lo) as f32;
        ca_attack[b] = attacked;
    }
    let mut cs = vec![[0.0_f32; 12]; ns];
    let mut cs_onset = vec![false; ns];
    let mut cs_nonzero = vec![false; ns];
    for b in 0..ns {
        let lo = b * COARSE_BLOCK;
        let hi = (lo + COARSE_BLOCK).min(m);
        let mut sum = [0.0_f32; 12];
        for j in lo..hi {
            for k in 0..12 {
                sum[k] += score[j][k];
            }
            if score_onsets[j] {
                cs_onset[b] = true;
            }
        }
        let u = unit(&sum);
        if u.iter().any(|value| *value != 0.0) {
            cs_nonzero[b] = true;
        }
        cs[b] = u;
    }
    let silent_floor = peak_block * COARSE_SILENT_FRACTION;
    let silent: Vec<bool> = ca_energy.iter().map(|e| *e < silent_floor).collect();
    let advance_cost = |i: usize, j: usize| -> f32 {
        if silent[i] {
            return if cs_nonzero[j] { 1.0 } else { 0.0 };
        }
        if !cs_nonzero[j] {
            return 0.5;
        }
        let sum_s: f32 = cs[j].iter().map(|x| x.abs()).sum();
        if sum_s <= 0.0 {
            return 0.5;
        }
        let mut coverage = 0.0_f32;
        for k in 0..12 {
            let w = cs[j][k].abs() / sum_s;
            coverage += w * (ca[i][k] / COARSE_PRESENCE_SATURATION).min(1.0);
        }
        let mut cost = 1.0 - coverage;
        if cs_onset[j] && !ca_attack[i] {
            cost += COARSE_ONSET_PENALTY;
        }
        cost
    };
    let hold_cost = |i: usize, j: usize| -> f32 {
        if silent[i] {
            if cs_onset[j] {
                1.0
            } else {
                0.0
            }
        } else if !cs_nonzero[j] {
            // The full alignment's rest-hold cost is deliberately cheap
            // for real rests, but a free-start search could park on a
            // silent score block for the entire recording. Price it
            // like a non-match instead.
            1.0
        } else {
            let sum_s: f32 = cs[j].iter().map(|x| x.abs()).sum();
            let mut cost = if sum_s <= 0.0 {
                0.05
            } else {
                let mut coverage = 0.0_f32;
                for k in 0..12 {
                    let w = cs[j][k].abs() / sum_s;
                    coverage += w * (ca[i][k] / COARSE_PRESENCE_SATURATION).min(1.0);
                }
                1.0 - coverage
            };
            if cs_onset[j] && !ca_attack[i] {
                cost += COARSE_ONSET_PENALTY;
            }
            cost + COARSE_HOLD_PENALTY
        }
    };

    const DIAG: u8 = 1;
    const AUDIO2: u8 = 2;
    const SCORE2: u8 = 3;
    const HOLD: u8 = 4;
    const START: u8 = 5;
    let mut from = vec![255_u8; na * ns];
    let mut row_m2 = vec![f32::INFINITY; ns];
    let mut row_m1 = vec![f32::INFINITY; ns];
    let mut row_cur = vec![f32::INFINITY; ns];
    for i in 0..na {
        row_cur.fill(f32::INFINITY);
        for j in 0..ns {
            let cost = advance_cost(i, j);
            let idx = i * ns + j;
            if i == 0 {
                if cs_nonzero[j] {
                    row_cur[j] = cost;
                    from[idx] = START;
                }
                continue;
            }
            let mut best = f32::INFINITY;
            let mut dir = 255_u8;
            let v = row_m1[j];
            if v.is_finite() {
                let cand = v + hold_cost(i, j);
                if cand < best {
                    best = cand;
                    dir = HOLD;
                }
            }
            if j >= 1 {
                let v = row_m1[j - 1];
                if v.is_finite() {
                    let cand = v + cost;
                    if cand < best {
                        best = cand;
                        dir = DIAG;
                    }
                }
            }
            if j >= 2 {
                let v = row_m1[j - 2];
                if v.is_finite() {
                    let cand = v + advance_cost(i, j - 1) + cost;
                    if cand < best {
                        best = cand;
                        dir = SCORE2;
                    }
                }
            }
            if i >= 2 && j >= 1 {
                let v = row_m2[j - 1];
                if v.is_finite() {
                    let cand = v + advance_cost(i - 1, j) + cost;
                    if cand < best {
                        best = cand;
                        dir = AUDIO2;
                    }
                }
            }
            if best.is_finite() {
                row_cur[j] = best;
                from[idx] = dir;
            }
        }
        std::mem::swap(&mut row_m2, &mut row_m1);
        std::mem::swap(&mut row_m1, &mut row_cur);
    }

    let mut end_j = None;
    let mut best_end = f32::INFINITY;
    for j in 0..ns {
        if cs_nonzero[j] && row_m1[j] < best_end {
            best_end = row_m1[j];
            end_j = Some(j);
        }
    }
    let mut j = end_j?;
    let mut i = na - 1;
    let mut path: Vec<(usize, usize)> = Vec::new();
    loop {
        path.push((i, j));
        let dir = from[i * ns + j];
        match dir {
            START => break,
            HOLD => {
                if i == 0 {
                    return None;
                }
                i -= 1;
            }
            DIAG => {
                if i == 0 || j == 0 {
                    return None;
                }
                i -= 1;
                j -= 1;
            }
            AUDIO2 => {
                if i < 2 || j == 0 {
                    return None;
                }
                i -= 2;
                j -= 1;
            }
            SCORE2 => {
                if i == 0 || j < 2 {
                    return None;
                }
                i -= 1;
                j -= 2;
            }
            _ => return None,
        }
        if path.len() > na + ns + na {
            return None;
        }
    }
    path.reverse();
    let start_j = path.first()?.1;
    let end_j = path.last()?.1;
    if end_j < start_j {
        return None;
    }
    let block_seconds = COARSE_BLOCK as f64 * hop;
    let core_start_time = start_j as f64 * block_seconds;
    let core_end_time = (end_j + 1) as f64 * block_seconds;
    // One block of margin on each side: a note starting mid-block can
    // lose its coarse match to the following block (the next block has
    // the same sustained pitch without the preceding note's tail), so
    // the candidate span is deliberately over-inclusive and the
    // full-resolution pass trims unsupported boundary notes.
    let low = start_j.saturating_sub(1) as f64 * block_seconds - 1e-6;
    let high = (end_j + 2) as f64 * block_seconds;
    let first = notes
        .iter()
        .position(|note| note.start_time >= low && note.start_time < high)?;
    let end = notes
        .iter()
        .rposition(|note| note.start_time >= low && note.start_time < high)?
        + 1;
    if end.saturating_sub(first) < 4 {
        return None;
    }
    let mut distinct_onsets = 0_usize;
    let mut last_onset: Option<i64> = None;
    for note in &notes[first..end] {
        let onset = (note.start_time * 1e4).round() as i64;
        if last_onset != Some(onset) {
            last_onset = Some(onset);
            distinct_onsets += 1;
        }
    }
    if distinct_onsets < 3 {
        return None;
    }
    let score_start = notes[first].start_time;
    let score_end = notes[first..end]
        .iter()
        .map(|note| note.end_time)
        .fold(score_start, f64::max);
    Some(ScoreExcerpt {
        first_note: first,
        end_note: end,
        score_start,
        score_end,
        core_start_time,
        core_end_time,
    })
}

/// A contiguous audio window (frame indices into the caller's
/// [`ChromaFeatures`]) that performs the whole score when the recording
/// also contains unrelated material before or after it (another song in
/// a medley or sneak-peek video, a spoken walkthrough, a promo reel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingWindow {
    /// Inclusive first audio frame of the padded candidate window.
    pub start_frame: usize,
    /// Exclusive end audio frame.
    pub end_frame: usize,
}

/// Locates a contiguous run of the recording that performs the whole
/// score. [`find_score_excerpt`] holds the recording fixed and lets the
/// score's span float; this is the mirror case: the recording may open
/// with another song, a spoken section or a promo reel, so the score is
/// held whole while the audio window floats. The coarse pass uses the
/// same block-level costs as the full alignment and returns a one-block
/// padded candidate; callers must align it at full resolution and run
/// the normal reliability guard.
pub fn find_recording_window(
    notes: &[NoteEvent],
    audio: &ChromaFeatures,
    options: AlignmentOptions,
) -> Option<RecordingWindow> {
    let hop = audio.hop_time;
    if notes.len() < 4
        || audio.frames.is_empty()
        || hop <= 0.0
        || audio.energies.len() != audio.frames.len()
        || notes
            .windows(2)
            .any(|pair| pair[1].start_time < pair[0].start_time)
    {
        return None;
    }
    let score_duration = notes
        .iter()
        .map(|note| note.end_time)
        .fold(0.0_f64, f64::max);
    if score_duration <= 0.0 {
        return None;
    }
    let score_frames = ((score_duration / hop).ceil() as usize).max(1);
    let mut score = synthesized_score_chroma(notes, hop, score_frames);
    box_smooth(&mut score, options.score_smoothing_half_frames);
    let mut score_onsets = vec![false; score_frames];
    for note in notes {
        let frame = frame_of(note.start_time, hop, score_frames);
        score_onsets[frame] = true;
    }

    // Search the whole recording, not just the detected music region: a
    // medley's neighbouring songs stay music-like, so region trimming
    // would hand this pass the same long span that defeated the global
    // alignment. Block costs favour the matching window and let the rest
    // price itself out.
    let frames = &audio.frames;
    let energies = &audio.energies;
    let onset_strength = if audio.onset_strength.len() == frames.len() {
        &audio.onset_strength[..]
    } else {
        &[][..]
    };
    let attack_times = audio_attacks_with_onsets(frames, energies, onset_strength, hop);
    let attack_frames: Vec<usize> = attack_times
        .iter()
        .map(|time| ((time / hop).round().max(0.0) as usize).min(frames.len().saturating_sub(1)))
        .collect();
    let attack_flags = attack_flags_for(frames.len(), &attack_frames);
    let peak_block = peak_block_energy(energies);

    let n = frames.len();
    let m = score.len();
    let na = n.div_ceil(COARSE_BLOCK);
    let ns = m.div_ceil(COARSE_BLOCK);
    if na == 0 || ns == 0 {
        return None;
    }
    let mut ca = vec![[0.0_f32; 12]; na];
    let mut ca_energy = vec![0.0_f32; na];
    let mut ca_attack = vec![false; na];
    for b in 0..na {
        let lo = b * COARSE_BLOCK;
        let hi = (lo + COARSE_BLOCK).min(n);
        let mut sum = [0.0_f32; 12];
        let mut weight = 0.0_f32;
        let mut energy_sum = 0.0_f32;
        let mut attacked = false;
        for i in lo..hi {
            let w = energies[i].max(1e-3);
            for k in 0..12 {
                sum[k] += frames[i][k] * w;
            }
            weight += w;
            energy_sum += energies[i];
            if attack_flags[i] {
                attacked = true;
            }
        }
        if weight > 0.0 {
            for value in &mut sum {
                *value /= weight;
            }
        }
        ca[b] = unit(&sum);
        ca_energy[b] = energy_sum / (hi - lo) as f32;
        ca_attack[b] = attacked;
    }
    let mut cs = vec![[0.0_f32; 12]; ns];
    let mut cs_onset = vec![false; ns];
    let mut cs_nonzero = vec![false; ns];
    for b in 0..ns {
        let lo = b * COARSE_BLOCK;
        let hi = (lo + COARSE_BLOCK).min(m);
        let mut sum = [0.0_f32; 12];
        for j in lo..hi {
            for k in 0..12 {
                sum[k] += score[j][k];
            }
            if score_onsets[j] {
                cs_onset[b] = true;
            }
        }
        let u = unit(&sum);
        if u.iter().any(|value| *value != 0.0) {
            cs_nonzero[b] = true;
        }
        cs[b] = u;
    }
    let silent_floor = peak_block * COARSE_SILENT_FRACTION;
    let silent: Vec<bool> = ca_energy.iter().map(|e| *e < silent_floor).collect();
    let advance_cost = |i: usize, j: usize| -> f32 {
        if silent[i] {
            return if cs_nonzero[j] { 1.0 } else { 0.0 };
        }
        if !cs_nonzero[j] {
            return 0.5;
        }
        let sum_s: f32 = cs[j].iter().map(|x| x.abs()).sum();
        if sum_s <= 0.0 {
            return 0.5;
        }
        let mut coverage = 0.0_f32;
        for k in 0..12 {
            let w = cs[j][k].abs() / sum_s;
            coverage += w * (ca[i][k] / COARSE_PRESENCE_SATURATION).min(1.0);
        }
        let mut cost = 1.0 - coverage;
        if cs_onset[j] && !ca_attack[i] {
            cost += COARSE_ONSET_PENALTY;
        }
        cost
    };
    let hold_cost = |i: usize, j: usize| -> f32 {
        if silent[i] {
            if cs_onset[j] {
                1.0
            } else {
                0.0
            }
        } else if !cs_nonzero[j] {
            1.0
        } else {
            let sum_s: f32 = cs[j].iter().map(|x| x.abs()).sum();
            let mismatch = if sum_s <= 0.0 {
                0.05_f32
            } else {
                let mut coverage = 0.0_f32;
                for k in 0..12 {
                    let w = cs[j][k].abs() / sum_s;
                    coverage += w * (ca[i][k] / COARSE_PRESENCE_SATURATION).min(1.0);
                }
                (1.0 - coverage).max(0.0)
            };
            // A held audio block continues an already-matched score block;
            // expecting a fresh attack here would punish slower performances,
            // and a linear mismatch price adds up over every stretched block
            // (a slower-but-correct window lost to a tighter compressed one).
            // Squaring keeps genuinely unmatched audio expensive while making
            // a matching sustain cheap.
            mismatch * mismatch + COARSE_HOLD_PENALTY
        }
    };

    const DIAG: u8 = 1;
    const AUDIO2: u8 = 2;
    const SCORE2: u8 = 3;
    const HOLD: u8 = 4;
    const START: u8 = 5;
    let mut from = vec![255_u8; na * ns];
    let mut row_m2 = vec![f32::INFINITY; ns];
    let mut row_m1 = vec![f32::INFINITY; ns];
    let mut row_cur = vec![f32::INFINITY; ns];
    let mut best_end: Option<(f32, usize)> = None;
    for i in 0..na {
        row_cur.fill(f32::INFINITY);
        for j in 0..ns {
            let cost = advance_cost(i, j);
            let idx = i * ns + j;
            let mut best = f32::INFINITY;
            let mut dir = 255_u8;
            if j == 0 {
                // Free audio start: the window may open at any block.
                best = cost;
                dir = START;
            }
            if j >= 1 {
                let v = row_m1[j - 1];
                if v.is_finite() {
                    let cand = v + cost;
                    if cand < best {
                        best = cand;
                        dir = DIAG;
                    }
                }
            }
            let v = row_m1[j];
            if v.is_finite() {
                let cand = v + hold_cost(i, j);
                if cand < best {
                    best = cand;
                    dir = HOLD;
                }
            }
            if j >= 2 {
                let v = row_m1[j - 2];
                if v.is_finite() {
                    let cand = v + advance_cost(i, j - 1) + cost;
                    if cand < best {
                        best = cand;
                        dir = SCORE2;
                    }
                }
            }
            if i >= 2 && j >= 1 {
                let v = row_m2[j - 1];
                if v.is_finite() {
                    let cand = v + advance_cost(i - 1, j) + cost;
                    if cand < best {
                        best = cand;
                        dir = AUDIO2;
                    }
                }
            }
            if best.is_finite() {
                row_cur[j] = best;
                from[idx] = dir;
            }
        }
        let total = row_cur[ns - 1];
        if total.is_finite() && best_end.is_none_or(|(best, _)| total < best) {
            best_end = Some((total, i));
        }
        std::mem::swap(&mut row_m2, &mut row_m1);
        std::mem::swap(&mut row_m1, &mut row_cur);
    }

    let (_, end_i) = best_end?;
    let mut i = end_i;
    let mut j = ns - 1;
    let mut steps = 0_usize;
    loop {
        let dir = from[i * ns + j];
        match dir {
            START => break,
            HOLD => {
                if i == 0 {
                    return None;
                }
                i -= 1;
            }
            DIAG => {
                if i == 0 || j == 0 {
                    return None;
                }
                i -= 1;
                j -= 1;
            }
            AUDIO2 => {
                if i < 2 || j == 0 {
                    return None;
                }
                i -= 2;
                j -= 1;
            }
            SCORE2 => {
                if i == 0 || j < 2 {
                    return None;
                }
                i -= 1;
                j -= 2;
            }
            _ => return None,
        }
        steps += 1;
        if steps > na + ns + ns {
            return None;
        }
    }
    if j != 0 {
        return None;
    }
    let start_i = i;
    // Pad both edges past the coarse path, mirroring the excerpt
    // candidate: a note starting or decaying mid-block can lose its
    // coarse match to the neighbouring block, so the candidate is
    // deliberately over-inclusive and the full-resolution pass owns the
    // exact boundaries.
    let start_frame = start_i.saturating_sub(2) * COARSE_BLOCK;
    let end_frame = end_i
        .saturating_add(3)
        .saturating_mul(COARSE_BLOCK)
        .min(frames.len());
    if end_frame <= start_frame {
        return None;
    }
    Some(RecordingWindow {
        start_frame,
        end_frame,
    })
}

/// Aligns `notes` against a previously found [`RecordingWindow`] of
/// `audio` and returns the timeline on the full recording's clock.
/// Times outside the window (other songs, speech) are excluded from
/// alignment; the window's own coordinates are shifted back so every
/// consumer still speaks absolute audio seconds.
pub fn align_with_movements_in_window(
    notes: &[NoteEvent],
    audio: &ChromaFeatures,
    options: AlignmentOptions,
    movement_starts: &[f64],
    window: &RecordingWindow,
) -> Result<AlignmentResult, AlignmentError> {
    let frames_len = audio.frames.len();
    let start = window.start_frame.min(frames_len);
    let end = window.end_frame.clamp(start, frames_len);
    if end <= start {
        return align_with_movements(notes, audio, options, movement_starts);
    }
    let slice_f32 = |values: &[f32]| -> Vec<f32> {
        if values.len() == frames_len {
            values[start..end].to_vec()
        } else {
            Vec::new()
        }
    };
    let sliced = ChromaFeatures {
        frames: audio.frames[start..end].to_vec(),
        energies: slice_f32(&audio.energies),
        onset_strength: slice_f32(&audio.onset_strength),
        spectral_flatness: slice_f32(&audio.spectral_flatness),
        levels: slice_f32(&audio.levels),
        hop_time: audio.hop_time,
        sample_rate: audio.sample_rate,
        audio_duration: (end - start) as f64 * audio.hop_time,
        options: audio.options,
    };
    let offset = start as f64 * audio.hop_time;
    let mut result = align_with_movements(notes, &sliced, options, movement_starts)?;
    for note in &mut result.timeline.notes {
        note.audio_start += offset;
        note.audio_end += offset;
    }
    for value in &mut result.timeline.score_to_audio {
        *value += offset;
    }
    for pair in &mut result.timeline.warp_path {
        pair.1 += start;
    }
    for time in &mut result.timeline.audio_attack_times {
        *time += offset;
    }
    result.timeline.music_start += offset;
    result.timeline.music_end += offset;
    result.timeline.audio_duration = audio.audio_duration;
    Ok(result)
}

/// Minimum leading non-music margin (seconds) before trimming kicks in.
/// Small score lead-ins / syncopation stay on the absolute audio clock;
/// only substantial introductions or silence are excised.
const MUSIC_TRIM_MIN_SECONDS: f64 = 0.75;
/// Minimum trailing region (seconds) considered a potential outro.
const OUTRO_MIN_SECONDS: f64 = 1.0;
/// Spectral flatness above this reads as non-music (speech, noise,
/// silence). Tonal piano frames sit far below (~0.0002); speech medians
/// are ~0.01 and edges/plosives are higher.
const NON_MUSIC_FLATNESS: f32 = 0.0031623; // 10^-2.5
/// Fraction of non-music frames in the 1 s analysis window needed before
/// the window is called non-music. Smoothing bridges the short tonal
/// dips inside speech (vowels/resonances) without letting them start a
/// performance.
const NON_MUSIC_WINDOW_FRACTION: f32 = 0.55;
/// A music-like run must last at least this long to count as the start
/// of the performance. Speech has occasional low-flatness dips but no
/// sustained piano-like run this long.
const MUSIC_RUN_MIN_SECONDS: f64 = 2.5;
/// Brief music-like gaps inside an outro (a consonant, a tonal voice)
/// are closed before locating the end of the performance.
const NON_MUSIC_GAP_CLOSE_SECONDS: f64 = 1.0;
/// Trailing non-music is only excised when it actually carries sound:
/// average energy at least this fraction of the loudest frame (quiet
/// decay/silence keeps the final chord lighting the tail), or a strong
/// peak at least this fraction of the loudest frame.
const ACTIVE_OUTRO_MEAN_FRACTION: f32 = 0.02;
const ACTIVE_OUTRO_PEAK_FRACTION: f32 = 0.10;

/// Locates the recording span that performs the score using spectral
/// flatness: piano music is strongly tonal (tiny flatness), while a
/// spoken intro/outro, room noise or silence is not. Returns
/// `(start_frame, end_frame, trailing_non_music)`.
fn detect_music_region(audio: &ChromaFeatures, hop: f64) -> (usize, usize, bool) {
    let total = audio.frames.len();
    let fallback = (0, total, false);
    if total < 16
        || hop <= 0.0
        || audio.energies.len() != total
        || audio.spectral_flatness.len() != total
    {
        return fallback;
    }
    let peak_energy = audio.energies.iter().copied().fold(0.0_f32, f32::max);
    if peak_energy <= 0.0 {
        return fallback;
    }
    let flatness = &audio.spectral_flatness;

    // Per-frame non-music mask, then a 1 s sliding fraction to bridge
    // short tonal blips inside speech.
    let raw_non_music: Vec<bool> = flatness
        .iter()
        .map(|value| !value.is_finite() || *value > NON_MUSIC_FLATNESS)
        .collect();
    let mut prefix = Vec::with_capacity(total + 1);
    prefix.push(0usize);
    for &flag in &raw_non_music {
        prefix.push(prefix.last().copied().unwrap_or(0) + usize::from(flag));
    }
    let half_window = ((0.5 / hop).round() as usize).max(1);
    let smoothed_non_music: Vec<bool> = (0..total)
        .map(|i| {
            let lo = i.saturating_sub(half_window);
            let hi = (i + half_window + 1).min(total);
            let count = prefix[hi] - prefix[lo];
            let fraction = count as f32 / (hi - lo).max(1) as f32;
            fraction > NON_MUSIC_WINDOW_FRACTION
        })
        .collect();
    let music_like: Vec<bool> = smoothed_non_music.iter().map(|flag| !flag).collect();

    // Leading non-music: the first sustained music-like run marks the
    // performance start. Short tonal dips in a speech intro never reach
    // MUSIC_RUN_MIN_SECONDS, so they are skipped.
    let min_music_run = (MUSIC_RUN_MIN_SECONDS / hop).round().max(1.0) as usize;
    let mut first_music: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < total {
        if music_like[i] {
            let start = i;
            while i < total && music_like[i] {
                i += 1;
            }
            if i - start >= min_music_run {
                first_music = Some((start, i));
                break;
            }
        } else {
            i += 1;
        }
    }
    let smooth_start = first_music.map(|(start, _)| start).unwrap_or(0);
    let smooth_start_time = smooth_start as f64 * hop;
    let mut start_frame = 0usize;
    if first_music.is_some() && smooth_start_time >= MUSIC_TRIM_MIN_SECONDS {
        // Refine to the first real strike around the mask boundary so the
        // trimmed slice opens on the performance itself. Fall back to the
        // boundary frame when no attack is found.
        let attacks =
            audio_attacks_with_onsets(&audio.frames, &audio.energies, &audio.onset_strength, hop);
        let window_lo = (smooth_start_time - 0.12).max(0.0);
        let window_hi = smooth_start_time + 1.0;
        if let Some(&attack) = attacks
            .iter()
            .find(|&&time| time >= window_lo && time <= window_hi)
        {
            start_frame = ((attack / hop).round() as usize).min(total - 1);
        } else {
            start_frame = smooth_start.min(total - 1);
        }
    }

    // Trailing non-music: close short music-like gaps and find where the
    // final sustained music-like run ends.
    let gap_close = (NON_MUSIC_GAP_CLOSE_SECONDS / hop).round().max(1.0) as usize;
    let mut closed = smoothed_non_music.clone();
    let mut index = 0;
    while index < total {
        if !closed[index] {
            let gap_start = index;
            while index < total && !closed[index] {
                index += 1;
            }
            if gap_start > 0 && index < total && index - gap_start <= gap_close {
                for flag in &mut closed[gap_start..index] {
                    *flag = true;
                }
            }
        } else {
            index += 1;
        }
    }
    // Only a sustained music-like run counts as the performance end: a
    // speech pause or room-tone dip after the outro can look tonal for
    // ~1 s (a consonant, a breath, a tonal blip). Treating the last such
    // blip as music would swallow the entire spoken outro between the
    // real performance and the blip into the aligned region, stretching
    // the score's final measures across speech. Pick the end of the last
    // run that meets the same minimum-duration bar as the start.
    let last_sustained_end = {
        let mut run_start = 0_usize;
        let mut end = None;
        while run_start < total {
            if !closed[run_start] {
                let mut run_end = run_start;
                while run_end < total && !closed[run_end] {
                    run_end += 1;
                }
                if run_end - run_start >= min_music_run {
                    end = Some(run_end);
                }
                run_start = run_end;
            } else {
                run_start += 1;
            }
        }
        end
    };
    let last_music = last_sustained_end.unwrap_or(total);
    let tail_frames = total.saturating_sub(last_music);
    let mut end_frame = total;
    let mut trailing_non_music = false;
    if last_music < total
        && tail_frames as f64 * hop >= OUTRO_MIN_SECONDS
        && last_music > start_frame + 1
    {
        // Broadband level tells an active spoken/noisy outro from a
        // quiet decay or silence tail. Hand-built features without the
        // level curve fall back to the chroma salience energies.
        let (peak_level, tail_mean, tail_peak) =
            if audio.levels.len() == total && audio.levels.iter().any(|value| *value > 0.0) {
                let levels = &audio.levels;
                let peak = levels.iter().copied().fold(0.0_f32, f32::max);
                let tail = &levels[last_music..];
                let sum: f64 = tail.iter().map(|value| f64::from(*value)).sum();
                let mean = (sum / tail.len().max(1) as f64) as f32;
                let tail_peak = tail.iter().copied().fold(0.0_f32, f32::max);
                (peak, mean, tail_peak)
            } else {
                let tail = &audio.energies[last_music..];
                let sum: f64 = tail.iter().map(|value| f64::from(*value)).sum();
                let mean = (sum / tail.len().max(1) as f64) as f32;
                let tail_peak = tail.iter().copied().fold(0.0_f32, f32::max);
                (peak_energy, mean, tail_peak)
            };
        let active = peak_level > 0.0
            && (tail_mean >= peak_level * ACTIVE_OUTRO_MEAN_FRACTION
                || tail_peak >= peak_level * ACTIVE_OUTRO_PEAK_FRACTION);
        if active {
            end_frame = last_music;
            trailing_non_music = true;
        }
    }
    if start_frame >= end_frame {
        return fallback;
    }
    (start_frame, end_frame, trailing_non_music)
}

/// Score-time → frame index, clamped to the frame grid.
fn frame_of(time: f64, hop_time: f64, total_frames: usize) -> usize {
    if total_frames == 0 {
        return 0;
    }
    ((time / hop_time).round().max(0.0) as usize).min(total_frames - 1)
}

/// Block size of the coarse alignment pass, in chroma frames
/// (~0.19 s at 44.1 kHz / hop 512).
const COARSE_BLOCK: usize = 16;
/// Cost added when a score onset lands on an audio block with no attack.
const COARSE_ONSET_PENALTY: f32 = 0.5;
/// Small cost for holding the score clock while audio advances, so equal
/// matches prefer diagonal movement over gratuitous stalls.
const COARSE_HOLD_PENALTY: f32 = 0.02;
/// Block mean energy below this fraction of the loudest block reads as
/// silence (about -60 dB relative to the piece's loudest block).
const COARSE_SILENT_FRACTION: f32 = 0.0008;
/// Per-pitch-class presence at or above this reads as "fully present" in
/// the coarse presence cost.
const COARSE_PRESENCE_SATURATION: f32 = 0.15;
/// An attack-free stretch longer than this separates movements in the
/// recording. Within-movement rests stay below it in the medley; every
/// inter-movement pause is longer.
const PAUSE_MIN_SECONDS: f64 = 4.5;
/// Default corridor half-width around the coarse warp in the guided
/// full-resolution DTW, in frames (~1.5 s at the default hop).
const GUIDED_BAND_FRAMES: usize = 400;
/// Cost of the guided pass's audio-advance/score-hold step. A hold is
/// how the path accounts for a performance slower than the printed
/// clock (fermata, ritardando, pedalled sustain) once its ordinary
/// 2:1 slope steps are up. It must cost enough that the optimizer does
/// not park a sustained score note through an unrelated stretch of
/// audio just to chase a stronger later chord — the old token 0.01 let
/// a quarter note stretch tenfold for less than a frame of content
/// mismatch. Real slowdowns still buy the few holds they need.
const GUIDED_HOLD_PENALTY: f32 = 0.2;
/// Cost added when the guided path crosses a printed score onset on an
/// audio frame that carries no detected attack. Sized against the
/// accumulated content cost of a long held note: stalling through a
/// real attack to align a stronger later chord can look tens of frames
/// cheaper in pure cosine terms, so this has to outweigh that
/// temptation. Real soft attacks are still recognized through the
/// detailed attack flags, so a path never pays it for leaving a printed
/// onset on a genuine strike.
const ONSET_MISMATCH_PENALTY: f32 = 30.0;
/// Cost of collapsing a completely empty score frame (a rest, or a
/// printed measure removed because the recording omits it) onto the
/// current audio frame. Only omission-recovery alignment enables this
/// step; normal alignment keeps the 2:1 slope bound and never skips
/// printed score time.
const SKIP_EMPTY_FRAME_PENALTY: f32 = 0.1;
/// Cost of skipping a non-empty score frame. Effectively forbidden —
/// only a completely empty score stretch may be collapsed — so a
/// performed note can never be skipped to dodge a content mismatch.
const SKIP_CONTENT_FRAME_PENALTY: f32 = 1000.0;

/// Coarse path through block-level chroma: `(audio block, score block)`
/// cells from `(0, 0)` to the end corner.
struct CoarsePath {
    path: Vec<(usize, usize)>,
    na: usize,
    ns: usize,
}

/// One score movement group's finished warp and its score→audio map.
struct SegmentMap {
    /// Global score frame range `[score_start, score_end)` this slice owns.
    score_start: usize,
    score_end: usize,
    /// Local score frame (`0..score_end-score_start`) → global audio frame.
    map: NoteMap,
    /// Audio time of the movement boundary end for notes that end exactly
    /// at this segment's score end (the pause's cut point).
    end_audio_time: f64,
}

/// The full alignment warp plus, when movement segmentation applied, the
/// per-movement-group maps used to time notes without smearing across the
/// discontinuity at each pause.
struct WarpFit {
    /// Global `(audio frame, score frame)` path; audio indices refer to
    /// the trimmed audio frames.
    warp: Vec<(usize, usize)>,
    mean_cost: f64,
    segments: Option<Vec<SegmentMap>>,
}

/// Per-frame energy-rise peaks used by the coarse pass. Unlike the dense
/// `audio_attacks` list used by stage-2 refinement, this detector rejects
/// the low bumps inside a decaying final chord: a peak must either be a
/// strong rise into an audible note or a modest rise into real energy.
fn coarse_attack_frames(energies: &[f32], peak_energy: f32) -> Vec<usize> {
    let n = energies.len();
    if n < 8 || peak_energy <= 0.0 {
        return Vec::new();
    }
    let logs: Vec<f64> = energies
        .iter()
        .map(|energy| (f64::from(*energy) + 1e-6).ln())
        .collect();
    let mut flux = vec![0.0_f64; n];
    for i in 1..n {
        flux[i] = (logs[i] - logs[i - 1]).max(0.0);
    }
    let mut smooth = vec![0.0_f64; n];
    for i in 0..n {
        let lo = i.saturating_sub(2);
        let hi = (i + 2).min(n - 1);
        smooth[i] = flux[lo..=hi].iter().sum::<f64>() / (hi - lo + 1) as f64;
    }
    let floor = f64::from(peak_energy) * 0.004;
    let loud_floor = f64::from(peak_energy) * 0.02;
    let mut peaks: Vec<usize> = Vec::new();
    for i in 2..n - 2 {
        let v = smooth[i];
        let future = energies[i..(i + 10).min(n)]
            .iter()
            .copied()
            .fold(0.0_f32, f32::max);
        let ok = (v >= 0.25 && f64::from(future) >= floor)
            || (v >= 0.03 && f64::from(future) >= loud_floor);
        if !ok {
            continue;
        }
        if !(i - 2..=i + 2).all(|k| smooth[k] <= v) {
            continue;
        }
        if peaks.last().is_some_and(|&last| i - last <= 3) {
            continue;
        }
        peaks.push(i);
    }
    peaks
}

/// Frames within ±2 hops of any detected attack.
fn attack_flags_for(frame_count: usize, attack_frames: &[usize]) -> Vec<bool> {
    let mut flags = vec![false; frame_count];
    if frame_count == 0 {
        return flags;
    }
    for &attack in attack_frames {
        let lo = attack.saturating_sub(2);
        let hi = (attack + 2).min(frame_count - 1);
        for flag in &mut flags[lo..=hi] {
            *flag = true;
        }
    }
    flags
}

/// Loudest coarse-block mean energy over the trimmed recording.
fn peak_block_energy(energies: &[f32]) -> f32 {
    energies
        .chunks(COARSE_BLOCK)
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| chunk.iter().sum::<f32>() / chunk.len() as f32)
        .fold(0.0_f32, f32::max)
}

/// Presence-based coarse DTW over block-level chroma.
///
/// Advances cost how much of the score's sounding pitch content is
/// absent from the audio block (extra ringing accompaniment is ignored);
/// score onsets are penalized when the audio block has no attack; silence
/// only admits score rests cheaply. A hold step advances audio while the
/// score stays put so a long pause or a held final chord does not force
/// either timeline to cram. Steps: `(1,1)`, `(2,1)`, `(1,2)`, `(1,0)`.
fn coarse_path(
    audio: &[[f32; 12]],
    energies: &[f32],
    attack_flags: &[bool],
    score: &[[f32; 12]],
    score_onsets: &[bool],
    peak_block: f32,
) -> Option<CoarsePath> {
    let n = audio.len();
    let m = score.len();
    if n == 0 || m == 0 || energies.len() != n || attack_flags.len() != n || score_onsets.len() != m
    {
        return None;
    }
    let na = n.div_ceil(COARSE_BLOCK);
    let ns = m.div_ceil(COARSE_BLOCK);

    let mut ca = vec![[0.0_f32; 12]; na];
    let mut ca_energy = vec![0.0_f32; na];
    let mut ca_attack = vec![false; na];
    for b in 0..na {
        let lo = b * COARSE_BLOCK;
        let hi = (lo + COARSE_BLOCK).min(n);
        let mut sum = [0.0_f32; 12];
        let mut weight = 0.0_f32;
        let mut energy_sum = 0.0_f32;
        let mut attacked = false;
        for i in lo..hi {
            let w = energies[i].max(1e-3);
            for k in 0..12 {
                sum[k] += audio[i][k] * w;
            }
            weight += w;
            energy_sum += energies[i];
            if attack_flags[i] {
                attacked = true;
            }
        }
        if weight > 0.0 {
            for value in &mut sum {
                *value /= weight;
            }
        }
        ca[b] = unit(&sum);
        ca_energy[b] = energy_sum / (hi - lo) as f32;
        ca_attack[b] = attacked;
    }

    let mut cs = vec![[0.0_f32; 12]; ns];
    let mut cs_onset = vec![false; ns];
    let mut cs_nonzero = vec![false; ns];
    for b in 0..ns {
        let lo = b * COARSE_BLOCK;
        let hi = (lo + COARSE_BLOCK).min(m);
        let mut sum = [0.0_f32; 12];
        for j in lo..hi {
            for k in 0..12 {
                sum[k] += score[j][k];
            }
            if score_onsets[j] {
                cs_onset[b] = true;
            }
        }
        let u = unit(&sum);
        if u.iter().any(|value| *value != 0.0) {
            cs_nonzero[b] = true;
        }
        cs[b] = u;
    }

    let silent_floor = peak_block * COARSE_SILENT_FRACTION;
    let silent: Vec<bool> = ca_energy.iter().map(|e| *e < silent_floor).collect();
    let advance_cost = |i: usize, j: usize| -> f32 {
        if silent[i] {
            return if cs_nonzero[j] { 1.0 } else { 0.0 };
        }
        if !cs_nonzero[j] {
            return 0.5;
        }
        let sum_s: f32 = cs[j].iter().map(|x| x.abs()).sum();
        if sum_s <= 0.0 {
            return 0.5;
        }
        let mut coverage = 0.0_f32;
        for k in 0..12 {
            let w = cs[j][k].abs() / sum_s;
            coverage += w * (ca[i][k] / COARSE_PRESENCE_SATURATION).min(1.0);
        }
        let mut cost = 1.0 - coverage;
        if cs_onset[j] && !ca_attack[i] {
            cost += COARSE_ONSET_PENALTY;
        }
        cost
    };
    let hold_cost = |i: usize, j: usize| -> f32 {
        if silent[i] {
            if cs_onset[j] {
                1.0
            } else {
                0.0
            }
        } else {
            let sum_s: f32 = cs[j].iter().map(|x| x.abs()).sum();
            let mut cost = if sum_s <= 0.0 {
                0.05
            } else {
                let mut coverage = 0.0_f32;
                for k in 0..12 {
                    let w = cs[j][k].abs() / sum_s;
                    coverage += w * (ca[i][k] / COARSE_PRESENCE_SATURATION).min(1.0);
                }
                1.0 - coverage
            };
            if cs_onset[j] && !ca_attack[i] {
                cost += COARSE_ONSET_PENALTY;
            }
            cost + COARSE_HOLD_PENALTY
        }
    };

    const DIAG: u8 = 0;
    const AUDIO2: u8 = 1;
    const SCORE2: u8 = 2;
    const HOLD: u8 = 3;
    const START: u8 = 4;
    let mut from = vec![255_u8; na * ns];
    let mut row_m2 = vec![f32::INFINITY; ns];
    let mut row_m1 = vec![f32::INFINITY; ns];
    let mut row_cur = vec![f32::INFINITY; ns];
    for i in 0..na {
        row_cur.fill(f32::INFINITY);
        for j in 0..ns {
            let cost = advance_cost(i, j);
            let idx = i * ns + j;
            if i == 0 && j == 0 {
                row_cur[0] = cost;
                from[idx] = START;
                continue;
            }
            let mut best = f32::INFINITY;
            let mut dir = 255_u8;
            if i >= 1 {
                let v = row_m1[j];
                if v.is_finite() {
                    let cand = v + hold_cost(i, j);
                    if cand < best {
                        best = cand;
                        dir = HOLD;
                    }
                }
                if j >= 1 {
                    let v = row_m1[j - 1];
                    if v.is_finite() {
                        let cand = v + cost;
                        if cand < best {
                            best = cand;
                            dir = DIAG;
                        }
                    }
                }
                if j >= 2 {
                    let v = row_m1[j - 2];
                    if v.is_finite() {
                        let cand = v + advance_cost(i, j - 1) + cost;
                        if cand < best {
                            best = cand;
                            dir = SCORE2;
                        }
                    }
                }
            }
            if i >= 2 && j >= 1 {
                let v = row_m2[j - 1];
                if v.is_finite() {
                    let cand = v + advance_cost(i - 1, j) + cost;
                    if cand < best {
                        best = cand;
                        dir = AUDIO2;
                    }
                }
            }
            if best.is_finite() {
                row_cur[j] = best;
                from[idx] = dir;
            }
        }
        std::mem::swap(&mut row_m2, &mut row_m1);
        std::mem::swap(&mut row_m1, &mut row_cur);
    }
    if !row_m1[ns - 1].is_finite() {
        return None;
    }

    let mut path = Vec::with_capacity(na + ns);
    let (mut i, mut j) = (na - 1, ns - 1);
    loop {
        path.push((i, j));
        let dir = from[i * ns + j];
        match dir {
            START => break,
            HOLD => {
                if i == 0 {
                    return None;
                }
                i -= 1;
            }
            DIAG => {
                if i == 0 || j == 0 {
                    return None;
                }
                i -= 1;
                j -= 1;
            }
            AUDIO2 => {
                if i < 2 || j == 0 {
                    return None;
                }
                i -= 2;
                j -= 1;
            }
            SCORE2 => {
                if i == 0 || j < 2 {
                    return None;
                }
                i -= 1;
                j -= 2;
            }
            _ => return None,
        }
        if path.len() > na + ns + na {
            return None;
        }
    }
    path.reverse();
    Some(CoarsePath { path, na, ns })
}

/// Converts a coarse block path into a per-audio-frame target score frame
/// for the guided full-resolution DTW.
fn coarse_targets(path: &[(usize, usize)], na: usize, ns: usize, n: usize, m: usize) -> Vec<f64> {
    let mut map = vec![f64::NAN; na];
    for &(ai, sj) in path {
        if ai < na && sj < ns {
            map[ai] = sj as f64;
        }
    }
    let first = map.iter().position(|v| v.is_finite()).unwrap_or(0);
    let first_value = map.get(first).copied().unwrap_or(0.0);
    map[..first].fill(first_value);
    let mut previous = first;
    for k in first + 1..na {
        if map[k].is_finite() {
            if k > previous + 1 {
                let a = map[previous];
                let b = map[k];
                for q in previous + 1..k {
                    let t = (q - previous) as f64 / (k - previous) as f64;
                    map[q] = a + (b - a) * t;
                }
            }
            previous = k;
        }
    }
    let last = map
        .iter()
        .rposition(|v| v.is_finite())
        .unwrap_or(na.saturating_sub(1));
    if let Some(last_value) = map.get(last).copied() {
        map[last + 1..].fill(last_value);
    }
    for k in 1..na {
        if map[k] < map[k - 1] {
            map[k] = map[k - 1];
        }
    }
    let block = COARSE_BLOCK as f64;
    let mut targets = Vec::with_capacity(n);
    for i in 0..n {
        let pos = i as f64 / block;
        let b0 = (pos.floor() as usize).min(na.saturating_sub(1));
        let frac = pos - b0 as f64;
        let s0 = map.get(b0).copied().unwrap_or(0.0) * block;
        let s1 = if b0 + 1 < na {
            map[b0 + 1] * block
        } else {
            m.saturating_sub(1) as f64
        };
        let target = s0 + (s1 - s0) * frac;
        targets.push(target.clamp(0.0, m.saturating_sub(1) as f64));
    }
    if let Some(first) = targets.first_mut() {
        *first = 0.0;
    }
    if let Some(last) = targets.last_mut() {
        *last = m.saturating_sub(1) as f64;
    }
    for i in 1..n {
        if targets[i] < targets[i - 1] {
            targets[i] = targets[i - 1];
        }
    }
    targets
}

/// Slope-constrained banded DTW inside a corridor around a target curve.
///
/// Steps are `(1,1)`, `(2,1)`, `(1,2)` plus the audio-advance/score-hold
/// step `(1,0)` the old band lacked. Holds are what let one side stay put
/// through a long pause or sustained chord without compressing the other
/// side; the corridor around the coarse warp keeps the hold from being
/// abused as a free stall. Returns `None` when the end corner is not
/// reachable inside this band.
fn run_dtw_guided(
    audio: &[[f32; 12]],
    score: &[[f32; 12]],
    score_onsets: &[bool],
    attack_flags: &[bool],
    targets: &[f64],
    band_half_width: usize,
    allow_empty_skip: bool,
) -> Option<Warp> {
    let n = audio.len();
    let m = score.len();
    if n == 0 || m == 0 || targets.len() != n {
        return None;
    }
    // A printed onset must land on a recorded attack. Content costs
    // alone cannot enforce that: in pedalled or overlapping piano
    // texture a sustained chord's pitch classes remain present while
    // later notes sound over it, so a long score note can hold through
    // its real strike and match a stronger later chord — the warp
    // stalls then crams several printed onsets into a fraction of a
    // second. Pricing every score-onset crossing that lands on an
    // attack-free audio frame keeps the path on the recording's own
    // strikes (score onsets may never skip the attack list; extra
    // audio attacks are fine — ornaments and repeats need not be
    // printed).
    let onset_mismatch_penalty = ONSET_MISMATCH_PENALTY;
    let hold_penalty = GUIDED_HOLD_PENALTY;
    let skip_empty_penalty = SKIP_EMPTY_FRAME_PENALTY;
    let skip_content_penalty = SKIP_CONTENT_FRAME_PENALTY;
    let score_onset_at = |j: usize| -> bool { score_onsets.get(j).copied().unwrap_or(false) };
    let attack_at = |i: usize| -> bool { attack_flags.get(i).copied().unwrap_or(false) };
    let band = band_half_width.max(1);
    let window = (2 * band + 1).min(m).max(1);
    let mut centers = Vec::with_capacity(n);
    let mut last_center = 0_usize;
    for &target in targets {
        let center = if m <= 1 {
            0
        } else {
            target.round().clamp(0.0, (m - 1) as f64) as usize
        };
        let center = center.max(last_center).min(m - 1);
        last_center = center;
        centers.push(center);
    }
    let lo_of = |center: usize| center.saturating_sub(band);
    let hi_of = |center: usize| (center + band).min(m - 1);

    const DIAG: u8 = 0;
    const AUDIO2: u8 = 1;
    const SCORE2: u8 = 2;
    const HOLD: u8 = 3;
    const START: u8 = 4;
    const SKIP: u8 = 5;
    let mut from = vec![255_u8; n * window];
    let mut row_m2 = vec![f32::INFINITY; window];
    let mut row_m1 = vec![f32::INFINITY; window];
    let mut row_cur = vec![f32::INFINITY; window];
    let (mut lo_m2, mut hi_m2) = (0_usize, 0_usize);
    let (mut lo_m1, mut hi_m1) = (0_usize, 0_usize);
    for i in 0..n {
        row_cur.fill(f32::INFINITY);
        let center = centers[i];
        let lo = lo_of(center);
        let hi = hi_of(center);
        for j in lo..=hi {
            let cost = cosine_cost(&audio[i], &score[j]) as f32;
            let rel = j - lo;
            if i == 0 && j == 0 {
                row_cur[rel] = cost;
                from[i * window + rel] = START;
                continue;
            }
            let mut best = f32::INFINITY;
            let mut dir = 255_u8;
            if i >= 1 {
                if j >= lo_m1 && j <= hi_m1 {
                    let v = row_m1[j - lo_m1];
                    if v.is_finite() {
                        let cand = v + cost + hold_penalty;
                        if cand < best {
                            best = cand;
                            dir = HOLD;
                        }
                    }
                }
                if j >= 1 && j - 1 >= lo_m1 && j - 1 <= hi_m1 {
                    let v = row_m1[j - 1 - lo_m1];
                    if v.is_finite() {
                        let mut cand = v + cost;
                        if score_onset_at(j) && !attack_at(i) {
                            cand += onset_mismatch_penalty;
                        }
                        if cand < best {
                            best = cand;
                            dir = DIAG;
                        }
                    }
                }
                if j >= 2 && j - 2 >= lo_m1 && j - 2 <= hi_m1 {
                    let v = row_m1[j - 2 - lo_m1];
                    if v.is_finite() {
                        let mut cand = v + cost;
                        if (score_onset_at(j - 1) || score_onset_at(j)) && !attack_at(i) {
                            cand += onset_mismatch_penalty;
                        }
                        if cand < best {
                            best = cand;
                            dir = SCORE2;
                        }
                    }
                }
            }
            if i >= 2 && j >= 1 && j - 1 >= lo_m2 && j - 1 <= hi_m2 {
                let v = row_m2[j - 1 - lo_m2];
                if v.is_finite() {
                    let mut cand = v + cost;
                    if score_onset_at(j) && !(attack_at(i - 1) || attack_at(i)) {
                        cand += onset_mismatch_penalty;
                    }
                    if cand < best {
                        best = cand;
                        dir = AUDIO2;
                    }
                }
            }
            if allow_empty_skip && j > lo && rel > 0 {
                let v = row_cur[rel - 1];
                if v.is_finite() {
                    let empty = score[j].iter().all(|value| *value == 0.0);
                    let skip_cost = if empty {
                        skip_empty_penalty
                    } else {
                        skip_content_penalty
                    };
                    let cand = v + skip_cost;
                    if cand < best {
                        best = cand;
                        dir = SKIP;
                    }
                }
            }
            if best.is_finite() {
                row_cur[rel] = best;
                from[i * window + rel] = dir;
            }
        }
        std::mem::swap(&mut row_m2, &mut row_m1);
        lo_m2 = lo_m1;
        hi_m2 = hi_m1;
        std::mem::swap(&mut row_m1, &mut row_cur);
        lo_m1 = lo;
        hi_m1 = hi;
    }
    let last_lo = lo_of(centers[n - 1]);
    let last_hi = hi_of(centers[n - 1]);
    if m - 1 < last_lo || m - 1 > last_hi {
        return None;
    }
    if !row_m1[m - 1 - last_lo].is_finite() {
        return None;
    }

    let mut path = Vec::with_capacity(n + m);
    let (mut i, mut j) = (n - 1, m - 1);
    let mut cost_sum = 0.0_f64;
    loop {
        let lo = lo_of(centers[i]);
        if j < lo || j - lo >= window {
            return None;
        }
        path.push((i, j));
        cost_sum += cosine_cost(&audio[i], &score[j]);
        let dir = from[i * window + (j - lo)];
        if dir == START {
            if i != 0 || j != 0 {
                return None;
            }
            break;
        }
        match dir {
            HOLD => {
                if i == 0 {
                    return None;
                }
                i -= 1;
            }
            DIAG => {
                if i == 0 || j == 0 {
                    return None;
                }
                i -= 1;
                j -= 1;
            }
            SCORE2 => {
                if i == 0 || j < 2 {
                    return None;
                }
                i -= 1;
                j -= 2;
            }
            AUDIO2 => {
                if i < 2 || j == 0 {
                    return None;
                }
                i -= 2;
                j -= 1;
            }
            SKIP => {
                if j == 0 {
                    return None;
                }
                j -= 1;
            }
            _ => return None,
        }
        if path.len() > n + m + 2 {
            return None;
        }
    }
    path.reverse();
    let mean_cost = cost_sum / path.len().max(1) as f64;
    Some(Warp {
        warp: path,
        mean_cost,
    })
}

/// Coarse pass then guided full-resolution pass for one audio/score slice.
fn align_frames_to_score(
    audio: &[[f32; 12]],
    energies: &[f32],
    attack_flags: &[bool],
    detail_attack_flags: &[bool],
    score: &[[f32; 12]],
    score_onsets: &[bool],
    peak_block: f32,
    base_band: usize,
    allow_empty_skip: bool,
) -> Option<Warp> {
    let coarse = coarse_path(
        audio,
        energies,
        attack_flags,
        score,
        score_onsets,
        peak_block,
    )?;
    let targets = coarse_targets(&coarse.path, coarse.na, coarse.ns, audio.len(), score.len());
    for multiplier in [1_usize, 2, 4] {
        let band = base_band.max(1).saturating_mul(multiplier);
        if let Some(warp) = run_dtw_guided(
            audio,
            score,
            score_onsets,
            detail_attack_flags,
            &targets,
            band,
            allow_empty_skip,
        ) {
            return Some(warp);
        }
    }
    None
}

/// Aligns movement groups into separate audio slices when the score has
/// movement starts and the recording's pauses split it into compatible
/// slices. Returns `None` when the metadata does not form a valid
/// segmentation (the caller then uses the global coarse-to-fine path).
#[allow(clippy::too_many_arguments)]
fn try_segmented_warp(
    audio: &[[f32; 12]],
    energies: &[f32],
    attack_frames: &[usize],
    attack_flags: &[bool],
    detail_attack_flags: &[bool],
    score: &[[f32; 12]],
    score_onsets: &[bool],
    hop: f64,
    notes: &[NoteEvent],
    movement_starts: &[f64],
    peak_block: f32,
    base_band: usize,
    allow_empty_skip: bool,
) -> Option<WarpFit> {
    let n = audio.len();
    let m = score.len();
    if n == 0 || m == 0 || movement_starts.len() < 2 || attack_frames.len() < 2 {
        return None;
    }
    let first_note_start = notes
        .iter()
        .map(|note| note.start_time)
        .fold(f64::INFINITY, f64::min);
    let score_end_time = notes
        .iter()
        .map(|note| note.end_time)
        .fold(0.0_f64, f64::max);
    let mut starts: Vec<f64> = movement_starts
        .iter()
        .copied()
        .filter(|t| t.is_finite() && *t >= first_note_start - 1e-6 && *t <= score_end_time + 1e-6)
        .collect();
    starts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut deduped: Vec<f64> = Vec::with_capacity(starts.len());
    for start in starts {
        if deduped
            .last()
            .is_none_or(|last: &f64| (start - *last).abs() > 1e-3)
        {
            deduped.push(start);
        }
    }
    let mut starts = deduped;
    if starts.is_empty() || starts[0] > first_note_start + 0.05 {
        starts.insert(0, first_note_start);
    }
    if starts.len() < 2 {
        return None;
    }
    let k = starts.len();

    // Audio slices are separated by attack-free pauses long enough to be
    // inter-movement breaks rather than within-phrase rests.
    let pause_frames = (PAUSE_MIN_SECONDS / hop).ceil() as usize;
    let mut cuts: Vec<usize> = Vec::new();
    for pair in attack_frames.windows(2) {
        let (prev, next) = (pair[0], pair[1]);
        if next > prev && next - prev > pause_frames {
            let cut = (prev + next) / 2;
            if cut > 0 && cut < n {
                cuts.push(cut);
            }
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    let initial_slices = cuts.len() + 1;

    let movement_of = |time: f64| -> usize {
        let position = starts.partition_point(|&start| start <= time + 1e-6);
        position.saturating_sub(1).min(starts.len() - 1)
    };
    let note_movements: Vec<usize> = notes
        .iter()
        .map(|note| movement_of(note.start_time))
        .collect();

    let groups: Vec<(usize, usize)> = if initial_slices == k {
        (0..k).map(|i| (i, i + 1)).collect()
    } else {
        // The audio's long pauses do not line up one-to-one with the
        // movement starts: either one or more movements share a slice
        // (attacca), or an extra pause (an internal breath/trailing
        // decay) adds a slice no movement claims. The global coarse
        // warp locates each movement's body on the audio clock — even
        // a boundary-stealing warp keeps the bulk of a movement in its
        // true slice, so a median vote assigns groups without trusting
        // the exact boundary note, and the cut cleanup below keeps only
        // pauses that separate consecutive movements.
        let coarse = coarse_path(
            audio,
            energies,
            attack_flags,
            score,
            score_onsets,
            peak_block,
        )?;
        let mut sums = vec![0.0_f64; coarse.ns];
        let mut counts = vec![0_u32; coarse.ns];
        for &(ai, sj) in &coarse.path {
            if sj < coarse.ns {
                sums[sj] += ai as f64;
                counts[sj] += 1;
            }
        }
        let mut s2a = vec![f64::NAN; coarse.ns];
        for j in 0..coarse.ns {
            if counts[j] > 0 {
                s2a[j] = sums[j] / f64::from(counts[j]);
            }
        }
        let first = s2a.iter().position(|v| v.is_finite()).unwrap_or(0);
        let first_value = s2a.get(first).copied().unwrap_or(0.0);
        s2a[..first].fill(first_value);
        let mut previous = first;
        for j in first + 1..coarse.ns {
            if s2a[j].is_finite() {
                if j > previous + 1 {
                    let a = s2a[previous];
                    let b = s2a[j];
                    for q in previous + 1..j {
                        let t = (q - previous) as f64 / (j - previous) as f64;
                        s2a[q] = a + (b - a) * t;
                    }
                }
                previous = j;
            }
        }
        let last = s2a
            .iter()
            .rposition(|v| v.is_finite())
            .unwrap_or(coarse.ns.saturating_sub(1));
        if let Some(last_value) = s2a.get(last).copied() {
            s2a[last + 1..].fill(last_value);
        }
        let block_seconds = COARSE_BLOCK as f64 * hop;
        let mapped_time = |time: f64| -> f64 {
            if coarse.ns == 0 {
                return 0.0;
            }
            let x = time / block_seconds;
            let j = (x.floor() as isize).clamp(0, coarse.ns as isize - 1) as usize;
            let frac = (x - j as f64).clamp(0.0, 1.0);
            let audio_block = if j + 1 < coarse.ns {
                s2a[j] * (1.0 - frac) + s2a[j + 1] * frac
            } else {
                s2a[j]
            };
            audio_block * block_seconds
        };
        let mut medians = vec![0.0_f64; k];
        for (mv, median) in medians.iter_mut().enumerate() {
            let mut times: Vec<f64> = notes
                .iter()
                .zip(&note_movements)
                .filter(|(_, &movement)| movement == mv)
                .map(|(note, _)| mapped_time(note.start_time))
                .collect();
            if times.is_empty() {
                return None;
            }
            times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            *median = times[times.len() / 2];
        }
        // An attacca movement shares a slice with its neighbor when no
        // long pause splits them. Some of those boundaries still have a
        // short breath of silence (the medley's Ode to Joy → O Holy
        // Night pause is ~2.6 s, under the long-pause threshold). Use
        // the global coarse warp's boundary time to look for a quiet
        // run inside that shared slice; if one exists, split there so
        // each movement's first note still anchors to its own attack.
        let quiet_threshold = peak_block * 0.004;
        let min_run = (0.8 / hop).ceil() as usize;
        let search_half = (2.5 / hop).round() as usize;
        let mut extra_cuts = Vec::new();
        for mv in 1..k {
            let prev_slice = cuts.partition_point(|&cut| cut as f64 * hop <= medians[mv - 1]);
            let cur_slice = cuts.partition_point(|&cut| cut as f64 * hop <= medians[mv]);
            if prev_slice != cur_slice {
                continue;
            }
            let boundary_t = mapped_time(starts[mv]);
            let center = ((boundary_t / hop).round().max(0.0) as usize).min(n - 1);
            let lo = center.saturating_sub(search_half);
            let hi = (center + search_half + 1).min(n);
            let mut best: Option<(usize, usize)> = None;
            let mut run_start: Option<usize> = None;
            for frame in lo..=hi {
                let quiet = frame < hi && energies[frame] < quiet_threshold;
                match (quiet, run_start) {
                    (true, None) => run_start = Some(frame),
                    (false, Some(start)) => {
                        if frame - start >= min_run
                            && best.is_none_or(|(b0, b1)| frame - start > b1 - b0)
                        {
                            best = Some((start, frame));
                        }
                        run_start = None;
                    }
                    _ => {}
                }
            }
            if let Some((start, end)) = best {
                let cut = (start + end) / 2;
                if cut > 0 && cut < n {
                    extra_cuts.push(cut);
                }
            }
        }
        cuts.extend(extra_cuts);
        cuts.sort_unstable();
        cuts.dedup();
        // Keep only boundaries that actually separate consecutive
        // movements. A trailing pause after the last movement's body
        // (or a second pause between the same two movements) would
        // otherwise create a slice no movement claims — the grouping
        // loop would find an empty slice and reject the whole segmented
        // warp, silently dropping every movement back to one global
        // warp across all the inter-movement pauses.
        let mut kept_cuts: Vec<usize> = Vec::new();
        for i in 0..k.saturating_sub(1) {
            let lo_t = medians[i];
            let hi_t = medians[i + 1];
            if hi_t <= lo_t {
                continue;
            }
            let lo_cut = cuts.partition_point(|&cut| (cut as f64 * hop) <= lo_t);
            let hi_cut = cuts.partition_point(|&cut| (cut as f64 * hop) <= hi_t);
            if lo_cut < hi_cut {
                let mid = (lo_t + hi_t) * 0.5;
                let best = (lo_cut..hi_cut)
                    .min_by(|&a, &b| {
                        ((cuts[a] as f64 * hop) - mid)
                            .abs()
                            .total_cmp(&(((cuts[b] as f64 * hop) - mid).abs()))
                    })
                    .expect("non-empty cut range");
                kept_cuts.push(cuts[best]);
            }
        }
        kept_cuts.sort_unstable();
        kept_cuts.dedup();
        cuts = kept_cuts;
        let slices = cuts.len() + 1;
        let mut groups = Vec::with_capacity(slices);
        let mut index = 0_usize;
        for slice in 0..slices {
            let begin = index;
            while index < k {
                let movement_slice = cuts
                    .partition_point(|&cut| cut as f64 * hop <= medians[index])
                    .min(slices - 1);
                if movement_slice != slice {
                    break;
                }
                index += 1;
            }
            if index == begin {
                return None;
            }
            groups.push((begin, index));
        }
        if index != k {
            return None;
        }
        groups
    };
    let slices = cuts.len() + 1;
    if groups.len() != slices {
        return None;
    }

    // Score-frame boundaries between groups.
    let mut score_bounds = vec![0_usize; slices + 1];
    score_bounds[0] = 0;
    score_bounds[slices] = m;
    for slice in 1..slices {
        let movement = groups[slice].0;
        let time = starts[movement];
        let frame = ((time / hop).round().max(0.0) as usize).min(m.saturating_sub(1));
        if frame <= score_bounds[slice - 1] || frame >= m {
            return None;
        }
        score_bounds[slice] = frame;
    }

    // Audio-frame boundaries: cut midpoints (or the trimmed end).
    let mut audio_bounds = vec![0_usize; slices + 1];
    audio_bounds[slices] = n;
    for (index, &cut) in cuts.iter().enumerate() {
        if cut == 0 || cut >= n {
            return None;
        }
        audio_bounds[index + 1] = cut;
    }

    let mut segments = Vec::with_capacity(slices);
    let mut stitched = Vec::new();
    let mut cost_sum = 0.0_f64;
    let mut path_len = 0_usize;
    for slice in 0..slices {
        let score_start = score_bounds[slice];
        let score_end = score_bounds[slice + 1];
        if score_end <= score_start {
            return None;
        }
        let local_len = score_end - score_start;
        let bound_audio_start = audio_bounds[slice];
        let bound_audio_end = audio_bounds[slice + 1];
        let attack_index = attack_frames.partition_point(|&attack| attack < bound_audio_start);
        let audio_start = *attack_frames.get(attack_index)?;
        if audio_start >= bound_audio_end {
            return None;
        }
        let audio_end = bound_audio_end;
        let audio_slice = &audio[audio_start..audio_end];
        let energy_slice = &energies[audio_start..audio_end];
        let flags_slice = &attack_flags[audio_start..audio_end];
        let detail_slice = &detail_attack_flags[audio_start..audio_end];
        let score_slice = &score[score_start..score_end];
        let (group_start, group_end) = groups[slice];
        let mut local_onsets = vec![false; local_len];
        for (note, &movement) in notes.iter().zip(&note_movements) {
            if movement >= group_start && movement < group_end {
                let frame = frame_of(note.start_time, hop, m);
                let local = frame.saturating_sub(score_start).min(local_len - 1);
                local_onsets[local] = true;
            }
        }
        let local_warp = align_frames_to_score(
            audio_slice,
            energy_slice,
            flags_slice,
            detail_slice,
            score_slice,
            &local_onsets,
            peak_block,
            base_band,
            allow_empty_skip,
        )?;
        cost_sum += local_warp.mean_cost * local_warp.warp.len() as f64;
        path_len += local_warp.warp.len();
        let shifted: Vec<(usize, usize)> = local_warp
            .warp
            .iter()
            .map(|&(frame, score_frame)| (audio_start + frame, score_frame))
            .collect();
        let map = build_note_map(&shifted, local_len, hop);
        for &(frame, score_frame) in &local_warp.warp {
            stitched.push((audio_start + frame, score_start + score_frame));
        }
        segments.push(SegmentMap {
            score_start,
            score_end,
            map,
            end_audio_time: audio_end as f64 * hop,
        });
    }
    let mean_cost = if path_len > 0 {
        cost_sum / path_len as f64
    } else {
        1.0
    };
    Some(WarpFit {
        warp: stitched,
        mean_cost,
        segments: Some(segments),
    })
}

/// Onset-level timing repair: line up the data between guaranteed
/// matching points.
///
/// Shift competition re-judges each onset in isolation — does some
/// nearby placement of this onset fit the audio better than its
/// aligned one? — and keeps two kinds of trustworthy findings:
///
/// * **Locks** — onsets locally optimal at their aligned time (no
///   shift fits better) whose slice genuinely contains the onset's
///   content (fit clearly above the mix's average).
/// * **Corrections** — onsets whose aligned slice fits terribly but
///   some nearby placement clearly better, with a confident best
///   shift away from the search boundary; the shift δ is the onset's
///   true lag.
///
/// A piecewise-linear correction curve through those points (δ = 0 at
/// locks, δ = shift at corrections, keyed on score time) re-times
/// every note — including onsets too dilute in the mix to compete
/// reliably: the proven points bracket them, and between proven
/// points the only honest placement is interpolation. Chord members
/// share a score start, so chords move whole. The curve is applied to
/// the exported score→audio map too, so the scroll's playhead rides
/// the repaired clock.
///
/// The competition repeats on its own output: once neighbors settle
/// onto their content, onsets that previously tied or mis-ranked can
/// discriminate, and each round's corrections feed the next. Rounds
/// stop when nothing moves further. Returns the number of anchor
/// knots used (zero means "no trustworthy findings — raw alignment
/// kept").
fn refine_note_timing(
    aligned: &mut [AlignedNoteEvent],
    score_to_audio: &mut [f64],
    audio_frames: &[[f32; 12]],
    energies: &[f32],
    onset_strength: &[f32],
    hop: f64,
    smoothing_half_frames: usize,
    score_segments: &[f64],
    movement_starts: &[f64],
    competition: bool,
) -> usize {
    /// The first round runs on the raw warp, where competition noise
    /// is highest; later rounds run on a partly-repaired field and can
    /// afford a tighter correction threshold. Corrections in one round
    /// change the mix the next round hears (neighbors settle onto
    /// content, freeing their slices to discriminate), so rounds
    /// continue until a round corrects nothing.
    const ROUNDS: usize = 24;
    const FIRST_ROUND_MARGIN: f64 = 0.05;
    const LATER_ROUND_MARGIN: f64 = 0.03;

    let mut order: Vec<usize> = (0..aligned.len()).collect();
    order.sort_by(|&a, &b| {
        aligned[a]
            .score_start
            .partial_cmp(&aligned[b].score_start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut anchors = 0_usize;
    // Re-correction requires progress. A correction that repeats with
    // no fit improvement is the competition riding a plateau (periodic
    // accompaniment figures fit at every period, so the "best" shift
    // repeats or oscillates) or a clamp bounce — iterating it would
    // drift the onset arbitrarily far from the raw warp. So an onset
    // may be corrected again only when its base fit measurably improved
    // since its last correction: genuine convergence keeps improving;
    // plateau riders hold flat and are dropped to interpolation.
    let mut last_corrected_base: std::collections::HashMap<usize, f64> =
        std::collections::HashMap::new();
    const PROGRESS_EPS: f64 = 0.01;
    // Stage 1 (content competition) is kept for its unit coverage and
    // as a diagnostic path, but production alignment no longer runs it:
    // the onset-aware guided DTW plus stage 2 below already place
    // onsets on recorded attacks, and content competition would pull
    // them off those attacks toward easier-fitting sustains.
    let stage1_rounds = if competition { ROUNDS } else { 0 };
    for round in 0..stage1_rounds {
        let margin_threshold = if round == 0 {
            FIRST_ROUND_MARGIN
        } else {
            LATER_ROUND_MARGIN
        };
        let knots = competition_knots(
            aligned,
            audio_frames,
            hop,
            smoothing_half_frames,
            margin_threshold,
        );
        if knots.len() < 2 {
            break;
        }
        // Curve anchors: locks always (they are proven local optima);
        // corrections only from onsets still making measurable progress.
        let mut curve_knots: Vec<(f64, f64, f64)> = Vec::new();
        let mut corrections_this_round = 0_usize;
        for (member, score_start, delta, base) in &knots {
            if delta.abs() > 1e-9 {
                let improving = match last_corrected_base.get(member) {
                    Some(&previous) => *base > previous + PROGRESS_EPS,
                    None => true,
                };
                if !improving {
                    continue;
                }
                last_corrected_base.insert(*member, *base);
                corrections_this_round += 1;
            }
            curve_knots.push((*score_start, *delta, aligned[*member].audio_start));
        }
        let any_correction = corrections_this_round > 0;

        // Rhythm invariant before the curve: even proven-looking knots
        // must not compress a beat into an instant (see
        // `enforce_min_gaps`).
        enforce_min_gaps(&mut curve_knots);
        let curve: Vec<(f64, f64)> = curve_knots.iter().map(|&(s, d, _)| (s, d)).collect();

        // Re-time every note: correction at its own score start and
        // end (chord members share a start, so a chord moves whole;
        // ends ride the same curve so durations stretch honestly with
        // the local tempo).
        let correction_at = correction_curve(curve.clone());
        for note in aligned.iter_mut() {
            note.audio_start += correction_at(note.score_start);
            note.audio_end =
                (note.audio_end + correction_at(note.score_end)).max(note.audio_start + 0.05);
        }
        // Monotone in score order — the timeline is a function of
        // score time; consumers binary-search it.
        let mut last_start = 0.0_f64;
        for &index in &order {
            let note = &mut aligned[index];
            note.audio_start = note.audio_start.max(last_start);
            note.audio_end = note.audio_end.max(note.audio_start + 0.05);
            last_start = note.audio_start;
        }
        // The scroll's clock follows the same curve — one clock for
        // lights and playhead.
        if !score_to_audio.is_empty() {
            apply_correction_curve(score_to_audio, &curve, hop);
        }
        anchors += curve_knots.len();
        if !any_correction {
            // All locks, no movement — the field is stable.
            break;
        }
    }

    // Stage 2: attack assignment. Stage 1's competition reads
    // occupancy — a slice placed inside a sustain fits maximally
    // anywhere in it, so onsets can "lock" inside the sustain after
    // their attack, and the loudest attacks in the recording light
    // nothing. The audio's own attacks (chroma-flux peaks) are
    // guaranteed points: the recording demonstrably sounds there.
    // An order-preserving assignment of onset groups to attacks —
    // balanced against the content fit at the attack, so weak peaks
    // and content the transcription invented skip rather than drag —
    // pins the surviving onsets onto audible events.
    let attacks = audio_attacks_with_onsets(audio_frames, energies, onset_strength, hop);
    let attack_knots = assign_onsets_to_attacks(
        aligned,
        audio_frames,
        energies,
        hop,
        &attacks,
        movement_starts,
    );
    if attack_knots.len() >= 2 {
        // Absolute targets of the proven knots: (score time, audio time).
        let mut abs_knots: Vec<(f64, f64)> = attack_knots
            .iter()
            .filter_map(|&(score, delta)| {
                aligned
                    .iter()
                    .find(|note| (note.score_start - score).abs() <= 1e-9)
                    .map(|note| (score, note.audio_start + delta))
            })
            .collect();
        abs_knots.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        abs_knots.dedup_by(|a, b| (a.0 - b.0).abs() <= 1e-9);
        let correction_at = correction_curve(attack_knots.clone());
        // Near two proven attacks, the notated rhythm is the best
        // guard for an unproven onset between them: raw-warp offsets
        // are local (the DTW can compress a beat into the previous
        // chord's sustain), while linearly interpolating the proven
        // attack times keeps the skipped note in its true rhythmic
        // slot. Over long unproven stretches keep the raw warp, whose
        // global tempo/ritardando tracing is better than a straight
        // line.
        const ABS_INTERPOLATION_MAX_GAP_S: f64 = 4.0;
        let mapped = |score: f64, original: f64| -> f64 {
            absolute_attack_interpolation(score, &abs_knots, ABS_INTERPOLATION_MAX_GAP_S)
                .unwrap_or_else(|| original + correction_at(score))
        };
        for note in aligned.iter_mut() {
            let start = mapped(note.score_start, note.audio_start);
            let mut end = mapped(note.score_end, note.audio_end);
            // A movement's final note ends exactly on the next
            // movement's score start, but the recording may leave a
            // long pause before that movement begins. Interpolating
            // the end onto the next movement's first attack would
            // stretch the old final chord's light across the whole
            // silence; keep the pre-refine end (the segment's pause
            // cut) when the mapping would jump a long way for a note
            // that crosses a movement boundary.
            let crosses_boundary = movement_starts.iter().any(|&boundary| {
                note.score_start < boundary - 1e-6 && note.score_end >= boundary - 1e-6
            });
            if crosses_boundary && end - note.audio_end > 0.75 {
                end = note.audio_end;
            }
            note.audio_start = start;
            note.audio_end = end.max(start + 0.05);
        }
        let mut last_start = 0.0_f64;
        for &index in &order {
            let note = &mut aligned[index];
            note.audio_start = note.audio_start.max(last_start);
            note.audio_end = note.audio_end.max(note.audio_start + 0.05);
            last_start = note.audio_start;
        }
        if !score_to_audio.is_empty() {
            let mut last_value = 0.0_f64;
            for (frame, value) in score_to_audio.iter_mut().enumerate() {
                let score = frame as f64 * hop;
                let original = *value;
                let mapped = mapped(score, original).max(last_value);
                *value = mapped;
                last_value = mapped;
            }
        }
    }

    // Floating lights must not lead the recording through un-printed
    // material. A group the DP skipped (no attack in reach voices its
    // full pitch set — a melody bin held under the mix floor by the
    // accompaniment) rides the stage-1 curve; when that curve parks it
    // inside a stretch the recording demonstrably plays but the
    // transcription has nothing for — the intro's closing flourish,
    // played over the printed rest before a section line — the light
    // fires mid-flourish and the viewer sees the next section while
    // the last one still sounds. Two or more recording attacks strictly
    // between its position and the next group's onset mark such a
    // stretch (a single peak is an ordinary pickup; a run of them is
    // un-printed performance). Hold the group's light on the stretch's
    // LAST attack, where the recorded material hands over to the
    // printed next note — never early, at worst a fraction late.
    const GAP_MIN_ATTACKS: usize = 2;
    const GAP_COVER_EPS_S: f64 = 0.05;
    let total = audio_frames.len();
    if attacks.len() >= 2 {
        // Matched score starts, so skipped groups are recognized.
        let matched: std::collections::HashSet<u64> = attack_knots
            .iter()
            .map(|(score, _)| score.to_bits())
            .collect();
        // Score-order groups: (first member index in `order`, member
        // count, score start).
        let mut groups: Vec<(usize, usize, f64)> = Vec::new();
        for (position, &index) in order.iter().enumerate() {
            let start = aligned[index].score_start;
            match groups.last_mut() {
                Some((first, count, first_start)) if *first_start == start => {
                    *count += 1;
                }
                _ => groups.push((position, 1, start)),
            }
        }
        for gi in 0..groups.len() {
            let (first_position, count, score_start) = groups[gi];
            if matched.contains(&score_start.to_bits()) {
                continue;
            }
            let first_index = order[first_position];
            let position = aligned[first_index].audio_start;
            // Pin only when the position is PROVABLY wrong: the
            // group's own pitches absent where the curve parked it. A
            // group whose pitches do sound there (weakly, under the
            // mix — the lead-in eighth's G read 0.14 against the
            // floor 0.08) keeps the curve position: its printed spot
            // is between the neighbours' attacks and the stretch's
            // end would spread the printed pair across the whole
            // untranscribed run.
            let pcs: std::collections::HashSet<usize> = order
                [first_position..first_position + count]
                .iter()
                .map(|&i| usize::from(aligned[i].pitch % 12))
                .collect();
            let present_at = |t: f64, pc: usize| -> f64 {
                let frame = ((t / hop).round() as usize).min(total - 1);
                (frame.saturating_sub(2)..=(frame + 2).min(total - 1))
                    .map(|f| f64::from(audio_frames[f][pc]))
                    .fold(f64::MIN, f64::max)
            };
            let voiced_here = pcs.iter().all(|&pc| present_at(position, pc) >= 0.08);
            if voiced_here {
                continue;
            }
            // Floating: no transcribed window (any member of any other
            // group) sounds across the group's position. A window that
            // merely REACHES the position — a neighbor eighth matched a
            // late attack inside the same stretch and its notated
            // duration covers the position — does not vouch: the
            // stretch is untranscribed material, exactly what the
            // group must not lead. Only a real held note, sounding at
            // least half a second before the position and still
            // sounding, covers it.
            const GAP_HELD_LEAD_S: f64 = 0.5;
            let members: std::collections::HashSet<usize> = order
                [first_position..first_position + count]
                .iter()
                .copied()
                .collect();
            let covered = aligned.iter().enumerate().any(|(i, note)| {
                !members.contains(&i)
                    && note.audio_start <= position - GAP_HELD_LEAD_S
                    && note.audio_end > position + 0.05
            });
            if covered {
                continue;
            }
            let segment_of = |score_time: f64| -> usize {
                if score_segments.len() < 2 {
                    return 0;
                }
                let position =
                    score_segments.partition_point(|&bound| bound <= score_time + hop * 0.5);
                position.saturating_sub(1).min(score_segments.len() - 2)
            };
            let next_group = groups.get(gi + 1);
            // The un-printed-flourish rule is a within-movement rule.
            // At a movement boundary the next group's "onset" is the
            // next song (seconds away across a pause); the attacks
            // between here and there include the next song's own
            // strikes, and using the stretch's last attack would drag
            // a skipped final chord across the pause onto the next
            // movement's opening attack. Leave a segment's final group
            // on its own stage-1 position instead.
            if let Some(&(next_position, _, _)) = next_group {
                let next_start = aligned[order[next_position]].score_start;
                if segment_of(next_start) != segment_of(score_start) {
                    continue;
                }
            } else {
                continue;
            }
            let next_onset = groups
                .get(gi + 1)
                .map(|(next_position, _, _)| aligned[order[*next_position]].audio_start)
                .unwrap_or(f64::INFINITY);
            if next_onset - position < 0.2 {
                continue;
            }
            let ahead: Vec<f64> = attacks
                .iter()
                .copied()
                .filter(|attack| {
                    *attack > position + 2.0 * GAP_COVER_EPS_S && *attack < next_onset - 0.02
                })
                .collect();
            if ahead.len() < GAP_MIN_ATTACKS {
                continue;
            }
            // A group parked just before its own strike (silence/decay,
            // no attack near its position) is not sitting in an
            // unprinted flourish: if the first attack ahead already
            // voices the group's chord, that attack is the group's
            // onset, not the run's handover point. Without this, a
            // skipped chord before another chord's attack was pushed
            // onto the NEXT chord's last transient peak.
            let first_ahead = ahead[0];
            let first_voiced = {
                let frame = ((first_ahead / hop).round() as usize).min(total - 1);
                let presence = |pc: usize| -> f64 {
                    (frame.saturating_sub(2)..=(frame + 8).min(total - 1))
                        .map(|f| f64::from(audio_frames[f][pc]))
                        .fold(f64::MIN, f64::max)
                };
                if pcs.len() >= 3 {
                    let present = pcs.iter().filter(|&&pc| presence(pc) >= 0.08).count();
                    present + 1 >= pcs.len()
                } else {
                    pcs.iter().all(|&pc| presence(pc) >= 0.08)
                }
            };
            let attack_near_position = attacks
                .iter()
                .any(|&attack| (attack - position).abs() <= 0.15);
            let handover = if !attack_near_position && first_ahead - position <= 0.5 && first_voiced
            {
                first_ahead
            } else {
                ahead[ahead.len() - 1]
            };
            let shift = handover - position;
            for member in 0..count {
                let note = &mut aligned[order[first_position + member]];
                note.audio_start += shift;
                // The handover lights when the flourish yields to the
                // printed next note; its old window belonged to the
                // earlier position, so do not carry that tail past the
                // next onset (a parked light spilling seconds into the
                // next measure reads as a held note that isn't there).
                let shifted_end = (note.audio_end + shift).max(note.audio_start + 0.05);
                note.audio_end = shifted_end.min(next_onset.max(note.audio_start + 0.05));
            }
            // Neighbours that end at this group's score start were
            // sounding right up to it. Moving this group later without
            // extending their tails leaves a dark hole between the last
            // lit note and the handover while the recording still
            // performs (the QA reports the attacks inside it as
            // unaccompanied audio). Their ends follow the same new
            // onset, capped so a tail never spills past the next group.
            for note in aligned.iter_mut() {
                if (note.score_end - score_start).abs() <= 1e-6
                    && note.audio_start < position
                    && note.audio_end < handover
                    && note.audio_end >= position - 0.25
                {
                    note.audio_end = handover.min(next_onset.max(note.audio_start + 0.05));
                }
            }
        }
        // A matched onset can still be the run's transit, not the
        // note's strike. Inside the group's own window its own pitch
        // set can VANISH — the flourish moves on to other material —
        // and RETURN at a later, unclaimed attack: the strike the
        // print depicts. The intro's closing dyad matched the run's
        // D+E transit at 62.21 while its true strike sat at 62.80
        // (D read 0.94 at 62.21, 0.03 at 62.46, 0.85 at 62.80), so
        // the intro's last chord lit in the middle of the flourish
        // and the viewer saw the next section while the old one still
        // sounded. When the group's pitches are provably absent
        // somewhere inside its own window and return voiced at an
        // attack no other group claimed, the return is the onset.
        const DIP_RETURN_MIN_S: f64 = 0.3;
        const ABSENT_FLOOR: f64 = 0.08;
        let group_onsets: Vec<(usize, f64)> = groups
            .iter()
            .map(|(first_position, _, _)| {
                (
                    order[*first_position],
                    aligned[order[*first_position]].audio_start,
                )
            })
            .collect();
        for gi in 0..groups.len() {
            let (first_position, count, score_start) = groups[gi];
            // This pass repairs a *matched* onset that sat on a run's
            // transit instead of its strike. Skipped groups have no
            // matched attack and are already handled by the
            // floating-light rule above; letting this pass move one
            // onto a later attack stole a neighboring chord's strike
            // and left the skipped note's own F-chord sustain dark.
            if !matched.contains(&score_start.to_bits()) {
                continue;
            }
            let first_index = order[first_position];
            let onset = aligned[first_index].audio_start;
            let members: std::collections::HashSet<usize> = order
                [first_position..first_position + count]
                .iter()
                .copied()
                .collect();
            let pcs: std::collections::HashSet<usize> = members
                .iter()
                .map(|&i| usize::from(aligned[i].pitch % 12))
                .collect();
            let end = members
                .iter()
                .map(|&i| aligned[i].audio_end)
                .fold(onset, f64::max);
            let next_onset = group_onsets
                .get(gi + 1)
                .map(|(_, t)| *t)
                .unwrap_or(f64::INFINITY);
            // The handover shape only: the group's window must END
            // where the next group begins. A chord whose window runs
            // on past the next group's onset is an inner voice holding
            // under later events — its matched onset is its strike and
            // a later same-pitch re-strike inside the window is just
            // the accompaniment (the 34.24s chord: matched ±0.08s to
            // its attack, window 2.3s long, decays, and an
            // untranscribed re-strike of its pitches returns at +0.6s
            // — pinning that to the re-strike broke a verified
            // timing).
            if end > next_onset + 0.15 {
                continue;
            }
            let window_end = end.min(next_onset) - 0.02;
            if window_end - onset < DIP_RETURN_MIN_S + 0.15 {
                continue;
            }
            let present_at = |t: f64, pc: usize| -> f64 {
                let frame = ((t / hop).round() as usize).min(total - 1);
                (frame.saturating_sub(2)..=(frame + 2).min(total - 1))
                    .map(|f| f64::from(audio_frames[f][pc]))
                    .fold(f64::MIN, f64::max)
            };
            let voiced_at = |t: f64| pcs.iter().all(|&pc| present_at(t, pc) >= ABSENT_FLOOR);
            // A confident re-strike: EVERY pitch of the group clearly
            // sounding. A weak return is the next chord's onset
            // transient smearing a bin back over the floor (the
            // 33.36s chord's D read 0.24 at 34.93 — transient), not
            // the note returning.
            let strong_at = |t: f64| pcs.iter().all(|&pc| present_at(t, pc) >= 0.5);
            let in_window: Vec<f64> = attacks
                .iter()
                .copied()
                .filter(|&attack| attack > onset + 0.15 && attack < window_end)
                .collect();
            // The last attack inside the window where the group's own
            // pitches are provably absent.
            let dip_t = in_window.iter().copied().filter(|&a| !voiced_at(a)).last();
            let dip_t = match dip_t {
                Some(t) if t - onset >= DIP_RETURN_MIN_S => t,
                _ => continue,
            };
            // The first attack after the dip where the pitches return,
            // unclaimed by any other group's onset.
            // The first attack after the dip where the pitches return
            // STRONGLY, unclaimed by any other group's onset.
            let return_t = in_window
                .iter()
                .copied()
                .filter(|&attack| {
                    attack > dip_t
                        && strong_at(attack)
                        && !group_onsets.iter().any(|(other_first, other_onset)| {
                            *other_first != first_index && (*other_onset - attack).abs() <= 0.06
                        })
                })
                .find(|&attack| attack < window_end);
            if let Some(return_t) = return_t {
                let shift = return_t - onset;
                for member in 0..count {
                    let note = &mut aligned[order[first_position + member]];
                    note.audio_start += shift;
                    let shifted_end = (note.audio_end + shift).max(note.audio_start + 0.05);
                    note.audio_end = shifted_end.min(next_onset.max(note.audio_start + 0.05));
                }
                continue;
            }
            // Whole-chord transit: the attack-list rule above needs
            // an unvoiced attack after the last dip; a dense flourish
            // can hide the return before a later decay dip, and its
            // global flux floor misses soft run peaks. A multi-pitch
            // chord whose matched onset is not confidently sounding
            // (every pitch's ±2-frame mean below 0.5 — the mean
            // smooths frame alternation without letting a one-frame
            // spike count as a strike), whose whole pitch set is
            // simultaneously absent inside its own window, and which
            // then sounds every pitch strongly at an unclaimed time
            // cannot be sitting on its real strike. The boundary-2
            // dyad matched the run's transit at 65.34 and truly
            // strikes at 66.91. Single-pitch dips are decay/re-strike
            // coincidences and stay on their attacked onset; a chord
            // already sounding at its matched onset is not a transit.
            if pcs.len() < 2 {
                continue;
            }
            let onset_frame = ((onset / hop).round() as usize).min(total - 1);
            let onset_weak = pcs.iter().all(|&pc| {
                let lo = onset_frame.saturating_sub(2);
                let hi = (onset_frame + 2).min(total - 1);
                let mean = (lo..=hi)
                    .map(|f| f64::from(audio_frames[f][pc]))
                    .sum::<f64>()
                    / (hi - lo + 1) as f64;
                mean < 0.5
            });
            if !onset_weak {
                continue;
            }
            let lo_frame = (((onset + 0.15) / hop).ceil() as usize).min(total - 1);
            let hi_frame = ((window_end / hop).round() as usize).min(total - 1);
            let mut dipped = false;
            let mut chord_return = None;
            for frame in lo_frame..=hi_frame {
                let t = frame as f64 * hop;
                if pcs.iter().all(|&pc| present_at(t, pc) < ABSENT_FLOOR) {
                    dipped = true;
                }
                if dipped
                    && t - onset >= DIP_RETURN_MIN_S
                    && pcs.iter().all(|&pc| present_at(t, pc) >= 0.5)
                {
                    if !group_onsets.iter().any(|(other_first, other_onset)| {
                        *other_first != first_index && (*other_onset - t).abs() <= 0.06
                    }) {
                        chord_return = Some(t);
                    }
                    break;
                }
            }
            if let Some(return_t) = chord_return {
                let shift = return_t - onset;
                for member in 0..count {
                    let note = &mut aligned[order[first_position + member]];
                    note.audio_start += shift;
                    let shifted_end = (note.audio_end + shift).max(note.audio_start + 0.05);
                    note.audio_end = shifted_end.min(next_onset.max(note.audio_start + 0.05));
                }
            }
        }
        // A movement's final chord can sit parked on a decaying earlier
        // harmony: the broadband onset detector still fires as the old
        // note's partials fade, and the chord's pitch classes are already
        // ringing there, so attack assignment matches that spurious peak
        // even though the real final chord is struck later inside its own
        // printed window (after a fermata/breath). When the movement-
        // final group's current onset lies in a decay and an unclaimed
        // later attack inside its window voices the whole chord with a
        // real salience rise, move the group there and re-time its score-
        // map stretch so the scroll follows.
        for gi in 0..groups.len() {
            let (first_position, count, score_start) = groups[gi];
            let movement_final = match groups.get(gi + 1) {
                Some((_, _, next_score)) => movement_starts
                    .iter()
                    .copied()
                    .find(|&m| m > score_start + 1e-6)
                    .is_some_and(|boundary| *next_score >= boundary - 1e-6),
                None => true,
            };
            if !movement_final || energies.is_empty() {
                continue;
            }
            let first_index = order[first_position];
            let onset = aligned[first_index].audio_start;
            let members: Vec<usize> = order[first_position..first_position + count].to_vec();
            let mut pcs: Vec<usize> = members
                .iter()
                .map(|&i| usize::from(aligned[i].pitch % 12))
                .collect();
            pcs.sort_unstable();
            pcs.dedup();
            let end = members
                .iter()
                .map(|&i| aligned[i].audio_end)
                .fold(onset, f64::max);
            let next_onset = groups
                .get(gi + 1)
                .map(|(next_position, _, _)| aligned[order[*next_position]].audio_start)
                .unwrap_or(f64::INFINITY);
            let window_end = end.min(next_onset) - 0.02;
            if window_end - onset < DIP_RETURN_MIN_S + 0.15 {
                continue;
            }
            let energy_len = energies.len();
            let peak_in = |from: f64, to: f64| -> f32 {
                let a = ((from / hop).floor().max(0.0) as usize).min(energy_len - 1);
                let b = ((to / hop).floor().max(0.0) as usize).min(energy_len - 1);
                if a > b {
                    return 0.0;
                }
                energies[a..=b].iter().copied().fold(0.0_f32, f32::max)
            };
            let now_energy = peak_in(onset, onset);
            let before_energy = peak_in(onset - 0.35, onset - 0.05);
            if before_energy <= now_energy * 1.5 {
                continue;
            }
            let present_at = |t: f64, pc: usize| -> f64 {
                let frame = ((t / hop).round() as usize).min(total - 1);
                (frame.saturating_sub(2)..=(frame + 2).min(total - 1))
                    .map(|f| f64::from(audio_frames[f][pc]))
                    .fold(f64::MIN, f64::max)
            };
            let chord_strong = |t: f64| pcs.iter().all(|&pc| present_at(t, pc) >= 0.5);
            let mut return_t = None;
            for &attack_t in attacks.iter() {
                if attack_t <= onset + 0.15 || attack_t >= window_end {
                    continue;
                }
                if !chord_strong(attack_t) {
                    continue;
                }
                let pre = peak_in(attack_t - 0.25, attack_t - 0.03);
                let post = peak_in(attack_t, attack_t + 0.08);
                if post <= pre * 1.5 || post <= now_energy * 1.1 {
                    continue;
                }
                if group_onsets.iter().any(|&(other_first, other_onset)| {
                    other_first != first_index && (other_onset - attack_t).abs() <= 0.06
                }) {
                    continue;
                }
                return_t = Some(attack_t);
                break;
            }
            let Some(return_t) = return_t else {
                continue;
            };
            let shift = return_t - onset;
            for &i in &members {
                aligned[i].audio_start += shift;
                let shifted_end =
                    (aligned[i].audio_end + shift).max(aligned[i].audio_start + 0.05);
                aligned[i].audio_end = if next_onset.is_finite() {
                    shifted_end.min(next_onset.max(aligned[i].audio_start + 0.05))
                } else {
                    shifted_end
                };
            }
            if let Some((_, _, next_score)) = groups.get(gi + 1).copied() {
                if !score_to_audio.is_empty() && next_score > score_start + 1e-6 {
                    let start_frame = ((score_start / hop).ceil().max(0.0) as usize)
                        .min(score_to_audio.len());
                    let end_frame = ((next_score / hop).floor().max(0.0) as usize)
                        .min(score_to_audio.len().saturating_sub(1));
                    if start_frame <= end_frame {
                        let target_end = score_to_audio[end_frame];
                        for frame in start_frame..=end_frame {
                            let score = frame as f64 * hop;
                            let weight =
                                ((score - score_start) / (next_score - score_start)).clamp(0.0, 1.0);
                            score_to_audio[frame] = return_t + (target_end - return_t) * weight;
                        }
                    }
                }
            }
        }
        // Restore score-order monotonicity after the pins.
        let mut last_start = 0.0_f64;
        for &index in &order {
            let note = &mut aligned[index];
            note.audio_start = note.audio_start.max(last_start);
            note.audio_end = note.audio_end.max(note.audio_start + 0.05);
            last_start = note.audio_start;
        }
    }

    // Confidence belongs to the note's proven neighborhood: recompute
    // at the refined position (±3 frames, as the initial pass did).
    let total = audio_frames.len();
    for note in aligned.iter_mut() {
        let mid = ((note.audio_start + note.audio_end) * 0.5 / hop)
            .round()
            .clamp(0.0, (total - 1) as f64) as usize;
        let pattern = note_chroma_pattern(note.pitch);
        let confidence = (0..=6_usize)
            .map(|offset| {
                let frame = (mid + offset).saturating_sub(3).min(total - 1);
                1.0 - cosine_cost(&audio_frames[frame], &pattern)
            })
            .fold(0.0_f64, f64::max);
        note.confidence = confidence as f32;
    }

    anchors
}

/// Window healing: held chords the warp teleported over get honest
/// durations.
///
/// Where the recording plays florid material the printed score
/// doesn't have — an ad-lib run into the finale, a rolled final
/// chord — matching pressure at the surrounding held chords is so
/// weak the warp path freezes the audio clock across their whole
/// score extent and teleports past it (its endpoint constraint then
/// crawls the leftover fraction of a second). The note map goes flat,
/// `audio_time_at(score_end)` lands on `audio_time_at(score_start)`,
/// and a chord that sounds for seconds collapses to a zero-length
/// window — technically lit for the 3-frame visibility floor, but a
/// 0.1 s flash the viewer reads as a skipped note.
///
/// The healed duration is the note's score extent at the local tempo
/// of the repaired score→audio map — the same clock the playhead
/// rides — clamped by the next attack in the same track (a chord
/// sustains until its own hand moves on) and by the audio's end.
/// Starts never move: the map, and so the scroll and playhead, are
/// untouched; only when a highlight stops sounding changes.
///
/// Returns the number of windows healed.
fn heal_collapsed_windows(
    aligned: &mut [AlignedNoteEvent],
    score_to_audio: &[f64],
    hop: f64,
    audio_duration: f64,
    segment_bounds: &[usize],
) -> usize {
    /// A window must be collapsed below this fraction of its expected
    /// duration to heal — healthy short notes (staccato, repeated
    /// 16ths) sit well above it and are never touched.
    const COLLAPSED_FRACTION: f64 = 0.35;
    /// Don't bother healing expectations below this: a teleported
    /// 16th's honest duration is a blink anyway.
    const MIN_EXPECTED: f64 = 0.15;
    /// Sample half-widths (score seconds) for measuring the local
    /// tempo, widening until the map shows a measurable slope — a
    /// teleport victim's own neighborhood is flat by definition, so
    /// the slope has to come from the surrounding honest stretches.
    const SLOPE_HALF_WIDTHS: [f64; 4] = [0.5, 1.0, 2.0, 4.0];
    /// Slopes at or below this read as flat.
    const MIN_SLOPE: f64 = 0.05;

    // Local tempo: (audio seconds) per (score second) around a score
    // time, from the map. Falls back to the global ratio when even a
    // 4-second window reads flat (a whole-score teleport cannot
    // happen — the warp is slope-constrained — so this is paranoia).
    let score_duration = score_to_audio.len() as f64 * hop;
    let global_slope = (audio_duration / score_duration).max(0.01);
    // `score_to_audio` jumps at every inter-movement pause (the exported
    // map carries the next movement's start for the boundary frame), so
    // a slope window must never straddle a segment boundary or a one-
    // second note at a movement end looks like a 6 s/s teleport and gets
    // its light stretched through the pause. Clamp the window's sampled
    // frames to the score segment that owns the note.
    let local_slope = |score_time: f64| -> f64 {
        let (seg_lo, seg_hi) = if segment_bounds.len() >= 2 {
            let index = segment_bounds
                .partition_point(|&bound| bound as f64 * hop <= score_time + 1e-9)
                .saturating_sub(1)
                .min(segment_bounds.len() - 2);
            let lo = segment_bounds[index];
            let hi = segment_bounds[index + 1].saturating_sub(1).max(lo);
            (lo, hi)
        } else {
            (0, score_to_audio.len().saturating_sub(1))
        };
        for &half in &SLOPE_HALF_WIDTHS {
            let (a, b) = (score_time - half, score_time + half);
            let fa = frame_of(a.max(0.0), hop, score_to_audio.len()).clamp(seg_lo, seg_hi);
            let fb = frame_of(b, hop, score_to_audio.len()).clamp(seg_lo, seg_hi);
            if fb > fa {
                let span = (fb - fa) as f64 * hop;
                if span > 0.0 {
                    let slope = (score_to_audio[fb] - score_to_audio[fa]) / span;
                    if slope > MIN_SLOPE {
                        return slope;
                    }
                }
            }
        }
        global_slope
    };

    // The next attack in each note's own track, in score order — a
    // healed chord may sustain over other tracks' attacks, but ends
    // when its own hand strikes again.
    let mut order: Vec<usize> = (0..aligned.len()).collect();
    order.sort_by(|&a, &b| {
        aligned[a]
            .score_start
            .partial_cmp(&aligned[b].score_start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut next_attack = vec![None; aligned.len()];
    for pair in order.windows(2) {
        let (i, j) = (pair[0], pair[1]);
        if aligned[i].track == aligned[j].track {
            next_attack[i] = Some(aligned[j].audio_start);
        }
    }
    // A note whose printed end lands at or before the next score group's
    // onset must stay dark once that group sounds — a treble chord's last
    // member has no later note in its own track, so the same-track clamp
    // alone let a collapsed-duration estimate hold it across the next
    // chord for seconds.
    let mut next_group_onset = vec![None; aligned.len()];
    let mut group_start = 0usize;
    while group_start < order.len() {
        let mut group_end = group_start + 1;
        while group_end < order.len()
            && aligned[order[group_end]].score_start == aligned[order[group_start]].score_start
        {
            group_end += 1;
        }
        if group_end < order.len() {
            let next_score = aligned[order[group_end]].score_start;
            let next_audio = aligned[order[group_end]].audio_start;
            for &index in &order[group_start..group_end] {
                if aligned[index].score_end <= next_score + 1e-6 {
                    next_group_onset[index] = Some(next_audio);
                }
            }
        }
        group_start = group_end;
    }

    let mut healed = 0_usize;
    for index in 0..aligned.len() {
        let note = &aligned[index];
        let extent = (note.score_end - note.score_start).max(0.0);
        if extent <= 0.0 {
            continue;
        }
        let expected = extent * local_slope((note.score_start + note.score_end) * 0.5);
        if expected < MIN_EXPECTED {
            continue;
        }
        let window = note.audio_end - note.audio_start;
        if window >= expected * COLLAPSED_FRACTION {
            continue;
        }
        let next_onset_limit = next_group_onset[index].unwrap_or(f64::INFINITY);
        let healed_end = (note.audio_start + expected)
            .min(
                next_attack[index]
                    .unwrap_or(audio_duration)
                    .max(note.audio_start),
            )
            .min(next_onset_limit.max(note.audio_start))
            .min(audio_duration.max(note.audio_start));
        if healed_end > note.audio_end {
            aligned[index].audio_end = healed_end;
            healed += 1;
        }
    }
    healed
}

/// One competition round: shift competition over the current aligned
/// positions, yielding anchor knots `(score_start, correction)` —
/// locks carry δ = 0, corrections carry their proven shift.
fn competition_knots(
    aligned: &[AlignedNoteEvent],
    audio_frames: &[[f32; 12]],
    hop: f64,
    smoothing_half_frames: usize,
    misalign_margin: f64,
) -> Vec<(usize, f64, f64, f64)> {
    /// Shift grid: every 4 hops (≈43 ms) out to ±12 steps (≈±0.5 s).
    /// Sized to the errors the slope-constrained warp can still make:
    /// its step set caps local tempo at 2×, so gross crams (the
    /// measures-into-a-second failures this stage once repaired) are
    /// impossible at the source, and what remains is sub-second local
    /// jitter. A wider reach lets a neighboring chord's rolled attack —
    /// often containing the very pitch this onset needs — attract the
    /// onset from over a second away, which is how melody re-entries
    /// of a held chord's note got dragged back onto the chord.
    const SHIFT_STEP: usize = 4;
    const SHIFT_REACH: i32 = 16;
    /// No shift meaningfully beats the aligned placement → lock. Ties
    /// within a frame-step or two are the sustained-tone plateau, not
    /// evidence against the aligned time.
    const LOCK_EPS: f64 = 0.02;
    /// Scores within this of the best form one plateau (same content
    /// coverage); the plateau's earliest candidate is the true start.
    const TIE_EPS: f64 = 0.02;
    /// Slices shorter than this cannot compete (a 60 ms window of a
    /// dense mix ranks noise).
    const MIN_SLICE_FRAMES: usize = 6;
    /// Below this many notes there is nothing to bracket.
    const MIN_NOTES: usize = 4;
    /// Weight of the attack bonus against content fit: a real attack
    /// (bonus ~1) outweighs typical sustain-vs-attack content
    /// differences (~0.15) but not gross content mismatches.
    const ATTACK_WEIGHT: f64 = 0.45;
    /// A lock additionally requires sitting on an audible attack —
    /// a content-optimal placement inside a sustain is stage 2's
    /// business (the attack DP), not a proven point.
    const LOCK_BONUS_MIN: f64 = 0.6;

    if aligned.len() < MIN_NOTES || audio_frames.len() < 2 * MIN_SLICE_FRAMES {
        return Vec::new();
    }
    let total = audio_frames.len();

    // Unit-normalized views; cosine comparisons only care about
    // direction (the mix's loudness contour must not bias fit).
    let audio: Vec<[f32; 12]> = audio_frames.iter().map(unit).collect();
    let synth_notes: Vec<NoteEvent> = aligned
        .iter()
        .map(|n| NoteEvent {
            pitch: n.pitch,
            start_time: n.audio_start,
            end_time: n.audio_end,
            velocity: n.velocity,
            track: n.track,
            instrument: None,
        })
        .collect();
    let mut synth = synthesized_score_chroma(&synth_notes, hop, total);
    box_smooth(&mut synth, smoothing_half_frames);
    let synth: Vec<[f32; 12]> = synth.iter().map(unit).collect();
    let cos = |a: &[f32; 12], b: &[f32; 12]| -> f64 {
        a.iter().zip(b).map(|(x, y)| f64::from(x * y)).sum::<f64>()
    };
    let frame_of = |t: f64| -> usize { ((t / hop).round() as usize).min(total.saturating_sub(1)) };

    // Onsets in score order; members (chord notes) share one score
    // start and move as one.
    let mut order: Vec<usize> = (0..aligned.len()).collect();
    order.sort_by(|&a, &b| {
        aligned[a]
            .score_start
            .partial_cmp(&aligned[b].score_start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut onsets: Vec<(f64, Vec<usize>)> = Vec::new();
    for &index in &order {
        match onsets.last_mut() {
            Some((start, members)) if aligned[index].score_start == *start => {
                members.push(index);
            }
            _ => onsets.push((aligned[index].score_start, vec![index])),
        }
    }

    // Slice bounds: the onset's own duration (clamped to a usable
    // frame count). The onset's length is what discriminates: a
    // candidate window as long as the note itself slides off into
    // silence once it passes the note's true extent, pinning the
    // placement — a gap-to-next-onset window instead ties at many
    // offsets inside a sustained tone, and collapses entirely when the
    // warp displaced the onset past its neighbor.
    const MIN_SLICE: f64 = 0.15;
    const MAX_SLICE: f64 = 1.0;
    let slices: Vec<(f64, f64)> = onsets
        .iter()
        .map(|(_, members)| {
            let note = &aligned[members[0]];
            let length = (note.audio_end - note.audio_start).clamp(MIN_SLICE, MAX_SLICE);
            (note.audio_start, note.audio_start + length)
        })
        .collect();

    // Fit of one candidate placement: mean cosine between the audio
    // window starting at `start` and the synth window at the onset's
    // aligned position, over the onset's own slice length. The synth
    // stays fixed, so the rest of the mix dilutes every candidate
    // equally and only the relative ranking carries signal.
    // Attack bonus rides the content fit: a candidate sitting on an
    // audible attack scores higher than the same content in the
    // sustain after it — occupancy alone prefers sustains, which is
    // how onsets "locked" just past their attacks.
    let flux = chroma_flux(audio_frames);
    let flux_median = {
        let mut sorted = flux.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        sorted[sorted.len() / 2]
    };
    let score_at = |start: f64, onset: usize| -> f64 {
        let (base_t, next_t) = slices[onset];
        let len = frame_of(next_t).saturating_sub(frame_of(base_t)).max(1);
        let f0 = frame_of(start);
        let synth_f0 = frame_of(base_t);
        let window = len.min(total.saturating_sub(f0)).max(1);
        let content = (0..window)
            .map(|k| cos(&audio[f0 + k], &synth[synth_f0 + k]))
            .sum::<f64>()
            / window as f64;
        content + ATTACK_WEIGHT * attack_bonus(&flux, flux_median, f0)
    };

    let shifts: Vec<f64> = (-SHIFT_REACH..=SHIFT_REACH)
        .filter(|&s| s != 0)
        .map(|s| s as f64 * SHIFT_STEP as f64 * hop)
        .collect();
    let boundary = SHIFT_REACH as f64 * SHIFT_STEP as f64 * hop - 1.5 * hop;

    // Pitch-presence admissibility: a placement (candidate or current)
    // only competes if every member's pitch class actually sounds there
    // (unit-normalized bin, max over ±2 frames — starts quantize).
    // Content + attack fit cannot veto the pickup's C ring as the
    // downbeat chord's home — the ring carries the chord's C member and
    // a real flux peak — but the ring has no F, A, or F#: per-note
    // presence is the ground truth that does.
    const PRESENCE_MIN: f64 = 0.15;
    let present = |members: &[usize], frame: usize| -> bool {
        members.iter().all(|&m| {
            let pc = (aligned[m].pitch % 12) as usize;
            let lo = frame.saturating_sub(2);
            let hi = (frame + 2).min(total - 1);
            (lo..=hi).any(|f| f64::from(audio[f][pc]) >= PRESENCE_MIN)
        })
    };

    // Competition: (base fit, margin over best shift, best shift,
    // slice usable).
    let mut competition: Vec<(f64, f64, f64, bool)> = Vec::with_capacity(onsets.len());
    for (k, &(t0, t1)) in slices.iter().take(onsets.len()).enumerate() {
        if frame_of(t1).saturating_sub(frame_of(t0)) < MIN_SLICE_FRAMES {
            competition.push((0.0, 0.0, 0.0, false));
            continue;
        }
        // An inadmissible current placement can neither lock nor set
        // the bar: base 0 sends the margin negative (correction
        // eligible) while `shifted` (= best admissible candidate's
        // score) still carries a real fit for the floor check.
        let base = if present(&onsets[k].1, frame_of(t0)) {
            score_at(t0, k)
        } else {
            0.0
        };
        // Shifts iterate ascending; within the near-maximal plateau
        // the earliest candidate wins: any earlier window loses
        // coverage (silence begins), so the plateau's left edge IS the
        // content's start — the tie-break pins sustained tones that a
        // bare max leaves anywhere.
        let mut best_other = f64::MIN;
        let mut best_delta = 0.0;
        for &delta in &shifts {
            let candidate = t0 + delta;
            if candidate < 0.0 || frame_of(candidate) >= total {
                continue;
            }
            if !present(&onsets[k].1, frame_of(candidate)) {
                continue;
            }
            let score = score_at(candidate, k);
            if best_other == f64::MIN || score > best_other + TIE_EPS {
                best_other = score;
                best_delta = delta;
            }
        }
        competition.push((base, base - best_other, best_delta, true));
    }

    // Trustworthy-fit floor: relative to this recording's mix AND this
    // transcription's pitch mix — per-pitch pattern-match quality
    // varies widely (a pitch whose harmonic model matches the
    // recording's voicing fits near 1; another sits near 0.5 even on
    // pure content), so no single absolute floor serves both. The
    // median base sets the scale (the mean would be dragged around by
    // the displaced onsets this pass exists to find); a slice well
    // below it carries too little of the onset's own content for the
    // competition to mean anything — such onsets interpolate, they
    // never anchor.
    let mut measured: Vec<f64> = competition.iter().filter(|c| c.3).map(|c| c.0).collect();
    if measured.len() < 2 {
        return Vec::new();
    }
    measured.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = measured.len() / 2;
    let median = if measured.len() % 2 == 1 {
        measured[mid]
    } else {
        (measured[mid - 1] + measured[mid]) * 0.5
    };
    let fit_min = 0.35_f64.max(median * 0.6).min(0.65);

    // Collapsed clusters: consecutive onsets squeezed onto one audio
    // spot by the warp (or by the monotone clamp after an earlier
    // round). Their members chase the same content instance
    // individually — each finds a "best" shift, each correction
    // collides with a neighbor's clamp, and the cluster freezes
    // lit-together at the wrong spot. A cluster instead carries ONE
    // consensus verdict: the members share the audio spot, so they
    // share the shift, moving as the chord the audio actually plays.
    // (Members keep emitting individual knots only when no cluster
    // forms.) Indexed by onset position k.
    let mut knots: Vec<(usize, f64, f64, f64)> = Vec::new();
    const CLUSTER_GAP: f64 = 3.0; // hops: same spot for a listener
    let mut clustered: Vec<bool> = vec![false; onsets.len()];
    let mut k = 0;
    while k < onsets.len() {
        let mut last = k;
        while last + 1 < onsets.len()
            && (aligned[onsets[last + 1].1[0]].audio_start - aligned[onsets[k].1[0]].audio_start)
                .abs()
                < CLUSTER_GAP * hop
        {
            last += 1;
        }
        if last > k {
            clustered[k..=last].fill(true);
            let usable_members: Vec<usize> = (k..=last).filter(|&m| competition[m].3).collect();
            if usable_members.len() >= 2 {
                let mut deltas: Vec<f64> =
                    usable_members.iter().map(|&m| competition[m].2).collect();
                deltas.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let median_delta = deltas[deltas.len() / 2];
                let mut margins: Vec<f64> =
                    usable_members.iter().map(|&m| competition[m].1).collect();
                margins.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let median_margin = margins[margins.len() / 2];
                let base = usable_members
                    .iter()
                    .map(|&m| competition[m].0)
                    .fold(f64::MIN, f64::max);
                let shifted = usable_members
                    .iter()
                    .map(|&m| competition[m].0 - competition[m].1)
                    .fold(f64::MIN, f64::max);
                if base >= fit_min && median_margin >= -LOCK_EPS {
                    knots.push((onsets[k].1[0], onsets[k].0, 0.0, base));
                } else if median_margin <= -misalign_margin
                    && shifted >= fit_min
                    && median_delta.abs() <= boundary
                {
                    knots.push((onsets[k].1[0], onsets[k].0, median_delta, shifted));
                }
            }
            k = last + 1;
        } else {
            k += 1;
        }
    }

    // Anchor knots from the trustworthy findings. The fit floor moves
    // with the verdict: a lock trusts the *aligned* placement (it must
    // genuinely contain the content); a correction trusts the *shifted*
    // placement — the aligned one fits terribly, which is itself the
    // evidence of displacement. Each knot carries its onset's first
    // member index and base fit so the caller can enforce progress.
    for (k, (score_start, members)) in onsets.iter().enumerate() {
        if clustered[k] {
            continue;
        }
        let (base, margin, delta, usable) = competition[k];
        if !usable {
            continue;
        }
        let (t0, _) = slices[k];
        let on_attack = attack_bonus(&flux, flux_median, frame_of(t0)) >= LOCK_BONUS_MIN;
        if base >= fit_min && margin >= -LOCK_EPS && on_attack {
            knots.push((members[0], *score_start, 0.0, base));
        } else if base - margin >= fit_min && margin <= -misalign_margin && delta.abs() <= boundary
        {
            knots.push((members[0], *score_start, delta, base));
        }
    }
    if knots.len() < 2 {
        // Too few proven points to interpolate between — the raw
        // alignment beats a guess built on one anchor.
        return Vec::new();
    }
    knots.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    knots.dedup_by(|a, b| (a.1 - b.1).abs() < 1e-12);
    knots
}

/// Chroma flux: frame-to-frame change magnitude per frame (frame 0 is
/// 0). The audio's attack signal — occupancy chroma fits best inside
/// sustains, so content fit alone cannot tell an attack from the
/// sustain after it; the flux can. Public for diagnostics: the probe's
/// flux dump must share the detector's flux and floor computation so
/// its marks mean what the detector acted on.
pub fn chroma_flux(audio_frames: &[[f32; 12]]) -> Vec<f64> {
    let mut flux = vec![0.0; audio_frames.len()];
    for f in 1..audio_frames.len() {
        let (a, b) = (&audio_frames[f - 1], &audio_frames[f]);
        flux[f] = a
            .iter()
            .zip(b)
            .map(|(x, y)| ((*y - *x) as f64).powi(2))
            .sum::<f64>()
            .sqrt();
    }
    flux
}

/// Attack bonus for a frame, 0..1: the flux around there relative to
/// the piece's median, saturated at 3×. The max over a ±5-frame
/// window — an attack spans several frames of decay and onset starts
/// quantize to ±2 frames, so a one-step shift (4 frames) must not
/// change the bonus; only real displacement (≥ 0.2 s) should.
fn attack_bonus(flux: &[f64], median: f64, frame: usize) -> f64 {
    if median <= 0.0 {
        return 0.0;
    }
    let lo = frame.saturating_sub(5);
    let hi = (frame + 5).min(flux.len() - 1);
    let peak = flux[lo..=hi].iter().fold(f64::MIN, |m, &v| m.max(v));
    (peak / (3.0 * median)).min(1.0)
}

/// Last audio frame that carries a played attack.
///
/// A performance can keep sounding after its last note — a piano's
/// final chord rings, a hall hums, applause starts. The file's last
/// frame is then not the performance's last moment, and pinning the
/// warp to it stretches the final measures over that tail. A played
/// note is a rise in pitched salience; a decaying or noisy tail only
/// falls (or churns below the audibility floor), so the last rise
/// above -60 dB of the loudest salience is the last note.
fn last_attack_frame(frames: &[[f32; 12]], energies: &[f32]) -> Option<usize> {
    if frames.len() < 8 || energies.len() != frames.len() {
        return None;
    }
    // A played attack is a rise in pitched salience. Log energy makes
    // the threshold a ratio, so a soft final note in a quiet passage
    // counts as much as a loud one in a climax; the salience floor
    // then keeps room tone and a decaying sustain out.
    let log_energy: Vec<f64> = energies
        .iter()
        .map(|energy| (f64::from(*energy) + 1e-9).ln())
        .collect();
    let mut rise = vec![0.0_f64; frames.len()];
    for i in 1..log_energy.len() {
        rise[i] = log_energy[i] - log_energy[i - 1];
    }
    // Smooth over the chroma window's own smear (five hops, ~50 ms).
    let mut smooth = vec![0.0_f64; rise.len()];
    for (i, value) in smooth.iter_mut().enumerate() {
        let lo = i.saturating_sub(2);
        let hi = (i + 2).min(rise.len() - 1);
        *value = rise[lo..=hi].iter().sum::<f64>() / (hi - lo + 1) as f64;
    }
    let peak_energy = energies.iter().copied().fold(0.0_f32, f32::max);
    // -60 dB of the loudest salience is still audible; below that a
    // tail is room tone.
    let energy_floor = peak_energy * 0.001;
    // +16% in one analysis window separates a note onset from the
    // slow swell of a held chord.
    const RISE_FLOOR: f64 = 0.15;
    (1..frames.len() - 1).rev().find(|&i| {
        energies[i] >= energy_floor
            && smooth[i] >= RISE_FLOOR
            && smooth[i] >= smooth[i - 1]
            && smooth[i] >= smooth[i + 1]
    })
}

/// Frame at which the score content ends: the last played attack plus
/// the final note's printed duration. Only a tail longer than a second
/// is trimmed; a performance that fills the file is left untouched.
fn alignment_end_frame(
    frames: &[[f32; 12]],
    energies: &[f32],
    hop: f64,
    final_note_span: f64,
) -> usize {
    let total = frames.len();
    let Some(last) = last_attack_frame(frames, energies) else {
        return total;
    };
    let margin = (final_note_span / hop).ceil() as usize + 1;
    let stop = (last + margin).min(total);
    let min_tail = (1.0 / hop).ceil() as usize;
    if total.saturating_sub(stop) >= min_tail {
        stop
    } else {
        total
    }
}

/// The audio's own attacks: chroma flux (frame-to-frame change) local
/// maxima above the window's noise floor, merged within two frames.
/// These are when the recording demonstrably sounds something new —
/// the hard points the lights must land on.
///
/// The list is deliberately dense. In sustained or rolled passages (a
/// final chord's decay, pedal wash) the flux stays above the floor for
/// seconds and every wiggle becomes an "attack" — the medley finale is
/// a 16.6 s above-floor stretch yielding ~100 attacks where the score
/// has five onsets. That density is load-bearing, not noise to clean
/// up: stage 2 picks the nearest attack to each onset's current
/// position, so noise spread around the true position still anchors it
/// there. Gating candidates on a flux rise (to suppress walls) was
/// measured on the medley and regressed verified pins: real onsets in
/// a dense mix have no pre-attack quiescence — the previous note's
/// tail keeps flux elevated — so every rise threshold that collapsed
/// the finale's wall (240 → 3–23 attacks) also dropped anchors on the
/// intro's and page 2's true onsets (7/7 → 2/7–5/7 kept). There is no
/// flux threshold separating true onsets from wall churn. The
/// diagnostic sweep's uncovered counts inflate in wall regions
/// accordingly; that is the metric's artifact, not the alignment's —
/// the rendered video arbitrates those regions correct.
pub fn audio_attacks(audio_frames: &[[f32; 12]], energies: &[f32], hop: f64) -> Vec<f64> {
    audio_attacks_with_onsets(audio_frames, energies, &[], hop)
}

/// The audio's own attacks, preferring the broadband spectral-flux
/// onset curve extracted alongside the chroma frames. Falls back to the
/// chroma/energy detector for hand-built features that carry no onset
/// curve (synthetic fixtures, older dumps).
pub fn audio_attacks_with_onsets(
    audio_frames: &[[f32; 12]],
    energies: &[f32],
    onset_strength: &[f32],
    hop: f64,
) -> Vec<f64> {
    if hop > 0.0
        && onset_strength.len() == audio_frames.len()
        && onset_strength.len() >= 4
        && onset_strength.iter().any(|value| *value > 0.0)
    {
        let attacks = onset_strength_attacks(onset_strength, hop);
        if !attacks.is_empty() {
            return attacks;
        }
    }
    audio_attacks_legacy(audio_frames, energies, hop)
}

/// Peak-picks the broadband spectral-flux onset curve: local maxima
/// that stand clear of the local (≈±0.25 s) median baseline and of the
/// track's overall flux floor. Log-magnitude flux compresses loudness,
/// so soft passages still register; the local baseline removes decaying
/// partials and room wash; near-simultaneous peaks merge into one
/// strike, choosing the strongest.
fn onset_strength_attacks(onset_strength: &[f32], hop: f64) -> Vec<f64> {
    let n = onset_strength.len();
    if n < 4 || hop <= 0.0 {
        return Vec::new();
    }
    let mut sorted: Vec<f32> = onset_strength.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let global_median = sorted[n / 2];
    let p99 = sorted[((n as u64 * 99) / 100).min(n as u64 - 1) as usize];
    // Floor scales with the track's own flux distribution: quiet
    // recordings and soft pieces keep their relative dynamics. The
    // floor is a rise above the local baseline, not an absolute level:
    // in a resonant piano recording the decay wash already sits near
    // the track median, and a real soft strike (G4 at 179.85 s in the
    // 180 s report) lifts the broadband flux by ~0.023 over a ~0.02
    // floor. 0.20 * p99 was 0.027 there and dropped both it and the
    // following B4 strike, letting stage 2 shift the whole beat onto
    // the next loud attack.
    let threshold = (global_median * 0.65).max(p99 * 0.15).max(1e-6);
    let half = ((0.25 / hop).round() as usize).max(2);
    let radius = ((0.020 / hop).round() as usize).max(1);
    let merge_gap = ((0.095 / hop).round() as usize).max(1);
    let mut baseline_scratch: Vec<f32> = Vec::with_capacity(2 * half + 1);
    let mut peaks: Vec<(usize, f32)> = Vec::new();
    for i in 0..n {
        let value = onset_strength[i];
        let lo = i.saturating_sub(radius);
        let hi = (i + radius).min(n - 1);
        if !(lo..=hi).all(|k| onset_strength[k] <= value) {
            continue;
        }
        let base_lo = i.saturating_sub(half);
        let base_hi = (i + half).min(n - 1);
        baseline_scratch.clear();
        baseline_scratch.extend_from_slice(&onset_strength[base_lo..=base_hi]);
        let mid = baseline_scratch.len() / 2;
        baseline_scratch.select_nth_unstable_by(mid, |a, b| {
            a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
        });
        let baseline = baseline_scratch[mid];
        if value - baseline < threshold {
            continue;
        }
        if let Some(&(last, last_value)) = peaks.last() {
            if i - last <= merge_gap {
                if value > last_value {
                    *peaks.last_mut().expect("checked Some") = (i, value);
                }
                continue;
            }
        }
        peaks.push((i, value));
    }
    peaks
        .into_iter()
        .map(|(frame, _)| frame as f64 * hop)
        .collect()
}

fn audio_attacks_legacy(audio_frames: &[[f32; 12]], energies: &[f32], hop: f64) -> Vec<f64> {
    if audio_frames.len() < 8 {
        return Vec::new();
    }
    // Chroma flux hears PITCH changes; a repeated-note run (the intro's
    // closing flourish, a tremolo) strikes the same pitches over and
    // over and barely moves the normalized chroma — the whole run sat
    // under the flux floor and the stage-2 DP had no attack candidates
    // there, so a chord following it rode stage 1 into the middle of
    // the run and lit while the recording was still finishing the
    // previous section. Energy flux hears the STRIKES: the log of the
    // frame's pitched salience spikes on every re-attack however
    // pitch-static it is. Peak-pick both and keep the union.
    //
    // Both detectors need the salience gate: a normalized chroma frame
    // of room noise or a decaying tail still has a full-energy-looking
    // direction, so un-gated chroma-flux peaks pepper silences and
    // chord decay with phantom "attacks" every few hops. Stage 2 would
    // then snap accurate onsets onto those phantoms (the first note of
    // a movement could jump 0.3 s early into the pause). A peak is an
    // attack only where the recording is actually sounding after it;
    // a strong rise may lead into a soft note, a normal rise needs real
    // audible energy.
    let has_energy = energies.len() == audio_frames.len();
    let peak_energy = if has_energy {
        energies.iter().copied().fold(0.0_f32, f32::max)
    } else {
        0.0
    };
    let mut energy_peaks = if has_energy {
        coarse_attack_frames(energies, peak_energy)
    } else {
        Vec::new()
    };
    let base_flux = chroma_flux(audio_frames);
    let mut chroma_peaks = pick_flux_peaks(&base_flux, 0.0);
    if has_energy && peak_energy > 0.0 {
        let logs: Vec<f64> = energies
            .iter()
            .map(|energy| (f64::from(*energy) + 1e-6).ln())
            .collect();
        let mut rise = vec![0.0_f64; logs.len()];
        for f in 1..logs.len() {
            rise[f] = (logs[f] - logs[f - 1]).max(0.0);
        }
        let mut smooth = vec![0.0_f64; rise.len()];
        for i in 0..rise.len() {
            let lo = i.saturating_sub(2);
            let hi = (i + 2).min(rise.len() - 1);
            smooth[i] = rise[lo..=hi].iter().sum::<f64>() / (hi - lo + 1) as f64;
        }
        // A gradual energy swell (a pedal/resonance bloom, a decaying
        // chord's partials rebalancing) is not a strike. Energy peaks
        // only count when the rise is reasonably sharp.
        energy_peaks.retain(|&frame| smooth[frame] >= 0.06);
        let loud_floor = f64::from(peak_energy) * 0.02;
        let soft_floor = f64::from(peak_energy) * 0.004;
        chroma_peaks.retain(|&frame| {
            let future = energies[frame..(frame + 10).min(energies.len())]
                .iter()
                .copied()
                .fold(0.0_f32, f32::max);
            let future = f64::from(future);
            let before_energy = f64::from(energies[frame.saturating_sub(2)]);
            let after_energy = energies[frame..(frame + 5).min(energies.len())]
                .iter()
                .copied()
                .fold(0.0_f32, f32::max);
            let energy_lift =
                before_energy <= 0.0 || f64::from(after_energy) >= before_energy * 1.12;
            // Loud, clear attacks: real salience lift (or a sharp flux
            // spike covering attacks whose energy is masked by a
            // decaying voicing).
            let loud_ok = future >= loud_floor
                && (smooth[frame] >= 0.16
                    || base_flux[frame] >= 0.30
                    || (energy_lift && smooth[frame] >= 0.06));
            if loud_ok {
                return true;
            }
            if future < soft_floor {
                return false;
            }
            // Soft/legato notes over a ringing chord: total energy can
            // stay flat or even fall while a new pitch class clearly
            // emerges. Require a sharp flux peak, a substantial new
            // pitch-class level, AND a real rise in that class's
            // absolute salience — so a partial fading faster than
            // another (normalized share drifting up while its absolute
            // energy falls) is not mistaken for a note.
            base_flux[frame] >= 0.10
                && (0..12).any(|k| {
                    let before_slice = frame.saturating_sub(8)..frame.saturating_sub(2).max(1);
                    let after_slice = frame..(frame + 10).min(audio_frames.len());
                    if before_slice.start >= before_slice.end
                        || after_slice.start >= after_slice.end
                    {
                        return false;
                    }
                    let before_chroma = audio_frames[before_slice.clone()]
                        .iter()
                        .map(|fr| fr[k])
                        .fold(0.0_f32, f32::max);
                    let after_chroma = audio_frames[after_slice.clone()]
                        .iter()
                        .map(|fr| fr[k])
                        .fold(0.0_f32, f32::max);
                    let before_abs = audio_frames[before_slice]
                        .iter()
                        .zip(&energies[frame.saturating_sub(8)..frame.saturating_sub(2).max(1)])
                        .map(|(fr, e)| f64::from(fr[k]) * f64::from(*e))
                        .fold(0.0_f64, f64::max);
                    let after_abs = audio_frames[after_slice]
                        .iter()
                        .zip(&energies[frame..(frame + 10).min(energies.len())])
                        .map(|(fr, e)| f64::from(fr[k]) * f64::from(*e))
                        .fold(0.0_f64, f64::max);
                    after_chroma >= 0.30
                        && after_chroma - before_chroma >= 0.18
                        && after_abs >= before_abs * 1.35
                })
        });
    }
    // Union of the two sorted frame lists, then merge each burst of
    // near-simultaneous peaks (one strike's bass/upper hands, chroma
    // transient, and energy transient can land 5–10 hops apart) into
    // ONE attack, represented by the burst's sharpest flux frame.
    // Without this a chord's fragments each pin a separate score
    // onset in a dense run, cascading every later onset off its
    // attack.
    let mut union: Vec<usize> = chroma_peaks;
    union.extend(energy_peaks);
    union.sort_unstable();
    union.dedup();
    const ATTACK_CLUSTER_FRAMES: usize = 10;
    let mut merged_frames: Vec<usize> = Vec::new();
    if has_energy && peak_energy > 0.0 {
        let mut cluster_start = 0_usize;
        while cluster_start < union.len() {
            let mut cluster_end = cluster_start + 1;
            while cluster_end < union.len()
                && union[cluster_end] - union[cluster_end - 1] <= ATTACK_CLUSTER_FRAMES
            {
                cluster_end += 1;
            }
            let cluster = &union[cluster_start..cluster_end];
            let best = cluster
                .iter()
                .copied()
                .max_by(|&a, &b| {
                    base_flux[a]
                        .partial_cmp(&base_flux[b])
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.cmp(&a))
                })
                .unwrap_or(cluster[0]);
            merged_frames.push(best);
            cluster_start = cluster_end;
        }
    } else {
        // Energy-free callers (synthetic fixtures) may carry periodic
        // frame wobble whose flux peaks are not one strike's burst;
        // keep the historical ±2-frame dedup there.
        for next in union {
            if merged_frames
                .last()
                .is_none_or(|&last: &usize| next - last > 2)
            {
                merged_frames.push(next);
            }
        }
    }
    merged_frames
        .into_iter()
        .map(|frame| frame as f64 * hop)
        .collect()
}

/// Flux peak-picking shared by the chroma and energy attack detectors:
/// local maxima over ±2 frames above 1.5× the median, merged within
/// two frames (one attack smears across frames).
fn pick_flux_peaks(flux: &[f64], absolute_floor: f64) -> Vec<usize> {
    if flux.len() < 8 {
        return Vec::new();
    }
    let mut sorted: Vec<f64> = flux.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let floor = (sorted[sorted.len() / 2] * 1.5).max(absolute_floor);
    let mut peaks: Vec<usize> = Vec::new();
    // From f=1: the piece's first onset is the flux spike at frame 1
    // (frame 0 is silent by construction) — starting later would drop
    // it and leave the first group nothing true to match.
    for f in 1..flux.len().saturating_sub(2) {
        let v = flux[f];
        let lo = f.saturating_sub(2);
        let hi = (f + 2).min(flux.len() - 1);
        if v >= floor && (lo..=hi).all(|k| flux[k] <= v) {
            peaks.push(f);
        }
    }
    // Merge peaks within two frames (one attack smears across frames).
    let mut merged: Vec<usize> = Vec::new();
    for &f in &peaks {
        match merged.last() {
            Some(&last) if f - last <= 2 => {}
            _ => merged.push(f),
        }
    }
    merged
}

/// Stage 2 of the timing repair: order-preserving assignment of onset
/// groups to audio attacks. A banded DP over (group, attack) pairs:
/// each group matches at most one attack, attacks are never shared,
/// order is preserved, and a group skips (keeps its stage-1 position,
/// riding the neighbors' curve) unless the fit at some attack clears
/// the match floor. A multi-note chord only matches an attack that
/// sounds every printed member, and one with no such attack in reach
/// gets a wider rescue scan — a chord pinned where one of its pitches
/// is silent is provably misplaced, not merely unproven. Matched
/// groups become correction knots so notes and the exported map ride
/// the same clock.
fn assign_onsets_to_attacks(
    aligned: &[AlignedNoteEvent],
    audio_frames: &[[f32; 12]],
    energies: &[f32],
    hop: f64,
    attacks: &[f64],
    movement_starts: &[f64],
) -> Vec<(f64, f64)> {
    /// Search reach around each group's current position — the same
    /// ±0.5 s class as the stage-1 shift grid. The slope-constrained
    /// warp caps local tempo at 2×, so gross crams are impossible at
    /// the source; a wider reach lets a neighboring chord's loud
    /// attack pull an onset across its neighbors (the measure-6
    /// collapse: three onsets at 8.51 instead of 8.91/9.07/9.32).
    const SHIFT_STEP: usize = 4;
    const SHIFT_REACH: i32 = 12;
    /// A chord member whose pitch class sits below this presence at an
    /// attack is not sounding there. On unit-normalized chroma,
    /// genuinely absent bins read 0.00–0.05 while masked-but-present
    /// ones read 0.1+; a chord with a member this absent is a
    /// *different* chord, however well its other members fit.
    const ABSENT_FLOOR: f64 = 0.08;
    /// Rescue reach: a multi-note chord with no voiced attack inside
    /// the base reach is provably misplaced, so look farther for the
    /// attack it actually sounds on. The medley's E+F# at 1:15 sat
    /// 0.57 s past its printed attack — just outside ±0.51 s.
    const RESCUE_REACH: i32 = 18;
    /// When there is no attack in the ordinary reach at all, the group
    /// is parked on a sustain/decay plateau (typically a final chord
    /// whose long ring the warp spread its onset into). A strong
    /// earlier attack that voices the whole chord and whose decay the
    /// group is sitting in is then the true strike even seconds back.
    const LONG_RESCUE_REACH: i32 = 44;
    /// A rescue match must be this well voiced to earn the long move.
    const RESCUE_FIT_FLOOR: f64 = 0.50;
    /// With no attack at all nearby, sitting in a long decay: the move
    /// to the voiced strike the decay belongs to is nearly certain.
    const LONG_RESCUE_DEVIATION_COST: f64 = 0.05;
    /// Per second of deviation for a rescue match. The ordinary
    /// deviation price doubles as "staying is probably right"; here
    /// staying is *provably* wrong (no attack in reach voices the
    /// chord), so the move is priced only enough to prefer the
    /// nearest voiced attack among several.
    const RESCUE_DEVIATION_COST: f64 = 0.2;
    /// Per second of deviation from the current position: moving onto
    /// the "wrong" nearby attack must cost more than staying. Kept
    /// gentle: the raw warp can lag a whole dense bar by half a second
    /// (all its onsets shifted together), and a per-onset penalty large
    /// enough to outvote the fit then skips every note in the bar
    /// instead of sliding the bar onto its real attacks.
    const DEVIATION_COST: f64 = 0.4;
    /// A match must beat skipping by this much presence fit (same
    /// scale as the stage-1 fit floor).
    const MATCH_FLOOR: f64 = 0.15;
    /// An attack whose loudest pitch is not in this group is weaker
    /// evidence of the group's onset: the note's pitch may only be
    /// ringing from an earlier strike while another note is played.
    /// Discount the fit by this share of how far the foreign peak
    /// exceeds the group's own strongest present pitch.
    const FOREIGN_DOMINANCE_COST: f64 = 0.6;
    const FOREIGN_DOMINANCE_MARGIN: f64 = 0.05;
    /// A later attack inside the note's stage-1 span that sounds its
    /// pitches cleanly while every in-reach attack is either weak or
    /// mixed with a louder foreign pitch is the real strike (the
    /// stage-1 warp parked the onset on the pitch's earlier ring).
    /// Such a clean rescue must reach this high and this pure.
    const CLEAN_RESCUE_FIT_FLOOR: f64 = 0.90;
    const CLEAN_RESCUE_FOREIGN_MAX: f64 = 0.30;
    const CLEAN_RESCUE_GAIN: f64 = 0.08;

    let total = audio_frames.len();
    if attacks.len() < 2 || aligned.len() < 4 {
        return Vec::new();
    }
    let reach = SHIFT_REACH as f64 * SHIFT_STEP as f64 * hop;
    let frame_of = |t: f64| -> usize { ((t / hop).round() as usize).min(total.saturating_sub(1)) };
    // Unit-normalized audio: presence reads pitch-class bins, not raw
    // magnitudes (the mix's loudness contour must not bias votes).
    let audio: Vec<[f32; 12]> = audio_frames.iter().map(unit).collect();

    let peak_energy = energies.iter().copied().fold(0.0_f32, f32::max);
    let local_energy = |frame: usize| -> f32 {
        let lo = frame.saturating_sub(2);
        let hi = (frame + 2).min(energies.len().saturating_sub(1));
        energies
            .get(lo..=hi)
            .map(|slice| slice.iter().copied().fold(0.0_f32, f32::max))
            .unwrap_or(0.0)
    };

    // Onset groups in score order (chord members share a score start).
    let mut order: Vec<usize> = (0..aligned.len()).collect();
    order.sort_by(|&a, &b| {
        aligned[a]
            .score_start
            .partial_cmp(&aligned[b].score_start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut groups: Vec<(f64, Vec<usize>)> = Vec::new();
    for &index in &order {
        match groups.last_mut() {
            Some((start, members)) if aligned[index].score_start == *start => {
                members.push(index);
            }
            _ => groups.push((aligned[index].score_start, vec![index])),
        }
    }

    // Per-pitch-class presence at a candidate attack: the bin's
    // maximum over ±2 frames (starts quantize, and a chord's leading
    // edge spans several).
    let pc_presence = |pc: usize, attack_frame: usize| -> f64 {
        // A centered chroma window only starts to show a struck chord's
        // upper/lower members over the next few hops; ±2 frames around
        // the attack peak is often still pre-onset or only the first
        // partial. Check a short post-attack window (≈0.09 s) so a
        // genuinely sounding chord member is not declared absent merely
        // because the peak frame preceded its spectral build-up.
        let lo = attack_frame.saturating_sub(2);
        let hi = (attack_frame + 8).min(total - 1);
        (lo..=hi)
            .map(|f| f64::from(audio[f][pc]))
            .fold(f64::MIN, f64::max)
    };

    // Per-note presence fit: how much of the group's pitch content is
    // actually audible at the candidate attack (each member's pitch
    // class, max over ±2 frames — starts quantize). The mix-cosine
    // fit cannot localize a chord whose pitch classes overlap the
    // preceding sustain (the intro's pickup C rings into the F+C+A+F#
    // downbeat, and C-vs-C fits everywhere); per-note presence
    // survives that — the members the ring does NOT contain drag the
    // foreign candidates down. Confidence weights each member's
    // vote; confidences are position-dependent estimates, so they
    // scale votes rather than gate them.
    // How much this group's pitches actually RISE at the attack, not
    // merely how loud they are afterward. A repeated melody note under
    // a ringing chord must not be matched to an attack where only the
    // chord's sustained pitch is audible: a single-note group with no
    // rise for its own pitch class is penalized hard, while a chord
    // still tolerates sustained members as long as one or more rise.
    let onset_fit_at = |group: usize, attack_frame: usize, deviation: f64| -> f64 {
        let members = &groups[group].1;
        let mut presence_sum = 0.0;
        let mut evidence_sum = 0.0;
        let mut weight_sum = 0.0;
        for &m in members {
            let pc = usize::from(aligned[m].pitch % 12);
            let presence = pc_presence(pc, attack_frame);
            let before_lo = attack_frame.saturating_sub(10);
            let before_hi = attack_frame.saturating_sub(2).max(before_lo);
            let before = if before_lo < before_hi {
                audio[before_lo..before_hi]
                    .iter()
                    .map(|frame| f64::from(frame[pc]))
                    .fold(0.0_f64, f64::max)
            } else {
                0.0
            };
            let rise = (presence - before).max(0.0);
            let evidence = (rise / 0.35).min(1.0);
            let w = f64::from(aligned[m].confidence).max(0.1);
            presence_sum += w * presence;
            evidence_sum += w * evidence;
            weight_sum += w;
        }
        if weight_sum <= 0.0 {
            return 0.0;
        }
        let presence = presence_sum / weight_sum;
        let evidence = evidence_sum / weight_sum;
        // An attack sitting almost exactly where the raw warp already
        // placed the onset is allowed to be carried by pitch presence
        // alone (a repeated pitch under a sustained harmony still
        // belongs there); moving the onset away from the warp needs
        // onset evidence that this pitch actually rises at the attack.
        let mut distinct: Vec<usize> = members
            .iter()
            .map(|&m| usize::from(aligned[m].pitch % 12))
            .collect();
        distinct.sort_unstable();
        distinct.dedup();
        // A single repeated pitch under a sustained harmony may still
        // belong at the raw warp's attack on presence alone; a chord
        // sitting on a held harmony needs some of its pitches to
        // actually rise there, or an earlier real chord attack wins.
        if deviation <= 0.06 && distinct.len() < 2 {
            return presence;
        }
        let shape = if distinct.len() >= 2 {
            0.75 + 0.25 * evidence
        } else {
            0.10 + 0.90 * evidence
        };
        presence * shape
    };

    // Strongest sounding pitch class outside a group's own set over
    // the post-attack window (the same span `pc_presence` reads, minus
    // the pre-onset frames that still belong to the previous chord).
    // Mean rather than max: a one-frame transient of the decaying
    // chord must not outweigh pitch classes that sound throughout.
    let window_mean = |pc: usize, attack_frame: usize| -> f64 {
        let lo = attack_frame;
        let hi = (attack_frame + 8).min(total - 1);
        let count = (hi - lo + 1) as f64;
        (lo..=hi).map(|f| f64::from(audio[f][pc])).sum::<f64>() / count
    };
    let foreign_at = |pcs: &[usize], attack_frame: usize| -> f64 {
        // Only a foreign pitch class that RISES across the attack is
        // competing with this group for the strike. A loud chord still
        // ringing from the previous beat (a sustained G over a moving
        // bass line, a held accompaniment) is not a new foreign strike:
        // counting its absolute loudness made the true chord under it
        // score zero and skip, jumping over printed notes.
        let before_lo = attack_frame.saturating_sub(10);
        let before_hi = attack_frame.max(before_lo + 1);
        (0..12)
            .filter(|pc| !pcs.contains(pc))
            .map(|pc| {
                let after = window_mean(pc, attack_frame);
                let before = if before_lo < before_hi && before_hi <= total {
                    audio[before_lo..before_hi]
                        .iter()
                        .map(|frame| f64::from(frame[pc]))
                        .sum::<f64>()
                        / (before_hi - before_lo) as f64
                } else {
                    0.0
                };
                (after - before).max(0.0)
            })
            .fold(0.0_f64, f64::max)
    };

    // Each group's distinct pitch classes, for the member-absence gate
    // below: a chord cannot be sounding where one of its printed
    // pitches is absent, however well the others fit.
    let group_pcs: Vec<Vec<usize>> = groups
        .iter()
        .map(|(_, members)| {
            let mut pcs: Vec<usize> = members
                .iter()
                .map(|&m| usize::from(aligned[m].pitch % 12))
                .collect();
            pcs.sort_unstable();
            pcs.dedup();
            pcs
        })
        .collect();

    // DP over groups. State index k (0..=attacks.len()) is the attack
    // ceiling: k means only attacks with index < k may have been used
    // (k = 0 is the "no attack yet" state), and each state holds the
    // best cost covering groups 0..=g under that ceiling plus the
    // backpointer that produced it. States are prefix-minimum closed,
    // so state k also covers every smaller ceiling.
    #[derive(Clone, Copy)]
    struct Cell {
        cost: f64,
        /// Group g's decision when in this state: None = skipped,
        /// Some(attack) = matched.
        decision: Option<usize>,
        /// Previous group's state index this cell came from: `j` for a
        /// match at attack j (only attacks < j used before), or the
        /// same ceiling for a skip.
        prev_k: usize,
    }
    let a_count = attacks.len();
    let mut prefix: Vec<Cell> = vec![
        Cell {
            cost: 0.0,
            decision: None,
            prev_k: 0,
        };
        a_count + 1
    ];
    // Before any group: cost 0 at every ceiling (no attacks used yet).
    // Walk groups, rebuild prefix.
    let mut back: Vec<Vec<Cell>> = Vec::with_capacity(groups.len());
    for g in 0..groups.len() {
        let start = aligned[groups[g].1[0]].audio_start;
        let pcs = &group_pcs[g];
        let current_frame = frame_of(start);
        // Skipping an onset parked in true silence (below 0.05% of
        // the recording's peak, i.e. digital quiet, not a soft decay
        // tail) earns no reward: a note cannot begin where nothing
        // sounds.
        let in_silence = peak_energy > 0.0
            && f64::from(local_energy(current_frame)) < f64::from(peak_energy) * 0.0005;
        let silence_skip_penalty = if in_silence { 0.3 } else { 0.0 };
        let voiced = |attack_frame: usize| -> bool {
            if pcs.len() >= 3 {
                // In a larger chord one printed member can be masked
                // under the mix or omitted by the arrangement (the
                // medley's Ode to Joy opening sounds G+D while the
                // print also carries B); requiring every member would
                // declare the true attack unvoiced and rescue the chord
                // late onto the next note. Allow one missing class once
                // the chord has at least three.
                let present = pcs
                    .iter()
                    .filter(|&&pc| pc_presence(pc, attack_frame) >= ABSENT_FLOOR)
                    .count();
                present + 1 >= pcs.len()
            } else {
                pcs.iter()
                    .all(|&pc| pc_presence(pc, attack_frame) >= ABSENT_FLOOR)
            }
        };
        // Matches: candidate attacks within reach, keeping order
        // (attack ceiling ≥ previous usage — the prefix lookup by
        // index handles that). A multi-note chord only considers
        // attacks where every printed member is actually sounding:
        // without that gate the medley's E+F# locks onto the F#+G
        // tremolo (its E literally absent), splitting the hold and
        // landing the printed eighth 0.57 s early.
        let mut matches: Vec<(usize, f64)> = Vec::new(); // (attack index, cost)
        let mut voiced_in_reach = false;
        let mut any_attack_in_reach = false;
        let mut best_in_reach_fit = 0.0_f64;
        let mut clean_in_reach = false;
        for (j, &attack_t) in attacks.iter().enumerate() {
            let dt = attack_t - start;
            if dt.abs() > reach {
                continue;
            }
            any_attack_in_reach = true;
            let af = frame_of(attack_t);
            if pcs.len() >= 2 && !voiced(af) {
                continue;
            }
            voiced_in_reach = true;
            let own = onset_fit_at(g, af, dt.abs());
            let foreign = foreign_at(pcs, af);
            let own_mean = pcs
                .iter()
                .map(|&pc| window_mean(pc, af))
                .fold(0.0_f64, f64::max);
            best_in_reach_fit = best_in_reach_fit.max(own);
            if own >= 0.85 && foreign <= 0.35 {
                clean_in_reach = true;
            }
            let dominance = (foreign - own_mean + FOREIGN_DOMINANCE_MARGIN).max(0.0);
            let fit = (own - FOREIGN_DOMINANCE_COST * dominance).max(0.0);
            matches.push((j, -fit + DEVIATION_COST * dt.abs()));
        }
        // No attack in reach voices every chord member. If that is
        // because a printed member is simply absent from this
        // recording (an arrangement omits/masks one chord tone), the
        // chord must not skip while a later group steals the attack
        // that its sounding member clearly occupies. Within the
        // ordinary reach, accept an attack where the group's OWN
        // sounding content is strong even though a member is
        // missing — but only when NO fully-voiced attack exists in
        // reach, so the tremolo/missing-member protection above
        // still rejects a contaminated strike when the real chord
        // attack is nearby.
        if pcs.len() >= 2 && !voiced_in_reach {
            for (j, &attack_t) in attacks.iter().enumerate() {
                let dt = attack_t - start;
                if dt.abs() > reach {
                    continue;
                }
                let af = frame_of(attack_t);
                let own = onset_fit_at(g, af, dt.abs());
                if own < 0.30 {
                    continue;
                }
                let foreign = foreign_at(pcs, af);
                let own_mean = pcs
                    .iter()
                    .map(|&pc| window_mean(pc, af))
                    .fold(0.0_f64, f64::max);
                let dominance = (foreign - own_mean + FOREIGN_DOMINANCE_MARGIN).max(0.0);
                let fit = (own - FOREIGN_DOMINANCE_COST * dominance).max(0.0);
                if fit < MATCH_FLOOR {
                    continue;
                }
                matches.push((j, -fit + DEVIATION_COST * dt.abs()));
            }
        }
        // Nothing in the ordinary reach sounds every member: the
        // group's current position is provably silent for at least
        // one of its pitches, so it is misplaced rather than merely
        // unproven. Widen the search to the nearest attack that
        // really voices the chord, demanding a strong fit so masked
        // or invented notes stay on their stage-1 position.
        if pcs.len() >= 2 && !voiced_in_reach {
            let rescue_units = if any_attack_in_reach {
                RESCUE_REACH
            } else {
                LONG_RESCUE_REACH
            };
            let base_rescue = RESCUE_REACH as f64 * SHIFT_STEP as f64 * hop;
            let rescue = rescue_units as f64 * SHIFT_STEP as f64 * hop;
            for (j, &attack_t) in attacks.iter().enumerate() {
                let dt = attack_t - start;
                if dt.abs() <= reach || dt.abs() > rescue {
                    continue;
                }
                // The extended reach is specifically for an onset
                // parked in the decay of an earlier strike; forward
                // moves stay within the ordinary rescue reach.
                if !any_attack_in_reach && dt > base_rescue {
                    continue;
                }
                let af = frame_of(attack_t);
                if !voiced(af) {
                    continue;
                }
                let own = onset_fit_at(g, af, dt.abs());
                let foreign = foreign_at(pcs, af);
                let own_mean = pcs
                    .iter()
                    .map(|&pc| window_mean(pc, af))
                    .fold(0.0_f64, f64::max);
                let dominance = (foreign - own_mean + FOREIGN_DOMINANCE_MARGIN).max(0.0);
                let fit = (own - FOREIGN_DOMINANCE_COST * dominance).max(0.0);
                if fit < RESCUE_FIT_FLOOR {
                    continue;
                }
                let rescue_deviation = if any_attack_in_reach {
                    RESCUE_DEVIATION_COST
                } else {
                    LONG_RESCUE_DEVIATION_COST
                };
                matches.push((j, -fit + rescue_deviation * dt.abs()));
            }
        }
        // A note whose pitch is audible in reach only as the ring of an
        // earlier strike (mixed with a louder foreign pitch) and whose
        // stage-1 span holds a later clean strike of the same pitch
        // belongs on that strike. Stage 1 spreads the note's onset over
        // the earlier ring because the pitch class is already present;
        // the onset's own printed span ends before the next printed
        // onset, so a clean attack inside it is not the next note.
        if !clean_in_reach && best_in_reach_fit < CLEAN_RESCUE_FIT_FLOOR {
            let note_end = groups[g]
                .1
                .iter()
                .map(|&m| aligned[m].audio_end)
                .fold(f64::INFINITY, f64::min);
            let rescue = RESCUE_REACH as f64 * SHIFT_STEP as f64 * hop;
            for (j, &attack_t) in attacks.iter().enumerate() {
                let dt = attack_t - start;
                if dt <= reach || dt > rescue || attack_t > note_end + hop {
                    continue;
                }
                let af = frame_of(attack_t);
                if pcs.len() >= 2 && !voiced(af) {
                    continue;
                }
                let own = onset_fit_at(g, af, dt.abs());
                let foreign = foreign_at(pcs, af);
                if own < CLEAN_RESCUE_FIT_FLOOR
                    || foreign > CLEAN_RESCUE_FOREIGN_MAX
                    || own < best_in_reach_fit + CLEAN_RESCUE_GAIN
                {
                    continue;
                }
                matches.push((j, -own + RESCUE_DEVIATION_COST * dt.abs()));
            }
        }
        // The opening note of a performance has no preceding anchor:
        // when the raw warp pins it to the region's very first strike,
        // the free attack assignment can drag it onto a later chord
        // that happens to contain the same pitch classes (a held
        // opening measure makes every later attack in it look
        // available). Keep that start anchor when it is already on a
        // detected attack that voices the group; the remaining groups
        // still choose among attacks after it. Onsets later in the
        // recording (not at the slice start) keep normal competition.
        if g == 0 && start <= 2.5 * hop {
            if let Some((j0, &attack_t)) = attacks
                .iter()
                .enumerate()
                .find(|(_, attack)| (**attack - start).abs() <= 2.5 * hop)
            {
                if voiced(frame_of(attack_t)) {
                    matches = vec![(j0, -10.0)];
                }
            }
        }
        let mut next: Vec<Cell> = Vec::with_capacity(a_count + 1);
        let mut match_at: Vec<Option<Cell>> = vec![None; a_count];
        for (j, cost) in &matches {
            // A match at attack j can only follow attacks strictly
            // before j: base state j allows indices < j. One attack
            // pins at most one group — simultaneities are the clamp's
            // business (it re-spaces stacked knots to half the notated
            // gaps), not the DP's. Reconstruction must walk to state j
            // (not j+1) so the previous group cannot reuse attack j.
            let base = prefix[*j].cost;
            match_at[*j] = Some(Cell {
                cost: cost + base,
                decision: Some(*j),
                prev_k: *j,
            });
        }
        let skip_cost = |k: usize| prefix[k].cost - MATCH_FLOOR + silence_skip_penalty;
        let mut running = Cell {
            cost: skip_cost(0),
            decision: None,
            prev_k: 0,
        };
        next.push(running);
        for k in 1..=a_count {
            // Match at attack k-1 becomes legal under ceiling k.
            if let Some(cell) = match_at[k - 1] {
                if cell.cost < running.cost {
                    running = cell;
                }
            }
            // Skip branch: leave the group on its stage-1 position,
            // inheriting the best state at this ceiling.
            let skipped = Cell {
                cost: skip_cost(k),
                decision: None,
                prev_k: k,
            };
            if skipped.cost < running.cost {
                running = skipped;
            }
            next.push(running);
        }
        back.push(next.clone());
        prefix = next;
    }

    // Reconstruct: the last state is the cheapest over every ceiling
    // (states are prefix-minimum closed), walk back.
    let mut decisions: Vec<Option<usize>> = vec![None; groups.len()];
    let mut k = a_count;
    for g in (0..groups.len()).rev() {
        let cell = back[g][k];
        decisions[g] = cell.decision;
        k = cell.prev_k;
    }
    // A skipped multi-pitch chord can be parked inside the previous
    // chord's sustain when both share pitch classes, putting its real
    // attack beyond the normal reach (and beyond the earlier attack
    // that already voices those classes). If the immediately following
    // printed group is only a subset of that chord and has claimed the
    // attack that voices the whole chord, the chord owns the strike:
    // give it the attack and let the subset group ride interpolation
    // (or the unclaimed-attack pass below). Without this, the repeated
    // C+G dyad at 2:31 lit while the preceding sustain still sounded,
    // and the single C after it stole the dyad's actual attack.
    const SUBSET_RESCUE_MIN_GAP_S: f64 = 0.10;
    let subset_rescue_max = LONG_RESCUE_REACH as f64 * SHIFT_STEP as f64 * hop;
    for g in 0..groups.len() {
        if decisions[g].is_some() {
            continue;
        }
        let pcs = &group_pcs[g];
        if pcs.len() < 2 {
            continue;
        }
        let h = g + 1;
        if h >= groups.len() {
            continue;
        }
        let Some(j) = decisions[h] else {
            continue;
        };
        let h_pcs = &group_pcs[h];
        if h_pcs.is_empty() || h_pcs.len() >= pcs.len() || !h_pcs.iter().all(|pc| pcs.contains(pc))
        {
            continue;
        }
        let start = aligned[groups[g].1[0]].audio_start;
        let attack_t = attacks[j];
        let gap = attack_t - start;
        if gap <= SUBSET_RESCUE_MIN_GAP_S || gap > subset_rescue_max {
            continue;
        }
        let af = frame_of(attack_t);
        if !pcs.iter().all(|&pc| pc_presence(pc, af) >= 0.5) {
            continue;
        }
        decisions[g] = Some(j);
        decisions[h] = None;
    }
    // Movement-ending tail rescue. A song's last measures often slow
    // into a ritardando and a long final chord/fermata; the global warp
    // can spread that hold one note early and park the last few onsets
    // on the wrong (later) attacks, leaving the final chord unclaimed.
    // Between the proven attack of the group just before the tail and
    // the next movement's first attack, the attacks are finite and
    // bracketed. Re-run the order-preserving assignment over that whole
    // bracket with a tiny proximity prior (the local tempo is free to
    // stretch) and accept it only when it lowers the same content-fit
    // objective. Group decisions outside the tail and both anchors stay
    // untouched.
    const TAIL_RESCUE_SECONDS: f64 = 8.0;
    const TAIL_DEVIATION_COST: f64 = 0.05;
    if !movement_starts.is_empty() {
        let mut boundaries: Vec<f64> = movement_starts
            .iter()
            .copied()
            .filter(|t| t.is_finite())
            .collect();
        boundaries.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        boundaries.dedup_by(|a, b| (*a - *b).abs() <= 1e-6);
        let tail_cost = |g: usize, j_global: usize| -> f64 {
            let attack_t = attacks[j_global];
            let start = aligned[groups[g].1[0]].audio_start;
            let dt = (attack_t - start).abs();
            let af = frame_of(attack_t);
            let pcs = &group_pcs[g];
            if pcs.len() >= 2 {
                let present = pcs
                    .iter()
                    .filter(|&&pc| pc_presence(pc, af) >= ABSENT_FLOOR)
                    .count();
                let voiced = if pcs.len() >= 3 {
                    present + 1 >= pcs.len()
                } else {
                    present == pcs.len()
                };
                if !voiced {
                    return f64::INFINITY;
                }
            }
            let own = onset_fit_at(g, af, dt);
            let foreign = foreign_at(pcs, af);
            let own_mean = pcs
                .iter()
                .map(|&pc| window_mean(pc, af))
                .fold(0.0_f64, f64::max);
            let dominance = (foreign - own_mean + FOREIGN_DOMINANCE_MARGIN).max(0.0);
            let fit = (own - FOREIGN_DOMINANCE_COST * dominance).max(0.0);
            if fit < MATCH_FLOOR {
                return f64::INFINITY;
            }
            -fit + TAIL_DEVIATION_COST * dt
        };
        for &boundary in &boundaries {
            let tail_start = boundary - TAIL_RESCUE_SECONDS;
            let first_tail = groups.partition_point(|(score, _)| *score < tail_start - 1e-9);
            let after_tail = groups.partition_point(|(score, _)| *score < boundary - 1e-6);
            if first_tail == 0 || after_tail <= first_tail || after_tail >= groups.len() {
                continue;
            }
            let left_group = first_tail - 1;
            let right_group = after_tail;
            let (Some(j_left), Some(j_right)) = (decisions[left_group], decisions[right_group])
            else {
                continue;
            };
            if j_left + 1 >= j_right {
                continue;
            }
            let candidates: Vec<usize> = ((j_left + 1)..j_right).collect();
            let n_att = candidates.len();
            let m_groups = after_tail - first_tail;
            let mut current_cost = 0.0_f64;
            for g in first_tail..after_tail {
                current_cost += match decisions[g] {
                    Some(j) => {
                        let c = tail_cost(g, j);
                        if c.is_finite() {
                            c
                        } else {
                            1.0
                        }
                    }
                    None => -MATCH_FLOOR,
                };
            }
            // State k = attack ceiling: only candidate indices < k
            // may be used. Matches are costed from the previous row at
            // ceiling j so one attack pins at most one group.
            let mut prev = vec![0.0_f64; n_att + 1];
            let mut back: Vec<Vec<(f64, Option<usize>, usize)>> = Vec::with_capacity(m_groups);
            for g in first_tail..after_tail {
                let mut matches: Vec<(usize, f64)> = Vec::new();
                for (j_local, &j_global) in candidates.iter().enumerate() {
                    let mc = tail_cost(g, j_global);
                    if mc.is_finite() {
                        matches.push((j_local, prev[j_local] + mc));
                    }
                }
                let mut match_at: Vec<Option<(f64, usize)>> = vec![None; n_att];
                for (j_local, total) in matches {
                    match_at[j_local] = Some((total, j_local));
                }
                let mut next_costs = Vec::with_capacity(n_att + 1);
                let mut next_cells = Vec::with_capacity(n_att + 1);
                let mut running = (prev[0] - MATCH_FLOOR, None, 0_usize);
                next_costs.push(running.0);
                next_cells.push(running);
                for k in 1..=n_att {
                    if let Some((cand_cost, j_local)) = match_at[k - 1] {
                        if cand_cost < running.0 {
                            running = (cand_cost, Some(j_local), j_local);
                        }
                    }
                    let skipped = (prev[k] - MATCH_FLOOR, None, k);
                    if skipped.0 < running.0 {
                        running = skipped;
                    }
                    next_costs.push(running.0);
                    next_cells.push(running);
                }
                back.push(next_cells);
                prev = next_costs;
            }
            let new_cost = prev[n_att];
            if new_cost >= current_cost - 1e-6 {
                continue;
            }
            let mut k = n_att;
            for g in (first_tail..after_tail).rev() {
                let cell = back[g - first_tail][k];
                decisions[g] = cell.1.map(|j_local| candidates[j_local]);
                k = cell.2;
            }
        }
    }

    let mut knots: Vec<(f64, f64, f64)> = Vec::new();
    for g in 0..groups.len() {
        if let Some(j) = decisions[g] {
            let attack_t = attacks[j];
            let start = aligned[groups[g].1[0]].audio_start;
            // Every matched group pins a knot, however small the δ:
            // the group is proven to sound at this attack. Skipping
            // the knot (for a small δ) leaves the group unpinned, and
            // the curve's interpolation between its neighbors then
            // drags it off the very attack it matched.
            //
            // Field 3 is the group's CURRENT position, matching the
            // knot contract everywhere else (`delta` is relative to
            // it; the clamp's min gap reads `pos + delta`). Pushing
            // the attack here instead double-counted the delta in
            // `enforce_min_gaps`: the previous knot's target read as
            // attack+δ (a phantom 0.2 s late), the min gap then sat
            // on the phantom, and the clamp "fixed" the innocent
            // knot into it — melody A's proven δ=0 at its true
            // attack 42.571 was rewritten to +0.149, landing it on
            // the sustain at 42.720.
            knots.push((groups[g].0, attack_t - start, start));
        }
    }
    // Second chance for groups the voiced gate skipped: if an attack
    // is still UNCLAIMED and lies rhythmically between the group's
    // matched neighbors with real presence for the group's pitches,
    // pin the group there. A printed chord member the performance
    // masks or omits (a two-note chord with one member literally
    // absent from the recording) used to leave its attack unclaimed
    // and the whole chord riding interpolation, while the attack that
    // actually carries its sounding member was thrown away. Claimed
    // attacks are never stolen here, so the member-absence protection
    // for a tremolo/other strike remains intact.
    let mut claimed = vec![false; a_count];
    for decision in &decisions {
        if let Some(j) = decision {
            claimed[*j] = true;
        }
    }
    let mut assigned: Vec<(f64, f64)> = knots
        .iter()
        .map(|&(score, delta, pos)| (score, pos + delta))
        .collect();
    assigned.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    for g in 0..groups.len() {
        if decisions[g].is_some() {
            continue;
        }
        let score = groups[g].0;
        let start = aligned[groups[g].1[0]].audio_start;
        let prev_t = assigned
            .iter()
            .filter(|(s, _)| *s < score)
            .map(|(_, t)| *t)
            .fold(f64::NEG_INFINITY, f64::max);
        let next_t = assigned
            .iter()
            .filter(|(s, _)| *s > score)
            .map(|(_, t)| *t)
            .fold(f64::INFINITY, f64::min);
        let pcs = &group_pcs[g];
        let mut best: Option<(usize, f64)> = None;
        for (j, &attack_t) in attacks.iter().enumerate() {
            if claimed[j] || attack_t <= prev_t + 1e-6 || attack_t >= next_t - 1e-6 {
                continue;
            }
            if (attack_t - start).abs() > reach {
                continue;
            }
            let af = frame_of(attack_t);
            let own = onset_fit_at(g, af, (attack_t - start).abs());
            if own < 0.30 {
                continue;
            }
            let foreign = foreign_at(pcs, af);
            let own_mean = pcs
                .iter()
                .map(|&pc| window_mean(pc, af))
                .fold(0.0_f64, f64::max);
            let dominance = (foreign - own_mean + FOREIGN_DOMINANCE_MARGIN).max(0.0);
            let fit = (own - FOREIGN_DOMINANCE_COST * dominance).max(0.0);
            if fit < 0.25 {
                continue;
            }
            let benefit = fit - DEVIATION_COST * (attack_t - start).abs();
            if best.is_none_or(|(_, best_benefit)| benefit > best_benefit) {
                best = Some((j, benefit));
            }
        }
        if let Some((j, _)) = best {
            let attack_t = attacks[j];
            claimed[j] = true;
            knots.push((score, attack_t - start, start));
            assigned.push((score, attack_t));
            assigned.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        }
    }
    enforce_min_gaps(&mut knots);
    let mut knots: Vec<(f64, f64)> = knots
        .into_iter()
        .map(|(score, delta, _)| (score, delta))
        .collect();
    knots.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    knots
}

/// Proven knots must respect the score's own rhythm: consecutive
/// knots may not compress below a third of their score gap. Shift
/// competition cannot see this per onset: a same-pitch re-attack's
/// content plateau begins at the PREVIOUS chord's attack (the chord
/// rings its pitch), so each round walks the onset backward onto that
/// attack while its base fit "improves" — three onsets a beat apart
/// ended up stacked at one instant, and the map between them went
/// flat (playhead stalls, then jumps). Between syncpoints the
/// notated rhythm is the ground truth every sync system falls back
/// on; this is that fallback, applied wherever proven knots meet the
/// curve. The guard is deliberately looser than the warp's 2× slope
/// cap: two knots here are distinct detected attacks, and a dotted
/// figure can genuinely be played faster than 2× its notated local
/// pace (the 833 s passage clamps a true 0.30 s gap against a 0.75 s
/// score gap; half-gap pricing pushed the following strong attack
/// 0.10 s late). One third still blocks collapses to a flat map.
/// Knots are `(score_start, delta, current_pos)`: the delta is
/// relative to the current position, so absolute targets are
/// `current_pos + delta`.
fn enforce_min_gaps(knots: &mut [(f64, f64, f64)]) {
    knots.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    for k in 1..knots.len() {
        let (score, delta, pos) = knots[k];
        let prev = knots[k - 1];
        let min_pos = prev.2 + prev.1 + (score - prev.0) / 3.0;
        if pos + delta < min_pos {
            knots[k].1 = delta + (min_pos - pos - delta);
        }
    }
}

/// Absolute audio time for `score` linearly interpolated between the
/// two proven attack knots that bracket it, when they are at most
/// `max_gap` score seconds apart. Returns `None` outside the knots or
/// across a long unproven stretch (where the raw warp's global tempo
/// tracing is more trustworthy than a straight line).
fn absolute_attack_interpolation(
    score: f64,
    abs_knots: &[(f64, f64)],
    max_gap: f64,
) -> Option<f64> {
    if abs_knots.len() < 2 {
        return None;
    }
    let first = abs_knots[0];
    let last = *abs_knots.last().expect("at least two knots");
    if (score - first.0).abs() <= 1e-9 {
        return Some(first.1);
    }
    if (score - last.0).abs() <= 1e-9 {
        return Some(last.1);
    }
    if score <= first.0 || score >= last.0 {
        return None;
    }
    let upper = abs_knots.partition_point(|knot| knot.0 < score);
    let (s0, t0) = abs_knots[upper - 1];
    let (s1, t1) = abs_knots[upper];
    if s1 - s0 <= max_gap {
        Some(t0 + (t1 - t0) * (score - s0) / (s1 - s0))
    } else {
        None
    }
}

/// The piecewise-linear correction through `knots`, constant outside
/// them: the outermost proven corrections hold rather than inventing a
/// slope into unproven territory.
fn correction_curve(knots: Vec<(f64, f64)>) -> impl Fn(f64) -> f64 {
    move |s: f64| -> f64 {
        if knots.is_empty() {
            return 0.0;
        }
        if s <= knots[0].0 {
            return knots[0].1;
        }
        if s >= knots.last().expect("knots non-empty").0 {
            return knots.last().expect("knots non-empty").1;
        }
        let upper = knots.partition_point(|knot| knot.0 < s);
        let (s0, c0) = knots[upper - 1];
        let (s1, c1) = knots[upper];
        let weight = (s - s0) / (s1 - s0);
        c0 + (c1 - c0) * weight
    }
}

/// Applies the refine curve to a score-time-indexed sample list (the
/// exported score→audio map), then re-clamps monotone: the map is a
/// function of score time.
fn apply_correction_curve(samples: &mut [f64], knots: &[(f64, f64)], hop: f64) {
    if knots.is_empty() {
        return;
    }
    let correction_at = correction_curve(knots.to_vec());
    for (frame, sample) in samples.iter_mut().enumerate() {
        *sample += correction_at(frame as f64 * hop);
    }
    let mut last = 0.0_f64;
    for sample in samples.iter_mut() {
        *sample = (*sample).max(last);
        last = *sample;
    }
}

/// Unit-normalizes a chroma frame: cosine comparisons only care about
/// direction (the mix's loudness contour must not bias fit).
fn unit(v: &[f32; 12]) -> [f32; 12] {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.map(|x| x / n)
    } else {
        *v
    }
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
    // Slope-constrained step set Σ = {(1,1), (2,1), (1,2)} (Müller, FMP
    // C3.2.2; librosa's default): local slope stays within [1/2, 2].
    // Unlimited stall steps (0,1)/(1,0) let the path park one timeline
    // against a cheap sustain plateau — the intro's pickup-note ring is
    // ~0.1 per frame against everything, so unpenalized stalls crammed
    // whole measures into a fraction of a second. Skipping frames is
    // the price: a (2,1) step leaves an audio frame unmapped, a (1,2)
    // step a score frame, and downstream interpolation bridges both.
    const DIAG: u8 = 0; // (i-1, j-1): both advance
    const AUDIO2: u8 = 1; // (i-2, j-1): audio advances two frames
    const SCORE2: u8 = 2; // (i-1, j-2): score advances two frames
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
            // AUDIO2: two frames back (only from row 2 on; its window
            // is centered ~2·(m−1)/(n−1) columns left of this row's).
            if i >= 2 && j >= 1 {
                let (lo_p, hi_p) = (lo(i - 2), hi(i - 2));
                if j > lo_p && j <= hi_p + 1 {
                    let value = acc[(i - 2) * window + (j - 1 - lo_p)];
                    if value < best {
                        best = value;
                        dir = AUDIO2;
                    }
                }
            }
            // SCORE2 / DIAG: one row back.
            if i >= 1 {
                let (lo_p, hi_p) = (lo(i - 1), hi(i - 1));
                if j >= 2 && j > lo_p + 1 && j <= hi_p + 2 {
                    let value = acc[(i - 1) * window + (j - 2 - lo_p)];
                    if value < best {
                        best = value;
                        dir = SCORE2;
                    }
                }
                if j >= 1 && j > lo_p && j <= hi_p + 1 {
                    let value = acc[(i - 1) * window + (j - 1 - lo_p)];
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
            AUDIO2 => (i, j) = (i - 2, j - 1),
            SCORE2 => (i, j) = (i - 1, j - 2),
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
    // A score frame can appear in several path cells (a vertical run
    // of HOLD steps: the performance dwells while the score clock
    // stands still — a fermata, a held chord, a pause). The score
    // crosses INTO that frame at the run's first audio frame, so the
    // frame's time is its earliest visit, not the mean of the whole
    // dwell. Averaging smeared every held onset into the middle of
    // its sustain (a final chord struck at 657.7 s read as 658.2 s,
    // a half second of decay late).
    let mut mapped: Vec<Option<f64>> = vec![None; score_frames];
    for &(audio_frame, score_frame) in warp {
        if score_frame < score_frames && mapped[score_frame].is_none() {
            mapped[score_frame] = Some(audio_frame as f64);
        }
    }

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
                mapped[prev_anchor].unwrap_or(0.0)
                    + (current - mapped[prev_anchor].unwrap_or(0.0)) * t,
            );
        }
        prev_anchor = frame;
    }

    NoteMap {
        audio_frames: mapped.into_iter().map(|v| v.unwrap_or(0.0)).collect(),
        hop,
    }
}

/// Alignment that also recognises printed measures the recording omits.
///
/// The ordinary alignment assumes every printed note is performed. When a
/// recording skips printed measures — a cut verse, a shortened arrangement,
/// a section the performer drops — the omitted notes have no attack to land
/// on. The warp can slide the following performed notes early, or let an
/// omitted measure's notes substitute for the next section's opening chord;
/// the playhead then runs ahead of the music even though the rest of the
/// piece is aligned.
///
/// This entry point first runs the normal alignment and checks each printed
/// measure for performed-onset support. If whole internal measures have
/// essentially no attack support, it removes their notes and re-aligns:
/// empty score frames may now collapse onto one audio frame, so the
/// performed notes on both sides stay on their real attacks. The omitted
/// notes are then merged back at the jump point — a short sweep immediately
/// before the next performed onset — keeping the timeline 1:1 with the
/// printed score while the score holds on the last performed chord through
/// the omission.
pub fn align_with_movements_recovering_omissions(
    notes: &[NoteEvent],
    audio: &ChromaFeatures,
    options: AlignmentOptions,
    movement_starts: &[f64],
    measure_spans: &[(f64, f64)],
) -> Result<AlignmentResult, AlignmentError> {
    let initial = align_with_movements_impl(notes, audio, options, movement_starts, false)?;
    let initial_quality = initial.quality(audio);
    if measure_spans.is_empty() || notes.len() < 12 {
        return Ok(initial);
    }
    let runs = detect_omitted_measure_runs(measure_spans, &initial.timeline, audio);
    if runs.is_empty() {
        return Ok(initial);
    }
    let pruned: Vec<NoteEvent> = notes
        .iter()
        .filter(|note| {
            !runs.iter().any(|&(start, end)| {
                note.start_time >= start - 1e-6 && note.start_time < end - 1e-6
            })
        })
        .cloned()
        .collect();
    if pruned.len() == notes.len() || pruned.len() < 4 {
        return Ok(initial);
    }
    let mut pruned_aligned =
        align_with_movements_impl(&pruned, audio, options, movement_starts, true)?;
    snap_groups_before_omissions(&mut pruned_aligned, audio, &runs);
    let pruned_quality = pruned_aligned.quality(audio);
    if !pruned_quality.failures().is_empty() {
        return Ok(initial);
    }
    let onset_rate = |quality: &AlignmentQuality| quality.onset_alignment_rate.unwrap_or(0.0);
    let pitch_rate = |quality: &AlignmentQuality| quality.pitch_top3_rate.unwrap_or(0.0);
    // Raw path confidence includes the per-frame empty-skip cost the
    // pruned path pays, so it can read lower than a stretched unpruned
    // path even when every performed note now sits on its real attack.
    // The per-note, onset, and pitch checks below are the meaningful
    // no-regression guard; the confidence floor is the reliability gate
    // already enforced by `pruned_quality.failures()`.
    let quality_holds = pruned_quality.confidence >= initial_quality.confidence - 0.25
        && pruned_quality.mean_note_confidence >= initial_quality.mean_note_confidence - 0.05
        && pruned_quality.median_note_confidence >= initial_quality.median_note_confidence - 0.03
        && onset_rate(&pruned_quality) >= onset_rate(&initial_quality) - 0.03
        && pitch_rate(&pruned_quality) >= pitch_rate(&initial_quality) - 0.03;
    if !quality_holds {
        return Ok(initial);
    }
    match merge_omitted_notes(audio, &initial, &pruned_aligned, &runs) {
        Some(merged) => Ok(merged),
        None => Ok(initial),
    }
}

/// Finds contiguous internal runs of printed measures whose notes do not
/// land on the recording's attacks. Deliberately strict: a run must be
/// bracketed by supported measures and each unsupported measure needs at
/// least three distinct score onsets, under 30% of them near a detected
/// attack, and weak note confidence. A strict core may grow into an
/// adjacent weak measure while the pair stays unsupported, and into
/// adjacent weak onset groups at the run edges (an omission that starts or
/// ends mid-measure) unless that group has its own later voiced attack.
/// Anything less is left to the normal alignment/excerpt machinery.
fn detect_omitted_measure_runs(
    measures: &[(f64, f64)],
    timeline: &AlignedTimeline,
    audio: &ChromaFeatures,
) -> Vec<(f64, f64)> {
    const MIN_GROUPS: usize = 3;
    const MAX_HIT_FRACTION: f64 = 0.30;
    const MAX_MEAN_CONFIDENCE: f64 = 0.70;
    const ATTACK_TOLERANCE_SECONDS: f64 = 0.08;
    let attacks = &timeline.audio_attack_times;
    if attacks.len() < 2 || measures.len() < 3 {
        return Vec::new();
    }
    let mut sorted: Vec<&AlignedNoteEvent> = timeline.notes.iter().collect();
    sorted.sort_by(|a, b| {
        a.score_start
            .partial_cmp(&b.score_start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // One entry per printed onset group: (score_start, earliest audio start,
    // strongest member confidence).
    let mut groups: Vec<(f64, f64, f64)> = Vec::new();
    for note in sorted {
        let key = (note.score_start * 1e4).round();
        match groups.last_mut() {
            Some((start, audio_start, confidence)) if (*start * 1e4).round() == key => {
                *audio_start = audio_start.min(note.audio_start);
                *confidence = confidence.max(f64::from(note.confidence));
            }
            _ => groups.push((
                note.score_start,
                note.audio_start,
                f64::from(note.confidence),
            )),
        }
    }
    let near_attack = |time: f64| -> bool {
        let index = attacks.partition_point(|&attack| attack < time);
        let after = attacks
            .get(index)
            .is_some_and(|&attack| attack - time <= ATTACK_TOLERANCE_SECONDS);
        let before = index
            .checked_sub(1)
            .and_then(|previous| attacks.get(previous))
            .is_some_and(|&attack| time - attack <= ATTACK_TOLERANCE_SECONDS);
        after || before
    };
    const WEAK_HIT_FRACTION: f64 = 0.50;
    let total = audio.frames.len();
    let hop = audio.hop_time;
    let presence_fit = |pcs: &[usize], time: f64| -> Option<f64> {
        if total == 0 || hop <= 0.0 || pcs.is_empty() {
            return None;
        }
        let frame = ((time / hop).round().max(0.0) as usize).min(total - 1);
        let lo = frame.saturating_sub(2);
        let hi = (frame + 8).min(total - 1);
        let mut sum = 0.0;
        for &pc in pcs {
            let presence = audio.frames[lo..=hi]
                .iter()
                .map(|f| f64::from(f[pc]))
                .fold(0.0_f64, f64::max);
            if presence < 0.08 {
                return None;
            }
            sum += presence;
        }
        Some(sum / pcs.len().max(1) as f64)
    };
    let relaxed_presence_fit = |pcs: &[usize], time: f64| -> Option<f64> {
        if total == 0 || hop <= 0.0 || pcs.is_empty() {
            return None;
        }
        let frame = ((time / hop).round().max(0.0) as usize).min(total - 1);
        let lo = frame.saturating_sub(2);
        let hi = (frame + 8).min(total - 1);
        let mut present = Vec::new();
        for &pc in pcs {
            let presence = audio.frames[lo..=hi]
                .iter()
                .map(|f| f64::from(f[pc]))
                .fold(0.0_f64, f64::max);
            if presence >= 0.08 {
                present.push(presence);
            }
        }
        if pcs.len() >= 3 {
            if present.len() + 1 < pcs.len() || present.is_empty() {
                return None;
            }
        } else if present.len() < pcs.len() {
            return None;
        }
        Some(present.iter().sum::<f64>() / present.len() as f64)
    };
    let mut stats: Vec<Option<(usize, usize, f64)>> = vec![None; measures.len()];
    let mut unsupported = vec![false; measures.len()];
    for (index, &(start, end)) in measures.iter().enumerate() {
        if end <= start + 1e-6 {
            continue;
        }
        let mut count = 0_usize;
        let mut hits = 0_usize;
        let mut confidence_sum = 0.0_f64;
        for &(score_start, audio_start, confidence) in &groups {
            if score_start >= start - 1e-6 && score_start < end - 1e-6 {
                count += 1;
                confidence_sum += confidence;
                if near_attack(audio_start) {
                    hits += 1;
                }
            }
        }
        if count >= MIN_GROUPS {
            let hit_fraction = hits as f64 / count as f64;
            let mean_confidence = confidence_sum / count as f64;
            stats[index] = Some((count, hits, confidence_sum));
            unsupported[index] =
                hit_fraction < MAX_HIT_FRACTION && mean_confidence < MAX_MEAN_CONFIDENCE;
        }
    }
    // A strict core can bleed forward/backward into a neighboring measure
    // that is itself weak — e.g. sparse notes stolen by the next performed
    // chord's attack, which leaves the measure above the single-measure
    // hit floor though the pair as a whole is clearly unsupported.
    let weak = |index: usize| -> bool {
        stats[index].is_some_and(|(count, hits, confidence_sum)| {
            (hits as f64 / count as f64) <= WEAK_HIT_FRACTION
                && (confidence_sum / count as f64) < MAX_MEAN_CONFIDENCE
        })
    };
    loop {
        let mut changed = false;
        let mut index = 0_usize;
        while index < measures.len() {
            if !unsupported[index] {
                index += 1;
                continue;
            }
            let first = index;
            while index < measures.len() && unsupported[index] {
                index += 1;
            }
            let last = index - 1;
            for neighbor in [first.checked_sub(1), (last + 1 < measures.len()).then_some(last + 1)]
                .into_iter()
                .flatten()
            {
                if unsupported[neighbor] || !weak(neighbor) {
                    continue;
                }
                let lo = neighbor.min(first);
                let hi = neighbor.max(last);
                let mut count = 0_usize;
                let mut hits = 0_usize;
                let mut confidence_sum = 0.0_f64;
                let mut valid = true;
                for i in lo..=hi {
                    match stats[i] {
                        Some((c, h, s)) => {
                            count += c;
                            hits += h;
                            confidence_sum += s;
                        }
                        None => {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid
                    && count >= MIN_GROUPS
                    && (hits as f64 / count as f64) < MAX_HIT_FRACTION
                    && (confidence_sum / count as f64) < MAX_MEAN_CONFIDENCE
                {
                    unsupported[neighbor] = true;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let mut runs = Vec::new();
    let mut index = 0_usize;
    while index < unsupported.len() {
        if !unsupported[index] {
            index += 1;
            continue;
        }
        let first = index;
        while index < unsupported.len() && unsupported[index] {
            index += 1;
        }
        let last = index - 1;
        // Only internal omissions: a leading/trailing cut is the excerpt /
        // recording-window machinery's job, not a hole in the middle.
        if first == 0 || last + 1 >= measures.len() {
            continue;
        }
        let mut run_start = measures[first].0;
        let mut run_end = measures[last].1;
        // Omissions can start or end mid-measure. Extend across adjacent
        // onset groups that are themselves weak (not on any attack and
        // low confidence), without crossing into a supported group.
        let previous_measure_start = measures[first - 1].0;
        let mut gi = groups.partition_point(|group| group.0 < run_start - 1e-6);
        while gi > 0 {
            let (score_start, audio_start, confidence) = groups[gi - 1];
            if score_start < previous_measure_start - 1e-6 {
                break;
            }
            if near_attack(audio_start) || confidence >= MAX_MEAN_CONFIDENCE {
                break;
            }
            let mut pcs: Vec<usize> = timeline
                .notes
                .iter()
                .filter(|note| (note.score_start - score_start).abs() <= 1e-6)
                .map(|note| usize::from(note.pitch % 12))
                .collect();
            pcs.sort_unstable();
            pcs.dedup();
            let current_fit = presence_fit(&pcs, audio_start);
            let next_group = groups.iter().find(|group| group.0 >= run_end - 1e-6);
            let t_next = next_group.map(|group| group.1).unwrap_or(f64::INFINITY);
            let mut next_pcs: Vec<usize> = next_group
                .map(|group| {
                    timeline
                        .notes
                        .iter()
                        .filter(|note| (note.score_start - group.0).abs() <= 1e-6)
                        .map(|note| usize::from(note.pitch % 12))
                        .collect()
                })
                .unwrap_or_default();
            next_pcs.sort_unstable();
            next_pcs.dedup();
            let voiced_later = attacks
                .iter()
                .copied()
                .filter(|&attack| attack > audio_start + 0.08 && attack < t_next - 0.02)
                .filter_map(|attack| presence_fit(&pcs, attack).map(|fit| (attack, fit)))
                .filter(|&(_attack, fit)| {
                    fit >= 0.40 && current_fit.is_none_or(|current| fit >= current + 0.08)
                })
                .filter(|&(attack, fit)| {
                    relaxed_presence_fit(&next_pcs, attack)
                        .is_none_or(|next_fit| next_fit < 0.40 || next_fit < fit + 0.05)
                })
                .max_by(|a, b| a.1.total_cmp(&b.1));
            if voiced_later.is_some() {
                break;
            }
            run_start = score_start;
            gi -= 1;
        }
        if last + 1 < measures.len() {
            let next_measure_end = measures[last + 1].1;
            let mut gi = groups.partition_point(|group| group.0 < run_end - 1e-6);
            let start_gi = gi;
            let mut stopped_on_supported = false;
            while gi < groups.len() {
                let (score_start, audio_start, confidence) = groups[gi];
                if score_start >= next_measure_end - 1e-6 {
                    break;
                }
                if near_attack(audio_start) || confidence >= MAX_MEAN_CONFIDENCE {
                    run_end = score_start;
                    stopped_on_supported = true;
                    break;
                }
                gi += 1;
            }
            if !stopped_on_supported && gi > start_gi {
                run_end = next_measure_end;
            }
        }
        if run_end > run_start + 1e-6 {
            runs.push((run_start, run_end));
        }
    }
    runs
}

/// The last performed chord before an omitted stretch can still be parked on
/// an earlier decay/attack of the same pitch classes by the raw warp (the
/// empty stretch after it collapses cheaply, so the warp has no reason to
/// move it), or be pushed late onto a chord that merely shares one of its
/// pitch classes. Once the omitted measures are known, give the boundary
/// group one focused rescue: if an attack around it voices its chord clearly
/// better, move it there. Moving it earlier may collide with the preceding
/// printed group(s); each displaced group is moved back to the best earlier
/// attack that voices it, keeping score order intact.
fn snap_groups_before_omissions(
    aligned: &mut AlignmentResult,
    audio: &ChromaFeatures,
    runs: &[(f64, f64)],
) {
    const ABSENT_FLOOR: f64 = 0.08;
    const REQUIRED_FIT: f64 = 0.40;
    const REQUIRED_GAIN: f64 = 0.08;
    let total = audio.frames.len();
    let hop = audio.hop_time;
    if total == 0 || hop <= 0.0 || aligned.timeline.audio_attack_times.len() < 2 {
        return;
    }
    // Distinct performed score onsets and their earliest current audio start.
    let mut groups: Vec<(f64, f64)> = Vec::new();
    {
        let mut sorted: Vec<&AlignedNoteEvent> = aligned.timeline.notes.iter().collect();
        sorted.sort_by(|a, b| {
            a.score_start
                .partial_cmp(&b.score_start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for note in sorted {
            match groups.last_mut() {
                Some((start, audio_start))
                    if (*start * 1e4).round() == (note.score_start * 1e4).round() =>
                {
                    *audio_start = audio_start.min(note.audio_start);
                }
                _ => groups.push((note.score_start, note.audio_start)),
            }
        }
    }
    let presence_fit = |pcs: &[usize], time: f64| -> Option<f64> {
        let frame = ((time / hop).round().max(0.0) as usize).min(total - 1);
        let lo = frame.saturating_sub(2);
        let hi = (frame + 8).min(total - 1);
        let mut sum = 0.0;
        for &pc in pcs {
            let presence = audio.frames[lo..=hi]
                .iter()
                .map(|f| f64::from(f[pc]))
                .fold(0.0_f64, f64::max);
            if presence < ABSENT_FLOOR {
                return None;
            }
            sum += presence;
        }
        Some(sum / pcs.len().max(1) as f64)
    };
    let pcs_at = |score_start: f64| -> Vec<usize> {
        let mut pcs: Vec<usize> = aligned
            .timeline
            .notes
            .iter()
            .filter(|note| (note.score_start - score_start).abs() <= 1e-6)
            .map(|note| usize::from(note.pitch % 12))
            .collect();
        pcs.sort_unstable();
        pcs.dedup();
        pcs
    };
    // Plans: (left neighbor group index, moved (score, new attack) pairs).
    let mut plans: Vec<(Option<usize>, Vec<(f64, f64)>)> = Vec::new();
    for &(run_start, run_end) in runs {
        let gi_prev = groups.partition_point(|group| group.0 < run_start - 1e-6);
        if gi_prev == 0 {
            continue;
        }
        let prev_idx = gi_prev - 1;
        let (s_prev, current) = groups[prev_idx];
        let gi_next = groups.partition_point(|group| group.0 < run_end - 1e-6);
        let Some(&(_s_next, t_next)) = groups.get(gi_next) else {
            continue;
        };
        if t_next <= current + 0.12 {
            continue;
        }
        let pcs = pcs_at(s_prev);
        if pcs.is_empty() {
            continue;
        }
        let current_fit = presence_fit(&pcs, current);
        // Candidate attacks: the original forward scan between the boundary
        // group and the next performed onset, plus earlier attacks between
        // the preceding group's position and this one (where a boundary
        // group pushed late by the warp actually belongs). Keep clear of
        // earlier groups' already-good positions while still allowing the
        // immediately preceding group's attack so the collision can be
        // resolved by moving it back.
        let mut candidates: Vec<(f64, f64)> = Vec::new();
        for &attack in &aligned.timeline.audio_attack_times {
            let is_forward = attack > current + 0.08 && attack < t_next - 0.02;
            let is_backward = attack < current - 0.08
                && prev_idx > 0
                && attack >= groups[prev_idx - 1].1 - 0.02;
            if !is_forward && !is_backward {
                continue;
            }
            let Some(fit) = presence_fit(&pcs, attack) else {
                continue;
            };
            if fit < REQUIRED_FIT
                || current_fit.is_some_and(|current_fit| fit < current_fit + REQUIRED_GAIN)
            {
                continue;
            }
            candidates.push((attack, fit));
        }
        if candidates.is_empty() {
            continue;
        }
        candidates.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| b.0.total_cmp(&a.0))
        });
        for &(attack, _fit) in &candidates {
            // Resolve any score-order collision by relocating the displaced
            // preceding group(s) to the best earlier attack that voices
            // them.
            let mut plan: Vec<(f64, f64)> = vec![(s_prev, attack)];
            let mut limit = attack;
            let mut ok = true;
            let mut cursor = prev_idx;
            while cursor > 0 {
                cursor -= 1;
                let (score, current_time) = groups[cursor];
                if current_time < limit - 0.02 {
                    break;
                }
                let displaced_pcs = pcs_at(score);
                let lower = if cursor > 0 {
                    groups[cursor - 1].1 + 0.02
                } else {
                    f64::NEG_INFINITY
                };
                let upper = limit - 0.02;
                let mut best: Option<(f64, f64)> = None;
                for &candidate in &aligned.timeline.audio_attack_times {
                    if candidate <= lower || candidate >= upper {
                        continue;
                    }
                    let Some(fit) = presence_fit(&displaced_pcs, candidate) else {
                        continue;
                    };
                    if fit < REQUIRED_FIT {
                        continue;
                    }
                    if best.is_none_or(|(best_time, best_fit)| {
                        fit > best_fit + 0.05
                            || ((fit - best_fit).abs() <= 0.05 && candidate > best_time)
                    }) {
                        best = Some((candidate, fit));
                    }
                }
                let Some((new_attack, _)) = best else {
                    ok = false;
                    break;
                };
                plan.push((score, new_attack));
                limit = new_attack;
            }
            if ok {
                // The left neighbor is the group just before the earliest
                // moved group.
                let earliest_score = plan.iter().map(|m| m.0).fold(f64::INFINITY, f64::min);
                let earliest_idx = groups
                    .partition_point(|group| group.0 < earliest_score - 1e-6);
                plans.push((earliest_idx.checked_sub(1), plan));
                break;
            }
        }
    }

    // Apply note moves (all plans) first, then rebuild the playhead map over
    // each moved span from the updated note anchors.
    for (_, plan) in &plans {
        for &(score, attack) in plan {
            for note in &mut aligned.timeline.notes {
                if (note.score_start - score).abs() <= 1e-6 {
                    let shift = attack - note.audio_start;
                    note.audio_start = attack;
                    note.audio_end = (note.audio_end + shift).max(attack + 0.05);
                }
            }
        }
    }
    let hop = aligned.timeline.score_hop_time;
    let offset = aligned.timeline.score_time_offset;
    let map_len = aligned.timeline.score_to_audio.len();
    if hop > 0.0 && map_len > 0 {
        let group_time = |score: f64| -> Option<f64> {
            aligned
                .timeline
                .notes
                .iter()
                .filter(|note| (note.score_start - score).abs() <= 1e-6)
                .map(|note| note.audio_start)
                .fold(None, |acc: Option<f64>, t| Some(acc.map_or(t, |a| a.min(t))))
        };
        for (left_idx, plan) in &plans {
            let mut anchors: Vec<(f64, f64)> = Vec::new();
            if let Some(left_idx) = *left_idx {
                if let Some((score, _)) = groups.get(left_idx) {
                    if let Some(time) = group_time(*score) {
                        anchors.push((*score, time));
                    }
                }
            }
            let mut sorted_plan: Vec<(f64, f64)> = plan.clone();
            sorted_plan.sort_by(|a, b| a.0.total_cmp(&b.0));
            for (score, _) in &sorted_plan {
                if let Some(time) = group_time(*score) {
                    anchors.push((*score, time));
                }
            }
            anchors.sort_by(|a, b| a.0.total_cmp(&b.0));
            anchors.dedup_by(|a, b| (a.0 - b.0).abs() <= 1e-9);
            for pair in anchors.windows(2) {
                let (s0, t0) = pair[0];
                let (s1, t1) = pair[1];
                if s1 <= s0 + 1e-9 {
                    continue;
                }
                let f0 = ((((s0 - offset).max(0.0)) / hop).floor() as usize).min(map_len - 1);
                let f1 = ((((s1 - offset).max(0.0)) / hop).ceil() as usize).min(map_len - 1);
                for frame in f0..=f1 {
                    let printed_score = frame as f64 * hop + offset;
                    let weight = ((printed_score - s0) / (s1 - s0)).clamp(0.0, 1.0);
                    aligned.timeline.score_to_audio[frame] = t0 + (t1 - t0) * weight;
                }
            }
        }
    }
    // Enforce monotone map after the span fills.
    if hop > 0.0 && map_len > 0 {
        let mut last = 0.0_f64;
        for value in &mut aligned.timeline.score_to_audio {
            if *value < last {
                *value = last;
            }
            last = *value;
        }
    }
}

/// Rebuilds the full 1:1 note timeline after omitted measures were removed
/// for re-alignment. Omitted notes collapse into a short sweep immediately
/// before the next performed onset; notes from the preceding performed
/// material are extended to hold until that sweep so the last real chord
/// stays lit through the omission.
fn merge_omitted_notes(
    audio: &ChromaFeatures,
    initial: &AlignmentResult,
    pruned: &AlignmentResult,
    runs: &[(f64, f64)],
) -> Option<AlignmentResult> {
    let mut anchors: Vec<(f64, f64)> = Vec::new();
    {
        let mut sorted: Vec<&AlignedNoteEvent> = pruned.timeline.notes.iter().collect();
        sorted.sort_by(|a, b| {
            a.score_start
                .partial_cmp(&b.score_start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for note in sorted {
            match anchors.last_mut() {
                Some((start, audio_start))
                    if (*start * 1e4).round() == (note.score_start * 1e4).round() =>
                {
                    *audio_start = audio_start.min(note.audio_start);
                }
                _ => anchors.push((note.score_start, note.audio_start)),
            }
        }
    }
    let mut kept_by_key: std::collections::HashMap<(u64, u8, u16), AlignedNoteEvent> =
        std::collections::HashMap::with_capacity(pruned.timeline.notes.len());
    for note in &pruned.timeline.notes {
        kept_by_key.insert(
            (note.score_start.to_bits(), note.pitch, note.track),
            note.clone(),
        );
    }
    let run_for = |score_start: f64| -> Option<usize> {
        runs.iter()
            .position(|&(start, end)| score_start >= start - 1e-6 && score_start < end - 1e-6)
    };
    let sweep_of = |start: f64, end: f64| -> Option<(f64, f64, f64, f64, f64, f64)> {
        let (s_prev, t_prev) = anchors
            .iter()
            .copied()
            .filter(|&(score, _)| score < start - 1e-6)
            .last()?;
        let (s_next, t_next) = anchors
            .iter()
            .copied()
            .find(|&(score, _)| score >= end - 1e-6)?;
        if s_next <= s_prev + 1e-6 || t_next <= t_prev + 1e-6 {
            return None;
        }
        let span = t_next - t_prev;
        let sweep = (span * 0.1).clamp(0.02, 0.12).min(span);
        Some((s_prev, t_prev, s_next, t_next, sweep, t_next - sweep))
    };

    let mut merged_notes: Vec<AlignedNoteEvent> = Vec::with_capacity(initial.timeline.notes.len());
    for note in &initial.timeline.notes {
        if let Some(run_index) = run_for(note.score_start) {
            let (start, end) = runs[run_index];
            let (s_prev, _t_prev, s_next, t_next, sweep, sweep_start) = sweep_of(start, end)?;
            let score_span = s_next - s_prev;
            let position = ((note.score_start - s_prev) / score_span).clamp(0.0, 1.0);
            let end_position = ((note.score_end - s_prev) / score_span).clamp(0.0, 1.0);
            let audio_start = (sweep_start + sweep * position).min(t_next - 1e-4);
            let audio_end = (sweep_start + sweep * end_position)
                .max(audio_start + 0.002)
                .min(t_next);
            let midpoint = (audio_start + audio_end) * 0.5;
            let confidence = omission_confidence(audio, note.pitch, midpoint);
            merged_notes.push(AlignedNoteEvent {
                pitch: note.pitch,
                audio_start,
                audio_end,
                score_start: note.score_start,
                score_end: note.score_end,
                velocity: note.velocity,
                track: note.track,
                confidence,
            });
        } else {
            let kept = kept_by_key.get(&(note.score_start.to_bits(), note.pitch, note.track))?;
            merged_notes.push(kept.clone());
        }
    }
    // Hold the last performed material across each omission until the sweep
    // starts; only notes whose score extent reaches past the previous anchor
    // are affected, so ordinary note windows stay untouched.
    for &(start, end) in runs {
        let (s_prev, _t_prev, s_next, t_next, _sweep, sweep_start) = sweep_of(start, end)?;
        for note in &mut merged_notes {
            if note.score_start < s_next - 1e-6
                && note.score_start >= s_prev - 1e-6
                && note.score_end > s_prev + 1e-6
                && note.audio_start < sweep_start
            {
                note.audio_end = note.audio_end.max(sweep_start).min(t_next);
            }
        }
    }

    // Playhead map: hold the score position on the last performed material
    // through the omission, then jump to the next performed onset.
    let mut score_to_audio = pruned.timeline.score_to_audio.clone();
    let hop = pruned.timeline.score_hop_time;
    if hop > 0.0 && !score_to_audio.is_empty() {
        for &(start, end) in runs {
            let (s_prev, _t_prev, s_next, _t_next, sweep, sweep_start) = sweep_of(start, end)?;
            let offset = pruned.timeline.score_time_offset;
            let first = ((((s_prev - offset).max(0.0)) / hop).round() as usize + 1)
                .min(score_to_audio.len());
            let last = ((((s_next - offset).max(0.0)) / hop).round() as usize)
                .max(first)
                .min(score_to_audio.len());
            let score_span = s_next - s_prev;
            for (frame, value) in score_to_audio[first..last].iter_mut().enumerate() {
                let printed_score = (first + frame) as f64 * hop + offset;
                let position = ((printed_score - s_prev) / score_span).clamp(0.0, 1.0);
                *value = sweep_start + sweep * position;
            }
        }
        let mut last = 0.0_f64;
        for value in &mut score_to_audio {
            if *value < last {
                *value = last;
            }
            last = *value;
        }
    }
    let timeline = AlignedTimeline::new(
        merged_notes,
        initial.timeline.audio_duration,
        initial.timeline.sample_rate,
        pruned.timeline.warp_path.clone(),
    )
    .with_score_map(score_to_audio, hop)
    .with_audio_attacks(pruned.timeline.audio_attack_times.clone())
    .with_music_span(pruned.timeline.music_start, pruned.timeline.music_end);
    let mut timeline = timeline;
    timeline.score_time_offset = pruned.timeline.score_time_offset;
    Some(AlignmentResult {
        timeline,
        mean_path_cost: pruned.mean_path_cost,
    })
}

/// Per-note confidence at a merged omission's sweep position: the note's
/// own harmonic chroma pattern against the audio around its midpoint.
fn omission_confidence(audio: &ChromaFeatures, pitch: u8, time: f64) -> f32 {
    let total = audio.frames.len();
    if total == 0 || audio.hop_time <= 0.0 {
        return 0.0;
    }
    let mid = ((time / audio.hop_time)
        .round()
        .clamp(0.0, (total - 1) as f64)) as usize;
    let pattern = note_chroma_pattern(pitch);
    let mut best = 0.0_f64;
    for offset in 0..=6_usize {
        let frame = (mid + offset).saturating_sub(3).min(total - 1);
        best = best.max(1.0 - cosine_cost(&audio.frames[frame], &pattern));
    }
    best.clamp(0.0, 1.0) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_audio_features::{extract_chroma, ChromaFeatures, ChromaOptions};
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
                let envelope_in = ((i as f64 - note.start_time * rate) / fade).clamp(0.0, 1.0);
                let envelope_out = ((note.end_time * rate - i as f64) / fade).clamp(0.0, 1.0);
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
        let quality = result.quality(&chroma);
        assert!(
            quality.failures().is_empty(),
            "matched pair must pass the reliability guard: {}",
            quality.summary()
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
            .map(|(k, &pitch)| note(pitch, 0.4 + 0.5 * k as f64, 0.4 + 0.5 * k as f64 + 0.5))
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
        assert!(warp.len() * 2 >= chroma.frames.len().max(m));
        for pair in warp.windows(2) {
            assert!(
                pair[1].0 >= pair[0].0 && pair[1].1 >= pair[0].1,
                "warp {pair:?}"
            );
        }
        assert!(
            recovered_starts.windows(2).all(|w| w[0] < w[1]),
            "warped onsets must stay in performance order"
        );
    }

    #[test]
    fn an_extra_audio_pause_does_not_drop_segmented_movement_anchors() {
        // Two movements; the recording leaves a long pause between them
        // AND another long pause inside the second movement before its
        // final two notes. The audio therefore has three attack-free
        // slices for two movements. The segmented warp must still run:
        // an extra slice no movement boundary claims must be dropped,
        // not reject the whole fit and let the global warp spread the
        // second movement's opening into the preceding pause.
        let mut score = Vec::new();
        let first = [60u8, 62, 64, 65, 67, 69, 71, 72];
        let second = [72u8, 74, 76, 77, 79, 81, 83, 84];
        for (k, &pitch) in first.iter().enumerate() {
            let t = 0.5 * k as f64;
            score.push(note(pitch, t, t + 0.5));
        }
        for (k, &pitch) in second.iter().enumerate() {
            let t = 4.0 + 0.5 * k as f64;
            score.push(note(pitch, t, t + 0.5));
        }
        let mut performance = Vec::new();
        for (k, &pitch) in first.iter().enumerate() {
            let t = 0.5 * k as f64;
            performance.push(note(pitch, t, t + 0.45));
        }
        for (k, &pitch) in second.iter().enumerate() {
            let t = if k < 2 {
                10.0 + 0.5 * k as f64
            } else {
                18.0 + 0.5 * (k - 2) as f64
            };
            performance.push(note(pitch, t, t + 0.45));
        }
        let chroma = chroma_of(&render_harmonic(&performance, RATE));
        let result = align_with_movements(
            &score,
            &chroma,
            AlignmentOptions::default(),
            &[0.0, 4.0],
        )
        .unwrap();
        let second_open = result
            .timeline
            .notes
            .iter()
            .find(|n| (n.score_start - 4.0).abs() < 1e-9 && n.pitch == 72)
            .expect("second movement opening");
        assert!(
            (second_open.audio_start - 10.0).abs() < 0.12,
            "second movement must jump to its real re-entry at 10.0s, got {:.3}",
            second_open.audio_start
        );
        let first_close = result
            .timeline
            .notes
            .iter()
            .find(|n| (n.score_start - 3.5).abs() < 1e-9 && n.pitch == 72)
            .expect("first movement closing note");
        assert!(
            first_close.audio_end < 8.0,
            "first movement's final note must not stay lit across the long pause to 10.0s: {:.3}",
            first_close.audio_end
        );
        let second_close = result
            .timeline
            .notes
            .iter()
            .find(|n| (n.score_start - 7.5).abs() < 1e-9 && n.pitch == 84)
            .expect("second movement closing note");
        assert!(
            (second_close.audio_start - 20.5).abs() < 0.12,
            "closing note must stay on its own late attack at 20.5s, got {:.3}",
            second_close.audio_start
        );
    }

    #[test]
    fn proven_knots_never_compress_below_a_third_of_the_score_gap() {
        // The measure-6 collapse: shift competition stacked three onsets
        // a beat apart onto one audio instant — a same-pitch re-attack's
        // content plateau begins at the previous chord's attack (the
        // chord rings its pitch), so every round walked the onsets
        // backward while their base fit "improved". The curve's knots
        // must keep a third of the notated gap (loose enough for genuine
        // fast dotted figures, tight enough that the score→audio map can
        // never go flat).
        let mut knots = vec![
            (6.50, 1.97, 6.50),  // lands 8.47 (chord, locked)
            (7.50, -0.40, 8.91), // walked onto the chord: would land 8.51
            (7.75, -0.56, 9.07), // ditto
            (8.00, -0.81, 9.32), // ditto
        ];
        enforce_min_gaps(&mut knots);
        let at = |k: &(f64, f64, f64)| k.2 + k.1;
        assert!((at(&knots[0]) - 8.47).abs() < 1e-9, "first knot untouched");
        assert!(
            at(&knots[1]) >= 8.47 + 1.0 / 3.0 - 1e-9,
            "one-beat gap holds a third of its score distance: {}",
            at(&knots[1])
        );
        assert!(at(&knots[2]) >= at(&knots[1]) + 1.0 / 12.0 - 1e-9);
        assert!(at(&knots[3]) >= at(&knots[2]) + 1.0 / 12.0 - 1e-9);
        // Sorted by score regardless of input order.
        assert!(knots.windows(2).all(|w| w[0].0 <= w[1].0));
    }

    #[test]
    fn a_teleported_held_chord_heals_to_its_score_extent_at_local_tempo() {
        // The finale collapse: the warp freezes the audio clock across
        // a held chord's whole score extent (florid audio the score
        // doesn't have), the note map goes flat, and the chord's
        // window collapses to start == end. The healer must give it
        // the extent back at the surrounding honest tempo — capped by
        // the next attack in its own track — without ever moving a
        // start or touching a healthy window.
        let hop = 0.01_f64;
        // Score 0–15 s. Linear 0–10 at slope 1.6, flat 10–11.5 (the
        // teleport), linear 11.5–12 slope 4, flat 12–13.5, linear
        // 13.5–14 slope 4, then slope 0.5 to the end (audio caps 25).
        let map_at = |score: f64| -> f64 {
            if score < 10.0 {
                score * 1.6
            } else if score < 11.5 {
                16.0
            } else if score < 12.0 {
                16.0 + (score - 11.5) * 4.0
            } else if score < 13.5 {
                18.0
            } else if score < 14.0 {
                18.0 + (score - 13.5) * 4.0
            } else {
                20.0 + (score - 14.0) * 0.5
            }
        };
        let score_to_audio: Vec<f64> = (0..1501).map(|frame| map_at(frame as f64 * hop)).collect();
        let note =
            |track: u16, score_start: f64, score_end: f64, start: f64, end: f64| AlignedNoteEvent {
                pitch: 60,
                audio_start: start,
                audio_end: end,
                score_start,
                score_end,
                velocity: 80,
                track,
                confidence: 0.5,
            };
        let mut aligned = vec![
            // The teleported held chord: extent 1.5, window zero.
            note(0, 10.0, 11.5, 16.0, 16.0),
            // Same teleport, other track, no later same-track note:
            // uncapped by attacks, capped by the audio duration.
            note(1, 10.0, 11.0, 16.0, 16.0),
            // Healthy window inside honest slope — must stay.
            note(0, 11.5, 13.0, 20.0, 23.0),
            // Second teleport, last note of its track.
            note(1, 12.0, 13.5, 18.0, 18.0),
            // A short healthy staccato note — must stay.
            note(0, 14.2, 14.4, 20.6, 20.8),
        ];
        let healed = heal_collapsed_windows(&mut aligned, &score_to_audio, hop, 25.0, &[]);
        assert_eq!(healed, 3, "the three collapsed windows heal");
        // Track 0: slope at 10.75 read at half-width 0.5 is flat; at
        // 1.0 map(9.75..11.75) = 15.6..17.0 → slope 0.7 → expected
        // 1.5 × 0.7 = 1.05 → end 16.0 + 1.05, capped by the next
        // track-0 attack (20.0, not binding).
        assert!(
            (aligned[0].audio_end - 17.05).abs() < 1e-6,
            "held chord heals to extent × local tempo: {}",
            aligned[0].audio_end
        );
        assert!(
            (aligned[0].audio_start - 16.0).abs() < 1e-9,
            "start untouched"
        );
        // Track 1: slope at 10.5 read at half-width 1.0
        // = (16.0 − 15.2) / 2 = 0.4 → expected 1.0 × 0.4 = 0.4 →
        // end 16.4; no later track-1 note, audio 25 doesn't bind.
        assert!((aligned[1].audio_end - 16.4).abs() < 1e-6);
        // The last track-1 note: half-width 0.5 flat; 1.0 reads
        // map(11.75..13.75) = 17.0..19.0 → slope 1.0 → expected
        // 1.5 × 1.0 = 1.5 → end 18 + 1.5 = 19.5.
        assert!((aligned[3].audio_end - 19.5).abs() < 1e-6);
        // Healthy windows untouched.
        assert!((aligned[2].audio_end - 23.0).abs() < 1e-9);
        assert!((aligned[4].audio_end - 20.8).abs() < 1e-9);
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
        let quality = result.quality(&chroma);
        assert!(
            !quality.failures().is_empty(),
            "mismatched melodies must fail the note-level reliability guard: {}",
            quality.summary()
        );
    }

    #[test]
    fn excerpt_search_finds_the_played_span_and_slice_aligns_cleanly() {
        // 20-note score; the recording performs only notes 6..16.
        let pitches = [
            60u8, 62, 64, 65, 67, 69, 71, 72, 74, 76, 77, 79, 81, 79, 77, 76, 74, 72, 71, 69,
        ];
        let score: Vec<NoteEvent> = pitches
            .iter()
            .enumerate()
            .map(|(k, &pitch)| note(pitch, 0.45 * k as f64, 0.45 * k as f64 + 0.45))
            .collect();
        // Audio is only the middle excerpt, on the excerpt's own clock
        // (the recognisable case: a promo clip of part of the piece).
        let excerpt_notes: Vec<NoteEvent> = score[6..16]
            .iter()
            .map(|n| {
                note(
                    n.pitch,
                    n.start_time - score[6].start_time,
                    n.end_time - score[6].start_time,
                )
            })
            .collect();
        let chroma = chroma_of(&render_harmonic(&excerpt_notes, RATE));

        let span = find_score_excerpt(&score, &chroma, AlignmentOptions::default())
            .expect("the played span must be nominated");
        assert!(
            span.first_note <= 6 && span.end_note >= 16,
            "candidate must cover the played notes (with padding): {span:?}"
        );
        let offset = score[6].start_time;
        let shifted: Vec<NoteEvent> = score[6..16]
            .iter()
            .map(|n| note(n.pitch, n.start_time - offset, n.end_time - offset))
            .collect();
        let aligned = align(&shifted, &chroma, AlignmentOptions::default()).unwrap();
        let quality = aligned.quality(&chroma);
        assert!(
            quality.failures().is_empty(),
            "the nominated excerpt must pass the reliability guard: {}",
            quality.summary()
        );
    }

    #[test]
    fn recording_window_finds_the_piece_inside_a_sneak_peek_medley() {
        // A two-page hymn (~9 s at printed tempo) performed slower
        // (~1.35x) with unrelated music before and after it, as in a
        // songbook sneak-peek video. The global alignment stretches the
        // score across everything and fails; the recording-window search
        // must isolate the performance span and align cleanly there.
        let pitches = [
            60u8, 62, 64, 65, 67, 69, 71, 72, 74, 76, 77, 79, 81, 79, 77, 76, 74, 72, 71, 69,
        ];
        let score: Vec<NoteEvent> = pitches
            .iter()
            .enumerate()
            .map(|(k, &pitch)| note(pitch, 0.45 * k as f64, 0.45 * k as f64 + 0.45))
            .collect();
        const STRETCH: f64 = 1.35;
        const LEAD: f64 = 5.0;
        let performance: Vec<NoteEvent> = score
            .iter()
            .map(|n| {
                note(
                    n.pitch,
                    LEAD + STRETCH * n.start_time,
                    LEAD + STRETCH * n.end_time,
                )
            })
            .collect();
        let other_pitches = [61u8, 63, 66, 68, 70, 73, 75, 78];
        let mut recording = Vec::new();
        for k in 0..12 {
            let pitch = other_pitches[k % other_pitches.len()];
            recording.push(note(pitch, 0.4 * k as f64, 0.4 * k as f64 + 0.4));
        }
        let after_start = LEAD + STRETCH * 9.0;
        for k in 0..22 {
            let pitch = other_pitches[(k + 3) % other_pitches.len()];
            recording.push(note(
                pitch,
                after_start + 0.45 * k as f64,
                after_start + 0.45 * k as f64 + 0.45,
            ));
        }
        recording.extend(performance.iter().cloned());
        recording.sort_by(|a, b| a.start_time.total_cmp(&b.start_time));
        let mut chroma = chroma_of(&render_harmonic(&recording, RATE));
        chroma.onset_strength.clear();

        let global = align(&score, &chroma, AlignmentOptions::default()).unwrap();
        assert!(
            !global.quality(&chroma).failures().is_empty(),
            "the full-recording alignment must fail its gate: {}",
            global.quality(&chroma).summary()
        );

        let window = find_recording_window(&score, &chroma, AlignmentOptions::default())
            .expect("the performed span must be nominated");
        let hop = chroma.hop_time;
        let window_start = window.start_frame as f64 * hop;
        let window_end = window.end_frame as f64 * hop;
        assert!(
            window_start <= LEAD + 0.5 && window_end >= after_start - 0.5,
            "window {window_start:.2}s..{window_end:.2}s must cover {LEAD:.2}s..{after_start:.2}s"
        );
        assert!(
            window_start >= 3.0 && window_end <= after_start + 2.0,
            "window {window_start:.2}s..{window_end:.2}s must exclude most of the other music"
        );
        let aligned = align_with_movements_in_window(
            &score,
            &chroma,
            AlignmentOptions::default(),
            &[],
            &window,
        )
        .unwrap();
        let quality = aligned.quality(&chroma);
        assert!(
            quality.failures().is_empty(),
            "the windowed alignment must pass the reliability guard: {} (window {:.2}..{:.2})",
            quality.summary(),
            window_start,
            window_end
        );
        for (original, placed) in score.iter().zip(aligned.timeline.notes.iter()) {
            let expected = LEAD + STRETCH * original.start_time;
            assert!(
                (placed.audio_start - expected).abs() < 0.15,
                "pitch {}: start {:.3}, expected {:.3}",
                original.pitch,
                placed.audio_start,
                expected
            );
        }
    }

    #[test]
    fn reliability_gate_catches_weak_note_onset_and_pitch_evidence() {
        let good = AlignmentQuality {
            confidence: 0.78,
            mean_note_confidence: 0.66,
            median_note_confidence: 0.78,
            weak_note_fraction: 0.22,
            onset_alignment_rate: Some(0.98),
            pitch_top3_rate: Some(0.86),
            score_span_seconds: 71.0,
            audio_span_seconds: 86.0,
        };
        assert!(good.failures().is_empty());

        let bad = AlignmentQuality {
            confidence: 0.53,
            mean_note_confidence: 0.42,
            median_note_confidence: 0.30,
            weak_note_fraction: 0.50,
            onset_alignment_rate: Some(0.48),
            pitch_top3_rate: Some(0.57),
            score_span_seconds: 52.5,
            audio_span_seconds: 35.3,
        };
        let failures = bad.failures();
        assert!(failures
            .iter()
            .any(|f| f.contains("median note confidence")));
        assert!(failures.iter().any(|f| f.contains("printed onsets")));
        assert!(failures.iter().any(|f| f.contains("pitch class")));

        // A plausible-looking note match can still be spread across the
        // wrong recording span: good per-note metrics plus a 5x stretch
        // must not pass. (This is the shape that let a full-recording
        // alignment override the localized performance window.)
        let stretched = AlignmentQuality {
            score_span_seconds: 74.0,
            audio_span_seconds: 367.0,
            ..good.clone()
        };
        let failures = stretched.failures();
        assert!(
            failures.iter().any(|f| f.contains("tempo ratio")),
            "stretched alignment must be rejected: {failures:?}"
        );
        let compressed = AlignmentQuality {
            score_span_seconds: 74.0,
            audio_span_seconds: 15.0,
            ..good
        };
        let failures = compressed.failures();
        assert!(
            failures.iter().any(|f| f.contains("tempo ratio")),
            "compressed alignment must be rejected: {failures:?}"
        );
    }

    #[test]
    fn pitch_class_confidence_discriminates() {
        let audio = chroma_of(&render_sines(&[note(60, 0.0, 1.0)])); // a pure C4

        let good = align(&[note(60, 0.0, 1.0)], &audio, AlignmentOptions::default()).unwrap();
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
            energies: Vec::new(),
            onset_strength: Vec::new(),
            spectral_flatness: Vec::new(),
            levels: Vec::new(),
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
            energies: vec![0.0; 10],
            onset_strength: Vec::new(),
            spectral_flatness: Vec::new(),
            levels: Vec::new(),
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
    fn slope_limit_admits_two_to_one_ratio() {
        // 19 audio frames over 10 score frames: the worst admissible local
        // slope (2:1, via (2,1) steps) spans it exactly, so the DP reaches
        // the corner on its own (constant chroma → zero cost).
        let warp = run_dtw(&vec![[0.0; 12]; 19], &[[0.0; 12]; 10], 1);
        assert!(warp.mean_cost < 0.01, "cost {:.3}", warp.mean_cost);
        assert_eq!(warp.warp.first().copied(), Some((0, 0)));
        assert_eq!(warp.warp.last().copied(), Some((18, 9)));
        for pair in warp.warp.windows(2) {
            let (di, dj) = (
                pair[1].0 as i32 - pair[0].0 as i32,
                pair[1].1 as i32 - pair[0].1 as i32,
            );
            assert!(
                matches!((di, dj), (1, 1) | (2, 1) | (1, 2)),
                "illegal step {pair:?}"
            );
        }
    }

    #[test]
    fn slope_limit_falls_back_beyond_two_to_one() {
        // 10× length ratio: no slope-constrained path spans it, so the
        // corner is unreachable and the identity fallback takes over.
        let warp = run_dtw(&vec![[0.0; 12]; 100], &[[0.0; 12]; 10], 1);
        assert_eq!(warp.mean_cost, 1.0, "fallback marks mean cost 1.0");
        assert_eq!(warp.warp.first().copied(), Some((0, 0)));
        assert_eq!(warp.warp.last().copied(), Some((99, 9)));
    }

    #[test]
    fn refine_pulls_a_displaced_onset_back_between_its_neighbors() {
        // The audio plays four separated notes with rests between them;
        // the aligned map slid the second onset (p62) 0.4 s late, into
        // the rest after its true position — the local-jitter class the
        // slope-constrained warp still produces (its 2× step cap makes
        // gross slides impossible at the source, so the stage only ever
        // trims sub-second error). Its aligned slice fits silence
        // (base ≈ 0, the evidence of displacement); shift competition
        // finds the content earlier; the other onsets lock at their
        // aligned times; and the correction rides the curve back.
        // Everything stays monotone in score order.
        let score = vec![
            note(60, 0.0, 1.2),
            note(62, 1.6, 2.8),
            note(64, 3.2, 4.4),
            note(65, 4.8, 6.0),
        ];
        let chroma = chroma_of(&render_sines(&score));
        let truth: Vec<f64> = score.iter().map(|n| n.start_time).collect();
        let mut aligned: Vec<AlignedNoteEvent> = score
            .iter()
            .zip(&truth)
            .map(|(n, &start)| AlignedNoteEvent {
                pitch: n.pitch,
                audio_start: start,
                audio_end: start + 1.2,
                score_start: n.start_time,
                score_end: n.end_time,
                velocity: 100,
                track: 0,
                confidence: 1.0,
            })
            .collect();
        aligned[1].audio_start = truth[1] + 0.4; // the slide, into the rest
        aligned[1].audio_end = truth[1] + 0.4 + 1.2;

        // The score→audio map mirrors the RAW alignment (in production
        // both come from the same note map): score time → the raw
        // aligned audio at that score time, piecewise-linear.
        let raw_pairs: Vec<(f64, f64)> = aligned
            .iter()
            .map(|n| (n.score_start, n.audio_start))
            .collect();
        let raw_at = |s: f64| -> f64 {
            if s <= raw_pairs[0].0 {
                return raw_pairs[0].1;
            }
            if s >= raw_pairs.last().expect("non-empty").0 {
                return raw_pairs.last().expect("non-empty").1;
            }
            let upper = raw_pairs.partition_point(|pair| pair.0 < s);
            let (s0, a0) = raw_pairs[upper - 1];
            let (s1, a1) = raw_pairs[upper];
            let weight = (s - s0) / (s1 - s0);
            a0 + (a1 - a0) * weight
        };
        let chroma_hop = chroma.hop_time;
        let mut score_to_audio: Vec<f64> = (0..chroma.frames.len())
            .map(|frame| raw_at(frame as f64 * chroma_hop))
            .collect();

        let anchors = refine_note_timing(
            &mut aligned,
            &mut score_to_audio,
            &chroma.frames,
            &chroma.energies,
            &chroma.onset_strength,
            chroma.hop_time,
            1,
            &[],
            &[],
            true,
        );
        assert!(
            anchors >= 4,
            "all four onsets should anchor across rounds: {anchors}"
        );
        for (note, &start) in aligned.iter().zip(&truth) {
            assert!(
                (note.audio_start - start).abs() < 0.1,
                "pitch {} landed at {:.3}, content at {start:.3}",
                note.pitch,
                note.audio_start
            );
        }
        assert!(
            aligned
                .windows(2)
                .all(|pair| pair[0].audio_start <= pair[1].audio_start),
            "refined starts must stay monotone in score order"
        );
        // Confidences were recomputed at the refined positions: the
        // recovered note now sits on its own content.
        assert!(
            aligned[1].confidence > 0.8,
            "recovered note confidence {:.2}",
            aligned[1].confidence
        );
        // The score→audio map rode the same corrections: at the
        // displaced note's score time it points at the recovered
        // audio position, and it stays monotone.
        let mapped = score_to_audio
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                (**a - aligned[1].audio_start)
                    .abs()
                    .partial_cmp(&(**b - aligned[1].audio_start).abs())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(_, v)| *v)
            .unwrap_or(0.0);
        assert!(
            (mapped - aligned[1].audio_start).abs() < 0.15,
            "score map must follow the repair near score {:.2}: {mapped:.3} vs {:.3}",
            aligned[1].score_start,
            aligned[1].audio_start
        );
        assert!(
            score_to_audio.windows(2).all(|pair| pair[0] <= pair[1]),
            "score map must stay monotone"
        );
    }

    #[test]
    fn refine_keeps_a_clean_alignment_untouched() {
        // Control for the repair: an aligned map already on its content
        // must produce no meaningful corrections — every onset locks,
        // the curve is zero, and nothing moves.
        let score = melody();
        let chroma = chroma_of(&render_sines(&score));
        let mut aligned: Vec<AlignedNoteEvent> = score
            .iter()
            .map(|n| AlignedNoteEvent {
                pitch: n.pitch,
                audio_start: n.start_time,
                audio_end: n.end_time,
                score_start: n.start_time,
                score_end: n.end_time,
                velocity: 100,
                track: 0,
                confidence: 1.0,
            })
            .collect();
        let before: Vec<f64> = aligned.iter().map(|n| n.audio_start).collect();

        let mut score_to_audio: Vec<f64> = chroma
            .frames
            .iter()
            .enumerate()
            .map(|(frame, _)| frame as f64 * chroma.hop_time)
            .collect();
        refine_note_timing(
            &mut aligned,
            &mut score_to_audio,
            &chroma.frames,
            &chroma.energies,
            &chroma.onset_strength,
            chroma.hop_time,
            1,
            &[],
            &[],
            true,
        );
        for (note, &was) in aligned.iter().zip(&before) {
            assert!(
                (note.audio_start - was).abs() < 0.05,
                "clean alignment moved: {:.3} → {:.3}",
                was,
                note.audio_start
            );
        }
    }

    #[test]
    fn duplicate_score_notes_align_as_one() {
        // One printed note transcribed twice (same pitch, track, and
        // start) must not double its weight in the synthesized
        // reference: the timeline carries a single event, with the
        // longest end winning.
        let mut score = melody();
        score.push(note(60, 0.0, 1.0)); // duplicate of the first note
        let chroma = chroma_of(&render_sines(&score));
        let result = align(&score, &chroma, AlignmentOptions::default()).unwrap();
        assert_eq!(result.timeline.notes.len(), score.len() - 1);
        let merged = result
            .timeline
            .notes
            .iter()
            .find(|n| n.pitch == 60)
            .expect("the kept note");
        assert!(
            (merged.audio_end - merged.audio_start - 1.0).abs() < 0.2,
            "merged note keeps the longest duration: {:.3}",
            merged.duration()
        );
    }

    #[test]
    fn a_chord_moves_off_an_attack_missing_its_member_to_one_that_sounds_it() {
        // The medley's 1:15 in miniature: the score prints an E+F#
        // eighth, the pianist holds an F#+G tremolo for a second, then
        // attacks E+F#. Stage 1 left E+F# 0.565 s early — inside the
        // tremolo, where E is literally absent but F# rings loudly, so
        // the weighted presence fit still scored the match (F# alone).
        // The member-absence gate must reject every tremolo attack, and
        // the rescue reach must find the E+F# attack just beyond the
        // ordinary ±0.51 s window.
        const HOP: f64 = 0.01;
        let total = 220_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        let paint = |frames: &mut [[f32; 12]],
                     range: std::ops::RangeInclusive<usize>,
                     bins: &[(usize, f32)]| {
            for f in range {
                // A tiny per-frame loudness wobble keeps the flux
                // median above zero, so `audio_attacks` selects real
                // attacks rather than every flat frame.
                let wobble = 1.0 + 0.01 * (f % 3) as f32;
                for &(pc, amp) in bins {
                    frames[f][pc] = amp * wobble;
                }
            }
        };
        // F#+G tremolo (E absent throughout) with re-articulations.
        paint(&mut frames, 30..=119, &[(6, 1.0), (7, 1.0)]);
        for f in [45, 60, 75, 90, 105] {
            frames[f] = [0.0; 12];
            frames[f][6] = 0.3;
            frames[f][7] = 0.3;
        }
        paint(&mut frames, 120..=140, &[(4, 1.0), (6, 1.0)]); // E+F#
        paint(&mut frames, 141..=161, &[(9, 1.0), (0, 1.0)]); // A+C
        paint(&mut frames, 162..=179, &[(4, 1.0)]); // E
        paint(&mut frames, 180..=194, &[(7, 1.0), (11, 1.0), (2, 1.0)]); // G+B+D
        paint(&mut frames, 210..=219, &[(2, 1.0)]); // D

        let note = |pitch: u8, score: f64, audio: f64| AlignedNoteEvent {
            pitch,
            audio_start: audio,
            audio_end: audio + 0.25,
            score_start: score,
            score_end: score + 0.25,
            velocity: 90,
            track: 0,
            confidence: 1.0,
        };
        // Stage-1 positions: E+F# sits 0.565 s inside the tremolo;
        // every other group is already on its attack.
        let aligned = vec![
            note(66, 1.00, 0.300),
            note(79, 1.00, 0.300),
            note(76, 1.25, 0.635), // E+F#: inside the tremolo
            note(78, 1.25, 0.635),
            note(69, 1.50, 1.410),
            note(72, 1.50, 1.410),
            note(76, 1.75, 1.620),
            note(55, 2.00, 1.800),
            note(71, 2.00, 1.800),
            note(74, 2.00, 1.800),
            note(62, 2.10, 2.100),
        ];

        let knots = assign_onsets_to_attacks(
            &aligned,
            &frames,
            &[],
            HOP,
            &audio_attacks(&frames, &[], HOP),
            &[],
        );
        let target = |score: f64| -> f64 {
            let (_, delta) = knots
                .iter()
                .find(|(s, _)| (s - score).abs() < 1e-9)
                .unwrap_or_else(|| panic!("group at {score} should pin: {knots:?}"));
            let current = aligned
                .iter()
                .find(|n| (n.score_start - score).abs() < 1e-9)
                .expect("group member")
                .audio_start;
            current + delta
        };

        assert!(
            (target(1.25) - 1.20).abs() < 0.06,
            "E+F# should rescue to the attack that sounds it (1.20): {:.3}",
            target(1.25)
        );
        // Groups with a voiced attack in the ordinary reach stay on
        // it — the rescue never fires speculatively.
        assert!(
            (target(1.00) - 0.30).abs() < 0.03,
            "F#+G at {:.3}",
            target(1.00)
        );
        assert!(
            (target(1.50) - 1.41).abs() < 0.03,
            "A+C at {:.3}",
            target(1.50)
        );
        assert!(
            (target(1.75) - 1.62).abs() < 0.03,
            "E at {:.3}",
            target(1.75)
        );
        assert!(
            (target(2.00) - 1.80).abs() < 0.03,
            "G+B+D at {:.3}",
            target(2.00)
        );
        assert!(
            (target(2.10) - 2.10).abs() < 0.03,
            "D at {:.3}",
            target(2.10)
        );

        // Every group pins, and targets stay ordered in score time.
        let mut previous = f64::NEG_INFINITY;
        for (score, _) in &knots {
            let t = target(*score);
            assert!(t >= previous, "knots must stay ordered: {knots:?}");
            previous = t;
        }
    }

    #[test]
    fn one_attack_pins_at_most_one_group() {
        // Two printed onsets in reach of the same recorded attack: the
        // DP must give the attack to one and leave the other on its
        // stage-1 position (skip), never pin both to the same strike.
        // The old reconstruction walked back from ceiling j to the
        // same state j, letting adjacent groups reuse attack j.
        const HOP: f64 = 0.01;
        let total = 200_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        for f in 30..120 {
            frames[f][0] = 1.0; // C ringing through both candidate onsets
        }
        for f in 120..150 {
            frames[f][2] = 1.0; // D
        }
        for f in 170..190 {
            frames[f][0] = 1.0; // C
        }
        let note = |pitch: u8, score: f64, audio: f64| AlignedNoteEvent {
            pitch,
            audio_start: audio,
            audio_end: audio + 0.3,
            score_start: score,
            score_end: score + 0.1,
            velocity: 90,
            track: 0,
            confidence: 1.0,
        };
        let aligned = vec![
            note(60, 0.50, 0.50),
            note(60, 0.60, 0.60),
            note(62, 1.20, 1.20),
            note(60, 1.70, 1.70),
        ];
        // Explicit attacks: one strike at 0.50 inside both reaches;
        // the later groups have their own clean strikes.
        let knots = assign_onsets_to_attacks(&aligned, &frames, &[], HOP, &[0.50, 1.20, 1.70], &[]);
        let target = |score: f64| -> Option<f64> {
            knots
                .iter()
                .find(|(s, _)| (s - score).abs() < 1e-9)
                .map(|(_, delta)| {
                    aligned
                        .iter()
                        .find(|n| (n.score_start - score).abs() < 1e-9)
                        .unwrap()
                        .audio_start
                        + delta
                })
        };
        let first = target(0.50).expect("the attack pins one group");
        assert!(
            (first - 0.50).abs() < 0.03,
            "first onset at 0.50: {first:.3}"
        );
        if let Some(second) = target(0.60) {
            assert!(
                (second - 0.50).abs() > 0.03,
                "the second group must not reuse attack 0.50: {knots:?}"
            );
        }
    }

    #[test]
    fn a_chord_parked_on_a_sustained_attack_moves_to_its_earlier_real_strike() {
        // The 12:14 boundary: the raw warp parks a chord on a later
        // attack where its pitches are only still sounding from the
        // earlier strike (the bass re-articulates one chord tone, so
        // the attack detector fires there too). A chord must not be
        // carried by presence alone at a sustain; the earlier attack
        // where its pitches actually rise is the onset, leaving the
        // later attack free for the following group.
        const HOP: f64 = 0.01;
        let total = 180_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        for f in 20..55 {
            frames[f][0] = 1.0; // C
        }
        // Target chord G+Bb+D strikes at 0.60 and is held through
        // 1.10; the attack at 0.90 is a sustained re-articulation of
        // the same harmony (no rise for the chord's pitches).
        for f in 60..110 {
            frames[f][7] = 1.0;
            frames[f][10] = 1.0;
            frames[f][2] = 1.0;
        }
        for f in 120..150 {
            frames[f][4] = 1.0; // E
        }
        for f in 140..165 {
            frames[f][5] = 1.0; // F
        }
        let note = |pitch: u8, score: f64, audio: f64, confidence: f32| AlignedNoteEvent {
            pitch,
            audio_start: audio,
            audio_end: audio + 0.25,
            score_start: score,
            score_end: score + 0.25,
            velocity: 90,
            track: 0,
            confidence,
        };
        // Raw warp put the G+Bb+D chord at 0.90 (one attack late),
        // while the other groups sit on their own attacks.
        let aligned = vec![
            note(60, 0.10, 0.20, 1.0),
            note(67, 0.50, 0.90, 0.4),
            note(70, 0.50, 0.90, 0.2),
            note(62, 0.50, 0.90, 1.0),
            note(64, 0.90, 1.20, 1.0),
            note(65, 1.20, 1.40, 1.0),
        ];
        let attacks = [0.20, 0.60, 0.90, 1.20, 1.40];
        let knots = assign_onsets_to_attacks(&aligned, &frames, &[], HOP, &attacks, &[]);
        let chord_knots: Vec<f64> = knots
            .iter()
            .filter(|(score, _)| (score - 0.50).abs() < 1e-9)
            .map(|(_, delta)| delta + 0.90)
            .collect();
        assert_eq!(chord_knots.len(), 1, "chord members share one onset knot: {knots:?}");
        assert!(
            (chord_knots[0] - 0.60).abs() < 0.03,
            "chord must move to its earlier real strike at 0.60, got {:.3} ({knots:?})",
            chord_knots[0]
        );
    }

    #[test]
    fn a_note_ringing_under_a_foreign_strike_rescues_to_its_clean_later_strike() {
        // Stage 1 parked G 0.6 s before its strike, on an attack where
        // C is loud and G is only the previous note's ring. Every
        // in-reach attack is contaminated/weak; a clean G strike just
        // outside the ordinary reach but inside the printed note's
        // stage-1 span is the onset. The old DP either left the note
        // unpinned (lighting early on the station warp) or pinned it
        // to the contaminated strike.
        const HOP: f64 = 0.01;
        let total = 300_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        // 0.20..1.10: C chord with G weakly ringing (C dominant).
        for f in 20..110 {
            frames[f][0] = 1.0;
            frames[f][7] = 0.25;
        }
        // 1.10..1.60: pure G strike (the true onset of G at 1.10).
        for f in 110..160 {
            frames[f][7] = 1.0;
        }
        for f in 160..210 {
            frames[f][0] = 1.0;
        }
        for f in 210..260 {
            frames[f][2] = 1.0;
        }
        for f in 260..300 {
            frames[f][4] = 1.0;
        }
        let note = |pitch: u8, score: f64, audio: f64, end: f64| AlignedNoteEvent {
            pitch,
            audio_start: audio,
            audio_end: end,
            score_start: score,
            score_end: score + 0.25,
            velocity: 90,
            track: 0,
            confidence: 1.0,
        };
        let aligned = vec![
            note(67, 0.50, 0.40, 1.20), // stage 1 parked it 0.70 s early
            note(60, 1.00, 1.60, 1.90),
            note(62, 1.50, 2.10, 2.40),
            note(64, 2.00, 2.60, 2.90),
        ];
        // 1.10 is beyond ordinary reach (0.557 s) but inside clean
        // rescue reach (0.836 s); note span ends at 1.20.
        let knots =
            assign_onsets_to_attacks(&aligned, &frames, &[], HOP, &[0.40, 1.10, 1.60, 2.10, 2.60], &[]);
        let (_, delta) = knots
            .iter()
            .find(|(s, _)| (s - 0.50).abs() < 1e-9)
            .expect("G must pin to its clean strike");
        let target = 0.40 + delta;
        assert!(
            (target - 1.10).abs() < 0.04,
            "G should rescue from the C-dominated ring to the clean 1.10 strike: {target:.3}"
        );
    }

    #[test]
    fn a_movement_final_chord_parked_on_a_decaying_ring_moves_to_its_strike() {
        // The Winter Carols ending in miniature: the final chord of a
        // movement is matched to a spurious attack while the previous
        // harmony decays (its pitch classes are still normalized into
        // the frame, but salience is falling). After a breath the real
        // final chord strikes later inside its own printed window. The
        // movement-final repair must move the chord to that strike and
        // keep its light until the next movement begins.
        const HOP: f64 = 0.01;
        let total = 500_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        // Previous attack rings F+C; as C decays the normalized chroma
        // settles onto the final F+Bb chord without a new strike.
        for frame in 0..50 {
            frames[frame][5] = 0.707;
            frames[frame][0] = 0.707;
        }
        for frame in 50..380 {
            frames[frame][5] = 0.707;
            frames[frame][10] = 0.707;
        }
        for frame in 380..total {
            frames[frame][7] = 1.0;
        }
        let mut energies = vec![20.0_f32; total];
        for frame in 30..=70 {
            energies[frame] = 1000.0;
        }
        for frame in 71..=90 {
            energies[frame] = 1000.0 - (frame - 70) as f32 * 90.0;
        }
        for frame in 91..=119 {
            energies[frame] = 100.0;
        }
        for frame in 318..=380 {
            energies[frame] = 800.0;
        }
        for frame in 440..=480 {
            energies[frame] = 800.0;
        }
        let mut onset_strength = vec![0.0_f32; total];
        for (frame, strength) in [(40, 10.0), (100, 5.0), (320, 10.0), (450, 10.0)] {
            onset_strength[frame] = strength;
        }
        let note = |pitch: u8, score: f64, score_end: f64, audio: f64, audio_end: f64| {
            AlignedNoteEvent {
                pitch,
                audio_start: audio,
                audio_end,
                score_start: score,
                score_end,
                velocity: 90,
                track: 0,
                confidence: 0.9,
            }
        };
        let mut aligned = vec![
            note(60, 0.40, 1.00, 0.40, 1.00),
            note(65, 1.00, 1.50, 1.00, 4.40),
            note(70, 1.00, 1.50, 1.00, 4.40),
            note(67, 1.50, 2.00, 4.50, 4.80),
        ];
        let mut score_to_audio: Vec<f64> = (0..total)
            .map(|frame| {
                let score = frame as f64 * HOP;
                if score < 1.0 {
                    score
                } else if score < 1.5 {
                    1.0 + (score - 1.0) / 0.5 * 3.5
                } else {
                    4.5
                }
            })
            .collect();
        refine_note_timing(
            &mut aligned,
            &mut score_to_audio,
            &frames,
            &energies,
            &onset_strength,
            HOP,
            1,
            &[],
            &[0.0, 1.5],
            false,
        );
        for member in &aligned[1..=2] {
            assert!(
                (member.audio_start - 3.20).abs() < 0.04,
                "final chord must move to its late strike: {:.3}",
                member.audio_start
            );
            assert!(
                (member.audio_end - 4.50).abs() < 0.04,
                "final chord holds to the next movement: {:.3}",
                member.audio_end
            );
        }
        assert!(
            (aligned[0].audio_start - 0.40).abs() < 0.04,
            "the previous note stays on its own strike: {:.3}",
            aligned[0].audio_start
        );
        assert!(
            (aligned[3].audio_start - 4.50).abs() < 0.04,
            "the next movement keeps its onset: {:.3}",
            aligned[3].audio_start
        );
        let at_chord = score_to_audio[(1.0 / HOP).round() as usize];
        let at_next = score_to_audio[(1.5 / HOP).round() as usize];
        assert!(
            (at_chord - 3.20).abs() < 0.08,
            "the scroll map follows the chord strike: {at_chord:.3}"
        );
        assert!(
            (at_next - 4.50).abs() < 0.08,
            "the next movement map anchor stays fixed: {at_next:.3}"
        );
    }

    #[test]
    fn a_chord_parked_in_its_decay_rescues_to_the_earlier_strike() {
        // The end-of-song case: stage 1 spreads the final chord's long
        // ring across the printed duration and parks its onset inside
        // that decay, seconds past the real strike. With no attack in
        // the ordinary reach, the extended rescue must find the
        // earlier attack that voices the whole chord.
        const HOP: f64 = 0.01;
        let total = 400_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        for range in [50..=99_usize, 150..=399] {
            for f in range {
                let wobble = 1.0 + 0.01 * (f % 3) as f32;
                for &pc in &[0_usize, 4, 7] {
                    frames[f][pc] = wobble;
                }
            }
        }
        let mut energies = vec![1.0_f32; total];
        for f in 50..=99 {
            energies[f] = 10_000.0;
        }
        for f in 150..=399 {
            energies[f] = 10_000.0;
        }
        let note = |pitch: u8, score: f64, audio: f64| AlignedNoteEvent {
            pitch,
            audio_start: audio,
            audio_end: audio + 0.5,
            score_start: score,
            score_end: score + 0.5,
            velocity: 90,
            track: 0,
            confidence: 1.0,
        };
        let aligned = vec![
            note(60, 0.50, 0.50),
            note(64, 0.50, 0.50),
            note(67, 0.50, 0.50),
            note(60, 1.50, 2.60),
            note(64, 1.50, 2.60),
            note(67, 1.50, 2.60),
        ];
        let knots = assign_onsets_to_attacks(&aligned, &frames, &energies, HOP, &[0.50, 1.50], &[]);
        let target = knots
            .iter()
            .find(|(score, _)| (score - 1.50).abs() < 1e-9)
            .map(|(_, delta)| 2.60 + delta)
            .expect("final chord must pin");
        assert!(
            (target - 1.50).abs() < 0.03,
            "chord parked in its decay must rescue to the 1.50 strike: {target:.3}"
        );
    }

    #[test]
    fn a_group_parked_in_silence_matches_the_attack_just_beyond_normal_pricing() {
        // Stage 1 put the chord's onset in digital silence before its
        // strike; the ordinary deviation price would skip the attack
        // (three-bin fit ≈0.58, delta 0.30 s: -0.58 + 0.45 = -0.13 >
        // skip -0.35). A note cannot begin where nothing sounds, so the
        // silence skip penalty lets the voiced attack win.
        const HOP: f64 = 0.01;
        let total = 200_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        for f in 90..=199 {
            let wobble = 1.0 + 0.01 * (f % 3) as f32;
            for &pc in &[0_usize, 4, 7] {
                frames[f][pc] = wobble;
            }
        }
        let mut energies = vec![1.0_f32; total];
        for f in 90..=199 {
            energies[f] = 10_000.0;
        }
        let notes: Vec<AlignedNoteEvent> = [60_u8, 64, 67, 72]
            .iter()
            .map(|&pitch| AlignedNoteEvent {
                pitch,
                audio_start: 0.60,
                audio_end: 0.85,
                score_start: 0.50,
                score_end: 0.75,
                velocity: 90,
                track: 0,
                confidence: 1.0,
            })
            .collect();
        let knots = assign_onsets_to_attacks(&notes, &frames, &energies, HOP, &[0.90, 1.90], &[]);
        let target = knots
            .first()
            .map(|(_, delta)| 0.60 + delta)
            .expect("silent onset must pin");
        assert!(
            (target - 0.90).abs() < 0.03,
            "silent onset must match the 0.90 attack: {target:.3}"
        );
    }

    #[test]
    fn a_long_decay_tail_does_not_drag_the_last_note() {
        let score = vec![note(60, 0.0, 0.5), note(67, 0.5, 1.5)];
        let mut samples = render_sines(&score);
        // Four seconds of silence after the performance: a normalized
        // chroma frame would call this "full-energy" noise, but the
        // salience knows it is nothing. Without the trim the warp would
        // stretch the final note across the whole tail.
        samples.extend(vec![0.0; (4.0 * f64::from(RATE)) as usize]);
        let chroma = chroma_of(&samples);
        let result = align(&score, &chroma, AlignmentOptions::default()).unwrap();

        let last = result
            .timeline
            .notes
            .iter()
            .max_by(|a, b| {
                a.audio_start
                    .partial_cmp(&b.audio_start)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .expect("two notes");
        assert!(
            (last.audio_start - 0.5).abs() < 0.12,
            "final note must stay at its attack, got {:.3}",
            last.audio_start
        );
        assert!(
            (last.audio_end - chroma.audio_duration).abs() < 1e-6,
            "the final light owns the decay tail"
        );
        assert!(
            (result.timeline.music_end - chroma.audio_duration).abs() < 1e-6,
            "a quiet decay/silence tail must not be classified as a spoken outro"
        );
    }

    /// Deterministic broadband noise: high spectral flatness, like speech
    /// or room wash, without any tonal content for the score to match.
    fn white_noise(seconds: f64, amplitude: f32, mut state: u64) -> Vec<f32> {
        let count = (seconds * f64::from(RATE)) as usize;
        (0..count)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let unit = ((state >> 33) as f32) / ((1_u64 << 31) as f32);
                (unit * 2.0 - 1.0) * amplitude
            })
            .collect()
    }

    #[test]
    fn spoken_intro_and_outro_are_trimmed_to_the_music_span() {
        // A verbal introduction and outro (broadband, high-flatness
        // audio) surround the 4 s performance. Aligning the score across
        // 10 s of recording would stretch every note; flatness region
        // detection must isolate the 3–7 s music and keep everything
        // else off the timeline.
        let score = melody();
        let mut samples = white_noise(3.0, 0.08, 0x5eed_1234);
        samples.extend(render_sines(&score));
        samples.extend(white_noise(3.0, 0.06, 0xabcd_9876));
        let chroma = chroma_of(&samples);
        assert!(
            chroma.spectral_flatness.len() == chroma.frames.len()
                && chroma.spectral_flatness.iter().any(|f| *f > 0.2),
            "broadband intro/outro must register high spectral flatness"
        );
        let result = align(&score, &chroma, AlignmentOptions::default()).unwrap();

        let music_start = result.timeline.music_start;
        let music_end = result.timeline.music_end;
        assert!(
            (music_start - 3.0).abs() < 0.2,
            "music should start at ~3 s, got {music_start:.3}"
        );
        assert!(
            (music_end - 7.0).abs() < 0.25,
            "music should end at ~7 s, got {music_end:.3}"
        );
        let first = result
            .timeline
            .notes
            .iter()
            .min_by(|a, b| a.score_start.partial_cmp(&b.score_start).unwrap())
            .expect("melody notes");
        assert!(
            (first.audio_start - 3.0).abs() < 0.2,
            "first note must land after the intro, got {:.3}",
            first.audio_start
        );
        let last_end = result
            .timeline
            .notes
            .iter()
            .map(|note| note.audio_end)
            .fold(0.0_f64, f64::max);
        assert!(
            last_end <= music_end + 0.05 && last_end < 7.4,
            "final highlight must stop at the music end ({music_end:.3}), got {last_end:.3}"
        );
        assert!(
            result
                .timeline
                .audio_attack_times
                .iter()
                .all(|t| *t >= music_start - 0.2 && *t <= music_end + 0.05),
            "attacks from the spoken intro/outro must be dropped: {:?}",
            result.timeline.audio_attack_times
        );
        assert!(
            result.overall_confidence() > 0.6,
            "trimmed alignment should be confident, got {:.3}",
            result.overall_confidence()
        );
    }

    #[test]
    fn a_tonal_blip_inside_a_spoken_outro_does_not_extend_the_music_end() {
        // Performance 3–7 s, spoken outro 7–15 s, then a brief (~1.3 s)
        // tonal speech-pause blip at ~13–14 s followed by more speech.
        // The old trailing scan took the last music-like frame anywhere,
        // so the blip dragged music_end past 14 s and the score's final
        // measures got stretched across seconds of speech. The end must
        // stay on the sustained performance run.
        let score = melody();
        let mut samples = white_noise(3.0, 0.08, 0x5eed_1234);
        samples.extend(render_sines(&score));
        samples.extend(white_noise(5.0, 0.06, 0xabcd_9876));
        let blip = render_sines(&[note(72, 0.0, 1.3)]);
        samples.extend(blip);
        samples.extend(white_noise(3.0, 0.06, 0x1234_5678));
        let chroma = chroma_of(&samples);
        let result = align(&score, &chroma, AlignmentOptions::default()).unwrap();
        let music_end = result.timeline.music_end;
        assert!(
            (music_end - 7.0).abs() < 0.35,
            "music must end with the performance (~7 s), not the speech blip: {music_end:.3}"
        );
        let last_end = result
            .timeline
            .notes
            .iter()
            .map(|note| note.audio_end)
            .fold(0.0_f64, f64::max);
        assert!(
            last_end <= music_end + 0.05,
            "final light must stop at the music end ({music_end:.3}), got {last_end:.3}"
        );
    }

    #[test]
    fn onset_flux_detector_keeps_soft_attacks_and_drops_decay_ripples() {
        // Synthetic broadband flux curve at ~11.6 ms frames: a low
        // steady sustain with small decaying-chord ripples, one clear
        // soft attack, and two near-simultaneous peaks inside the merge
        // window (one strike, not two).
        let hop = HOP_SECS;
        let frames = 500_usize;
        let mut onset = vec![0.10_f32; frames];
        // Decay ripples: modest bumps far below p99-scaled threshold.
        for f in [60_usize, 90, 130, 170] {
            onset[f] = 0.14;
            onset[f + 1] = 0.12;
        }
        // One real soft attack at ~2.32 s.
        let soft = 200_usize;
        onset[soft] = 1.4;
        // Two flux peaks 3 frames apart (35 ms) at ~3.48 s: same strike.
        let split = 300_usize;
        onset[split] = 1.1;
        onset[split + 3] = 1.25;
        let attacks =
            audio_attacks_with_onsets(&vec![[0.0; 12]; frames], &vec![0.0; frames], &onset, hop);
        assert!(
            attacks
                .iter()
                .any(|t| (t - soft as f64 * hop).abs() < hop * 0.6),
            "soft attack must be detected: {attacks:?}"
        );
        assert!(
            attacks
                .iter()
                .any(|t| (t - (split + 3) as f64 * hop).abs() < hop * 0.6),
            "merged strike should keep its strongest peak: {attacks:?}"
        );
        assert!(
            !attacks
                .iter()
                .any(|t| (60..=171).any(|f| (t - f as f64 * hop).abs() < hop)),
            "decay ripples must not become attacks: {attacks:?}"
        );
        assert_eq!(
            attacks.iter().filter(|t| **t > 3.3 && **t < 3.7).count(),
            1,
            "near-simultaneous flux peaks merge into one strike: {attacks:?}"
        );
    }

    #[test]
    fn onset_flux_keeps_a_soft_strike_below_the_track_median_floor() {
        // Resonant piano passage: the decay wash sits near the track
        // median (~0.10) and two soft re-attacks rise only ~0.08 above
        // it. The old floor (one full track median) dropped them; the
        // local-rise floor keeps them while the +0.04 decay ripples
        // still stay out.
        let hop = HOP_SECS;
        let frames = 500_usize;
        let mut onset = vec![0.10_f32; frames];
        for f in [60_usize, 90, 130, 170] {
            onset[f] = 0.14;
            onset[f + 1] = 0.12;
        }
        let first = 200_usize;
        let second = 260_usize;
        onset[first] = 0.18;
        onset[second] = 0.18;
        let attacks =
            audio_attacks_with_onsets(&vec![[0.0; 12]; frames], &vec![0.0; frames], &onset, hop);
        for attack in [first, second] {
            assert!(
                attacks
                    .iter()
                    .any(|t| (t - attack as f64 * hop).abs() < hop * 0.6),
                "soft strike at frame {attack} must be detected: {attacks:?}"
            );
        }
        assert!(
            !attacks
                .iter()
                .any(|t| (60..=171).any(|f| (t - f as f64 * hop).abs() < hop)),
            "decay ripples must not become attacks: {attacks:?}"
        );
    }

    #[test]
    fn timeline_music_span_defaults_full_and_clamps() {
        let timeline = AlignedTimeline::new(Vec::new(), 20.0, RATE, Vec::new());
        assert_eq!(timeline.music_start, 0.0);
        assert_eq!(timeline.music_end, 20.0);
        let shifted = timeline.with_music_span(5.0, 12.0);
        assert_eq!(shifted.music_start, 5.0);
        assert_eq!(shifted.music_end, 12.0);
        let clamped =
            AlignedTimeline::new(Vec::new(), 20.0, RATE, Vec::new()).with_music_span(-3.0, 99.0);
        assert_eq!(clamped.music_start, 0.0);
        assert_eq!(clamped.music_end, 20.0);
        let reversed =
            AlignedTimeline::new(Vec::new(), 20.0, RATE, Vec::new()).with_music_span(15.0, 4.0);
        assert!(reversed.music_end >= reversed.music_start);
    }

    #[test]
    fn skipped_onsets_interpolate_absolute_audio_between_close_knots() {
        // Fractions of the notated beat between two proven attacks map
        // linearly onto the recording's absolute times. A wide unproven
        // gap (or a score point outside the knots) declines, leaving
        // the caller on the raw warp's correction curve.
        let knots = [(1.0_f64, 10.0_f64), (3.0, 14.0), (9.0, 30.0)];
        assert_eq!(absolute_attack_interpolation(1.0, &knots, 4.0), Some(10.0));
        assert!(
            (absolute_attack_interpolation(2.0, &knots, 4.0).unwrap() - 12.0).abs() < 1e-9,
            "midpoint of a close gap is absolute, not relative to the raw warp"
        );
        assert!((absolute_attack_interpolation(2.5, &knots, 4.0).unwrap() - 13.0).abs() < 1e-9);
        assert_eq!(absolute_attack_interpolation(3.0, &knots, 4.0), Some(14.0));
        assert_eq!(
            absolute_attack_interpolation(5.0, &knots, 4.0),
            None,
            "a 6 s unproven gap is too long to straight-line"
        );
        assert_eq!(absolute_attack_interpolation(0.5, &knots, 4.0), None);
        assert_eq!(absolute_attack_interpolation(9.0, &knots, 4.0), Some(30.0));
        assert_eq!(absolute_attack_interpolation(10.0, &knots, 4.0), None);
        assert_eq!(
            absolute_attack_interpolation(2.0, &[(1.0, 10.0)], 4.0),
            None
        );
    }

    #[test]
    fn soft_note_over_a_ringing_chord_is_detected_as_an_attack() {
        // A soft legato note (pitch class 6) enters over a flat-energy
        // C major ring: total energy never rises, so the energy
        // detector is silent, but the new pitch class clearly emerges
        // and its absolute salience rises. The chroma path must keep
        // this strike as an attack candidate.
        const HOP: f64 = 0.01;
        let total = 200_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        for f in 20..=160 {
            frames[f][0] = 0.6;
            frames[f][4] = 0.5;
            frames[f][7] = 0.4;
            if f >= 100 {
                frames[f][6] = 0.32;
            }
        }
        let energies = vec![1.0_f32; total];
        let attacks = audio_attacks(&frames, &energies, HOP);
        assert!(
            attacks.iter().any(|&t| (t - 1.0).abs() < 0.05),
            "soft F# over the C ring must register near 1.00 s: {attacks:?}"
        );
    }

    #[test]
    fn gradual_energy_swell_is_not_an_attack() {
        // A slow resonance bloom has a log-energy peak in coarse flux
        // but no strike: the smooth-rise gate drops it. Chroma is
        // constant, so nothing else can manufacture an attack.
        const HOP: f64 = 0.01;
        let total = 200_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        for f in 0..total {
            let mut frame = [0.0_f32; 12];
            frame[0] = 1.0;
            frames[f] = frame;
        }
        let mut energies = vec![1.0_f32; total];
        for f in 0..40 {
            energies[f] = 0.2;
        }
        // Linear dB ramp: +0.04 log units per frame for 60 frames, well
        // under the 0.06 sharp-rise floor.
        for f in 40..100 {
            energies[f] = 0.2 * (0.04_f32 * (f - 39) as f32).exp();
        }
        for f in 100..total {
            energies[f] = energies[99];
        }
        let attacks = audio_attacks(&frames, &energies, HOP);
        assert!(
            attacks.is_empty(),
            "a gradual swell must produce no attack: {attacks:?}"
        );
    }

    #[test]
    fn fading_partial_drift_is_not_an_attack() {
        // In a decaying chord the normalized share of a surviving
        // partial rises as its neighbours fade faster, spiking chroma
        // flux while the partial's ABSOLUTE salience falls. That is a
        // decay wall, not a new note: the soft path requires the new
        // pitch's absolute salience to rise by 1.35×.
        const HOP: f64 = 0.01;
        let total = 200_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        for f in 0..100 {
            frames[f][0] = 0.9;
            frames[f][1] = 0.1;
        }
        for f in 100..total {
            frames[f][0] = 0.1;
            frames[f][1] = 0.9;
        }
        let mut energies = vec![1.0_f32; total];
        for f in 100..total {
            energies[f] = 0.015;
        }
        let attacks = audio_attacks(&frames, &energies, HOP);
        assert!(
            !attacks.iter().any(|&t| (t - 1.0).abs() < 0.05),
            "decay-wall share drift must not register as an attack: {attacks:?}"
        );
    }

    #[test]
    fn a_movement_tail_rescues_late_rotated_groups_to_their_own_attacks() {
        // The 22:43 ending in miniature: the raw warp parks the final
        // chord's group on a later spurious attack inside the final
        // chord's sustain, while its real strike at 7.50 s sits more
        // than the ordinary reach earlier. The next movement's first
        // group anchors the bracket; the tail reassignment must move
        // the chord back to 7.50 s.
        const HOP: f64 = 0.01;
        let total = 1600_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        for frame in 45..=55 {
            frames[frame][0] = 1.0; // C at the preceding anchor 0.50
        }
        for frame in 750..=1100 {
            frames[frame][2] = 0.6; // D
            frames[frame][5] = 0.6; // F
            frames[frame][10] = 0.6; // A#
        }
        for frame in 1450..=1550 {
            frames[frame][7] = 1.0; // G at the next movement's 14.50
        }
        let note = |pitch: u8, score: f64, audio: f64| AlignedNoteEvent {
            pitch,
            audio_start: audio,
            audio_end: audio + 0.4,
            score_start: score,
            score_end: score + 0.5,
            velocity: 90,
            track: 0,
            confidence: 1.0,
        };
        let aligned = vec![
            note(60, 0.0, 0.5),
            note(62, 10.0, 9.0),
            note(65, 10.0, 9.0),
            note(70, 10.0, 9.0),
            note(67, 14.0, 14.5),
        ];
        let attacks = [0.5, 7.5, 9.0, 14.5];
        let knots = assign_onsets_to_attacks(&aligned, &frames, &[], HOP, &attacks, &[0.0, 14.0]);
        let target = knots
            .iter()
            .find(|(score, _)| (score - 10.0).abs() < 1e-9)
            .map(|(_, delta)| 9.0 + delta)
            .expect("tail chord must pin");
        assert!(
            (target - 7.5).abs() < 0.03,
            "tail rescue must move the chord to its 7.50 strike: {target:.3}"
        );
    }

    #[test]
    fn second_chance_rescues_an_unclaimed_attack_between_matched_knots() {
        // Three groups: the outer two pin strongly; the middle single
        // note sits 0.46 s before its true attack with only a soft
        // re-attack rise on its already-ringing pitch. Its fit is under
        // the ordinary match floor (skip wins), but the attack between
        // its matched neighbors is unclaimed and voiced, so the second-
        // chance pass pins it there.
        const HOP: f64 = 0.01;
        let total = 200_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        // Loud D attack at 0.50, then C rings in at 0.68 and D settles.
        for f in 50..65 {
            frames[f][2] = 1.0;
        }
        for f in 65..100 {
            frames[f][0] = 0.89;
            frames[f][2] = 0.456;
        }
        for f in 100..150 {
            frames[f][0] = 0.98;
            frames[f][2] = 0.199;
        }
        for f in 150..total {
            frames[f][4] = 1.0;
        }
        let note = |pitch: u8, score: f64, audio: f64| AlignedNoteEvent {
            pitch,
            audio_start: audio,
            audio_end: audio + 0.2,
            score_start: score,
            score_end: score + 0.2,
            velocity: 90,
            track: 0,
            confidence: 1.0,
        };
        let aligned = vec![
            note(62, 0.50, 0.50), // D, pinned at 0.50
            note(62, 0.50, 0.50), // octave-doubled D member
            note(60, 1.00, 0.54), // C, parked 0.46 s early
            note(64, 1.50, 1.50), // E, pinned at 1.50
        ];
        let attacks = [0.50, 1.00, 1.50];
        let knots = assign_onsets_to_attacks(&aligned, &frames, &[], HOP, &attacks, &[]);
        let target = knots
            .iter()
            .find(|(s, _)| (s - 1.00).abs() < 1e-9)
            .map(|(_, delta)| 0.54 + delta)
            .expect("middle note must be rescued onto the unclaimed attack");
        assert!(
            (target - 1.00).abs() < 0.02,
            "unclaimed 1.00 attack should pin the skipped middle note: {target:.3}"
        );
    }

    #[test]
    fn a_skipped_repeated_chord_reclaims_its_attack_from_the_following_subset_note() {
        // The medley's 2:31 repeated C+G dyads: the first dyad (G4+C5)
        // sounds at 0.50; the next printed dyad (C5+G5) shares its pitch
        // classes, so stage 1 parks it inside that sustain at 1.00 — an
        // attack in ordinary reach (0.50) is already used by the first
        // dyad, while the real strike at 2.00 lies beyond reach and
        // sustain rescue. The single C after it sits on 2.00 and would
        // steal the strike, leaving the dyad to interpolate early from
        // 0.50 and light before the recording attacks it. The full chord
        // owns the attack; the single C stays unmatched.
        const HOP: f64 = 0.01;
        let total = 400_usize;
        let mut frames = vec![[0.0_f32; 12]; total];
        for f in 20..=290 {
            let wobble = 1.0 + 0.01 * (f % 3) as f32;
            frames[f][0] = wobble;
            frames[f][7] = wobble;
        }
        for f in 291..total {
            frames[f][2] = 1.0;
        }
        let note = |pitch: u8, score: f64, audio: f64| AlignedNoteEvent {
            pitch,
            audio_start: audio,
            audio_end: audio + 0.3,
            score_start: score,
            score_end: score + 0.25,
            velocity: 90,
            track: 0,
            confidence: 1.0,
        };
        let aligned = vec![
            note(67, 0.50, 0.50),
            note(72, 0.50, 0.50),
            note(72, 1.25, 1.00),
            note(79, 1.25, 1.00),
            note(72, 2.00, 2.00),
            note(62, 2.75, 3.00),
        ];
        let knots = assign_onsets_to_attacks(&aligned, &frames, &[], HOP, &[0.50, 2.00, 3.00], &[]);
        let target = |score: f64| -> Option<f64> {
            knots
                .iter()
                .find(|(s, _)| (s - score).abs() < 1e-9)
                .map(|(_, delta)| {
                    aligned
                        .iter()
                        .find(|n| (n.score_start - score).abs() < 1e-9)
                        .unwrap()
                        .audio_start
                        + delta
                })
        };
        let dyad = target(1.25).expect("dyad must claim the 2.00 attack");
        assert!(
            (dyad - 2.00).abs() < 0.03,
            "repeated dyad should pin at its own attack 2.00, got {dyad:.3}: {knots:?}"
        );
        assert!(
            target(2.00).is_none(),
            "the single C must not also claim the dyad's attack: {knots:?}"
        );
        assert!(
            (target(0.50).unwrap() - 0.50).abs() < 0.03,
            "first dyad stays on 0.50: {knots:?}"
        );
        assert!(
            (target(2.75).unwrap() - 3.00).abs() < 0.03,
            "following note stays on 3.00: {knots:?}"
        );
    }

    fn attack_frames(
        count: usize,
        tail_from: usize,
        tail_energy: f32,
    ) -> (Vec<[f32; 12]>, Vec<f32>) {
        let mut frames = Vec::with_capacity(count);
        let mut energies = Vec::with_capacity(count);
        for i in 0..count {
            let mut frame = [0.0_f32; 12];
            frame[0] = 1.0;
            // One final full-energy attack right before a constant
            // quiet tail: the boundary is the last moment that lifts
            // the salience.
            let energy = if i + 1 == tail_from {
                1.0
            } else if i >= tail_from {
                tail_energy
            } else {
                0.1
            };
            frames.push(frame);
            energies.push(energy);
        }
        (frames, energies)
    }

    #[test]
    fn a_decaying_tail_is_not_the_last_note() {
        // Ten loud alternating attacks, then a long, quiet, stationary
        // ring: the last worth-aligning attack is the boundary.
        let (frames, energies) = attack_frames(200, 10, 0.01);
        let last = last_attack_frame(&frames, &energies).expect("attacks exist");
        assert!(
            (6..=10).contains(&last),
            "last attack should sit at the boundary, got {last}"
        );
    }

    #[test]
    fn alignment_ends_after_the_final_notes_printed_span() {
        let (frames, energies) = attack_frames(200, 10, 0.01);
        let hop = 0.01;
        let stop = alignment_end_frame(&frames, &energies, hop, 0.05);
        assert!(stop < 200, "the quiet tail is trimmed: {stop}");
        let last = last_attack_frame(&frames, &energies).unwrap();
        // 0.05 s final note + one frame of margin.
        assert_eq!(stop, last + 6);
    }

    #[test]
    fn a_performance_that_fills_the_file_is_not_trimmed() {
        let (frames, energies) = attack_frames(20, 18, 0.01);
        let stop = alignment_end_frame(&frames, &energies, 0.01, 0.05);
        assert_eq!(stop, 20, "a sub-second tail is left alone");
    }

    #[test]
    fn missing_energies_disable_trimming() {
        let (frames, _) = attack_frames(50, 10, 0.01);
        assert!(last_attack_frame(&frames, &[]).is_none());
        assert_eq!(alignment_end_frame(&frames, &[], 0.01, 1.0), 50);
    }

    #[test]
    fn a_held_score_frame_maps_to_its_earliest_audio_visit() {
        // A vertical run of HOLD cells keeps score frame 1 on audio
        // frames 11..14 while the chord rings. Its onset is frame 11,
        // not the 12.5 mean (which would light the chord ~70 ms late).
        let warp = [
            (10_usize, 0_usize),
            (11, 1),
            (12, 1),
            (13, 1),
            (14, 1),
            (15, 2),
            (16, 3),
        ];
        let map = build_note_map(&warp, 4, 0.5);
        assert_eq!(map.audio_frames[1], 11.0);
        assert_eq!(map.audio_frames[2], 15.0);
        assert_eq!(map.audio_time_at(1), 5.5);
    }
    #[test]
    fn omitted_internal_measures_are_recovered_and_kept_through_the_hold() {
        // Eight 2 s measures of quarter-note melody; the recording plays
        // measures 1, 2, 5, 6, 7, 8 and omits printed measures 3 and 4
        // (score 4.0..8.0 s). The ordinary alignment has to stretch four
        // printed seconds across no audio; recovery must prune the omitted
        // measures, re-align the performed material, then merge the omitted
        // notes back in a short sweep before the next performed onset.
        let mut score = Vec::new();
        let pitches = [60u8, 62, 64, 65, 67, 69, 71, 72];
        for k in 0..32 {
            let start = 0.5 * k as f64;
            score.push(note(pitches[k % pitches.len()], start, start + 0.5));
        }
        let mut performance: Vec<NoteEvent> = score
            .iter()
            .filter(|n| !(4.0..8.0).contains(&n.start_time))
            .map(|n| {
                let shift = if n.start_time >= 8.0 { 2.2 } else { 0.0 };
                note(n.pitch, n.start_time - shift, n.end_time - shift)
            })
            .collect();
        // Hold the last chord before the omission through the gap, as the
        // Winter Carols recording does with its final chord and fermata.
        if let Some(last) = performance
            .iter_mut()
            .find(|n| (n.start_time - 3.5).abs() < 1e-9)
        {
            last.end_time = 5.8;
        }
        let chroma = chroma_of(&render_harmonic(&performance, RATE));
        let measures: Vec<(f64, f64)> = (0..8)
            .map(|m| (m as f64 * 2.0, m as f64 * 2.0 + 2.0))
            .collect();
        let result = align_with_movements_recovering_omissions(
            &score,
            &chroma,
            AlignmentOptions::default(),
            &[],
            &measures,
        )
        .unwrap();
        let quality = result.quality(&chroma);
        assert!(
            quality.failures().is_empty(),
            "recovered alignment must pass the guard: {}",
            quality.summary()
        );
        assert_eq!(result.timeline.notes.len(), score.len());
        let mut by_score = std::collections::BTreeMap::new();
        for placed in &result.timeline.notes {
            by_score.insert((placed.score_start * 1000.0).round() as i64, placed);
        }
        let before = by_score.get(&3500).expect("last note before the omission");
        let after = by_score.get(&8000).expect("first note after the omission");
        assert!(
            (before.audio_start - 3.5).abs() < 0.15,
            "last performed note before the gap stayed at {:.3}, expected ~3.5",
            before.audio_start
        );
        assert!(
            (after.audio_start - 5.8).abs() < 0.15,
            "first performed note after the gap moved to {:.3}, expected ~5.8",
            after.audio_start
        );
        assert!(
            before.audio_end >= after.audio_start - 0.15,
            "the last performed note must hold through the omission"
        );
        let omitted = by_score
            .get(&6000)
            .expect("omitted measure note stays in timeline");
        assert!(
            omitted.audio_start > before.audio_start && omitted.audio_start < after.audio_start,
            "omitted notes sweep between the performed neighbours: {:.3} not in ({:.3}, {:.3})",
            omitted.audio_start,
            before.audio_start,
            after.audio_start
        );
        // The scroll map crosses the omitted measures in the same short
        // sweep as their notes, then reaches the next performed onset;
        // it must not hold every omitted frame at the next onset (that
        // maps the omission box edge behind the sweep anchors and reads
        // as a backward scroll rewind).
        let map_at = |score: f64| result.timeline.audio_at_score(score).unwrap();
        let sweep_start = after.audio_start - 0.12;
        assert!(
            (map_at(3.5) - before.audio_start).abs() < 0.15,
            "last performed onset must map to its own time before the sweep, got {:.3}",
            map_at(3.5)
        );
        assert!(
            map_at(4.0) >= sweep_start - 1e-6 && map_at(4.0) < map_at(6.0),
            "omitted-measure map must advance through the sweep: 4.0->{:.3}, 6.0->{:.3}",
            map_at(4.0),
            map_at(6.0)
        );
        assert!(
            (map_at(6.0) - (sweep_start + 0.12 * 2.5 / 4.5)).abs() < 0.02,
            "mid-omission map should follow the sweep clock, got {:.3}",
            map_at(6.0)
        );
        assert!(
            (map_at(8.0) - after.audio_start).abs() < 0.15,
            "next performed measure must map to its sounding onset, got {:.3}",
            map_at(8.0)
        );
    }

    fn manual_chroma(frames: Vec<[f32; 12]>, hop: f64) -> ChromaFeatures {
        let n = frames.len();
        ChromaFeatures {
            frames,
            energies: vec![1.0; n],
            onset_strength: vec![0.0; n],
            spectral_flatness: vec![0.0; n],
            levels: vec![1.0; n],
            hop_time: hop,
            sample_rate: RATE,
            audio_duration: n as f64 * hop,
            options: ChromaOptions::default(),
        }
    }

    fn placed(
        pitch: u8,
        score_start: f64,
        score_end: f64,
        audio_start: f64,
        audio_end: f64,
        confidence: f32,
    ) -> AlignedNoteEvent {
        AlignedNoteEvent {
            pitch,
            audio_start,
            audio_end,
            score_start,
            score_end,
            velocity: 100,
            track: 0,
            confidence,
        }
    }

    fn omission_fixture(
        attacks: &[f64],
        frames: Vec<[f32; 12]>,
    ) -> (Vec<(f64, f64)>, AlignedTimeline, ChromaFeatures) {
        // Five 2 s measures. Measures 0,1,4 are supported except the weak
        // last onset (3.5) of measure 1; measure 2 has 3 of 8 onsets on
        // attacks and weak confidence (a strict-run neighbor); measure 3 is
        // wholly unsupported.
        let measures: Vec<(f64, f64)> = (0..5)
            .map(|m| (m as f64 * 2.0, m as f64 * 2.0 + 2.0))
            .collect();
        let mut notes = Vec::new();
        for &(s, a) in &[
            (0.0, 0.0),
            (0.5, 0.5),
            (1.0, 1.0),
            (1.5, 1.5),
            (2.0, 2.0),
            (2.5, 2.5),
            (3.0, 3.0),
        ] {
            notes.push(placed(60, s, s + 0.5, a, a + 0.4, 0.9));
        }
        // Weak boundary onset at 3.5: C+A (pcs 0 and 9).
        notes.push(placed(60, 3.5, 4.0, 3.7, 4.0, 0.6));
        notes.push(placed(69, 3.5, 4.0, 3.7, 4.0, 0.6));
        for k in 0..8 {
            let s = 4.0 + 0.25 * k as f64;
            let (a, conf) = if k < 3 {
                (4.0 + 0.25 * k as f64, 0.9)
            } else {
                (5.0 + 0.1 * (k - 3) as f64, 0.34)
            };
            notes.push(placed(60, s, s + 0.25, a, a + 0.2, conf));
        }
        for k in 0..6 {
            let s = 6.0 + 0.25 * k as f64;
            let a = 6.1 + 0.1 * k as f64;
            notes.push(placed(60, s, s + 0.25, a, a + 0.2, 0.34));
        }
        // Supported measure 4; its first onset is C+E+G (pcs 0,4,7).
        for (i, pitch) in [60_u8, 64, 67].iter().enumerate() {
            notes.push(placed(*pitch, 8.0, 8.5, 10.0 + 0.01 * i as f64, 10.4, 0.9));
        }
        for k in 1..4 {
            let s = 8.0 + 0.5 * k as f64;
            let a = 10.0 + 0.5 * k as f64;
            notes.push(placed(60, s, s + 0.5, a, a + 0.4, 0.9));
        }
        let chroma = manual_chroma(frames, 0.1);
        let timeline = AlignedTimeline::new(notes, 12.0, RATE, Vec::new())
            .with_audio_attacks(attacks.to_vec());
        (measures, timeline, chroma)
    }

    #[test]
    fn partial_and_neighbor_measure_omissions_extend_to_the_true_boundary() {
        let mut attacks = vec![
            0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 4.0, 4.25, 4.5, 10.0, 10.5, 11.0, 11.5,
        ];
        // Silent audio: no later attack voices the weak 3.5 boundary group,
        // so the omission extends back to 3.5.
        let (measures, timeline, chroma) =
            omission_fixture(&attacks.clone(), vec![[0.0; 12]; 120]);
        let runs = detect_omitted_measure_runs(&measures, &timeline, &chroma);
        assert_eq!(runs, vec![(3.5, 8.0)]);

        // The same boundary group with its own later voiced attack (5.5) is
        // a performed note parked early, not part of the omission: the run
        // must keep its measure boundary at 4.0 so the snap can rescue it.
        attacks.push(5.5);
        let mut frames = vec![[0.0; 12]; 120];
        for frame in 53..=63 {
            frames[frame][0] = 0.9;
            frames[frame][9] = 0.8;
        }
        let (measures, timeline, chroma) = omission_fixture(&attacks, frames);
        let runs = detect_omitted_measure_runs(&measures, &timeline, &chroma);
        assert_eq!(runs, vec![(4.0, 8.0)]);

        // An attack at 9.0 that voices both the boundary dyad and the next
        // printed chord belongs to the next chord (its fit is clearly
        // better); it must not make the omitted boundary group look
        // performed, so the omission still extends to 3.5.
        attacks.push(9.0);
        let mut frames = vec![[0.0; 12]; 120];
        for frame in 88..=98 {
            frames[frame][0] = 0.8;
            frames[frame][4] = 0.02;
            frames[frame][7] = 0.9;
            frames[frame][9] = 0.3;
        }
        let (measures, timeline, chroma) = omission_fixture(&attacks, frames);
        let runs = detect_omitted_measure_runs(&measures, &timeline, &chroma);
        assert_eq!(runs, vec![(3.5, 8.0)]);
    }

    #[test]
    fn boundary_cluster_before_an_omission_moves_back_and_keeps_the_map_in_order() {
        // Reproduces the Winter Carols ending boundary: the last performed
        // chord before the omission landed one attack late on a chord that
        // shares its F, and the F-only note before it sits on the chord's
        // true attack. The snap must move the chord back to the attack that
        // voices its full F+C content and relocate the displaced F note to
        // its own earlier attack, updating the playhead map with both.
        let hop = 0.02;
        let mut frames = vec![[0.0_f32; 12]; 100];
        let mut paint = |frame: usize, bins: &[(usize, f32)]| {
            for f in frame.saturating_sub(2)..=(frame + 8).min(99) {
                for &(pc, amp) in bins {
                    frames[f][pc] = amp;
                }
            }
        };
        paint(20, &[(5, 1.0)]); // 0.40 F
        paint(35, &[(5, 1.0)]); // 0.70 F
        paint(60, &[(5, 1.0), (0, 0.9)]); // 1.20 F+C
        paint(80, &[(5, 1.0), (0, 0.09)]); // 1.60 F+D-ish, C only ringing
        paint(90, &[(4, 1.0)]); // 1.80 next performed note E
        let chroma = manual_chroma(frames, hop);
        let notes = vec![
            placed(65, 0.00, 0.25, 0.40, 0.65, 1.0),
            placed(65, 0.25, 0.50, 1.20, 1.45, 1.0),
            placed(65, 0.50, 0.75, 1.60, 1.80, 1.0),
            placed(72, 0.50, 0.75, 1.60, 1.80, 1.0),
            placed(64, 1.00, 1.25, 1.80, 2.00, 1.0),
        ];
        let map: Vec<f64> = (0..100).map(|f| 0.40 + f as f64 * hop).collect();
        let timeline = AlignedTimeline::new(notes, 2.0, RATE, Vec::new())
            .with_score_map(map, hop)
            .with_audio_attacks(vec![0.40, 0.70, 1.20, 1.60, 1.80]);
        let mut aligned = AlignmentResult {
            timeline,
            mean_path_cost: 0.0,
        };
        snap_groups_before_omissions(&mut aligned, &chroma, &[(0.55, 1.0)]);
        let start_of = |score: f64| {
            aligned
                .timeline
                .notes
                .iter()
                .filter(|n| (n.score_start - score).abs() < 1e-6)
                .map(|n| n.audio_start)
                .fold(f64::INFINITY, f64::min)
        };
        assert!(
            (start_of(0.50) - 1.20).abs() < 0.03,
            "F+C chord should move back to the 1.20 attack that voices it, got {:.3}",
            start_of(0.50)
        );
        assert!(
            (start_of(0.25) - 0.70).abs() < 0.03,
            "displaced F note should move to the 0.70 attack, got {:.3}",
            start_of(0.25)
        );
        assert!(
            (start_of(0.00) - 0.40).abs() < 0.03,
            "earlier unaffected note stays at 0.40, got {:.3}",
            start_of(0.00)
        );
        assert!(
            (start_of(1.00) - 1.80).abs() < 0.03,
            "next performed note after the omission stays at 1.80, got {:.3}",
            start_of(1.00)
        );
        let map_at = |score: f64| aligned.timeline.audio_at_score(score).unwrap();
        assert!(
            (map_at(0.25) - 0.70).abs() < 0.04,
            "map at 0.25 should follow the moved F note, got {:.3}",
            map_at(0.25)
        );
        assert!(
            (map_at(0.50) - 1.20).abs() < 0.04,
            "map at 0.50 should follow the moved chord, got {:.3}",
            map_at(0.50)
        );
        assert!(
            map_at(0.0) <= map_at(0.25) + 1e-9 && map_at(0.25) <= map_at(0.50) + 1e-9,
            "map must remain non-decreasing: 0.0->{:.3}, 0.25->{:.3}, 0.50->{:.3}",
            map_at(0.0),
            map_at(0.25),
            map_at(0.50)
        );
    }
}
