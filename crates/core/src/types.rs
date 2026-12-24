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

/// Where one transcribed note lives on the printed page.
///
/// A 1:1 sidecar to [`NoteEvent`] (same order, same content notes) that
/// carries the written-music facts the sheet-scroll view needs to place
/// the note's highlight on the re-flowed staff strip: which page, which
/// measure of that page, which staff, and the *written* pitch (diatonic
/// step + accidental + octave, before transposition into MIDI order).
///
/// `position_q` is the note's start inside its measure, measured in
/// quarter notes from the barline; `measure_len_q` is that measure's
/// written length in the same units. The fraction
/// `position_q / measure_len_q` is what scroll geometry keys on — it's
/// independent of tempo, divisions, and mid-score `<divisions>` changes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SheetNoteMeta {
    /// Zero-based page of the score the note was printed on.
    pub page: u16,
    /// Zero-based measure index *within that page* (pages restart the
    /// count; [`MeasureSpan::measure`] numbers them page-locally too).
    pub measure: u32,
    /// One-based MusicXML staff number; staff 1 is the top staff of the
    /// system (treble on a piano grand staff), staff 2 the bottom.
    pub staff: u8,
    /// Diatonic step, 0 = C through 6 = B.
    pub step: u8,
    /// Written accidental (-2 double flat … 2 double sharp). Never shifts
    /// the note's staff position — only its sounding pitch.
    pub alter: i8,
    /// Written octave (C4 = middle C, MusicXML numbering).
    pub octave: i8,
    /// The staff the note was read with: diatonic index of that staff's
    /// bottom line as drawn (`octave × 7 + step`, where C4 = 28). Root
    /// position notes are placed above it from here, so a mid-score clef
    /// change is carried by the notes instead of special geometry.
    pub bottom_line_diatonic: i16,
    /// Note start inside the measure, in quarter notes.
    pub position_q: f32,
    /// The measure's written length, in quarter notes. > 0 so the
    /// position fraction always divides.
    pub measure_len_q: f32,
    /// MusicXML marks this note as a tie stop but the transcription
    /// never saw a matching tie start (the OMR dropped that printed
    /// segment). Recovery can fold an unmatched printed onset chord
    /// back into this note instead of inventing a second attack.
    #[serde(default)]
    pub orphan_tie_stop: bool,
}

impl SheetNoteMeta {
    /// Diatonic index of the written pitch (`octave × 7 + step`, C4 = 28):
    /// one step per line/space of the staff.
    pub fn diatonic(&self) -> i16 {
        i16::from(self.octave) * 7 + i16::from(self.step)
    }
}

