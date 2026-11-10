//! Full-video objective audit: does the *composed* video's mint land
//! where the layer says it must?
//!
//! Rebuilds the sheet layer exactly as an export does (transcribe →
//! extract → align → [`SheetLayer::build`]), decodes a composed video,
//! and audits every frame against the layer's own draw math:
//!
//! * **forward** — every spot active in the frame (its audio window
//!   covers the frame time) must show mint pixels inside its recolor
//!   rect. Zero mint = a *dark* note: the video dropped a highlight
//!   audit_probe predicted.
//! * **inverse** — every mint pixel in the band must sit inside some
//!   active spot's rect (chroma-subsampling slack included). A mint
//!   pixel anywhere else = a *stray*: mint on the wrong ink.
//!
//! The two directions together pin "mint pixels ↔ printed noteheads"
//! for the whole video, objectively — the number to compare across
//! builds.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example mint_audit -- \
//!     score.pdf recording.mp4 composed.mp4 [--cache DIR] [--every N]
//! ```

use std::path::PathBuf;

use scoreline_core::{RenderConfig, StyleType};
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::{DEFAULT_BAND, PLAYHEAD_FRACTION, SheetLayer};
use scoreline_video_io::VideoDecoder;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: mint_audit <score.pdf> <recording> <composed.mp4> \
                 [--cache DIR] [--every N] [--report N]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let recording = args.next().ok_or(usage)?;
    let composed = args.next().ok_or(usage)?;

    let mut cache: Option<PathBuf> = None;
    let mut every = 1_usize;
    let mut report = 12_usize;
    let rest = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(
                    rest.get(index + 1).ok_or("--cache needs a value")?,
                ));
                index += 1;
            }
            "--every" => {
                every = rest.get(index + 1).ok_or("--every needs a value")?.parse()?;
                index += 1;
            }
            "--report" => {
                report = rest.get(index + 1).ok_or("--report needs a value")?.parse()?;
                index += 1;
            }
            other => return Err(format!("unknown flag: {other}").into()),
        }
        index += 1;
    }

    // The layer, rebuilt exactly as scoreline-export's run_job does.
    let options = TranscribeOptions {
        cache_dir: cache,
        ..TranscribeOptions::default()
    };
    println!("transcribing…");
    let score = transcribe_score(&pdf, &options)?;
    println!("extracting chroma…");
    let chroma = scoreline_audio_features::extract_chroma_file(&recording)?;
    println!("aligning…");
    let (notes, strip) =
        scoreline_sheet::notes_with_printed_durations(&score, score.staves_per_system)?;
    let aligned = scoreline_alignment::align(&notes, &chroma, Default::default())?;
    let layer = SheetLayer::build_with_strip(&score, &aligned.timeline, strip)?;
    let highlights = layer.highlights().to_vec();
    println!(
        "layer: {} highlights, strip {}×{}",
        highlights.len(),
        layer.strip().width,
        layer.strip().height
    );

    let mut decoder = VideoDecoder::open(&composed)?;
    let (width, height) = decoder.dimensions();

    // The band rect + scale, mirroring SheetLayer::draw on the config
    // export composes with.
    let config = RenderConfig {
        style: StyleType::Horizontal,
        position: DEFAULT_BAND,
        ..RenderConfig::default()
    };
    let band = config.position;
    let bx = (band.x * width as f32).round().max(0.0) as u32;
    let by = (band.y * height as f32).round().max(0.0) as u32;
    let bw = ((band.width * width as f32).round() as u32).min(width - bx).max(1);
    let bh = ((band.height * height as f32).round() as u32).min(height - by).max(1);
    let scale = bh as f32 / layer.strip().height as f32;
    let inv_scale = 1.0 / scale.max(1e-6);

    // Totals across the video.
    let mut frames_audited = 0_u64;
    let mut instances_checked = 0_u64;
    let mut instances_lit = 0_u64;
    let mut instances_dark = 0_u64;
    let mut instances_offscreen = 0_u64;
    let mut stray_pixels = 0_u64;
    let mut frames_with_strays = 0_u64;
    let mut worst_stray_frame = (0_u64, 0.0_f64);
    // Per dark spot: frames dark, frames flimsy (some mint but under a
    // notehead's worth), first and last time seen.
    let mut dark_spots: std::collections::HashMap<(i32, i32, u64), DarkSpot> =
        std::collections::HashMap::new();
    // Dark spot-instances per 10 s audio bucket — the "degrades over
    // time" profile.
    let mut dark_buckets: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();

    let mut frame_index = 0_u64;
    for decoded in decoder.by_ref() {
        frame_index += 1;
        if !(frame_index - 1).is_multiple_of(every as u64) {
            continue;
        }
        let frame = decoded?;
        let now = frame.time;
        frames_audited += 1;

        // Sounding notes, mirroring draw's window predicates.
        let actives: Vec<&scoreline_sheet::Highlight> = highlights
            .iter()
            .filter(|h| h.audio_start <= now && h.audio_end > now)
            .collect();

        // Screen rects, mirroring draw's playhead_screen_x placement.
        let playhead_x = bx as f32 + bw as f32 * PLAYHEAD_FRACTION;
        let scroll_left =
            layer.playhead_x_at(now) as f32 - (playhead_x - bx as f32) * inv_scale;
        let rects: Vec<(i64, i64, i64, i64)> = actives
            .iter()
            .map(|h| {
                let spot = &h.spot;
                let x0 = bx as f32 + (spot.x - spot.half_w - scroll_left) * scale;
                let x1 = bx as f32 + (spot.x + spot.half_w - scroll_left) * scale;
                let y0 = by as f32 + (spot.y - spot.half_h) * scale;
                let y1 = by as f32 + (spot.y + spot.half_h) * scale;
                // draw's own row/col predicate: floor .. ceil. Clamped
                // to the band; empty intersection = off-screen.
                (
                    (x0.floor() as i64).clamp(i64::from(bx), i64::from(bx + bw)),
                    (x1.ceil() as i64).clamp(i64::from(bx), i64::from(bx + bw)),
                    (y0.floor() as i64).clamp(i64::from(by), i64::from(by + bh)),
                    (y1.ceil() as i64).clamp(i64::from(by), i64::from(by + bh)),
                )
            })
            .collect();

        // One pass over the band: mint pixels in, attributions out.
        // H.264 chroma subsampling smears recolors ±2 px past a rect
        // edge, so strays are mint outside any *dilated* rect while
        // lit-checks use the exact one.
        let mut hits = vec![0_u32; actives.len()];
        let mut strays = 0_u64;
        for row in by..by + bh {
            let row_i = i64::from(row);
            for col in bx..bx + bw {
                let index = ((row as usize * width as usize) + col as usize) * 4;
                let (r, g, b) = (
                    i16::from(frame.pixels[index]),
                    i16::from(frame.pixels[index + 1]),
                    i16::from(frame.pixels[index + 2]),
                );
                // Mint #41D1A7 blended toward white paper by ink
                // coverage: r=255−190c, g=255−46c, b=255−88c. These
                // thresholds read coverage ≳ 0.15 with slack for
                // encoder drift; paper and grayscale ink fail them.
                if !(g >= 225 && g - r >= 22 && g - b >= 5) {
                    continue;
                }
                let col_i = i64::from(col);
                let mut matched = false;
                for (slot, &(rx0, rx1, ry0, ry1)) in rects.iter().enumerate() {
                    if col_i >= rx0 && col_i < rx1 && row_i >= ry0 && row_i < ry1 {
                        hits[slot] += 1;
                        matched = true;
                    }
                }
                if !matched {
                    let dilated = rects.iter().any(|&(rx0, rx1, ry0, ry1)| {
                        col_i >= rx0 - 2 && col_i < rx1 + 2 && row_i >= ry0 - 2 && row_i < ry1 + 2
                    });
                    if !dilated {
                        strays += 1;
                    }
                }
            }
        }
        if strays > 0 {
            stray_pixels += strays;
            frames_with_strays += 1;
            if strays > worst_stray_frame.0 {
                worst_stray_frame = (strays, now);
            }
        }

        for (slot, active) in actives.iter().enumerate() {
            if rects[slot].0 == rects[slot].1 || rects[slot].2 == rects[slot].3 {
                instances_offscreen += 1;
                continue;
            }
            instances_checked += 1;
            let key = (
                (active.spot.x * 4.0).round() as i32,
                (active.spot.y * 4.0).round() as i32,
                active.audio_start.to_bits(),
            );
            let entry = dark_spots.entry(key).or_insert_with(|| DarkSpot {
                audio_start: active.audio_start,
                audio_end: active.audio_end,
                x: active.spot.x,
                y: active.spot.y,
                origin: active.spot.origin,
                frames_dark: 0,
                frames_flimsy: 0,
                frames_lit: 0,
                last: now,
            });
            entry.last = now;
            if hits[slot] == 0 {
                instances_dark += 1;
                entry.frames_dark += 1;
                *dark_buckets.entry((now / 10.0) as u64).or_insert(0) += 1;
            } else if hits[slot] < 4 {
                instances_lit += 1;
                entry.frames_flimsy += 1;
            } else {
                instances_lit += 1;
                entry.frames_lit += 1;
            }
        }
    }

    println!();
    println!(
        "video: {} frames audited of {} (every {}), {}×{}, band {}×{}, scale {:.2}",
        frames_audited,
        frame_index,
        every,
        width,
        height,
        bw,
        bh,
        scale
    );
    println!(
        "spot-instances: checked {} | lit {} | dark {} | flimsy-in-lit {} | offscreen {}",
        instances_checked, instances_lit, instances_dark, {
            let flimsy = dark_spots
                .values()
                .map(|d| d.frames_flimsy)
                .sum::<u64>();
            flimsy
        },
        instances_offscreen
    );
    let distinctly_dark: Vec<&DarkSpot> = dark_spots
        .values()
        .filter(|d| d.frames_dark > 0)
        .collect();
    println!(
        "distinct dark spots: {} of {} highlightable | dark-instances per 10 s: {:?}",
        distinctly_dark.len(),
        highlights.len(),
        dark_buckets
    );
    println!(
        "strays: {} mint pixels outside every rect, across {} frames (worst {} px at {:.2}s)",
        stray_pixels, frames_with_strays, worst_stray_frame.0, worst_stray_frame.1
    );
    if report > 0 {
        let mut sorted: Vec<&DarkSpot> = distinctly_dark;
        sorted.sort_by(|a, b| a.audio_start.total_cmp(&b.audio_start));
        println!();
        println!("worst dark spots (by audio time):");
        println!(
            "  {:>8} {:>8} {:>7} {:>7} {:>6} {:>6} {:>6}  origin",
            "audio", "end", "x", "y", "dark", "flimsy", "lit"
        );
        for dark in sorted.iter().take(report) {
            println!(
                "  {:>8.2} {:>8.2} {:>7.0} {:>7.0} {:>6} {:>6} {:>6}  {:?}",
                dark.audio_start,
                dark.audio_end,
                dark.x,
                dark.y,
                dark.frames_dark,
                dark.frames_flimsy,
                dark.frames_lit,
                dark.origin
            );
        }
        if sorted.len() > report {
            println!("  … and {} more", sorted.len() - report);
        }
    }

    Ok(())
}

/// One spot's dark/lit record across the whole video.
#[derive(Debug, Clone, Copy)]
struct DarkSpot {
    audio_start: f64,
    audio_end: f64,
    x: f32,
    y: f32,
    origin: scoreline_sheet::NoteSpotOrigin,
    frames_dark: u64,
    frames_flimsy: u64,
    frames_lit: u64,
    last: f64,
}
