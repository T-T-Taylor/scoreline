//! Dumps one video frame as a PNG — a visual probe for compositing
//! output (is the overlay there? does it look right at time *t*?).
//!
//! ```console
//! $ cargo run -p scoreline-cli --example dump_frame -- video.mp4 45.0 frame.png
//! ```

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: dump_frame <video.(mp4|mov|…)> <seconds> <out.png>";
    let mut args = std::env::args().skip(1);
    let video = args.next().ok_or(usage)?;
    let time = args.next().ok_or(usage)?.parse::<f64>()?;
    let out = args.next().ok_or(usage)?;

    let mut decoder = scoreline_video_io::VideoDecoder::open(&video)?;
    let (width, height) = decoder.dimensions();
    for decoded in decoder.by_ref() {
        let frame = decoded?;
        if frame.time >= time {
            image::save_buffer(
                &out,
                &frame.pixels,
                width,
                height,
                image::ColorType::Rgba8,
            )?;
            println!("frame at {:.2}s → {}", frame.time, out);
            return Ok(());
        }
    }
    Err(format!("no frame at or after {time}s (video too short?)").into())
}
