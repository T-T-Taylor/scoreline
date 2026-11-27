//! Scoreline's windowed preview: the aligned overlay playing live, over
//! the artist's own recording — sheet-scroll band by default (the
//! printed notation scrolling under a playhead), falling notes with
//! `--style falling`.
//!
//! ```console
//! $ cargo run -p scoreline-preview --example preview -- \
//!     <score.pdf> <recording.(mp4|mov|mkv|mp3|wav|m4a)> [options]
//! options:
//!   --style <s>   sheet (default) or falling
//!   --dpi <n>     PDF rasterization DPI (default: 300)
//!   --cache <dir> OMR cache directory (default: per-user cache dir)
//!   --no-cache    don't read or write any OMR cache
//! ```
//!
//! The pipeline up to the window is the CLI's: oemer OMR per page →
//! chroma features → banded-DTW alignment. Then instead of re-encoding
//! a new video, this opens a live window driven by the audio clock:
//! frames present as the recording plays — the sheet band scrolls
//! under its playhead (or notes fall toward the strike line) in real
//! time.
//!
//! Headless machines (CI, servers without audio/display) degrade by
//! design: no audio device → silent wall-clock playback; no display →
//! `NoAdapter`-family errors on the falling path, the run exits
//! nonzero with the reason. Sheet-scroll needs no GPU at all. Like the
//! other examples, pdfium must be reachable via `SCORELINE_PDFIUM_LIB`
//! (auto-discovered next to testdata on dev machines).

use std::path::PathBuf;
use std::sync::Arc;

use scoreline_core::{Rect, RenderConfig, StyleType};
use scoreline_pdf_input::{transcribe_score, TranscribeOptions};
use scoreline_preview::player::Preview;
use scoreline_sheet::{SheetLayer, DEFAULT_BAND};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = match parse_args(std::env::args().skip(1))? {
        None => return Ok(()), // printed help
        Some(args) => args,
    };

    // [1/4] PDF → transcribed score (oemer's cold OMR runs for minutes
    // per page). The full score comes through even for falling mode:
    // the extra page images only matter to sheet mode, and keeping one
    // entry point keeps the two paths honest about their shared data.
    println!("[1/4] transcribing sheet music (cold OMR cache: minutes per page)…");
    let score = transcribe_score(&args.pdf, &args.options)?;
    let notes = &score.notes;
    if notes.is_empty() {
        return Err("the score transcribed to no notes — is this really sheet music?".into());
    }
    println!("      {} notes", notes.len());

    // [2/4] Recording audio → chroma.
    println!("[2/4] extracting audio features…");
    let chroma = scoreline_audio_features::extract_chroma_file(&args.video)?;

    // [3/4] DTW: score notes ↔ recording chroma.
    println!("[3/4] aligning score to recording…");
    let aligned = scoreline_alignment::align(notes, &chroma, Default::default())?;
    println!(
        "      overall confidence {:.2}",
        aligned.overall_confidence()
    );

    // Sheet mode builds its layer from the score + warp path; falling
    // mode leaves it out and uses the default full-canvas config.
    let (config, sheet) = if args.sheet {
        println!("      building the sheet band (strip + scroll map)…");
        let layer = SheetLayer::build(&score, &aligned.timeline, score.staves_per_system)?;
        (
            RenderConfig {
                style: StyleType::Horizontal,
                position: DEFAULT_BAND,
                ..RenderConfig::default()
            },
            Some(layer),
        )
    } else {
        (
            RenderConfig {
                style: StyleType::Falling,
                position: Rect::default(),
                ..RenderConfig::default()
            },
            None,
        )
    };

    // [4/4 → live] The window runs until it's closed or the recording
    // ends; audio comes from the recording, paced by the audio clock.
    // The score travels along so the window's look panel can re-lay
    // the strip when its uniform-measures checkbox flips.
    println!("\n[4/4] opening the preview window (close it to stop; H hides the look panel)…");
    let preview = Preview {
        video_path: PathBuf::from(&args.video),
        score_path: Some(PathBuf::from(&args.pdf)),
        timeline: aligned.timeline,
        config,
        sheet,
        uniform_measures: true,
        score: Some(Arc::new(score)),
        controls: None, // window::play installs the panel's controls
        playback: scoreline_preview::playback::Playback::new(),
    };
    Ok(scoreline_preview::window::play(preview)?)
}

fn parse_args<I: Iterator<Item = String>>(
    args: I,
) -> Result<Option<ExampleArgs>, Box<dyn std::error::Error>> {
    let args = args.collect::<Vec<_>>();
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("usage: preview <score.pdf> <recording> [--style sheet|falling] [--dpi <n>] [--cache <dir>] [--no-cache]");
        return Ok(None);
    }
    let [pdf, video, rest @ ..] = &args[..] else {
        return Err("usage: preview <score.pdf> <recording> [options]".into());
    };
    let mut options = TranscribeOptions {
        cache_dir: default_cache_dir(),
        ..TranscribeOptions::default()
    };
    let mut sheet = true; // sheet-scroll is the product's default view
    let mut index = 0;
    while index < rest.len() {
        let value = |flag: &str, index: usize| -> Result<String, String> {
            rest.get(index + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match rest[index].as_str() {
            "--style" => {
                sheet = match value("--style", index)?.as_str() {
                    "sheet" | "horizontal" => true,
                    "falling" => false,
                    other => {
                        return Err(format!("--style wants sheet or falling, got {other}").into())
                    }
                };
                index += 1;
            }
            "--dpi" => {
                options.dpi = value("--dpi", index)?
                    .parse()
                    .map_err(|_| "--dpi wants a number")?;
                index += 1;
            }
            "--cache" => {
                options.cache_dir = Some(value("--cache", index)?.into());
                index += 1;
            }
            "--no-cache" => options.cache_dir = None,
            other => return Err(format!("unknown flag: {other}").into()),
        }
        index += 1;
    }
    Ok(Some(ExampleArgs {
        pdf: pdf.clone(),
        video: video.clone(),
        options,
        sheet,
    }))
}

struct ExampleArgs {
    pdf: String,
    video: String,
    options: TranscribeOptions,
    /// Sheet-scroll (true, default) or falling notes.
    sheet: bool,
}

/// The per-user OMR cache location (same rule as the CLI).
fn default_cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))?;
    Some(base.join("scoreline").join("omr"))
}
