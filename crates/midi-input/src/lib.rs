//! Standard MIDI File parsing for Scoreline.
//!
//! Converts SMF note events into [`scoreline_core::NoteEvent`]s with times in
//! **seconds**, walking the file's tempo map:
//!
//! * tempo changes across all tracks merge into one map (absolute ticks),
//! * SMPTE (time-based) files ignore tempo events per the SMF spec and use a
//!   fixed ticks-per-second conversion,
//! * note-on/note-off pairs match per (channel, key) in FIFO order, so
//!   repeated same-pitch notes pair in playback order,
//! * note-on with velocity 0 counts as a note-off per the MIDI spec,
//! * notes left open at a track's end are closed at that track's final event
//!   time,
//! * General MIDI percussion on channel 10 (zero-based index 9) is filtered
//!   by default — see [`ParseOptions`].
//!
//! Time-signature meta events are *not* extracted in v1: the alignment core
//! works in seconds and pitch classes, which never reference measures.

mod error;

pub use error::{read_file, MidiError};

use midly::{MetaMessage, MidiMessage, Smf, Timing, TrackEventKind};
use scoreline_core::NoteEvent;
use std::collections::{BTreeMap, VecDeque};

/// Default tempo when the file declares none: 500 000 µs per quarter note
/// (120 BPM), per the SMF spec.
const DEFAULT_TEMPO_MICROS: u32 = 500_000;

/// Knobs controlling how an SMF converts to note events.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParseOptions {
    /// Drop General MIDI percussion (channel 10, zero-based index 9).
    /// Default `true`: drum hits would otherwise appear as melodic notes
    /// in the visualization.
    pub filter_percussion: bool,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            filter_percussion: true,
        }
    }
}

/// A tempo change recorded in the file: from `tick` onward, a quarter note
/// takes `micros_per_quarter` microseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TempoPoint {
    pub tick: u64,
    /// Microseconds per quarter note (500 000 → 120 BPM).
    pub micros_per_quarter: u32,
}

/// How the file expresses the flow of time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MidiTiming {
    /// Musical time: tempo-map based; `ticks_per_quarter` is the header
    /// division (PPQ).
    Metric { ticks_per_quarter: u16 },
    /// SMPTE time: fixed ticks-per-second; tempo events ignored per spec.
    TimeBased { ticks_per_second: f64 },
}

/// The result of parsing one Standard MIDI File.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedMidi {
    /// Every note in the file, sorted ascending by `start_time`.
    pub notes: Vec<NoteEvent>,
    /// Score duration in seconds: the time of the file's final event.
    pub duration: f64,
    pub timing: MidiTiming,
    /// Tempo changes as recorded, sorted by tick. Empty for SMPTE files.
    pub tempo_points: Vec<TempoPoint>,
}

/// Parses an SMF from raw bytes with default [`ParseOptions`].
pub fn parse_midi_bytes(data: &[u8]) -> Result<ParsedMidi, MidiError> {
    parse_midi(data, ParseOptions::default())
}

/// Reads and parses an SMF from disk with default [`ParseOptions`].
pub fn parse_midi_file(path: impl AsRef<std::path::Path>) -> Result<ParsedMidi, MidiError> {
    parse_midi_bytes(&read_file(&path)?)
}

