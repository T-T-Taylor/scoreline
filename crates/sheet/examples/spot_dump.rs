//! Dumps the strip's note spots for notes sounding in a score-time
//! window — which notes found a head/ink spot and which went without
//! (the "failed to light" chord members), plus the strip-wide
//! spot-loss counters.
//!
//! Usage: cargo run --release -p scoreline-sheet --example spot_dump -- \
//!            <score.pdf> <omr-cache-dir> <score-start> <score-end>

use scoreline_pdf_input::{default_omr_backend, transcribe_score, TranscribeOptions};
use scoreline_sheet::strip::{build_strip_with, StripOptions};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let from: f64 = args[3].parse().unwrap();
    let to: f64 = args[4].parse().unwrap();

    let options = TranscribeOptions {
        cache_dir: Some(PathBuf::from(&args[2])),
        omr: default_omr_backend(),
        ..TranscribeOptions::default()
    };
    eprintln!("transcribing (cache hits expected)…");
    let score = transcribe_score(PathBuf::from(&args[1]), &options).expect("transcribe");
    let strip = build_strip_with(
        &score,
        score.staves_per_system,
        &StripOptions {
            uniform_measures: true,
        },
    )
    .expect("strip");

    eprintln!(
        "strip: notes={} skipped={} inkless={} ink_snapped={}",
        strip.notes.len(),
        strip.skipped_notes,
        strip.inkless_notes,
        strip.ink_snapped
    );
    for (index, note) in score.notes.iter().enumerate() {
        if note.start_time < from || note.start_time > to {
            continue;
        }
        let spot = strip
            .notes
            .get(index)
            .cloned()
            .flatten();
        match spot {
            Some(spot) => println!(
                "note {index} pitch {} score {:.2}..{:.2} -> spot ({:.1}, {:.1}) origin {:?} pixels {}",
                note.pitch,
                note.start_time,
                note.end_time,
                spot.x,
                spot.y,
                spot.origin,
                spot.pixels.len(),
            ),
            None => println!(
                "note {index} pitch {} score {:.2}..{:.2} -> NO SPOT",
                note.pitch, note.start_time, note.end_time,
            ),
        }
    }
}
