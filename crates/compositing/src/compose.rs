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

use std::path::{Path, PathBuf};

use scoreline_core::{
    crop_at, AlignedTimeline, Color, CropKeyframe, Rect, RenderConfig, StyleType,
};
use scoreline_render::{falling_quads, Renderer, StyleContext};
use scoreline_sheet::SheetLayer;
use scoreline_video_io::{probe, VideoDecoder, VideoEncoder, VideoEncoderOptions};

use crate::blend::overlay_onto;
use crate::timeout::{fade_premultiplied, fade_toward, timeout_phase, TimeoutOverlay, TimeoutPhase};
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
    /// Requested delivery frame size, px. `None` keeps the source
    /// video's dimensions (or the decoder's draft dimensions when
    /// `decode_size` is set). With a draft box, the requested output
    /// is scaled down to fit it (aspect kept, even dimensions).
    pub output_size: Option<(u32, u32)>,
    /// Region of the source video to export, normalized 0.0–1.0
    /// (x, y, width, height). The crop is scaled to fill the output
    /// frame; the overlay is laid out in output-frame coordinates, so
    /// sheet band regions are relative to the cropped/exports frame.
    /// When `crop_keyframes` is non-empty it is only the static fallback
    /// (and unused).
    pub crop: Option<Rect>,
    /// Moving crop-frame keyframes on the source recording's clock
    /// (`time` in seconds before clip-window rebasing). Between
    /// keyframes the crop glides linearly; outside them it holds the
    /// first/last rectangle. Non-empty keyframes take precedence over
    /// `crop`.
    pub crop_keyframes: Vec<CropKeyframe>,
    /// Optional replacement video/image layer. When set, its frames (or
    /// still image) replace the source recording's video picture — the
    /// source still supplies timing and audio. Images and videos are
    /// scaled to cover the source frame, then cropped/scaled to the
    /// output exactly like the source picture would be.
    pub background: Option<PathBuf>,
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
    let validated_output = match params.output_size {
        None => None,
        Some((width, height)) if (2..=8192).contains(&width) && (2..=8192).contains(&height) => {
            Some((width, height))
        }
        Some((width, height)) => {
            return Err(CompositingError::InvalidOutputSize { width, height })
        }
    };
    let crop = match params.crop {
        None => None,
        Some(rect) => {
            if !rect.is_valid_crop() {
                return Err(CompositingError::InvalidCrop {
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                });
            }
            let x = rect.x.clamp(0.0, 1.0);
            let y = rect.y.clamp(0.0, 1.0);
            let width = rect.width.min(1.0 - x).max(1e-4);
            let height = rect.height.min(1.0 - y).max(1e-4);
            Some(Rect { x, y, width, height })
        }
    };
    let mut crop_keyframes = params.crop_keyframes;
    for (index, keyframe) in crop_keyframes.iter().enumerate() {
        if !keyframe.is_valid() {
            return Err(CompositingError::InvalidCropKeyframe {
                index,
                time: keyframe.time,
                x: keyframe.x,
                y: keyframe.y,
                width: keyframe.width,
                height: keyframe.height,
            });
        }
    }
    crop_keyframes.sort_by(|a, b| a.time.total_cmp(&b.time));
    let has_crop = crop.is_some() || !crop_keyframes.is_empty();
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
    let (decoder_width, decoder_height) = decoder.dimensions();
    // Delivery frame: explicit output size, downscaled into the draft
    // decode box when previewing; otherwise source/decoder dimensions.
    let (width, height) = match validated_output {
        Some((requested_w, requested_h)) => match params.decode_size {
            Some((max_w, max_h)) => {
                let scale = (f64::from(max_w) / f64::from(requested_w))
                    .min(f64::from(max_h) / f64::from(requested_h));
                let w = ((f64::from(requested_w) * scale).ceil() as u32).max(2) & !1;
                let h = ((f64::from(requested_h) * scale).ceil() as u32).max(2) & !1;
                (w, h)
            }
            None => (requested_w & !1, requested_h & !1),
        },
        None => (decoder_width, decoder_height),
    };

    // Optional replacement background picture/video, loaded once and
    // fitted to the source decoder frame (before crop/output scaling).
    let mut background = match params.background.as_deref() {
        None => None,
        Some(path) if is_image_path(path) => Some(BackgroundSource::Image(
            load_image_background(path, decoder_width, decoder_height)?,
        )),
        Some(path) => Some(BackgroundSource::Video(BackgroundVideo::new(
            path.to_path_buf(),
            (decoder_width, decoder_height),
            (decoder_width, decoder_height),
        )?)),
    };

    // The GPU painter is only needed by the falling path, and created
    // before the output file so a missing adapter fails the call
    // without leaving a half-written export. The sheet path paints on
    // the CPU and never touches the GPU.
    let renderer = if sheet.is_none() {
        Some(Renderer::new()?)
    } else {
        None
    };

    // Teaser timeout text, rasterized once for this output size. The
    // fade itself is evaluated per frame against output-timeline seconds
    // (so a clipped export counts from the clip's start).
    let timeout_overlay = config
        .timeout_sec
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .and_then(|_| {
            TimeoutOverlay::new(
                &config.timeout_text,
                (width, height),
                config.timeout_text_scale,
                config.timeout_text_style,
                config.timeout_text_color,
                (config.timeout_text_x, config.timeout_text_y),
            )
        });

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

        // Keyframes are pinned to source-recording seconds; clip windows
        // only rebase output timestamps, so the frame follows the same
        // action wherever the clip starts.
        let frame_crop = crop_at(crop, &crop_keyframes, frame.time);
        let needs_resample = has_crop || frame.width != width || frame.height != height;
        let mut base = if let Some(bg) = background.as_mut() {
            match bg {
                BackgroundSource::Image(pixels) => {
                    if !has_crop && decoder_width == width && decoder_height == height {
                        pixels.clone()
                    } else {
                        crop_and_scale(
                            pixels,
                            decoder_width,
                            decoder_height,
                            frame_crop,
                            width,
                            height,
                        )
                    }
                }
                BackgroundSource::Video(video) => {
                    video.advance(frame.time)?;
                    let pixels = video.pixels();
                    if !has_crop && decoder_width == width && decoder_height == height {
                        pixels.to_vec()
                    } else {
                        crop_and_scale(
                            pixels,
                            decoder_width,
                            decoder_height,
                            frame_crop,
                            width,
                            height,
                        )
                    }
                }
            }
        } else if needs_resample {
            crop_and_scale(
                &frame.pixels,
                frame.width,
                frame.height,
                frame_crop,
                width,
                height,
            )
        } else {
            frame.pixels
        };
        let output_time = if window_start.is_some() {
            (frame.time - window_origin).max(0.0)
        } else {
            frame.time
        };
        // The visualization lives only during the performance itself:
        // nothing before the first note after a spoken introduction, and
        // nothing over a spoken outro. The teaser timeout counts from
        // when the music starts (rebased to the clip window), so a
        // recording with a verbal intro does not burn its preview time
        // before any music plays.
        let (show_visualization, phase) = music_frame_state(
            frame.time,
            timeline.music_start,
            timeline.music_end,
            window_origin,
            config.timeout_sec,
        );
        if show_visualization && phase.overlay_alpha > 0.0 {
            if let Some(sheet) = &sheet {
                // Sheet-scroll: the band draws over the frame on the CPU —
                // paper over the video, ink highlighted as notes sound.
                if phase.overlay_alpha >= 1.0 {
                    sheet.draw(
                        &mut base,
                        (width, height),
                        config.position,
                        frame.time,
                        &config,
                    );
                } else {
                    let before = base.clone();
                    sheet.draw(
                        &mut base,
                        (width, height),
                        config.position,
                        frame.time,
                        &config,
                    );
                    fade_toward(&mut base, &before, phase.overlay_alpha);
                }
            } else {
                // Falling: GPU-painted overlay blended onto the frame.
                let context = StyleContext {
                    timeline,
                    config: &config,
                    canvas: (width as f32, height as f32),
                    now: frame.time,
                };
                let quads = falling_quads(&context);
                let mut overlay = renderer
                    .as_ref()
                    .expect("falling style implies a renderer")
                    .paint_rgba(Color::TRANSPARENT, &quads, (width, height))?;
                if phase.overlay_alpha < 1.0 {
                    fade_premultiplied(&mut overlay.pixels, phase.overlay_alpha);
                }
                overlay_onto(&mut base, &overlay.pixels)?;
            }
        }
        if let Some(overlay) = &timeout_overlay {
            if show_visualization && phase.text_alpha > 0.0 {
                overlay.draw(&mut base, (width, height), phase.text_alpha);
            }
        }
        encoder.write_frame(&base, output_time)?;

        let first = *first_time.get_or_insert(frame.time);
        stats.seconds = frame.time - first;
        stats.frames_written += 1;
    }

    encoder.finish()?;
    Ok(stats)
}

