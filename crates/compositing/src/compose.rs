//! The compositing pipeline: decode → lay out → paint → blend → encode.
//!
//! [`compose_video`] drives a whole export in one call:
//!
//! 1. **probe** the source — stream metadata (fps fills the encoder's
//!    options when unset).
//! 2. **decode** the source's video frames (RGBA8, seconds timestamps).
//! 3. per frame, by style: the sheet-scroll band draws onto the frame
//!    in place (CPU), or **falling_quads** for `now = frame.time` is
//!    **painted** by the GPU with a transparent clear — the renderer's
//!    premultiplied overlay contract — and **blended** onto the decoded
//!    frame (pure math from [`crate::blend`], tested separately).
//! 4. **encode** the composited frame, with the source's audio track
//!    passed through (registered before the first frame, as the muxer
//!    requires).
//!
//! An optional time window bounds composition (e.g. a 10-second preview):
//! both video frames and audio packets are trimmed to the window and
//! rebased so the window start becomes output time zero.

use std::path::Path;

use scoreline_core::{AlignedTimeline, Color, RenderConfig, StyleType};
use scoreline_render::{falling_quads, Renderer, StyleContext};
use scoreline_sheet::SheetLayer;
use scoreline_video_io::{probe, VideoDecoder, VideoEncoder, VideoEncoderOptions};

use crate::blend::overlay_onto;
use crate::CompositingError;

/// Everything one compositing run needs beyond sources and outputs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ComposeParams {
    /// Visualization style/theme/position the overlay is laid out with.
    /// The normalized `position` region is resolved against the video's
    /// pixel dimensions.
    pub config: RenderConfig,
    /// The sheet-scroll layer for `StyleType::Horizontal` runs: the
    /// re-flowed strip, scroll map, and highlight windows, built once
    /// from the transcribed score and the aligned timeline. Required
    /// when `config.style` is `Horizontal`, ignored otherwise.
    pub sheet: Option<SheetLayer>,
    /// Source-video time window to composite, `(start, end)` seconds.
    /// `None` composites the whole video. Frames are decoded from the
    /// keyframe at-or-before `start` and stop once past `end`; output
    /// video and audio timestamps are rebased so `start` maps to zero.
    pub window: Option<(f64, f64)>,
    /// Encoder settings; `fps` defaults from the source's own frame rate
    /// when left unset here.
    pub encoder: VideoEncoderOptions,
    /// Decode frames downscaled to fit inside this box (aspect kept),
    /// so draft renders do their compositing on small frames. `None`
    /// decodes at the source's resolution.
    pub decode_size: Option<(u32, u32)>,
}

/// What one compositing run produced.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ComposeStats {
    /// Composited (and encoded) frames.
    pub frames_written: u64,
    /// Length of the composed span: last − first frame time (0.0 when no
    /// frames fell inside the window).
    pub seconds: f64,
    /// Output frame dimensions, px.
    pub size: (u32, u32),
}

