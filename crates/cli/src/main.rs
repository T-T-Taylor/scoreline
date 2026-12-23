//! Scoreline's headless command line: the whole product pipeline in
//! one invocation — which is one export job (scoreline-export's
//! `run_job`) whose progress events are printed as they arrive.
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

use scoreline_core::{
    Color, HighlightEffect, Rect, StyleType, Theme, TimeoutTextStyle,
    DEFAULT_TIMEOUT_TEXT_SCALE, DEFAULT_TIMEOUT_TEXT_X, DEFAULT_TIMEOUT_TEXT_Y,
    TIMEOUT_TEXT_SCALE_MAX, TIMEOUT_TEXT_SCALE_MIN,
};
use scoreline_export::{run_job, CancelToken, ExportJob, Progress};
use scoreline_pdf_input::{audiveris_command, default_omr_backend, OmrBackend, TranscribeOptions};
use scoreline_sheet::DEFAULT_BAND;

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

sheet band look (sheet style):
  --highlight <c>[,c]   highlight color(s), #RRGGBB — one per hand/
                        track, cycled when there are more tracks
                        (default: mint #41D1A7 for every track)
  --highlight-effect <e>  how sounding notes and pressed keys light up:
                        glow (default — selected colors), fire (burning
                        embers and flames), sparkle (twinkling sparks),
                        or rainbow (cycling hues)
  --ink <c>             printed ink color (default: black; white ink
                        over a dark paper inverts the sheet)
  --line-color <c>      staff-line color (default: the ink color)
  --paper <c>           paper color behind the staff (default: white)
  --paper-opacity <f>   paper see-through, 0.0–1.0 (default: 1.0);
                        the ink stays strong as the video shows through
  --band-opacity <f>    whole-band opacity, 0.0–1.0 (default: 1.0)
  --band-y <f>          band top, 0.0 (top of frame) – 1.0 (default 0)
  --band-height <f>     band height as a frame fraction (default 0.45;
                        also scales the printed notes)
  --fade <f>            edge feather, 0.0–0.45 of the band height —
                        the band melts into the video (default 0)
  --smoke <f>           smoke behind the notes, 0.0–1.0 — the paper
                        thins unevenly, fog-like (default 0)
  --no-uniform-measures keep each measure's engraved width instead of
                        re-laying measures to equal sizes

teaser timeout (both styles):
  --timeout <sec>       fade the visualization out after this many
                        seconds and show --timeout-text instead
  --timeout-text <t>    promo text shown after the timeout (default: none)
  --timeout-text-scale <f>  size multiplier for the promo text, 0.25–4.0
                        (default: 1.0)
  --timeout-text-style <s>  bold (default), regular, italic, or
                        bold-italic
  --timeout-text-color <c>  promo text color, #RRGGBB (default: #FFFFFF)
  --timeout-text-x <f>  promo card horizontal centre, 0.0–1.0
                        (default: 0.5 = centered)
  --timeout-text-y <f>  promo card vertical centre, 0.0–1.0
                        (default: 0.5 = centered)

input:
  --dpi <n>         PDF rasterization DPI (default: 300)
  --omr <engine>    auto (default), oemer, or audiveris. auto uses
                    Audiveris when its launcher is configured
                    (AUDIVERIS_BIN) or on PATH, else oemer; Audiveris is
                    markedly stronger on engraved PDFs
  --cache <dir>     OMR cache directory (default: per-user cache dir)
  --no-cache        don't read or write any OMR cache
  -h, --help        show this help";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(ParseOutcome::Help) => {
            println!("{USAGE}");
            return Ok(());
        }
        Ok(ParseOutcome::Run(cli)) => *cli,
        Err(message) => return Err(format!("{message}\n\n{USAGE}").into()),
    };

    // The whole pipeline is one export job — the same one the batch
    // queue runs — reported here as typed progress events printed as
    // they arrive.
    let job = ExportJob {
        score: PathBuf::from(&cli.pdf),
        recording: PathBuf::from(&cli.video),
        output: cli.out.clone(),
        style: if cli.sheet {
            StyleType::Horizontal
        } else {
            StyleType::Falling
        },
        window: cli.window,
        transcribe: cli.options,
        theme: cli.theme,
        band: cli.band,
        opacity: cli.opacity,
        uniform_measures: cli.uniform_measures,
        allow_unreliable_alignment: false,
        preview: None,
        output_size: None,
        crop: None,
        crop_keyframes: Vec::new(),
        falling_style: Default::default(),
        background: None,
        timeout_sec: cli.timeout_sec,
        timeout_text: cli.timeout_text.clone(),
        timeout_text_scale: cli.timeout_text_scale,
        timeout_text_style: cli.timeout_text_style,
        timeout_text_color: cli.timeout_text_color,
        timeout_text_x: cli.timeout_text_x,
        timeout_text_y: cli.timeout_text_y,
        encoder_codec: None,
        encoder_threads: None,
    };
    let stats = run_job(
        &job,
        &CancelToken::default(),
        &mut |progress| match progress {
            // oemer's per-page inference is minutes-long on a cold cache,
            // so say so before the quiet stretch.
            Progress::TranscribeStarted => {
                println!("[1/4] transcribing sheet music (cold OMR cache: minutes per page)…")
            }
            Progress::Transcribed {
                notes,
                score_seconds,
            } => println!("      {notes} notes, score length {score_seconds:.1}s"),
            Progress::ExtractStarted => println!("[2/4] extracting audio features…"),
            Progress::Extracted {
                sample_rate,
                seconds,
                frames,
                hop_ms,
            } => println!("      {sample_rate} Hz, {seconds:.1}s, {frames} frames @ {hop_ms:.1}ms"),
            Progress::AlignStarted => println!("[3/4] aligning score to recording…"),
            Progress::Aligned { confidence } => {
                println!("      overall confidence {confidence:.2}");
                if confidence < 0.5 {
                    println!("      NOTE: below 0.5 — check that the recording is a performance of this score");
                }
            }
            Progress::ComposeStarted { sheet } => {
                println!("[4/4] composing overlay…");
                if sheet {
                    println!("      sheet-scroll band (strip + scroll map)…");
                }
            }
            Progress::Composed { .. } => {}
        },
    )?;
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
    /// Look overrides — `None` while no look flag was given (the
    /// default theme travels untouched).
    theme: Option<Theme>,
    /// Band region override from --band-y/--band-height.
    band: Option<Rect>,
    /// Band opacity from --band-opacity.
    opacity: Option<f32>,
    /// Uniform-measure re-layout (on unless --no-uniform-measures).
    uniform_measures: bool,
    /// Teaser timeout seconds after which the visualization fades out.
    timeout_sec: Option<f32>,
    /// Promo text shown after the timeout.
    timeout_text: String,
    /// Size multiplier for the promo text.
    timeout_text_scale: f32,
    /// Font treatment for the promo text.
    timeout_text_style: TimeoutTextStyle,
    /// Color of the promo text.
    timeout_text_color: Color,
    /// Normalized horizontal centre of the promo card (0.5 = centered).
    timeout_text_x: f32,
    /// Normalized vertical centre of the promo card (0.5 = centered).
    timeout_text_y: f32,
}

