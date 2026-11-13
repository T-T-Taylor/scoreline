//! Anchor audit: for every matched highlight, how far (in strip px)
//! its printed head sits from the playhead at the moment it sounds.
//!
//! Positive means the head is right of the playhead when it lights
//! (the playhead trails); negative means the head is left of the
//! playhead (the light appears *behind* — the playhead already
//! raced past, which viewers read as skipped notes). Prints the worst
//! displacements, the count within ±small bands, plus the scroll
//! knot curve around the requested audio window.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example anchor_audit -- \
//!     score.pdf recording.mp4 [--cache DIR] [--from SEC --to SEC] [--worst N]
//! ```

use std::path::PathBuf;

use scoreline_audio_features::extract_chroma_file;
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::{NoteSpotOrigin, SheetLayer, notes_with_printed_durations};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: anchor_audit <score.pdf> <recording> [--cache DIR] \
                 [--from SEC] [--to SEC] [--worst N]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let recording = args.next().ok_or(usage)?;

    let mut cache: Option<PathBuf> = None;
    let mut from = 0.0_f64;
    let mut to = f64::INFINITY;
    let mut worst = 12_usize;
    let rest = args.collect::<Vec<_>>();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(rest.get(i + 1).ok_or("--cache needs a value")?));
                i += 1;
            }
            "--from" => {
                from = rest.get(i + 1).ok_or("--from needs a value")?.parse()?;
                i += 1;
            }
            "--to" => {
                to = rest.get(i + 1).ok_or("--to needs a value")?.parse()?;
                i += 1;
            }
            "--worst" => {
                worst = rest.get(i + 1).ok_or("--worst needs a value")?.parse()?;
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
    println!("extracting chroma…");
    let chroma = extract_chroma_file(&recording)?;
    println!("aligning…");
    let (notes, strip) = notes_with_printed_durations(&score, score.staves_per_system)?;
    let aligned = scoreline_alignment::align(&notes, &chroma, Default::default())?;
    let layer = SheetLayer::build_with_strip(&score, &aligned.timeline, strip)?;

    // Worst offsets within the window.
    let mut rows: Vec<(f64, u16, f64, f64, &'static str)> = Vec::new();
    for highlight in layer.highlights() {
        if highlight.audio_start < from || highlight.audio_start > to {
            continue;
        }
        let playhead = layer.playhead_x_at(highlight.audio_start) as f32;
        let disp = highlight.spot.x - playhead; // + = head right of playhead
        rows.push((
            highlight.audio_start,
            highlight.spot.track,
            disp.into(),
            highlight.spot.x.into(),
            origin_name(highlight.spot.origin),
        ));
    }
    rows.sort_by(|a, b| a.2.abs().partial_cmp(&b.2.abs()).unwrap_or(std::cmp::Ordering::Equal));
    println!("\naudio_start  track  spot_x   disp_px   origin");
    for (t, trk, disp, x, origin) in rows.iter().take(worst) {
        println!(
            "  {t:8.3}s  trk{trk}  {x:9.1}  {disp:+8.1}  {origin}"
        );
    }
    let behind = rows.iter().filter(|row| row.2 < -60.0).count();
    let trailing = rows.iter().filter(|row| row.2 > 60.0).count();
    let total = rows.len();
    println!(
        "window {from}..{to}: {total} lit onsets; |disp|>60px: {behind} behind, {trailing} trailing"
    );

    // The knot curve (times + strip x) so outliers can be read against
    // the anchors.
    println!("\nknots (time, x):");
    for knot in layer.scroll_knots() {
        if knot.time >= from - 2.0 && knot.time <= to + 2.0 {
            println!("  knot t={:.3}s x={:.1}", knot.time, knot.x);
        }
    }
    Ok(())
}

fn origin_name(origin: NoteSpotOrigin) -> &'static str {
    match origin {
        NoteSpotOrigin::HeadInk => "HeadInk",
        NoteSpotOrigin::SnappedInk => "SnappedInk",
        NoteSpotOrigin::ChordInk => "ChordInk",
        NoteSpotOrigin::ProvenInk => "ProvenInk",
        NoteSpotOrigin::Prediction => "Prediction",
    }
}