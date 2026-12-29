//! Renders one Falling-style frame from a MIDI file to a PPM image.
//!
//! ```console
//! $ cargo run -p scoreline-render --example render_frame -- song.mid \
//!     --time 4.0 --size 1280x720 --out /tmp/opencode/frame.ppm
//! ```

use scoreline_core::{AlignedNoteEvent, AlignedTimeline, FallingStyle, RenderConfig};
use scoreline_render::layout::QuadKind;
use scoreline_render::{StyleContext, falling_quads};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let midi_path = args.next().ok_or("usage: render_frame <song.mid> [--time t] [--size WxH] [--out path.ppm]")?;

    let mut time = None;
    let mut size = (1280, 720);
    let mut out = std::path::PathBuf::from("frame.ppm");
    let mut falling_style = FallingStyle::Classic;
    let args = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--time" => {
                time = Some(args[index + 1].parse::<f64>()?);
                index += 2;
            }
            "--size" => {
                let (w, h) = args[index + 1].split_once('x').ok_or("--size wants WxH")?;
                size = (w.parse::<u32>()?, h.parse::<u32>()?);
                index += 2;
            }
            "--out" => {
                out = args[index + 1].clone().into();
                index += 2;
            }
            "--style" => {
                falling_style = FallingStyle::parse(&args[index + 1])
                    .ok_or("--style wants classic, neon, minimal, or rousseau")?;
                index += 2;
            }
            other => return Err(format!("unknown flag: {other}").into()),
        }
    }

    let parsed = scoreline_midi_input::parse_midi_file(&midi_path)?;
    let duration = parsed.notes.iter().map(|n| n.end_time).fold(0.0_f64, f64::max);
    println!(
        "'{midi_path}': {} notes, score length {duration:.2}s",
        parsed.notes.len()
    );

    // Identity timeline (score time = audio time) — visualization debug
    // view. Real previews consume an aligned timeline the same way.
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

    let time = time.unwrap_or_else(|| (duration * 0.25).min(4.0));
    let config = RenderConfig {
        falling_style,
        ..RenderConfig::default()
    };
    let context = StyleContext {
        timeline: &timeline,
        config: &config,
        canvas: (size.0 as f32, size.1 as f32),
        now: time,
    };
    let quads = falling_quads(&context);
    let lit = quads
        .iter()
        .filter(|q| q.kind == QuadKind::KeyLit || q.kind == QuadKind::KeyboardWhite || q.kind == QuadKind::KeyboardBlack)
        .filter(|q| q.color.r > 0.6)
        .count();
    let bodies = quads
        .iter()
        .filter(|q| q.kind == QuadKind::NoteBody)
        .count();
    println!(
        "t={time:.2}s ({falling_style:?}) → {} quads: {bodies} notes, {lit} bright keys",
        quads.len()
    );

    let renderer = scoreline_render::Renderer::new()?;
    let frame = renderer.paint_rgba(config.theme.background, &quads, size)?;
    frame.write_ppm(&out)?;
    println!("wrote {} ({}×{})", out.display(), frame.width, frame.height);

    Ok(())
}
