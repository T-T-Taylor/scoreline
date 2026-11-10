//! Temp diagnostic: per system, where the lead-in ends and whether
//! the header gets cropped — the decisions Pass 1 makes when tiling
//! the strip.
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::detect;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args.next().expect("pdf");
    let rest = args.collect::<Vec<_>>();
    let cache = rest
        .iter()
        .position(|a| a == "--cache")
        .map(|i| std::path::PathBuf::from(&rest[i + 1]));
    let score = transcribe_score(
        &pdf,
        &TranscribeOptions {
            cache_dir: cache,
            ..TranscribeOptions::default()
        },
    )?;
    let mut band = 0usize;
    for (page, systems) in score.pages.iter().enumerate() {
        let image = systems.image.as_ref().expect("page image");
        let systems = detect::detect_systems(image, score.staves_per_system);
        for (si, system) in systems.iter().enumerate() {
            let boxes = system.measure_boxes();
            let first = boxes.first().copied().unwrap_or((0.0, 0.0));
            let lead = detect::lead_in_end(image, system, first.0, first.1);
            let cut = detect::header_cut(image, system, first.0, first.1);
            let cropped = band > 0 && cut.is_some();
            println!(
                "page {page} system {si} band {band}: box ({:.0},{:.0}) lead {lead:.1} cut {cut:.1?} {} space {:.1}",
                first.0,
                first.1,
                if cropped { "CROPPED" } else { "kept" },
                system.staves[0].space,
            );
            if band > 0 {
                // Dark-column runs across the top staff's ink rows,
                // staff lines excluded — header_cut's exact profile.
                let width = image.width as usize;
                let space = system.staves[0].space;
                let reach = (0.4 * space).round() as usize;
                let top = (system.staves[0].lines[0].round() as i64 - reach as i64)
                    .clamp(0, i64::from(image.height) - 1) as usize;
                let bottom = (system.staves[0].lines[4].round() as i64 + reach as i64)
                    .clamp(0, i64::from(image.height) - 1) as usize;
                let mut is_line = vec![false; bottom - top + 1];
                for line in &system.staves[0].lines {
                    let row = line.round() as i64 - top as i64;
                    for offset in -1..=1 {
                        let row = row + offset;
                        if (0..is_line.len() as i64).contains(&row) {
                            is_line[row as usize] = true;
                        }
                    }
                }
                let is_dark = |x: usize| -> bool {
                    (top..=bottom).any(|y| {
                        !is_line[y - top] && {
                            let index = (y * width + x) * 4;
                            (u16::from(image.rgba[index])
                                + u16::from(image.rgba[index + 1])
                                + u16::from(image.rgba[index + 2]))
                                / 3
                                < 150
                        }
                    })
                };
                let mut runs: Vec<(usize, usize)> = Vec::new();
                for x in 100..500usize {
                    if is_dark(x) {
                        match runs.last_mut() {
                            Some(last) if last.1 + 1 == x => last.1 = x,
                            _ => runs.push((x, x)),
                        }
                    }
                }
                println!("  runs 100..500: {runs:?}");
            }
            band += 1;
        }
    }
    Ok(())
}
