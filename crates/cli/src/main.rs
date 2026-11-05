//! Scoreline's headless command line: the whole product pipeline in one
//! invocation, driven by the crate-per-stage public APIs.
//!
//! ```console
//! $ scoreline <score.pdf> <recording.(mp4|mov|mkv|mp3|wav|m4a)> [options]
//! ```
//!
//! 1. **transcribe** — scoreline-pdf-input rasterizes the PDF (pdfium)
//!    and runs oemer OMR per page; results are cached per score+DPI so
//!    repeat runs skip the minutes-long inference.
//! 2. **extract** — scoreline-audio-features turns the recording's audio
//!    track into chroma frames (works straight off a video file).
//! 3. **align** — scoreline-alignment's banded DTW maps every score note
//!    into the recording's time axis.
//! 4. **compose** — scoreline-compositing paints the overlay over the
//!    video frames and re-encodes, audio untouched: the sheet-scroll
//!    band (default) or the falling-notes overlay (`--style falling`).

use std::path::PathBuf;

use scoreline_compositing::{ComposeParams, compose_video};
use scoreline_core::{Rect, RenderConfig, StyleType};
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::{DEFAULT_BAND, SheetLayer};

const USAGE: &str = "\
scoreline — sheet-scroll & falling-note overlays for real recordings

usage:
  scoreline <score.pdf> <recording.(mp4|mov|mkv|mp3|wav|m4a)> [options]

options:
  --out <file>      output video path (default: composed.mp4)
  --style <s>       sheet (default: printed score scrolling under a
                    playhead, sounding notes recolored) or falling
                    (Synthesia-style waterfall)
  --start <sec>     compose from this time, with --end (default: whole video)
  --end <sec>       compose up to this time, with --start
  --dpi <n>         PDF rasterization DPI (default: 300)
  --cache <dir>     OMR cache directory (default: per-user cache dir)
  --no-cache        don't read or write any OMR cache
  -h, --help        show this help";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(ParseOutcome::Help) => {
            println!("{USAGE}");
            return Ok(());
        }
        Ok(ParseOutcome::Run(cli)) => cli,
        Err(message) => return Err(format!("{message}\n\n{USAGE}").into()),
    };

    // [1/4] PDF → transcribed score. oemer's per-page inference is
    // minutes-long on a cold cache, so say so before the quiet stretch.
    println!("[1/4] transcribing sheet music (cold OMR cache: minutes per page)…");
    let score = transcribe_score(&cli.pdf, &cli.options)?;
    let notes = &score.notes;
    let score_length = notes
        .iter()
        .map(|note| note.end_time)
        .fold(0.0_f64, f64::max);
    println!(
        "      {} notes, score length {score_length:.1}s",
        notes.len()
    );
    if notes.is_empty() {
        return Err("the score transcribed to no notes — is this really sheet music?".into());
    }

    // [2/4] Recording audio → chroma. Works straight off a video file:
    // symphonia demuxes the container and decodes its audio track.
    println!("[2/4] extracting audio features…");
    let chroma = scoreline_audio_features::extract_chroma_file(&cli.video)?;
    println!(
        "      {} Hz, {:.1}s, {} frames @ {:.1}ms",
        chroma.sample_rate,
        chroma.audio_duration,
        chroma.frame_count(),
        chroma.hop_time * 1000.0
    );

    // [3/4] DTW: score notes ↔ recording chroma.
    println!("[3/4] aligning score to recording…");
    let aligned = scoreline_alignment::align(notes, &chroma, Default::default())?;
    println!(
        "      overall confidence {:.2}",
        aligned.overall_confidence()
    );
    if aligned.overall_confidence() < 0.5 {
        println!("      NOTE: below 0.5 — check that the recording is a performance of this score");
    }

    // [4/4] Overlay + re-encode (original audio passes through).
    // Sheet mode (the default) builds its layer from the score and the
    // alignment's warp path; falling mode composites full-canvas.
    println!("[4/4] composing overlay…");
    let (config, sheet) = if cli.sheet {
        println!("      sheet-scroll band (strip + scroll map)…");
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
    let params = ComposeParams {
        config,
        sheet,
        window: cli.window,
        ..ComposeParams::default()
    };
    let stats = compose_video(&cli.video, &cli.out, &aligned.timeline, params)?;
    println!(
        "      wrote {} ({}×{}, {:.1}s span, {} frames) — original audio passed through",
        cli.out.display(),
        stats.size.0,
        stats.size.1,
        stats.seconds,
        stats.frames_written
    );

    Ok(())
}

/// Everything one invocation asked for.
#[derive(Debug)]
struct Cli {
    pdf: String,
    video: String,
    out: PathBuf,
    /// Composition time window, `(start, end)` seconds.
    window: Option<(f64, f64)>,
    /// Sheet-scroll (true, default) or falling notes.
    sheet: bool,
    options: TranscribeOptions,
}

/// `--help` short-circuits; everything else parses into a [`Cli`].
#[derive(Debug)]
enum ParseOutcome {
    Run(Cli),
    Help,
}