/// `--help` short-circuits; everything else parses into a [`Cli`].
#[derive(Debug)]
enum ParseOutcome {
    Run(Box<Cli>),
    Help,
}

/// Hand-rolled argument parsing (no clap, matching the workspace's
/// examples) — pure and unit-tested, since every flag here has a value
/// that must not be mistaken for the next flag.
fn parse_args<I: Iterator<Item = String>>(args: I) -> Result<ParseOutcome, String> {
    let mut args = args.collect::<Vec<_>>().into_iter();
    let pdf = args.next().ok_or("missing <score.pdf>")?;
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
            omr: default_omr_backend(),
            ..TranscribeOptions::default()
        },
        theme: None,
        band: None,
        opacity: None,
        uniform_measures: true,
        timeout_sec: None,
        timeout_text: String::new(),
        timeout_text_scale: DEFAULT_TIMEOUT_TEXT_SCALE,
        timeout_text_style: TimeoutTextStyle::Bold,
        timeout_text_color: Color::WHITE,
        timeout_text_x: DEFAULT_TIMEOUT_TEXT_X,
        timeout_text_y: DEFAULT_TIMEOUT_TEXT_Y,
    };
    let mut start: Option<f64> = None;
    let mut end: Option<f64> = None;
    // The theme starts at the default and takes patches from look
    // flags; it only travels on the job once one of them ran.
    let mut theme = Theme::default();
    let mut theme_touched = false;
    let mut band_y: Option<f32> = None;
    let mut band_height: Option<f32> = None;

    // Parses one `#RRGGBB` color or fails with the flag's name.
    let hex_color = |flag: &str, raw: String| -> Result<Color, String> {
        Color::from_hex(raw.trim())
            .ok_or_else(|| format!("{flag} wants a #RRGGBB color, got {raw}"))
    };
    // Parses one 0.0–1.0 fraction or fails with the flag's name.
    let fraction = |flag: &str, raw: String| -> Result<f32, String> {
        raw.trim()
            .parse::<f32>()
            .ok()
            .filter(|v| (0.0..=1.0).contains(v))
            .ok_or_else(|| format!("{flag} wants a number in 0.0–1.0, got {raw}"))
    };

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
                start = Some(
                    value("--start")?
                        .parse()
                        .map_err(|_| "--start wants a number")?,
                );
                index += 1;
            }
            "--end" => {
                end = Some(
                    value("--end")?
                        .parse()
                        .map_err(|_| "--end wants a number")?,
                );
                index += 1;
            }
            "--dpi" => {
                cli.options.dpi = value("--dpi")?
                    .parse()
                    .map_err(|_| "--dpi wants a number")?;
                index += 1;
            }
            "--omr" => {
                cli.options.omr = match value("--omr")?.as_str() {
                    "auto" => default_omr_backend(),
                    "oemer" => OmrBackend::Oemer,
                    "audiveris" => OmrBackend::Audiveris(audiveris_command()),
                    other => {
                        return Err(format!("--omr wants auto, oemer or audiveris, got {other}"));
                    }
                };
                index += 1;
            }
            "--cache" => {
                cli.options.cache_dir = Some(value("--cache")?.into());
                index += 1;
            }
            "--no-cache" => cli.options.cache_dir = None,
            "--highlight" => {
                let raw = value("--highlight")?;
                let mut colors = Vec::new();
                for part in raw.split(',') {
                    colors.push(hex_color("--highlight", part.to_string())?);
                }
                if colors.is_empty() {
                    return Err("--highlight wants at least one color".into());
                }
                theme.note_colors = colors;
                theme_touched = true;
                index += 1;
            }
            "--highlight-effect" => {
                let raw = value("--highlight-effect")?;
                theme.highlight_effect = HighlightEffect::parse(&raw).ok_or_else(|| {
                    format!(
                        "--highlight-effect wants glow, fire, sparkle, or rainbow, got {raw}"
                    )
                })?;
                theme_touched = true;
                index += 1;
            }
            "--ink" => {
                theme.ink_color = hex_color("--ink", value("--ink")?)?;
                theme.line_color = None; // lines follow the ink again
                theme_touched = true;
                index += 1;
            }
            "--line-color" => {
                theme.line_color = Some(hex_color("--line-color", value("--line-color")?)?);
                theme_touched = true;
                index += 1;
            }
            "--paper" => {
                theme.paper_color = hex_color("--paper", value("--paper")?)?;
                theme_touched = true;
                index += 1;
            }
            "--paper-opacity" => {
                theme.paper_opacity = fraction("--paper-opacity", value("--paper-opacity")?)?;
                theme_touched = true;
                index += 1;
            }
            "--fade" => {
                theme.edge_fade = fraction("--fade", value("--fade")?)?;
                theme_touched = true;
                index += 1;
            }
            "--smoke" => {
                theme.smoke = fraction("--smoke", value("--smoke")?)?;
                theme_touched = true;
                index += 1;
            }
            "--band-opacity" => {
                cli.opacity = Some(fraction("--band-opacity", value("--band-opacity")?)?);
                index += 1;
            }
            "--band-y" => {
                band_y = Some(fraction("--band-y", value("--band-y")?)?);
                index += 1;
            }
            "--band-height" => {
                band_height = Some(fraction("--band-height", value("--band-height")?)?);
                index += 1;
            }
            "--no-uniform-measures" => cli.uniform_measures = false,
            "--timeout" => {
                let raw = value("--timeout")?;
                let seconds = raw
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or_else(|| format!("--timeout wants seconds >= 0, got {raw}"))?;
                cli.timeout_sec = Some(seconds);
                index += 1;
            }
            "--timeout-text" => {
                cli.timeout_text = value("--timeout-text")?;
                index += 1;
            }
            "--timeout-text-scale" => {
                let raw = value("--timeout-text-scale")?;
                let scale = raw
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| {
                        v.is_finite()
                            && (TIMEOUT_TEXT_SCALE_MIN..=TIMEOUT_TEXT_SCALE_MAX).contains(v)
                    })
                    .ok_or_else(|| {
                        format!(
                            "--timeout-text-scale wants a number between {TIMEOUT_TEXT_SCALE_MIN} and {TIMEOUT_TEXT_SCALE_MAX}, got {raw}"
                        )
                    })?;
                cli.timeout_text_scale = scale;
                index += 1;
            }
            "--timeout-text-style" => {
                let raw = value("--timeout-text-style")?;
                cli.timeout_text_style = TimeoutTextStyle::parse(&raw).ok_or_else(|| {
                    format!(
                        "--timeout-text-style wants bold, regular, italic, or bold-italic, got {raw}"
                    )
                })?;
                index += 1;
            }
            "--timeout-text-color" => {
                let raw = value("--timeout-text-color")?;
                cli.timeout_text_color = Color::from_hex(&raw).ok_or_else(|| {
                    format!("--timeout-text-color wants a hex color like #RRGGBB, got {raw}")
                })?;
                index += 1;
            }
            "--timeout-text-x" => {
                cli.timeout_text_x = fraction("--timeout-text-x", value("--timeout-text-x")?)?;
                index += 1;
            }
            "--timeout-text-y" => {
                cli.timeout_text_y = fraction("--timeout-text-y", value("--timeout-text-y")?)?;
                index += 1;
            }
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
    if band_y.is_some() || band_height.is_some() {
        let mut band = DEFAULT_BAND;
        if let Some(y) = band_y {
            band.y = y;
        }
        if let Some(h) = band_height {
            band.height = h;
        }
        cli.band = Some(band);
    }
    if theme_touched {
        cli.theme = Some(theme);
    }
    Ok(ParseOutcome::Run(Box::new(cli)))
}

