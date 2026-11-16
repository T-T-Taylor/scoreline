//! Print the highlights active at one audio instant with their exact
//! pixel bounds, so a recolored mark can be traced to the spot that
//! owns it.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example probe_pixels -- \
//!     score.pdf timeline.json --at 203.0 [--cache DIR]
//! ```

use std::path::{Path, PathBuf};

use scoreline_core::AlignedTimeline;
use scoreline_pdf_input::{transcribe_score, TranscribeOptions};
use scoreline_sheet::SheetLayer;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args
        .next()
        .ok_or("usage: probe_pixels <pdf> <timeline> --at T")?;
    let timeline_path = args.next().ok_or("timeline?")?;
    let (mut cache, mut at) = (None, f64::NAN);
    let rest: Vec<String> = args.collect();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(&rest[i + 1]));
                i += 2;
            }
            "--at" => {
                at = rest[i + 1].parse()?;
                i += 2;
            }
            other => return Err(format!("unknown arg: {other}").into()),
        }
    }
    let timeline: AlignedTimeline =
        serde_json::from_str(&std::fs::read_to_string(&timeline_path)?)?;
    let score = transcribe_score(
        Path::new(&pdf),
        &TranscribeOptions {
            cache_dir: cache,
            ..TranscribeOptions::default()
        },
    )?;
    let layer = SheetLayer::build(&score, &timeline, score.staves_per_system)?;
    for h in layer.highlights() {
        if !(h.audio_start <= at && h.audio_end > at) {
            continue;
        }
        let (min_x, min_y, max_x, max_y) = h.spot.pixels.iter().copied().fold(
            (i32::MAX, i32::MAX, i32::MIN, i32::MIN),
            |(x0, y0, x1, y1), (x, y)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
        );
        println!(
            "active {:8.3}..{:8.3} spot x={:8.1} y={:6.1} half={:.1}x{:.1} px x {}..{} y {}..{} n={} {:?}",
            h.audio_start,
            h.audio_end,
            h.spot.x,
            h.spot.y,
            h.spot.half_w,
            h.spot.half_h,
            min_x,
            max_x,
            min_y,
            max_y,
            h.spot.pixels.len(),
            h.spot.origin,
        );
    }
    Ok(())
}
