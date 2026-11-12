//! Temp diagnostic: render a strip region of one measure with marks —
//! a red cross at every prediction-only spot, a green cross at every
//! ink-backed spot. Shows exactly what the matcher sees: the raw band
//! canvas (staff lines included) against where the score predicts
//! noteheads.
//!
//! Usage: strip_view <pdf> --cache <dir> --measures 35,41 [--out <prefix>]

use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::strip::{NoteSpotOrigin, StripOptions, build_strip_with};
use image::{Rgba, RgbaImage};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or("usage: strip_view <pdf> --cache <dir> --measures 35,41")?;
    let rest = args.collect::<Vec<_>>();
    let cache = rest
        .iter()
        .position(|arg| arg == "--cache")
        .map(|pos| rest[pos + 1].clone());
    let wanted: Vec<u32> = rest
        .iter()
        .position(|arg| arg == "--measures")
        .map(|pos| {
            rest[pos + 1]
                .split(',')
                .filter(|m| !m.is_empty())
                .map(|m| m.parse().expect("measure id"))
                .collect()
        })
        .unwrap_or_default();
    let out = rest
        .iter()
        .position(|arg| arg == "--out")
        .map(|pos| rest[pos + 1].clone())
        .unwrap_or_else(|| "/tmp/opencode/strip".into());
    let heads_range: Option<(f32, f32)> = rest.iter().position(|arg| arg == "--heads").map(|pos| {
        let spec = &rest[pos + 1];
        let (lo, hi) = spec.split_once(':').expect("--heads LO:HI");
        (lo.parse().expect("--heads LO"), hi.parse().expect("--heads HI"))
    });
    let raw_range: Option<(u32, u32)> = rest.iter().position(|arg| arg == "--raw").map(|pos| {
        let spec = &rest[pos + 1];
        let (lo, hi) = spec.split_once(':').expect("--raw LO:HI");
        (lo.parse().expect("--raw LO"), hi.parse().expect("--raw HI"))
    });
    let no_uniform = rest.iter().any(|arg| arg == "--no-uniform");

    let options = TranscribeOptions {
        cache_dir: cache.map(std::path::PathBuf::from),
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    let strip = build_strip_with(
        &score,
        score.staves_per_system,
        &StripOptions {
            uniform_measures: !no_uniform,
        },
    )?;

    // Global measure ids: page offset + page-local.
    let mut page_offsets: Vec<u32> = Vec::with_capacity(score.pages.len());
    let mut offset = 0_u32;
    for page in &score.pages {
        page_offsets.push(offset);
        offset += page.measures.len() as u32;
    }

    if rest.iter().any(|arg| arg == "--spans") {
        println!("-- spans (global table) --");
        let mut page = 0_usize;
        for span in &score.measures {
            while page + 1 < page_offsets.len() && span.measure >= page_offsets[page + 1] {
                page += 1;
            }
            let local = span.measure - page_offsets[page];
            println!(
                "  m{:2} (p{}-{}) start {:7.3} dur {:6.3} len_q {:5.2}",
                span.measure, page + 1, local, span.start_time, span.duration, span.length_q,
            );
        }
        println!("-- boxes per band --");
        let mut per_band: Vec<(usize, usize)> = Vec::new();
        for box_ in &strip.measures {
            match per_band.last_mut() {
                Some(last) if last.0 == box_.band => last.1 += 1,
                _ => per_band.push((box_.band, 1)),
            }
        }
        for (band, count) in &per_band {
            println!("  band {}: {} boxes", band, count);
        }
        println!("-- measure runs --");
        for run in &strip.measure_runs {
            println!(
                "  m{:2} sys {} x {:.0}..{:.0}",
                run.measure, run.system, run.x0, run.x1,
            );
        }
        println!("-- boxes --");
        for box_ in &strip.measures {
            println!(
                "  box m{:2} band {:2} x {:.0}..{:.0} score {:6.2}..{:6.2}",
                box_.measure, box_.band, box_.x0, box_.x1, box_.score_start, box_.score_end,
            );
        }
        return Ok(());
    }
    if let Some((lo, hi)) = raw_range {
        // Pristine crop — no crosses — for pixel-level inspection.
        let mut canvas = RgbaImage::from_raw(strip.width, strip.height, strip.rgba.clone())
            .ok_or("strip rgba size mismatch")?;
        let lo = lo.min(strip.width - 2);
        let hi = (hi + 1).min(strip.width);
        let crop = image::imageops::crop(&mut canvas, lo, 0, hi - lo, strip.height).to_image();
        let path = format!("{out}-raw.png");
        crop.save(&path)?;
        println!("raw strip x {lo}..{hi} -> {path} ({}x{})", crop.width(), crop.height());
        return Ok(());
    }

    if let Some((lo, hi)) = heads_range {
        println!("-- heads in strip x {lo:.0}..{hi:.0} --");
        for head in &strip.heads {
            if head.cx < lo || head.cx > hi {
                continue;
            }
            println!(
                "  head x {:8.1} y {:7.1} pixels {:4} kind {:?}",
                head.cx,
                head.cy,
                head.pixels.len(),
                head.kind,
            );
        }
        println!("-- rejected cores in strip x {lo:.0}..{hi:.0} --");
        for core in &strip.rejected_cores {
            if core.cx < lo || core.cx > hi {
                continue;
            }
            println!(
                "  core band {:2} x {:8.1} y {:7.1} size {:3}x{:<3} area {:4} reason {:?}",
                core.band, core.cx, core.cy, core.core_w, core.core_h, core.area, core.reason,
            );
        }
        println!("-- spots in strip x {lo:.0}..{hi:.0} --");
        for (index, (_, meta)) in score.notes.iter().zip(&score.sheet).enumerate() {
            let Some(Some(spot)) = strip.notes.get(index) else {
                continue;
            };
            if spot.x < lo || spot.x > hi {
                continue;
            }
            println!(
                "  note m{} pitch {:3} track {} spot x {:8.1} y {:7.1} {:?} pixels {:4} half {:.1}x{:.1}",
                page_offsets[meta.page as usize] + meta.measure,
                score.notes[index].pitch,
                score.notes[index].track,
                spot.x,
                spot.y,
                spot.origin,
                spot.pixels.len(),
                spot.half_w,
                spot.half_h,
            );
        }
        return Ok(());
    }

    let canvas = RgbaImage::from_raw(strip.width, strip.height, strip.rgba.clone())
        .ok_or("strip rgba size mismatch")?;

    for &m in &wanted {
        // Contiguous (band, x-run) regions for this measure: merge its
        // boxes while they stay in one band.
        let boxes: Vec<_> = strip
            .measures
            .iter()
            .filter(|box_| box_.measure == m)
            .collect();
        if boxes.is_empty() {
            println!("measure {}: no boxes", m);
            continue;
        }
        let mut regions: Vec<(usize, f32, f32)> = Vec::new();
        for box_ in &boxes {
            match regions.last_mut() {
                Some((band, _, x1)) if *band == box_.band && *x1 >= box_.x0 - 1.0 => {
                    *x1 = x1.max(box_.x1);
                }
                _ => regions.push((box_.band, box_.x0, box_.x1)),
            }
        }

        for (part, &(band, x0, x1)) in regions.iter().enumerate() {
            let lo = (x0 - 90.0).max(0.0).floor() as u32;
            let hi = (x1 + 90.0).min(strip.width as f32 - 1.0).ceil() as u32;
            let mut view = canvas.clone();
            // Crosses for every note of this measure in this x range.
            for (index, (_, meta)) in score.notes.iter().zip(&score.sheet).enumerate() {
                if page_offsets[meta.page as usize] + meta.measure != m {
                    continue;
                }
                let Some(Some(spot)) = strip.notes.get(index) else {
                    continue;
                };
                if spot.x < lo as f32 || spot.x > hi as f32 {
                    continue;
                }
                let color = if spot.origin == NoteSpotOrigin::Prediction {
                    Rgba([255, 0, 90, 255])
                } else if spot.origin == NoteSpotOrigin::ProvenInk {
                    Rgba([255, 140, 0, 255])
                } else {
                    Rgba([0, 170, 0, 255])
                };
                draw_cross(
                    &mut view,
                    spot.x.round() as i64,
                    spot.y.round() as i64,
                    12,
                    color,
                );
            }
            let crop = image::imageops::crop(&mut view, lo, 0, hi - lo, strip.height).to_image();
            let path = format!("{}-m{}-{}.png", out, m, part);
            crop.save(&path)?;
            println!(
                "measure {} part {} band {} strip x {:.0}..{:.0} -> {} ({}x{})",
                m,
                part,
                band,
                x0,
                x1,
                path,
                hi - lo,
                strip.height,
            );
        }
    }
    Ok(())
}

fn draw_cross(canvas: &mut RgbaImage, x: i64, y: i64, r: i64, color: Rgba<u8>) {
    let (w, h) = (canvas.width() as i64, canvas.height() as i64);
    for d in -r..=r {
        for (px, py) in [(x + d, y), (x, y + d)] {
            if px >= 0 && px < w && py >= 0 && py < h {
                canvas.put_pixel(px as u32, py as u32, color);
            }
        }
    }
}
