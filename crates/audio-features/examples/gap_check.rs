//! Throwaway diagnostic: decode two audio files and compare coverage —
//! silent-bucket fractions and longest silence. For checking whether a
//! passthrough export dropped audio packets.
//!
//! ```console
//! $ cargo run -p scoreline-audio-features --release --example gap_check -- <reference> <suspect>
//! ```

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let reference = args.next().ok_or("usage: gap_check <reference> <suspect>")?;
    let suspect = args.next().ok_or("missing <suspect>")?;

    for path in [reference, suspect] {
        let decoded = scoreline_audio_features::decode_file(&path)?;
        let rate = f64::from(decoded.sample_rate);
        let total = decoded.samples.len();
        // 1-second buckets: fraction of samples that are non-silent,
        // treating |x| < 1e-4 as silent.
        const EPS: f32 = 1e-4;
        let bucket = rate as usize;
        let mut silent_buckets = 0_usize;
        let mut partial_buckets = 0_usize;
        let mut longest_silent = 0_usize;
        let mut run = 0_usize;
        let buckets = total / bucket.max(1);
        for b in 0..buckets {
            let slice = &decoded.samples[b * bucket..(b + 1) * bucket];
            let silent = slice.iter().filter(|&&x| x.abs() < EPS).count();
            if silent == slice.len() {
                silent_buckets += 1;
                run += 1;
                longest_silent = longest_silent.max(run);
            } else {
                run = 0;
                if silent * 2 > slice.len() {
                    partial_buckets += 1;
                }
            }
        }
        println!(
            "{path}: {:.2}s, {buckets} buckets, fully-silent {silent_buckets} ({:.0}%), mostly-silent {partial_buckets}, longest silent run {longest_silent}s",
            total as f64 / rate,
            100.0 * silent_buckets as f64 / buckets.max(1) as f64,
        );
    }
    Ok(())
}
