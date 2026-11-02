//! Video encoding: RGBA8 frames → compressed video file, with optional
//! **audio passthrough** from a source file.
//!
//! Step 7's compositor drives this: decode source video, overlay falling
//! notes, feed each composited frame with its timestamp, and let the
//! original audio track flow through untouched (packet copy — no
//! re-encode, no quality loss).
//!
//! Frames are timestamped through a millisecond-precision time base
//! internally, rescaled to whatever the muxer chose after `write_header`.
//! The default codec is FFmpeg's registered encoder for `Id::H264`
//! (libx264 on typical distro builds).

use std::path::Path;

use ffmpeg_next as ffmpeg;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::{codec, format, Rational};

use crate::probe::ff;
use crate::VideoError;

/// Encoder options; `None` fields fall back to codec defaults.
/// `preset`/`crf` are libx264 private options — they only matter when the
/// selected codec understands them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoEncoderOptions {
    /// Codec name (e.g. `"libx264"`); `None` → FFmpeg's default encoder
    /// for H.264.
    pub codec: Option<String>,
    /// Output frame rate (Hz); `None` → 30.
    pub fps: Option<f64>,
    /// x264 speed/quality preset ("ultrafast" … "veryslow"); `None` →
    /// codec default ("medium").
    pub preset: Option<String>,
    /// x264 constant-rate factor (0–51, lower = better); `None` → encoder
    /// default (23).
    pub crf: Option<u32>,
}

/// Streams an encoded video (+ optional audio passthrough) into a
/// container file.
///
/// Usage:
///
/// 1. [`VideoEncoder::create`] — opens the output, registers and opens
///    the video encoder.
/// 2. [`VideoEncoder::pass_audio_through`] (optional) — copies the codec
///    *parameters* of a source file's first audio stream into a second
///    output stream. Must be called before the first frame.
/// 3. [`VideoEncoder::write_frame`] per composited frame — timestamps in
///    seconds, monotonic (that is the output frame order).
/// 4. [`VideoEncoder::finish`] — flushes encoder + audio, writes the
///    trailer. Dropping without `finish` finalizes best-effort.
pub struct VideoEncoder {
    octx: format::context::Output,
    video: codec::encoder::Video,
    scaler: ffmpeg::software::scaling::Context,
    /// RGBA scratch buffer feeding the scaler.
    rgba_frame: ffmpeg::frame::Video,
    /// YUV scratch buffer the scaler writes into.
    yuv_frame: ffmpeg::frame::Video,
    /// Frame PTS units are `time_base.num / time_base.den` seconds
    /// (milliseconds).
    video_time_base: Rational,
    video_stream_index: usize,
    /// The font the muxer settles on post-header may differ from ours.
    video_ost_time_base: Rational,
    fps: f64,
    audio: Option<AudioPassthrough>,
    header_written: bool,
    finished: bool,
    frames_written: u64,
}

struct AudioPassthrough {
    ictx: format::context::Input,
    stream_index: usize,
    time_base: Rational,
    ost_index: usize,
    ost_time_base: Rational,
    /// Pulled but held back: its PTS runs ahead of the video.
    pending: Option<ffmpeg::Packet>,
    exhausted: bool,
}

