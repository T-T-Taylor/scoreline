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
//! * OMR timing repair: transcribers misjudge note values and barlines —
//!   whole-measure chords come out with `whole` durations, barlines go
//!   missing entirely (several bars walk as one over-long measure), and
//!   the melody after an inflated chord overshoots the barline. When the
//!   score has no ties and a majority bar length emerges, the walk is
//!   repaired against it: merged measures split, overshooting clusters
//!   pull back inside the bar, and overhanging durations clamp to it.
//!   Faithful measures — the majority — are never touched.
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

use crate::meter::PrintedMeter;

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
    /// Printed horizontal position from MusicXML `default-x`, in
    /// tenths. OMR emits it for every notehead; `None` on hand-written
    /// fixtures and engines that omit layout data. Used only to detect
    /// printed columns whose walked onsets collapsed together.
    printed_x: Option<f32>,
    /// A `tie stop` whose matching start was never in the transcript.
    orphan_tie_stop: bool,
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
const STEP_SEMITONES: [(char, i32); 7] = [
    ('C', 0),
    ('D', 2),
    ('E', 4),
    ('F', 5),
    ('G', 7),
    ('A', 9),
    ('B', 11),
];

/// Diatonic index (0 = C) of a `<step>` letter.
const STEP_INDEX: [(char, u8); 7] = [
    ('C', 0),
    ('D', 1),
    ('E', 2),
    ('F', 3),
    ('G', 4),
    ('A', 5),
    ('B', 6),
];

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

/// Quarter-note length of a MusicXML `<time>` signature: `beats ×
/// (4 / beat-type)`. Additive signatures (`3+2`) sum their components.
fn time_signature_quarters(time: Node<'_, '_>) -> Option<f64> {
    let beats_text = child_text(time, "beats")?.trim();
    let beat_type = child_text(time, "beat-type")?.trim().parse::<f64>().ok()?;
    let mut beats = 0.0_f64;
    for component in beats_text.split('+') {
        let value = component.trim().parse::<f64>().ok()?;
        if value <= 0.0 {
            return None;
        }
        beats += value;
    }
    if beats <= 0.0 || beat_type <= 0.0 {
        return None;
    }
    Some(beats * 4.0 / beat_type)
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
    /// Open ties: each merged note so far, waiting for its `tie stop`.
    /// A tied chord opens one per pitch/track — a single slot let a
    /// chord's later tie-start overwrite its earlier mates, dropping
    /// them from the transcription.
    open_ties: Vec<RawNote>,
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
    /// Nominal bar length in quarter notes from the last `<time>`
    /// declaration, carried across measures until the meter changes.
    time_q: Option<f64>,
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
#[derive(Debug, Clone)]
struct RawMeasure {
    measure: u32,
    start_q: f64,
    end_q: f64,
    length_q: f32,
    /// Nominal bar length in quarter notes from MusicXML `<time>`, when
    /// the page declared one for this measure. `None` falls back to the
    /// page's majority walked length.
    time_q: Option<f64>,
    /// True when the PDF's printed time signature corrected a misread
    /// MusicXML `<time>` for this measure. The printed columns are then
    /// the stronger timing witness, even for a collided final column.
    meter_corrected: bool,
}

/// The repeat structure one written measure carries, read from its
/// `<barline>` children: forward/backward repeat signs, the backward
/// sign's total pass count, and the ending numbers (1./2. volta) the
/// measure belongs to.
#[derive(Default, Clone, PartialEq, Debug)]
pub(crate) struct MeasureRepeat {
    forward: bool,
    backward: bool,
    /// Total passes the section plays when this measure ends one
    /// (`<repeat times="N">`, default 2 = play twice).
    times: u32,
    /// Ending numbers covering this measure — empty when the measure
    /// sits outside any volta bracket and plays on every pass.
    endings: Vec<u32>,
}

/// Expands the written measure sequence into played order: backward
/// repeats jump to the section's forward sign (or the piece start),
/// replaying until the pass count is met; ending measures play only
/// on the passes their numbers cover. Forward signs reset the pass
/// and the section start; leaving an ending region resets the pass
/// too, so a following repeat-less section's endings still work.
pub(crate) fn build_played_sequence(repeats: &[MeasureRepeat]) -> Vec<usize> {
    let count = repeats.len();
    let mut played: Vec<usize> = Vec::with_capacity(count);
    let mut repeat_start = 0usize;
    let mut pass: u32 = 1;
    let mut leaving_ending = false;
    // A forward sign opened a section that hasn't closed yet. Reaching
    // that sign again on a replay must NOT reset the pass — the pass
    // belongs to the section, and resetting it on every loop is how a
    // forward sign inside the repeated section repeats forever.
    let mut section_open = false;
    let mut i = 0usize;
    let mut guard = 0usize;
    while i < count {
        guard += 1;
        if guard > 10_000 {
            // Pathological structure (malformed nesting): keep the
            // written order rather than looping forever.
            for index in i..count {
                played.push(index);
            }
            break;
        }
        let repeat = &repeats[i];
        if !repeat.endings.is_empty() && !repeat.endings.contains(&pass) {
            // This volta doesn't play on the current pass.
            i += 1;
            continue;
        }
        if repeat.endings.is_empty() && leaving_ending {
            // Out of the ending region: the next section's endings
            // count passes from one again.
            pass = 1;
        }
        if repeat.forward && !section_open {
            repeat_start = i;
            pass = 1;
            section_open = true;
        }
        leaving_ending = !repeat.endings.is_empty();
        played.push(i);
        if repeat.backward {
            let times = repeat.times.max(2);
            if pass < times {
                pass += 1;
                i = repeat_start;
                // The jump leaves the ending region behind — the plain
                // measures at the section start must not read the old
                // "just left an ending" state and reset the pass (that
                // looped the section forever).
                leaving_ending = false;
                continue;
            }
            // Section closed: a following backward with no forward
            // sign of its own repeats from just past here.
            pass = 1;
            leaving_ending = false;
            section_open = false;
            repeat_start = i + 1;
        }
        i += 1;
    }
    played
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
        walk.clefs[number] = Some(Clef {
            sign,
            line,
            octave_change,
        });
    }
}

/// Parses MusicXML into note events plus the sheet-geometry sidecar.
///
/// Sheet placement (`measures`, `sheet`) follows the score's *first*
/// part — the single-piano-part case OMR produces for sheet-music
/// performance PDFs. Later parts still get notes and tracks; their
/// metas keep the part's own measure indexes.
fn parse_raw_page(xml: &str) -> Result<RawPage, MusicXmlError> {
    parse_raw_page_with_printed_meters(xml, &[], None)
}

