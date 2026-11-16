//! Dump the printed heads, note spots and measure boxes the strip
//! actually shows in an x range, so on-screen content can be compared
//! with the aligned note list.
//!
//! ```console
//! $ cargo run -p scoreline-cli --example probe_heads -- \
//!     score.pdf recording.wav --cache DIR --x0 11250 --x1 11700
//! ```

use std::path::PathBuf;

use scoreline_audio_features::extract_chroma_file;
use scoreline_pdf_input::{transcribe_score, TranscribeOptions};
use scoreline_sheet::notes_with_printed_durations;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args
        .next()
        .ok_or("usage: probe_heads <pdf> <rec> [--cache DIR] [--x0 X] [--x1 X]")?;
    let recording = args.next().ok_or("recording?")?;
    let (mut cache, mut x0, mut x1) = (None, 0.0_f32, f32::INFINITY);
    let rest: Vec<String> = args.collect();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--x0" => {
                x0 = rest[i + 1].parse()?;
                i += 2;
            }
            "--x1" => {
                x1 = rest[i + 1].parse()?;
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
    let (notes, strip) = notes_with_printed_durations(&score, score.staves_per_system)?;
    let _aligned = scoreline_alignment::align(&notes, &chroma, Default::default())?;

    println!("\nmeasure boxes in {x0}..{x1}:");
    for b in &strip.measures {
        if b.x1 < x0 || b.x0 > x1 {
            continue;
        }
        println!(
            "  box measure {:3} x {:8.1}..{:8.1}  score {:6.3}..{:6.3}",
            b.measure, b.x0, b.x1, b.score_start, b.score_end
        );
    }

    println!("\nnote spots in {x0}..{x1}:");
    let mut spot_count = 0;
    for (index, spot) in strip.notes.iter().enumerate() {
        let Some(s) = spot else { continue };
        if s.x < x0 || s.x > x1 {
            continue;
        }
        spot_count += 1;
        let meta = score.sheet.get(index);
        let (measure, pos, mlen) = meta
            .map(|m| (m.measure, m.position_q, m.measure_len_q))
            .unwrap_or((0, 0.0, 0.0));
        println!(
            "  x={:8.1} y={:6.1}  origin {:?}  measure {:3} pos_q {:4.2}/{:.0}",
            s.x, s.y, s.origin, measure, pos, mlen
        );
    }
    println!("  {spot_count} spots");

    println!("\nprinted heads (strip detections) in {x0}..{x1}:");
    let mut head_count = 0;
    for head in &strip.heads {
        if head.cx < x0 || head.cx > x1 {
            continue;
        }
        head_count += 1;
        let claimed = strip
            .notes
            .iter()
            .flatten()
            .any(|s| (s.x - head.cx).abs() < 6.0 && (s.y - head.cy).abs() < 6.0);
        println!(
            "  head x={:8.1} y={:6.1}  pixels={:4}  claimed={claimed}",
            head.cx,
            head.cy,
            head.pixels.len()
        );
    }
    println!("  {head_count} heads");
    Ok(())
}