impl VideoEncoder {
    /// Creates `out_path` (container inferred from the file extension)
    /// and opens the video encoder. Dimensions must be even — 4:2:0 pixel
    /// formats require it.
    pub fn create(
        out_path: impl AsRef<Path>,
        (width, height): (u32, u32),
        options: VideoEncoderOptions,
    ) -> Result<Self, VideoError> {
        if width == 0 || height == 0 || width % 2 == 1 || height % 2 == 1 {
            return Err(VideoError::Ffmpeg(format!(
                "output dimensions must be positive and even, got {width}x{height}"
            )));
        }

        ffmpeg::init().map_err(ff)?;
        let mut octx = format::output(out_path.as_ref()).map_err(ff)?;

        let codec = match &options.codec {
            Some(name) => codec::encoder::find_by_name(name),
            None => codec::encoder::find(codec::Id::H264),
        }
        .ok_or_else(|| {
            VideoError::Ffmpeg(format!(
                "no FFmpeg encoder available for {}",
                options.codec.as_deref().unwrap_or("H.264")
            ))
        })?;
        let codec_id = codec.id();
        let global_header =
            octx.format().flags().contains(format::Flags::GLOBAL_HEADER);

        let mut stream = octx.add_stream(codec_id).map_err(ff)?;
        let mut settings = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .map_err(ff)?;

        let fps = options.fps.unwrap_or(30.0).clamp(1.0, 240.0);
        let time_base = Rational(1, 1000); // frame PTS in milliseconds

        stream.set_parameters(&settings);
        settings.set_width(width);
        settings.set_height(height);
        settings.set_format(Pixel::YUV420P);
        settings.set_frame_rate(Some(fps_to_rational(fps)));
        settings.set_time_base(time_base);
        if global_header {
            settings.set_flags(codec::Flags::GLOBAL_HEADER);
        }

        // Quality knobs arrive as private codec options.
        let mut codec_options = ffmpeg::Dictionary::new();
        if let Some(preset) = &options.preset {
            codec_options.set("preset", preset);
        }
        if let Some(crf) = options.crf {
            codec_options.set("crf", &crf.to_string());
        }
        let opened = settings.open_with(codec_options).map_err(ff)?;
        stream.set_parameters(&opened);
        // Clear the AVStream's codec tag so the muxer stamps its own
        // (no high-level API for this yet — raw pointer, as upstream does).
        unsafe {
            (*stream.parameters().as_mut_ptr()).codec_tag = 0;
        }
        let _ = stream; // release the StreamMut borrow before the header

        let scaler = ffmpeg::software::scaling::Context::get(
            Pixel::RGBA,
            width,
            height,
            Pixel::YUV420P,
            width,
            height,
            ffmpeg::software::scaling::flag::Flags::BILINEAR,
        )
        .map_err(ff)?;

        Ok(Self {
            octx,
            video: opened,
            scaler,
            rgba_frame: ffmpeg::frame::Video::new(Pixel::RGBA, width, height),
            yuv_frame: ffmpeg::frame::Video::new(Pixel::YUV420P, width, height),
            video_time_base: time_base,
            video_stream_index: 0,
            video_ost_time_base: time_base,
            fps,
            audio: None,
            header_written: false,
            finished: false,
            frames_written: 0,
        })
    }

    /// Registers an audio stream whose codec parameters are copied from
    /// `source`'s first audio stream, ready for packet passthrough. Must
    /// be called before the first `write_frame` (the header must not
    /// exist yet). A source without an audio track is not an error —
    /// nothing is muxed.
    pub fn pass_audio_through(&mut self, source: impl AsRef<Path>) -> Result<(), VideoError> {
        if self.header_written {
            return Err(VideoError::Ffmpeg(
                "pass_audio_through must be called before the first \
                 write_frame (the header is already written)"
                    .to_string(),
            ));
        }
        if self.audio.is_some() {
            return Ok(());
        }

        let ictx = ffmpeg::format::input(source.as_ref()).map_err(ff)?;
        let Some(audio) = ictx.streams().best(ffmpeg::media::Type::Audio) else {
            // Silent source: nothing to pass through.
            return Ok(());
        };

        let stream_index = audio.index();
        let time_base = audio.time_base();
        let mut stream = self.octx.add_stream(codec::Id::None).map_err(ff)?;
        stream.set_parameters(audio.parameters());
        unsafe {
            (*stream.parameters().as_mut_ptr()).codec_tag = 0;
        }
        let _ = stream; // release the StreamMut borrow before the header

        self.audio = Some(AudioPassthrough {
            ictx,
            stream_index,
            time_base,
            // The video stream was registered first, so the new audio
            // stream lands right after it.
            ost_index: self.octx.nb_streams() as usize - 1,
            // Provisional; replaced by the muxer's actual value in
            // `ensure_header`.
            ost_time_base: time_base,
            pending: None,
            exhausted: false,
        });
        Ok(())
    }

