//! Scroll probe: rebuild the sheet layer from a dumped timeline and
//! print the playhead's strip position and velocity per rendered frame,
//! plus the scroll anchors and highlight windows, in a time window.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example scroll_probe -- \
//!     score.pdf /tmp/opencode/layer.timeline.json --from 72 --to 80 \
//!     [--cache DIR] [--fps 30]
//! ```

use std::path::{Path, PathBuf};

use scoreline_core::AlignedTimeline;
use scoreline_pdf_input::{audiveris_command, transcribe_score, OmrBackend, TranscribeOptions};
use scoreline_sheet::SheetLayer;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: scroll_probe <score.pdf> <timeline.json> --from S --to S \
                 [--cache DIR] [--fps N]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let timeline_path = args.next().ok_or(usage)?;
    let mut cache: Option<PathBuf> = None;
    let mut from = 0.0_f64;
    let mut to = f64::INFINITY;
    let mut fps = 30.0_f64;
    let mut dump_knots = false;
    let mut dump_dark_heads = false;
    let mut dump_boxes = false;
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
            "--fps" => {
                fps = rest[i + 1].parse()?;
                i += 1;
            }
            "--dump-knots" => dump_knots = true,
            "--dark-heads" => dump_dark_heads = true,
            "--dump-boxes" => dump_boxes = true,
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
    if !fps.is_finite() || fps <= 0.0 {
        return Err("--fps must be positive".into());
    }

    let text = std::fs::read_to_string(&timeline_path)?;
    let timeline: AlignedTimeline = serde_json::from_str(&text)?;
    let options = TranscribeOptions {
        cache_dir: cache,
        omr,
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(Path::new(&pdf), &options)?;
    let layer = SheetLayer::build(&score, &timeline, score.staves_per_system)?;

    if dump_knots {
        for knot in layer.scroll_knots() {
            println!("{:.6} {:.3}", knot.time, knot.x);
        }
        return Ok(());
    }

    if dump_boxes {
        for b in &layer.strip().measures {
            println!(
                "measure {} band {} x {:.1}..{:.1} score {:.3}..{:.3}",
                b.measure, b.band, b.x0, b.x1, b.score_start, b.score_end
            );
        }
        for run in &layer.strip().measure_runs {
            if run.x1 > 29000.0 {
                println!(
                    "run measure {} system {} x {:.1}..{:.1}",
                    run.measure, run.system, run.x0, run.x1
                );
            }
        }
        return Ok(());
    }

    if dump_dark_heads {
        // Every detection-grade printed head should own a light; a head
        // with no highlight at its column is a note that never lit (or a
        // non-note false positive worth inspecting).
        let highlights = layer.highlights();
        let lit_pixels: std::collections::HashSet<(i32, i32)> = highlights
            .iter()
            .flat_map(|highlight| highlight.spot.pixels.iter().copied())
            .collect();
        let mut dark = 0;
        for head in &layer.strip().heads {
            let lit = highlights
                .iter()
                .any(|highlight| (highlight.spot.x - head.cx).abs() <= 2.5)
                || head.pixels.iter().any(|pixel| lit_pixels.contains(pixel));
            if !lit {
                dark += 1;
                println!(
                    "dark head x={:.1} y={:.1} matched={} pixels={}",
                    head.cx,
                    head.cy,
                    head.matched,
                    head.pixels.len()
                );
            }
        }
        println!("{} heads, {} dark", layer.strip().heads.len(), dark);
        return Ok(());
    }

    println!("anchors (time, strip x) in {from}..{to}:");
    for knot in layer.scroll_knots() {
        if knot.time >= from - 0.5 && knot.time <= to + 0.5 {
            println!("  {:9.3}s  x={:9.1}", knot.time, knot.x);
        }
    }

    println!("\nhighlights (audio window, spot x, track) in {from}..{to}:");
    for h in layer.highlights() {
        if h.audio_end >= from && h.audio_start <= to {
            println!(
                "  {:9.3}..{:9.3}  x={:9.1}  trk{}",
                h.audio_start, h.audio_end, h.spot.x, h.spot.track
            );
        }
    }

    println!("\nframe  time        x      velocity(px/s)");
    let frames = ((to - from) * fps).round().max(1.0) as usize;
    let dt = (to - from) / frames as f64;
    let mut prev: Option<(f64, f64)> = None;
    for frame in 0..=frames {
        let t = from + frame as f64 * dt;
        let x = layer.playhead_x_at(t);
        let v = prev.map_or(0.0, |(pt, px)| (x - px) / (t - pt));
        println!("  {frame:4}  {t:9.3}  {x:8.1}  {v:10.0}");
        prev = Some((t, x));
    }
    Ok(())
}
