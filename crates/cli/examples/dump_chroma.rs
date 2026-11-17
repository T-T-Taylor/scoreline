//! Dump the extractor's chroma frames (time, pre-normalization salience,
//! then the 12 normalized bins) so a diagnostic script can match a printed
//! chord against the recording independently of the DTW, and can tell a
//! real attack from a quiet decay tail.
//!
//! ```console
//! $ cargo run -p scoreline-cli --example dump_chroma -- rec.mp4 --from 120 --to 204 > chroma.txt
//! ```

use scoreline_audio_features::extract_chroma_file;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let recording = args
        .next()
        .ok_or("usage: dump_chroma <rec> --from S --to S")?;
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
    for (f, frame) in chroma.frames.iter().enumerate() {
        let t = f as f64 * hop;
        if t < from || t > to {
            continue;
        }
        print!("{t:.6}");
        let energy = chroma.energies.get(f).copied().unwrap_or(0.0);
        print!(" {energy:.8}");
        for v in frame {
            print!(" {v:.6}");
        }
        println!();
    }
    Ok(())
}