/// Frame-level visualization gate and timeout phase on the absolute
/// source clock. `window_origin` is the clip window's start (0 for a
/// full export). The visualization is shown inside
/// `[music_start, music_end]`; the timeout's countdown is anchored at
/// `max(0, music_start - window_origin)` in output time, so it starts
/// when the music does rather than when the video file does. The promo
/// text shares the visualization's music-span gate: once the music ends
/// (a spoken outro, or the end of the recording), no overlay is drawn.
pub fn music_frame_state(
    frame_time: f64,
    music_start: f64,
    music_end: f64,
    window_origin: f64,
    timeout_sec: Option<f32>,
) -> (bool, TimeoutPhase) {
    let music_start = if music_start.is_finite() {
        music_start.max(0.0)
    } else {
        0.0
    };
    let music_end = if music_end.is_finite() {
        music_end.max(music_start)
    } else {
        f64::INFINITY
    };
    let origin = if window_origin.is_finite() {
        window_origin.max(0.0)
    } else {
        0.0
    };
    let show_visualization =
        frame_time + 1e-9 >= music_start && frame_time <= music_end + 1e-9;
    if !show_visualization {
        return (false, TimeoutPhase::default());
    }
    let output_time = (frame_time - origin).max(0.0);
    let timeout_anchor = (music_start - origin).max(0.0);
    let phase = timeout_phase(output_time - timeout_anchor, timeout_sec);
    (true, phase)
}

