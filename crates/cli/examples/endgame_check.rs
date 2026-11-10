//! Endgame diagnostic: does the playhead reach a note's ink while the
//! note still sounds? A note whose audio window closes before the
//! playhead crosses its spot passes the playhead *dark* — the viewer
//! reads it as a skipped note even though the pixel audit called it
//! lit (it lit somewhere right of the playhead, seconds earlier).
//!
//! Prints, for every highlight in a late-audio range: when it sounds,
//! when the scroll map's playhead arrives at its spot, and the lag
//! between the two — plus totals: notes dark at the playhead, notes
//! the playhead never reaches before the video ends.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example endgame_check -- \
//!     score.pdf recording.mp4 [--cache DIR] [--from SEC] [--report N]
//! ```

use std::path::PathBuf;

use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::{NoteSpotOrigin, SheetLayer};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: endgame_check <score.pdf> <recording.mp4> [--cache DIR] \
                 [--from SEC] [--score-from SEC] [--report N]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let recording = args.next().ok_or(usage)?;

    let mut cache: Option<PathBuf> = None;
    let mut from = 150.0_f64;
    let mut score_from = 108.0_f64;
    let mut report = 40_usize;
    let rest = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(
                    rest.get(index + 1).ok_or("--cache needs a value")?,
                ));
                index += 1;
            }
            "--from" => {
                from = rest.get(index + 1).ok_or("--from needs a value")?.parse()?;
                index += 1;
            }
            "--score-from" => {
                score_from = rest
                    .get(index + 1)
                    .ok_or("--score-from needs a value")?
                    .parse()?;
                index += 1;
            }
            "--report" => {
                report = rest.get(index + 1).ok_or("--report needs a value")?.parse()?;
                index += 1;
            }
            other => return Err(format!("unknown flag: {other}").into()),
        }
        index += 1;
    }

    let options = TranscribeOptions {
        cache_dir: cache,
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    println!("extracting chroma…");
    let chroma = scoreline_audio_features::extract_chroma_file(&recording)?;
    let audio_end = chroma.audio_duration;
    println!("aligning…");
    let (notes, strip) =
        scoreline_sheet::notes_with_printed_durations(&score, score.staves_per_system)?;
    let aligned = scoreline_alignment::align(&notes, &chroma, Default::default())?;
    let layer = SheetLayer::build_with_strip(&score, &aligned.timeline, strip)?;

    // Per-note alignment facts for the tail: every score note in the
    // score range, where the DTW put it, and how confident.
    println!();
    println!(
        "  {:>8} {:>8} {:>4} {:>4} {:>6} {:>8} {:>8}",
        "score", "audio", "pit", "trk", "conf", "spot_x", "origin"
    );
    for note in &aligned.timeline.notes {
        if note.score_start < score_from {
            continue;
        }
        println!(
            "  {:>8.2} {:>8.2} {:>4} {:>4} {:>6.2}",
            note.score_start, note.audio_start, note.pitch, note.track, note.confidence
        );
    }
    let _ = layer;

    // Audio time when the playhead reaches strip x — the scroll knots
    // inverted piecewise-linearly (x advances monotonically with t).
    let knots: Vec<(f64, f64)> = layer
        .scroll_knots()
        .iter()
        .map(|knot| (knot.time, f64::from(knot.x)))
        .collect();
    let arrival = |x: f32| -> f64 {
        let x = f64::from(x);
        if x <= knots[0].1 {
            return knots[0].0;
        }
        for pair in knots.windows(2) {
            let (t0, x0) = pair[0];
            let (t1, x1) = pair[1];
            if x <= x1 {
                let f = (x - x0) / (x1 - x0).max(1e-9);
                return t0 + f * (t1 - t0);
            }
        }
        knots.last().map_or(f64::INFINITY, |k| k.0)
    };

    // One row per note (a chord's notes share audio times but sit at
    // distinct spots — each gets its own arrival).
    struct Row {
        audio_start: f64,
        audio_end: f64,
        x: f32,
        origin: NoteSpotOrigin,
    }
    let mut rows: Vec<Row> = layer
        .highlights()
        .iter()
        .filter(|h| h.audio_start >= from)
        .map(|h| Row {
            audio_start: h.audio_start,
            audio_end: h.audio_end,
            x: h.spot.x,
            origin: h.spot.origin,
        })
        .collect();
    rows.sort_by(|a, b| a.audio_start.total_cmp(&b.audio_start));

    let mut dark_at_playhead = 0_usize;
    let mut never_reached = 0_usize;
    let mut lit_at_playhead = 0_usize;
    let mut worst: Vec<(f64, &Row)> = Vec::new();
    for row in &rows {
        let arrive = arrival(row.x);
        if arrive >= audio_end {
            never_reached += 1;
        } else if arrive > row.audio_end {
            dark_at_playhead += 1;
        } else {
            lit_at_playhead += 1;
        }
        let lag = arrive - row.audio_start;
        worst.push((lag, row));
    }
    worst.sort_by(|a, b| b.0.total_cmp(&a.0));

    println!();
    println!(
        "notes sounding at/after {from:.0}s: {} | lit while playhead crosses: {} | \
         dark at crossing: {} | playhead never reaches before video end: {}",
        rows.len(),
        lit_at_playhead,
        dark_at_playhead,
        never_reached
    );
    println!();
    println!(
        "  {:>9} {:>9} {:>9} {:>9} {:>8}  origin",
        "sound", "ends", "arrive", "lag_s", "x"
    );
    for (lag, row) in worst.iter().take(report) {
        println!(
            "  {:>9.2} {:>9.2} {:>9.2} {:>+9.2} {:>8.0}  {:?}{}",
            row.audio_start,
            row.audio_end,
            arrival(row.x),
            lag,
            row.x,
            row.origin,
            if arrival(row.x) > row.audio_end {
                "  DARK AT PLAYHEAD"
            } else {
                ""
            }
        );
    }
    if worst.len() > report {
        println!("  … and {} more", worst.len() - report);
    }
    Ok(())
}
