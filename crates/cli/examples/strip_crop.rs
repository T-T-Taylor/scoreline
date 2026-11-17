//! Strips crops of the built sheet as PNGs — inspect printed ink
//! directly (measure widths, note shapes) without the compositor.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example strip_crop -- \
//!     score.pdf recording.mp4 [--cache DIR] [--dir DIR]
//! ```

use std::path::PathBuf;

use scoreline_pdf_input::{audiveris_command, transcribe_score, OmrBackend, TranscribeOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: strip_crop <score.pdf> <recording> [--cache DIR] [--dir DIR]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let _recording = args.next().ok_or(usage)?;

    let mut cache: Option<PathBuf> = None;
    let mut dir = PathBuf::from("/tmp/opencode/strip");
    let mut omr = OmrBackend::Oemer;
    let rest = args.collect::<Vec<_>>();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(
                    rest.get(i + 1).ok_or("--cache needs a value")?,
                ));
                i += 1;
            }
            "--dir" => {
                dir = PathBuf::from(rest.get(i + 1).ok_or("--dir needs a value")?);
                i += 1;
            }
            "--omr" => {
                omr = match rest.get(i + 1).map(String::as_str) {
                    Some("oemer") => OmrBackend::Oemer,
                    Some("audiveris") => OmrBackend::Audiveris(audiveris_command()),
                    other => {
                        return Err(format!("--omr wants oemer or audiveris, got {other:?}").into())
                    }
                };
                i += 1;
            }
            other => return Err(format!("unknown arg: {other}").into()),
        }
        i += 1;
    }
    std::fs::create_dir_all(&dir)?;

    let options = TranscribeOptions {
        cache_dir: cache,
        omr,
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    println!("building strip (no audio needed)…");
    let (notes, strip) =
        scoreline_sheet::notes_with_printed_durations(&score, score.staves_per_system)?;

    // Dump the whole strip (may be huge) plus windowed crops around
    // the problem ranges.
    let (w, h) = (strip.width as usize, strip.height as usize);
    let save = |x0: i64, x1: i64, name: &str| -> Result<(), Box<dyn std::error::Error>> {
        let x0 = x0.max(0) as usize;
        let x1 = (x1 as usize).min(w);
        if x0 >= x1 {
            return Ok(());
        }
        let mut out = image::RgbaImage::new((x1 - x0) as u32, h as u32);
        for y in 0..h {
            for x in x0..x1 {
                let i = (y * w + x) * 4;
                out.put_pixel(
                    (x - x0) as u32,
                    y as u32,
                    image::Rgba([strip.rgba[i], strip.rgba[i + 1], strip.rgba[i + 2], 255]),
                );
            }
        }
        out.save(dir.join(name))?;
        Ok(())
    };

    // Measure boxes to print as annotations around M50/M51.
    println!("measure boxes near the end:");
    for box_ in &strip.measures {
        if box_.measure >= 45 {
            println!(
                "  box measure={} x={:.1}..{:.1} score={:.3}..{:.3} band={}",
                box_.measure, box_.x0, box_.x1, box_.score_start, box_.score_end, box_.band
            );
        }
    }

    // Note spots near M50/M51.
    println!("note spots near M50/M51 (x in 17400..18900):");
    let mut count = 0;
    for (index, spot) in strip.notes.iter().enumerate() {
        if let Some(spot) = spot {
            if spot.x > 17400.0 && spot.x < 18900.0 {
                println!(
                    "  note {index}: pitch {} track {} x={:.1} y={:.1} half_w={:.1} half_h={:.1} origin={:?} #px={}",
                    score.notes[index].pitch,
                    score.notes[index].track,
                    spot.x,
                    spot.y,
                    spot.half_w,
                    spot.half_h,
                    spot.origin,
                    spot.pixels.len(),
                );
                count += 1;
            }
        }
    }
    println!("  {count} spots");
    println!("note spots near the final chord (x in 29500..29800):");
    for (index, spot) in strip.notes.iter().enumerate() {
        if let Some(spot) = spot {
            if spot.x > 29500.0 && spot.x < 29800.0 {
                println!(
                    "  note {index}: pitch {} track {} x={:.1} y={:.1} half_w={:.1} half_h={:.1} origin={:?} #px={}",
                    score.notes[index].pitch,
                    score.notes[index].track,
                    spot.x,
                    spot.y,
                    spot.half_w,
                    spot.half_h,
                    spot.origin,
                    spot.pixels.len(),
                );
            }
        }
    }
    let spaces: Vec<f32> = strip.note_space.iter().flatten().copied().collect();
    println!(
        "note space: first {:?} min {:?} max {:?} (n={})",
        spaces.first(),
        spaces.iter().copied().reduce(f32::min),
        spaces.iter().copied().reduce(f32::max),
        spaces.len()
    );

    save(17400, 18900, "end-notes.png")?;
    save(16400, 19200, "m48-m52.png")?;
    save(0, 1400, "start.png")?;
    save(0, w as i64, "full.png")?;
    println!("strip {}×{}, saved crops to {}", w, h, dir.display());
    let _ = notes;
    Ok(())
}
