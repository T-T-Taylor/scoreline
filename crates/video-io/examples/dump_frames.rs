//! Dumps a composed video's frames as PNGs for eyeballing — the
//! headless stand-in for watching the result.
//!
//! ```console
//! $ cargo run -p scoreline-video-io --example dump_frames -- \
//!     composed.mp4 out-dir [start_sec] [end_sec] [every_nth]
//! ```

use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let video = args.next().ok_or("usage: dump_frames <video> <out-dir> [start] [end] [every]")?;
    let out_dir = args.next().ok_or("missing <out-dir>")?;
    let start: f64 = args.next().map(|a| a.parse()).transpose()?.unwrap_or(0.0);
    let end: f64 = args.next().map(|a| a.parse()).transpose()?.unwrap_or(f64::INFINITY);
    let every: u32 = args.next().map(|a| a.parse()).transpose()?.unwrap_or(1);

    std::fs::create_dir_all(&out_dir)?;
    let info = scoreline_video_io::probe::probe(&video)?;
    for stream in &info.streams {
        println!(
            "  stream {}: {:?} {}×{} fps={:.2} dur={:?}",
            stream.index,
            stream.media_type,
            stream.width,
            stream.height,
            stream.fps,
            stream.seconds,
        );
    }
    let mut decoder = scoreline_video_io::VideoDecoder::open(&video)?;
    let (width, height) = decoder.dimensions();
    println!("{video}: {width}×{height}, dumping {start}s…{end} s every {every}");

    let mut saved = 0_u32;
    let mut skip = 0_u32;
    for frame in decoder.by_ref() {
        let frame = frame?;
        if frame.time < start {
            continue;
        }
        if frame.time > end {
            break;
        }
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let index = (frame.time * 1000.0).round() as u64;
        let path = Path::new(&out_dir).join(format!("frame-{index:08}.png"));
        let image = image::RgbaImage::from_raw(width, height, frame.pixels.clone())
            .expect("frame buffer matches dimensions");
        image.save(&path)?;
        saved += 1;
        println!("  {:6.2}s → {}", frame.time, path.display());
        skip = every - 1;
        if saved >= 40 {
            println!("  (stopping at 40 frames)");
            break;
        }
    }
    Ok(())
}
