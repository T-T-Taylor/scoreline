//! Aligns a MIDI score to a recording and reports the result.
//!
//! ```console
//! $ cargo run -p scoreline-alignment --example align_report -- song.mid recording.wav
//! ```

use scoreline_core::pitch_name;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let midi_path = args
        .next()
        .ok_or("usage: align_report <song.mid> <recording.(wav|mp3|flac|m4a)>")?;
    let audio_path = args.next().ok_or("missing <recording.(wav|mp3|…)>")?;

    let parsed = scoreline_midi_input::parse_midi_file(&midi_path)?;
    println!(
        "'{midi_path}': {} notes, score length {:.3}s",
        parsed.notes.len(),
        parsed.duration
    );

    let chroma = scoreline_audio_features::extract_chroma_file(&audio_path)?;
    println!(
        "'{audio_path}': {} Hz, {:.3}s, {} chroma frames @ {:.2}ms",
        chroma.sample_rate,
        chroma.audio_duration,
        chroma.frame_count(),
        chroma.hop_time * 1000.0
    );

    let result = scoreline_alignment::align(&parsed.notes, &chroma, Default::default())?;

    println!(
        "overall confidence {:.2} (mean path cost {:.3})",
        result.overall_confidence(),
        result.mean_path_cost
    );
    if result.overall_confidence() < 0.5 {
        println!("NOTE: below 0.5 — check that audio and score are the same song/piece");
    }

    println!(
        " stem  pitch   score(s)  audio(s)  scoreΔms  conf"
    );
    for note in &result.timeline.notes {
        // How far the performance moved the note: audio minus score time, in ms.
        let shift = (note.audio_start - note.score_start) * 1000.0;
        println!(
            "  {:>3}  {:<4}  {:>8.2}  {:>8.2}  {:>8.1}  {:.2}",
            note.track,
            pitch_name(note.pitch),
            note.score_start,
            note.audio_start,
            shift,
            note.confidence
        );
    }

    Ok(())
}
