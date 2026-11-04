//! Scoreline's windowed preview: the aligned falling-notes overlay
//! playing live, over the artist's own recording — sheet music from a
//! PDF, video and audio straight from the video file.
//!
//! ```console
//! $ cargo run -p scoreline-preview --example preview -- \
//!     <score.pdf> <recording.(mp4|mov|mkv|mp3|wav|m4a)> [options]
//! options:
//!   --dpi <n>     PDF rasterization DPI (default: 300)
//!   --cache <dir> OMR cache directory (default: per-user cache dir)
//!   --no-cache    don't read or write any OMR cache
//! ```
//!
//! The pipeline up to the window is the CLI's: oemer OMR per page →
//! chroma features → banded-DTW alignment. Then instead of re-encoding
//! a new video, this opens a live window driven by the audio clock:
//! frames present as the recording plays; notes fall toward the strike
//! line in real time.
//!
//! Headless machines (CI, servers without audio/display) degrade by
//! design: no audio device → silent wall-clock playback; no display →
//! `NoAdapter`-family errors, the run exits nonzero with the reason.
//! Like the other examples, pdfium must be reachable via
//! `SCORELINE_PDFIUM_LIB`.

use std::path::PathBuf;

use scoreline_pdf_input::{TranscribeOptions, pdf_to_notes};
use scoreline_preview::player::Preview;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = match parse_args(std::env::args().skip(1))? {
        None => return Ok(()), // printed help
        Some(args) => args,
    };

    // [1/3] PDF → notes (oemer's cold OMR runs for minutes per page).
    println!("[1/3] transcribing sheet music (cold OMR cache: minutes per page)…");
    let notes = pdf_to_notes(&args.pdf, &args.options)?;
    if notes.is_empty() {
        return Err("the score transcribed to no notes — is this really sheet music?".into());
    }
    println!("      {} notes", notes.len());

    // [2/3] Recording audio → chroma.
    println!("[2/3] extracting audio features…");
    let chroma = scoreline_audio_features::extract_chroma_file(&args.video)?;

    // [3/3] DTW: score notes ↔ recording chroma.
    println!("[3/3] aligning score to recording…");
    let aligned = scoreline_alignment::align(&notes, &chroma, Default::default())?;
    println!(
        "      overall confidence {:.2}",
        aligned.overall_confidence()
    );

    // [4/3 → live] The window runs until it's closed or the recording
    // ends; audio comes from the recording, paced by the audio clock.
    println!("\n[4/4] opening the preview window (close it to stop)…");
    let preview = Preview {
        video_path: PathBuf::from(&args.video),
        timeline: aligned.timeline,
        config: scoreline_core::RenderConfig::default(),
    };
    Ok(scoreline_preview::window::play(preview)?)
}

fn parse_args<I: Iterator<Item = String>>(
    args: I,
) -> Result<Option<ExampleArgs>, Box<dyn std::error::Error>> {
    let args = args.collect::<Vec<_>>();
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("usage: preview <score.pdf> <recording> [--dpi <n>] [--cache <dir>] [--no-cache]");
        return Ok(None);
    }
    let [pdf, video, rest @ ..] = &args[..] else {
        return Err("usage: preview <score.pdf> <recording> [options]".into());
    };
    let mut options = TranscribeOptions {
        cache_dir: default_cache_dir(),
        ..TranscribeOptions::default()
    };
    let mut index = 0;
    while index < rest.len() {
        let value = |flag: &str, index: usize| -> Result<String, String> {
            rest.get(index + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match rest[index].as_str() {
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
    }))
}

struct ExampleArgs {
    pdf: String,
    video: String,
    options: TranscribeOptions,
}

/// The per-user OMR cache location (same rule as the CLI).
fn default_cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))?;
    Some(base.join("scoreline").join("omr"))
}
