//! MusicXML parsing: a transcribed score → [`NoteEvent`]s.
//!
//! Handles the subset of `score-partwise` MusicXML that OMR tools (and
//! editors) emit:
//!
//! * `<divisions>` (with mid-score changes) converts `<duration>` values
//!   into quarter notes; the note's `<type>`/`<dot>` markup is display
//!   metadata and never affects timing — `<duration>` is authoritative.
//! * Tempo comes from `<sound tempo="…">` or
//!   `<metronome><beat-unit>…</beat-unit><per-minute>…</per-minute>`
//!   directions, in quarter-notes-per-minute after the beat unit is
//!   applied; scores without any tempo mark run at the MIDI default of
//!   120 BPM.
//! * `<chord/>` notes share the previous note's start; `<backup>` and
//!   `<forward>` implement multi-voice measures; rests advance time
//!   silently; grace notes (no `<duration>`) are skipped entirely.
//! * Tied notes merge into one event, so a note held across a barline is
//!   one long note, not two.
//! * `track` is `part_index × 16 + (staff − 1)` — one id per staff, no
//!   collisions for realistic scores (≤16 staves per part).
//!
//! For the sheet-scroll view the same pass also records, per emitted
//! note, *where the printed note sits*: page-locally, that means
//! measure index, position within the measure (in quarter notes), the
//! written pitch (diatonic step/octave/alter), and the clef facts that
//! place a written pitch on staff lines. See [`ParsedScore`] and
//! [`SheetNoteMeta`].
//!
//! Times are seconds, like everywhere else in Scoreline.

use roxmltree::Node;

use scoreline_core::{MeasureSpan, NoteEvent, SheetNoteMeta};

/// What can go wrong while parsing transcribed MusicXML.
#[derive(Debug, thiserror::Error)]
pub enum MusicXmlError {
    /// The document isn't well-formed XML.
    #[error("invalid XML: {0}")]
    Parse(#[from] roxmltree::Error),
    /// The document parsed but contains no `<part>` to read notes from.
    #[error("no <part> elements in the score")]
    NoParts,
}

/// A tempo marking: from absolute quarter `quarters` on, one quarter note
/// lasts `60 / bpm` seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TempoChange {
    quarters: f64,
    bpm: f64,
}

/// Everything extracted about one note, in quarter-note time.
#[derive(Debug, Clone, PartialEq)]
struct RawNote {
    start_q: f64,
    dur_q: f64,
    pitch: u8,
    velocity: u8,
    track: u16,
    instrument: Option<String>,
    /// MusicXML staff number (1-based).
    staff: u8,
    /// Page-local measure index the note *starts* in.
    measure: u32,
    /// Diatonic step 0–6, alter, written octave — what's printed.
    step: u8,
    alter: i8,
    octave: i8,
    /// The staff's bottom line in diatonic index — clef placement from
    /// the attributes in effect when the note was read.
    bottom_line: i16,
    /// Position within the note's measure, in quarter notes.
    position_q: f32,
    /// The measure's written length in quarter notes; stamped when the
    /// measure's walk finishes.
    measure_len_q: f32,
}

/// One page's full parse: note events for the alignment side plus the
/// sheet-geometry sidecar ([`SheetNoteMeta`], 1:1 with the notes) and
/// this page's measure spans.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedScore {
    /// Sounding notes, sorted by start then pitch.
    pub notes: Vec<NoteEvent>,
    /// Sheet placement, 1:1 with [`ParsedScore::notes`] (same order).
    pub sheet: Vec<SheetNoteMeta>,
    /// The page's measures in order, with their local timing spans.
    pub measures: Vec<MeasureSpan>,
    /// The most staves any `<attributes>` declared on the page — the
    /// staves-per-system count the sheet view groups staff lines by.
    pub staves: usize,
}

/// The MIDI pitch class numbers for `<step>` letters (C = 0).
const STEP_SEMITONES: [(char, i32); 7] =
    [('C', 0), ('D', 2), ('E', 4), ('F', 5), ('G', 7), ('A', 9), ('B', 11)];

/// Diatonic index (0 = C) of a `<step>` letter.
const STEP_INDEX: [(char, u8); 7] = [('C', 0), ('D', 1), ('E', 2), ('F', 3), ('G', 4), ('A', 5), ('B', 6)];

/// Quarter-note length of a `<beat-unit>` name, plus augmentation dots.
fn beat_unit_quarters(unit: &str, dots: usize) -> Option<f64> {
    let base = match unit {
        "maxima" => 32.0,
        "long" => 16.0,
        "breve" => 8.0,
        "whole" => 4.0,
        "half" => 2.0,
        "quarter" => 1.0,
        "eighth" => 0.5,
        "16th" => 0.25,
        "32nd" => 0.125,
        "64th" => 0.0625,
        "128th" => 0.031_25,
        "256th" => 0.015_625,
        _ => return None,
    };
    // Each dot adds half of what remains: n dots → ×(2 − 2^−n).
    Some(base * (2.0 - 0.5_f64.powi(dots as i32)))
}

fn child_text<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|child| child.tag_name().name() == name)
        .and_then(|child| child.text())
}

fn child_element<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|child| child.tag_name().name() == name)
}

