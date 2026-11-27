//! Video decoding: a file's first video stream → RGBA8 frames.
//!
//! [`VideoDecoder`] pulls packets, decodes them, converts each raw frame
//! (typically YUV420P) to RGBA with swscale and yields [`VideoFrame`]s with
//! **seconds** timestamps. Seeking is best-effort — playback resumes at the
//! keyframe at-or-before the requested time, and frames earlier than the
//! requested time are filtered out, so callers see a clean, monotonically
//! increasing timeline.
//!
//! Audio decoding is deliberately *not* here: chroma extraction (Step 3)
//! owns symphonia, and encoded audio is passed through untouched at muxing
//! time (see `encode`).

use std::collections::VecDeque;
use std::path::Path;

use ffmpeg_next as ffmpeg;
use ffmpeg_next::format::{context::Input, Pixel};
use ffmpeg_next::frame;
use ffmpeg_next::software::scaling;
use ffmpeg_next::Rational;

use crate::probe::ff;
use crate::VideoError;

/// One decoded video frame: tight RGBA8, top row first.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoFrame {
    /// Count of frames yielded so far (0-based, resets on seek).
    pub index: u64,
    /// Presentation timestamp in seconds.
    pub time: f64,
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, RGBA (ffmpeg's `AV_PIX_FMT_RGBA` order).
    pub pixels: Vec<u8>,
}

/// Sequential decoder over one file's video stream.
pub struct VideoDecoder {
    ictx: Input,
    decoder: ffmpeg::codec::decoder::Video,
    stream_index: usize,
    /// The stream's time base; decoded frame PTS convert through this.
    time_base: Rational,
    /// YUV/whatever → RGBA converter. Built from the *first decoded
    /// frame*, not from the header: files whose codec parameters are
    /// still unspecified at open (a seek-trimmed export whose stream
    /// starts mid-GOP is one) abort inside swscale if the scaler is
    /// built from the open-time guess.
    scaler: Option<scaling::Context>,
    /// The pixel format the current `scaler` was built for.
    scaler_format: Option<Pixel>,
    scale_src: frame::Video,
    scale_dst: frame::Video,
    /// Encoded dimensions from the stream parameters.
    width: u32,
    height: u32,
    fps: f64,
    /// Duration hint from the container, seconds.
    duration: f64,
    /// Frames with `time − 1e-6 < min_time` are skipped (set by seek).
    min_time: f64,
    /// Frames the decoder has completed but the iterator hasn't returned
    /// yet. Decoding can complete several frames per packet (B-frame
    /// reordering, end-of-input flush), so they queue here.
    pending: VecDeque<VideoFrame>,
    /// Definitively out of packets → drain the decoder then stop.
    eof: bool,
    /// Draining has yielded its last frame.
    done: bool,
    next_index: u64,
}

