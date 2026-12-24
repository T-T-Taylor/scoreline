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
use scoreline_sheet::{NoteSpotOrigin, SheetLayer, notes_with_printed_durations_and_recovery};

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
    let mut score = transcribe_score(&pdf, &options)?;
    println!("extracting chroma…");
    let chroma = extract_chroma_file(&recording)?;
    println!("aligning…");
    let staves_per_system = score.staves_per_system;
    let (notes, strip) = notes_with_printed_durations_and_recovery(
        &mut score,
        staves_per_system,
        &Default::default(),
    )?;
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

    // Replay the candidate merge so a crawl-burst window can be read
    // against the raw inputs: box edges vs note anchors, which groups
    // merged, and which were dropped as non-advancing.
    let bids = from - 1.0;
    let ties = to + 1.0;
    let note_anchors: Vec<(f64, f32)> = layer
        .scroll_anchor_inputs()
        .iter()
        .filter(|k| k.time >= bids && k.time <= ties)
        .map(|k| (k.time, k.x))
        .collect();
    println!("\nmerge replay (window {bids}..{ties}):");
    println!("  raw anchors in window: {}", note_anchors.len());
    for (t, x) in &note_anchors {
        println!("    anchor t={t:.3} x={x:.1}");
    }
    let mut candidates: Vec<(f64, f32, bool)> = Vec::new();
    candidates.extend(
        layer
            .measure_boxes()
            .iter()
            .filter(|b| {
                let t = aligned.timeline.audio_at_score(b.score_start);
                t.map(|t| t >= bids && t <= ties).unwrap_or(false)
            })
            .map(|b| {
                let t = aligned
                    .timeline
                    .audio_at_score(b.score_start)
                    .unwrap_or(b.score_start);
                (t, b.x0, true)
            }),
    );
    candidates.extend(note_anchors.iter().map(|&(t, x)| (t, x, false)));
    candidates.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut last_x = f32::NEG_INFINITY;
    let mut last_x_t = f64::NEG_INFINITY;
    let mut index = 0;
    while index < candidates.len() {
        let window_end = candidates[index].0 + 0.025;
        let mut last_in_group = index;
        while last_in_group + 1 < candidates.len()
            && candidates[last_in_group + 1].0 < window_end
        {
            last_in_group += 1;
        }
        let group = &candidates[index..=last_in_group];
        let advancing: Vec<&(f64, f32, bool)> = group
            .iter()
            .filter(|(_, x, _)| *x > last_x + 0.5)
            .collect();
        let detail: Vec<String> = advancing
            .iter()
            .map(|(t, x, edge)| {
                format!(
                    "{}{x:.1}@{t:.3}",
                    if *edge { "edge " } else { "note " }
                )
            })
            .collect();
        if advancing.is_empty() {
            println!(
                "  group t~{:.3} ({} cands): dropped ({})",
                group[0].0,
                group.len(),
                group
                    .iter()
                    .map(|(t, x, e)| format!(
                        "{}:{x:.0}@{t:.3}",
                        if *e { "e" } else { "n" }
                    ))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            index = last_in_group + 1;
            continue;
        }
        let note_xs: Vec<f32> = advancing
            .iter()
            .filter(|(_, _, edge)| !*edge)
            .map(|(_, x, _)| *x)
            .collect();
        let x = if note_xs.len() >= 2 {
            let mut sorted = note_xs.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let middle = sorted.len() / 2;
            if sorted.len() % 2 == 1 {
                sorted[middle]
            } else {
                (sorted[middle - 1] + sorted[middle]) * 0.5
            }
        } else {
            advancing.iter().map(|(_, x, _)| *x).fold(f32::NEG_INFINITY, f32::max)
        };
        let time = advancing
            .iter()
            .map(|(t, _, _)| *t)
            .fold(f64::NEG_INFINITY, f64::max)
            .max(last_x_t);
        println!(
            "  group t~{:.3}: {} -> knot ({x:.1} @ {time:.3})",
            group[0].0,
            detail.join(" ")
        );
        last_x = x;
        last_x_t = time;
        index = last_in_group + 1;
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