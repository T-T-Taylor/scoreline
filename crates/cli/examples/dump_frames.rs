//! One-pass frame dumper: decodes the video once and saves the first
//! frame at-or-after each requested time to a PNG.
//!
//! Unlike `dump_frame` (which seeks per call and costs ~tens of seconds
//! per late frame), this decodes sequentially from the start, so dumping
//! a batch of frames far into a long video is one fast pass.
//!
//! ```console
//! $ cargo run -p scoreline-cli --example dump_frames -- \
//!     video.mp4 --at 75.0 76.0 120.5 --dir frames
//! ```

use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let video = args.next().ok_or("usage: dump_frames <video> --at T... [--dir DIR]")?;

    let mut times: Vec<f64> = Vec::new();
    let mut dir = PathBuf::from(".");
    let rest = args.collect::<Vec<_>>();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--at" => {
                for token in &rest[i + 1..] {
                    let Ok(t) = token.parse::<f64>() else {
                        break;
                    };
                    times.push(t);
                    i += 1;
                }
            }
            "--dir" => {
                dir = PathBuf::from(rest.get(i + 1).ok_or("--dir needs a value")?);
                i += 1;
            }
            other => return Err(format!("unknown arg: {other}").into()),
        }
        i += 1;
    }
    if times.is_empty() {
        return Err("no --at times given".into());
    }
    times.sort_by(f64::total_cmp);
    std::fs::create_dir_all(&dir)?;
    let (width, height) = {
        let decoder = scoreline_video_io::VideoDecoder::open(&video)?;
        decoder.dimensions()
    };

    let mut todo: std::collections::VecDeque<f64> = times.into();
    let mut decoder = scoreline_video_io::VideoDecoder::open(&video)?;
    let mut saved = 0usize;
    for decoded in decoder.by_ref() {
        let frame = decoded?;
        while let Some(&target) = todo.front() {
            if frame.time + 1e-6 < target {
                break;
            }
            let name = format!("{:08.3}.png", target);
            image::save_buffer(
                dir.join(&name),
                &frame.pixels,
                width,
                height,
                image::ColorType::Rgba8,
            )?;
            println!("saved {} at {:.3}s (target {target:.3})", name, frame.time);
            todo.pop_front();
            saved += 1;
        }
        if todo.is_empty() {
            break;
        }
    }
    println!("saved {saved} frames");
    if !todo.is_empty() {
        return Err(format!(
            "video ended before {} target times: {:?}",
            todo.len(),
            todo
        )
        .into());
    }
    Ok(())
}