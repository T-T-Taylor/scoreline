//! Print the *written* (score-clock) spans of aligned notes and the
//! measure grid in an audio-time window, so a stretched or squeezed
//! passage can be read against what the page actually prints.
//!
//! ```console
//! $ cargo run -p scoreline-cli --example probe_written -- \
//!     score.pdf recording.wav --cache DIR --from 72 --to 82
//! ```

use std::path::PathBuf;

use scoreline_audio_features::extract_chroma_file;
use scoreline_pdf_input::{transcribe_score, TranscribeOptions};
use scoreline_sheet::notes_with_printed_durations;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args
        .next()
        .ok_or("usage: probe_written <pdf> <rec> [--cache DIR] [--from S] [--to S]")?;
    let recording = args.next().ok_or("recording?")?;
    let (mut cache, mut from, mut to) = (None, 0.0_f64, f64::INFINITY);
    let rest: Vec<String> = args.collect();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--from" => {
                from = rest[i + 1].parse()?;
                i += 2;
            }
            "--to" => {
                to = rest[i + 1].parse()?;
                i += 2;
            }
            other => return Err(format!("unknown arg: {other}").into()),
        }
    }
    let options = TranscribeOptions {
        cache_dir: cache,
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    println!("extracting chroma…");
    let chroma = extract_chroma_file(&recording)?;
    println!("aligning…");
    let (notes, _strip) = notes_with_printed_durations(&score, score.staves_per_system)?;
    let aligned = scoreline_alignment::align(&notes, &chroma, Default::default())?;

    println!("\nwritten measures (score clock):");
    for m in &score.measures {
        println!(
            "  measure {:3}  start {:7.3}s  dur {:6.3}s  len_q {:.1}",
            m.measure, m.start_time, m.duration, m.length_q
        );
    }

    println!("\nnotes with audio_start in {from}..{to} (written span = score_end - score_start):");
    for note in &aligned.timeline.notes {
        if note.audio_start < from || note.audio_start > to {
            continue;
        }
        println!(
            "  audio {:7.3}s  pitch {:3}  written {:.3}s  score {:7.3}..{:.3}",
            note.audio_start,
            note.pitch,
            note.score_end - note.score_start,
            note.score_start,
            note.score_end,
        );
    }
    Ok(())
}
