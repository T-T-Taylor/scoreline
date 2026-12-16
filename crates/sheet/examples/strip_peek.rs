//! Crops and scales regions of a preview strip PNG for eyeballing —
//! the strips are far too wide to view whole (a 40-page book is
//! ~300,000 strip px). The masks carry ink as ALPHA (the browser
//! tints them), so crops composite over white paper: alpha 255 ->
//! black ink, 0 -> white.
//!
//! Profile mode samples columns and prints where ink exists — with
//! the line mask that reads as the strip's system layout (staff-line
//! runs vs inter-system gaps).
//!
//! Usage: cargo run --release -p scoreline-sheet --example strip_peek -- \
//!            <mask.png> profile
//!        cargo run --release -p scoreline-sheet --example strip_peek -- \
//!            <mask.png> <x> <width> <out.png>
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let input = PathBuf::from(&args[1]);

    let mut reader = image::io::Reader::open(&input).unwrap().with_guessed_format().unwrap();
    reader.no_limits();
    let img = reader.decode().unwrap().to_rgba8();
    let (iw, ih) = (img.width(), img.height());
    let height = ih;

    if args[2] == "profile" {
        let inked_at = |x: u32| -> bool {
            (0..height).step_by(4).any(|y| img.get_pixel(x, y).0[3] > 100)
        };
        let mut runs: Vec<(u32, u32)> = Vec::new();
        let mut run_start: Option<u32> = None;
        for x in (0..iw).step_by(20) {
            let inked = inked_at(x);
            match (inked, run_start) {
                (true, None) => run_start = Some(x),
                (false, Some(start)) => {
                    runs.push((start, x));
                    run_start = None;
                }
                _ => {}
            }
        }
        if let Some(start) = run_start {
            runs.push((start, iw));
        }
        println!("{} inked runs (start, length):", runs.len());
        for (start, end) in runs.iter().take(80) {
            println!("  {} -> {} ({}px)", start, end, end - start);
        }
        return;
    }

    let x: u32 = args[2].parse().unwrap();
    let width: u32 = args[3].parse().unwrap();
    let out = PathBuf::from(&args[4]);

    let width = width.min(iw.saturating_sub(x)).max(1);
    let mut region = image::RgbaImage::new(width, height);
    for y in 0..height {
        for x0 in 0..width {
            let pixel = img.get_pixel(x + x0, y);
            let ink = 255u8.saturating_sub(pixel.0[3]);
            region.put_pixel(x0, y, image::Rgba([ink, ink, ink, 255]));
        }
    }
    let scale = (1400.0 / width as f32).min(1.0); // never upscale: native pixels only
    let out_w = ((width as f32 * scale).round() as u32).max(1);
    let out_h = ((height as f32 * scale).round() as u32).max(1);
    let resized = image::imageops::resize(&region, out_w, out_h, image::imageops::FilterType::Triangle);
    resized.save(&out).unwrap();
    println!("{}: {}x{} -> {} ({}x{})", input.display(), iw, ih, out.display(), width, height);
}