/// Whether a background asset path should be decoded as a still image
/// (anything else is decoded as a video).
fn is_image_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp")
    )
}

/// Decodes a still image and fits it to `width × height` with cover
/// semantics (fill the frame, crop the overflow, never distort).
fn load_image_background(
    path: &Path,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, CompositingError> {
    let decoded = image::open(path).map_err(|error| {
        CompositingError::Background(format!("cannot decode image {}: {error}", path.display()))
    })?;
    let rgba = decoded.to_rgba8();
    let (src_w, src_h) = rgba.dimensions();
    Ok(cover_fit(rgba.as_raw(), src_w, src_h, width, height))
}

/// Fits a source RGBA image into `dst_w × dst_h` preserving aspect by
/// center-cropping the overflow (CSS `object-fit: cover`).
fn cover_fit(
    source: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return vec![0; (dst_w as usize) * (dst_h as usize) * 4];
    }
    let src_aspect = src_w as f32 / src_h as f32;
    let dst_aspect = dst_w as f32 / dst_h as f32;
    let crop = if src_aspect > dst_aspect {
        let width = dst_aspect / src_aspect;
        Rect::new((1.0 - width) * 0.5, 0.0, width, 1.0)
    } else {
        let height = src_aspect / dst_aspect;
        Rect::new(0.0, (1.0 - height) * 0.5, 1.0, height)
    };
    crop_and_scale(source, src_w, src_h, crop, dst_w, dst_h)
}

/// A background video looping independently behind the visualization.
struct BackgroundVideo {
    path: PathBuf,
    /// Decode box the video is scaled to fit (its own aspect preserved).
    max_size: (u32, u32),
    /// Frame size the decoded picture is cover-fitted into.
    target: (u32, u32),
    decoder: VideoDecoder,
    /// Container duration hint, seconds (used to loop).
    duration: f64,
    pending: Option<scoreline_video_io::VideoFrame>,
    current: Option<Vec<u8>>,
    last_local: f64,
    eof: bool,
}

