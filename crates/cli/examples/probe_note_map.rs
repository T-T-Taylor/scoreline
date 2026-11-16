//! Print note placement metadata and measure/run mapping around a score
//! time window, for diagnosing scroll-map anomalies.

use std::path::PathBuf;

use scoreline_pdf_input::{transcribe_score, TranscribeOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args
        .next()
        .ok_or("usage: probe_note_map <pdf> [--cache DIR] [--from S] [--to S]")?;
    let (mut cache, mut from, mut to) = (None, 70.0_f64, 78.0_f64);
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
            other => return Err(format!("unknown arg: {other}").into()),
        }
        i += 1;
    }
    let options = TranscribeOptions {
        cache_dir: cache,
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    println!("staves_per_system={}", score.staves_per_system);
    let mut offset = 0;
    for (p, page) in score.pages.iter().enumerate() {
        println!(
            "page {p}: spans={} notes={} global_span_offset={}",
            page.measures.len(),
            page.notes.len(),
            offset
        );
        offset += page.measures.len();
    }
    println!("global measures: {}", score.measures.len());
    for (i, span) in score.measures.iter().enumerate() {
        if 68.0 <= span.start_time && span.start_time <= 78.0 {
            println!(
                "  global span {i}: measure={} start={:.3} dur={:.3} len_q={}",
                span.measure, span.start_time, span.duration, span.length_q
            );
        }
    }
    let (notes, strip) =
        scoreline_sheet::notes_with_printed_durations(&score, score.staves_per_system)?;
    println!("\nstrip boxes in 17000..19200:");
    for b in &strip.measures {
        if 17000.0 <= b.x0 && b.x0 <= 19200.0 {
            println!(
                "  box measure={} x={:.1}..{:.1} score={:.3}..{:.3} band={}",
                b.measure, b.x0, b.x1, b.score_start, b.score_end, b.band
            );
        }
    }
    println!("\nruns in 17000..19200:");
    for r in &strip.measure_runs {
        if 17000.0 <= r.x0 && r.x0 <= 19200.0 {
            println!(
                "  run measure={} system={} x={:.1}..{:.1}",
                r.measure, r.system, r.x0, r.x1
            );
        }
    }
    println!("\nnotes with score_start in {from}..{to}:");
    for (index, note) in notes.iter().enumerate() {
        if from <= note.start_time && note.start_time <= to {
            let meta = score.sheet.get(index);
            let spot = strip.notes.get(index).and_then(|s| s.clone());
            print!(
                "  note score {:.3}..{:.3} p{} trk{}",
                note.start_time, note.end_time, note.pitch, note.track
            );
            if let Some(m) = meta {
                print!(
                    " page={} measure={} pos_q={:.2}/{:.0} staff={}",
                    m.page, m.measure, m.position_q, m.measure_len_q, m.staff
                );
            }
            if let Some(s) = spot {
                print!(" -> x={:.1} y={:.1} {:?}", s.x, s.y, s.origin);
            } else {
                print!(" -> no spot");
            }
            println!();
        }
    }
    Ok(())
}
