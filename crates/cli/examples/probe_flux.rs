//! Print the chroma-flux onset envelope at frame resolution in a time
//! window, with local peaks and their top pitch classes. Used to see
//! whether a soft attack the global detector missed is really there.
//!
//! ```console
//! $ cargo run -p scoreline-cli --example probe_flux -- rec.wav --from 117.3 --to 118.8
//! ```

use scoreline_audio_features::extract_chroma_file;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let recording = args
        .next()
        .ok_or("usage: probe_flux <rec> --from S --to S")?;
    let (mut from, mut to) = (0.0_f64, f64::INFINITY);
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
            other => return Err(format!("unknown arg: {other}").into()),
        }
    }
    let chroma = extract_chroma_file(&recording)?;
    let hop = chroma.hop_time;
    let frames = &chroma.frames;
    let mut flux = vec![0.0_f64; frames.len()];
    for f in 1..frames.len() {
        let (a, b) = (&frames[f - 1], &frames[f]);
        flux[f] = a
            .iter()
            .zip(b)
            .map(|(x, y)| ((*y - *x) as f64).powi(2))
            .sum::<f64>()
            .sqrt();
    }
    let mut sorted = flux.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = sorted[sorted.len() / 2].max(1e-12);
    println!("median flux {median:.6}");
    println!("time       flux/med  | top pitch classes");
    for f in 1..flux.len() - 2 {
        let t = f as f64 * hop;
        if t < from || t > to {
            continue;
        }
        let v = flux[f];
        let lo = f.saturating_sub(2);
        let hi = (f + 2).min(flux.len() - 1);
        let peak = (lo..=hi).all(|k| flux[k] <= v);
        if !peak {
            continue;
        }
        let unit = |v: &[f32; 12]| -> [f32; 12] {
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
            let mut out = [0.0; 12];
            for (o, x) in out.iter_mut().zip(v) {
                *o = x / n;
            }
            out
        };
        let u = unit(&frames[f]);
        let mut bins: Vec<(usize, f32)> = u.iter().copied().enumerate().collect();
        bins.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        let top: Vec<String> = bins
            .iter()
            .take(5)
            .map(|(pc, val)| format!("{pc}:{val:.2}"))
            .collect();
        println!("{t:9.3}  {:8.2}  | {}", v / median, top.join(" "));
    }
    Ok(())
}
