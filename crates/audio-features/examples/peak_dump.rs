//! Throwaway diagnostic: top spectral peaks around a given audio time,
//! raw (no chroma folding), with a long window to resolve partials.
//!
//! ```console
//! $ cargo run -p scoreline-audio-features --release --example peak_dump -- <file> <seconds>
//! ```

use rustfft::num_complex::Complex;
use rustfft::FftPlanner;
use scoreline_audio_features::decode_file;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("usage: peak_dump <file> <seconds>")?;
    let at: f64 = args.next().ok_or("missing <seconds>")?.parse()?;

    let decoded = decode_file(&path)?;
    let rate = decoded.sample_rate;
    let window = 16_384_usize; // 0.37 s — bin width 2.7 Hz
    let center = (at * f64::from(rate)) as usize;
    let start = center.saturating_sub(window / 2);
    let end = (start + window).min(decoded.samples.len());
    let samples = &decoded.samples[start..end];

    let hann: Vec<f32> = (0..window)
        .map(|i| {
            let x = std::f32::consts::TAU * i as f32 / window as f32;
            0.5 - 0.5 * x.cos()
        })
        .collect();
    let mut buffer: Vec<Complex<f32>> = samples
        .iter()
        .zip(&hann)
        .map(|(&s, &w)| Complex::new(s * w, 0.0))
        .collect();
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(window);
    fft.process(&mut buffer);

    let bins_per_hz = window as f64 / f64::from(rate);
    let power = |i: usize| buffer[i].norm_sqr() as f64;
    let mut peaks: Vec<(usize, f64)> = (2..window / 2 - 1)
        .filter(|&i| power(i) > power(i - 1) && power(i) >= power(i + 1))
        .map(|i| (i, power(i)))
        .collect();
    peaks.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    peaks.truncate(24);

    println!(
        "top spectral peaks at t={at}s ({rate} Hz, window {window}):"
    );
    let names = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
    for (i, p) in peaks {
        let refined = i as f64; // bin center is fine at 2.7 Hz resolution
        let freq = refined / bins_per_hz;
        let midi = 69.0 + 12.0 * (freq / 440.0).log2();
        let midi_rounded = midi.round() as i64;
        let class = names[midi_rounded.rem_euclid(12) as usize];
        let octave = midi.round() as i64 / 12 - 1;
        let cents_off = ((midi - midi.round()) * 100.0).round();
        println!(
            "  {freq:8.1} Hz  {class}{octave:<3} ({cents_off:+4} cents)  power {p:10.1}"
        );    }
    Ok(())
}
