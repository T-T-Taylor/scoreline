//! Eyeballs the sheet-strip pipeline on a real score:
//!
//! ```text
//! cargo run -p scoreline-sheet --example strip_probe -- <score.pdf> [out-dir] [--cache DIR]
//! ```
//!
//! Writes, into `out-dir` (default `/tmp/opencode/sheet-probe`):
//!
//! * `page-NNN-annot.png` — the page with detection markers: red rows
//!   for detected staff lines, green columns for barlines.
//! * `strip.png` — the re-flowed band strip the scroll view scrolls.
//! * `strip-annot.png` — the strip with amber dots at note spots.
//!
//! OMR runs cold unless `--cache <dir>` names a warmed cache. A summary
//! (systems found, barlines per system, skipped notes) prints to stdout.

use std::path::{Path, PathBuf};

use scoreline_core::AlignedTimeline;
use scoreline_pdf_input::{PageImage, TranscribeOptions, transcribe_score};
use scoreline_sheet::{SheetLayer, detect};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let Some(pdf) = args.next() else {
        eprintln!("usage: strip_probe <score.pdf> [out-dir] [--cache DIR]");
        std::process::exit(2);
    };
    let mut out_dir = PathBuf::from("/tmp/opencode/sheet-probe");
    let mut options = TranscribeOptions::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--cache" => {
                options.cache_dir =
                    Some(PathBuf::from(args.next().expect("--cache needs a value")));
            }
            other => out_dir = PathBuf::from(other),
        }
    }
    std::fs::create_dir_all(&out_dir)?;

    println!("transcribing (cold cache = minutes per page)…");
    let score = transcribe_score(&pdf, &options)?;
    println!(
        "{} pages, {} notes, {} measures, score span {:.1}s, {} staves/system",
        score.pages.len(),
        score.notes.len(),
        score.measures.len(),
        score
            .measures
            .last()
            .map_or(0.0, |span| span.start_time + span.duration),
        score.staves_per_system,
    );

    for (page, transcription) in score.pages.iter().enumerate() {
        let image = transcription
            .image
            .as_ref()
            .expect("transcribe_score keeps images");
        let systems = detect::detect_systems(image, score.staves_per_system);
        println!(
            "page {}: {} systems, {} barlines (measures on page: {})",
            page + 1,
            systems.len(),
            systems.iter().map(|system| system.barlines.len()).sum::<usize>(),
            transcription.measures.len(),
        );
        println!(
            "  staff space: {:.1}px",
            systems.first().map_or(0.0, |system| system.staves[0].space),
        );
        // Diagnostic: measure lengths (merged measures show as 2× the
        // mode) and per-system barline x positions (phantom clusters
        // show as pairs a few px apart).
        let mut counts: Vec<(u32, usize)> = Vec::new(); // (length_q×10, count)
        for span in &transcription.measures {
            let key = (span.length_q * 10.0).round() as u32;
            match counts.iter_mut().find(|(length, _)| *length == key) {
                Some((_, count)) => *count += 1,
                None => counts.push((key, 1)),
            }
        }
        counts.sort();
        let histogram: Vec<String> = counts
            .iter()
            .map(|(length, count)| format!("{:.1}q×{}", *length as f32 / 10.0, count))
            .collect();
        println!("  measure lengths: {}", histogram.join(" "));
        for (system_index, system) in systems.iter().enumerate() {
            let xs: Vec<String> = system
                .barlines
                .iter()
                .map(|x| format!("{:.0}", x))
                .collect();
            println!("  system {} barlines: {}", system_index + 1, xs.join(" "));
        }
        let path = annotate_page(image, &systems, page + 1, &out_dir)?;
        println!("wrote {}", path.display());
    }

    // The alignment itself isn't needed to inspect geometry: an empty
    // timeline falls back to a 1:1 scroll map.
    let timeline = AlignedTimeline::new(Vec::new(), 0.0, 44_100, Vec::new());
    let layer = SheetLayer::build(&score, &timeline, score.staves_per_system)?;
    let strip = layer.strip();
    // Temporary diagnostic: first runs' extents.
    for run in strip.measure_runs.iter().take(6) {
        println!("  run measure={} system={} x0={:.0} x1={:.0}", run.measure, run.system, run.x0, run.x1);
    }
    println!(
        "strip: {}×{}, {} measure boxes, {} notes placed ({} skipped), {} highlights mappable",
        strip.width,
        strip.height,
        strip.measures.len(),
        strip.notes.iter().filter(|spot| spot.is_some()).count(),
        strip.skipped_notes,
        layer.highlighted_notes(),
    );

    let strip_image =
        image::RgbaImage::from_raw(strip.width, strip.height, strip.rgba.clone()).expect("strip");
    strip_image.save(out_dir.join("strip.png"))?;
    println!("wrote {}", out_dir.join("strip.png").display());

    let mut annotated = strip_image.clone();
    let width = strip.width as usize;
    for spot in strip.notes.iter().flatten() {
        paint_dot(
            &mut annotated,
            width,
            spot.x.round() as i64,
            spot.y.round() as i64,
            (255, 170, 30),
        );
    }
    annotated.save(out_dir.join("strip-annot.png"))?;
    println!("wrote {}", out_dir.join("strip-annot.png").display());
    Ok(())
}

/// Draws detection markers onto a copy of the page and saves it.
fn annotate_page(
    image: &PageImage,
    systems: &[detect::System],
    page_number: usize,
    out_dir: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let mut rgba = image.rgba.clone();
    let width = image.width as usize;
    for system in systems {
        for staff in &system.staves {
            for line in &staff.lines {
                let y = line.round();
                if (0.0..image.height as f32).contains(&y) {
                    for x in 0..width {
                        paint_dot(
                            &mut rgba,
                            width,
                            x as i64,
                            y as i64,
                            (255, 60, 60),
                        );
                    }
                }
            }
        }
        let y0 = system.band_top.round() as usize;
        let y1 = (system.band_bottom.round() as usize).min(image.height as usize);
        for barline in &system.barlines {
            let x = barline.round();
            if (0.0..image.width as f32).contains(&x) {
                for y in y0..y1 {
                    paint_dot(&mut rgba, width, x as i64, y as i64, (40, 200, 60));
                }
            }
        }
    }
    let path = out_dir.join(format!("page-{page_number:03}-annot.png"));
    image::RgbaImage::from_raw(image.width, image.height, rgba)
        .expect("page pixels")
        .save(&path)?;
    Ok(path)
}

/// Paints a small square centered at (x, y), ignoring out-of-bounds
/// pixels — one pixel is invisible when eyeballing the strip.
fn paint_dot(rgba: &mut [u8], width: usize, x: i64, y: i64, color: (u8, u8, u8)) {
    for dy in -2..=2 {
        for dx in -2..=2 {
            let (px, py) = (x + dx, y + dy);
            if px < 0 || py < 0 {
                continue;
            }
            let (px, py) = (px as usize, py as usize);
            let index = (py * width + px) * 4;
            if index + 3 < rgba.len() {
                rgba[index] = color.0;
                rgba[index + 1] = color.1;
                rgba[index + 2] = color.2;
            }
        }
    }
}
