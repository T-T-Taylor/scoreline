//! Maps strip x-coordinates back to their source page/system/measure:
//! transcribes the PDF (cache hits make this fast), builds the strip,
//! then prints the measure boxes around a given strip x plus the
//! band → (page, system) mapping. Dumps the offending page's system
//! region for eyeballing.
//!
//! Usage: cargo run --release -p scoreline-sheet --example band_probe -- \
//!            <score.pdf> <omr-cache-dir> <page-dump-dir> <strip-x> [page-first] [page-last]

use scoreline_pdf_input::{default_omr_backend, transcribe_score, TranscribeOptions};
use scoreline_sheet::detect::detect_systems;
use scoreline_sheet::strip::{build_strip_with, StripOptions};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let pdf = PathBuf::from(&args[1]);
    let cache = PathBuf::from(&args[2]);
    let dump_dir = &args[3];
    let target_x: f32 = args[4].parse().unwrap();
    let first: u32 = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(1);
    let last: u32 = args.get(6).and_then(|s| s.parse().ok()).unwrap_or(0);

    let options = TranscribeOptions {
        cache_dir: Some(cache),
        omr: default_omr_backend(),
        ..TranscribeOptions::default()
    };
    eprintln!("transcribing (cache hits expected)…");
    let score = transcribe_score(&pdf, &options).expect("transcribe");
    eprintln!(
        "{} pages, {} notes, staves/system={}",
        score.pages.len(),
        score.notes.len(),
        score.staves_per_system
    );

    let uniform = std::env::var("SCORELINE_NO_WARP").is_err();
    eprintln!("uniform_measures={uniform}");
    let strip = build_strip_with(
        &score,
        score.staves_per_system,
        &StripOptions {
            uniform_measures: uniform,
        },
    )
    .expect("strip");
    eprintln!("strip {}×{}", strip.width, strip.height);
    if let Ok(out) = std::env::var("SCORELINE_STRIP_PNG") {
        image::RgbaImage::from_raw(strip.width, strip.height, strip.rgba.clone())
            .unwrap()
            .save(&out)
            .unwrap();
        eprintln!("saved strip to {out}");
    }

    // Band → x-range from the measure boxes.
    let mut band_span: Vec<(f32, f32)> = Vec::new();
    for box_ in &strip.measures {
        while band_span.len() <= box_.band {
            band_span.push((f32::INFINITY, f32::NEG_INFINITY));
        }
        let span = &mut band_span[box_.band];
        span.0 = span.0.min(box_.x0);
        span.1 = span.1.max(box_.x1);
    }
    // Which band covers the target x?
    let hit: Vec<usize> = band_span
        .iter()
        .enumerate()
        .filter(|(_, (x0, x1))| target_x >= *x0 && target_x <= *x1)
        .map(|(band, _)| band)
        .collect();
    eprintln!("band count {}", band_span.len());
    eprintln!("bands covering x={target_x}: {hit:?}");
    for band in &hit {
        // Neighbouring bands for context.
        for b in band.saturating_sub(1)..=(band + 1).min(band_span.len() - 1) {
            eprintln!("band {b}: x {:.0}..{:.0}", band_span[b].0, band_span[b].1);
        }
        // The measure boxes in the hit band near the target.
        for box_ in strip.measures.iter().filter(|b| b.band == *band) {
            if (box_.x0 - target_x).abs() < 600.0 || (box_.x1 - target_x).abs() < 600.0 {
                println!(
                    "band {band} measure {} x {:.1}..{:.1} score {:.2}..{:.2}",
                    box_.measure, box_.x0, box_.x1, box_.score_start, box_.score_end
                );
            }
        }
    }

    // Band → (page, system): re-detect systems on the dumped page
    // images — same 300 DPI pdfium renders the pipeline uses.
    if last == 0 {
        return;
    }
    let mut cumulative = 0usize;
    for page in first..=last {
        let path = PathBuf::from(format!("{dump_dir}/page-{page}.png"));
        let mut reader = image::io::Reader::open(&path).unwrap().with_guessed_format().unwrap();
        reader.no_limits();
        let rgba = reader.decode().unwrap().to_rgba8();
        let rgba_view = rgba.clone();
        let page_image = scoreline_pdf_input::PageImage {
            width: rgba.width(),
            height: rgba.height(),
            rgba: rgba.into_raw(),
        };
        let systems = detect_systems(&page_image, score.staves_per_system);
        for (system, _) in systems.iter().enumerate() {
            let band = cumulative + system;
            if hit.contains(&band) {
                println!("band {band} = page {page} system {system}");
                let sys = &systems[system];
                let x0 = 0u32;
                let x1 = page_image.width;
                let y0 = sys.band_top.round().max(0.0) as u32;
                let y1 = (sys.band_bottom.round() as u32).min(page_image.height);
                let mut region = image::RgbaImage::new(x1 - x0, y1 - y0);
                for y in y0..y1 {
                    for x in x0..x1 {
                        region.put_pixel(x, y - y0, *rgba_view.get_pixel(x, y));
                    }
                }
                let out = format!("/tmp/opencode/band-{band}-page{page}-sys{system}.png");
                region.save(&out).unwrap();
                eprintln!("saved {out}");
            }
        }
        cumulative += systems.len();
    }
    eprintln!("total systems across pages {first}..={last}: {cumulative}");
}