    /// One composited frame: `rgba` is exactly `width * height * 4` bytes
    /// of RGBA8 (tight, top row first), `time` its timestamp in seconds.
    /// Successive timestamps must be increasing — that ordering becomes
    /// the output file's frame order.
    pub fn write_frame(&mut self, rgba: &[u8], time: f64) -> Result<(), VideoError> {
        if self.finished {
            return Err(VideoError::Ffmpeg(
                "write_frame called after finish()".to_string(),
            ));
        }
        self.ensure_header()?;
        let (width, height) = (self.rgba_frame.width(), self.rgba_frame.height());
        let expected = width as usize * height as usize * 4;
        if rgba.len() != expected {
            return Err(VideoError::SizeMismatch {
                width: (rgba.len() / 4) as u32,
                height: 1,
                expected_width: width,
                expected_height: height,
            });
        }

        // Tight input → padded plane buffer: honor the row stride.
        {
            let row = width as usize * 4;
            let stride = self.rgba_frame.stride(0);
            let data = self.rgba_frame.data_mut(0);
            if stride == row {
                data[..row * height as usize].copy_from_slice(&rgba[..row * height as usize]);
            } else {
                for (y, target_row) in data
                    .chunks_exact_mut(stride)
                    .take(height as usize)
                    .enumerate()
                {
                    target_row[..row].copy_from_slice(&rgba[y * row..(y + 1) * row]);
                }
            }
        }

        // Interleave source-audio packets up to this timestamp so the
        // muxer's buffers stay lean and audio edges in at the right
        // moment instead of queuing behind the whole video stream.
        if let Some(audio) = &mut self.audio {
            audio.copy_up_to(&mut self.octx, time)?;
        }

        let pts = (time * f64::from(self.video_time_base.denominator())
            / f64::from(self.video_time_base.numerator()))
        .round() as i64;
        self.yuv_frame.set_pts(Some(pts));
        self.yuv_frame.set_kind(ffmpeg::picture::Type::None);
        self.scaler
            .run(&self.rgba_frame, &mut self.yuv_frame)
            .map_err(ff)?;
        self.video.send_frame(&self.yuv_frame).map_err(ff)?;
        self.drain_packets()?;
        self.frames_written += 1;
        Ok(())
    }

    /// Writes the container header exactly once, *after* every stream is
    /// registered (muxers require a stable stream set), when the first
    /// frame or finish arrives. *\* Time bases the muxer settles on are
    /// re-read here; rescale_ts uses them afterwards.*
    fn ensure_header(&mut self) -> Result<(), VideoError> {
        if self.header_written {
            return Ok(());
        }
        self.octx.write_header().map_err(ff)?;
        let video_tb = self.stream_time_base(self.video_stream_index)?;
        let audio_tb = self
            .audio
            .as_ref()
            .map(|audio| self.stream_time_base(audio.ost_index))
            .transpose()?;
        self.video_ost_time_base = video_tb;
        if let Some(audio) = &mut self.audio {
            audio.ost_time_base =
                audio_tb.expect("time base read when audio was registered");
        }
        self.header_written = true;
        Ok(())
    }

    fn stream_time_base(&self, index: usize) -> Result<Rational, VideoError> {
        self.octx
            .stream(index)
            .map(|stream| stream.time_base())
            .ok_or_else(|| VideoError::Ffmpeg(format!("output stream {index} missing")))
    }

    /// Collects everything the encoder has produced so far.
    fn drain_packets(&mut self) -> Result<(), VideoError> {
        let mut packet = ffmpeg::Packet::empty();
        loop {
            match self.video.receive_packet(&mut packet) {
                Ok(()) => {
                    packet.set_stream(self.video_stream_index);
                    packet.rescale_ts(self.video_time_base, self.video_ost_time_base);
                    packet.set_position(-1);
                    packet.write_interleaved(&mut self.octx).map_err(ff)?;
                }
                // EAGAIN (encoder is ahead) and EOF (draining) both mean
                // "nothing more right now" in a synchronous feed loop.
                Err(_) => return Ok(()),
            }
        }
    }

    /// Flushes the encoder, drains the audio passthrough and writes the
    /// file trailer. Idempotent.
    pub fn finish(&mut self) -> Result<(), VideoError> {
        if self.finished {
            return Ok(());
        }
        self.ensure_header()?;
        self.video.send_eof().map_err(ff)?;
        self.drain_packets()?;
        if let Some(audio) = &mut self.audio {
            audio.copy_rest(&mut self.octx)?;
        }
        let trailer = self.octx.write_trailer().map_err(ff);
        self.finished = true;
        trailer
    }

