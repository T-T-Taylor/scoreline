//! Spot-coverage audit: builds the strip exactly as an export would,
//! marks every note's recolor anchor with a cross, and writes the
//! strip (or a crop of it) as a PNG. Blink inspection for the
//! highlight pass: every cross should sit on a notehead — crosses on
//! beams, staff lines, or paper are mis-anchored spots; noteheads
//! without crosses are missed notes.
//!
//! ```console
//! $ cargo run -p scoreline-sheet --release --example spot_dump -- \
//!     score.pdf --cache ~/.cache/scoreline/omr [--x0 N --x1 N]
//! ```

use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::strip::build_strip;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or("usage: spot_dump <pdf> [--cache <dir>] [--x0 N --x1 N] [--out file.png]")?;
    let mut cache = None;
    let mut crop = None;
    let mut out = "spot_dump.png".to_string();
    let mut rest = args.collect::<Vec<_>>();
    while let Some(pos) = rest.iter().position(|arg| arg == "--cache") {
        cache = Some(rest.remove(pos + 1).clone());
        rest.remove(pos);
    }
    while let Some(pos) = rest.iter().position(|arg| arg == "--x0") {
        let x0: u32 = rest.remove(pos + 1).parse()?;
        rest.remove(pos);
        let x1_pos = rest
            .iter()
            .position(|arg| arg == "--x1")
            .expect("--x0 pairs with --x1");
        let x1: u32 = rest.remove(x1_pos + 1).parse()?;
        rest.remove(x1_pos);
        crop = Some((x0, x1));
    }
    while let Some(pos) = rest.iter().position(|arg| arg == "--out") {
        out = rest.remove(pos + 1).clone();
        rest.remove(pos);
    }
    let mut list_measures = None;
    while let Some(pos) = rest.iter().position(|arg| arg == "--measures") {
        let first: u32 = rest.remove(pos + 1).parse()?;
        rest.remove(pos);
        let to_pos = rest
            .iter()
            .position(|arg| arg == "--to")
            .expect("--measures pairs with --to");
        let last: u32 = rest.remove(to_pos + 1).parse()?;
        rest.remove(to_pos);
        list_measures = Some((first, last));
    }

    println!("transcribing…");
    let score = transcribe_score(&pdf, &TranscribeOptions {
        cache_dir: cache.map(std::path::PathBuf::from),
        ..TranscribeOptions::default()
    })?;
    println!("building strip…");
    let strip = build_strip(&score, score.staves_per_system)?;

    println!(
        "{} spots: {} placed, {} snapped to ink, {} kept the prediction",
        strip.notes.len(),
        strip.notes.iter().flatten().count(),
        strip.ink_snapped,
        strip.inkless_notes
    );
    if let Some((first, last)) = list_measures {
        for run in &strip.measure_runs {
            if run.measure >= first && run.measure <= last {
                let spots: Vec<String> = strip
                    .notes
                    .iter()
                    .flatten()
                    .filter(|spot| spot.x >= run.x0 && spot.x <= run.x1)
                    .map(|spot| format!("({:.0},{:.0})", spot.x, spot.y))
                    .collect();
                println!(
                    "measure {}: x {:.0}..{:.0}, {} spots: {}",
                    run.measure,
                    run.x0,
                    run.x1,
                    spots.len(),
                    spots.join(" ")
                );
            }
        }
    }

    // Paint the strip back into an image and mark every spot.
    let mut image = image::RgbaImage::from_pixel(
        strip.width,
        strip.height,
        image::Rgba([255, 255, 255, 255]),
    );
    for (index, pixel) in strip.rgba.as_chunks::<4>().0.iter().enumerate() {
        image.put_pixel(
            (index % strip.width as usize) as u32,
            (index / strip.width as usize) as u32,
            image::Rgba([pixel[0], pixel[1], pixel[2], 255]),
        );
    }
    for (index, spot) in strip.notes.iter().enumerate() {
        let Some(spot) = spot else { continue };
        // Chosen to read on both paper and black ink (a dark cross on
        // a black notehead is invisible, which defeats the audit).
        let color = if index % 2 == 0 {
            image::Rgba([255, 140, 0, 255]) // orange: even notes
        } else {
            image::Rgba([255, 0, 255, 255]) // magenta: odd notes
        };
        let cx = spot.x.round() as i64;
        let cy = spot.y.round() as i64;
        for (dx, dy) in [(-6, 0), (-3, 0), (3, 0), (6, 0), (0, -6), (0, -3), (0, 3), (0, 6)] {
            let x = cx + dx;
            let y = cy + dy;
            if x >= 0 && y >= 0 && x < strip.width as i64 && y < strip.height as i64 {
                image.put_pixel(x as u32, y as u32, color);
            }
        }
    }

    // Detected noteheads: cyan crosses at each head's centre. A
    // notehead without a cyan cross went undetected; a cross on
    // non-note ink sits on ink the score never claimed. (The head's
    // object bbox is usually head+stem or a whole beamed group — its
    // corners say nothing about the head's own position.)
    println!(
        "detected noteheads: {} ({} filled / {} hollow)",
        strip.heads.len(),
        strip
            .heads
            .iter()
            .filter(|head| head.kind == scoreline_sheet::HeadKind::Filled)
            .count(),
        strip
            .heads
            .iter()
            .filter(|head| head.kind == scoreline_sheet::HeadKind::Hollow)
            .count()
    );
    for head in &strip.heads {
        let cx = head.cx.round() as i64;
        let cy = head.cy.round() as i64;
        for (dx, dy) in [(-6, 0), (-3, 0), (3, 0), (6, 0), (0, -6), (0, -3), (0, 3), (0, 6)] {
            let x = cx + dx;
            let y = cy + dy;
            if x >= 0 && y >= 0 && x < strip.width as i64 && y < strip.height as i64 {
                image.put_pixel(x as u32, y as u32, image::Rgba([0, 220, 220, 255]));
            }
        }
    }

    let image = match crop {
        Some((x0, x1)) => {
            let width = (x1 - x0).min(strip.width.saturating_sub(x0));
            image::imageops::crop(&mut image, x0, 0, width, strip.height).to_image()
        }
        None => image,
    };
    image.save_with_format(&out, image::ImageFormat::Png)?;
    println!("wrote {out} ({}×{})", image.width(), image.height());
    Ok(())
}
