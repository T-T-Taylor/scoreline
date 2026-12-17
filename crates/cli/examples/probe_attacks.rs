//! Print audio attacks around a window with their chroma content and
//! the presence of chosen pitch classes, to see whether the score's
//! printed chords actually sound at each attack.
//!
//! ```console
//! $ cargo run -p scoreline-cli --example probe_attacks -- \
//!     rec.wav --from 74.5 --to 77.5 --pcs 9,0,4,5,7
//! ```

use scoreline_alignment::audio_attacks;
use scoreline_audio_features::extract_chroma_file;

const PITCH_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let recording = args
        .next()
        .ok_or("usage: probe_attacks <rec> [--from S] [--to S] [--pcs 9,0,4]")?;
    let (mut from, mut to) = (0.0_f64, f64::INFINITY);
    let mut pcs: Vec<usize> = vec![9, 0, 4]; // A, C, E
    let mut times: Vec<f64> = Vec::new();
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
            "--times" => {
                times = rest[i + 1]
                    .split(',')
                    .map(|s| s.trim().parse::<f64>())
                    .collect::<Result<_, _>>()?;
                i += 2;
            }
            "--pcs" => {
                pcs = rest[i + 1]
                    .split(',')
                    .map(|s| s.trim().parse::<usize>())
                    .collect::<Result<_, _>>()?;
                i += 2;
            }
            other => return Err(format!("unknown arg: {other}").into()),
        }
    }
    let chroma = extract_chroma_file(&recording)?;
    let hop = chroma.hop_time;
    let frames = &chroma.frames;
    let total = frames.len();
    let attacks = audio_attacks(frames, &chroma.energies, hop);
    println!(
        "{} frames, hop {:.4}s, {} attacks",
        total,
        hop,
        attacks.len()
    );
    let unit = |v: &[f32; 12]| -> [f32; 12] {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
        let mut out = [0.0; 12];
        for (o, x) in out.iter_mut().zip(v) {
            *o = x / n;
        }
        out
    };
    println!(
        "time      | top pitch classes (share)                     | requested presence (max ±2f)"
    );
    for &t in &attacks {
        if t < from || t > to {
            continue;
        }
        let f = ((t / hop).round() as usize).min(total - 1);
        let u = unit(&frames[f]);
        let mut bins: Vec<(usize, f32)> = u.iter().copied().enumerate().collect();
        bins.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let top: Vec<String> = bins
            .iter()
            .take(6)
            .map(|(pc, v)| format!("{}:{:.2}", PITCH_NAMES[*pc], v))
            .collect();
        let presence: Vec<String> = pcs
            .iter()
            .map(|&pc| {
                let lo = f.saturating_sub(2);
                let hi = (f + 2).min(total - 1);
                let best = (lo..=hi)
                    .map(|k| unit(&frames[k])[pc])
                    .fold(f32::MIN, f32::max);
                format!("{}:{:.2}", PITCH_NAMES[pc], best)
            })
            .collect();
        println!("{t:7.3}s | {} | {}", top.join(" "), presence.join(" "));
    }
    for &t in &times {
        let f = ((t / hop).round() as usize).min(total - 1);
        let u = unit(&frames[f]);
        let mut bins: Vec<(usize, f32)> = u.iter().copied().enumerate().collect();
        bins.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let top: Vec<String> = bins
            .iter()
            .take(6)
            .map(|(pc, v)| format!("{}:{:.2}", PITCH_NAMES[*pc], v))
            .collect();
        let presence: Vec<String> = pcs
            .iter()
            .map(|&pc| {
                let lo = f.saturating_sub(2);
                let hi = (f + 2).min(total - 1);
                let best = (lo..=hi)
                    .map(|k| unit(&frames[k])[pc])
                    .fold(f32::MIN, f32::max);
                format!("{}:{:.2}", PITCH_NAMES[pc], best)
            })
            .collect();
        println!("{t:7.3}s | {} | {}", top.join(" "), presence.join(" "));
    }
    Ok(())
}
