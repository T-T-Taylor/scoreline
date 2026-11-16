//! Print the score-clock notes and measure grid in a window, without
//! running alignment — for reading printed onsets against a probe.
//!
//! ```console
//! $ cargo run -p scoreline-cli --example probe_score -- \
//!     score.pdf --cache DIR --from S --to S
//! ```

use std::path::PathBuf;

use scoreline_pdf_input::{audiveris_command, transcribe_score, OmrBackend, TranscribeOptions};
use scoreline_sheet::notes_with_printed_durations;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args
        .next()
        .ok_or("usage: probe_score <pdf> [--cache DIR] [--from S] [--to S]")?;
    let (mut cache, mut from, mut to) = (None, 0.0_f64, f64::INFINITY);
    let mut omr = OmrBackend::Oemer;
    let rest: Vec<String> = args.collect();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(&rest[i + 1]));
                i += 1;
            }
            "--from" => {
                from = rest[i + 1].parse()?;
                i += 1;
            }
            "--to" => {
                to = rest[i + 1].parse()?;
                i += 1;
            }
            "--omr" => {
                omr = match rest[i + 1].as_str() {
                    "oemer" => OmrBackend::Oemer,
                    "audiveris" => OmrBackend::Audiveris(audiveris_command()),
                    other => return Err(format!("unknown OMR engine: {other}").into()),
                };
                i += 1;
            }
            other => return Err(format!("unknown arg: {other}").into()),
        }
        i += 1;
    }
    let options = TranscribeOptions {
        cache_dir: cache,
        omr,
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    let (notes, _strip) = notes_with_printed_durations(&score, score.staves_per_system)?;

    println!("\nmeasures (score clock):");
    for m in &score.measures {
        if m.start_time < from - 1.0 || m.start_time > to + 1.0 {
            continue;
        }
        println!(
            "  measure {:3}  start {:7.3}s  dur {:6.3}s  len_q {:.2}",
            m.measure, m.start_time, m.duration, m.length_q
        );
    }
    println!("\nnotes with score_start in {from}..{to}:");
    let mut rows: Vec<_> = notes
        .iter()
        .filter(|n| n.start_time >= from && n.start_time <= to)
        .collect();
    rows.sort_by(|a, b| {
        a.start_time
            .partial_cmp(&b.start_time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.pitch.cmp(&b.pitch))
    });
    for n in rows {
        println!(
            "  score {:8.3}..{:.3}  pitch {:3}  trk{}  vel {}",
            n.start_time, n.end_time, n.pitch, n.track, n.velocity
        );
    }
    Ok(())
}