/// MIDI note number from `<pitch>` children, or `None` when malformed.
fn pitch_of(note: Node<'_, '_>) -> Option<u8> {
    let pitch = child_element(note, "pitch")?;
    let step = child_text(pitch, "step")?.trim().chars().next()?;
    let semitone = STEP_SEMITONES
        .iter()
        .find(|(letter, _)| letter.eq_ignore_ascii_case(&step))
        .map(|(_, number)| *number)?;
    let alter = child_text(pitch, "alter")
        .and_then(|text| text.trim().parse::<f64>().ok())
        .map(f64::round)
        .map(|alter| alter as i32)
        .unwrap_or(0);
    let octave = child_text(pitch, "octave")
        .and_then(|text| text.trim().parse::<i32>().ok())
        .unwrap_or(4);
    Some((12 * (octave + 1) + semitone + alter).clamp(0, 127) as u8)
}

/// The printed pitch: diatonic step (0–6), accidental, octave. For the
/// sheet view, unlike `pitch_of`, this must survive even a malformed
/// `<pitch>` — clipping wrong notes into wrong staff positions beats
/// dropping real positions. Defaults: C4, no accidental.
fn written_pitch_of(note: Node<'_, '_>) -> (u8, i8, i8) {
    let default = (0_u8, 0_i8, 4_i8);
    let Some(pitch) = child_element(note, "pitch") else {
        return default;
    };
    let step = child_text(pitch, "step")
        .and_then(|text| text.trim().chars().next())
        .and_then(|letter| {
            STEP_INDEX
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(&letter))
                .map(|(_, index)| *index)
        })
        .unwrap_or(0);
    let alter = child_text(pitch, "alter")
        .and_then(|text| text.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
        .clamp(-2.0, 2.0) as i8;
    let octave = child_text(pitch, "octave")
        .and_then(|text| text.trim().parse::<i8>().ok())
        .unwrap_or(4);
    (step, alter, octave)
}

/// Diatonic index (octave × 7 + step, C4 = 28) of a staff's *bottom*
/// line (line 1), given the clef governing that staff. Staff lines are
/// two diatonic steps apart, so every line position derives from one
/// anchored clef reading: G on line 2 (treble) puts G4 on that line, F
/// on line 4 (bass) puts F3 there, C on line 3 (alto) puts C4 there. A
/// `clef-octave-change` shifts the anchor whole octaves; any sign we
/// don't recognize falls back to treble.
fn bottom_line_diatonic(sign: char, line: f64, octave_change: i8) -> i16 {
    let line = if (1.0..=5.0).contains(&line) {
        line
    } else {
        2.0 // treat a missing/out-of-range line as the treble default
    };
    let (anchor_index, _anchor_line) = match sign {
        'F' | 'f' => (24, 4.0), // F3
        'C' | 'c' => (28, 3.0), // C4
        _ => (32, 2.0),         // G4 (treble and everything unknown)
    };
    anchor_index + (2.0 * (1.0 - line)).round() as i16 - 7 * i16::from(octave_change)
}

/// On-velocity: `<note dynamics="P">` is a percentage of the 90-velocity
/// forte reference; `velocity` (MusicXML 4) is already the MIDI value.
fn velocity_of(note: Node<'_, '_>) -> u8 {
    if let Some(velocity) = note
        .attribute("velocity")
        .and_then(|text| text.parse::<f64>().ok())
    {
        return velocity.round().clamp(1.0, 127.0) as u8;
    }
    if let Some(dynamics) = note
        .attribute("dynamics")
        .and_then(|text| text.parse::<f64>().ok())
    {
        return (dynamics * 0.9).round().clamp(1.0, 127.0) as u8;
    }
    100
}

/// Collects tempo markings from a `<direction>`: `<sound tempo>` first,
/// falling back to `<metronome>` with its beat unit.
fn tempo_from_direction(direction: Node<'_, '_>) -> Option<f64> {
    if let Some(sound) = child_element(direction, "sound")
        .and_then(|sound| sound.attribute("tempo"))
        .and_then(|text| text.parse::<f64>().ok())
    {
        return Some(sound).filter(|bpm| *bpm > 0.0);
    }
    let metronome = child_element(direction, "direction-type")
        .and_then(|direction_type| child_element(direction_type, "metronome"))?;
    let per_minute = child_text(metronome, "per-minute")?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|bpm| *bpm > 0.0)?;
    let unit = child_text(metronome, "beat-unit").unwrap_or("quarter");
    let dots = metronome
        .children()
        .skip_while(|child| child.tag_name().name() != "beat-unit")
        .skip(1)
        .take_while(|child| child.tag_name().name() == "beat-unit-dot")
        .count();
    let quarters = beat_unit_quarters(unit.trim(), dots)?;
    Some(per_minute * quarters)
}

/// One part's walk state.
#[derive(Debug)]
struct PartWalk {
    abs_q: f64,
    divisions: f64,
    last_start_q: f64,
    /// Open tie: the merged note so far, waiting for a `tie stop`.
    open_tie: Option<RawNote>,
    /// The page-local measure currently being walked (0-based).
    measure: u32,
    /// `abs_q` when the current measure began — positions inside the
    /// measure are measured from here.
    measure_start_q: f64,
    /// Farthest `abs_q` reached in the current measure — its written
    /// end, backup/forward and multi-voice detours included.
    measure_max_q: f64,
    /// The clef governing each staff (0-based index), as last declared.
    clefs: Vec<Option<Clef>>,
    /// The largest `<staves>` count seen so far in this part.
    staves: usize,
}

