//! Aligned-synth probe: renders the aligned timeline — every note the
//! DTW placed in audio time — as audible tones, so timing can be judged
//! by ear instead of through pixel audits.
//!
//! The WAV spans the *full* recording duration, so it can be played
//! alongside the composed video with both clocks staying in sync. What
//! to listen for:
//!
//! * **flam** — a synth note lands just before/after the recording's
//!   own note: the warp map runs ahead of or behind the performance,
//!   and the flam widens as drift grows.
//! * **stutter** — a note repeats, skips, or hiccups: the warp jumped
//!   there (typically the recording plays material the score lacks).
//! * **clash** — a synth pitch the recording doesn't have: a
//!   transcription error, or unnotated material.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example synth_wav -- \
//!     score.pdf recording.mp4 [--cache DIR] [--out FILE] [--from SEC] \
//!     [--to SEC] [--min-confidence F] [--level F]
//! ```

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::f64::consts::TAU;

use scoreline_alignment::align;
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: synth_wav <score.pdf> <recording.(mp4|mp3|…)> [--cache DIR] \
                 [--out FILE] [--from SEC] [--to SEC] [--min-confidence F] [--level F]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let recording = args.next().ok_or(usage)?;

    let mut cache: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut from = 0.0_f64;
    let mut to = f64::INFINITY;
    let mut min_confidence = 0.0_f64;
    let mut level = 0.85_f64;
    let rest = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(
                    rest.get(index + 1).ok_or("--cache needs a value")?,
                ));
                index += 1;
            }
            "--out" => {
                out = Some(PathBuf::from(
                    rest.get(index + 1).ok_or("--out needs a value")?,
                ));
                index += 1;
            }
            "--from" => {
                from = rest.get(index + 1).ok_or("--from needs a value")?.parse()?;
                index += 1;
            }
            "--to" => {
                to = rest.get(index + 1).ok_or("--to needs a value")?.parse()?;
                index += 1;
            }
            "--min-confidence" => {
                min_confidence = rest
                    .get(index + 1)
                    .ok_or("--min-confidence needs a value")?
                    .parse()?;
                index += 1;
            }
            "--level" => {
                level = rest.get(index + 1).ok_or("--level needs a value")?.parse()?;
                index += 1;
            }
            other => return Err(format!("unknown flag: {other}").into()),
        }
        index += 1;
    }

    let options = TranscribeOptions {
        cache_dir: cache,
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    println!("extracting chroma…");
    let chroma = scoreline_audio_features::extract_chroma_file(&recording)?;
    println!("aligning… (the DTW takes a few minutes)");
    // Printed-duration truth, same as the export pipeline: hollow
    // heads override OMR's duration splits before alignment.
    let (notes, _strip) =
        scoreline_sheet::notes_with_printed_durations(&score, score.staves_per_system)?;
    let aligned = align(&notes, &chroma, Default::default())?;

    let rate = if aligned.timeline.sample_rate > 0 {
        aligned.timeline.sample_rate
    } else {
        44_100
    };
    let total = chroma.audio_duration.max(
        aligned
            .timeline
            .notes
            .iter()
            .map(|note| note.audio_end)
            .fold(0.0, f64::max),
    );

    // Piano-ish tones at each note's exact audio window: fundamental
    // plus harmonics (k = 2..5 at 1/k), 10 ms attack, a gentle sag to
    // 55% by the note's end, 10 ms release. Onsets stay crisp — flam
    // is heard at the attack, not the sustain.
    let rate_f = f64::from(rate);
    let attack = 0.010 * rate_f;
    let release = 0.010 * rate_f;
    let mut samples = vec![0.0_f32; (total * rate_f).ceil() as usize];
    let mut rendered = 0_usize;
    for note in &aligned.timeline.notes {
        if note.audio_start < from || note.audio_start > to {
            continue;
        }
        if f64::from(note.confidence) < min_confidence {
            continue;
        }
        let start = note.audio_start.clamp(0.0, total);
        let end = note.audio_end.clamp(start, total);
        let duration = end - start;
        if duration <= 0.0 {
            continue;
        }
        let frequency = 440.0 * ((f64::from(note.pitch) - 69.0) / 12.0).exp2();
        let gain = f64::from(note.velocity) / 127.0;
        let first = (start * rate_f).floor() as usize;
        let last_excl = ((end * rate_f).ceil() as usize).min(samples.len());
        for (offset, sample) in samples[first..last_excl].iter_mut().enumerate() {
            let i = first + offset;
            let t = i as f64 / rate_f;
            let into = t - start;
            let envelope = ((into / attack).min((end - t) / release)).clamp(0.0, 1.0);
            let decay = 1.0 - 0.45 * (into / duration).clamp(0.0, 1.0);
            let mut value = 0.0_f64;
            for k in 1..=5_u32 {
                value += (TAU * frequency * k as f64 * t).sin() / k as f64;
            }
            *sample += (gain * decay * envelope * value) as f32;
        }
        rendered += 1;
    }

    // Peak-normalize so the densest chord can't clip.
    let peak = samples.iter().fold(0.0_f32, |max, &s| max.max(s.abs()));
    let scale = if peak > 1e-9 { (level / f64::from(peak)) as f32 } else { 1.0 };
    let pcm: Vec<i16> = samples
        .iter()
        .map(|&s| ((s * scale) * 32_767.0).clamp(-32_767.0, 32_767.0) as i16)
        .collect();

    let out = out.unwrap_or_else(|| {
        let stem = Path::new(&recording)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("synth");
        PathBuf::from(format!("{stem}.synth.wav"))
    });
    write_wav(&out, rate, &pcm)?;

    println!(
        "rendered {}/{} notes ({:.0}–{:.2}s window, min confidence {min_confidence:.2}) → {}",
        rendered,
        aligned.timeline.notes.len(),
        from,
        to.min(total),
        out.display(),
    );
    println!(
        "{} spans the full recording ({total:.2}s, {rate} Hz, 16-bit mono) — \
         play it alongside the video and the clocks stay in sync",
        out.display(),
    );
    Ok(())
}

/// Writes 16-bit little-endian mono PCM with a minimal RIFF/WAVE header.
fn write_wav(path: &Path, rate: u32, pcm: &[i16]) -> std::io::Result<()> {
    let data_len = (pcm.len() * 2) as u32;
    let mut out = BufWriter::new(std::fs::File::create(path)?);
    out.write_all(b"RIFF")?;
    out.write_all(&(36 + data_len).to_le_bytes())?;
    out.write_all(b"WAVE")?;
    out.write_all(b"fmt ")?;
    out.write_all(&16_u32.to_le_bytes())?;
    out.write_all(&1_u16.to_le_bytes())?; // PCM
    out.write_all(&1_u16.to_le_bytes())?; // mono
    out.write_all(&rate.to_le_bytes())?;
    out.write_all(&(rate * 2).to_le_bytes())?;
    out.write_all(&2_u16.to_le_bytes())?;
    out.write_all(&16_u16.to_le_bytes())?;
    out.write_all(b"data")?;
    out.write_all(&data_len.to_le_bytes())?;
    for &sample in pcm {
        out.write_all(&sample.to_le_bytes())?;
    }
    out.flush()
}