/// One measure's timing span, as written on a page (before any
/// cross-page offsetting). Scroll anchors: each measure's box on the
/// staff strip pairs with its start time.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MeasureSpan {
    /// Zero-based measure index within its page.
    pub measure: u32,
    /// Measure start, seconds on the page's local clock.
    pub start_time: f64,
    /// Written duration, seconds on the same clock (from the notes'
    /// actual cursor advance, so pickup measures come out short).
    pub duration: f64,
    /// Written length in quarter notes (divisions-independent x basis).
    pub length_q: f32,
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

    /// The alignment's own score-time → audio-time mapping: one audio
    /// second per score frame, on the frame clock the chroma extractor
    /// actually ran at. Consumers (the sheet scroll) must prefer this
    /// over re-deriving a clock from `warp_path` + `audio_duration` —
    /// a re-derived hop differs by the extractor's tail padding and
    /// desyncs the scroll from the highlights it indexes. Empty when
    /// the timeline was built without a warp (then re-deriving is all
    /// a consumer can do).
    #[serde(default)]
    pub score_to_audio: Vec<f64>,
    /// The score-frame grid's hop in seconds — the clock
    /// [`AlignedTimeline::audio_at_score`] indexes `score_to_audio`
    /// by. 0.0 when the map is absent.
    #[serde(default)]
    pub score_hop_time: f64,
    /// Score-clock offset for `score_to_audio`: when a recording performs
    /// only an excerpt, the alignment runs on the excerpt's notes shifted
    /// to start at 0 while the timeline stays on the printed score's
    /// clock. [`AlignedTimeline::audio_at_score`] subtracts this before
    /// indexing the map. 0.0 for a whole-score alignment.
    #[serde(default)]
    pub score_time_offset: f64,
    /// Audio attack times, in seconds. The score says which notes are
    /// printed; this says when the recording actually struck something.
    /// The sheet uses them to time printed heads the transcription
    /// dropped (a ghost note has no score row, so its onset is only
    /// knowable from the audio itself). Empty when the timeline was
    /// built without audio or from an older dump.
    #[serde(default)]
    pub audio_attack_times: Vec<f64>,
    /// First audio instant that belongs to the score's performance,
    /// seconds. The recording may carry a spoken introduction or other
    /// non-music before this; visualizations stay hidden until it.
    /// Defaults to 0.0 for timelines built without region detection.
    #[serde(default)]
    pub music_start: f64,
    /// Last audio instant that belongs to the performance (end of a
    /// detected non-music outro; the recording's duration otherwise).
    #[serde(default)]
    pub music_end: f64,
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
        let max_note_duration = notes.iter().map(|n| n.duration()).fold(0.0_f64, f64::max);
        Self {
            notes,
            audio_duration,
            sample_rate,
            warp_path,
            max_note_duration,
            score_to_audio: Vec::new(),
            score_hop_time: 0.0,
            score_time_offset: 0.0,
            audio_attack_times: Vec::new(),
            music_start: 0.0,
            music_end: audio_duration,
        }
    }

    /// Attaches the alignment's score→audio map (one audio-second
    /// value per score frame, on the extractor's own hop clock). The
    /// warp is the authority; this is the same mapping the note
    /// windows were built with, so scroll and highlights agree by
    /// construction.
    pub fn with_score_map(mut self, score_to_audio: Vec<f64>, score_hop_time: f64) -> Self {
        self.score_to_audio = score_to_audio;
        self.score_hop_time = score_hop_time;
        self
    }

    /// Declares that the score map's clock starts at `offset` seconds on
    /// the printed score timeline (an excerpt-only performance; see
    /// [`Self::score_time_offset`]).
    pub fn with_score_offset(mut self, offset: f64) -> Self {
        self.score_time_offset = offset;
        self
    }

    /// Attaches the recording's attack times (see
    /// [`AlignedTimeline::audio_attack_times`]).
    pub fn with_audio_attacks(mut self, attacks: Vec<f64>) -> Self {
        self.audio_attack_times = attacks;
        self
    }

    /// Attaches the detected music span (see [`Self::music_start`] and
    /// [`Self::music_end`]); clamped to the recording's duration.
    pub fn with_music_span(mut self, start: f64, end: f64) -> Self {
        let start = if start.is_finite() {
            start.clamp(0.0, self.audio_duration.max(0.0))
        } else {
            0.0
        };
        let end = if end.is_finite() {
            end.clamp(start, self.audio_duration.max(start))
        } else {
            self.audio_duration.max(start)
        };
        self.music_start = start;
        self.music_end = end;
        self
    }

    /// Audio time a score instant maps to, through the alignment's
    /// own warp mapping. `None` without one — the consumer must then
    /// derive a mapping from `warp_path` (and accept the derived
    /// clock's skew).
    pub fn audio_at_score(&self, score_time: f64) -> Option<f64> {
        if self.score_to_audio.is_empty() || self.score_hop_time <= 0.0 {
            return None;
        }
        let local_time = (score_time - self.score_time_offset).max(0.0);
        let frame = ((local_time / self.score_hop_time).round() as usize)
            .min(self.score_to_audio.len() - 1);
        Some(self.score_to_audio[frame])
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

        let active = |t: f64| {
            timeline
                .active_at(t)
                .iter()
                .map(|n| n.pitch)
                .collect::<Vec<_>>()
        };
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
