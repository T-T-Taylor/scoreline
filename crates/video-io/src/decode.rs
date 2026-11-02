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

use std::path::Path;

use ffmpeg_next as ffmpeg;
use ffmpeg_next::format::{context::Input, Pixel};
use ffmpeg_next::frame;
use ffmpeg_next::Rational;
use ffmpeg_next::software::scaling;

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
    /// YUV/whatever → RGBA converter, configured from the decoder.
    scaler: scaling::Context,
    scale_src: frame::Video,
    scale_dst: frame::Video,
    fps: f64,
    /// Duration hint from the container, seconds.
    duration: f64,
    /// Frames with `time − 1e-6 < min_time` are skipped (set by seek).
    min_time: f64,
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
        let source_format = decoder.format();

        // Same-dimensions scale: the scaler's only job here is pixel-format
        // conversion into a predictable RGBA layout.
        let scaler = scaling::Context::get(
            source_format,
            width,
            height,
            Pixel::RGBA,
            width,
            height,
            scaling::flag::Flags::BILINEAR,
        )
        .map_err(ff)?;
        let scale_src = ffmpeg::frame::Video::new(source_format, width, height);
        let scale_dst = ffmpeg::frame::Video::new(Pixel::RGBA, width, height);

        Ok(Self {
            ictx,
            decoder,
            stream_index,
            time_base,
            scaler,
            scale_src,
            scale_dst,
            fps,
            duration,
            min_time: 0.0,
            eof: false,
            done: false,
            next_index: 0,
        })
    }

    /// Encoded frame dimensions.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.scale_src.width(), self.scale_src.height())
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
        self.eof = false;
        self.done = false;
        self.next_index = 0;
        Ok(())
    }

    /// Pulls one packet, feeds the decoder and harvests any completed
    /// frames into `out`. Returns false when packets are exhausted.
    fn feed_packets(&mut self, out: &mut Vec<VideoFrame>) -> Result<bool, VideoError> {
        // A fresh iterator per call resumes where the previous one left
        // off: the demuxer's read position lives in the C context, not in
        // the wrapper.
        let mut packets = self.ictx.packets();
        match packets.next() {
            None => {
                self.eof = true;
                Ok(false)
            }
            Some((stream, packet)) => {
                if stream.index() != self.stream_index {
                    return Ok(true);
                }
                self.decoder.send_packet(&packet).map_err(ff)?;
                self.harvest(out)?;
                Ok(true)
            }
        }
    }

    /// Drains the decoder into `out` (overwriting the scratch frame).
    fn harvest(&mut self, out: &mut Vec<VideoFrame>) -> Result<(), VideoError> {
        loop {
            match self.decoder.receive_frame(&mut self.scale_src) {
                Ok(()) => {
                    let pts = self.scale_src.pts().unwrap_or(0);
                    let time =
                        f64::from(self.time_base.numerator()) * pts as f64
                            / f64::from(self.time_base.denominator());
                    self.scale_src.set_kind(ffmpeg::picture::Type::None);
                    self.scale_dst.set_pts(Some(pts));
                    self.scaler.run(&self.scale_src, &mut self.scale_dst).map_err(ff)?;

                    out.push(VideoFrame {
                        index: self.next_index,
                        time,
                        width: self.scale_src.width(),
                        height: self.scale_src.height(),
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

    /// Decodes the remaining packets (draining mode) and yields any final
    /// frames into `out`. Returns whether any frame appeared.
    fn drain_decoder(&mut self, out: &mut Vec<VideoFrame>) -> Result<(), VideoError> {
        if self.done {
            return Ok(());
        }
        self.decoder.send_eof().map_err(ff)?;
        self.harvest(out)?;
        self.done = true;
        Ok(())
    }
}

fn to_tight_rgba(
    padded: &[u8],
    stride: usize,
    width: u32,
    height: u32,
) -> Vec<u8> {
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
        if self.done {
            return None;
        }

        loop {
            let mut ready = Vec::new();
            match self.feed_packets(&mut ready) {
                Ok(true) => {}
                // Packets exhausted: flush the decoder for trailing frames;
                // further calls see `done`.
                Ok(false) => {
                    if let Err(error) = self.drain_decoder(&mut ready) {
                        self.done = true;
                        return Some(Err(error));
                    }
                }
                Err(error) => {
                    return Some(Err(error));
                }
            }

            for frame in ready {
                if frame.time + 1e-6 >= self.min_time {
                    return Some(Ok(frame));
                }
                // During drain, once a frame passes the filter all later
                // ones will too — but keep it simple and re-check each.
            }
            if self.done {
                return None;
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
