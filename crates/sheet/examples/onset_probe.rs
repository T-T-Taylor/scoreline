//! Alignment diagnostic: drives transcribe → chroma → align and prints
//! the timeline's relationship to the audio's own attacks — the
//! numbers behind alignment-quality rounds.
//!
//! Modes (env vars, combinable):
//!   SCORELINE_WINDOW=lo:hi   timeline onsets + audio attacks in
//!                            [lo,hi] audio seconds, UNCOVERED marked
//!   SCORELINE_SWEEP=1        per-10s-bucket attack coverage table
//!   SCORELINE_SCORE=1        dump the parsed score's notes
//!                            (SCORELINE_SCORE_LO=sec: start there)
//!   SCORELINE_FLUX=lo:hi     per-frame chroma flux, detector floor
//!                            marked
//!
//! Reading the sweep: "uncovered" counts attacks with no timeline
//! onset within ±0.3s. In sustained or rolled passages the attack
//! detector fires on flux churn (its doc in alignment::dtw explains
//! why that density is kept), so wall regions show inflated uncovered
//! counts that are NOT misalignment — use the sweep to rank regions,
//! then let rendered video frames arbitrate.
//!
//! ```console
//! $ cargo run -p scoreline-sheet --release --example onset_probe -- \
//!     score.pdf recording.mp4 --cache ~/.cache/scoreline/omr
//! ```

use scoreline_alignment::{audio_attacks, align, chroma_flux, AlignmentOptions};
use scoreline_audio_features::extract_chroma_file;
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or("usage: onset_probe <pdf> <audio> [--cache <dir>]")?;
    let audio_path = args.next().ok_or("missing audio path")?;
    let rest = args.collect::<Vec<_>>();
    let cache = rest
        .iter()
        .position(|arg| arg == "--cache")
        .map(|pos| rest[pos + 1].clone());

    let options = TranscribeOptions {
        cache_dir: cache.map(std::path::PathBuf::from),
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    let features = extract_chroma_file(&audio_path)?;
    let result = align(&score.notes, &features, AlignmentOptions::default())?;
    let timeline = &result.timeline;
    println!(
        "== {} notes, mean path cost {:.3} ==",
        timeline.notes.len(),
        result.mean_path_cost
    );

    // The attack detector lives in alignment::dtw — stage 2 anchors on
    // it, so diagnostics must see exactly what alignment saw.
    let hop = if timeline.score_hop_time > 0.0 {
        timeline.score_hop_time
    } else {
        features.total_feature_time() / features.frame_count() as f64
    };
    let attack_times = audio_attacks(&features.frames, &features.energies, hop);
    let flux = chroma_flux(&features.frames);
    let floor = median(&flux) * 1.5;

    if std::env::var("SCORELINE_SCORE").as_deref() == Ok("1") {
        let lo = std::env::var("SCORELINE_SCORE_LO")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0);
        println!("== score notes (score seconds, from {lo}) ==");
        for note in &score.notes {
            if note.start_time >= lo {
                println!(
                    "  start {:.2} end {:.2} p{} t{}",
                    note.start_time, note.end_time, note.pitch, note.track
                );
            }
        }
    }

    if let Some((lo, hi)) = std::env::var("SCORELINE_WINDOW").ok().and_then(parse_window) {
        println!("== timeline onsets in [{lo:.2}, {hi:.2}] ==");
        for note in &timeline.notes {
            if note.audio_start >= lo && note.audio_start < hi {
                println!(
                    "  t= {:8.2} (score {:6.2}) p{} t{} c{:.2}",
                    note.audio_start, note.score_start, note.pitch, note.track, note.confidence
                );
            }
        }
        println!("== audio attacks in [{lo:.2}, {hi:.2}] ==");
        for &t in &attack_times {
            if t >= lo && t < hi {
                let covered = timeline
                    .notes
                    .iter()
                    .any(|n| (n.audio_start - t).abs() < 0.3);
                println!("  attack {:8.2} {}", t, if covered { "" } else { "UNCOVERED" });
            }
        }
    }

    if let Some((lo, hi)) = std::env::var("SCORELINE_FLUX").ok().and_then(parse_window) {
        println!("== chroma flux in [{lo:.2}, {hi:.2}] (floor {floor:.3} marked) ==");
        for (f, &v) in flux.iter().enumerate() {
            let t = f as f64 * hop;
            if t >= lo && t < hi {
                println!("  {:8.2} {:6.3} {}", t, v, if v >= floor { "#" } else { "" });
            }
        }
    }

    if std::env::var("SCORELINE_SWEEP").as_deref() == Ok("1") {
        println!("== SWEEP: 10s buckets, attacks without a timeline onset within ±0.3s ==");
        println!("  bucket  uncovered  attacks");
        let buckets = (features.audio_duration / 10.0).ceil() as usize;
        let mut counts = Vec::new();
        for b in 0..buckets {
            let lo = b as f64 * 10.0;
            let in_bucket: Vec<&f64> = attack_times
                .iter()
                .filter(|&&t| t >= lo && t < lo + 10.0)
                .collect();
            let uncovered = in_bucket
                .iter()
                .filter(|&&&t| {
                    !timeline
                        .notes
                        .iter()
                        .any(|n| (n.audio_start - t).abs() < 0.3)
                })
                .count();
            counts.push((lo, uncovered, in_bucket.len()));
        }
        let max = counts.iter().map(|c| c.1).max().unwrap_or(1).max(1);
        for (lo, uncovered, total) in &counts {
            let bar = "*".repeat((*uncovered * 37 / max).min(37));
            println!("  {:>4.0}s  {:>9}  {:>7}   {}", lo, uncovered, total, bar);
        }
        let low_conf = timeline
            .notes
            .iter()
            .filter(|n| n.confidence < 0.3 && n.confidence > 0.0)
            .count();
        println!(
            "== SWEEP: low-confidence notes (<0.3): {} ({:.0}%) ==",
            low_conf,
            100.0 * low_conf as f64 / timeline.notes.len() as f64
        );
    }

    Ok(())
}

fn parse_window(spec: String) -> Option<(f64, f64)> {
    let (lo, hi) = spec.split_once(':')?;
    Some((lo.parse().ok()?, hi.parse().ok()?))
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    sorted[sorted.len() / 2]
}
