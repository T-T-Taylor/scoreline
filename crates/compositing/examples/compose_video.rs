//! Composites the falling-notes visualization over a real video and
//! encodes the result with the original audio passed through.
//!
//! Uses an identity timeline (score time = audio time) — the same
//! visualization debug view as `render_frame`. Real exports consume an
//! aligned timeline from Step 4; `compose_video` is agnostic to where the
//! timeline came from.
//!
//! ```console
//! $ cargo run -p scoreline-compositing --example compose_video -- \
//!     song.mid performance.mp4 --out composed.mp4 [--start 0.0 --end 10.0]
//! ```

use scoreline_compositing::{ComposeParams, compose_video};
use scoreline_core::{AlignedNoteEvent, AlignedTimeline};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage =
        "usage: compose_video <song.mid> <video.mp4> [--out out.mp4] [--start s --end s]";
    let mut args = std::env::args().skip(1);
    let midi_path = args.next().ok_or(usage)?;
    let video_path = args.next().ok_or(usage)?;

    let mut out = std::path::PathBuf::from("composed.mp4");
    let mut start = None;
    let mut end = None;
    let rest = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--out" => {
                out = rest[index + 1].clone().into();
                index += 2;
            }
            "--start" => {
                start = Some(rest[index + 1].parse::<f64>()?);
                index += 2;
            }
            "--end" => {
                end = Some(rest[index + 1].parse::<f64>()?);
                index += 2;
            }
            other => return Err(format!("unknown flag: {other}").into()),
        }
    }
    let window = match (start, end) {
        (None, None) => None,
        (Some(s), Some(e)) => Some((s, e)),
        _ => return Err("--start and --end go together".into()),
    };

    let parsed = scoreline_midi_input::parse_midi_file(&midi_path)?;
    let duration = parsed
        .notes
        .iter()
        .map(|note| note.end_time)
        .fold(0.0_f64, f64::max);
    println!(
        "'{midi_path}': {} notes, score length {duration:.2}s",
        parsed.notes.len()
    );

    // Identity timeline (score time = audio time) — see render_frame.
    let notes: Vec<AlignedNoteEvent> = parsed
        .notes
        .iter()
        .map(|note| AlignedNoteEvent {
            pitch: note.pitch,
            audio_start: note.start_time,
            audio_end: note.end_time,
            score_start: note.start_time,
            score_end: note.end_time,
            velocity: note.velocity,
            track: note.track,
            confidence: 1.0,
        })
        .collect();
    let timeline = AlignedTimeline::new(notes, duration, 44_100, vec![]);

    let params = ComposeParams {
        window,
        ..ComposeParams::default()
    };
    let stats = compose_video(&video_path, &out, &timeline, params)?;
    println!(
        "wrote {} ({}×{}, {:.2}s span, {} frames) — original audio passed through",
        out.display(),
        stats.size.0,
        stats.size.1,
        stats.seconds,
        stats.frames_written
    );

    Ok(())
}