impl VideoDecoder {
    /// Opens `path` and prepares to decode its first video stream.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, VideoError> {
        Self::open_stream(path, None)
    }

    /// Same, with every decoded frame rescaled to fit inside `max_size`
    /// (aspect preserved) during swscale — the cheap path preview renders
    /// take so 1080p sources decode into ~480p frames.
    pub fn open_scaled(path: impl AsRef<Path>, max_size: (u32, u32)) -> Result<Self, VideoError> {
        let (max_w, max_h) = max_size;
        let decoder = Self::open(path)?;
        let (w, h) = (decoder.width, decoder.height);
        if w == 0 || h == 0 || (w <= max_w && h <= max_h) {
            return Ok(decoder);
        }
        // Fit inside both limits (the smaller ratio wins), then ceil so
        // rounding never overshoots the box. Works for portrait video
        // too, where the larger source side is the height.
        let scale = (f64::from(max_w) / f64::from(w))
            .min(f64::from(max_h) / f64::from(h));
        let mut target = decoder;
        // Even dimensions — yuv420 encoders and swscale both prefer them.
        target.width = ((f64::from(w) * scale).ceil() as u32).max(2) & !1;
        target.height = ((f64::from(h) * scale).ceil() as u32).max(2) & !1;
        // The scaler writes into `scale_dst`; it must be sized for the
        // target, not the source, or the row stride and reported
        // dimensions disagree with the pixels.
        target.scale_dst = frame::Video::new(Pixel::RGBA, target.width, target.height);
        Ok(target)
    }

    /// Same, pinning a particular stream index (validated to be video).
    pub fn open_stream(
        path: impl AsRef<Path>,
        stream_index: Option<usize>,
    ) -> Result<Self, VideoError> {
        let path = path.as_ref();
        ffmpeg::init().map_err(ff)?;
        let ictx = ffmpeg::format::input(path).map_err(ff)?;

        // All stream-bound work happens under a short borrow; the decoder
        // context itself is owned and outlives it.
        let (stream_index, time_base, fps, duration, decoder) = {
            let stream = match stream_index {
                Some(index) => ictx
                    .stream(index)
                    .ok_or_else(|| VideoError::NoVideoStream(path.display().to_string()))?,
                None => ictx
                    .streams()
                    .best(ffmpeg::media::Type::Video)
                    .ok_or_else(|| VideoError::NoVideoStream(path.display().to_string()))?,
            };
            if stream.parameters().medium() != ffmpeg::media::Type::Video {
                return Err(VideoError::NoVideoStream(path.display().to_string()));
            }

            let time_base = stream.time_base();
            let fps = if stream.avg_frame_rate().denominator() > 0 {
                f64::from(stream.avg_frame_rate().numerator())
                    / f64::from(stream.avg_frame_rate().denominator())
            } else {
                0.0
            };
            let duration = if ictx.duration() > 0 {
                ictx.duration() as f64 / 1_000_000.0
            } else {
                0.0
            };

            let decoder = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
                .map_err(ff)?
                .decoder()
                .video()
                .map_err(ff)?;

            (stream.index(), time_base, fps, duration, decoder)
        };

        let (width, height) = (decoder.width(), decoder.height());

        // The pixel format is whatever the first decoded frame says;
        // `receive_frame` replaces `scale_src`'s contents wholesale, so
        // its open-time format is a placeholder only.
        let scale_src = frame::Video::new(Pixel::RGBA, width, height);
        let scale_dst = frame::Video::new(Pixel::RGBA, width, height);

        Ok(Self {
            ictx,
            decoder,
            stream_index,
            time_base,
            scaler: None,
            scaler_format: None,
            scale_src,
            scale_dst,
            width,
            height,
            fps,
            duration,
            pending: VecDeque::new(),
            min_time: 0.0,
            eof: false,
            done: false,
            next_index: 0,
        })
    }

    /// Encoded frame dimensions.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Average frame rate of the underlying stream (0.0 when unknown).
    pub fn fps(&self) -> f64 {
        self.fps
    }

    /// Container duration hint, seconds.
    pub fn duration(&self) -> f64 {
        self.duration
    }

    /// Jumps (optimistically, to the keyframe at-or-before `seconds`) and
    /// filters away everything the decoder still emits before that time.
    /// The iterator then continues seamlessly from there.
    pub fn seek_to(&mut self, seconds: f64) -> Result<(), VideoError> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err(VideoError::Ffmpeg(format!(
                "seek time must be a non-negative number of seconds, got {seconds}"
            )));
        }
        // `Input::seek` targets the default stream (stream index −1, in
        // AV_TIME_BASE microseconds); all streams stay in sync because the
        // demuxer seeks to a common keyframe boundary.
        self.ictx
            .seek((seconds * 1_000_000.0).round() as i64, ..)
            .map_err(ff)?;
        self.decoder.flush();
        self.min_time = seconds;
        self.pending.clear();
        self.eof = false;
        self.done = false;
        self.next_index = 0;
        Ok(())
    }

    /// One unit of decoder progress: pull a packet from the demuxer and
    /// harvest whatever frames became ready. At end of stream, switches to
    /// draining the decoder instead. The `eof`/`done` flags carry the
    /// state between calls.
    fn step(&mut self) -> Result<(), VideoError> {
        if self.eof {
            return self.drain_decoder();
        }
        // A fresh iterator per call resumes where the previous one left
        // off: the demuxer's read position lives in the C context, not in
        // the wrapper.
        let mut packets = self.ictx.packets();
        match packets.next() {
            None => {
                self.eof = true;
            }
            Some((stream, packet)) => {
                if stream.index() == self.stream_index {
                    self.decoder.send_packet(&packet).map_err(ff)?;
                }
                self.harvest()?;
            }
        }
        Ok(())
    }

    /// Moves every frame the decoder has completed into `pending`.
    fn harvest(&mut self) -> Result<(), VideoError> {
        loop {
            match self.decoder.receive_frame(&mut self.scale_src) {
                Ok(()) => {
                    let pts = self.scale_src.pts().unwrap_or(0);
                    let time = f64::from(self.time_base.numerator()) * pts as f64
                        / f64::from(self.time_base.denominator());
                    self.scale_src.set_kind(ffmpeg::picture::Type::None);
                    self.scale_dst.set_pts(Some(pts));
                    // First frame (or first after a format change) —
                    // now the source format is knowable for real.
                    if self.scaler_format != Some(self.scale_src.format()) {
                        self.scaler_format = Some(self.scale_src.format());
                        self.scaler = Some(
                            scaling::Context::get(
                                self.scale_src.format(),
                                self.scale_src.width(),
                                self.scale_src.height(),
                                Pixel::RGBA,
                                self.width,
                                self.height,
                                scaling::flag::Flags::BILINEAR,
                            )
                            .map_err(ff)?,
                        );
                    }
                    if let Some(scaler) = self.scaler.as_mut() {
                        scaler
                            .run(&self.scale_src, &mut self.scale_dst)
                            .map_err(ff)?;
                    }

                    self.pending.push_back(VideoFrame {
                        index: self.next_index,
                        time,
                        width: self.width,
                        height: self.height,
                        pixels: to_tight_rgba(
                            self.scale_dst.data(0),
                            self.scale_dst.stride(0),
                            self.scale_dst.width(),
                            self.scale_dst.height(),
                        ),
                    });
                    self.next_index += 1;
                }
                // EAGAIN: decoder needs more input; EOF: nothing left. Both
                // simply end the harvest.
                Err(_) => return Ok(()),
            }
        }
    }

    /// Flushes the decoder at end of input so its final buffered frames
    /// are harvested. Idempotent via `done`.
    fn drain_decoder(&mut self) -> Result<(), VideoError> {
        if self.done {
            return Ok(());
        }
        self.decoder.send_eof().map_err(ff)?;
        self.harvest()?;
        self.done = true;
        Ok(())
    }
}

fn to_tight_rgba(padded: &[u8], stride: usize, width: u32, height: u32) -> Vec<u8> {
    let row = width as usize * 4;
    if stride == row {
        return padded[..row * height as usize].to_vec();
    }
    let mut tight = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        let start = y * stride;
        tight.extend_from_slice(&padded[start..start + row]);
    }
    tight
}

impl Iterator for VideoDecoder {
    type Item = Result<VideoFrame, VideoError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            // Queue first: several frames may have completed in one step.
            if let Some(frame) = self.pending.pop_front() {
                if frame.time + 1e-6 >= self.min_time {
                    return Some(Ok(frame));
                }
                // Seek filter: frames decoded before the requested time
                // (keyframe-at-or-before resume) are dropped silently.
                continue;
            }
            if self.done {
                return None;
            }
            if let Err(error) = self.step() {
                self.done = true;
                return Some(Err(error));
            }
        }
    }
}

impl std::fmt::Debug for VideoDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoDecoder")
            .field("stream_index", &self.stream_index)
            .field("time_base", &self.time_base)
            .field("fps", &self.fps)
            .field("duration", &self.duration)
            .finish()
    }
}