/// Parses one page, optionally overriding misread `<time>` declarations
/// with the printed meters read from the PDF (`printed_meters_by_system`,
/// top-to-bottom systems, each list left-to-right). A system is only
/// paired when it has exactly as many MusicXML `<time>` declarations as
/// printed meter changes, so a courtesy meter at a system break can never
/// shift the pairing.
fn parse_raw_page_with_printed_meters(
    xml: &str,
    printed_meters_by_system: &[Vec<PrintedMeter>],
    page_width: Option<f32>,
) -> Result<RawPage, MusicXmlError> {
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
        let name = child_text(score_part, "part-name")
            .map(str::trim)
            .map(str::to_string);
        part_names.push((id, name));
    }

    let parts: Vec<Node<'_, '_>> = document
        .descendants()
        .filter(|node| node.tag_name().name() == "part")
        .collect();
    if parts.is_empty() {
        return Err(MusicXmlError::NoParts);
    }

    // Pair each system's printed meters with the written measures.
    // Prefer the printed glyph's own page x: measure widths + page
    // margins locate the measure the meter starts. That also recovers
    // a meter change OMR missed entirely (it may read a printed time
    // signature as a note, leaving no <time> to zip against).
    let measure_nodes: Vec<Node> = parts[0]
        .children()
        .filter(|node| node.tag_name().name() == "measure")
        .collect();
    let mut meter_overrides: Vec<Option<(f64, bool)>> = vec![None; measure_nodes.len()];
    // Printed meter boxes in measure-local tenths: a note whose
    // MusicXML printed_x sits inside one is a misread meter glyph,
    // not music.
    let mut meter_zones: Vec<(usize, f64, f64)> = Vec::new();
    if !printed_meters_by_system.is_empty() && !measure_nodes.is_empty() {
        let mut system_ranges: Vec<(usize, usize)> = Vec::new();
        let mut range_start = 0_usize;
        for (index, measure) in measure_nodes.iter().enumerate() {
            let new_system = measure.children().any(|child| {
                child.tag_name().name() == "print"
                    && child.attribute("new-system") == Some("yes")
            });
            if new_system && index > 0 {
                system_ranges.push((range_start, index));
                range_start = index;
            }
        }
        system_ranges.push((range_start, measure_nodes.len()));
        let declared_time: Vec<Option<f64>> = measure_nodes
            .iter()
            .map(|measure| {
                measure
                    .children()
                    .filter(|child| child.tag_name().name() == "attributes")
                    .flat_map(|attributes| attributes.children())
                    .filter(|child| child.tag_name().name() == "time")
                    .find_map(time_signature_quarters)
            })
            .collect();
        let measure_widths: Vec<Option<f64>> = measure_nodes
            .iter()
            .map(|measure| {
                measure
                    .attribute("width")
                    .and_then(|width| width.trim().parse::<f64>().ok())
                    .filter(|width| *width > 0.0)
            })
            .collect();
        let margin_on = |measure: Node<'_, '_>, name: &str| -> Option<f64> {
            let print = measure
                .children()
                .find(|child| child.tag_name().name() == "print")?;
            let layout = print
                .children()
                .find(|child| child.tag_name().name() == "system-layout")?;
            let margins = layout
                .children()
                .find(|child| child.tag_name().name() == "system-margins")?;
            child_text(margins, name).and_then(|text| text.trim().parse::<f64>().ok())
        };
        // Systems may use different page margins (the first system
        // often carries an indented left margin). Read the margins
        // from the <print> on each system's opening measure.
        let system_margins: Vec<(f64, f64)> = system_ranges
            .iter()
            .map(|&(start, _)| {
                let measure = measure_nodes[start];
                (
                    margin_on(measure, "left-margin").unwrap_or(72.0).max(0.0),
                    margin_on(measure, "right-margin").unwrap_or(72.0).max(0.0),
                )
            })
            .collect();
        for (system, &(start, end)) in system_ranges.iter().enumerate() {
            let Some(printed) = printed_meters_by_system.get(system) else {
                continue;
            };
            if printed.is_empty() {
                continue;
            }
            let (left_margin, right_margin) = system_margins[system];
            let widths: Option<Vec<f64>> = measure_widths[start..end]
                .iter()
                .copied()
                .collect();
            let positioned = page_width
                .filter(|width| *width > 0.0)
                .zip(widths)
                .filter(|_| {
                    printed
                        .iter()
                        .all(|meter| meter.x0.is_finite() && meter.x1.is_finite())
                });
            if let Some((page_width, widths)) = positioned {
                let total_width: f64 = widths.iter().sum();
                let total_tenths = left_margin + total_width + right_margin;
                let px_per_tenth = if total_tenths > 0.0 {
                    f64::from(page_width) / total_tenths
                } else {
                    0.0
                };
                if px_per_tenth > 0.0 && total_width > 0.0 {
                    for meter in printed {
                        let x0_tenths = f64::from(meter.x0) / px_per_tenth - left_margin;
                        let x1_tenths = f64::from(meter.x1) / px_per_tenth - left_margin;
                        // A courtesy meter printed at the trailing edge
                        // of a system restates the next system's meter;
                        // it is not a change inside this system.
                        if x1_tenths >= total_width - 6.0 {
                            continue;
                        }
                        // Use the glyph's right edge with a hair of
                        // tolerance: a change printed right-aligned
                        // against the barline before its measure lands
                        // in that measure, while a normal leading meter
                        // already sits well inside it.
                        let relative = x1_tenths + 1.5;
                        if relative < 0.0 || relative >= total_width {
                            continue;
                        }
                        let mut cursor = 0.0;
                        let mut found = None;
                        for (offset, width) in widths.iter().enumerate() {
                            if relative >= cursor && relative < cursor + width {
                                found = Some((start + offset, cursor));
                                break;
                            }
                            cursor += *width;
                        }
                        let Some((measure_index, measure_start)) = found else {
                            continue;
                        };
                        if let Some(slot) = meter_overrides.get_mut(measure_index) {
                            let declared_q = declared_time.get(measure_index).copied().flatten();
                            let corrected = declared_q.is_none_or(|declared_q| {
                                (declared_q - meter.bar_q).abs() > 1e-6
                            });
                            *slot = Some((meter.bar_q, corrected));
                        }
                        let x0 = x0_tenths - measure_start;
                        let x1 = x1_tenths - measure_start;
                        meter_zones.push((measure_index, x0, x1));
                    }
                    continue;
                }
            }
            // No usable layout: fall back to the old order zip only
            // when the printed and declared change counts agree.
            let xml_measures: Vec<(usize, f64)> = (start..end)
                .filter_map(|index| {
                    declared_time
                        .get(index)
                        .copied()
                        .flatten()
                        .map(|bar_q| (index, bar_q))
                })
                .collect();
            if printed.len() == xml_measures.len() {
                for (&(measure_index, declared_q), meter) in
                    xml_measures.iter().zip(printed)
                {
                    if let Some(slot) = meter_overrides.get_mut(measure_index) {
                        *slot = Some((
                            meter.bar_q,
                            (meter.bar_q - declared_q).abs() > 1e-6,
                        ));
                    }
                }
            }
        }
    }

    let mut tempos: Vec<TempoChange> = Vec::new();
    let mut raw: Vec<RawNote> = Vec::new();
    let mut raw_measures: Vec<RawMeasure> = Vec::new();
    // Repeat structure, read from the score's first part (the same
    // part whose measures drive the sheet geometry): one entry per
    // written measure, in order.
    let mut repeats: Vec<MeasureRepeat> = Vec::new();
    let mut open_endings: Vec<u32> = Vec::new();
    let mut walked_measures: Vec<WalkedMeasure> = Vec::new();
    let mut has_ties = false;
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
            open_ties: Vec::new(),
            measure: 0,
            measure_start_q: 0.0,
            measure_max_q: 0.0,
            clefs: Vec::new(),
            staves: 1,
            time_q: None,
        };

        for (measure_index, measure) in part
            .children()
            .filter(|node| node.tag_name().name() == "measure")
            .enumerate()
        {
            let meter_override = if part_index == 0 {
                meter_overrides.get(measure_index).copied().flatten()
            } else {
                None
            };
            if let Some((bar_q, _)) = meter_override {
                walk.time_q = Some(bar_q);
            }
            // A measure's repeat marks: the ending region it inherits
            // (a volta bracket spans measures) plus what its own
            // barlines declare.
            let mut measure_repeat = MeasureRepeat::default();
            if part_index == 0 {
                measure_repeat.endings.extend(open_endings.iter().copied());
            }
            walk.measure_start_q = walk.abs_q;
            walk.measure_max_q = walk.abs_q;
            let measure_first_raw = raw.len();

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
                        if meter_override.is_none() {
                            for time in element
                                .children()
                                .filter(|child| child.tag_name().name() == "time")
                            {
                                if let Some(quarters) = time_signature_quarters(time) {
                                    walk.time_q = Some(quarters);
                                }
                            }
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
                        if element.children().any(|tie| tie.tag_name().name() == "tie") {
                            has_ties = true;
                        }
                        handle_note(element, &mut walk, base_track, &instrument, &mut raw);
                    }
                    "barline" if part_index == 0 => {
                        for child in element.children() {
                            match child.tag_name().name() {
                                "repeat" => match child.attribute("direction") {
                                    Some("forward") => measure_repeat.forward = true,
                                    Some("backward") => {
                                        measure_repeat.backward = true;
                                        if let Some(times) = child
                                            .attribute("times")
                                            .and_then(|text| text.trim().parse::<u32>().ok())
                                            .filter(|times| *times >= 2)
                                        {
                                            measure_repeat.times = times;
                                        }
                                    }
                                    _ => {}
                                },
                                "ending" => {
                                    let numbers: Vec<u32> = child
                                        .attribute("number")
                                        .map(|text| {
                                            text.split(',')
                                                .filter_map(|part| part.trim().parse::<u32>().ok())
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    if numbers.is_empty() {
                                        continue;
                                    }
                                    for &number in &numbers {
                                        if !measure_repeat.endings.contains(&number) {
                                            measure_repeat.endings.push(number);
                                        }
                                    }
                                    match child.attribute("type") {
                                        // Only a real stop closes the bracket.
                                        // `discontinue` marks a system/page
                                        // break inside it: the next measure
                                        // still belongs to the same ending.
                                        Some("stop") => {
                                            open_endings.clear();
                                        }
                                        Some("discontinue") => {}
                                        _ => open_endings = numbers,
                                    }
                                }
                                _ => {}
                            }
                        }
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
            for open in walk.open_ties.iter_mut() {
                if open.measure == walked_measure {
                    open.measure_len_q = length_q;
                }
            }
            if part_index == 0 {
                repeats.push(measure_repeat);
                // Measures drive scroll geometry: the score's first part
                // defines them.
                raw_measures.push(RawMeasure {
                    measure: walked_measure,
                    start_q: walk.measure_start_q,
                    end_q: walk.measure_max_q,
                    length_q,
                    time_q: walk.time_q,
                    meter_corrected: meter_override.is_some_and(|(_, corrected)| corrected),
                });
            }
            walked_measures.push(WalkedMeasure {
                part: part_index,
                measure: walked_measure,
                first_raw: measure_first_raw,
                last_raw: raw.len(),
                start_q: walk.measure_start_q,
                walked_q: walk.measure_max_q - walk.measure_start_q,
            });
            // Backups are measure-local in MusicXML: a voice rewinding
            // to the barline must not drag the *next* measure's start
            // back with it. Oemer's per-staff interleave routinely ends
            // a measure with the cursor short of the measure's own
            // extent (st2's final backup under-runs st1's walk), so
            // handed to the next bar verbatim the cursor re-enters time
            // the previous measure already occupies — every following
            // measure shifts early and the bar grid overlaps itself
            // (six inverted spans on one page of the medley fixture).
            // The next bar starts where this bar's music ended.
            walk.abs_q = walk.measure_max_q.max(walk.measure_start_q);
            walk.last_start_q = walk.abs_q;
            walk.measure += 1;
        }

        // Ties left open at the part's end still become notes.
        raw.append(&mut walk.open_ties);
        max_staves = max_staves.max(walk.staves);
    }

    // Printed-column repair runs even on tied scores: it only moves a
    // whole printed column (and everything after it) inside a measure
    // the OMR walk left short, never splitting tied notes themselves.
    let mut raw_measures = raw_measures;
    let mut walked_measures = walked_measures;
    let majority_bar = majority_bar_q(&walked_measures);
    if let Some(bar_q) = majority_bar {
        repair_column_order(&mut raw, &mut raw_measures, &mut walked_measures, bar_q);
    }
    pad_underfull_meter_measures(&mut raw, &mut raw_measures, &mut walked_measures);
    // OMR timing repair runs before the tempo map, so note and measure
    // seconds derive from the repaired quarter positions.
    let raw_measures = if has_ties {
        raw_measures
    } else {
        repair_timing(&mut raw, &raw_measures, &walked_measures)
    };
    repair_collapsed_printed_columns(&mut raw, &raw_measures, majority_bar);
    // Drop OMR notes that are actually printed time-signature glyphs
    // (a meter change read as a half/whole note). The padded measure
    // clock stays; the sheet layer recovers the real printed heads.
    // Runs after the walked-index repairs so their raw spans stay valid.
    drop_notes_on_printed_meters(&mut raw, &meter_zones);

    Ok(RawPage {
        raw,
        raw_measures,
        repeats,
        tempos,
        staves: max_staves,
    })
}

/// Removes OMR notes whose printed x lies inside a printed time
/// signature glyph. Audiveris sometimes turns a printed meter change
/// into a half/whole note (and leaves the old meter in effect), which
/// both adds a phantom note and poses as a real onset; the printed
/// meter override already fixed the bar's clock, so the phantom goes.
fn drop_notes_on_printed_meters(raw: &mut Vec<RawNote>, zones: &[(usize, f64, f64)]) {
    if zones.is_empty() {
        return;
    }
    const ZONE_MARGIN_TENTHS: f64 = 1.0;
    raw.retain(|note| {
        let Some(x) = note.printed_x else {
            return true;
        };
        let x = f64::from(x);
        let measure = note.measure as usize;
        !zones.iter().any(|&(zone_measure, x0, x1)| {
            zone_measure == measure
                && x >= x0 - ZONE_MARGIN_TENTHS
                && x <= x1 + ZONE_MARGIN_TENTHS
        })
    });
}

/// One page's written (unexpanded) material, converted to page-local
/// seconds. Repeat expansion is deferred so the multi-page pipeline can
/// carry repeat sections across page turns; the public single-page
/// [`parse_musicxml`] expands each page's repeats on its own.
#[derive(Debug, Clone)]
pub(crate) struct WrittenPage {
    pub(crate) notes: Vec<NoteEvent>,
    pub(crate) sheet: Vec<SheetNoteMeta>,
    pub(crate) measures: Vec<MeasureSpan>,
    pub(crate) repeats: Vec<MeasureRepeat>,
    pub(crate) staves: usize,
}

struct RawPage {
    raw: Vec<RawNote>,
    raw_measures: Vec<RawMeasure>,
    repeats: Vec<MeasureRepeat>,
    tempos: Vec<TempoChange>,
    staves: usize,
}

fn written_page_from_raw(raw_page: RawPage) -> WrittenPage {
    let RawPage {
        raw,
        raw_measures,
        repeats,
        mut tempos,
        staves,
    } = raw_page;
    tempos.sort_by(|a, b| {
        a.quarters
            .partial_cmp(&b.quarters)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    tempos.dedup_by(|a, b| (a.quarters - b.quarters).abs() < 1e-9 && (a.bpm - b.bpm).abs() < 1e-9);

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
                    orphan_tie_stop: note.orphan_tie_stop,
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

    WrittenPage {
        notes: pairs.iter().map(|(note, _)| note.clone()).collect(),
        sheet: pairs.into_iter().map(|(_, meta)| meta).collect(),
        measures,
        repeats,
        staves,
    }
}

fn expand_written_page_with(written: &WrittenPage, played: &[usize]) -> ParsedScore {
    // Like the old quarter-clock pass, only replay when the repeat
    // structure actually adds measures. A page whose timing repair
    // split bars has more written measures than repeat entries; its
    // written notes/measures are already the full played timeline.
    if played.len() <= written.measures.len() {
        return ParsedScore {
            notes: written.notes.clone(),
            sheet: written.sheet.clone(),
            measures: written.measures.clone(),
            staves: written.staves,
        };
    }

    let mut notes_by_measure: std::collections::HashMap<u32, Vec<usize>> =
        std::collections::HashMap::new();
    for (index, meta) in written.sheet.iter().enumerate() {
        notes_by_measure
            .entry(meta.measure)
            .or_default()
            .push(index);
    }
    let mut pairs: Vec<(NoteEvent, SheetNoteMeta)> = Vec::new();
    let mut measures: Vec<MeasureSpan> = Vec::with_capacity(played.len());
    let mut cursor = 0.0_f64;
    for &written_index in played {
        let Some(measure) = written.measures.get(written_index) else {
            continue;
        };
        let shift = cursor - measure.start_time;
        if let Some(indexes) = notes_by_measure.get(&measure.measure) {
            for &index in indexes {
                let mut note = written.notes[index].clone();
                note.start_time += shift;
                note.end_time += shift;
                pairs.push((note, written.sheet[index]));
            }
        }
        measures.push(MeasureSpan {
            measure: measure.measure,
            start_time: cursor,
            duration: measure.duration,
            length_q: measure.length_q,
        });
        cursor += measure.duration;
    }
    pairs.sort_by(|(a, _), (b, _)| {
        a.start_time
            .partial_cmp(&b.start_time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.pitch.cmp(&b.pitch))
            .then(a.track.cmp(&b.track))
    });
    ParsedScore {
        notes: pairs.iter().map(|(note, _)| note.clone()).collect(),
        sheet: pairs.into_iter().map(|(_, meta)| meta).collect(),
        measures,
        staves: written.staves,
    }
}

/// One page's written parse before repeat expansion (pipeline internal).
pub(crate) fn parse_musicxml_written(xml: &str) -> Result<WrittenPage, MusicXmlError> {
    Ok(written_page_from_raw(parse_raw_page(xml)?))
}

/// Like [`parse_musicxml_written`], with PDF-printed meter overrides.
pub(crate) fn parse_musicxml_written_with_printed_meters(
    xml: &str,
    printed_meters_by_system: &[Vec<PrintedMeter>],
    page_width: Option<f32>,
) -> Result<WrittenPage, MusicXmlError> {
    Ok(written_page_from_raw(parse_raw_page_with_printed_meters(
        xml,
        printed_meters_by_system,
        page_width,
    )?))
}

/// Expands one written page's own repeats (the single-page contract).
pub(crate) fn expand_written_page(written: &WrittenPage) -> ParsedScore {
    let played = build_played_sequence(&written.repeats);
    if std::env::var("SCORELINE_REPEAT_DEBUG").is_ok() && played.len() != written.repeats.len() {
        eprintln!(
            "repeat debug: written {} -> played {:?}",
            written.repeats.len(),
            &played[..played.len().min(60)]
        );
    }
    expand_written_page_with(written, &played)
}

/// Parses MusicXML into note events, in ascending start-time order,
/// expanding this page's repeat structure into the played timeline.
///
/// Sheet placement (`measures`, `sheet`) follows the score's *first*
/// part — the single-piano-part case OMR produces for sheet-music
/// performance PDFs. Later parts still get notes and tracks; their
/// metas keep the part's own measure indexes.
pub fn parse_musicxml(xml: &str) -> Result<ParsedScore, MusicXmlError> {
    let written = parse_musicxml_written(xml)?;
    Ok(expand_written_page(&written))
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
            // otherwise treat this as an ordinary note. A chord can
            // keep several ties open at once (one per pitch), so the
            // lookup scans every open tie instead of a single slot.
            let pitch = pitch_of(note);
            let open_index = walk
                .open_ties
                .iter()
                .rposition(|open| Some(open.pitch) == pitch && open.track == track);
            if let Some(open_index) = open_index {
                let open = &mut walk.open_ties[open_index];
                open.dur_q += dur_q;
                // A tied-stop note advances the cursor only when it is
                // the head of its chord; a following `<chord/>` mate
                // shares this note's START, not its end. Advancing
                // `last_start_q` past the duration used to shift the
                // chord mate a whole half note into the next measure
                // (the "soul." measure's D3 landed on the following
                // downbeat and stole that beat's light).
                if !is_chord {
                    walk.last_start_q = start_q;
                    walk.abs_q += dur_q;
                }
                if tied_start {
                    return; // the merge continues
                }
                let finished = walk.open_ties.remove(open_index);
                out.push(finished);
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
            printed_x: note
                .attribute("default-x")
                .and_then(|text| text.trim().parse::<f32>().ok()),
            orphan_tie_stop: tied_stop && !tied_start,
        };
        if tied_start {
            walk.open_ties.push(raw);
        } else {
            out.push(raw);
        }
    }

    if !is_chord {
        // The chord anchor is the start this note just used — a following
        // <chord/> note must begin exactly here.
        walk.last_start_q = start_q;
        walk.abs_q += dur_q;
    }
}

/// A walked XML measure's extent and the slice of `raw` it produced —
/// the bookkeeping [`repair_timing`] needs to revisit measures after
/// the walk.
struct WalkedMeasure {
    part: usize,
    measure: u32,
    first_raw: usize,
    last_raw: usize,
    start_q: f64,
    walked_q: f64,
}

/// Matching tolerance for bar lengths and barline positions, in quarter
/// notes. OMR durations live on a 16th-note grid, so quarter-step slop
/// is noise, not rhythm.
const BAR_EPS_Q: f64 = 0.25;

/// Repairs OMR timing damage in the walked notes. Transcribers misjudge
/// note values and barlines: whole-measure chords come out with
/// `whole` durations (a 4-quarter chord in a 3-quarter bar), barlines
/// go missing entirely (three bars walk as one 9-quarter measure), and
/// the melody that follows an inflated chord overshoots the barline.
/// Against each measure's declared MusicXML `<time>` when present and
/// otherwise the bar length the page's first part walks most often, this
/// pass:
///
/// 1. splits measures whose walk spans k whole bars with onsets on
///    every interior barline (missed barlines),
/// 2. pulls a trailing cluster that starts at or past the barline back
///    so it ends on it (overshot melody),
/// 3. clamps durations overhanging their bar to the next onset on the
///    same staff, or the barline (inflated chords),
///
/// A measure whose onsets still sit past the bar grid after those
/// moves — a merged bar the split guards reject, or pickup notes
/// duplicated past the barline — keeps its walked extent instead of
/// being compressed onto the next measure's time. Then renumbers
/// measures, rebuilds the measure spans, and restamps every note's
/// placement. Measures the evidence doesn't condemn — the
/// majority on a healthy page — are left exactly as walked. Skipped
/// entirely for scores with ties: merged notes span measures, so
/// slicing by measure would corrupt them.
fn repair_timing(
    raw: &mut [RawNote],
    raw_measures: &[RawMeasure],
    walked: &[WalkedMeasure],
) -> Vec<RawMeasure> {
    let majority = majority_bar_q(walked);
    if majority.is_none() && raw_measures.iter().all(|measure| measure.time_q.is_none()) {
        return raw_measures.to_vec();
    }

    /// What to do with one walked measure, decided from the first
    /// part's evidence and applied to every part.
    struct Plan {
        /// Nominal bar length this measure is repaired against, in
        /// quarter notes (the measure's declared `<time>` when present,
        /// otherwise the page's majority walked length).
        bar_q: f64,
        /// Bar count after splitting (1 = structure untouched).
        bars: usize,
        /// Overshoot translation: (cluster start, delta ≤ 0).
        translate: Option<(f64, f64)>,
        /// Clamp durations that overhang their bar.
        clamp: bool,
        /// Whether the walk compresses to `bars * bar_q` — true only
        /// when the notes actually fit that grid. Onsets sitting past
        /// it (a second bar the split guards reject, pickups duplicated
        /// past the barline) keep the walked extent: compressing would
        /// stack them on top of the next measure's notes.
        compress: bool,
    }
    let mut plans: Vec<Plan> = Vec::with_capacity(raw_measures.len());
    for entry in raw_measures {
        let span = walked
            .iter()
            .find(|span| span.part == 0 && span.measure == entry.measure);
        let Some(bar_q) = entry.time_q.or(majority) else {
            plans.push(Plan {
                bar_q: entry.length_q as f64,
                bars: 1,
                translate: None,
                clamp: false,
                compress: false,
            });
            continue;
        };
        let Some(span) = span else {
            plans.push(Plan {
                bar_q,
                bars: 1,
                translate: None,
                clamp: false,
                compress: false,
            });
            continue;
        };
        let onsets = measure_onsets(raw, span);
        let overfull = span.walked_q > bar_q + BAR_EPS_Q;
        let (bars, translate) = if overfull {
            let bars = split_bar_count(&onsets, span.walked_q, bar_q);
            let translate = if bars == 1 {
                overshoot_shift(&onsets, span.walked_q, bar_q)
            } else {
                None
            };
            (bars, translate)
        } else {
            (1, None)
        };
        let clamp = overfull;
        // The last sounding onset after any translation decides: past
        // the grid it can't be compressed without overlapping what
        // follows.
        let last_onset = onsets.last().copied().unwrap_or(0.0);
        let last_after = match translate {
            Some((cluster, delta)) if last_onset >= cluster - 1e-6 => last_onset + delta,
            _ => last_onset,
        };
        let compress = overfull && last_after <= bars as f64 * bar_q + BAR_EPS_Q;
        plans.push(Plan {
            bar_q,
            bars,
            translate,
            clamp,
            compress,
        });
    }
    if std::env::var_os("SCORELINE_REPAIR_DEBUG").is_some() {
        for (entry, plan) in raw_measures.iter().zip(&plans) {
            let walked = walked
                .iter()
                .find(|span| span.part == 0 && span.measure == entry.measure);
            eprintln!(
                "[repair] raw m{} start_q {:8.3} end_q {:8.3} walked {:6.3} bar {:4.2} -> bars {} translate {:?} clamp {} compress {}",
                entry.measure,
                entry.start_q,
                entry.end_q,
                walked.map(|s| s.walked_q).unwrap_or(-1.0),
                plan.bar_q,
                plan.bars,
                plan.translate,
                plan.clamp,
                plan.compress,
            );
        }
    }

    // Apply the moves to every part's slice of the measure.
    for (plan, entry) in plans.iter().zip(raw_measures) {
        for span in walked.iter().filter(|span| span.measure == entry.measure) {
            if let Some((cluster_start, delta)) = plan.translate {
                for note in &mut raw[span.first_raw..span.last_raw] {
                    if note.start_q - span.start_q >= cluster_start - 1e-6 {
                        note.start_q += delta;
                    }
                }
            }
            if plan.clamp {
                let end_q = if plan.compress {
                    plan.bars as f64 * plan.bar_q
                } else {
                    span.walked_q
                };
                clamp_overhangs(raw, span, plan.bar_q, plan.bars, end_q);
            }
        }
    }

    // Renumber measures (splits insert bars), rebuild the spans, and
    // restamp every note's placement onto its new measure. Every
    // repaired measure shrinks the walk, so each measure's notes and
    // span shift by the total compression of the measures before it —
    // otherwise the repair would open a gap after the first fixed bar.
    let mut renumber: Vec<(u32, usize)> = Vec::with_capacity(plans.len());
    let mut shifts: Vec<f64> = Vec::with_capacity(plans.len());
    let mut new_measures = Vec::new();
    let mut next_measure = 0_u32;
    let mut shift = 0.0_f64; // quarters of walk removed before this measure
    for (plan, entry) in plans.iter().zip(raw_measures) {
        renumber.push((next_measure, plan.bars));
        shifts.push(shift);
        let walked_q = walked
            .iter()
            .find(|span| span.part == 0 && span.measure == entry.measure)
            .map(|span| span.walked_q)
            .unwrap_or(entry.length_q as f64);
        let new_len = if plan.compress {
            plan.bars as f64 * plan.bar_q
        } else {
            walked_q
        };
        for bar in 0..plan.bars {
            let bar_start = entry.start_q - shift + bar as f64 * plan.bar_q;
            let bar_end = if plan.compress {
                bar_start + plan.bar_q
            } else {
                entry.end_q - shift
            };
            new_measures.push(RawMeasure {
                measure: next_measure,
                start_q: bar_start,
                end_q: bar_end.max(bar_start),
                length_q: ((bar_end - bar_start).max(0.0)) as f32,
                time_q: entry.time_q,
                meter_corrected: entry.meter_corrected,
            });
            if std::env::var_os("SCORELINE_REPAIR_DEBUG").is_some() {
                eprintln!(
                    "[grid] new m{} bar {}/{} start_q {:8.3} end_q {:8.3} (shift {:6.3})",
                    next_measure,
                    bar,
                    plan.bars,
                    bar_start,
                    bar_end.max(bar_start),
                    shift
                );
            }
            next_measure += 1;
        }
        shift += walked_q - new_len;
    }
    for note in raw.iter_mut() {
        let old = note.measure as usize;
        let Some(&(base, bars)) = renumber.get(old) else {
            continue;
        };
        let old_start = note.start_q;
        note.start_q -= shifts[old];
        let group = if bars > 1 {
            let span_start = raw_measures[old].start_q;
            let bar_q = plans[old].bar_q;
            (((old_start - span_start) / bar_q).floor().max(0.0) as usize).min(bars - 1)
        } else {
            0
        };
        note.measure = base + group as u32;
    }
    for note in raw.iter_mut() {
        if let Some(entry) = new_measures.get(note.measure as usize) {
            note.position_q = ((note.start_q - entry.start_q).max(0.0) as f32).max(0.0);
            note.measure_len_q = entry.length_q;
        }
    }
    new_measures
}

/// Printed-column spacing tolerance in MusicXML tenths: chord mates
/// (a second's side-by-side heads sit ~12 tenths apart) cluster, while
/// the next beat's column is far wider (~50+ tenths).
const PRINTED_COLUMN_GAP_TENTHS: f32 = 20.0;

/// Repairs OMR multi-voice timing where two printed columns on one
/// staff were given the same walked onset inside a measure the walk
/// left short of the bar.
///
/// Audiveris routed the last "rit." measure's F3 eighth (voice 6) to
/// the same beat as voice 5's quarter chord even though it prints in
/// a later column, and the fermata chord after it started half a beat
/// early; the whole measure walked 3.5 quarters instead of 4. The
/// recording plays all four events in order, so the collapsed onset
/// left the chord lit too long and the F3/fermata attacks misaligned.
///
/// Conservative trigger: same-staff printed columns in x order with a
/// start time that fails to advance, at least one later printed column
/// on that staff starting strictly later (this rejects legitimately
/// off-set simultaneous voices that print side by side at the end of
/// a measure), every sounding note in the measure carrying
/// `default-x`, and shifting the collided column plus everything it
/// precedes on the printed staff by the bar's deficit fitting inside
/// the bar. The shift moves the affected notes and every later
/// measure's clock, restores the measure's written length to the bar,
/// and restamps the placement sidecar.
fn repair_column_order(
    raw: &mut [RawNote],
    raw_measures: &mut Vec<RawMeasure>,
    walked: &mut [WalkedMeasure],
    majority_bar_q: f64,
) {
    let measure_ids: Vec<u32> = raw_measures.iter().map(|m| m.measure).collect();
    for (index, &measure_id) in measure_ids.iter().enumerate() {
        let bar_q = raw_measures[index].time_q.unwrap_or(majority_bar_q);
        let Some(span_index) = walked
            .iter()
            .position(|span| span.part == 0 && span.measure == measure_id)
        else {
            continue;
        };
        let (first_raw, last_raw, walked_q) = {
            let span = &walked[span_index];
            (span.first_raw, span.last_raw, span.walked_q)
        };
        let deficit = bar_q - walked_q;
        if deficit <= 1e-6 || deficit > bar_q * 0.5 {
            continue;
        }
        let notes = &raw[first_raw..last_raw];
        if notes.is_empty() || notes.iter().any(|note| note.printed_x.is_none()) {
            continue;
        }
        // A note tied in from an earlier measure would straddle this
        // interval; leave its clock alone rather than risk the tie.
        if raw.iter().any(|note| {
            note.measure < measure_id
                && note.start_q + note.dur_q > raw_measures[index].start_q + walked_q + 1e-6
        }) {
            continue;
        }
        let mut by_staff: std::collections::BTreeMap<u8, Vec<(f32, f64)>> =
            std::collections::BTreeMap::new();
        for note in notes {
            by_staff
                .entry(note.staff)
                .or_default()
                .push((note.printed_x.expect("checked above"), note.start_q));
        }
        let mut threshold: Option<(f32, f64)> = None;
        for entries in by_staff.values_mut() {
            entries.sort_by(|a, b| {
                a.0.partial_cmp(&b.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            });
            // Anchored printed columns: each new column is the first
            // notehead further than the gap tolerance from the column's
            // leftmost x.
            let mut columns: Vec<(f32, f64)> = Vec::new();
            for &(x, start_q) in entries.iter() {
                if let Some((min_x, min_start)) = columns.last_mut() {
                    if x - *min_x <= PRINTED_COLUMN_GAP_TENTHS {
                        *min_start = min_start.min(start_q);
                        continue;
                    }
                }
                columns.push((x, start_q));
            }
            for ci in 1..columns.len() {
                let (min_x, start_q) = columns[ci];
                let prev_start = columns[ci - 1].1;
                if start_q > prev_start + 1e-6 {
                    continue;
                }
                let has_later = columns[ci + 1..]
                    .iter()
                    .any(|&(_, later_start)| later_start > start_q + 1e-6);
                // Normally a collided final column is a legitimate
                // side-by-side engraving offset. When the PDF's printed
                // meter corrected a misread `<time>`, though, the bar
                // length itself is proven and a final column left on
                // the wrong beat is the same collapsed-onset defect.
                if !has_later && !raw_measures[index].meter_corrected {
                    continue;
                }
                if threshold.is_none_or(|(best_x, _)| min_x < best_x) {
                    threshold = Some((min_x, start_q));
                }
            }
        }
        let Some((threshold_x, threshold_start)) = threshold else {
            continue;
        };
        let measure_start = raw_measures[index].start_q;
        let measure_end = measure_start + bar_q;
        let mut new_max_end = 0.0_f64;
        for note in &raw[first_raw..last_raw] {
            let moves = note.printed_x.is_some_and(|x| x >= threshold_x - 1e-6)
                && note.start_q >= threshold_start - 1e-6;
            let start = if moves {
                note.start_q + deficit
            } else {
                note.start_q
            };
            new_max_end = new_max_end.max(start + note.dur_q);
        }
        if new_max_end > measure_end + 1e-6 {
            continue;
        }
        for note in raw.iter_mut() {
            if note.measure == measure_id {
                let moves = note.printed_x.is_some_and(|x| x >= threshold_x - 1e-6)
                    && note.start_q >= threshold_start - 1e-6;
                if moves {
                    note.start_q += deficit;
                }
                note.position_q = ((note.start_q - measure_start).max(0.0) as f32).max(0.0);
                note.measure_len_q = bar_q as f32;
            } else if note.measure > measure_id {
                note.start_q += deficit;
            }
        }
        for (j, measure) in raw_measures.iter_mut().enumerate() {
            if j == index {
                measure.end_q = measure_end;
                measure.length_q = bar_q as f32;
            } else if j > index {
                measure.start_q += deficit;
                measure.end_q += deficit;
            }
        }
        for span in walked.iter_mut() {
            if span.part == 0 && span.measure == measure_id {
                span.walked_q = bar_q;
            } else if span.measure > measure_id {
                span.start_q += deficit;
            }
        }
    }
}

/// Repairs an OMR voice-merge defect inside a full-length measure:
/// two printed columns on one staff are walked at the same onset even
/// though the earlier column has room to sound before the later one.
///
/// Audiveris sometimes folds a short inner-voice note into the
/// preceding voice as if it began on the next beat. In the Sweeter the
/// Bells bar the eighth F4 printed between beat 2's F5 and beat 3's
/// F5+C6 was walked at beat 3 alongside the chord; the recording
/// strikes it half a beat earlier, on its own. The note's printed
/// column (x 106) precedes the chord's (x 137), and a later column
/// (beat 4) proves the clock advances past the chord. Moving the
/// earlier column back by its own duration puts the eighth on the
/// "and" of beat 2 without touching the bar's length or any later
/// clock.
///
/// The symmetric case is an inner voice whose rest was dropped before
/// its final printed column: the later column was walked at the earlier
/// column's onset and left a gap before the barline. In a full-length
/// bar, when the last two printed columns collide, the later column's
/// duration fits ending exactly on the barline, and moving it there is
/// strictly later than its walked onset, the column moves to that final
/// slot (restoring the missing rest before it). Underfull bars keep
/// side-by-side engraving offsets simultaneous.
///
/// Conservative trigger: every sounding note in the measure carries
/// `default-x`, columns are clustered at the existing chord tolerance,
/// the collided columns are consecutive printed columns with the same
/// onset, the later column is followed by a strictly later onset (or,
/// for the final column, the bar is full-length and the column fits on
/// the barline), and the moved column's duration fits after the
/// previous column's onset.
fn repair_collapsed_printed_columns(
    raw: &mut [RawNote],
    raw_measures: &[RawMeasure],
    majority_bar: Option<f64>,
) {
    const EPS: f64 = 1e-6;
    let measure_ids: Vec<u32> = raw_measures.iter().map(|m| m.measure).collect();
    for (index, &measure_id) in measure_ids.iter().enumerate() {
        let measure = &raw_measures[index];
        if measure.end_q <= measure.start_q + EPS {
            continue;
        }
        // Do not move notes that straddle a barline through a tie.
        if raw.iter().any(|note| {
            note.measure == measure_id
                && (note.start_q < measure.start_q - EPS
                    || note.start_q + note.dur_q > measure.end_q + EPS)
        }) {
            continue;
        }
        let indices: Vec<usize> = raw
            .iter()
            .enumerate()
            .filter(|(_, note)| note.measure == measure_id)
            .map(|(i, _)| i)
            .collect();
        if indices.is_empty()
            || indices
                .iter()
                .any(|&i| raw[i].printed_x.is_none() || raw[i].dur_q <= 0.0)
        {
            continue;
        }
        // Group per staff into printed columns (chord mates share x).
        let mut by_staff: std::collections::BTreeMap<u8, Vec<usize>> =
            std::collections::BTreeMap::new();
        for &i in &indices {
            by_staff.entry(raw[i].staff).or_default().push(i);
        }
        for staff_indices in by_staff.values_mut() {
            staff_indices.sort_by(|&a, &b| {
                raw[a]
                    .printed_x
                    .partial_cmp(&raw[b].printed_x)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        raw[a]
                            .start_q
                            .partial_cmp(&raw[b].start_q)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });
            // Columns: (min_x, min_start, max_dur, note indices).
            let mut columns: Vec<(f32, f64, f64, Vec<usize>)> = Vec::new();
            for &i in staff_indices.iter() {
                let x = raw[i].printed_x.expect("checked above");
                if let Some((min_x, min_start, max_dur, notes)) = columns.last_mut() {
                    if x - *min_x <= PRINTED_COLUMN_GAP_TENTHS {
                        *min_start = min_start.min(raw[i].start_q);
                        *max_dur = max_dur.max(raw[i].dur_q);
                        notes.push(i);
                        continue;
                    }
                }
                columns.push((x, raw[i].start_q, raw[i].dur_q, vec![i]));
            }
            for ci in 1..columns.len().saturating_sub(1) {
                let (_, start, dur, ref notes) = columns[ci];
                let (_, next_start, _, _) = columns[ci + 1];
                let (_, prev_start, _, _) = columns[ci - 1];
                if (start - next_start).abs() > EPS || start <= prev_start + EPS {
                    continue;
                }
                let has_later = columns[ci + 2..]
                    .iter()
                    .any(|&(_, later_start, _, _)| later_start > next_start + EPS);
                if !has_later {
                    continue;
                }
                let candidate = next_start - dur;
                if candidate <= prev_start + EPS || candidate <= measure.start_q + EPS {
                    continue;
                }
                if candidate >= start - EPS {
                    continue;
                }
                for &i in notes {
                    raw[i].start_q = candidate;
                    raw[i].position_q = ((candidate - measure.start_q) as f32).max(0.0);
                    raw[i].measure_len_q = ((measure.end_q - measure.start_q) as f32).max(0.0);
                    if std::env::var_os("SCORELINE_REPAIR_DEBUG").is_some() {
                        eprintln!(
                            "[column] m{} pitch {} moved from {:.3}q to {:.3}q (printed x {:.1})",
                            measure_id,
                            raw[i].pitch,
                            start,
                            candidate,
                            raw[i].printed_x.unwrap_or(0.0)
                        );
                    }
                }
                break;
            }
            // Final two printed columns share an onset in a full-length
            // bar: OMR dropped an inner-voice rest before the closing
            // column, leaving a trailing gap the size of its duration.
            // Put the column on the barline when shifting it there is
            // later and fits inside the bar.
            if columns.len() >= 2 {
                let (_, prev_start, _, _) = columns[columns.len() - 2];
                let (last_x, last_start, last_dur, ref last_notes) = columns[columns.len() - 1];
                let bar_q = measure.time_q.or(majority_bar).unwrap_or(0.0);
                let full_bar = bar_q > EPS
                    && measure.end_q - measure.start_q >= bar_q - EPS;
                if full_bar
                    && (last_start - prev_start).abs() <= EPS
                    && last_dur > EPS
                {
                    let candidate = measure.end_q - last_dur;
                    if candidate > last_start + EPS && candidate < measure.end_q - EPS {
                        for &i in last_notes {
                            raw[i].start_q = candidate;
                            raw[i].position_q = ((candidate - measure.start_q) as f32).max(0.0);
                            raw[i].measure_len_q =
                                ((measure.end_q - measure.start_q) as f32).max(0.0);
                            if std::env::var_os("SCORELINE_REPAIR_DEBUG").is_some() {
                                eprintln!(
                                    "[tail-column] m{} pitch {} moved from {:.3}q to {:.3}q (printed x {:.1})",
                                    measure_id,
                                    raw[i].pitch,
                                    last_start,
                                    candidate,
                                    last_x
                                );
                            }
                        }
                    }
                }
            }
        }
        // A grand-staff measure can collapse its closing printed column
        // across staves: OMR walked the bass note at the printed final
        // beat onto the top staff's earlier chord, so neither staff's
        // own columns collide but the two staves' final columns share
        // one onset. In a full-length bar the column printed furthest
        // right is the closing one; when its duration fits ending on
        // the barline and moving it there is strictly later, move it.
        // (The Winter Carols 4/4 bars: treble G4 at beat 3, bass D4 at
        // beat 4, both walked at beat 3 by the OMR voice walk.)
        let bar_q = measure.time_q.or(majority_bar).unwrap_or(0.0);
        let full_bar = bar_q > EPS && measure.end_q - measure.start_q >= bar_q - EPS;
        if full_bar {
            // Global printed columns across both staves, anchored on
            // each column's leftmost x like the per-staff pass.
            let mut by_x: Vec<usize> = indices.clone();
            by_x.sort_by(|&a, &b| {
                raw[a]
                    .printed_x
                    .partial_cmp(&raw[b].printed_x)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        raw[a]
                            .start_q
                            .partial_cmp(&raw[b].start_q)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });
            let mut columns: Vec<(f32, f64, f64, Vec<usize>)> = Vec::new();
            for &i in &by_x {
                let x = raw[i].printed_x.expect("checked above");
                if let Some((min_x, min_start, max_dur, notes)) = columns.last_mut() {
                    if x - *min_x <= PRINTED_COLUMN_GAP_TENTHS {
                        *min_start = min_start.min(raw[i].start_q);
                        *max_dur = max_dur.max(raw[i].dur_q);
                        notes.push(i);
                        continue;
                    }
                }
                columns.push((x, raw[i].start_q, raw[i].dur_q, vec![i]));
            }
            if columns.len() >= 2 {
                let (_, prev_start, _, _) = columns[columns.len() - 2];
                let (last_x, last_start, last_dur, ref last_notes) =
                    columns[columns.len() - 1];
                if (last_start - prev_start).abs() <= EPS && last_dur > EPS {
                    let candidate = measure.end_q - last_dur;
                    if candidate > last_start + EPS && candidate < measure.end_q - EPS {
                        for &i in last_notes {
                            raw[i].start_q = candidate;
                            raw[i].position_q = ((candidate - measure.start_q) as f32).max(0.0);
                            raw[i].measure_len_q =
                                ((measure.end_q - measure.start_q) as f32).max(0.0);
                            if std::env::var_os("SCORELINE_REPAIR_DEBUG").is_some() {
                                eprintln!(
                                    "[tail-column-cross] m{} pitch {} moved from {:.3}q to {:.3}q (printed x {:.1})",
                                    measure_id,
                                    raw[i].pitch,
                                    last_start,
                                    candidate,
                                    last_x
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Pads internal measures whose walked extent is short of their known
/// meter (the declared `<time>` carried until the next change). OMR
/// often drops a beamed figure at the end of a bar — leaving a 9/8 bar
/// walking 3/4 — and the short span then pulls the rest of the page's
/// clock early and squeezes the bar's printed width. The missing notes
/// stay ghosts lit by the recording's attacks; the bar itself must keep
/// its real length. The first and last measures on a page are left on
/// their walked extent because they can legitimately be an anacrusis or
/// an incomplete closing bar.
fn pad_underfull_meter_measures(
    raw: &mut [RawNote],
    raw_measures: &mut [RawMeasure],
    walked: &mut [WalkedMeasure],
) {
    let measure_ids: Vec<u32> = raw_measures.iter().map(|m| m.measure).collect();
    let last_index = measure_ids.len().saturating_sub(1);
    for (index, &measure_id) in measure_ids.iter().enumerate() {
        if index == 0 || index == last_index {
            continue;
        }
        let Some(bar_q) = raw_measures[index].time_q else {
            continue;
        };
        let Some(span_index) = walked
            .iter()
            .position(|span| span.part == 0 && span.measure == measure_id)
        else {
            continue;
        };
        let walked_q = walked[span_index].walked_q;
        let deficit = bar_q - walked_q;
        if deficit <= 1e-6 || deficit > bar_q * 0.5 {
            continue;
        }
        let measure_start = raw_measures[index].start_q;
        raw_measures[index].end_q += deficit;
        raw_measures[index].length_q = bar_q as f32;
        for note in raw.iter_mut() {
            if note.measure == measure_id {
                note.position_q = ((note.start_q - measure_start).max(0.0) as f32).max(0.0);
                note.measure_len_q = bar_q as f32;
            } else if note.measure > measure_id {
                note.start_q += deficit;
            }
        }
        for (j, measure) in raw_measures.iter_mut().enumerate() {
            if j > index {
                measure.start_q += deficit;
                measure.end_q += deficit;
            }
        }
        for span in walked.iter_mut() {
            if span.part == 0 && span.measure == measure_id {
                span.walked_q = bar_q;
            } else if span.measure > measure_id {
                span.start_q += deficit;
            }
        }
    }
}

/// The bar length the first part walks most often, in quarter notes
/// rounded to a 16th — the notated meter's footprint when the
/// transcription is mostly right. `None` until one length occurs in at
/// least four measures, too little evidence to repair against
/// otherwise.
fn majority_bar_q(walked: &[WalkedMeasure]) -> Option<f64> {
    let mut counts: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    for span in walked.iter().filter(|span| span.part == 0) {
        *counts
            .entry((span.walked_q * 4.0).round().clamp(0.0, i64::MAX as f64) as i64)
            .or_default() += 1;
    }
    // Most occurrences win; ties prefer the shorter bar.
    let mut best: Option<(i64, usize)> = None;
    for (key, count) in counts {
        best = match best {
            Some((best_key, best_count))
                if best_count > count || (best_count == count && best_key < key) =>
            {
                best
            }
            _ => Some((key, count)),
        };
    }
    let (key, count) = best?;
    (count >= 4 && key > 0).then_some(key as f64 / 4.0)
}

/// Distinct note starts within a walked measure, ascending, relative to
/// the measure. Chord mates share a start, so these are onset
/// positions, not note counts.
fn measure_onsets(raw: &[RawNote], span: &WalkedMeasure) -> Vec<f64> {
    let mut onsets: Vec<f64> = raw[span.first_raw..span.last_raw]
        .iter()
        .map(|note| note.start_q - span.start_q)
        .collect();
    onsets.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    onsets.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    onsets
}

/// The bar count a measure's walk really spans, when the evidence is
/// unambiguous: the walked length is a whole multiple of the bar, every
/// interior barline has onsets sitting on it, and every bar holds at
/// least one onset. Anything less certain stays one measure — a wrong
/// split is worse than a skipped one.
fn split_bar_count(onsets: &[f64], walked_q: f64, bar_q: f64) -> usize {
    let bars = (walked_q / bar_q).round();
    if bars < 2.0 || (walked_q - bars * bar_q).abs() > BAR_EPS_Q {
        return 1;
    }
    let bars = bars as usize;
    for bar in 1..bars {
        let boundary = bar as f64 * bar_q;
        if !onsets
            .iter()
            .any(|onset| (onset - boundary).abs() <= BAR_EPS_Q)
        {
            return 1;
        }
    }
    for bar in 0..bars {
        let lo = bar as f64 * bar_q;
        let hi = if bar + 1 == bars {
            walked_q
        } else {
            (bar + 1) as f64 * bar_q
        };
        if !onsets
            .iter()
            .any(|onset| *onset >= lo - BAR_EPS_Q && *onset < hi)
        {
            return 1;
        }
    }
    bars
}

/// The shift that pulls a trailing cluster of onsets starting at or
/// past the barline back so the cluster ends on it — the melody
/// overshoot an inflated chord earlier in the bar leaves behind.
/// `None` unless the shifted cluster plainly fits inside the bar,
/// clear of the onsets it follows.
fn overshoot_shift(onsets: &[f64], walked_q: f64, bar_q: f64) -> Option<(f64, f64)> {
    let cluster_start = *onsets.iter().find(|onset| **onset >= bar_q - BAR_EPS_Q)?;
    if walked_q - cluster_start > bar_q + BAR_EPS_Q {
        return None; // too much music past the barline to be one cluster
    }
    let delta = bar_q - walked_q; // negative
    let shifted_start = cluster_start + delta;
    let last_before = onsets
        .iter()
        .rev()
        .find(|onset| **onset < cluster_start - 1e-6)
        .copied()
        .unwrap_or(0.0);
    if shifted_start < -1e-6 || shifted_start < last_before - 1e-6 {
        return None;
    }
    Some((cluster_start, delta))
}

/// Clamps durations that overhang their bar: a duration may run to the
/// next onset on its own staff, or to the measure's effective end,
/// whichever comes first — never past either. This is what turns a
/// `whole`-duration beat-1 chord into the quarter it was printed as,
/// while a dotted half under it still rings the whole bar (no later
/// onset on its staff). A split measure clamps bar by bar; a single
/// bar clamps to `end_q` — the bar grid when the measure compresses,
/// the walked extent when spilling onsets kept it.
fn clamp_overhangs(raw: &mut [RawNote], span: &WalkedMeasure, bar_q: f64, bars: usize, end_q: f64) {
    let notes = &mut raw[span.first_raw..span.last_raw];
    let starts: Vec<f64> = notes.iter().map(|note| note.start_q).collect();
    let staves: Vec<u8> = notes.iter().map(|note| note.staff).collect();
    for note in notes.iter_mut() {
        let local = note.start_q - span.start_q;
        let mut limit = if bars > 1 {
            let bar = ((local / bar_q).floor().max(0.0) as usize).min(bars - 1);
            ((bar + 1) as f64 * bar_q - local).max(0.125)
        } else {
            (end_q - local).max(0.125)
        };
        for (&other, &staff) in starts.iter().zip(&staves) {
            if staff == note.staff && other > note.start_q + 1e-6 {
                limit = limit.min(other - note.start_q);
            }
        }
        note.dur_q = note.dur_q.min(limit).max(0.125);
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

    fn note_xml(step: &str, octave: i32, duration: u32, extra: &str) -> String {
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
    fn a_section_between_repeat_signs_plays_twice() {
        // m1 C4 | m2 :|| D4 | m3 E4 | m4 F4 :|| — the section m2..m4
        // replays once. The forward sign sits INSIDE the replayed
        // range: it must not reset the pass on every loop (that
        // repeated the section forever).
        let c4 = note_xml("C", 4, 4, "");
        let d4 = note_xml("D", 4, 4, "");
        let e4 = note_xml("E", 4, 4, "");
        let f4 = note_xml("F", 4, 4, "");
        let xml = score(&[
            (
                "1",
                &format!("<attributes><divisions>4</divisions></attributes>{c4}"),
            ),
            (
                "2",
                &format!(
                    "<barline location=\"left\"><repeat direction=\"forward\"/></barline>{d4}"
                ),
            ),
            ("3", &e4),
            (
                "4",
                &format!(
                    "{f4}<barline location=\"right\"><repeat direction=\"backward\"/></barline>"
                ),
            ),
        ]);
        let parsed = notes(&xml);
        assert_eq!(
            parsed.iter().map(|note| note.pitch).collect::<Vec<_>>(),
            vec![60, 62, 64, 65, 62, 64, 65],
            "m1, then m2..m4 twice"
        );
        assert_eq!(
            starts(&parsed),
            vec![0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0],
            "the replay continues the timeline instead of rewinding it"
        );
    }

    #[test]
    fn endings_play_on_their_own_pass() {
        // m1 C4 | m2 D4 (1. volta, backward) | m3 E4 (2. volta) —
        // pass 1 plays m1, m2; pass 2 skips the 1. volta, plays m3.
        let c4 = note_xml("C", 4, 4, "");
        let d4 = note_xml("D", 4, 4, "");
        let e4 = note_xml("E", 4, 4, "");
        let xml = score(&[
            ("1", &format!("<attributes><divisions>4</divisions></attributes>{c4}")),
            (
                "2",
                &format!(
                    "<barline location=\"right\"><ending number=\"1\" type=\"start\"/></barline>{d4}\
                     <barline location=\"right\"><ending number=\"1\" type=\"stop\"/>\
                     <repeat direction=\"backward\"/></barline>"
                ),
            ),
            (
                "3",
                &format!(
                    "<barline location=\"left\"><ending number=\"2\" type=\"start\"/></barline>{e4}\
                     <barline location=\"right\"><ending number=\"2\" type=\"stop\"/></barline>"
                ),
            ),
        ]);
        let parsed = notes(&xml);
        assert_eq!(
            parsed.iter().map(|note| note.pitch).collect::<Vec<_>>(),
            vec![60, 62, 60, 64],
            "m1, m2; replay m1, skip the 1. volta, m3"
        );
        assert_eq!(starts(&parsed), vec![0.0, 0.5, 1.0, 1.5]);
    }

    #[test]
    fn endings_continue_across_discontinue_breaks() {
        // A volta bracket that breaks across a system (`discontinue`)
        // still owns the following measures until its `stop`. OMR
        // often drops the final stop of the last ending, so the
        // movement's last measures stay with ending 2 as well.
        let c4 = note_xml("C", 4, 4, "");
        let d4 = note_xml("D", 4, 4, "");
        let e4 = note_xml("E", 4, 4, "");
        let f4 = note_xml("F", 4, 4, "");
        let g4 = note_xml("G", 4, 4, "");
        let a4 = note_xml("A", 4, 4, "");
        let b4 = note_xml("B", 4, 4, "");
        let xml = score(&[
            ("1", &format!("<attributes><divisions>4</divisions></attributes>{c4}")),
            (
                "2",
                &format!(
                    "<barline location=\"left\"><ending number=\"1\" type=\"start\"/></barline>{d4}\
                     <barline location=\"right\"><ending number=\"1\" type=\"discontinue\"/></barline>"
                ),
            ),
            ("3", &e4),
            (
                "4",
                &format!(
                    "<barline location=\"left\"><ending number=\"1\" type=\"start\"/></barline>{f4}\
                     <barline location=\"right\"><ending number=\"1\" type=\"stop\"/>\
                     <repeat direction=\"backward\"/></barline>"
                ),
            ),
            (
                "5",
                &format!(
                    "<barline location=\"left\"><ending number=\"2\" type=\"start\"/></barline>{g4}\
                     <barline location=\"right\"><ending number=\"2\" type=\"discontinue\"/></barline>"
                ),
            ),
            ("6", &a4),
            ("7", &b4),
        ]);
        let parsed = notes(&xml);
        assert_eq!(
            parsed.iter().map(|note| note.pitch).collect::<Vec<_>>(),
            vec![60, 62, 64, 65, 60, 67, 69, 71],
            "ending 1 replays only its own measures; ending 2 owns the tail"
        );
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
    fn a_tied_chord_merges_every_member_without_dropping_mates() {
        // A tied chord opens one tie per pitch; the second start must
        // not overwrite the first (which dropped C4 from the score and
        // left it to be recovered at a wrong column/time).
        let open_c = note_xml("C", 4, 4, "<tie type=\"start\"/>");
        let open_e =
            note_xml("E", 4, 4, "<tie type=\"start\"/>").replace("<note>", "<note><chord/>");
        let stop_c = note_xml("C", 4, 4, "<tie type=\"stop\"/>");
        let stop_e =
            note_xml("E", 4, 4, "<tie type=\"stop\"/>").replace("<note>", "<note><chord/>");
        let d4 = note_xml("D", 4, 4, "");
        let xml = score(&[
            (
                "1",
                "<attributes><divisions>4</divisions></attributes><sound tempo=\"120\"/>",
            ),
            ("2", &format!("{open_c}{open_e}")),
            ("3", &format!("{stop_c}{stop_e}{d4}")),
        ]);
        let parsed = notes(&xml);
        assert_eq!(
            parsed.iter().map(|note| note.pitch).collect::<Vec<_>>(),
            vec![60, 64, 62],
            "both tied chord members survive"
        );
        assert_eq!(parsed[0].start_time, 0.0);
        assert_eq!(parsed[0].end_time, 1.0, "C4 spans both measures");
        assert_eq!(parsed[1].start_time, 0.0);
        assert_eq!(parsed[1].end_time, 1.0, "E4 spans both measures");
        assert_eq!(parsed[2].start_time, 1.0, "D4 follows the tie");
    }

    #[test]
    fn an_orphan_tie_stop_is_flagged_while_ordinary_notes_are_not() {
        let tie_stop = note_xml("C", 5, 4, "<tie type=\"stop\"/>");
        let plain = note_xml("D", 5, 4, "");
        let xml = score(&[
            ("1", "<attributes><divisions>2</divisions></attributes>"),
            ("2", &format!("{tie_stop}{plain}")),
        ]);
        let parsed = parse_musicxml(&xml).expect("parses");
        assert_eq!(parsed.notes.len(), 2);
        assert!(parsed.sheet[0].orphan_tie_stop);
        assert!(!parsed.sheet[1].orphan_tie_stop);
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
            &format!("<attributes><divisions>4</divisions></attributes>{dotted}{eighth}"),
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
            ("3", "<attributes><divisions>8</divisions></attributes>"),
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
            &format!("<attributes><divisions>4</divisions></attributes>{low}{high}"),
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
            (
                "2",
                &format!("{}{}", note_xml("C", 4, 4, ""), note_xml("C", 4, 8, "")),
            ),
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
        let broken = note_xml("X", 4, 4, "").replace("<step>X</step>", "<step></step>");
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

    /// Four healthy 3-quarter measures (the majority bar length the
    /// repair needs) followed by `tail`, in a divisions-4 score.
    fn healthy_plus(tail: &str) -> String {
        let bar = |octave: i32| {
            (0..3)
                .map(|_| note_xml("C", octave, 4, ""))
                .collect::<String>()
        };
        let first = format!(
            "<attributes><divisions>4</divisions></attributes>{}",
            bar(4)
        );
        score(&[
            ("1", first.as_str()),
            ("2", bar(4).as_str()),
            ("3", bar(4).as_str()),
            ("4", bar(4).as_str()),
            ("5", tail),
        ])
    }

    #[test]
    fn a_backup_underrun_hands_its_full_extent_to_the_next_bar() {
        // The oemer shape behind the medley's inverted bar grid: a
        // measure's last voice ends early (its backup under-runs), so
        // the walk's cursor exits at 2.5 quarters while the measure's
        // music reaches 3. Handing that short cursor to the next bar
        // starts it *inside* this one — every following measure shifts
        // early and the grid overlaps itself (six inverted spans on one
        // page of the fixture). The next bar starts at the full extent.
        let corrupted = format!(
            "{}{}{}<backup><duration>4</duration></backup>{}\
             <backup><duration>4</duration></backup>{}",
            note_xml("C", 4, 4, ""),
            note_xml("C", 4, 4, ""),
            note_xml("C", 4, 4, ""),
            note_xml("E", 5, 4, ""),
            note_xml("G", 3, 2, "<staff>2</staff>"), // eighth: cursor exits at 2.5
        );
        let bar = |octave: i32| {
            (0..3)
                .map(|_| note_xml("C", octave, 4, ""))
                .collect::<String>()
        };
        let first = format!(
            "<attributes><divisions>4</divisions></attributes>{}",
            bar(4)
        );
        let xml = score(&[
            ("1", first.as_str()),
            ("2", bar(4).as_str()),
            ("3", bar(4).as_str()),
            ("4", bar(4).as_str()),
            ("5", &corrupted),
            ("6", bar(4).as_str()),
        ]);
        let parsed = parse_musicxml(&xml).expect("parses");

        // Measure 5 spans the full 3 quarters (6.0–7.5 s); measure 6
        // starts at 7.5 s, not at the 2.5-quarter handoff (7.25 s).
        let (fifth, sixth) = (&parsed.measures[4], &parsed.measures[5]);
        assert!((fifth.start_time - 6.0).abs() < 1e-9);
        assert!((fifth.duration - 1.5).abs() < 1e-9);
        assert!((sixth.start_time - 7.5).abs() < 1e-9);
        // The corrupted bar's notes: three quarters, then E5 and G3 on
        // beat 3; the healthy bar follows on the grid.
        assert_eq!(
            starts(&parsed.notes),
            vec![
                0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5, 5.0, 5.5, 6.0, 6.5, 7.0, 7.0,
                7.0, 7.5, 8.0, 8.5,
            ]
        );
        // The whole grid stays monotone.
        for pair in parsed.measures.windows(2) {
            assert!(
                pair[1].start_time >= pair[0].start_time + pair[0].duration - 1e-9,
                "measure {} starts before measure {} ends",
                pair[1].measure,
                pair[0].measure,
            );
        }
    }

    #[test]
    fn omr_repair_uses_each_measures_declared_time_signature() {
        // The opening 4/4 bar walks 5 quarters (two quarters OMR read
        // for a beamed eighth pair, plus a dotted half), followed by a
        // 3/4 section that is the page's majority. Repair must use the
        // 4/4 declaration for the opening bar rather than clamping it to
        // the page's 3-quarter majority, which shifted every later bar
        // of the opening section early.
        let time_44 = "<time><beats>4</beats><beat-type>4</beat-type></time>";
        let time_34 = "<time><beats>3</beats><beat-type>4</beat-type></time>";
        let opening = format!(
            "<attributes><divisions>2</divisions>{time_44}</attributes>{}{}{}",
            note_xml("G", 4, 2, ""),
            note_xml("C", 5, 2, ""),
            note_xml("F", 4, 6, ""),
        );
        let bar34 = |with_time: bool| {
            let time = if with_time { time_34 } else { "" };
            format!(
                "<attributes><divisions>2</divisions>{time}</attributes>{}{}{}",
                note_xml("C", 4, 2, ""),
                note_xml("C", 4, 2, ""),
                note_xml("C", 4, 2, ""),
            )
        };
        let second = bar34(true);
        let third = bar34(false);
        let xml = score(&[
            ("1", opening.as_str()),
            ("2", second.as_str()),
            ("3", third.as_str()),
            ("4", third.as_str()),
            ("5", third.as_str()),
        ]);
        let parsed = parse_musicxml(&xml).expect("parses");

        // First bar keeps its declared 4 quarters (2.0 s at 120 bpm):
        // the G/C pair stays on beats 1/2 and F rings through the bar.
        assert_eq!(parsed.measures.len(), 5);
        assert!((parsed.measures[0].length_q - 4.0).abs() < 1e-5);
        assert!((parsed.measures[0].duration - 2.0).abs() < 1e-9);
        assert!((parsed.measures[1].start_time - 2.0).abs() < 1e-9);
        assert!((parsed.measures[1].duration - 1.5).abs() < 1e-9);
        let first: Vec<&NoteEvent> = parsed
            .notes
            .iter()
            .filter(|note| note.start_time < 2.0)
            .collect();
        assert_eq!(first.len(), 3);
        assert_eq!(starts(&parsed.notes)[..3], [0.0, 0.5, 1.0]);
        assert!((first[0].end_time - 0.5).abs() < 1e-9);
        assert!((first[1].end_time - 1.0).abs() < 1e-9);
        assert!(
            (first[2].end_time - 2.0).abs() < 1e-9,
            "F4 rings to the 4/4 barline"
        );
        assert!((parsed.sheet[2].measure_len_q - 4.0).abs() < 1e-5);
    }

    #[test]
    fn omr_repair_pulls_overshooting_melody_back_inside_the_bar() {
        // The oemer shape: the beat-1 chord walks as a 4-quarter whole
        // (two voices, via backups) over a 6-quarter dotted whole in the
        // bass, pushing the melody cluster past the barline. Repair:
        // the cluster pulls back to end on the barline, the chord
        // clamps to the next same-staff onset, the bass rings the bar.
        let corrupted = format!(
            "{}<backup><duration>16</duration></backup>{}\
             <backup><duration>16</duration></backup>{}{}\
             <backup><duration>8</duration></backup>{}{}{}",
            note_xml("A", 3, 16, "<voice>1</voice>"),
            note_xml("F", 4, 16, "<voice>2</voice>"),
            note_xml("C", 3, 24, "<staff>2</staff>"),
            note_xml("F", 2, 24, "<chord/><staff>2</staff>"),
            note_xml("E", 4, 4, ""),
            note_xml("D", 4, 2, ""),
            note_xml("D", 4, 2, ""),
        );
        let parsed = notes(&healthy_plus(&corrupted));

        // 12 healthy notes on the 0.5 s grid, then the repaired bar:
        // chord at 6.0 s, melody pulled from 8.0/8.5/8.75 back to
        // 6.5/7.0/7.25 — beat 2 and beat 3 of the bar.
        assert_eq!(
            starts(&parsed),
            vec![
                0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5, 5.0, 5.5, 6.0, 6.0, 6.0, 6.0,
                6.5, 7.0, 7.25,
            ]
        );
        // Sorted by (start, pitch): F2, C3, A3, F4. The treble chord
        // clamps to the melody's onset (a quarter); the bass dotted
        // whole has no later bass onset, so it rings the whole bar.
        let f2 = &parsed[12];
        assert_eq!((f2.pitch, f2.start_time, f2.end_time), (41, 6.0, 7.5));
        let c3 = &parsed[13];
        assert_eq!((c3.pitch, c3.end_time), (48, 7.5));
        let a3 = &parsed[14];
        assert_eq!((a3.pitch, a3.start_time, a3.end_time), (57, 6.0, 6.5));
        let f4 = &parsed[15];
        assert_eq!((f4.pitch, f4.start_time, f4.end_time), (65, 6.0, 6.5));
    }

    #[test]
    fn omr_repair_splits_measures_merged_across_missed_barlines() {
        // Nine quarters in one measure element: three bars oemer never
        // separated. Onsets sit on every interior barline, so the walk
        // splits into three 3-quarter measures and later numbering
        // shifts to match.
        let merged = (0..9).map(|_| note_xml("C", 4, 4, "")).collect::<String>();
        let xml = healthy_plus(&merged);
        let parsed = parse_musicxml(&xml).expect("parses");

        assert_eq!(parsed.measures.len(), 7);
        for span in &parsed.measures {
            assert!((span.duration - 1.5).abs() < 1e-9, "bar of 1.5 s");
        }
        assert_eq!(parsed.notes.len(), 21);
        let expected: Vec<f64> = (0..21).map(|i| 0.5 * i as f64).collect();
        assert_eq!(starts(&parsed.notes), expected);
        // Every note's placement stamp landed on its own bar.
        for meta in &parsed.sheet {
            assert!((meta.measure_len_q - 3.0).abs() < 1e-6);
            assert!((0.0..3.0).contains(&meta.position_q));
        }
        // The split measure's notes carry three consecutive indexes.
        let merged_indexes: Vec<u32> = parsed.sheet[12..].iter().map(|meta| meta.measure).collect();
        assert_eq!(merged_indexes, vec![4, 4, 4, 5, 5, 5, 6, 6, 6]);
    }

    #[test]
    fn omr_repair_keeps_walked_extent_when_onsets_spill_past_the_bar() {
        // The page-2 shape: a healthy 3-quarter bar (chords on beats
        // 1–2, movement on beat 3) followed by two eighth pickups that
        // walk in at 3.0/3.5 — duplicated past the barline. Compressing
        // the 4-quarter walk onto one bar would stack those pickups on
        // the next measure's downbeat, so the measure keeps its walked
        // extent and the pickups keep their eighth durations.
        let corrupted = format!(
            "{}<backup><duration>4</duration></backup>{}{}\
             <backup><duration>4</duration></backup>{}\
             <note><rest/><duration>2</duration></note>\
             <backup><duration>2</duration></backup>{}\
             <backup><duration>2</duration></backup>{}\
             <note><rest/><duration>4</duration></note>\
             <backup><duration>4</duration></backup>{}{}",
            note_xml("A", 2, 4, "<staff>2</staff>"),
            note_xml("F", 4, 8, "<staff>1</staff>"),
            note_xml("C", 4, 8, "<chord/><staff>1</staff>"),
            note_xml("F", 3, 4, "<staff>2</staff>"),
            note_xml("F", 5, 4, "<staff>1</staff>"),
            note_xml("C", 4, 2, "<staff>2</staff>"),
            note_xml("E", 5, 2, "<staff>1</staff>"),
            note_xml("C", 5, 2, "<staff>1</staff>"),
        );
        // One more healthy bar after the corrupted one: its notes must
        // start after the full 4-quarter walk, not a compressed 3.
        let bar = |octave: i32| {
            (0..3)
                .map(|_| note_xml("C", octave, 4, ""))
                .collect::<String>()
        };
        let first = format!(
            "<attributes><divisions>4</divisions></attributes>{}",
            bar(4)
        );
        let xml = score(&[
            ("1", first.as_str()),
            ("2", bar(4).as_str()),
            ("3", bar(4).as_str()),
            ("4", bar(4).as_str()),
            ("5", corrupted.as_str()),
            ("6", bar(4).as_str()),
        ]);
        let parsed = parse_musicxml(&xml).expect("parses");

        // 12 healthy notes, then the corrupted bar on its walked
        // 4-quarter extent: A2/C4/F4 at the downbeat, F3 on beat 2,
        // F5 on beat 3 with the C4 eighth, then the pickups at
        // 3.0/3.5 quarters — and the following bar after all of it.
        assert_eq!(
            starts(&parsed.notes),
            vec![
                0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5, 5.0, 5.5, 6.0, 6.0, 6.0, 6.5,
                7.0, 7.25, 7.5, 7.75, 8.0, 8.5, 9.0,
            ]
        );
        // The measure spans its whole walk, not one bar.
        assert_eq!(parsed.measures.len(), 6);
        assert_eq!(parsed.measures[4].length_q, 4.0);
        assert_eq!(parsed.measures[4].duration, 2.0);
        assert_eq!(parsed.measures[5].start_time, 8.0);
        // The pickups keep their eighth durations: the clamp runs to
        // the walked end now, not to the nominal barline.
        let e5 = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 76 && note.start_time == 7.5)
            .expect("E5 pickup");
        assert_eq!(e5.end_time, 7.75);
        let c5 = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 72 && note.start_time == 7.75)
            .expect("C5 pickup");
        assert_eq!(c5.end_time, 8.0);
    }

    #[test]
    fn omr_repair_keeps_a_merged_bar_sequential_instead_of_stacking_it() {
        // The page-2 m5 shape: 6.5 quarters in one measure — two bars
        // of melody oemer never separated, plus half a quarter of
        // trailing inflation. The split guards reject it (the length is
        // off-grid) and the overshoot guard rejects it (too much music
        // past the barline to pull back), so the walk keeps its extent:
        // every onset stays sequential, nothing overlaps the next bar.
        let merged = format!(
            "{}{}{}{}{}{}{}{}{}{}{}",
            note_xml("C", 4, 4, ""),
            note_xml("C", 4, 4, ""),
            note_xml("C", 4, 2, ""),
            note_xml("D", 4, 2, ""),
            note_xml("E", 4, 2, ""),
            note_xml("E", 4, 2, ""),
            note_xml("F", 4, 2, ""),
            note_xml("G", 4, 2, ""),
            note_xml("A", 4, 2, ""),
            note_xml("B", 4, 2, ""),
            note_xml("C", 5, 2, ""),
        );
        let bar = |octave: i32| {
            (0..3)
                .map(|_| note_xml("C", octave, 4, ""))
                .collect::<String>()
        };
        let first = format!(
            "<attributes><divisions>4</divisions></attributes>{}",
            bar(4)
        );
        let xml = score(&[
            ("1", first.as_str()),
            ("2", bar(4).as_str()),
            ("3", bar(4).as_str()),
            ("4", bar(4).as_str()),
            ("5", merged.as_str()),
            ("6", bar(4).as_str()),
        ]);
        let parsed = parse_musicxml(&xml).expect("parses");

        assert_eq!(
            starts(&parsed.notes),
            vec![
                0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5, 5.0, 5.5, 6.0, 6.5, 7.0, 7.25,
                7.5, 7.75, 8.0, 8.25, 8.5, 8.75, 9.0, 9.25, 9.75, 10.25,
            ]
        );
        assert_eq!(parsed.measures[4].length_q, 6.5);
        assert_eq!(parsed.measures[4].duration, 3.25);
        assert_eq!(parsed.measures[5].start_time, 9.25);
    }

    #[test]
    fn a_tied_note_does_not_shift_its_chord_mate() {
        // The "soul." measure: F2 is tied across two half-note chords
        // while D3 is the second chord's mate. The tied stop advances
        // the cursor to the end of the bar, but its <chord/> mate
        // still belongs on the tied note's START beat.
        let xml = score(&[(
            "1",
            "<attributes><divisions>2</divisions></attributes>\
             <note><pitch><step>F</step><octave>2</octave></pitch><duration>4</duration>\
             <tie type=\"start\"/></note>\
             <note><pitch><step>F</step><octave>2</octave></pitch><duration>4</duration>\
             <tie type=\"stop\"/></note>\
             <note><chord/><pitch><step>D</step><octave>3</octave></pitch>\
             <duration>4</duration></note>",
        )]);
        let parsed = parse_musicxml(&xml).expect("parses");
        let f2 = parsed.notes.iter().find(|n| n.pitch == 41).expect("F2");
        let d3 = parsed.notes.iter().find(|n| n.pitch == 50).expect("D3");
        assert_eq!(f2.start_time, 0.0);
        assert_eq!(f2.end_time, 2.0, "tied half notes merge into a whole");
        assert_eq!(d3.start_time, 1.0, "D3 enters on beat 3, not next bar");
        assert_eq!(d3.end_time, 2.0);
    }

    fn positioned_note(step: &str, octave: i32, duration: u32, x: f32, extra: &str) -> String {
        format!(
            "<note default-x=\"{x}\">{extra}<pitch><step>{step}</step>\
             <octave>{octave}</octave></pitch><duration>{duration}</duration></note>"
        )
    }

    fn positioned_score(tail: &str) -> String {
        let bar = |step: &str, octave: i32| positioned_note(step, octave, 8, 10.0, "");
        let first = format!(
            "<attributes><divisions>2</divisions></attributes>{}",
            bar("C", 5)
        );
        score(&[
            ("1", first.as_str()),
            ("2", bar("C", 5).as_str()),
            ("3", bar("C", 5).as_str()),
            ("4", tail),
            ("5", bar("D", 5).as_str()),
        ])
    }

    #[test]
    fn an_underfull_measure_collision_moves_to_the_printed_column() {
        // The new song's "rit." bar: voice 5's quarter chord and voice
        // 6's eighth F3 share beat 2 in the OMR walk although they
        // print in different columns (x 103 vs 157), and the fermata
        // chord starts half a beat early; the bar walks 3.5 quarters.
        // The printed column (and the fermata chord after it) must
        // shift by the deficit, restoring 4/4, and later measures must
        // keep their absolute clock.
        let bad = format!(
            "<note><rest measure=\"yes\"/><duration>7</duration></note>\
             <backup><duration>7</duration></backup>\
             {g1}{c4a}{g2}{c4b}\
             <backup><duration>4</duration></backup>\
             {c3a}{f3a}{f3e}{c3b}{e3b}\
             <backup><duration>7</duration></backup><forward><duration>3</duration></forward>\
             {g3}{c4c}",
            g1 = positioned_note("G", 3, 2, 17.0, ""),
            c4a = positioned_note("C", 4, 2, 17.0, "<chord/>"),
            g2 = positioned_note("G", 3, 2, 103.0, ""),
            c4b = positioned_note("C", 4, 2, 103.0, "<chord/>"),
            c3a = positioned_note("C", 3, 2, 29.0, ""),
            f3a = positioned_note("F", 3, 2, 29.0, "<chord/>"),
            f3e = positioned_note("F", 3, 1, 157.0, ""),
            c3b = positioned_note("C", 3, 4, 211.0, ""),
            e3b = positioned_note("E", 3, 4, 211.0, "<chord/>"),
            g3 = positioned_note("G", 3, 4, 211.0, ""),
            c4c = positioned_note("C", 4, 4, 211.0, "<chord/>"),
        );
        let xml = positioned_score(&bad);
        let parsed = parse_musicxml(&xml).expect("parses");
        assert_eq!(parsed.measures.len(), 5);
        assert_eq!(parsed.measures[3].start_time, 6.0);
        assert_eq!(parsed.measures[3].length_q, 4.0);
        assert_eq!(parsed.measures[3].duration, 2.0);
        assert_eq!(parsed.measures[4].start_time, 8.0);
        let f3 = parsed
            .notes
            .iter()
            .find(|n| n.pitch == 53 && (n.start_time - 6.75).abs() < 1e-9)
            .expect("F3 eighth sits on the printed column at beat 2.5");
        assert!((f3.end_time - 7.0).abs() < 1e-9);
        let e3 = parsed
            .notes
            .iter()
            .find(|n| n.pitch == 52)
            .expect("fermata E3");
        assert!((e3.start_time - 7.0).abs() < 1e-9);
        assert!((e3.end_time - 8.0).abs() < 1e-9);
        let last = parsed
            .notes
            .iter()
            .find(|n| n.pitch == 74)
            .expect("closing D5");
        assert_eq!(
            last.start_time, 8.0,
            "later bars shift with the repaired clock"
        );
        assert_eq!(last.end_time, 10.0);
    }

    #[test]
    fn a_collided_last_printed_column_stays_simultaneous() {
        // A second voice printed off to the right of the final beat's
        // chord (an engraving offset, not a timing error): there is no
        // later printed column after it, so the collided column must
        // NOT be shifted. The underfull bar keeps its walked clock.
        let tail = format!(
            "{c5a}{c5b}{f5}{c6}\
             <backup><duration>6</duration></backup><forward><duration>4</duration></forward>\
             {c5c}{a5}",
            c5a = positioned_note("C", 5, 2, 15.0, ""),
            c5b = positioned_note("C", 5, 2, 92.0, ""),
            f5 = positioned_note("F", 5, 2, 155.0, ""),
            c6 = positioned_note("C", 6, 2, 155.0, "<chord/>"),
            c5c = positioned_note("C", 5, 2, 219.0, ""),
            a5 = positioned_note("A", 5, 2, 219.0, "<chord/>"),
        );
        let xml = positioned_score(&tail);
        let parsed = parse_musicxml(&xml).expect("parses");
        assert_eq!(parsed.measures[3].start_time, 6.0);
        assert_eq!(parsed.measures[3].length_q, 3.0, "underfull bar untouched");
        assert_eq!(parsed.measures[4].start_time, 7.5);
        let a5 = parsed.notes.iter().find(|n| n.pitch == 81).expect("A5");
        assert_eq!(a5.start_time, 7.0, "side-by-side voice stays on beat 3");
        let d5 = parsed
            .notes
            .iter()
            .find(|n| n.pitch == 74)
            .expect("closing D5");
        assert_eq!(d5.start_time, 7.5);
    }

    #[test]
    fn a_collapsed_inner_eighth_moves_back_before_the_next_beat() {
        // The Sweeter the Bells bar: voice 2's eighth F4 (printed
        // between beat 2's F5 at x 75 and beat 3's F5+C6 at x 137) was
        // folded into voice 1 and walked at beat 3 alongside the chord.
        // The full bar walks 4/4, so the underfull-column repair does
        // not fire; the printed column must move back by its own
        // duration, leaving the chord and every later clock unchanged.
        let tail = format!(
            "{c5a}{g5a}{f5}{f4}             <backup><duration>5</duration></backup>\
             <forward><duration>4</duration></forward>\
             {f5b}{c6}{c5b}{a5}             <backup><duration>8</duration></backup>\
             {c3}{a3}\
             <note default-x=\"75\"><rest/><duration>2</duration></note>\
             <note default-x=\"136\"><rest/><duration>4</duration></note>",
            c5a = positioned_note("C", 5, 2, 14.0, ""),
            g5a = positioned_note("G", 5, 2, 14.0, "<chord/>"),
            f5 = positioned_note("F", 5, 2, 75.0, ""),
            f4 = positioned_note("F", 4, 1, 106.0, ""),
            f5b = positioned_note("F", 5, 2, 137.0, ""),
            c6 = positioned_note("C", 6, 2, 137.0, "<chord/>"),
            c5b = positioned_note("C", 5, 2, 186.0, ""),
            a5 = positioned_note("A", 5, 2, 186.0, "<chord/>"),
            c3 = positioned_note("C", 3, 1, 14.0, ""),
            a3 = positioned_note("A", 3, 1, 44.0, ""),
        );
        let xml = positioned_score(&tail);
        let parsed = parse_musicxml(&xml).expect("parses");
        assert_eq!(parsed.measures.len(), 5);
        assert_eq!(parsed.measures[3].start_time, 6.0);
        assert_eq!(parsed.measures[3].length_q, 4.0);
        assert_eq!(parsed.measures[3].duration, 2.0);
        assert_eq!(parsed.measures[4].start_time, 8.0);
        let f4 = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 65)
            .expect("F4 eighth");
        assert!(
            (f4.start_time - 6.75).abs() < 1e-9 && (f4.end_time - 7.0).abs() < 1e-9,
            "F4 must sit on the and of beat 2, got {:.3}-{:.3}",
            f4.start_time,
            f4.end_time
        );
        let f5b = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 77 && note.start_time > 6.5)
            .expect("beat 3 F5");
        assert!((f5b.start_time - 7.0).abs() < 1e-9);
        assert!((f5b.end_time - 7.5).abs() < 1e-9);
        let a5 = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 81)
            .expect("A5");
        assert!((a5.start_time - 7.5).abs() < 1e-9);
        let closing = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 74)
            .expect("closing D5");
        assert_eq!(closing.start_time, 8.0, "later bars keep their clock");
    }

    #[test]
    fn a_trailing_inner_voice_column_moves_to_its_printed_final_slot() {
        // The Winter Carols bar: voice 1 walks four quarters (the last
        // one, F5 at x 276, fills beat 4 to the barline); voice 2's
        // eighth G4 is printed at x 306 — the "and" of beat 4 — but
        // the OMR dropped the eighth rest before it, walking G4 at
        // beat 4 alongside F5 and leaving a half-beat gap before the
        // barline. The printed closing column must move to beat 4.5,
        // ending on the barline, so the recording's F5 and G4 align to
        // their separate attacks instead of lighting together.
        let tail = format!(
            "{b4q}{eb5q}{bb4q}{f5q}             <backup><duration>8</duration></backup>             <forward><duration>4</duration></forward>             <note default-x=\"214\"><rest/><duration>1</duration></note>             {eb4e}{g4e}",
            b4q = positioned_note("B", 4, 2, 92.0, ""),
            eb5q = positioned_note("E", 5, 2, 153.0, "<alter>-1</alter>"),
            bb4q = positioned_note("B", 4, 2, 214.0, "<alter>-1</alter>"),
            f5q = positioned_note("F", 5, 2, 276.0, ""),
            eb4e = positioned_note("E", 4, 1, 245.0, "<alter>-1</alter>"),
            g4e = positioned_note("G", 4, 1, 306.0, ""),
        );
        let xml = positioned_score(&tail);
        let parsed = parse_musicxml(&xml).expect("parses");
        assert_eq!(parsed.measures.len(), 5);
        let bar_start = parsed.measures[3].start_time;
        assert_eq!(bar_start, 6.0);
        assert_eq!(parsed.measures[4].start_time, 8.0, "later bar clock unchanged");
        let f5 = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 77)
            .expect("F5");
        assert_eq!(f5.start_time, 7.5, "beat 4 F5 stays on its printed column");
        assert_eq!(f5.end_time, 8.0);
        let g4 = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 67)
            .expect("G4");
        assert!(
            (g4.start_time - 7.75).abs() < 1e-9 && (g4.end_time - 8.0).abs() < 1e-9,
            "G4 must sit on the and of beat 4, got {:.3}-{:.3}",
            g4.start_time,
            g4.end_time
        );
        let e4 = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 64)
            .expect("E4");
        assert_eq!(e4.start_time, 7.25, "E4 stays on beat 3.5");
    }

    #[test]
    fn a_cross_staff_final_column_moves_to_its_printed_final_beat() {
        // The Winter Carols 4/4 bar: treble B4/G4 halves sit at beats
        // 1 and 3 (x 102/182); bass G3, D4, D4 quarters print at
        // x 102/142/210. OMR collapses the closing bass D4 (beat 4)
        // onto the treble G4's beat-3 onset because it walks the bass
        // voice sequentially. The bar is full-length and the D4 fits
        // ending on the barline, so its final printed column must move
        // to beat 4 instead of lighting with G4.
        let tail = format!(
            "{b4}{g4}\
             <backup><duration>8</duration></backup>\
             {g3}{d4a}{d4b}",
            b4 = positioned_note("B", 4, 4, 102.0, ""),
            g4 = positioned_note("G", 4, 4, 182.0, ""),
            g3 = positioned_note("G", 3, 2, 102.0, ""),
            d4a = positioned_note("D", 4, 2, 142.0, ""),
            d4b = positioned_note("D", 4, 2, 210.0, ""),
        );
        let xml = positioned_score(&tail);
        let parsed = parse_musicxml(&xml).expect("parses");
        assert_eq!(parsed.measures[3].start_time, 6.0);
        assert_eq!(parsed.measures[3].length_q, 4.0);
        let closing = parsed
            .notes
            .iter()
            .filter(|n| n.pitch == 62)
            .max_by(|a, b| a.start_time.partial_cmp(&b.start_time).unwrap())
            .expect("closing bass D4");
        assert!(
            (closing.start_time - 7.5).abs() < 1e-9 && (closing.end_time - 8.0).abs() < 1e-9,
            "closing D4 must sit on beat 4, got {:.3}-{:.3}",
            closing.start_time,
            closing.end_time
        );
        let g4 = parsed
            .notes
            .iter()
            .find(|n| n.pitch == 67 && n.start_time > 6.5)
            .expect("treble G4");
        assert!((g4.start_time - 7.0).abs() < 1e-9, "G4 stays on beat 3");
        let closing_bar = parsed
            .notes
            .iter()
            .find(|n| n.pitch == 74)
            .expect("closing D5");
        assert_eq!(closing_bar.start_time, 8.0, "later bars keep their clock");
    }

    #[test]
    fn printed_meter_corrects_a_misread_meter_and_its_collapsed_final_column() {
        // The Morning Has Broken shape: four healthy 3/4 bars, then a
        // bar the transcriber read as 6/8 whose printed meter is 9/8.
        // Voice 2's chord shares voice 1's walked onset but prints a
        // beat later (x 186 vs x 116). The PDF's printed meter proves
        // the bar is 4.5 quarters, so the collided final column (and the
        // following bar) must move right by the missing dotted quarter.
        let healthy = positioned_note("C", 5, 12, 10.0, "");
        let mut bad = String::from(
            "<attributes><time><beats>6</beats><beat-type>8</beat-type></time></attributes>\
             <note default-x=\"45\"><rest/><duration>6</duration></note>",
        );
        bad.push_str(&positioned_note("G", 4, 6, 116.0, ""));
        bad.push_str(&positioned_note("C", 5, 6, 116.0, "<chord/>"));
        bad.push_str(
            "<backup><duration>12</duration></backup><forward><duration>6</duration></forward>",
        );
        bad.push_str(&positioned_note("C", 5, 6, 186.0, ""));
        bad.push_str(&positioned_note("G", 5, 6, 186.0, "<chord/>"));
        let first = format!(
            "<attributes><divisions>4</divisions><time><beats>3</beats><beat-type>4</beat-type></time></attributes>{healthy}"
        );
        let closing = positioned_note("D", 5, 12, 14.0, "");
        let xml = score(&[
            ("1", first.as_str()),
            ("2", healthy.as_str()),
            ("3", healthy.as_str()),
            ("4", healthy.as_str()),
            ("5", bad.as_str()),
            ("6", closing.as_str()),
        ]);
        let printed = vec![vec![
            PrintedMeter {
                bar_q: 3.0,
                x0: 0.0,
                x1: 0.0,
            },
            PrintedMeter {
                bar_q: 4.5,
                x0: 0.0,
                x1: 0.0,
            },
        ]];
        let written =
            parse_musicxml_written_with_printed_meters(&xml, &printed, None).expect("parses");
        assert_eq!(written.measures.len(), 6);
        assert_eq!(written.measures[4].start_time, 6.0);
        assert_eq!(written.measures[4].length_q, 4.5);
        assert_eq!(written.measures[4].duration, 2.25);
        assert_eq!(written.measures[5].start_time, 8.25);
        let g4 = written.notes.iter().find(|n| n.pitch == 67).expect("G4");
        assert_eq!(g4.start_time, 6.75, "beat 2 stays on its printed column");
        let g5 = written.notes.iter().find(|n| n.pitch == 79).expect("G5");
        assert_eq!(g5.start_time, 7.5, "final chord moves to beat 3");
        assert_eq!(g5.end_time, 8.25);
        let closing = written.notes.iter().find(|n| n.pitch == 74).expect("D5");
        assert_eq!(closing.start_time, 8.25, "later bars shift with the clock");
    }

    #[test]
    fn printed_meter_missing_from_xml_restores_the_bar_and_drops_the_phantom_note() {
        // The Winter Carols 12:10 shape: the PDF prints a meter change
        // (4/4) but the OMR missed the <time> declaration and read the
        // digits as a half note. The printed meter's page x locates the
        // measure; the bar pads to its true length, the phantom note
        // (printed_x inside the meter glyph) is dropped, and later bars
        // keep their clock.
        let xml = "<?xml version=\"1.0\"?>\
            <score-partwise version=\"4.0\"><part-list>\
            <score-part id=\"P1\"><part-name>Piano</part-name></score-part>\
            </part-list><part id=\"P1\">\
            <measure number=\"1\" width=\"100\">\
            <print><system-layout><system-margins><left-margin>0</left-margin>\
            <right-margin>0</right-margin></system-margins></system-layout></print>\
            <attributes><divisions>4</divisions><time><beats>2</beats>\
            <beat-type>4</beat-type></time></attributes>\
            <note default-x=\"10\"><rest/><duration>8</duration></note></measure>\
            <measure number=\"2\" width=\"200\">\
            <note default-x=\"25\"><pitch><step>G</step><octave>4</octave></pitch>\
            <duration>8</duration><type>half</type></note></measure>\
            <measure number=\"3\" width=\"100\">\
            <note default-x=\"10\"><pitch><step>C</step><octave>5</octave></pitch>\
            <duration>16</duration><type>whole</type></note></measure>\
            </part></score-partwise>";
        let printed = vec![vec![
            PrintedMeter {
                bar_q: 2.0,
                x0: 10.0,
                x1: 30.0,
            },
            PrintedMeter {
                bar_q: 4.0,
                x0: 120.0,
                x1: 140.0,
            },
        ]];
        let written =
            parse_musicxml_written_with_printed_meters(xml, &printed, Some(400.0)).expect("parses");
        assert_eq!(written.measures.len(), 3);
        assert_eq!(written.measures[1].length_q, 4.0, "missing meter restored");
        assert_eq!(written.measures[1].duration, 2.0);
        assert!(
            written.notes.iter().all(|note| note.pitch != 67),
            "the G4 phantom read from the 4/4 glyph is dropped"
        );
        let closing = written.notes.iter().find(|n| n.pitch == 72).expect("C5");
        assert_eq!(closing.start_time, 3.0, "later bars shift with the true meter");
        assert_eq!(closing.end_time, 5.0);
    }

    #[test]
    fn omr_repair_compresses_a_clamp_only_overhang_that_fits() {
        // The page-2 m20 shape: a full-bar dotted half plus melody, but
        // beat-3 half-note chords mistyped long walk to 4 quarters with
        // no onset past 2.5. Nothing spills, so the measure compresses
        // to one bar and the halves clamp down.
        let corrupted = format!(
            "{}<backup><duration>12</duration></backup>{}{}{}{}\
             <backup><duration>4</duration></backup>{}\
             <backup><duration>8</duration></backup>{}",
            note_xml("D", 4, 12, "<staff>1</staff>"),
            note_xml("C", 6, 4, "<staff>1</staff>"),
            note_xml("B", 5, 4, "<staff>1</staff>"),
            note_xml("A", 5, 2, "<staff>1</staff>"),
            note_xml("G", 5, 2, "<staff>1</staff>"),
            note_xml("F", 5, 8, "<staff>1</staff>"),
            note_xml("C", 4, 8, "<staff>2</staff>"),
        );
        let xml = healthy_plus(&corrupted);
        let parsed = parse_musicxml(&xml).expect("parses");

        // D4 and C6 on the downbeat, B5 on beat 2, A5 and the F5/C4
        // halves on beat 3, G5 on the last eighth — the measure ends
        // at one bar.
        assert_eq!(
            starts(&parsed.notes),
            vec![
                0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5, 5.0, 5.5, 6.0, 6.0, 6.5, 7.0,
                7.0, 7.0, 7.25,
            ]
        );
        assert_eq!(parsed.measures.len(), 5);
        assert_eq!(parsed.measures[4].length_q, 3.0);
        // The mistyped halves were cut back: nothing sounds past the
        // barline into the (absent) next measure.
        let f5 = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 77 && note.start_time == 7.0)
            .expect("F5 half");
        assert_eq!(f5.end_time, 7.25, "clamped to the next treble onset");
    }

    #[test]
    fn underfull_meter_bars_keep_their_bar_length_and_shift_later_bars() {
        // Four 4/4 bars; the third walks only three quarters (OMR
        // dropped the last figure). The bar keeps its four-quarter
        // length, the fourth bar starts on the grid, and no transcribed
        // note is stretched across the missing figure.
        let time_44 = "<attributes><divisions>4</divisions><time><beats>4</beats><beat-type>4</beat-type></time></attributes>";
        let full = format!(
            "{}{}{}{}",
            note_xml("C", 5, 4, ""),
            note_xml("D", 5, 4, ""),
            note_xml("E", 5, 4, ""),
            note_xml("F", 5, 4, ""),
        );
        let short = format!(
            "{}{}{}",
            note_xml("G", 4, 4, ""),
            note_xml("A", 4, 4, ""),
            note_xml("B", 4, 4, ""),
        );
        let first = format!("{time_44}{full}");
        let xml = score(&[
            ("1", first.as_str()),
            ("2", full.as_str()),
            ("3", short.as_str()),
            ("4", full.as_str()),
            ("5", full.as_str()),
        ]);
        let parsed = parse_musicxml(&xml).expect("parses");
        assert_eq!(parsed.measures.len(), 5);
        assert_eq!(parsed.measures[2].start_time, 4.0);
        assert_eq!(parsed.measures[2].duration, 2.0, "third bar keeps 4/4");
        assert_eq!(parsed.measures[2].length_q, 4.0);
        assert_eq!(
            parsed.measures[3].start_time, 6.0,
            "later bar shifts with the grid"
        );
        let b4 = parsed
            .notes
            .iter()
            .find(|note| note.pitch == 71)
            .expect("B4");
        assert_eq!(b4.start_time, 5.0);
        assert_eq!(b4.end_time, 5.5, "last note keeps its written eighth");
        let c5 = parsed
            .notes
            .iter()
            .filter(|note| note.pitch == 72)
            .find(|note| note.start_time == 6.0)
            .expect("first note of bar 4");
        assert_eq!(c5.start_time, 6.0);
    }
}