/// A `<clef>` as far as staff placement cares: sign, line, and octave
/// displacement.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Clef {
    sign: char,
    line: f64,
    octave_change: i8,
}

/// A measure's span in its page's own quarter-note clock; converted to
/// seconds once the tempo map settles.
#[derive(Debug)]
struct RawMeasure {
    measure: u32,
    start_q: f64,
    end_q: f64,
    length_q: f32,
}

/// Reads the `<clef>` declarations of an `<attributes>` element into the
/// walk's per-staff clef table.
fn read_clefs(attributes: Node<'_, '_>, walk: &mut PartWalk) {
    for clef in attributes
        .children()
        .filter(|child| child.tag_name().name() == "clef")
    {
        let number = clef
            .attribute("number")
            .and_then(|text| text.trim().parse::<usize>().ok())
            .unwrap_or(1)
            .max(1)
            - 1;
        let sign = child_text(clef, "sign")
            .and_then(|text| text.trim().chars().next())
            .unwrap_or('G');
        let default_line = match sign {
            'F' | 'f' => 4.0,
            'C' | 'c' => 3.0,
            _ => 2.0,
        };
        let line = child_text(clef, "line")
            .and_then(|text| text.trim().parse::<f64>().ok())
            .unwrap_or(default_line);
        let octave_change = child_text(clef, "clef-octave-change")
            .and_then(|text| text.trim().parse::<i8>().ok())
            .unwrap_or(0);
        if walk.clefs.len() <= number {
            walk.clefs.resize(number + 1, None);
        }
        walk.clefs[number] = Some(Clef { sign, line, octave_change });
    }
}