impl BackgroundVideo {
    fn new(
        path: PathBuf,
        max_size: (u32, u32),
        target: (u32, u32),
    ) -> Result<Self, CompositingError> {
        let decoder = VideoDecoder::open_scaled(&path, max_size).map_err(|error| {
            CompositingError::Background(format!(
                "cannot open background video {}: {error}",
                path.display()
            ))
        })?;
        let duration = decoder.duration();
        Ok(Self {
            path,
            max_size,
            target,
            decoder,
            duration,
            pending: None,
            current: None,
            last_local: 0.0,
            eof: false,
        })
    }

    fn reopen(&mut self) -> Result<(), CompositingError> {
        self.decoder = VideoDecoder::open_scaled(&self.path, self.max_size).map_err(|error| {
            CompositingError::Background(format!(
                "cannot reopen background video {}: {error}",
                self.path.display()
            ))
        })?;
        self.pending = None;
        self.eof = false;
        Ok(())
    }

    /// Selects the background frame for `time`, looping when the video
    /// is shorter than the recording.
    fn advance(&mut self, time: f64) -> Result<(), CompositingError> {
        let local = if self.duration.is_finite() && self.duration > 0.0 {
            time.rem_euclid(self.duration)
        } else {
            time.max(0.0)
        };
        if local + 1e-6 < self.last_local {
            self.reopen()?;
        }
        loop {
            if self.pending.is_none() && !self.eof {
                match self.decoder.next() {
                    Some(Ok(frame)) => self.pending = Some(frame),
                    Some(Err(error)) => {
                        return Err(CompositingError::Background(format!(
                            "decoding background video {}: {error}",
                            self.path.display()
                        )))
                    }
                    None => self.eof = true,
                }
            }
            let take = self
                .pending
                .as_ref()
                .is_some_and(|frame| frame.time <= local + 1e-6);
            if !take {
                break;
            }
            let frame = self.pending.take().expect("checked Some");
            self.current = Some(cover_fit(
                &frame.pixels,
                frame.width,
                frame.height,
                self.target.0,
                self.target.1,
            ));
        }
        if self.current.is_none() {
            // Stream starts after `local` (e.g. a nonzero first timestamp):
            // use the first available frame rather than a blank layer.
            if self.pending.is_none() && !self.eof {
                match self.decoder.next() {
                    Some(Ok(frame)) => self.pending = Some(frame),
                    Some(Err(error)) => {
                        return Err(CompositingError::Background(format!(
                            "decoding background video {}: {error}",
                            self.path.display()
                        )))
                    }
                    None => self.eof = true,
                }
            }
            if let Some(frame) = self.pending.take() {
                self.current = Some(cover_fit(
                    &frame.pixels,
                    frame.width,
                    frame.height,
                    self.target.0,
                    self.target.1,
                ));
            }
        }
        self.last_local = local;
        if self.current.is_none() {
            return Err(CompositingError::Background(format!(
                "background video {} has no decodable frames",
                self.path.display()
            )));
        }
        Ok(())
    }

    fn pixels(&self) -> &[u8] {
        self.current.as_deref().unwrap_or(&[])
    }
}

enum BackgroundSource {
    Image(Vec<u8>),
    Video(BackgroundVideo),
}

