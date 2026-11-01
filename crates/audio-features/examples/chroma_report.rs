//! Summarizes the chroma features extracted from an audio file.
//!
//! ```console
//! $ cargo run -p scoreline-audio-features --example chroma_report -- path/to/song.wav
//! ```

use scoreline_audio_features::PITCH_CLASSES;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: cargo run -p scoreline-audio-features --example chroma_report -- <audio>")?;

    let chroma = scoreline_audio_features::extract_chroma_file(&path)?;

    println!("'{path}': {} Hz, {:.3}s decoded", chroma.sample_rate, {
        // approximate duration from the (zero-padded) last frame
        chroma.total_feature_time() + chroma.options.window_size as f64
            / chroma.sample_rate as f64
    });
    println!(
        "{} frames, hop {:.2} ms",
        chroma.frame_count(),
        chroma.hop_time * 1000.0
    );

    // Overall pitch-class energy: top contributions across the whole file.
    let mut total = [0.0_f32; 12];
    for frame in &chroma.frames {
        for (bin, energy) in total.iter_mut().zip(frame.iter()) {
            *bin += energy;
        }
    }
    let mut ranked: Vec<usize> = (0..12).collect();
    ranked.sort_by(|a, b| total[*b].total_cmp(&total[*a]));
    println!("strongest pitch classes overall:");
    for &bin in ranked.iter().take(4) {
        println!("  {:>2}  {:<2}  {:.3}", bin, PITCH_CLASSES[bin], total[bin]);
    }

    // Dump the first frames with their dominant class (a quick glance at
    // transcription quality; the full vectors are what alignment consumes).
    println!("first frames (time, dominant class, strength):");
    for (frame, values) in chroma.frames.iter().enumerate().take(DECLARED_FRAMES) {
        let (best, strength) = values
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap();
        println!(
            "{:>7.2}  {:<2}  {:.3}",
            chroma.feature_time(frame),
            PITCH_CLASSES[best],
            strength
        );
    }

    Ok(())
}

const DECLARED_FRAMES: usize = 15;