/// Parses MusicXML into note events plus the sheet-geometry sidecar.
///
/// Sheet placement (`measures`, `sheet`) follows the score's *first*
/// part — the single-piano-part case OMR produces for sheet-music
/// performance PDFs. Later parts still get notes and tracks; their
/// metas keep the part's own measure indexes.
pub fn parse_musicxml(xml: &str) -> Result<ParsedScore, MusicXmlError> {
    // oemer (and MusicXML generally) emits a `<!DOCTYPE …>` declaration;
    // roxmltree rejects DTDs unless explicitly allowed. Allowing it is
    // safe here: roxmltree never fetches external entities, it just
    // tolerates the declaration.
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..roxmltree::ParsingOptions::default()
    };
    let document = roxmltree::Document::parse_with_options(xml, options)?;

    // part id → (index, name), from <part-list>.
    let mut part_names: Vec<(String, Option<String>)> = Vec::new();
    for score_part in document
        .descendants()
        .filter(|node| node.tag_name().name() == "score-part")
    {
        let id = score_part.attribute("id").unwrap_or_default().to_string();
        let name = child_text(score_part, "part-name").map(str::trim).map(str::to_string);
        part_names.push((id, name));
    }

    let parts: Vec<Node<'_, '_>> = document
        .descendants()
        .filter(|node| node.tag_name().name() == "part")
        .collect();
    if parts.is_empty() {
        return Err(MusicXmlError::NoParts);
    }

    let mut tempos: Vec<TempoChange> = Vec::new();
    let mut raw: Vec<RawNote> = Vec::new();
    let mut raw_measures: Vec<RawMeasure> = Vec::new();
    let mut max_staves = 1_usize;

    for (part_index, part) in parts.iter().enumerate() {
        let part_id = part.attribute("id").unwrap_or_default();
        let instrument = part_names
            .iter()
            .find(|(id, _)| id == part_id)
            .and_then(|(_, name)| name.clone());
        let base_track = part_index as u16 * 16;
        let part_first_raw = raw.len();

        let mut walk = PartWalk {
            abs_q: 0.0,
            divisions: 4.0, // conventional default if <divisions> is missing
            last_start_q: 0.0,
            open_tie: None,
            measure: 0,
            measure_start_q: 0.0,
            measure_max_q: 0.0,
            clefs: Vec::new(),
            staves: 1,
        };

        for measure in part.children().filter(|node| node.tag_name().name() == "measure") {
            walk.measure_start_q = walk.abs_q;
            walk.measure_max_q = walk.abs_q;

            for element in measure.children() {
                match element.tag_name().name() {
                    "attributes" => {
                        if let Some(divisions) = child_text(element, "divisions")
                            .and_then(|text| text.trim().parse::<f64>().ok())
                            .filter(|divisions| *divisions > 0.0)
                        {
                            walk.divisions = divisions;
                        }
                        if let Some(staves) = child_text(element, "staves")
                            .and_then(|text| text.trim().parse::<usize>().ok())
                            .filter(|staves| *staves > 0)
                        {
                            walk.staves = walk.staves.max(staves);
                        }
                        // Clefs govern where written pitches sit on staff
                        // lines; later parts reuse the walk's table.
                        if part_index == 0 {
                            read_clefs(element, &mut walk);
                        }
                    }
                    "direction" => {
                        if let Some(bpm) = tempo_from_direction(element) {
                            tempos.push(TempoChange {
                                quarters: walk.abs_q,
                                bpm,
                            });
                        }
                    }
                    "sound" => {
                        // MusicXML 4 allows <sound> directly under measure.
                        if let Some(bpm) = element
                            .attribute("tempo")
                            .and_then(|text| text.parse::<f64>().ok())
                            .filter(|bpm| *bpm > 0.0)
                        {
                            tempos.push(TempoChange {
                                quarters: walk.abs_q,
                                bpm,
                            });
                        }
                    }
                    "backup" => {
                        if let Some(duration) = child_text(element, "duration")
                            .and_then(|text| text.trim().parse::<f64>().ok())
                        {
                            walk.abs_q -= duration / walk.divisions;
                            walk.last_start_q = walk.abs_q;
                        }
                    }
                    "forward" => {
                        if let Some(duration) = child_text(element, "duration")
                            .and_then(|text| text.trim().parse::<f64>().ok())
                        {
                            walk.abs_q += duration / walk.divisions;
                            walk.last_start_q = walk.abs_q;
                        }
                    }
                    "note" => {
                        handle_note(element, &mut walk, base_track, &instrument, &mut raw);
                    }
                    _ => {}
                }
                walk.measure_max_q = walk.measure_max_q.max(walk.abs_q);
            }

            // The measure's written length lands on every note it owns.
            // Scoped from this part's first raw so multi-part scores
            // (same measure indexes in every part) can't cross-stamp.
            let length_q = ((walk.measure_max_q - walk.measure_start_q).max(0.0) as f32).max(0.0);
            let walked_measure = walk.measure;
            for raw_note in &mut raw[part_first_raw..] {
                if raw_note.measure == walked_measure {
                    raw_note.measure_len_q = length_q;
                }
            }
            if walk
                .open_tie
                .as_ref()
                .is_some_and(|note| note.measure == walked_measure)
            {
                walk.open_tie.as_mut().expect("checked just above").measure_len_q = length_q;
            }
            if part_index == 0 {
                // Measures drive scroll geometry: the score's first part
                // defines them.
                raw_measures.push(RawMeasure {
                    measure: walked_measure,
                    start_q: walk.measure_start_q,
                    end_q: walk.measure_max_q,
                    length_q,
                });
            }
            walk.measure += 1;
        }

        // A tie left open at the part's end still becomes a note.
        if let Some(note) = walk.open_tie.take() {
            raw.push(note);
        }
        max_staves = max_staves.max(walk.staves);
    }

    tempos.sort_by(|a, b| a.quarters.partial_cmp(&b.quarters).unwrap_or(std::cmp::Ordering::Equal));
    tempos.dedup_by(|a, b| {
        (a.quarters - b.quarters).abs() < 1e-9 && (a.bpm - b.bpm).abs() < 1e-9
    });

    let mut pairs: Vec<(NoteEvent, SheetNoteMeta)> = raw
        .into_iter()
        .filter(|note| note.dur_q > 0.0)
        .map(|note| {
            (
                NoteEvent {
                    pitch: note.pitch,
                    start_time: seconds_at(&tempos, note.start_q),
                    end_time: seconds_at(&tempos, note.start_q + note.dur_q),
                    velocity: note.velocity,
                    track: note.track,
                    instrument: note.instrument,
                },
                SheetNoteMeta {
                    // One page per XML; the transcriber fills the number in.
                    page: 0,
                    measure: note.measure,
                    staff: note.staff,
                    step: note.step,
                    alter: note.alter,
                    octave: note.octave,
                    bottom_line_diatonic: note.bottom_line,
                    position_q: note.position_q,
                    measure_len_q: note.measure_len_q,
                },
            )
        })
        .collect();
    // Same key as the merge's global sort: (start, pitch), stable through
    // the track order this leaves intact for exact ties.
    pairs.sort_by(|(a, _), (b, _)| {
        a.start_time
            .partial_cmp(&b.start_time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.pitch.cmp(&b.pitch))
            .then(a.track.cmp(&b.track))
    });

    let measures = raw_measures
        .into_iter()
        .map(|measure| {
            let start_time = seconds_at(&tempos, measure.start_q);
            let end_time = seconds_at(&tempos, measure.end_q);
            MeasureSpan {
                measure: measure.measure,
                start_time,
                duration: (end_time - start_time).max(0.0),
                length_q: measure.length_q,
            }
        })
        .collect();

    Ok(ParsedScore {
        notes: pairs.iter().map(|(note, _)| note.clone()).collect(),
        sheet: pairs.into_iter().map(|(_, meta)| meta).collect(),
        measures,
        staves: max_staves,
    })
}

/// Parses MusicXML into note events, in ascending start-time order.
///
/// The notes-only convenience over [`parse_musicxml`] — the sheet
/// sidecar is what the merged pipeline ([`parsed_score`](fn@parse_musicxml))
/// exists for.
pub fn notes_from_musicxml(xml: &str) -> Result<Vec<NoteEvent>, MusicXmlError> {
    Ok(parse_musicxml(xml)?.notes)
}