/// Composites the aligned timeline's visualization over `source`'s
/// video frames and encodes the result (original audio passed through,
/// trimmed and rebased with the video when a window is set) to `output`.
///
/// Style decides the paint path: `StyleType::Horizontal` draws the
/// sheet-scroll band from `params.sheet` (pure CPU — no GPU adapter
/// needed), everything else paints the falling-notes overlay on the
/// GPU. On headless machines without a GPU adapter the falling path
/// fails with
/// [`CompositingError::Render`]([`scoreline_render::RenderError::NoAdapter`]).
pub fn compose_video(
    source: impl AsRef<Path>,
    output: impl AsRef<Path>,
    timeline: &AlignedTimeline,
    params: ComposeParams,
) -> Result<ComposeStats, CompositingError> {
    let source = source.as_ref();
    let output = output.as_ref();

    // Cheap parameter validation first: invalid windows and a missing
    // sheet layer must error before any GPU/FFmpeg work so callers get
    // the precise error.
    let (window_start, window_end) = match params.window {
        None => (None, None),
        Some((start, end))
            if start.is_finite() && end.is_finite() && start >= 0.0 && end >= start =>
        {
            (Some(start), Some(end))
        }
        Some((start, end)) => return Err(CompositingError::InvalidWindow { start, end }),
    };
    let config = params.config;
    let sheet = match config.style {
        StyleType::Horizontal => Some(params.sheet.ok_or(CompositingError::SheetLayerMissing)?),
        _ => None,
    };

    let info = probe::probe(source)?;
    let source_fps = info.video().map_or(0.0, |video| video.fps);

    let mut decoder = match params.decode_size {
        Some(max_size) => VideoDecoder::open_scaled(source, max_size)?,
        None => VideoDecoder::open(source)?,
    };
    let (width, height) = decoder.dimensions();

    // The GPU painter is only needed by the falling path, and created
    // before the output file so a missing adapter fails the call
    // without leaving a half-written export. The sheet path paints on
    // the CPU and never touches the GPU.
    let renderer = if sheet.is_none() {
        Some(Renderer::new()?)
    } else {
        None
    };

    let mut encoder_options = params.encoder;
    if encoder_options.fps.is_none() && source_fps > 0.0 {
        encoder_options.fps = Some(source_fps);
    }

    let mut encoder = VideoEncoder::create(output, (width, height), encoder_options)?;
    // The audio must be registered before the first frame — the muxer
    // writes its header on the first write_frame (see VideoEncoder).
    // A composition window trims the clip: both tracks are rebased so
    // the window start becomes zero and nothing outside it is muxed.
    let window_origin = window_start.unwrap_or(0.0);
    match (window_start, window_end) {
        (Some(start), Some(end)) => encoder.pass_audio_through_window(source, start, end)?,
        _ => encoder.pass_audio_through(source)?,
    }

    if let Some(start) = window_start.filter(|start| *start > 0.0) {
        // Optimistic keyframe seek; frames the decoder still emits before
        // `start` are filtered out by the decoder itself.
        decoder.seek_to(start)?;
    }

    let mut stats = ComposeStats {
        frames_written: 0,
        seconds: 0.0,
        size: (width, height),
    };
    let mut first_time: Option<f64> = None;

    for decoded in decoder.by_ref() {
        let frame = decoded?;
        if let Some(end) = window_end {
            if frame.time > end {
                break;
            }
        }

        let mut base = frame.pixels;
        if let Some(sheet) = &sheet {
            // Sheet-scroll: the band draws over the frame on the CPU —
            // paper over the video, ink highlighted as notes sound.
            sheet.draw(
                &mut base,
                (width, height),
                config.position,
                frame.time,
                &config,
            );
        } else {
            // Falling: GPU-painted overlay blended onto the frame.
            let context = StyleContext {
                timeline,
                config: &config,
                canvas: (width as f32, height as f32),
                now: frame.time,
            };
            let quads = falling_quads(&context);
            let overlay = renderer
                .as_ref()
                .expect("falling style implies a renderer")
                .paint_rgba(Color::TRANSPARENT, &quads, (width, height))?;
            overlay_onto(&mut base, &overlay.pixels)?;
        }
        let output_time = if window_start.is_some() {
            (frame.time - window_origin).max(0.0)
        } else {
            frame.time
        };
        encoder.write_frame(&base, output_time)?;

        let first = *first_time.get_or_insert(frame.time);
        stats.seconds = frame.time - first;
        stats.frames_written += 1;
    }

    encoder.finish()?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_windows_are_rejected_before_any_io() {
        // Bad windows fail immediately — no GPU, no files, no decoder.
        for window in [
            Some((-1.0, 2.0)),     // negative start
            Some((3.0, 1.0)),      // end before start
            Some((f64::NAN, 2.0)), // non-finite
            Some((0.0, f64::NAN)),
        ] {
            let params = ComposeParams {
                window,
                ..ComposeParams::default()
            };
            let timeline = AlignedTimeline::new(vec![], 10.0, 44_100, vec![]);
            let result = compose_video(
                "definitely-missing.mp4",
                "also-missing.mp4",
                &timeline,
                params,
            );
            assert!(
                matches!(result, Err(CompositingError::InvalidWindow { .. })),
                "{window:?} must be rejected"
            );
        }
    }

    #[test]
    fn horizontal_style_without_sheet_is_rejected_before_any_io() {
        // Sheet-scroll needs its layer; the missing-source paths would
        // fail later with a vaguer error, so the style/layer mismatch
        // must win.
        let params = ComposeParams {
            config: RenderConfig {
                style: StyleType::Horizontal,
                ..RenderConfig::default()
            },
            sheet: None,
            ..ComposeParams::default()
        };
        let timeline = AlignedTimeline::new(vec![], 10.0, 44_100, vec![]);
        let result = compose_video(
            "definitely-missing.mp4",
            "also-missing.mp4",
            &timeline,
            params,
        );
        assert!(
            matches!(result, Err(CompositingError::SheetLayerMissing)),
            "got {result:?}"
        );
    }
}