    /// Frames written so far.
    pub fn frames_written(&self) -> u64 {
        self.frames_written
    }

    /// Configured output frame rate.
    pub fn fps(&self) -> f64 {
        self.fps
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        if !self.finished {
            // Best-effort finalize so interrupted runs still leave a
            // playable file.
            let _ = self.finish();
        }
    }
}

impl AudioPassthrough {
    /// Copies source-audio packets whose PTS (seconds) is at or before
    /// `video_time`; one further-ahead packet is held in `pending`.
    fn copy_up_to(
        &mut self,
        octx: &mut format::context::Output,
        video_time: f64,
    ) -> Result<(), VideoError> {
        loop {
            let Some(packet) = self.next() else {
                return Ok(());
            };

            let seconds = packet_seconds(packet.pts().unwrap_or(0), self.time_base);
            if seconds > video_time {
                self.pending = Some(packet);
                return Ok(());
            }
            self.write(octx, packet)?;
        }
    }

    /// Copies every remaining source-audio packet into the output.
    fn copy_rest(&mut self, octx: &mut format::context::Output) -> Result<(), VideoError> {
        if let Some(held) = self.pending.take() {
            self.write(octx, held)?;
        }
        while let Some(packet) = self.next() {
            self.write(octx, packet)?;
        }
        Ok(())
    }

    /// Consumes `pending` first, then pulls source packets; `None` at end
    /// of the source audio stream. Skips packets from other streams.
    fn next(&mut self) -> Option<ffmpeg::Packet> {
        if self.exhausted {
            return None;
        }
        loop {
            let mut packets = self.ictx.packets();
            match packets.next() {
                None => {
                    self.exhausted = true;
                    return None;
                }
                Some((stream, packet)) => {
                    if stream.index() != self.stream_index {
                        continue;
                    }
                    return Some(packet);
                }
            }
        }
    }

    /// Remaps one packet onto the output audio stream and writes it.
    fn write(
        &mut self,
        octx: &mut format::context::Output,
        mut packet: ffmpeg::Packet,
    ) -> Result<(), VideoError> {
        packet.set_position(-1);
        packet.set_stream(self.ost_index);
        packet.rescale_ts(self.time_base, self.ost_time_base);
        packet.write_interleaved(octx).map_err(ff)?;
        Ok(())
    }
}

/// PTS in `time_base` → seconds.
fn packet_seconds(pts: i64, time_base: Rational) -> f64 {
    f64::from(time_base.numerator()) * pts as f64 / f64::from(time_base.denominator())
}

/// `f64` fps → `Rational`, preferring the smallest denominator that stays
/// within a hair of the requested value: 30 → 30/1, 29.97 → 30000/1001.
fn fps_to_rational(fps: f64) -> Rational {
    let mut best_error = (fps - 30.0).abs();
    let mut best = (30, 1);
    for den in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 1000, 1001, 3000, 3001] {
        let num = (fps * den as f64).round();
        if !(1.0..=100_000.0).contains(&num) {
            continue;
        }
        let error = (num / den as f64 - fps).abs();
        if error < best_error - 1e-9 {
            best_error = error;
            best = (num as i32, den);
        }
    }
    Rational(best.0, best.1).reduce()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fps_to_rational_prefers_simple_values() {
        assert_eq!(fps_to_rational(30.0), Rational(30, 1));
        assert_eq!(fps_to_rational(60.0), Rational(60, 1));
        assert_eq!(fps_to_rational(25.0), Rational(25, 1));
        assert_eq!(fps_to_rational(24.0), Rational(24, 1));

        // NTSC frame rate lands on 30000/1001, not a sloppy approximation.
        let ntsc = fps_to_rational(30000.0 / 1001.0);
        assert_eq!(ntsc, Rational(30000, 1001));
    }

    #[test]
    fn packet_seconds_convert() {
        // 90000-tick-per-second stream (mp4 video standard).
        let tb = Rational(1, 90000);
        assert_eq!(packet_seconds(90_000, tb), 1.0);
        assert_eq!(packet_seconds(45_000, tb), 0.5);

        // Millisecond-internal base of the encoder.
        let ms = Rational(1, 1000);
        assert_eq!(packet_seconds(1_234, ms), 1.234);
    }
}