/// Applies one `<note>` element to the walk state. Rests and grace notes
/// advance (or don't) without emitting; chords share the previous start;
/// ties merge.
fn handle_note(
    note: Node<'_, '_>,
    walk: &mut PartWalk,
    base_track: u16,
    instrument: &Option<String>,
    out: &mut Vec<RawNote>,
) {
    if child_element(note, "grace").is_some() {
        return; // no <duration>; not alignable
    }
    let is_rest = child_element(note, "rest").is_some();
    let is_chord = child_element(note, "chord").is_some();
    let dur_q = child_text(note, "duration")
        .and_then(|text| text.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
        / walk.divisions;
    let staff = child_text(note, "staff")
        .and_then(|text| text.trim().parse::<u16>().ok())
        .unwrap_or(1)
        .max(1);
    let track = base_track + staff - 1;

    let start_q = if is_chord {
        walk.last_start_q
    } else {
        walk.abs_q
    };

    if !is_rest && dur_q > 0.0 {
        let tied_stop = note
            .children()
            .any(|tie| tie.tag_name().name() == "tie" && tie.attribute("type") == Some("stop"));
        let tied_start = note
            .children()
            .any(|tie| tie.tag_name().name() == "tie" && tie.attribute("type") == Some("start"));

        if tied_stop {
            // Extend the open tie if it matches (same pitch & track);
            // otherwise treat this as an ordinary note.
            let pitch = pitch_of(note);
            let extends = walk
                .open_tie
                .as_ref()
                .is_some_and(|open| Some(open.pitch) == pitch && open.track == track);
            if extends {
                walk.open_tie.as_mut().expect("checked just above").dur_q += dur_q;
                walk.abs_q += dur_q;
                walk.last_start_q = walk.abs_q;
                if tied_start {
                    return; // the merge continues
                }
                out.push(walk.open_tie.take().expect("checked just above"));
                return;
            }
        }

        // The printed placement rides along with the sounding note. A
        // tie's later segments are placement-equivalent — the merged
        // event keeps the first segment's meta.
        let (step, alter, octave) = written_pitch_of(note);
        let staff = staff.clamp(0, u8::MAX as u16) as u8;
        let bottom_line = walk
            .clefs
            .get((staff as usize) - 1)
            .copied()
            .flatten()
            .map_or(32, |clef| {
                bottom_line_diatonic(clef.sign, clef.line, clef.octave_change)
            });
        let raw = RawNote {
            start_q,
            dur_q,
            pitch: pitch_of(note).unwrap_or(0),
            velocity: velocity_of(note),
            track,
            instrument: instrument.clone(),
            staff,
            measure: walk.measure,
            step,
            alter,
            octave,
            bottom_line,
            position_q: ((start_q - walk.measure_start_q).max(0.0) as f32).max(0.0),
            measure_len_q: 0.0, // stamped when the measure's walk ends
        };
        if tied_start {
            walk.open_tie = Some(raw);
        } else {
            out.push(raw);
        }
    }

    if !is_chord {
        // The chord anchor is the start this note just used — a following
        // <chord/> note must begin exactly here.
        walk.last_start_q = walk.abs_q;
        walk.abs_q += dur_q;
    }
}

/// Converts absolute quarter position → seconds under the piecewise
/// constant tempo map (defaulting to 120 BPM before the first marking).
fn seconds_at(tempos: &[TempoChange], quarters: f64) -> f64 {
    let mut seconds = 0.0;
    let mut position = 0.0;
    let mut bpm = 120.0;
    for change in tempos {
        if change.quarters >= quarters {
            break;
        }
        seconds += (change.quarters - position) * 60.0 / bpm;
        position = change.quarters;
        bpm = change.bpm;
    }
    seconds += (quarters - position) * 60.0 / bpm;
    seconds
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal well-formed wrapper for measure content.
    fn score(measures: &[(&str, &str)]) -> String {
        let body: String = measures
            .iter()
            .map(|(number, content)| format!("<measure number=\"{number}\">{content}</measure>"))
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <score-partwise version=\"4.0\">\
             <part-list>\
             <score-part id=\"P1\"><part-name>Piano</part-name></score-part>\
             </part-list>\
             <part id=\"P1\">{body}</part>\
             </score-partwise>"
        )
    }

    fn note_xml(
        step: &str,
        octave: i32,
        duration: u32,
        extra: &str,
    ) -> String {
        format!(
            "<note>{extra}<pitch><step>{step}</step><octave>{octave}</octave></pitch>\
             <duration>{duration}</duration><type>quarter</type></note>"
        )
    }

    fn notes(xml: &str) -> Vec<NoteEvent> {
        notes_from_musicxml(xml).expect("parses")
    }

    fn starts(notes: &[NoteEvent]) -> Vec<f64> {
        notes.iter().map(|note| note.start_time).collect()
    }

    #[test]
    fn single_voice_at_default_and_marked_tempo() {
        // No tempo mark → MIDI default 120 → quarter = 0.5 s.
        let xml = score(&[(
            "1",
            "<attributes><divisions>4</divisions></attributes>\
             <note><rest measure=\"yes\"/><duration>16</duration><type>whole</type></note>",
        )]);
        assert!(notes(&xml).is_empty(), "rests emit nothing");

        let c4 = note_xml("C", 4, 4, "");
        let xml = score(&[
            (
                "1",
                "<attributes><divisions>4</divisions></attributes>\
                 <direction><direction-type><metronome>\
                 <beat-unit>quarter</beat-unit><per-minute>120</per-minute>\
                 </metronome></direction-type><sound tempo=\"120\"/></direction>",
            ),
            ("2", &format!("{c4}{c4}{c4}{c4}")),
        ]);
        let parsed = notes(&xml);
        assert_eq!(parsed.len(), 4);
        assert_eq!(starts(&parsed), vec![0.0, 0.5, 1.0, 1.5]);
        assert!(
            parsed
                .iter()
                .all(|note| note.end_time - note.start_time == 0.5),
            "quarter at 120 bpm lasts 0.5 s"
        );
        assert_eq!(parsed[0].pitch, 60);
        assert_eq!(parsed[0].velocity, 100);
        assert_eq!(parsed[0].track, 0);
        assert_eq!(parsed[0].instrument.as_deref(), Some("Piano"));
    }

    #[test]
    fn metronome_beat_unit_scales_per_minute() {
        // per-minute counts half notes: 60 half-notes/min = 120 bpm.
        let xml = score(&[(
            "1",
            "<attributes><divisions>2</divisions></attributes>\
             <direction><direction-type><metronome>\
             <beat-unit>half</beat-unit><per-minute>60</per-minute>\
             </metronome></direction-type></direction>\
             <note><pitch><step>E</step><octave>5</octave></pitch>\
             <duration>2</duration><type>quarter</type></note>",
        )]);
        let parsed = notes(&xml);
        assert_eq!(starts(&parsed), vec![0.0]);
        assert_eq!(parsed[0].pitch, 76);
        assert_eq!(parsed[0].end_time, 0.5);
    }

    #[test]
    fn tempo_change_takes_effect_at_its_position() {
        let c4 = note_xml("C", 4, 4, "");
        let xml = score(&[
            (
                "1",
                "<attributes><divisions>4</divisions></attributes>\
                 <sound tempo=\"120\"/>",
            ),
            ("2", &format!("{c4}{c4}")),
            (
                "3",
                "<attributes><divisions>4</divisions></attributes>\
                 <direction><sound tempo=\"60\"/></direction>",
            ),
            ("4", &format!("{c4}{c4}")),
        ]);
        // Measures 1–2 at 120 bpm (positions 0, .5, 1); measure 3's change
        // lands at q=2 → 1.0 s; measure 4's quarters at 60 bpm → 2.0 s.
        assert_eq!(starts(&notes(&xml)), vec![0.0, 0.5, 1.0, 2.0]);
    }

    #[test]
    fn chord_notes_share_the_previous_start() {
        let xml = score(&[(
            "1",
            "<attributes><divisions>4</divisions></attributes>\
             <note><pitch><step>C</step><octave>4</octave></pitch>\
             <duration>4</duration><type>quarter</type></note>\
             <note><chord/><pitch><step>E</step><octave>4</octave></pitch>\
             <duration>4</duration><type>quarter</type></note>\
             <note><chord/><pitch><step>G</step><octave>4</octave></pitch>\
             <duration>4</duration><type>quarter</type></note>",
        )]);
        let parsed = notes(&xml);
        assert_eq!(parsed.len(), 3);
        assert_eq!(starts(&parsed), vec![0.0, 0.0, 0.0]);
        assert_eq!(
            parsed.iter().map(|note| note.pitch).collect::<Vec<_>>(),
            vec![60, 64, 67]
        );
    }

    #[test]
    fn voices_align_through_backup() {
        let xml = score(&[(
            "1",
            "<attributes><divisions>4</divisions></attributes>\
             <note><voice>1</voice><pitch><step>C</step><octave>5</octave></pitch>\
             <duration>16</duration><type>whole</type></note>\
             <backup><duration>16</duration></backup>\
             <note><voice>2</voice><pitch><step>C</step><octave>3</octave></pitch>\
             <duration>8</duration><type>half</type></note>\
             <note><voice>2</voice><pitch><step>G</step><octave>3</octave></pitch>\
             <duration>8</duration><type>half</type></note>",
        )]);
        let parsed = notes(&xml);
        assert_eq!(starts(&parsed), vec![0.0, 0.0, 1.0]);
        // Sorted by (start, pitch): the two measure-start notes are the
        // low voice's C3 and the high voice's C5.
        assert_eq!(
            parsed.iter().map(|note| note.pitch).collect::<Vec<_>>(),
            vec![48, 72, 55]
        );
    }

    #[test]
    fn rests_shift_following_notes() {
        let xml = score(&[(
            "1",
            "<attributes><divisions>4</divisions></attributes>\
             <note><rest/><duration>12</duration><type>half</type></note>\
             <note><pitch><step>D</step><octave>4</octave></pitch>\
             <duration>4</duration><type>quarter</type></note>",
        )]);
        assert_eq!(starts(&notes(&xml)), vec![1.5]);
    }

    #[test]
    fn accidentals_shift_the_pitch_class() {
        let sharp = note_xml("C", 4, 4, "<accidental>sharp</accidental>")
            .replace("<octave>4</octave>", "<alter>1</alter><octave>4</octave>");
        let flat = note_xml("B", 3, 4, "")
            .replace("<octave>3</octave>", "<alter>-1</alter><octave>3</octave>");
        let double_sharp = note_xml("F", 4, 4, "")
            .replace("<octave>4</octave>", "<alter>2</alter><octave>4</octave>");
        let xml = score(&[(
            "1",
            &format!(
                "<attributes><divisions>4</divisions></attributes>{sharp}{flat}{double_sharp}"
            ),
        )]);
        let parsed = notes(&xml);
        assert_eq!(
            parsed.iter().map(|note| note.pitch).collect::<Vec<_>>(),
            vec![61, 58, 67]
        );
    }

    #[test]
    fn ties_merge_into_one_long_note() {
        let tie_open = note_xml("C", 4, 8, "<tie type=\"start\"/>");
        let tie_middle = note_xml("C", 4, 8, "<tie type=\"stop\"/><tie type=\"start\"/>");
        let tie_close = note_xml("C", 4, 8, "<tie type=\"stop\"/>");
        let xml = score(&[
            (
                "1",
                "<attributes><divisions>4</divisions></attributes><sound tempo=\"120\"/>",
            ),
            ("2", tie_open.as_str()),
            ("3", tie_middle.as_str()),
            ("4", &format!("{tie_close}{}", note_xml("D", 4, 8, ""))),
        ]);
        let parsed = notes(&xml);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].start_time, 0.0);
        assert_eq!(parsed[0].end_time, 3.0, "three tied halves = dotted whole");
        // The note after the tie must sit at the tie's true end, not the
        // first segment's.
        assert_eq!(parsed[1].start_time, 3.0);
    }

    #[test]
    fn grace_notes_are_skipped_without_shifting_time() {
        let grace = "<note><grace/><pitch><step>B</step><octave>3</octave></pitch>\
                     <type>eighth</type></note>";
        let xml = score(&[(
            "1",
            &format!(
                "<attributes><divisions>4</divisions></attributes>{grace}{}",
                note_xml("C", 4, 4, "")
            ),
        )]);
        let parsed = notes(&xml);
        assert_eq!(parsed.len(), 1);
        assert_eq!(starts(&parsed), vec![0.0]);
    }

    #[test]
    fn durations_carry_dots_without_dot_markup() {
        // Dotted quarter: <duration> says 6 divisions; no <dot> parsing
        // needed — duration is authoritative.
        let dotted = note_xml("C", 4, 6, "");
        let eighth = note_xml("D", 4, 2, "");
        let xml = score(&[(
            "1",
            &format!(
                "<attributes><divisions>4</divisions></attributes>{dotted}{eighth}"
            ),
        )]);
        let parsed = notes(&xml);
        assert_eq!(starts(&parsed), vec![0.0, 0.75]);
        assert_eq!(parsed[0].end_time, 0.75);
        assert_eq!(parsed[1].end_time, 1.0);
    }

    #[test]
    fn staves_map_to_tracks_within_a_part() {
        let upper = note_xml("C", 5, 4, "<staff>1</staff>");
        let lower = note_xml("C", 3, 4, "<staff>2</staff>");
        let xml = score(&[(
            "1",
            &format!(
                "<attributes><divisions>4</divisions><staves>2</staves></attributes>\
                 {upper}{lower}"
            ),
        )]);
        let parsed = notes(&xml);
        assert_eq!(
            parsed.iter().map(|note| note.track).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn parts_get_disjoint_track_ranges_and_names() {
        let body = "<attributes><divisions>4</divisions></attributes>";
        let left_hand = note_xml("C", 4, 4, "<staff>2</staff>");
        let right_hand = note_xml("E", 4, 4, "");
        let xml = format!(
            "<?xml version=\"1.0\"?>\
             <score-partwise>\
             <part-list>\
             <score-part id=\"P1\"><part-name>Piano</part-name></score-part>\
             <score-part id=\"P2\"><part-name>Guitar</part-name></score-part>\
             </part-list>\
             <part id=\"P1\"><measure number=\"1\">{body}{left_hand}</measure></part>\
             <part id=\"P2\"><measure number=\"1\">{body}{right_hand}</measure></part>\
             </score-partwise>",
        );
        let parsed = notes(&xml);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].track, 1, "part 0, staff 2");
        assert_eq!(parsed[1].track, 16, "part 1, staff 1");
        assert_eq!(parsed[0].instrument.as_deref(), Some("Piano"));
        assert_eq!(parsed[1].instrument.as_deref(), Some("Guitar"));
    }

    #[test]
    fn divisions_can_change_mid_score() {
        let xml = score(&[
            (
                "1",
                "<attributes><divisions>4</divisions></attributes><sound tempo=\"120\"/>",
            ),
            ("2", &note_xml("C", 4, 4, "")),
            (
                "3",
                "<attributes><divisions>8</divisions></attributes>",
            ),
            ("4", &note_xml("D", 4, 8, "")),
        ]);
        // Both notes are quarters → same 0.5 s length despite the change.
        let parsed = notes(&xml);
        assert_eq!(starts(&parsed), vec![0.0, 0.5]);
        assert!(parsed.iter().all(|note| note.duration() == 0.5));
    }

    #[test]
    fn malformed_documents_are_errors() {
        assert!(matches!(
            notes_from_musicxml("<score-partwise><unclosed>"),
            Err(MusicXmlError::Parse(_))
        ));
        assert!(matches!(
            notes_from_musicxml("<html><body>not a score</body></html>"),
            Err(MusicXmlError::NoParts)
        ));
    }

    #[test]
    fn doctype_declaration_is_tolerated() {
        // oemer (and MusicXML generally) leads with a Recordare DTD
        // declaration; the parser must not reject the document for it.
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <!DOCTYPE score-partwise PUBLIC \
             \"-//Recordare//DTD MusicXML 4.0 Partwise//EN\" \
             \"http://www.musicxml.org/dtds/partwise.dtd\">\
             <score-partwise version=\"4.0\"><part-list>\
             <score-part id=\"P1\"><part-name>Piano</part-name></score-part>\
             </part-list><part id=\"P1\"><measure number=\"1\">\
             <attributes><divisions>4</divisions></attributes>\
             {}</measure></part></score-partwise>",
            note_xml("G", 4, 4, "")
        );
        let parsed = notes(&xml);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].pitch, 67);
    }

    #[test]
    fn pitches_clamp_to_the_midi_range() {
        let low = note_xml("C", -2, 4, "");
        let high = note_xml("G", 12, 4, "");
        let xml = score(&[(
            "1",
            &format!(
                "<attributes><divisions>4</divisions></attributes>{low}{high}"
            ),
        )]);
        let parsed = notes(&xml);
        assert_eq!(parsed[0].pitch, 0);
        assert_eq!(parsed[1].pitch, 127);
    }

    fn parsed(xml: &str) -> ParsedScore {
        parse_musicxml(xml).expect("parses")
    }

    #[test]
    fn sheet_meta_rides_along_one_to_one() {
        let upper = note_xml("C", 5, 4, "<staff>1</staff>");
        let lower = note_xml("E", 3, 8, "<staff>2</staff>");
        let xml = score(&[
            (
                "1",
                &format!(
                    "<attributes><divisions>4</divisions><staves>2</staves><sound tempo=\"60\"/>\
                     <clef number=\"1\"><sign>G</sign><line>2</line></clef>\
                     <clef number=\"2\"><sign>F</sign><line>4</line></clef></attributes>{upper}"
                ),
            ),
            ("2", &format!("{lower}{upper}")),
        ]);
        let score = parsed(&xml);
        assert_eq!(score.notes.len(), 3);
        assert_eq!(score.sheet.len(), 3, "one meta per note");
        // The C5 on staff 1: diatonic C5 = 5*7+0 = 35, treble bottom line
        // = 30 (E4). The first staff-1 note opens measure 0, which holds
        // exactly its own quarter.
        let high = score
            .sheet
            .iter()
            .find(|meta| meta.staff == 1)
            .expect("staff-1 note");
        assert_eq!(high.step, 0);
        assert_eq!(high.octave, 5);
        assert_eq!(high.bottom_line_diatonic, 30);
        assert_eq!(high.measure, 0);
        assert_eq!(high.position_q, 0.0);
        assert_eq!(high.measure_len_q, 1.0, "one quarter in this measure");
        // The staff-2 E3 is measure 1's first note (no backup here): it
        // opens the measure, which totals 3.0 quarters.
        let low = score
            .sheet
            .iter()
            .find(|meta| meta.staff == 2)
            .expect("staff-2 note");
        assert_eq!(low.measure, 1);
        assert_eq!(low.position_q, 0.0);
        assert_eq!(low.measure_len_q, 3.0);
    }

    #[test]
    fn clef_change_replaces_the_bottom_line() {
        // Staff 1 switches from treble to bass clef mid-score.
        let xml = score(&[
            (
                "1",
                &format!(
                    "<attributes><divisions>4</divisions><staves>1</staves>\
                     <clef><sign>G</sign></clef></attributes>{}",
                    note_xml("C", 4, 4, "")
                ),
            ),
            (
                "2",
                &format!(
                    "<attributes><clef><sign>F</sign><line>4</line></clef></attributes>{}",
                    note_xml("C", 4, 4, "")
                ),
            ),
        ]);
        let score = parsed(&xml);
        assert_eq!(score.sheet[0].bottom_line_diatonic, 30, "treble: E4");
        assert_eq!(score.sheet[1].bottom_line_diatonic, 18, "bass: G2");
    }

    #[test]
    fn measures_span_the_written_length() {
        // Pickup measure: one quarter out of a nominal 4/4.
        let xml = score(&[
            (
                "1",
                &format!(
                    "<attributes><divisions>4</divisions></attributes>{}",
                    note_xml("C", 4, 4, "")
                ),
            ),
            ("2", &format!("{}{}", note_xml("C", 4, 4, ""), note_xml("C", 4, 8, ""))),
        ]);
        let spans = parsed(&xml).measures;
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].measure, 0);
        assert_eq!(spans[0].length_q, 1.0, "pickup = its actual content");
        assert_eq!(spans[1].length_q, 3.0);
        // 60 bpm (sound=60 above? no → default 120): start times 0 and 0.5s.
        assert_eq!(spans[0].start_time, 0.0);
        assert_eq!(spans[1].start_time, 0.5);
        assert_eq!(spans[1].duration, 1.5);
    }

    #[test]
    fn chord_notes_share_the_printed_slot() {
        let xml = score(&[(
            "1",
            "<attributes><divisions>4</divisions></attributes>\
             <note><pitch><step>G</step><octave>4</octave></pitch>\
             <duration>4</duration><type>quarter</type></note>\
             <note><chord/><pitch><step>B</step><octave>4</octave></pitch>\
             <duration>4</duration><type>quarter</type></note>",
        )]);
        let score = parsed(&xml);
        assert_eq!(score.sheet.len(), 2);
        assert_eq!(score.sheet[0].position_q, 0.0);
        assert_eq!(score.sheet[1].position_q, 0.0, "chord tone, same slot");
        assert_eq!(score.sheet[1].step, 6);
        assert_eq!(score.sheet[1].octave, 4);
    }

    #[test]
    fn written_pitch_survives_a_malformed_pitch() {
        let broken = note_xml("X", 4, 4, "")
            .replace("<step>X</step>", "<step></step>");
        let xml = score(&[(
            "1",
            &format!("<attributes><divisions>4</divisions></attributes>{broken}"),
        )]);
        let score = parsed(&xml);
        assert_eq!(score.sheet.len(), 1);
        // Defaults (C4) instead of a dropped row: the note keeps its
        // measure/time identity even when the pitch text is unreadable.
        assert_eq!(score.sheet[0].step, 0);
        assert_eq!(score.sheet[0].octave, 4);
        assert_eq!(score.notes[0].pitch, 0);
    }
}
