//! Scroll-vs-alignment cross-check on a real score+recording: for a
//! spread of audio times, prints the measure the scroll map places at
//! the playhead against the measure the *sounding notes* (whose audio
//! windows come from the same alignment) occupy on the strip. When the
//! two disagree, the scroll map's warp lookup is broken and the output
//! says by how much.
//!
//! ```console
//! $ cargo run -p scoreline-sheet --release --example scroll_check -- \
//!     score.pdf recording.mp4 --cache ~/.cache/scoreline/omr
//! ```

use scoreline_core::AlignedTimeline;
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::SheetLayer;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or("usage: scroll_check <pdf> <recording> [--cache <dir>]")?;
    let video = args.next().ok_or("missing <recording>")?;
    let mut cache = None;
    let mut rest = args.collect::<Vec<_>>();
    while let Some(pos) = rest.iter().position(|arg| arg == "--cache") {
        cache = Some(rest.remove(pos + 1).clone());
        rest.remove(pos);
    }

    println!("transcribing…");
    let options = TranscribeOptions {
        cache_dir: cache.map(std::path::PathBuf::from),
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    println!("{} notes, score span {:.1}s", score.notes.len(), score.notes.last().map_or(0.0, |n| n.end_time));

    println!("extracting chroma…");
    let chroma = scoreline_audio_features::extract_chroma_file(&video)?;
    println!("aligning…");
    let aligned = scoreline_alignment::align(&score.notes, &chroma, Default::default())?;
    let timeline: &AlignedTimeline = &aligned.timeline;
    println!(
        "audio {:.1}s, warp {} → {} frames (path {} points)",
        timeline.audio_duration,
        timeline.warp_path.first().copied().map_or(0, |p| p.0),
        timeline.warp_path.last().copied().map_or(0, |p| p.0),
        timeline.warp_path.len(),
    );

    // Warp sanity: monotone in both axes? score coverage? where do the
    // sampled score frames stop?
    let path = &timeline.warp_path;
    let max_score = path.iter().map(|&(s, _)| s).max().unwrap_or(0);
    let max_audio = path.iter().map(|&(_, a)| a).max().unwrap_or(0);
    let mut score_back = 0_usize;
    let mut audio_back = 0_usize;
    for pair in path.windows(2) {
        if pair[1].0 < pair[0].0 {
            score_back += 1;
        }
        if pair[1].1 < pair[0].1 {
            audio_back += 1;
        }
    }
    let distinct_score = {
        let mut frames: Vec<usize> = path.iter().map(|&(s, _)| s).collect();
        frames.sort_unstable();
        frames.dedup();
        frames
    };
    println!(
        "warp: max_score {max_score}, max_audio {max_audio}, backward steps score {score_back}/audio {audio_back}, distinct score frames {} (last {})",
        distinct_score.len(),
        distinct_score.last().copied().unwrap_or(0),
    );
    println!(
        "warp tail: {:?}\nwarp around score 3700: {:?}",
        &path[path.len().saturating_sub(5)..],
        path.iter().find(|&&(s, _)| s == 3700),
    );

    if let (Some(&(first_score, first_audio)), Some(&(last_score, last_audio))) =
        (timeline.warp_path.first(), timeline.warp_path.last())
    {
        println!(
            "warp ends: score frame {last_score} ≈ {:.2}s, audio frame {last_audio} ≈ {:.2}s (start {first_score}/{first_audio})",
            last_score as f64 * timeline.audio_duration
                / timeline.warp_path.iter().map(|&(_, a)| a).max().unwrap_or(1) as f64,
            last_audio as f64 * timeline.audio_duration
                / timeline.warp_path.iter().map(|&(_, a)| a).max().unwrap_or(1) as f64,
        );
    }

    let layer = SheetLayer::build(&score, timeline, score.staves_per_system)?;
    let strip = layer.strip();

    // Knot diagnostics: where the scroll anchors actually landed.
    let knots = layer.scroll_knots();
    println!("\n{} knots; first 3, a middle sample, last 3:", knots.len());
    let middle = knots.len() / 2;
    for knot in knots.iter().take(3).chain(&knots[middle..middle + 3]).chain(&knots[knots.len().saturating_sub(3)..]) {
        println!("  t={:7.2}  x={:7.0}", knot.time, knot.x);
    }
    let gaps: Vec<f64> = knots.windows(2).map(|pair| pair[1].time - pair[0].time).collect();
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for &gap in &gaps {
        min = min.min(gap);
        max = max.max(gap);
    }
    println!("  knot time gaps: min {min:.3}s, max {max:.3}s (last knot t={:.2})", knots.last().map_or(0.0, |k| k.time));

    // Apples-to-apples check: at each sample, the sounding notes' score
    // time picks a box (the one whose score window contains it); the
    // scroll picks a box (the one under the playhead x). The two box
    // indices should never differ by more than the intra-measure skew
    // of the linear knot interpolation (a box or so).
    let box_at_score = |score_time: f64| {
        strip
            .measures
            .iter()
            .position(|box_| score_time < box_.score_end)
            .unwrap_or(strip.measures.len())
    };
    let box_at_x = |x: f64| {
        strip
            .measures
            .iter()
            .position(|box_| x < f64::from(box_.x1))
            .unwrap_or(strip.measures.len())
    };
    let mut worst = 0_usize;
    println!(
        "\n{:>6} {:>8} | {:>14} {:>14} verdict",
        "audio", "strip x", "scroll box", "sounding box"
    );
    for step in 0..=20 {
        let now = timeline.audio_duration * step as f64 / 20.0;
        let x = layer.playhead_x_at(now);
        let scroll_box = box_at_x(x);
        // Judge against the freshest attack: a long note still sounding
        // from two measures back is fine — the playhead tracks measure
        // starts, not every held note.
        let sounding_box = timeline
            .notes
            .iter()
            .rfind(|note| note.audio_start <= now && now < note.audio_end)
            .map(|note| box_at_score(note.score_start));
        let verdict = match sounding_box {
            None => "(rest)".to_string(),
            Some(sounding) => {
                let drift = scroll_box.abs_diff(sounding);
                worst = worst.max(drift);
                if drift <= 1 {
                    "ok".to_string()
                } else {
                    format!("DRIFT {drift} boxes")
                }
            }
        };
        println!(
            "{:6.1} {:8.0} | {:>14} {:>14} {}",
            now,
            x,
            scroll_box,
            sounding_box.map_or("(none)".to_string(), |box_| box_.to_string()),
            verdict,
        );
    }
    println!("\nworst scroll-vs-sounding drift: {worst} boxes");
    Ok(())
}