/// Hand-rolled argument parsing (no clap, matching the workspace's
/// examples) — pure and unit-tested, since every flag here has a value
/// that must not be mistaken for the next flag.
fn parse_args<I: Iterator<Item = String>>(args: I) -> Result<ParseOutcome, String> {
    let mut args = args.collect::<Vec<_>>().into_iter();
    let pdf = args
        .next()
        .ok_or("missing <score.pdf>")?;
    if pdf == "-h" || pdf == "--help" {
        return Ok(ParseOutcome::Help);
    }
    let video = args.next().ok_or("missing <recording>")?;

    let mut cli = Cli {
        pdf,
        video,
        out: PathBuf::from("composed.mp4"),
        window: None,
        sheet: true,
        options: TranscribeOptions {
            cache_dir: default_cache_dir(),
            ..TranscribeOptions::default()
        },
    };
    let mut start: Option<f64> = None;
    let mut end: Option<f64> = None;

    let rest = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < rest.len() {
        let value = |flag: &str| -> Result<String, String> {
            rest.get(index + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match rest[index].as_str() {
            "--out" => {
                cli.out = value("--out")?.into();
                index += 1; // consumed the flag's value too — the loop adds the flag itself
            }
            "--style" => {
                cli.sheet = match value("--style")?.as_str() {
                    "sheet" | "horizontal" => true,
                    "falling" => false,
                    other => {
                        return Err(format!("--style wants sheet or falling, got {other}"));
                    }
                };
                index += 1;
            }
            "--start" => {
                start = Some(value("--start")?.parse().map_err(|_| "--start wants a number")?);
                index += 1;
            }
            "--end" => {
                end = Some(value("--end")?.parse().map_err(|_| "--end wants a number")?);
                index += 1;
            }
            "--dpi" => {
                cli.options.dpi = value("--dpi")?.parse().map_err(|_| "--dpi wants a number")?;
                index += 1;
            }
            "--cache" => {
                cli.options.cache_dir = Some(value("--cache")?.into());
                index += 1;
            }
            "--no-cache" => cli.options.cache_dir = None,
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            other => return Err(format!("unknown flag: {other}")),
        }
        index += 1;
    }
    cli.window = match (start, end) {
        (None, None) => None,
        (Some(s), Some(e)) => Some((s, e)),
        _ => return Err("--start and --end go together".into()),
    };
    Ok(ParseOutcome::Run(cli))
}

/// The per-user OMR cache location, per platform: XDG on Linux, the
/// user's local app-data on Windows. `None` (no cache) when not even a
/// home directory is discoverable — the pipeline still works, just
/// re-transcribes every run.
fn default_cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))?;
    Some(base.join("scoreline").join("omr"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        match parse_args(args.iter().map(|arg| arg.to_string())).expect("parses") {
            ParseOutcome::Run(cli) => cli,
            ParseOutcome::Help => panic!("unexpected help"),
        }
    }

    #[test]
    fn positional_args_and_defaults() {
        let cli = parse(&["s.pdf", "r.mp4"]);
        assert_eq!(cli.pdf, "s.pdf");
        assert_eq!(cli.video, "r.mp4");
        assert_eq!(cli.out, PathBuf::from("composed.mp4"));
        assert!(cli.window.is_none());
        assert_eq!(cli.options.dpi, 300);
    }

    #[test]
    fn flag_values_are_consumed_as_values() {
        // The regression: `--out x.mp4` must swallow `x.mp4` as a value,
        // not leave it to be re-parsed as a positional flag.
        let cli = parse(&["s.pdf", "r.mp4", "--out", "x.mp4", "--dpi", "200"]);
        assert_eq!(cli.out, PathBuf::from("x.mp4"));
        assert_eq!(cli.options.dpi, 200);
    }

    #[test]
    fn window_needs_both_ends() {
        assert!(parse(&["s.pdf", "r.mp4", "--start", "2", "--end", "7"])
            .window
            .is_some());
        assert!(parse_args(
            ["s.pdf", "r.mp4", "--start", "2"]
                .iter()
                .map(|arg| arg.to_string())
        )
        .is_err());
    }

    #[test]
    fn cache_flag_overrides_default_and_no_cache_clears() {
        let cli = parse(&["s.pdf", "r.mp4", "--cache", "/tmp/omr"]);
        assert_eq!(cli.options.cache_dir, Some(PathBuf::from("/tmp/omr")));
        let cli = parse(&["s.pdf", "r.mp4", "--no-cache"]);
        assert_eq!(cli.options.cache_dir, None);
    }

    #[test]
    fn style_defaults_to_sheet_and_falling_opts_out() {
        assert!(parse(&["s.pdf", "r.mp4"]).sheet, "sheet is the default");
        assert!(parse(&["s.pdf", "r.mp4", "--style", "sheet"]).sheet);
        assert!(!parse(&["s.pdf", "r.mp4", "--style", "falling"]).sheet);
        let message = |args: &[&str]| {
            parse_args(args.iter().map(|arg| arg.to_string())).expect_err("errors")
        };
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--style", "pulse"]),
            "--style wants sheet or falling, got pulse"
        );
        assert_eq!(message(&["s.pdf", "r.mp4", "--style"]), "--style needs a value");
    }

    #[test]
    fn errors_are_precise() {
        let message = |args: &[&str]| {
            parse_args(args.iter().map(|arg| arg.to_string())).expect_err("errors")
        };
        assert_eq!(message(&[]), "missing <score.pdf>");
        assert_eq!(message(&["s.pdf"]), "missing <recording>");
        assert_eq!(message(&["s.pdf", "r.mp4", "--wat"]), "unknown flag: --wat");
        assert_eq!(message(&["s.pdf", "r.mp4", "--out"]), "--out needs a value");
    }

    #[test]
    fn help_short_circuits() {
        let forms: &[&[&str]] = &[&["--help"], &["-h"], &["-h", "s.pdf"]];
        for form in forms {
            assert!(matches!(
                parse_args(form.iter().map(|arg: &&str| arg.to_string())),
                Ok(ParseOutcome::Help)
            ));
        }
    }
}