/// Parses an SMF, converting ticks to seconds via the file's tempo map.
///
/// Track identity is preserved: each [`NoteEvent::track`] indexes the SMF
/// track it came from (0-based), so render styles can color per track while
/// alignment still receives one merged timeline.
pub fn parse_midi(data: &[u8], options: ParseOptions) -> Result<ParsedMidi, MidiError> {
    let Smf { header, tracks } = Smf::parse(data)?;

    // Pass 1: absolute-tick tempo transitions and each track's end tick.
    let mut tempo_points: Vec<TempoPoint> = Vec::new();
    let mut track_end_ticks = Vec::with_capacity(tracks.len());
    for track in &tracks {
        let mut abs_tick = 0u64;
        for event in track {
            abs_tick += event.delta.as_int() as u64;
            if let TrackEventKind::Meta(MetaMessage::Tempo(tempo)) = &event.kind {
                tempo_points.push(TempoPoint {
                    tick: abs_tick,
                    micros_per_quarter: tempo.as_int(),
                });
            }
        }
        track_end_ticks.push(abs_tick);
    }

    let timing = match header.timing {
        Timing::Metrical(tpqn) => {
            let tpqn = tpqn.as_int();
            if tpqn == 0 {
                return Err(MidiError::InvalidTiming(
                    "header declares zero ticks per quarter note".to_string(),
                ));
            }
            MidiTiming::Metric {
                ticks_per_quarter: tpqn,
            }
        }
        Timing::Timecode(fps, subframe) => {
            let ticks_per_second = f64::from(fps.as_int()) * f64::from(subframe);
            if ticks_per_second <= 0.0 {
                return Err(MidiError::InvalidTiming(format!(
                    "SMPTE division has no positive ticks-per-second (fps={}, ticks/frame={})",
                    fps.as_int(),
                    subframe,
                )));
            }
            // Tempo events are meaningless in SMPTE files; drop them.
            tempo_points.clear();
            MidiTiming::TimeBased { ticks_per_second }
        }
    };

    let converter = TickConverter::new(&timing, &tempo_points)?;

    // Pass 2: extract paired notes per track.
    let mut notes: Vec<NoteEvent> = Vec::new();
    for (track_index, track) in tracks.iter().enumerate() {
        let track_id = u16::try_from(track_index).expect("more than 65535 tracks in one SMF");
        extract_track_notes(
            track,
            track_id,
            track_end_ticks[track_index],
            &options,
            &converter,
            &mut notes,
        );
    }

    // One merged timeline, in playback order.
    notes.sort_by(|a, b| {
        a.start_time
            .partial_cmp(&b.start_time)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let last_tick = track_end_ticks.iter().copied().max().unwrap_or(0);
    Ok(ParsedMidi {
        duration: converter.tick_to_secs(last_tick),
        notes,
        timing,
        tempo_points,
    })
}

/// Note-pairing state for one track, keyed by (MIDI channel, note number).
type OpenNotes = BTreeMap<(u8, u8), VecDeque<(u64, u8, u8)>>;

/// Parallel tempo segments: per segment, the absolute tick it starts at, the
/// elapsed seconds at that tick, the active microseconds-per-quarter, and the
/// file's ticks-per-quarter for arithmetic.
type TempoSegments = (Vec<u64>, Vec<f64>, Vec<u32>, f64);

/// Extracts paired note events from one track, appending to `out`.
fn extract_track_notes<'a>(
    track: &'a [midly::TrackEvent<'a>],
    track_id: u16,
    track_end_tick: u64,
    options: &ParseOptions,
    converter: &TickConverter,
    out: &mut Vec<NoteEvent>,
) {
    // (channel, key) -> queue of open onsets (onset tick, velocity, GM
    // program captured at onset). BTreeMap keeps dangling-note iteration
    // deterministic.
    let mut open: OpenNotes = BTreeMap::new();
    // Current GM program per channel; used for NoteEvent::instrument.
    let mut programs = [0u8; 16];

    let close_note = |open: &mut OpenNotes,
                      channel: u8,
                      key: u8,
                      tick: u64,
                      out: &mut Vec<NoteEvent>| {
        if let Some((onset_tick, velocity, program)) =
            open.entry((channel, key)).or_default().pop_front()
        {
            out.push(NoteEvent {
                pitch: key,
                start_time: converter.tick_to_secs(onset_tick),
                end_time: converter.tick_to_secs(tick),
                velocity,
                track: track_id,
                instrument: gm_name(program),
            });
        }
    };

    let mut abs_tick = 0u64;
    for event in track {
        abs_tick += event.delta.as_int() as u64;
        // Channel-voice messages carry their MIDI channel on `TrackEventKind`;
        // message variants themselves are channel-less.
        let (channel, message) = match &event.kind {
            TrackEventKind::Midi { channel, message } => (channel.as_int(), message),
            _ => continue,
        };

        match message {
            MidiMessage::ProgramChange { program } => {
                programs[channel as usize] = program.as_int();
            }

            MidiMessage::NoteOn { key, vel } if vel.as_int() > 0 => {
                if !(options.filter_percussion && is_percussion(channel)) {
                    open.entry((channel, key.as_int())).or_default().push_back((
                        abs_tick,
                        vel.as_int(),
                        programs[channel as usize],
                    ));
                }
            }

            // Velocity-0 note-on counts as a note-off per the MIDI spec.
            MidiMessage::NoteOn { key, .. } | MidiMessage::NoteOff { key, .. } => {
                if !(options.filter_percussion && is_percussion(channel)) {
                    close_note(&mut open, channel, key.as_int(), abs_tick, out);
                }
            }

            _ => {}
        }
    }

    // Anything still sounding runs to the track's final event time.
    for ((_channel, key), onsets) in open.iter_mut() {
        while let Some((onset_tick, velocity, program)) = onsets.pop_front() {
            out.push(NoteEvent {
                pitch: *key,
                start_time: converter.tick_to_secs(onset_tick),
                end_time: converter.tick_to_secs(track_end_tick),
                velocity,
                track: track_id,
                instrument: gm_name(program),
            });
        }
    }
}

