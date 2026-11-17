//! Print short-window RMS of a recording so a trailing silence or decay
//! tail can be told apart from real playing.
//!
//! ```console
//! $ cargo run -p scoreline-cli --example probe_energy -- rec.mp4 --from 180 --to 204 --step 0.1
//! ```

use scoreline_audio_features::decode_file;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let recording = args
        .next()
        .ok_or("usage: probe_energy <rec> --from S --to S [--step S]")?;
    let (mut from, mut to, mut step) = (0.0_f64, f64::INFINITY, 0.1_f64);
    let rest: Vec<String> = args.collect();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--from" => {
                from = rest[i + 1].parse()?;
                i += 2;
            }
            "--to" => {
                to = rest[i + 1].parse()?;
                i += 2;
            }
            "--step" => {
                step = rest[i + 1].parse()?;
                i += 2;
            }
            other => return Err(format!("unknown arg: {other}").into()),
        }
    }
    let audio = decode_file(&recording)?;
    let sr = f64::from(audio.sample_rate);
    let width = (step * sr).max(1.0) as usize;
    let mut t = from;
    while t <= to.min(audio.duration()) {
        let start = (t * sr) as usize;
        let end = (start + width).min(audio.samples.len());
        let rms = if start < end {
            let sum: f64 = audio.samples[start..end]
                .iter()
                .map(|s| f64::from(*s) * f64::from(*s))
                .sum();
            (sum / (end - start) as f64).sqrt()
        } else {
            0.0
        };
        println!("{t:8.3}  {rms:.6}");
        t += step;
    }
    Ok(())
}
