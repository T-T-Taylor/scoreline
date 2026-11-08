//! Scroll-vs-alignment cross-check on a real score+recording: for a
//! spread of audio times, prints the measure the scroll map places at
//! the playhead against the measure the *sounding notes* (whose audio
//! windows come from the same alignment) occupy on the strip. When the
//! two disagree, the scroll map's warp lookup is broken and the output
//! says by how much.
//!
//! ```console
//! $ cargo run -p scoreline-sheet --release --example scroll_check -- \
//!     score.pdf recording.mp4 --cache ~/.cache/scoreline/omr
//! ```

use scoreline_alignment::{box_smooth, synthesized_score_chroma};
use scoreline_core::AlignedTimeline;
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::SheetLayer;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or("usage: scroll_check <pdf> <recording> [--cache <dir>]")?;
    let video = args.next().ok_or("missing <recording>")?;
    let mut cache = None;
    let mut window = 2048_usize;
    let mut rest = args.collect::<Vec<_>>();
    while let Some(pos) = rest.iter().position(|arg| arg == "--cache") {
        cache = Some(rest.remove(pos + 1).clone());
        rest.remove(pos);
    }
    while let Some(pos) = rest.iter().position(|arg| arg == "--window") {
        window = rest.remove(pos + 1).parse()?;
        rest.remove(pos);
    }
    let render_control = rest.iter().any(|arg| arg == "--render-control");
    rest.retain(|arg| arg != "--render-control");

    println!("transcribing…");
    let options = TranscribeOptions {
        cache_dir: cache.map(std::path::PathBuf::from),
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    println!("{} notes, score span {:.1}s", score.notes.len(), score.notes.last().map_or(0.0, |n| n.end_time));

    println!("extracting chroma (window {window})…");
    let chroma = scoreline_audio_features::extract_chroma_file_with(
        &video,
        scoreline_audio_features::ChromaOptions {
            window_size: window,
            ..Default::default()
        },
    )?;
    println!("aligning…");
    let aligned = scoreline_alignment::align(&score.notes, &chroma, Default::default())?;
    let timeline: &AlignedTimeline = &aligned.timeline;
    println!(
        "audio {:.1}s, warp {} → {} frames (path {} points)",
        timeline.audio_duration,
        timeline.warp_path.first().copied().map_or(0, |p| p.0),
        timeline.warp_path.last().copied().map_or(0, |p| p.0),
        timeline.warp_path.len(),
    );

    // Warp sanity: monotone in both axes? score coverage? where do the
    // sampled score frames stop?
    let path = &timeline.warp_path;
    let max_score = path.iter().map(|&(s, _)| s).max().unwrap_or(0);
    let max_audio = path.iter().map(|&(_, a)| a).max().unwrap_or(0);
    let mut score_back = 0_usize;
    let mut audio_back = 0_usize;
    for pair in path.windows(2) {
        if pair[1].0 < pair[0].0 {
            score_back += 1;
        }
        if pair[1].1 < pair[0].1 {
            audio_back += 1;
        }
    }
    let distinct_score = {
        let mut frames: Vec<usize> = path.iter().map(|&(s, _)| s).collect();
        frames.sort_unstable();
        frames.dedup();
        frames
    };
    println!(
        "warp: max_score {max_score}, max_audio {max_audio}, backward steps score {score_back}/audio {audio_back}, distinct score frames {} (last {})",
        distinct_score.len(),
        distinct_score.last().copied().unwrap_or(0),
    );
    println!(
        "warp tail: {:?}\nwarp around score 3700: {:?}",
        &path[path.len().saturating_sub(5)..],
        path.iter().find(|&&(s, _)| s == 3700),
    );

    if let (Some(&(first_score, first_audio)), Some(&(last_score, last_audio))) =
        (timeline.warp_path.first(), timeline.warp_path.last())
    {
        println!(
            "warp ends: score frame {last_score} ≈ {:.2}s, audio frame {last_audio} ≈ {:.2}s (start {first_score}/{first_audio})",
            last_score as f64 * timeline.audio_duration
                / timeline.warp_path.iter().map(|&(_, a)| a).max().unwrap_or(1) as f64,
            last_audio as f64 * timeline.audio_duration
                / timeline.warp_path.iter().map(|&(_, a)| a).max().unwrap_or(1) as f64,
        );
    }

    let layer = SheetLayer::build(&score, timeline, score.staves_per_system)?;
    let strip = layer.strip();

    // Knot diagnostics: where the scroll anchors actually landed.
    let knots = layer.scroll_knots();
    println!("\n{} knots; first 3, a middle sample, last 3:", knots.len());
    let middle = knots.len() / 2;
    for knot in knots.iter().take(3).chain(&knots[middle..middle + 3]).chain(&knots[knots.len().saturating_sub(3)..]) {
        println!("  t={:7.2}  x={:7.0}", knot.time, knot.x);
    }
    let gaps: Vec<f64> = knots.windows(2).map(|pair| pair[1].time - pair[0].time).collect();
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for &gap in &gaps {
        min = min.min(gap);
        max = max.max(gap);
    }
    println!("  knot time gaps: min {min:.3}s, max {max:.3}s (last knot t={:.2})", knots.last().map_or(0.0, |k| k.time));

    // Apples-to-apples check: at each sample, the sounding notes' score
    // time picks a box (the one whose score window contains it); the
    // scroll picks a box (the one under the playhead x). The two box
    // indices should never differ by more than the intra-measure skew
    // of the linear knot interpolation (a box or so).
    let box_at_score = |score_time: f64| {
        strip
            .measures
            .iter()
            .position(|box_| score_time < box_.score_end)
            .unwrap_or(strip.measures.len())
    };
    let box_at_x = |x: f64| {
        strip
            .measures
            .iter()
            .position(|box_| x < f64::from(box_.x1))
            .unwrap_or(strip.measures.len())
    };
    let mut worst = 0_usize;
    println!(
        "\n{:>6} {:>8} | {:>14} {:>14} verdict",
        "audio", "strip x", "scroll box", "sounding box"
    );
    for step in 0..=20 {
        let now = timeline.audio_duration * step as f64 / 20.0;
        let x = layer.playhead_x_at(now);
        let scroll_box = box_at_x(x);
        // Judge against the freshest attack: a long note still sounding
        // from two measures back is fine — the playhead tracks measure
        // starts, not every held note.
        let sounding_box = timeline
            .notes
            .iter()
            .rfind(|note| note.audio_start <= now && now < note.audio_end)
            .map(|note| box_at_score(note.score_start));
        let verdict = match sounding_box {
            None => "(rest)".to_string(),
            Some(sounding) => {
                let drift = scroll_box.abs_diff(sounding);
                worst = worst.max(drift);
                if drift <= 1 {
                    "ok".to_string()
                } else {
                    format!("DRIFT {drift} boxes")
                }
            }
        };
        println!(
            "{:6.1} {:8.0} | {:>14} {:>14} {}",
            now,
            x,
            scroll_box,
            sounding_box.map_or("(none)".to_string(), |box_| box_.to_string()),
            verdict,
        );
    }
    println!("\nworst scroll-vs-sounding drift: {worst} boxes");

    // Highlight audit: where do notes drop out of the highlight path?
    // score.notes → aligned (all of them) → strip spot (place_note can
    // skip) → drawn when audio_start <= frame time < audio_end (zero-
    // length or sub-frame windows never render).
    println!("\nhighlight audit:");
    println!("  score notes: {}", score.notes.len());
    println!(
        "  ink objects: {} ({} pixels of surviving ink)",
        strip.objects.len(),
        strip.objects.iter().map(|o| o.pixels.len()).sum::<usize>()
    );
    let filled = strip
        .heads
        .iter()
        .filter(|head| head.kind == scoreline_sheet::HeadKind::Filled)
        .count();
    println!(
        "  noteheads detected: {} ({} filled / {} hollow) against {} score notes",
        strip.heads.len(),
        filled,
        strip.heads.len() - filled,
        score.notes.len()
    );
    println!(
        "  strip: {} spots placed, {} skipped by place_note, {} heads matched ({} unmatched heads), {} snapped to notehead ink, {} chord-completed, {} kept the prediction box",
        strip.notes.iter().flatten().count(),
        strip.skipped_notes,
        strip.heads_matched,
        strip.unmatched_heads,
        strip.ink_snapped,
        strip.chord_completed,
        strip.inkless_notes
    );
    println!(
        "  highlights matched to a spot: {}",
        layer.highlighted_notes()
    );
    let windows: Vec<f64> = timeline
        .notes
        .iter()
        .map(|note| note.audio_end - note.audio_start)
        .collect();
    let zero = windows.iter().filter(|&&w| w < 1e-9).count();
    let subframe = windows
        .iter()
        .filter(|&&w| (1e-9..1.0 / 30.0).contains(&w))
        .count();
    println!("  zero-length windows: {zero}, sub-video-frame (<33ms): {subframe}");
    // Which notes render at 30fps frame times? Mirrors the sheet
    // layer's visibility floor (audio_end.max(start + 3/30)) — that is
    // what viewers actually see.
    let frame_step = 1.0 / 30.0;
    let min_visible = 3.0 / 30.0;
    let mut frames = 0_usize;
    let mut visible_per_note = vec![0_usize; timeline.notes.len()];
    let mut now = 0.0_f64;
    while now <= timeline.audio_duration {
        frames += 1;
        for (index, note) in timeline.notes.iter().enumerate() {
            let end = note.audio_end.max(note.audio_start + min_visible);
            if note.audio_start <= now && now < end {
                visible_per_note[index] += 1;
            }
        }
        now += frame_step;
    }
    let never_visible = visible_per_note.iter().filter(|&&v| v == 0).count();
    let one_or_two = visible_per_note
        .iter()
        .filter(|&&v| v == 1 || v == 2)
        .count();
    println!(
        "  at {frames} frame times (post-floor): {never_visible} notes never visible, {one_or_two} visible in only 1-2 frames"
    );
    // Confidence distribution — how trustworthy are the windows?
    let mut buckets = [0_usize; 5];
    for note in &timeline.notes {
        let bucket = ((note.confidence * 5.0) as usize).min(4);
        buckets[bucket] += 1;
    }
    let low = buckets[0] + buckets[1];
    println!(
        "  confidence: <0.2: {}, 0.2-0.4: {}, 0.4-0.6: {}, 0.6-0.8: {}, 0.8-1.0: {} (below 0.5: {})",
        buckets[0], buckets[1], buckets[2], buckets[3], buckets[4], low
    );
    // For weak notes: is their pitch present anywhere nearby in time?
    // Recovered within ±0.5s → the warp timing is off; absent even
    // within ±2s → the performance genuinely never plays this pitch
    // (arrangement divergence).
    let pattern_of = |pitch: u8| {
        scoreline_alignment::note_chroma_pattern(pitch)
    };
    let presence_at = |pitch: u8, audio_time: f64| -> f64 {
        let pattern = pattern_of(pitch);
        let frame = (audio_time / chroma.hop_time).round() as i64;
        let frames = chroma.frames.len() as i64;
        if frame < 0 || frame >= frames {
            return 0.0;
        }
        let audio_chroma = &chroma.frames[frame as usize];
        let dot: f32 = audio_chroma.iter().zip(&pattern).map(|(a, b)| a * b).sum();
        let na: f32 = audio_chroma.iter().map(|x| x * x).sum::<f32>().sqrt();
        let nb: f32 = pattern.iter().map(|x| x * x).sum::<f32>().sqrt();
        if na > 0.0 && nb > 0.0 {
            f64::from(dot / (na * nb))
        } else {
            0.0
        }
    };
    let mut weak = 0_usize;
    let mut recovered_half = 0_usize;
    let mut recovered_two = 0_usize;
    let mut best_at_half = 0.0_f64;
    let mut best_at_two = 0.0_f64;
    for note in &timeline.notes {
        if note.confidence >= 0.2 {
            continue;
        }
        weak += 1;
        let mid = (note.audio_start + note.audio_end) / 2.0;
        let mut half = 0.0_f64;
        let mut two = 0.0_f64;
        let mut step = -0.5;
        while step <= 0.5 {
            half = half.max(presence_at(note.pitch, mid + step));
            step += 0.05;
        }
        let mut step = -2.0;
        while step <= 2.0 {
            two = two.max(presence_at(note.pitch, mid + step));
            step += 0.1;
        }
        best_at_half += half;
        best_at_two += two;
        if half >= 0.5 {
            recovered_half += 1;
        }
        if two >= 0.5 {
            recovered_two += 1;
        }
    }
    if weak > 0 {
        println!(
            "  weak notes (<0.2): {weak}; pitch present near (±0.5s): {recovered_half}, within ±2s: {recovered_two}; mean best presence ±0.5s {:.2}, ±2s {:.2}",
            best_at_half / weak as f64,
            best_at_two / weak as f64
        );
    }
    // Where does the cosine mismatch live? Accumulate audio vs synth
    // per pitch class at every note midpoint: a class where audio has
    // energy the synth lacks = unmodeled sound (decay/pedal/other);
    // synth energy without audio = misalignment.
    let hop = chroma.hop_time;
    let score_frames = timeline.warp_path.iter().map(|&(s, _)| s).max().unwrap_or(0) + 1;
    let mut synth = synthesized_score_chroma(&score.notes, hop, score_frames);
    box_smooth(&mut synth, 1);
    let mut audio_sum = [0.0_f64; 12];
    let mut synth_sum = [0.0_f64; 12];
    for note in &timeline.notes {
        let score_frame = ((note.score_start + note.score_end) / 2.0 / hop)
            .round()
            .clamp(0.0, score_frames as f64 - 1.0) as usize;
        let audio_frame = timeline
            .warp_path
            .iter()
            .find(|&&(s, _)| s == score_frame)
            .map_or(0, |&(_, a)| a);
        let audio_chroma = &chroma.frames[audio_frame.min(chroma.frames.len() - 1)];
        for class in 0..12 {
            audio_sum[class] += f64::from(audio_chroma[class]);
            synth_sum[class] += f64::from(synth[score_frame][class]);
        }
    }
    let notes_len = timeline.notes.len().max(1) as f64;
    println!("  per-class mean chroma at note midpoints (audio vs synth):");
    for class in 0..12 {
        let (a, s) = (audio_sum[class] / notes_len, synth_sum[class] / notes_len);
        println!(
            "    {:2} {:<3} audio {:.3}  synth {:.3}  gap {:+.3}",
            class,
            scoreline_audio_features::PITCH_CLASSES[class],
            a,
            s,
            a - s
        );
    }
    // Transposition scan: mean cosine between the audio and the synth
    // frame rotated by k semitones. A clear peak at k ≠ 0 means the
    // performance is in a different key than the printed score.
    println!("  transposition scan (mean cosine at midpoints):");
    for shift in 0..12_usize {
        let mut total = 0.0_f64;
        let mut count = 0_usize;
        for note in &timeline.notes {
            let score_frame = ((note.score_start + note.score_end) / 2.0 / hop)
                .round()
                .clamp(0.0, score_frames as f64 - 1.0) as usize;
            let audio_frame = timeline
                .warp_path
                .iter()
                .find(|&&(s, _)| s == score_frame)
                .map_or(0, |&(_, a)| a);
            let audio_chroma = &chroma.frames[audio_frame.min(chroma.frames.len() - 1)];
            // Rotate the synth frame down by `shift` semitones and see
            // if it matches the audio better.
            let rotated: [f32; 12] = std::array::from_fn(|class| {
                synth[score_frame][(class + shift) % 12]
            });
            let dot: f32 = audio_chroma.iter().zip(&rotated).map(|(a, b)| a * b).sum();
            let na: f32 = audio_chroma.iter().map(|x| x * x).sum::<f32>().sqrt();
            let nb: f32 = rotated.iter().map(|x| x * x).sum::<f32>().sqrt();
            if na > 0.0 && nb > 0.0 {
                total += f64::from(dot / (na * nb));
                count += 1;
            }
        }
        if count > 0 {
            println!("    shift {shift:2}: {:.3}", total / count as f64);
        }
    }
    // Confidence over audio time: are the weak notes clustered (local
    // warp failures) or spread out (chroma modeling)?
    const BUCKET_SECONDS: f64 = 10.0;
    let bucket_count =
        ((timeline.audio_duration / BUCKET_SECONDS).ceil() as usize).max(1);
    let mut sums = vec![0.0_f64; bucket_count];
    let mut counts = vec![0_usize; bucket_count];
    for note in &timeline.notes {
        let bucket = ((note.audio_start / BUCKET_SECONDS) as usize).min(bucket_count - 1);
        sums[bucket] += f64::from(note.confidence);
        counts[bucket] += 1;
    }
    // Time-resolved look at the worst bucket: what is the audio
    // actually playing there, and what does the score say should play
    // at the warp-mapped score moment?
    let worst_bucket = sums
        .iter()
        .zip(counts.iter())
        .enumerate()
        .filter(|&(_, (_sum, &count))| count > 0)
        .min_by(|a, b| {
            (a.1.0 / *a.1.1 as f64)
                .partial_cmp(&(b.1.0 / *b.1.1 as f64))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map_or(0, |(i, _)| i);
    // Inverse warp: audio frame → score frame (forward-filled).
    let audio_len = chroma.frames.len();
    let mut score_at_audio = vec![usize::MAX; audio_len];
    for &(score_frame, audio_frame) in &timeline.warp_path {
        if audio_frame < audio_len {
            score_at_audio[audio_frame] = score_frame;
        }
    }
    let mut last = 0_usize;
    for slot in &mut score_at_audio {
        if *slot == usize::MAX {
            *slot = last;
        } else {
            last = *slot;
        }
    }
    let lo = worst_bucket as f64 * BUCKET_SECONDS;
    let hi = lo + BUCKET_SECONDS;
    println!("  worst bucket {lo:.0}-{hi:.0}s, per 2s (top audio classes vs score notes):");
    let mut t = lo;
    while t < hi {
        let frame = ((t / chroma.hop_time).round() as usize).min(audio_len - 1);
        let score_frame = score_at_audio[frame];
        let score_time = score_frame as f64 * chroma.hop_time;
        let mut classes: Vec<(usize, f32)> = chroma
            .frames
            .get(frame)
            .map(|v| v.iter().copied().enumerate().collect())
            .unwrap_or_default();
        classes.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let top: Vec<String> = classes
            .iter()
            .take(5)
            .map(|(c, v)| format!("{} {v:.2}", scoreline_audio_features::PITCH_CLASSES[*c]))
            .collect();
        let sounding: Vec<String> = score
            .notes
            .iter()
            .filter(|n| n.start_time <= score_time && score_time < n.end_time)
            .map(|n| scoreline_audio_features::PITCH_CLASSES[(n.pitch % 12) as usize].to_string())
            .collect();
        println!(
            "    t={t:5.1}s  audio [{}]  score@{score_time:5.1}s [{}]",
            top.join(" "),
            sounding.join(" ")
        );
        t += 2.0;
    }
    println!("  mean confidence by {BUCKET_SECONDS:.0}s audio bucket:");
    for (bucket, (&sum, &count)) in sums.iter().zip(&counts).enumerate() {
        if count == 0 {
            continue;
        }
        let mean = sum / count as f64;
        let bar = "#".repeat((mean * 30.0).round() as usize);
        println!(
            "    {:4.0}-{:<4.0}s {:.2} {bar}",
            bucket as f64 * BUCKET_SECONDS,
            (bucket + 1) as f64 * BUCKET_SECONDS,
            mean
        );
    }

    // Control: render the score itself as audio (harmonic-rich tones)
    // and align against that. When the recording matches the score,
    // the confidence distribution shows the pipeline's ceiling — any
    // weakness here is ours, not the pairing's.
    if render_control {
        println!("\nrender control (score → synthesized performance):");
        const CONTROL_RATE: u32 = 44_100;
        let total = score
            .notes
            .iter()
            .map(|n| n.end_time)
            .fold(0.0_f64, f64::max);
        let mut samples = vec![0.0_f32; (total * f64::from(CONTROL_RATE)).ceil() as usize];
        for note in &score.notes {
            let frequency =
                440.0 * ((f64::from(note.pitch) - 69.0) / 12.0).exp2();
            let first = (note.start_time * f64::from(CONTROL_RATE)) as usize;
            let last_excl = ((note.end_time * f64::from(CONTROL_RATE)) as usize)
                .min(samples.len());
            for (offset, sample) in samples[first..last_excl].iter_mut().enumerate() {
                let t = (first + offset) as f64 / f64::from(CONTROL_RATE);
                let mut value = 0.0_f64;
                for k in 1..=5_u32 {
                    value += (std::f64::consts::TAU
                        * frequency
                        * k as f64
                        * t).sin()
                        / k as f64;
                }
                *sample += value as f32;
            }
        }
        write_wav("/tmp/opencode/scoreline-control.wav", &samples, CONTROL_RATE)?;
        let control_chroma = scoreline_audio_features::extract_chroma_file_with(
            "/tmp/opencode/scoreline-control.wav",
            scoreline_audio_features::ChromaOptions {
                window_size: window,
                ..Default::default()
            },
        )?;
        let control = scoreline_alignment::align(&score.notes, &control_chroma, Default::default())?;
        let mut buckets = [0_usize; 5];
        for aligned in &control.timeline.notes {
            let bucket = ((aligned.confidence * 5.0) as usize).min(4);
            buckets[bucket] += 1;
        }
        let mean: f64 = control
            .timeline
            .notes
            .iter()
            .map(|n| f64::from(n.confidence))
            .sum::<f64>()
            / control.timeline.notes.len().max(1) as f64;
        println!(
            "  matched-pair confidence: mean {mean:.2}, <0.2: {}, 0.2-0.4: {}, 0.4-0.6: {}, 0.6-0.8: {}, 0.8-1.0: {}",
            buckets[0], buckets[1], buckets[2], buckets[3], buckets[4]
        );
    }
    Ok(())
}

/// Minimal PCM16 mono WAV writer for the render control.
fn write_wav(
    path: &str,
    samples: &[f32],
    rate: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    let data_len = (samples.len() * 2) as u32;
    let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
    file.write_all(b"RIFF")?;
    file.write_all(&(36 + data_len).to_le_bytes())?;
    file.write_all(b"WAVEfmt ")?;
    file.write_all(&16_u32.to_le_bytes())?; // PCM chunk size
    file.write_all(&1_u16.to_le_bytes())?; // PCM
    file.write_all(&1_u16.to_le_bytes())?; // mono
    file.write_all(&rate.to_le_bytes())?;
    file.write_all(&(rate * 2).to_le_bytes())?; // byte rate
    file.write_all(&2_u16.to_le_bytes())?; // block align
    file.write_all(&16_u16.to_le_bytes())?; // bits
    file.write_all(b"data")?;
    file.write_all(&data_len.to_le_bytes())?;
    for &sample in samples {
        let clamped = sample.clamp(-1.0, 1.0);
        file.write_all(&((clamped * 32_767.0) as i16).to_le_bytes())?;
    }
    Ok(())
}