/// The per-user OMR cache location, per platform: XDG on Linux, the
/// user's local app-data on Windows. `None` (no cache) when not even a
/// home directory is discoverable — the pipeline still works, just
/// re-transcribes every run.
fn default_cache_dir() -> Option<PathBuf> {
    scoreline_pdf_input::default_cache_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        match parse_args(args.iter().map(|arg| arg.to_string())).expect("parses") {
            ParseOutcome::Run(cli) => *cli,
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
    fn omr_flag_selects_the_engine() {
        assert_eq!(
            parse(&["s.pdf", "r.mp4"]).options.omr,
            default_omr_backend(),
            "the default is Audiveris when installed, else oemer"
        );
        assert_eq!(
            parse(&["s.pdf", "r.mp4", "--omr", "auto"]).options.omr,
            default_omr_backend()
        );
        assert_eq!(
            parse(&["s.pdf", "r.mp4", "--omr", "oemer"]).options.omr,
            OmrBackend::Oemer
        );
        assert_eq!(
            parse(&["s.pdf", "r.mp4", "--omr", "audiveris"]).options.omr,
            OmrBackend::Audiveris(audiveris_command())
        );
        assert!(parse_args(
            ["s.pdf", "r.mp4", "--omr", "mystery"]
                .iter()
                .map(|arg| arg.to_string())
        )
        .is_err());
    }

    #[test]
    fn style_defaults_to_sheet_and_falling_opts_out() {
        assert!(parse(&["s.pdf", "r.mp4"]).sheet, "sheet is the default");
        assert!(parse(&["s.pdf", "r.mp4", "--style", "sheet"]).sheet);
        assert!(!parse(&["s.pdf", "r.mp4", "--style", "falling"]).sheet);
        let message =
            |args: &[&str]| parse_args(args.iter().map(|arg| arg.to_string())).expect_err("errors");
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--style", "pulse"]),
            "--style wants sheet or falling, got pulse"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--style"]),
            "--style needs a value"
        );
    }

    #[test]
    fn look_flags_default_to_no_theme_override() {
        let cli = parse(&["s.pdf", "r.mp4"]);
        assert!(cli.theme.is_none(), "no look flags, no override");
        assert!(cli.band.is_none());
        assert!(cli.opacity.is_none());
        assert!(cli.uniform_measures, "uniform measures on by default");
    }

    #[test]
    fn look_flags_patch_the_theme() {
        let cli = parse(&[
            "s.pdf",
            "r.mp4",
            "--highlight",
            "#3B82F6,#22C55E",
            "--ink",
            "#FFFFFF",
            "--paper",
            "#111111",
            "--paper-opacity",
            "0.85",
            "--fade",
            "0.2",
            "--smoke",
            "0.5",
            "--line-color",
            "#88CCFF",
        ]);
        let theme = cli.theme.expect("look flags set a theme");
        assert_eq!(theme.note_colors.len(), 2);
        assert_eq!(theme.note_colors[0], Color::from_hex("#3B82F6").unwrap());
        assert_eq!(theme.note_colors[1], Color::from_hex("#22C55E").unwrap());
        assert_eq!(theme.ink_color, Color::from_hex("#FFFFFF").unwrap());
        assert_eq!(theme.paper_color, Color::from_hex("#111111").unwrap());
        assert!((theme.paper_opacity - 0.85).abs() < 1e-6);
        assert!((theme.edge_fade - 0.2).abs() < 1e-6);
        assert!((theme.smoke - 0.5).abs() < 1e-6);
        assert_eq!(theme.line_color, Some(Color::from_hex("#88CCFF").unwrap()));
        assert_eq!(theme.highlight_effect, HighlightEffect::Glow);

        let cli = parse(&["s.pdf", "r.mp4", "--highlight-effect", "fire"]);
        assert_eq!(
            cli.theme.expect("effect sets a theme").highlight_effect,
            HighlightEffect::Fire
        );
        let message =
            |args: &[&str]| parse_args(args.iter().map(|arg| arg.to_string())).expect_err("errors");
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--highlight-effect", "comet"]),
            "--highlight-effect wants glow, fire, sparkle, or rainbow, got comet"
        );
    }

    #[test]
    fn ink_resets_the_line_color_and_line_color_repins_it() {
        // --ink alone: lines follow the new ink. --line-color after
        // --ink: the explicit line color wins; --ink after
        // --line-color resets (the LAST flag decides).
        let cli = parse(&["s.pdf", "r.mp4", "--ink", "#00FF00"]);
        assert_eq!(
            cli.theme.expect("theme").line_color,
            None,
            "lines follow the ink"
        );
        let cli = parse(&[
            "s.pdf",
            "r.mp4",
            "--ink",
            "#000000",
            "--line-color",
            "#FFFFFF",
        ]);
        assert_eq!(
            cli.theme.expect("theme").line_color,
            Some(Color::from_hex("#FFFFFF").unwrap()),
            "--line-color after --ink pins the lines"
        );
        let cli = parse(&[
            "s.pdf",
            "r.mp4",
            "--line-color",
            "#FFFFFF",
            "--ink",
            "#000000",
        ]);
        assert_eq!(
            cli.theme.expect("theme").line_color,
            None,
            "--ink after --line-color re-follows the ink"
        );
    }

    #[test]
    fn band_flags_build_the_rect() {
        let cli = parse(&["s.pdf", "r.mp4", "--band-y", "0.1", "--band-height", "0.3"]);
        assert_eq!(cli.band, Some(Rect::new(0.0, 0.1, 1.0, 0.3)));
        let cli = parse(&[
            "s.pdf",
            "r.mp4",
            "--band-height",
            "0.6",
            "--band-opacity",
            "0.7",
        ]);
        assert_eq!(
            cli.band,
            Some(Rect::new(0.0, DEFAULT_BAND.y, 1.0, 0.6))
        );
        assert!((cli.opacity.expect("opacity") - 0.7).abs() < 1e-6);
    }

    #[test]
    fn timeout_flags_parse_and_validate() {
        let cli = parse(&[
            "s.pdf",
            "r.mp4",
            "--timeout",
            "30",
            "--timeout-text",
            "More at example.com",
            "--timeout-text-scale",
            "1.5",
            "--timeout-text-style",
            "italic",
            "--timeout-text-color",
            "#FFD166",
            "--timeout-text-x",
            "0.25",
            "--timeout-text-y",
            "0.8",
        ]);
        assert_eq!(cli.timeout_sec, Some(30.0));
        assert_eq!(cli.timeout_text, "More at example.com");
        assert_eq!(cli.timeout_text_scale, 1.5);
        assert_eq!(cli.timeout_text_style, TimeoutTextStyle::Italic);
        assert_eq!(cli.timeout_text_color, Color::from_hex("#FFD166").unwrap());
        assert_eq!(cli.timeout_text_x, 0.25);
        assert_eq!(cli.timeout_text_y, 0.8);
        let message =
            |args: &[&str]| parse_args(args.iter().map(|arg| arg.to_string())).expect_err("errors");
        assert_eq!(message(&["s.pdf", "r.mp4", "--timeout"]), "--timeout needs a value");
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--timeout", "-1"]),
            "--timeout wants seconds >= 0, got -1"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--timeout", "soon"]),
            "--timeout wants seconds >= 0, got soon"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--timeout-text-scale", "9"]),
            "--timeout-text-scale wants a number between 0.25 and 4, got 9"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--timeout-text-scale", "big"]),
            "--timeout-text-scale wants a number between 0.25 and 4, got big"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--timeout-text-style", "comic"]),
            "--timeout-text-style wants bold, regular, italic, or bold-italic, got comic"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--timeout-text-color", "red"]),
            "--timeout-text-color wants a hex color like #RRGGBB, got red"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--timeout-text-x", "1.5"]),
            "--timeout-text-x wants a number in 0.0–1.0, got 1.5"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--timeout-text-y", "north"]),
            "--timeout-text-y wants a number in 0.0–1.0, got north"
        );
    }

    #[test]
    fn no_uniform_measures_turns_the_warp_off() {
        assert!(parse(&["s.pdf", "r.mp4"]).uniform_measures);
        assert!(!parse(&["s.pdf", "r.mp4", "--no-uniform-measures"]).uniform_measures);
    }

    #[test]
    fn look_value_errors_are_precise() {
        let message =
            |args: &[&str]| parse_args(args.iter().map(|arg| arg.to_string())).expect_err("errors");
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--paper", "white"]),
            "--paper wants a #RRGGBB color, got white"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--smoke", "2.0"]),
            "--smoke wants a number in 0.0–1.0, got 2.0"
        );
        assert_eq!(
            message(&["s.pdf", "r.mp4", "--fade"]),
            "--fade needs a value"
        );
    }

    #[test]
    fn errors_are_precise() {
        let message =
            |args: &[&str]| parse_args(args.iter().map(|arg| arg.to_string())).expect_err("errors");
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