/// Seconds elapsed between two absolute ticks at a constant tempo.
fn elapsed_secs(
    from_tick: u64,
    to_tick: u64,
    micros_per_quarter: u32,
    ticks_per_quarter: f64,
) -> f64 {
    if to_tick <= from_tick {
        return 0.0;
    }
    (to_tick - from_tick) as f64 * f64::from(micros_per_quarter)
        / (ticks_per_quarter * 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- Raw SMF byte construction -------------------------------------

    /// MIDI variable-length quantity: 7-bit groups, big-endian, all but the
    /// final byte carrying the continuation bit.
    fn vlq(mut value: u32) -> Vec<u8> {
        let mut bytes = vec![(value & 0x7F) as u8];
        value >>= 7;
        while value > 0 {
            bytes.push((value & 0x7F) as u8);
            value >>= 7;
        }
        bytes.reverse();
        let last = bytes.len() - 1;
        for byte in bytes.iter_mut().take(last) {
            *byte |= 0x80;
        }
        bytes
    }

    /// Builds one MTrk chunk; `events` hold absolute ticks, deltas are
    /// computed; EndOfTrack is appended automatically.
    fn track_chunk(events: &[(u64, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        let mut prev_tick = 0u64;
        for (tick, mut event) in events.iter().cloned() {
            body.extend(vlq((tick - prev_tick) as u32));
            body.append(&mut event);
            prev_tick = tick;
        }
        body.extend_from_slice(&[0xFF, 0x2F, 0x00]); // EndOfTrack, delta 0
        let mut chunk = b"MTrk".to_vec();
        chunk.extend_from_slice(&(body.len() as u32).to_be_bytes());
        chunk.extend(body);
        chunk
    }

    /// Assembles a whole SMF file.
    fn midi_file(format: u16, division: u16, tracks: &[Vec<u8>]) -> Vec<u8> {
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&6u32.to_be_bytes());
        file.extend_from_slice(&format.to_be_bytes());
        file.extend_from_slice(&(tracks.len() as u16).to_be_bytes());
        file.extend_from_slice(&division.to_be_bytes());
        for track in tracks {
            file.extend(track);
        }
        file
    }

    fn note_on(channel: u8, key: u8, vel: u8) -> Vec<u8> {
        vec![0x90 | channel, key, vel]
    }

    fn note_off(channel: u8, key: u8) -> Vec<u8> {
        vec![0x80 | channel, key, 0x40]
    }

    fn program_change(channel: u8, program: u8) -> Vec<u8> {
        vec![0xC0 | channel, program]
    }

    /// FF 51 03 <micros>: tempo meta event.
    fn tempo_meta(micros_per_quarter: u32) -> Vec<u8> {
        vec![
            0xFF,
            0x51,
            0x03,
            (micros_per_quarter >> 16) as u8,
            (micros_per_quarter >> 8) as u8,
            micros_per_quarter as u8,
        ]
    }

    fn assert_close(a: f64, b: f64, context: &str) {
        assert!((a - b).abs() < 1e-9, "{context}: {a} != {b}");
    }

    // ---- Fixture expectations -------------------------------------------
    // TPQN 480 @ 120 BPM (500 000 µs/quarter) → seconds = tick / 960.
    // The 240 BPM segment starting at tick 960 → quarter note = 0.25 s.

    #[test]
    fn two_tracks_with_tempo_change() {
        let tempo_track = track_chunk(&[
            (0, tempo_meta(500_000)),
            (960, tempo_meta(250_000)),
        ]);
        let note_track = track_chunk(&[
            (0, note_on(0, 60, 100)),
            (480, note_on(0, 62, 100)),
            (480, note_off(0, 60)), // C4: 0 → 0.5 s
            (1440, note_off(0, 62)), // D4: 0.5 → 1.0 + (1440-960)·0.25/480 = 1.25 s
        ]);
        let parsed = parse_midi_bytes(&midi_file(1, 480, &[tempo_track, note_track])).unwrap();

        assert_eq!(parsed.notes.len(), 2);
        assert_eq!(parsed.notes[0].pitch, 60);
        assert_close(parsed.notes[0].start_time, 0.0, "C4 onset");
        assert_close(parsed.notes[0].end_time, 0.5, "C4 cutoff");
        assert_eq!(parsed.notes[0].track, 1);
        assert_eq!(parsed.notes[1].pitch, 62);
        assert_close(parsed.notes[1].start_time, 0.5, "D4 onset");
        assert_close(parsed.notes[1].end_time, 1.25, "D4 cutoff spans tempo change");
        assert_close(parsed.duration, 1.25, "whole file");
        // Notes arrive in file order here; also confirm output is sorted.
        assert!(parsed
            .notes
            .windows(2)
            .all(|pair| pair[0].start_time <= pair[1].start_time));
        // Tempo map recorded, final tempo wins in the tail.
        assert_eq!(parsed.tempo_points.len(), 2);
        assert_eq!(
            parsed.timing,
            MidiTiming::Metric {
                ticks_per_quarter: 480
            }
        );
    }

    #[test]
    fn zero_velocity_note_on_closes_note() {
        let track = track_chunk(&[(0, note_on(0, 60, 90)), (240, note_on(0, 60, 0))]);
        let parsed = parse_midi_bytes(&midi_file(0, 480, &[track])).unwrap();
        assert_eq!(parsed.notes.len(), 1);
        assert_close(parsed.notes[0].start_time, 0.0, "onset");
        assert_close(parsed.notes[0].end_time, 0.25, "veled-zero note-on cutoff");
        assert_eq!(parsed.notes[0].velocity, 90);
    }

    #[test]
    fn percussion_filtered_by_default_and_keepable() {
        let events: &[(u64, Vec<u8>)] = &[
            (0, note_on(9, 38, 100)), // GM percussion channel (10th)
            (0, note_on(0, 60, 100)),
            (240, note_off(9, 38)),
            (240, note_off(0, 60)),
        ];
        let track = track_chunk(events);

        let filtered = parse_midi_bytes(&midi_file(0, 480, std::slice::from_ref(&track))).unwrap();
        assert_eq!(filtered.notes.len(), 1, "drums filtered by default");
        assert_eq!(filtered.notes[0].pitch, 60);

        let kept = parse_midi(
            &midi_file(0, 480, &[track]),
            ParseOptions {
                filter_percussion: false,
            },
        )
        .unwrap();
        assert_eq!(kept.notes.len(), 2, "drums kept when filter is off");
        assert_eq!(kept.notes[0].pitch, 38);
    }

    #[test]
    fn dangling_note_on_closes_at_track_end() {
        let track = track_chunk(&[(0, note_on(0, 60, 100)), (480, note_on(0, 62, 100))]);
        let parsed = parse_midi_bytes(&midi_file(0, 480, &[track])).unwrap();
        let midi = |pitch: u8| {
            parsed
                .notes
                .iter()
                .find(|n| n.pitch == pitch)
                .expect("note exists")
        };
        assert_close(midi(60).end_time, 0.5, "no NoteOff: runs to last event");
        assert_close(midi(62).end_time, 0.5, "started last, also dangling");
    }

    #[test]
    fn same_pitch_pairs_in_playback_order() {
        let track = track_chunk(&[
            (0, note_on(0, 60, 10)),
            (240, note_on(0, 60, 20)),
            (480, note_off(0, 60)), // closes the FIRST onset (velocity 10)
        ]);
        let parsed = parse_midi_bytes(&midi_file(0, 480, &[track])).unwrap();
        assert_eq!(parsed.notes.len(), 2);
        assert_close(parsed.notes[0].start_time, 0.0, "first onset");
        assert_close(parsed.notes[0].end_time, 0.5, "off closes first onset (FIFO)");
        assert_eq!(parsed.notes[0].velocity, 10);
        assert_close(parsed.notes[1].start_time, 0.25, "second onset");
        assert_close(
            parsed.notes[1].end_time,
            0.5,
            "left open: runs to last event tick",
        );
        assert_eq!(parsed.notes[1].velocity, 20);
    }

    #[test]
    fn program_change_maps_to_gm_instrument() {
        let track = track_chunk(&[
            (0, program_change(0, 40)), // program 40 (0-based) = 41 Violin
            (0, note_on(0, 60, 100)),
            (480, note_off(0, 60)),
        ]);
        let parsed = parse_midi_bytes(&midi_file(0, 480, &[track])).unwrap();
        assert_eq!(parsed.notes[0].instrument.as_deref(), Some("Violin"));
    }

    #[test]
    fn default_program_is_acoustic_grand_piano() {
        let track = track_chunk(&[(0, note_on(0, 60, 100)), (480, note_off(0, 60))]);
        let parsed = parse_midi_bytes(&midi_file(0, 480, &[track])).unwrap();
        assert_eq!(
            parsed.notes[0].instrument.as_deref(),
            Some("Acoustic Grand Piano")
        );
    }

    #[test]
    fn smpte_timing_ignores_tempo_events() {
        // Division 0xE728 → 25 fps × 40 ticks/frame = 1000 ticks/second.
        // A tempo event is present to prove it is ignored per the SMF spec.
        let track = track_chunk(&[
            (0, tempo_meta(500_000)),
            (0, note_on(0, 60, 100)),
            (500, note_off(0, 60)),
        ]);
        let parsed = parse_midi_bytes(&midi_file(0, 0xE728, &[track])).unwrap();
        assert_eq!(
            parsed.timing,
            MidiTiming::TimeBased {
                ticks_per_second: 1000.0
            }
        );
        assert!(parsed.tempo_points.is_empty());
        assert_eq!(parsed.notes.len(), 1);
        assert_close(parsed.notes[0].start_time, 0.0, "SMPTE onset");
        assert_close(parsed.notes[0].end_time, 0.5, "SMPTE cutoff: 500 ticks @ 1000 t/s");
    }

    #[test]
    fn malformed_input_is_an_error() {
        assert!(parse_midi_bytes(b"definitely not a midi file").is_err());
        assert!(parse_midi_bytes(&[]).is_err());
    }

    #[test]
    fn empty_tracks_do_not_crash() {
        let track = track_chunk(&[]);
        let parsed = parse_midi_bytes(&midi_file(0, 480, &[track])).unwrap();
        assert!(parsed.notes.is_empty());
        assert_close(parsed.duration, 0.0, "empty file");
    }
}

/// General MIDI percussion lives on channel 10 → zero-based index 9.
const fn is_percussion(channel_zero_based: u8) -> bool {
    channel_zero_based == 9
}

/// Program change value → General MIDI instrument name; programs are
/// 0-based here although GM documentation lists them as 1–128.
fn gm_name(program: u8) -> Option<String> {
    (program < 128).then(|| GM_INSTRUMENTS[program as usize].to_string())
}

/// General MIDI Level 1 program names, indexed by (0-based) program number.
const GM_INSTRUMENTS: [&str; 128] = [
    "Acoustic Grand Piano",
    "Bright Acoustic Piano",
    "Electric Grand Piano",
    "Honky-tonk Piano",
    "Electric Piano 1",
    "Electric Piano 2",
    "Harpsichord",
    "Clavi",
    "Celesta",
    "Glockenspiel",
    "Music Box",
    "Vibraphone",
    "Marimba",
    "Xylophone",
    "Tubular Bells",
    "Dulcimer",
    "Drawbar Organ",
    "Percussive Organ",
    "Rock Organ",
    "Church Organ",
    "Reed Organ",
    "Accordion",
    "Harmonica",
    "Tango Accordion",
    "Acoustic Guitar (nylon)",
    "Acoustic Guitar (steel)",
    "Electric Guitar (jazz)",
    "Electric Guitar (clean)",
    "Electric Guitar (muted)",
    "Overdriven Guitar",
    "Distortion Guitar",
    "Guitar Harmonics",
    "Acoustic Bass",
    "Electric Bass (finger)",
    "Electric Bass (pick)",
    "Fretless Bass",
    "Slap Bass 1",
    "Slap Bass 2",
    "Synth Bass 1",
    "Synth Bass 2",
    "Violin",
    "Viola",
    "Cello",
    "Contrabass",
    "Tremolo Strings",
    "Pizzicato Strings",
    "Orchestral Harp",
    "Timpani",
    "String Ensemble 1",
    "String Ensemble 2",
    "Synth Strings 1",
    "Synth Strings 2",
    "Choir Aahs",
    "Voice Oohs",
    "Synth Choir",
    "Orchestra Hit",
    "Trumpet",
    "Trombone",
    "Tuba",
    "Muted Trumpet",
    "French Horn",
    "Brass Section",
    "Synth Brass 1",
    "Synth Brass 2",
    "Soprano Sax",
    "Alto Sax",
    "Tenor Sax",
    "Baritone Sax",
    "Oboe",
    "English Horn",
    "Bassoon",
    "Clarinet",
    "Piccolo",
    "Flute",
    "Recorder",
    "Pan Flute",
    "Blown Bottle",
    "Shakuhachi",
    "Whistle",
    "Ocarina",
    "Lead 1 (square)",
    "Lead 2 (sawtooth)",
    "Lead 3 (calliope)",
    "Lead 4 (chiff)",
    "Lead 5 (charang)",
    "Lead 6 (voice)",
    "Lead 7 (fifths)",
    "Lead 8 (bass + lead)",
    "Pad 1 (new age)",
    "Pad 2 (warm)",
    "Pad 3 (polysynth)",
    "Pad 4 (choir)",
    "Pad 5 (bowed)",
    "Pad 6 (metallic)",
    "Pad 7 (halo)",
    "Pad 8 (sweep)",
    "FX 1 (rain)",
    "FX 2 (soundtrack)",
    "FX 3 (crystal)",
    "FX 4 (atmosphere)",
    "FX 5 (brightness)",
    "FX 6 (goblins)",
    "FX 7 (echoes)",
    "FX 8 (sci-fi)",
    "Sitar",
    "Banjo",
    "Shamisen",
    "Koto",
    "Kalimba",
    "Bagpipe",
    "Fiddle",
    "Shanai",
    "Tinkle Bell",
    "Agogo",
    "Steel Drums",
    "Woodblock",
    "Taiko Drum",
    "Melodic Tom",
    "Synth Drum",
    "Reverse Cymbal",
    "Guitar Fret Noise",
    "Breath Noise",
    "Seashore",
    "Bird Tweet",
    "Telephone Ring",
    "Helicopter",
    "Applause",
    "Gunshot",
];

/// Tick → seconds, per the file's timing mode.
#[derive(Debug, Clone)]
struct TickConverter {
    inner: TickConverterInner,
}

#[derive(Debug, Clone)]
enum TickConverterInner {
    /// Segments of constant tempo: segment `i` runs from `tick[i]` (exclusive
    /// boundary with its predecessor) at rate `micros[i]`; `time[i]` is the
    /// elapsed seconds at `tick[i]`.
    Metric {
        tick: Vec<u64>,
        time: Vec<f64>,
        micros: Vec<u32>,
        ticks_per_quarter: f64,
    },
    TimeBased {
        ticks_per_second: f64,
    },
}

impl TickConverter {
    fn new(timing: &MidiTiming, tempo_points: &[TempoPoint]) -> Result<Self, MidiError> {
        let inner = match timing {
            MidiTiming::Metric { ticks_per_quarter } => {
                let (tick, time, micros, ticks_per_quarter) =
                    Self::build_metric_segments(*ticks_per_quarter, tempo_points)?;
                TickConverterInner::Metric {
                    tick,
                    time,
                    micros,
                    ticks_per_quarter,
                }
            }
            MidiTiming::TimeBased { ticks_per_second } => TickConverterInner::TimeBased {
                ticks_per_second: *ticks_per_second,
            },
        };
        Ok(Self { inner })
    }

    /// Builds parallel arrays `(tick, time, micros)`; segment 0 is always the
    /// spec-default 120 BPM until an event states otherwise.
    fn build_metric_segments(
        ticks_per_quarter: u16,
        tempo_points: &[TempoPoint],
    ) -> Result<TempoSegments, MidiError> {
        if ticks_per_quarter == 0 {
            return Err(MidiError::InvalidTiming(
                "header declares invalid ticks per quarter note (0)".to_string(),
            ));
        }

        // Merge the spec-default tempo with the file's tempo points; a later
        // event at the same tick overrides (stable sort keeps file order
        // among equals).
        let mut apply: Vec<(u64, u32)> = vec![(0, DEFAULT_TEMPO_MICROS)];
        for point in tempo_points {
            match apply.last_mut().filter(|last| last.0 == point.tick) {
                Some(last) => *last = (point.tick, point.micros_per_quarter),
                None => apply.push((point.tick, point.micros_per_quarter)),
            }
        }

        let ticks_per_quarter = f64::from(ticks_per_quarter);
        let mut tick = Vec::with_capacity(apply.len());
        let mut time = Vec::with_capacity(apply.len());
        let mut micros = Vec::with_capacity(apply.len());
        let mut running_time = 0.0;
        for (i, &(seg_tick, seg_micros)) in apply.iter().enumerate() {
            if i > 0 {
                let prev_tick = tick[i - 1];
                if seg_tick < prev_tick {
                    return Err(MidiError::InvalidTiming(format!(
                        "internal error: tempo point at tick {seg_tick} precedes {prev_tick}"
                    )));
                }
                running_time += (
                    (seg_tick - prev_tick) as f64
                ) * f64::from(micros[i - 1])
                    / (ticks_per_quarter * 1_000_000.0);
            }
            tick.push(seg_tick);
            time.push(running_time);
            micros.push(seg_micros);
        }
        Ok((tick, time, micros, ticks_per_quarter))
    }

    fn tick_to_secs(&self, tick: u64) -> f64 {
        match &self.inner {
            TickConverterInner::Metric {
                tick: seg_tick,
                time,
                micros,
                ticks_per_quarter,
            } => {
                // Last segment whose start tick is not past `tick`.
                let i = seg_tick.partition_point(|&t| t <= tick).saturating_sub(1);
                time[i] + elapsed_secs(seg_tick[i], tick, micros[i], *ticks_per_quarter)
            }
            TickConverterInner::TimeBased { ticks_per_second } => {
                tick as f64 / ticks_per_second
            }
        }
    }
}
