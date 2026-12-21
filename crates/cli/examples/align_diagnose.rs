//! Diagnoses a PDF ↔ recording alignment: where the recording's music
//! actually starts and ends (silence has all-zero chroma frames), and
//! how the aligned notes landed — shifts, monotonicity, confidences.
//!
//! ```console
//! $ cargo run -p scoreline-cli --example align_diagnose -- \
//!     score.pdf recording.(mp4|mp3|wav) [--dpi N] [--cache DIR]
//! ```

use std::path::PathBuf;

use scoreline_pdf_input::{
    audiveris_command, default_omr_backend, pdf_to_notes, OmrBackend, TranscribeOptions,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: align_diagnose <score.pdf> <recording.(mp4|mp3|wav)> \
                 [--dpi N] [--cache DIR] [--omr auto|oemer|audiveris]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let audio = args.next().ok_or(usage)?;

    let mut options = TranscribeOptions::default();
    let rest = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--dpi" => {
                options.dpi = rest.get(index + 1).ok_or("--dpi needs a value")?.parse()?;
                index += 1;
            }
            "--cache" => {
                options.cache_dir = Some(PathBuf::from(
                    rest.get(index + 1).ok_or("--cache needs a value")?,
                ));
                index += 1;
            }
            "--omr" => {
                options.omr = match rest.get(index + 1).ok_or("--omr needs a value")?.as_str() {
                    "auto" => default_omr_backend(),
                    "oemer" => OmrBackend::Oemer,
                    "audiveris" => OmrBackend::Audiveris(audiveris_command()),
                    other => {
                        return Err(
                            format!("--omr must be auto, oemer or audiveris, got {other}").into(),
                        )
                    }
                };
                index += 1;
            }
            other => return Err(format!("unknown flag: {other}").into()),
        }
        index += 1;
    }

    let notes = pdf_to_notes(&pdf, &options)?;
    let score_span = notes.iter().map(|n| n.end_time).fold(0.0_f64, f64::max);
    println!("score: {} notes, span {score_span:.1}s", notes.len());

    let chroma = scoreline_audio_features::extract_chroma_file(&audio)?;
    let hop = chroma.hop_time;
    // Normalized chroma makes even room tone look like a full-energy
    // frame; the pre-normalization salience is what tells silence and
    // a decay tail from sounded notes.
    let peak = chroma.energies.iter().copied().fold(0.0_f32, f32::max);
    let floor = peak * 0.001;
    let first = chroma.energies.iter().position(|energy| *energy >= floor);
    let last = chroma.energies.iter().rposition(|energy| *energy >= floor);
    match (first, last) {
        (Some(first), Some(last)) => println!(
            "recording: {:.1}s total, audible spans {:.1}s–{:.1}s (silence before/after: {:.1}s/{:.1}s)",
            chroma.audio_duration,
            first as f64 * hop,
            last as f64 * hop,
            first as f64 * hop,
            chroma.audio_duration - last as f64 * hop,
        ),
        _ => println!("recording: no audible chroma frames?!"),
    }

    let aligned = scoreline_alignment::align(&notes, &chroma, Default::default())?;
    println!(
        "alignment: overall confidence {:.2} (mean path cost {:.3})",
        aligned.overall_confidence(),
        aligned.mean_path_cost
    );
    let quality = aligned.quality(&chroma);
    println!("quality: {}", quality.summary());
    for failure in quality.failures() {
        println!("  unreliable: {failure}");
    }

    let timeline = &aligned.timeline.notes;
    let audio_span = timeline
        .iter()
        .map(|note| note.audio_end)
        .fold(0.0_f64, f64::max);
    let first_audio = timeline
        .iter()
        .map(|note| note.audio_start)
        .fold(f64::INFINITY, f64::min);
    println!(
        "aligned notes span audio {first_audio:.1}s–{audio_span:.1}s (recording is {:.1}s)",
        chroma.audio_duration
    );

    let mut shifts: Vec<f64> = timeline
        .iter()
        .map(|note| note.audio_start - note.score_start)
        .collect();
    shifts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let pick = |fraction: f64| {
        shifts
            .get(((shifts.len() - 1) as f64 * fraction) as usize)
            .copied()
            .unwrap_or(f64::NAN)
    };
    println!(
        "shift (audio−score): p10 {:+.1}s  median {:+.1}s  p90 {:+.1}s",
        pick(0.1),
        pick(0.5),
        pick(0.9)
    );

    let backwards = timeline
        .windows(2)
        .filter(|pair| pair[1].audio_start < pair[0].audio_start - 1.0)
        .count();
    println!(
        "monotonicity: {} note pairs jump backwards >1s (warp disorder)",
        backwards
    );

    let weak = timeline.iter().filter(|note| note.confidence < 0.3).count();
    println!(
        "confidence: {} of {} notes below 0.3; overall {:.2}",
        weak,
        timeline.len(),
        aligned.overall_confidence()
    );

    // Is the warp actually musical? Two checks against the *identity*
    // mapping (score time = audio time) as the null hypothesis — they
    // judge where the mapping lands, not the raw cosine cost.
    //
    // 1. Attack agreement: real note attacks spike the recording's
    //    chroma flux; do aligned onsets sit on spikes far more often
    //    than identity-mapped ones?
    let flux: Vec<f64> = chroma
        .frames
        .windows(2)
        .map(|pair| {
            pair[1]
                .iter()
                .zip(pair[0].iter())
                .map(|(now, before)| (*now - *before).max(0.0) as f64)
                .sum()
        })
        .collect();
    let mut peaks: Vec<usize> = (1..flux.len() - 1)
        .filter(|&i| {
            let window = &flux[i.saturating_sub(15)..=(i + 15).min(flux.len() - 1)];
            flux[i] == window.iter().copied().fold(0.0_f64, f64::max) && flux[i] > 0.15
        })
        .collect();
    peaks.dedup();
    let near_peak = |time: f64| {
        let frame = (time / hop) as usize;
        peaks
            .iter()
            .any(|&peak| (peak.abs_diff(frame) as f64) * hop <= 0.15)
    };
    let attack = |fraction: f64| {
        let onsets = timeline.iter().step_by(3);
        let hits = onsets
            .map(|note| {
                near_peak(if fraction > 0.5 {
                    note.audio_start
                } else {
                    note.score_start
                }) as usize
            })
            .sum::<usize>();
        let total = timeline.len().div_ceil(3);
        hits as f64 / total as f64
    };
    println!(
        "onsets on attack spikes: aligned {:.0}%  identity {:.0}%",
        attack(1.0) * 100.0,
        attack(0.0) * 100.0,
    );

    // 2. Pitch-class agreement: at each note's midpoint, is the note's
    //    class among the recording frame's top-2 chroma bins?
    let top_classes = |time: f64| {
        let frame = ((time / hop) as usize).min(chroma.frames.len() - 1);
        let mut order: Vec<u8> = (0..12_u8).collect();
        order.sort_by(|a, b| {
            chroma.frames[frame][usize::from(*b)]
                .partial_cmp(&chroma.frames[frame][usize::from(*a)])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        (order[0], order[1])
    };
    let agreement = |identity: bool| {
        let hits = timeline
            .iter()
            .filter(|note| {
                let middle = (note.audio_start + note.audio_end) / 2.0;
                let when = if identity { note.score_start } else { middle };
                let (top, second) = top_classes(when);
                let class = note.pitch % 12;
                class == top || class == second
            })
            .count();
        hits as f64 / timeline.len() as f64
    };
    println!(
        "pitch class in recording's top-2: aligned {:.0}%  identity {:.0}%",
        agreement(false) * 100.0,
        agreement(true) * 100.0,
    );

    // Sample points: what's actually sounding in the recording vs what
    // the timeline says is sounding. Eyeballable ground truth.
    let class_names = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let active_classes = |time: f64| {
        let frame = ((time / hop) as usize).min(chroma.frames.len() - 1);
        let max = chroma.frames[frame].iter().copied().fold(0.0_f32, f32::max);
        let mut classes: Vec<&str> = chroma.frames[frame]
            .iter()
            .enumerate()
            .filter(|(_, value)| **value > max * 0.35)
            .map(|(index, _)| class_names[index])
            .collect();
        classes.sort();
        classes
    };
    let sounding_notes = |time: f64| {
        let mut classes: Vec<&str> = timeline
            .iter()
            .filter(|note| note.audio_start <= time && time < note.audio_end)
            .map(|note| class_names[(note.pitch % 12) as usize])
            .collect();
        classes.sort();
        classes.dedup();
        classes
    };
    println!("sample points (recording classes | timeline classes):");
    for t in [15.0, 45.0, 75.0, 105.0, 135.0, 165.0, 195.0] {
        println!(
            "  {t:>5.1}s  {:<20} | {}",
            active_classes(t).join(" "),
            sounding_notes(t).join(" ")
        );
    }

    // Confidence by score quintile: is the alignment uniformly poor, or
    // does it fall apart in one region (e.g. where OMR hallucinated)?
    for quintile in 0..5_usize {
        let start = timeline.len() * quintile / 5;
        let end = timeline.len() * (quintile + 1) / 5;
        let slice = &timeline[start..end.max(start + 1)];
        let mean = slice.iter().map(|n| n.confidence as f64).sum::<f64>() / slice.len() as f64;
        println!(
            "  score {:>4.0}%–{:>4.0}%: mean note confidence {:.2} ({:.0}s–{:.1}s)",
            quintile as f64 * 20.0,
            (quintile + 1) as f64 * 20.0,
            mean,
            slice.first().map_or(0.0, |n| n.audio_start),
            slice.last().map_or(0.0, |n| n.audio_end),
        );
    }

    Ok(())
}