/// Crops a source RGBA frame to the normalized `crop` rectangle and
/// scales it to the exact `out_w × out_h` output frame with bilinear
/// sampling. The crop is clamped defensively; callers validate it.
fn crop_and_scale(
    source: &[u8],
    src_w: u32,
    src_h: u32,
    crop: Rect,
    out_w: u32,
    out_h: u32,
) -> Vec<u8> {
    if src_w == 0 || src_h == 0 || out_w == 0 || out_h == 0 {
        return vec![0; (out_w as usize) * (out_h as usize) * 4];
    }
    if source.len() < src_w as usize * src_h as usize * 4 {
        return vec![0; (out_w as usize) * (out_h as usize) * 4];
    }
    let cx0 = crop.x.clamp(0.0, 1.0) * src_w as f32;
    let cy0 = crop.y.clamp(0.0, 1.0) * src_h as f32;
    let cw = (crop.width.clamp(0.0, 1.0) * src_w as f32).max(1.0);
    let ch = (crop.height.clamp(0.0, 1.0) * src_h as f32).max(1.0);
    let sw = src_w as usize;
    let sh = src_h as usize;
    let ow = out_w as usize;
    let oh = out_h as usize;
    // Precompute the horizontal tap table for the output columns.
    let mut x0_table = Vec::with_capacity(ow);
    let mut x1_table = Vec::with_capacity(ow);
    let mut fx_table = Vec::with_capacity(ow);
    for ox in 0..ow {
        let u = (ox as f32 + 0.5) / ow as f32;
        let sx = (cx0 + u * cw - 0.5).clamp(0.0, (sw - 1) as f32);
        let x0 = sx.floor() as usize;
        let x1 = (x0 + 1).min(sw - 1);
        x0_table.push(x0);
        x1_table.push(x1);
        fx_table.push(sx - x0 as f32);
    }
    let mut out = vec![0u8; ow * oh * 4];
    for oy in 0..oh {
        let v = (oy as f32 + 0.5) / oh as f32;
        let sy = (cy0 + v * ch - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f32;
        let row0 = y0 * sw * 4;
        let row1 = y1 * sw * 4;
        let out_row = oy * ow * 4;
        for ox in 0..ow {
            let x0 = x0_table[ox];
            let x1 = x1_table[ox];
            let fx = fx_table[ox];
            let i00 = row0 + x0 * 4;
            let i01 = row0 + x1 * 4;
            let i10 = row1 + x0 * 4;
            let i11 = row1 + x1 * 4;
            let dst = out_row + ox * 4;
            for c in 0..4 {
                let top = f32::from(source[i00 + c]) * (1.0 - fx)
                    + f32::from(source[i01 + c]) * fx;
                let bottom = f32::from(source[i10 + c]) * (1.0 - fx)
                    + f32::from(source[i11 + c]) * fx;
                let value = top * (1.0 - fy) + bottom * fy;
                out[dst + c] = value.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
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

    #[test]
    fn invalid_output_size_and_crop_are_rejected_before_any_io() {
        let timeline = AlignedTimeline::new(vec![], 10.0, 44_100, vec![]);
        for output_size in [Some((0, 1080)), Some((1920, 1)), Some((9000, 1080))] {
            let params = ComposeParams {
                output_size,
                ..ComposeParams::default()
            };
            let result = compose_video(
                "definitely-missing.mp4",
                "also-missing.mp4",
                &timeline,
                params,
            );
            assert!(
                matches!(result, Err(CompositingError::InvalidOutputSize { .. })),
                "{output_size:?} must be rejected"
            );
        }
        for crop in [
            Rect::new(-0.1, 0.0, 0.5, 0.5),
            Rect::new(0.8, 0.0, 0.5, 0.5),
            Rect::new(0.0, 0.0, 0.0, 0.5),
            Rect::new(f32::NAN, 0.0, 0.5, 0.5),
        ] {
            let params = ComposeParams {
                crop: Some(crop),
                ..ComposeParams::default()
            };
            let result = compose_video(
                "definitely-missing.mp4",
                "also-missing.mp4",
                &timeline,
                params,
            );
            assert!(
                matches!(result, Err(CompositingError::InvalidCrop { .. })),
                "{crop:?} must be rejected"
            );
        }
        for keyframe in [
            CropKeyframe::new(-0.5, Rect::default()),
            CropKeyframe::new(f64::NAN, Rect::default()),
            CropKeyframe::new(1.0, Rect::new(0.8, 0.0, 0.5, 0.5)),
            CropKeyframe::new(1.0, Rect::new(0.0, 0.0, 0.0, 0.5)),
        ] {
            let params = ComposeParams {
                crop_keyframes: vec![keyframe],
                ..ComposeParams::default()
            };
            let result = compose_video(
                "definitely-missing.mp4",
                "also-missing.mp4",
                &timeline,
                params,
            );
            assert!(
                matches!(result, Err(CompositingError::InvalidCropKeyframe { .. })),
                "{keyframe:?} must be rejected"
            );
        }
    }

    #[test]
    fn crop_and_scale_maps_source_quadrants_to_output() {
        // 4×4 source: left half red, right half blue. Crop the right
        // half and scale it to 2×2: every output pixel must be blue.
        let mut source = vec![0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                let i = (y * 4 + x) * 4;
                if x < 2 {
                    source[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
                } else {
                    source[i..i + 4].copy_from_slice(&[0, 0, 255, 255]);
                }
            }
        }
        let out = crop_and_scale(&source, 4, 4, Rect::new(0.5, 0.0, 0.5, 1.0), 2, 2);
        assert_eq!(out.len(), 2 * 2 * 4);
        for pixel in out.chunks_exact(4) {
            assert_eq!(pixel, &[0, 0, 255, 255]);
        }
        // Full-frame scale to 2×2 keeps both halves.
        let full = crop_and_scale(&source, 4, 4, Rect::default(), 2, 2);
        assert_eq!(&full[0..4], &[255, 0, 0, 255]);
        assert_eq!(&full[4..8], &[0, 0, 255, 255]);
    }
    #[test]
    fn music_span_gates_visualization_and_anchors_timeout() {
        // Spoken intro: hidden, timeout clock untouched (even at t=100).
        let (show, phase) = music_frame_state(10.0, 80.0, 166.0, 0.0, Some(30.0));
        assert!(!show);
        assert_eq!(phase, TimeoutPhase::default());
        // At music start: visible, timeout still has its full 30 s.
        let (show, phase) = music_frame_state(80.0, 80.0, 166.0, 0.0, Some(30.0));
        assert!(show);
        assert_eq!(phase, TimeoutPhase::default());
        let (show, phase) = music_frame_state(109.9, 80.0, 166.0, 0.0, Some(30.0));
        assert!(show);
        assert_eq!(phase, TimeoutPhase::default());
        // 30 s after music started (not after the file started): fade begins.
        let (show, phase) = music_frame_state(110.75, 80.0, 166.0, 0.0, Some(30.0));
        assert!(show);
        assert!((phase.overlay_alpha - 0.5).abs() < 1e-5, "got {phase:?}");
        assert!(phase.text_alpha > 0.0);
        // While the promos are on but still before music end, both stay
        // visible.
        let (show, phase) = music_frame_state(165.0, 80.0, 166.0, 0.0, Some(30.0));
        assert!(show);
        assert_eq!(phase.text_alpha, 1.0);
        // After music end: visualization hidden AND promo text hidden —
        // both disappear with the music, not just the visualization.
        let (show, phase) = music_frame_state(170.0, 80.0, 166.0, 0.0, Some(30.0));
        assert!(!show);
        assert_eq!(phase, TimeoutPhase::default());
        assert_eq!(phase.text_alpha, 0.0);
    }

    #[test]
    fn music_timeout_rebases_for_clip_windows() {
        // Clip starts before the music: countdown starts when music
        // starts, rebased to the clip clock.
        let (show, phase) = music_frame_state(84.0, 80.0, 166.0, 70.0, Some(10.0));
        assert!(show);
        assert_eq!(phase, TimeoutPhase::default());
        let (show, phase) = music_frame_state(90.75, 80.0, 166.0, 70.0, Some(10.0));
        assert!(show);
        assert!((phase.overlay_alpha - 0.5).abs() < 1e-5, "got {phase:?}");
        // Clip starts after the music began: anchor clamps to clip start
        // (output time zero), so the countdown begins with the clip.
        let (show, phase) = music_frame_state(109.9, 80.0, 166.0, 100.0, Some(10.0));
        assert!(show);
        assert_eq!(phase, TimeoutPhase::default());
        let (show, phase) = music_frame_state(110.75, 80.0, 166.0, 100.0, Some(10.0));
        assert!(show);
        assert!((phase.overlay_alpha - 0.5).abs() < 1e-5, "got {phase:?}");
        // Before the music inside a clip window: hidden.
        let (show, _) = music_frame_state(75.0, 80.0, 166.0, 70.0, Some(10.0));
        assert!(!show);
    }

}
