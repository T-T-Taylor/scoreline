//! Prints every note in a Standard MIDI File as Scoreline [`NoteEvent`]s.
//!
//! ```console
//! $ cargo run -p scoreline-midi-input --example print_notes -- path/to/song.mid
//! ```

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: cargo run -p scoreline-midi-input --example print_notes -- <file.mid>")?;

    let parsed = scoreline_midi_input::parse_midi_file(&path)?;

    let timing = match parsed.timing {
        scoreline_midi_input::MidiTiming::Metric { ticks_per_quarter } => {
            format!("{ticks_per_quarter} ticks/quarter (tempo map)")
        }
        scoreline_midi_input::MidiTiming::TimeBased { ticks_per_second } => {
            format!("{ticks_per_second} ticks/second (SMPTE)")
        }
    };
    println!(
        "'{}': {} tracks, {}, {:>2} tempo change(s), duration {:.3}s",
        path,
        count_tracks(&path)?,
        timing,
        parsed.tempo_points.len(),
        parsed.duration,
    );
    println!(
        "{:>9}  {:>9}  {:>4}  {:>4}  {:<7} {:<24} track",
        "start(s)", "end(s)", "len", "vel", "pitch", "instrument"
    );
    for note in &parsed.notes {
        println!(
            "{:>9.3}  {:>9.3}  {:>4.3}  {:>4}  {:<7} {:<24} {}",
            note.start_time,
            note.end_time,
            note.duration(),
            note.velocity,
            scoreline_core::pitch_name(note.pitch),
            note.instrument.as_deref().unwrap_or("-"),
            note.track,
        );
    }
    println!("total: {} note(s)", parsed.notes.len());
    Ok(())
}

/// Track count is implicit in the note list's max track index + 1; reading the
/// SMF header directly would need another `Smf::parse`, so approximate here.
fn count_tracks(path: &str) -> Result<usize, Box<dyn std::error::Error>> {
    let data = std::fs::read(path)?;
    let smf = midly::Smf::parse(&data)?;
    Ok(smf.tracks.len())
}
