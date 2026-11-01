//! Note data types, before and after alignment.

use serde::{Deserialize, Serialize};

/// Default sample rate recorded into [`AlignedTimeline`] (44.1 kHz mono mixdown
/// target of the chroma extraction pipeline).
pub const DEFAULT_SAMPLE_RATE: u32 = 44_100;

/// A note event extracted from a score source (MIDI or OMR/MusicXML) *before*
/// alignment to the artist's actual recording.
///
/// Times are in seconds, relative to the score's own clock (derived from the
/// MIDI tempo map or the MusicXML tempo markings).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteEvent {
    /// MIDI note number, 0–127 (60 = middle C, 69 = A4/440 Hz).
    pub pitch: u8,
    /// Score-relative start time in seconds.
    pub start_time: f64,
    /// Score-relative end time in seconds (start < end).
    pub end_time: f64,
    /// Note-on velocity, 0–127.
    pub velocity: u8,
    /// Zero-based index of the source track the note came from.
    pub track: u16,
    /// Instrument name when the source provides one (e.g. General MIDI
    /// program name); `None` for scores without instrument information.
    pub instrument: Option<String>,
}

impl NoteEvent {
    /// Duration of the note in score time, in seconds.
    pub fn duration(&self) -> f64 {
        self.end_time - self.start_time
    }
}

/// A note event *after* alignment to the artist's actual audio recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignedNoteEvent {
    /// MIDI note number, 0–127.
    pub pitch: u8,
    /// Start time in audio-space (as actually performed), seconds.
    pub audio_start: f64,
    /// End time in audio-space, seconds.
    pub audio_end: f64,
    /// Original score-time start (kept for reference/debugging).
    pub score_start: f64,
    /// Original score-time end.
    pub score_end: f64,
    /// Note-on velocity, 0–127.
    pub velocity: u8,
    /// Zero-based source track index.
    pub track: u16,
    /// DTW alignment confidence, 0.0 (untrustworthy) – 1.0 (solid).
    pub confidence: f32,
}

impl AlignedNoteEvent {
    /// Duration of the note in audio time, in seconds.
    pub fn duration(&self) -> f64 {
        self.audio_end - self.audio_start
    }
}

/// The full result of aligning a score to an audio recording: notes mapped
/// from score time into audio time, plus the raw DTW warp path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignedTimeline {
    /// Aligned notes, sorted ascending by [`AlignedNoteEvent::audio_start`].
    pub notes: Vec<AlignedNoteEvent>,
    /// Total duration of the target audio in seconds.
    pub audio_duration: f64,
    /// Sample rate of the audio the timeline was aligned against.
    pub sample_rate: u32,
    /// DTW warp path as `(score frame index, audio frame index)` pairs,
    /// ordered along the path. Diagnostic; used to visualize alignment.
    #[serde(default)]
    pub warp_path: Vec<(usize, usize)>,

    /// Longest note in the timeline, in audio seconds. Lets
    /// [`AlignedTimeline::active_at`] bound its backward scan; recomputed by
    /// [`AlignedTimeline::new`].
    #[serde(default)]
    max_note_duration: f64,
}

impl AlignedTimeline {
    /// Builds a timeline. Notes are sorted by `audio_start` so that
    /// [`AlignedTimeline::active_at`] can binary-search.
    pub fn new(
        mut notes: Vec<AlignedNoteEvent>,
        audio_duration: f64,
        sample_rate: u32,
        warp_path: Vec<(usize, usize)>,
    ) -> Self {
        notes.sort_by(|a, b| {
            a.audio_start
                .partial_cmp(&b.audio_start)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let max_note_duration = notes
            .iter()
            .map(|n| n.duration())
            .fold(0.0_f64, f64::max);
        Self {
            notes,
            audio_duration,
            sample_rate,
            warp_path,
            max_note_duration,
        }
    }

    /// All notes sounding at audio time `t` (`audio_start <= t < audio_end`).
    ///
    /// Notes must have been laid out by [`AlignedTimeline::new`] (sorted);
    /// the query is then a bounded binary search, not a full scan.
    pub fn active_at(&self, t: f64) -> Vec<&AlignedNoteEvent> {
        // Everything with start <= t ends at this index; scan backwards from
        // there only as far as the longest possible still-sounding note.
        let upper = self.notes.partition_point(|n| n.audio_start <= t);
        let cutoff = t - self.max_note_duration;
        let lower = self.notes[..upper].partition_point(|n| n.audio_start <= cutoff);
        self.notes[lower..upper]
            .iter()
            .filter(|n| n.audio_end > t)
            .collect()
    }
}

/// Scientific pitch notation for a MIDI note number: 0 → "C-1", 21 → "A0",
/// 60 → "C4", 69 → "A4" (concert A), 127 → "G9".
pub fn pitch_name(pitch: u8) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    format!("{}{}", NAMES[(pitch as usize) % 12], pitch as i32 / 12 - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_note() -> NoteEvent {
        NoteEvent {
            pitch: 60,
            start_time: 0.0,
            end_time: 0.5,
            velocity: 100,
            track: 3,
            instrument: Some("Violin".to_string()),
        }
    }

    #[test]
    fn note_event_serde_round_trip() {
        let json = serde_json::to_string(&sample_note()).unwrap();
        let back: NoteEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(sample_note(), back);
    }

    #[test]
    fn pitch_name_boundaries() {
        assert_eq!(pitch_name(0), "C-1");
        assert_eq!(pitch_name(21), "A0");
        assert_eq!(pitch_name(60), "C4");
        assert_eq!(pitch_name(69), "A4");
        assert_eq!(pitch_name(127), "G9");
    }

    #[test]
    fn timeline_active_at_window_query() {
        let note = |pitch: u8, start: f64, end: f64| AlignedNoteEvent {
            pitch,
            audio_start: start,
            audio_end: end,
            score_start: start,
            score_end: end,
            velocity: 100,
            track: 0,
            confidence: 1.0,
        };
        // Deliberately unsorted; `new` must sort by audio_start.
        let timeline = AlignedTimeline::new(
            vec![note(64, 10.0, 10.1), note(60, 5.0, 5.5), note(62, 5.4, 6.4)],
            12.0,
            DEFAULT_SAMPLE_RATE,
            vec![],
        );

        let active = |t: f64| timeline.active_at(t).iter().map(|n| n.pitch).collect::<Vec<_>>();
        assert!(active(4.9).is_empty());
        assert_eq!(active(5.0), [60]);
        assert_eq!(active(5.45), [60, 62]);
        // End times are exclusive.
        assert_eq!(active(5.5), [62]);
        assert!(active(6.5).is_empty());
        assert_eq!(active(10.0), [64]);
        // Notes are exposed sorted ascending by audio_start.
        assert_eq!(timeline.notes[0].pitch, 60);
    }
}
