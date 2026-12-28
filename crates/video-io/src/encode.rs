//! Video encoding: RGBA8 frames → compressed video file, with optional
//! **audio passthrough** from a source file.
//!
//! Step 7's compositor drives this: decode source video, overlay falling
//! notes, feed each composited frame with its timestamp, and let the
//! original audio track flow through untouched (packet copy — no
//! re-encode, no quality loss).
//!
//! Software encoders are fed a 1/1000 ms time base, rescaled to whatever
//! the muxer chose after `write_header`. NVENC gets one tick per output
//! frame instead: FFmpeg's NVENC wrapper computes its B-frame DTS delay in
//! time-base ticks, so a millisecond base leaves DTS ahead of PTS for the
//! reordered packets and the MP4 muxer rejects them with EINVAL.
//! The default codec is FFmpeg's registered encoder for `Id::H264`
//! (libx264 on typical distro builds).

use std::path::Path;

use ffmpeg_next as ffmpeg;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::{codec, format, Rational};

use crate::probe::ff;
use crate::VideoError;

/// Encoder options; `None` fields fall back to codec defaults.
/// `preset`/`crf` are translated per encoder: libx264 gets its native
/// options, NVENC gets the equivalent `p1`–`p7` preset plus VBR/CQ.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoEncoderOptions {
    /// Codec name (e.g. `"libx264"`, `"h264_nvenc"`), or `"auto"` to try
    /// `h264_nvenc` first and silently fall back to FFmpeg's default
    /// H.264 encoder when the GPU encoder cannot be opened. `None` →
    /// FFmpeg's default encoder for H.264.
    pub codec: Option<String>,
    /// Output frame rate (Hz); `None` → 30.
    pub fps: Option<f64>,
    /// x264/NVENC speed/quality preset ("ultrafast" … "veryslow"); `None`
    /// → codec default ("medium" / NVENC "p4").
    pub preset: Option<String>,
    /// Constant-rate factor (0–51, lower = better); `None` → encoder
    /// default (23). NVENC receives it as VBR `cq`.
    pub crf: Option<u32>,
    /// Thread cap for software encoders (libx264); `None` → encoder
    /// default. Ignored by hardware encoders.
    pub threads: Option<u32>,
}

/// Streams an encoded video (+ optional audio passthrough) into a
/// container file.
///
/// Usage:
///
/// 1. [`VideoEncoder::create`] — opens the output, registers and opens
///    the video encoder.
/// 2. [`VideoEncoder::pass_audio_through`] (or
///    [`VideoEncoder::pass_audio_through_window`], optional) — copies the
///    codec *parameters* of a source file's first audio stream into a
///    second output stream; the windowed variant trims the copy and
///    rebases its timestamps to zero. Must be called before the first
///    frame.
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
    /// Frame PTS units: 1/1000 s for software encoders, or the
    /// reciprocal of the output frame rate (one tick per frame) for
    /// NVENC, whose B-frame DTS delay is expressed in these ticks.
    video_time_base: Rational,
    video_stream_index: usize,
    /// The font the muxer settles on post-header may differ from ours.
    video_ost_time_base: Rational,
    fps: f64,
    audio: Option<AudioPassthrough>,
    header_written: bool,
    finished: bool,
    frames_written: u64,
    /// Last PTS written, kept strictly increasing if timestamp rounding
    /// puts two irregular source frames on the same frame tick.
    last_pts: Option<i64>,
}

/// Builds the private codec-option dictionary for the selected encoder.
/// libx264 takes `preset`/`crf`/`threads`; NVENC takes `preset` names
/// `p1`–`p7`, VBR rate control and `cq` (plus `b=0` so CQ governs), and
/// ignores thread caps.
fn codec_options_for(options: &VideoEncoderOptions, hardware: bool) -> ffmpeg::Dictionary<'static> {
    let mut dictionary = ffmpeg::Dictionary::new();
    if hardware {
        let preset = match options.preset.as_deref() {
            Some("ultrafast") => "p1",
            Some("superfast") => "p2",
            Some("veryfast") | Some("faster") => "p3",
            Some("fast") | Some("medium") | None => "p4",
            Some("slow") => "p6",
            Some("slower") | Some("veryslow") => "p7",
            Some(other) => other,
        };
        dictionary.set("preset", preset);
        if let Some(crf) = options.crf {
            dictionary.set("rc", "vbr");
            dictionary.set("cq", &crf.to_string());
            dictionary.set("b", "0");
        }
    } else {
        if let Some(preset) = &options.preset {
            dictionary.set("preset", preset);
        }
        if let Some(crf) = options.crf {
            dictionary.set("crf", &crf.to_string());
        }
        if let Some(threads) = options.threads {
            dictionary.set("threads", &threads.to_string());
        }
    }
    dictionary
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
    /// Source-time window `[window_start, window_end]` copied; `None`
    /// end means through the end of the source. Output timestamps are
    /// shifted so `window_start` becomes zero.
    window_start: f64,
    window_end: Option<f64>,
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

        let requested = options.codec.as_deref();
        let auto = requested == Some("auto");
        let primary_name = if auto { Some("h264_nvenc") } else { requested };
        let find_codec = |name: Option<&str>| match name {
            Some(name) => codec::encoder::find_by_name(name),
            None => codec::encoder::find(codec::Id::H264),
        };
        let primary = find_codec(primary_name).ok_or_else(|| {
            VideoError::Ffmpeg(format!(
                "no FFmpeg encoder available for {}",
                primary_name.unwrap_or("H.264")
            ))
        })?;
        let global_header =
            octx.format().flags().contains(format::Flags::GLOBAL_HEADER);
        let fps = options.fps.unwrap_or(30.0).clamp(1.0, 240.0);
        let frame_rate = fps_to_rational(fps);

        let build_and_open = |codec_handle: ffmpeg::Codec| -> Result<(codec::encoder::Video, Rational), ffmpeg::Error> {
            let hardware = codec_handle.name().contains("nvenc");
            // NVENC's B-frame DTS delay is ticks_per_frame * (frameIntervalP
            // - 1) ticks, so it needs one tick per frame (1/fps) to match
            // the actual frame delay. The software path keeps its original
            // 1/1000 s base for arbitrary frame timestamps.
            let time_base = if hardware {
                Rational(frame_rate.denominator(), frame_rate.numerator())
            } else {
                Rational(1, 1000)
            };
            let mut settings = codec::context::Context::new_with_codec(codec_handle)
                .encoder()
                .video()?;
            settings.set_width(width);
            settings.set_height(height);
            settings.set_format(Pixel::YUV420P);
            settings.set_frame_rate(Some(frame_rate));
            settings.set_time_base(time_base);
            if global_header {
                settings.set_flags(codec::Flags::GLOBAL_HEADER);
            }
            let opened = settings.open_with(codec_options_for(&options, hardware))?;
            Ok((opened, time_base))
        };
        let (codec_id, opened, time_base) = match build_and_open(primary) {
            Ok((opened, time_base)) => (primary.id(), opened, time_base),
            Err(_) if auto => {
                // No usable NVENC (no GPU, driver/library issue, or all
                // encoder sessions busy): transparently use libx264.
                let fallback = codec::encoder::find(codec::Id::H264).ok_or_else(|| {
                    VideoError::Ffmpeg("no FFmpeg H.264 encoder available".into())
                })?;
                let (opened, time_base) = build_and_open(fallback).map_err(ff)?;
                (fallback.id(), opened, time_base)
            }
            Err(error) => return Err(ff(error)),
        };
        let mut stream = octx.add_stream(codec_id).map_err(ff)?;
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
            last_pts: None,
        })
    }

    /// Registers an audio stream whose codec parameters are copied from
    /// `source`'s first audio stream, ready for packet passthrough. Must
    /// be called before the first `write_frame` (the header must not
    /// exist yet). A source without an audio track is not an error —
    /// nothing is muxed.
    pub fn pass_audio_through(&mut self, source: impl AsRef<Path>) -> Result<(), VideoError> {
        self.register_audio(source.as_ref(), None)
    }

    /// Registers a windowed audio passthrough: only source packets whose
    /// timestamps fall in `[start, end]` are copied, and output
    /// timestamps are shifted so `start` maps to zero. Pair this with
    /// video frames passed to [`Self::write_frame`] on the same rebased
    /// timeline. A source without an audio track is not an error.
    pub fn pass_audio_through_window(
        &mut self,
        source: impl AsRef<Path>,
        start: f64,
        end: f64,
    ) -> Result<(), VideoError> {
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end < start {
            return Err(VideoError::Ffmpeg(format!(
                "invalid audio passthrough window {start}..{end}"
            )));
        }
        self.register_audio(source.as_ref(), Some((start, end)))
    }

    fn register_audio(
        &mut self,
        source: &Path,
        window: Option<(f64, f64)>,
    ) -> Result<(), VideoError> {
        if self.header_written {
            return Err(VideoError::Ffmpeg(
                "audio passthrough must be registered before the first \
                 write_frame (the header is already written)"
                    .to_string(),
            ));
        }
        if self.audio.is_some() {
            return Ok(());
        }

        let ictx = ffmpeg::format::input(source).map_err(ff)?;
        let Some(audio) = ictx.streams().best(ffmpeg::media::Type::Audio) else {
            // Silent source: nothing to pass through.
            return Ok(());
        };

        let stream_index = audio.index();
        let time_base = audio.time_base();
        let (window_start, window_end) = match window {
            Some((start, end)) => (start, Some(end)),
            None => (0.0, None),
        };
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
            window_start,
            window_end,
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

        let mut pts = (time * f64::from(self.video_time_base.denominator())
            / f64::from(self.video_time_base.numerator()))
        .round() as i64;
        if let Some(last) = self.last_pts {
            if pts <= last {
                pts = last + 1;
            }
        }
        self.last_pts = Some(pts);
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
    /// Copies source-audio packets whose rebased PTS (seconds) is at or
    /// before `video_time`; one further-ahead packet is held in
    /// `pending`. Packets before the window start are dropped and any
    /// at/after the window end stops the copy.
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
            if seconds < self.window_start {
                continue;
            }
            if let Some(end) = self.window_end {
                if seconds > end {
                    self.exhausted = true;
                    return Ok(());
                }
            }
            if seconds > self.window_start + video_time {
                self.pending = Some(packet);
                return Ok(());
            }
            self.write(octx, packet)?;
        }
    }

    /// Copies every remaining source-audio packet in the window into the
    /// output.
    fn copy_rest(&mut self, octx: &mut format::context::Output) -> Result<(), VideoError> {
        while let Some(packet) = self.next() {
            let seconds = packet_seconds(packet.pts().unwrap_or(0), self.time_base);
            if seconds < self.window_start {
                continue;
            }
            if let Some(end) = self.window_end {
                if seconds > end {
                    break;
                }
            }
            self.write(octx, packet)?;
        }
        Ok(())
    }

    /// Consumes `pending` first, then pulls source packets; `None` at end
    /// of the source audio stream. Skips packets from other streams.
    fn next(&mut self) -> Option<ffmpeg::Packet> {
        // A packet held by `copy_up_to`'s one-packet lookahead comes
        // back first. Skipping it would punch a hole in the audio on
        // every video frame that ends in a hold — most of them.
        if let Some(packet) = self.pending.take() {
            return Some(packet);
        }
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
        if self.window_start > 0.0 {
            let tb = self.ost_time_base;
            let shift = (self.window_start * f64::from(tb.denominator())
                / f64::from(tb.numerator()))
            .round() as i64;
            if let Some(pts) = packet.pts() {
                packet.set_pts(Some(pts - shift));
            }
            if let Some(dts) = packet.dts() {
                packet.set_dts(Some(dts - shift));
            }
        }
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
    use crate::probe::probe;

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

    /// Encodes mono f32 samples as AAC in an MP4 — the same shape as a
    /// real recording's audio track, so the passthrough is exercised
    /// exactly as production uses it.
    fn write_test_aac(path: &Path, samples: &[f32], rate: u32) {
        use ffmpeg::util::channel_layout::ChannelLayout;
        use ffmpeg::util::format::sample::{Sample, Type};
        ffmpeg::init().unwrap();
        let mut octx = format::output(path).unwrap();
        let codec = codec::encoder::find(codec::Id::AAC).expect("native aac encoder");
        let global_header = octx.format().flags().contains(format::Flags::GLOBAL_HEADER);
        let mut stream = octx.add_stream(codec.id()).unwrap();
        let mut settings = codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()
            .unwrap();
        if global_header {
            settings.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        settings.set_rate(rate as i32);
        settings.set_format(Sample::F32(Type::Planar));
        settings.set_channel_layout(ChannelLayout::MONO);
        settings.set_time_base(Rational(1, rate as i32));
        let mut opened = settings.open().unwrap();
        let stream_index = {
            // Scoped so the StreamMut borrow releases before the
            // header (the muxer rewrites stream properties there).
            stream.set_parameters(&opened);
            unsafe {
                (*stream.parameters().as_mut_ptr()).codec_tag = 0;
            }
            stream.index()
        };
        octx.write_header().unwrap();
        // The muxer settles the stream time base at header time.
        let ost_time_base = octx.stream(stream_index).unwrap().time_base();

        let frame_size = (opened.frame_size() as usize).max(1);
        let mut pts = 0_i64;
        let mut packet = ffmpeg::Packet::empty();

        // Pad to a whole number of AAC frames with silence.
        let mut chunks = samples.chunks_exact(frame_size);
        for chunk in chunks.by_ref() {
            let mut frame = ffmpeg::frame::audio::Audio::new(
                Sample::F32(Type::Planar),
                frame_size,
                ChannelLayout::MONO,
            );
            frame.set_rate(rate);
            frame.set_pts(Some(pts));
            pts += frame_size as i64;
            frame.plane_mut::<f32>(0).copy_from_slice(chunk);
            opened.send_frame(&frame).unwrap();
            loop {
                match opened.receive_packet(&mut packet) {
                    Ok(()) => {
                        packet.set_stream(stream_index);
                        packet.rescale_ts(Rational(1, rate as i32), ost_time_base);
                        packet.write_interleaved(&mut octx).unwrap();
                    }
                    Err(ffmpeg::Error::Other { errno }) if errno == libc::EAGAIN => break,
                    Err(error) => panic!("aac encode: {error}"),
                }
            }
        }
        let tail = chunks.remainder();
        let mut frame = ffmpeg::frame::audio::Audio::new(
            Sample::F32(Type::Planar),
            frame_size,
            ChannelLayout::MONO,
        );
        frame.set_rate(rate);
        frame.set_pts(Some(pts));
        {
            let plane = frame.plane_mut::<f32>(0);
            plane[..tail.len()].copy_from_slice(tail);
            for value in &mut plane[tail.len()..] {
                *value = 0.0;
            }
        }
        opened.send_frame(&frame).unwrap();
        opened.send_eof().unwrap();
        loop {
            match opened.receive_packet(&mut packet) {
                Ok(()) => {
                    packet.set_stream(stream_index);
                    packet.rescale_ts(Rational(1, rate as i32), ost_time_base);
                    packet.write_interleaved(&mut octx).unwrap();
                }
                Err(ffmpeg::Error::Other { errno }) if errno == libc::EAGAIN => continue,
                Err(_) => break,
            }
        }
        octx.write_trailer().unwrap();
    }

    #[test]
    fn passthrough_keeps_every_audio_packet() {
        // Regression: copy_up_to holds the first packet beyond the
        // video time as lookahead, and next() used to skip the held
        // packet — dropping (or deferring to the end) roughly one audio
        // packet per video frame, ~2/3 of the track on a real export.
        // The output must carry the full audio: a burst pattern that
        // covers most of the timeline survives end to end.
        let dir = std::env::temp_dir().join("scoreline-passthrough-test");
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.m4a");
        let output = dir.join("output.mp4");

        const RATE: u32 = 48_000;
        const SECONDS: usize = 4;
        // A tone burst 0.1 s long at the start of every second: the
        // bursts bracket the whole timeline, so dropping packets
        // anywhere hurts a measurable burst.
        let mut samples = vec![0.0_f32; SECONDS * RATE as usize];
        for second in 0..SECONDS {
            let start = second * RATE as usize;
            for (offset, sample) in samples[start..start + RATE as usize / 10]
                .iter_mut()
                .enumerate()
            {
                *sample = 0.5 * (std::f32::consts::TAU * 440.0 * offset as f32 / RATE as f32).sin();
            }
        }
        write_test_aac(&source, &samples, RATE);

        let mut encoder = VideoEncoder::create(
            &output,
            (64, 64),
            VideoEncoderOptions {
                codec: None,
                fps: Some(30.0),
                preset: Some("ultrafast".to_string()),
                crf: Some(40),
                ..VideoEncoderOptions::default()
            },
        )
        .expect("encoder opens");
        encoder.pass_audio_through(&source).expect("audio registered");
        for frame in 0..(SECONDS * 30) {
            let rgba = vec![128_u8; 64 * 64 * 4];
            encoder
                .write_frame(&rgba, frame as f64 / 30.0)
                .expect("frame writes");
        }
        encoder.finish().expect("finish");

        // The exported audio must span the full source duration and
        // contain every burst: at each burst midpoint there must be
        // real signal.
        let decoded = scoreline_audio_features::decode_file(&output)
            .expect("output decodes");
        let out_seconds = decoded.samples.len() as f64 / f64::from(decoded.sample_rate);
        assert!(
            (out_seconds - SECONDS as f64).abs() < 0.25,
            "output audio {out_seconds:.2}s, expected ~{SECONDS}s — packets were dropped"
        );
        for second in 0..SECONDS {
            let mid = ((second as f64 + 0.05) * f64::from(decoded.sample_rate)) as usize;
            let window = &decoded.samples[mid - RATE as usize / 40..mid + RATE as usize / 40];
            let peak = window.iter().map(|x| x.abs()).fold(0.0_f32, f32::max);
            assert!(
                peak > 0.05,
                "burst at t={second}s missing from output (peak {peak:.3})"
            );
        }
    }

    #[test]
    fn windowed_passthrough_trims_and_rebases_audio() {
        // A composition window is a real clip: both tracks span only the
        // window and start at zero, never the whole source timeline.
        let dir = std::env::temp_dir().join(format!(
            "scoreline-passthrough-window-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.m4a");
        let output = dir.join("output.mp4");

        const RATE: u32 = 48_000;
        const SECONDS: usize = 4;
        let mut samples = vec![0.0_f32; SECONDS * RATE as usize];
        for second in 0..SECONDS {
            let start = second * RATE as usize;
            for (offset, sample) in samples[start..start + RATE as usize / 10]
                .iter_mut()
                .enumerate()
            {
                *sample = 0.5 * (std::f32::consts::TAU * 440.0 * offset as f32 / RATE as f32).sin();
            }
        }
        write_test_aac(&source, &samples, RATE);

        let mut encoder = VideoEncoder::create(
            &output,
            (64, 64),
            VideoEncoderOptions {
                codec: None,
                fps: Some(30.0),
                preset: Some("ultrafast".to_string()),
                crf: Some(40),
                ..VideoEncoderOptions::default()
            },
        )
        .expect("encoder opens");
        encoder
            .pass_audio_through_window(&source, 1.0, 3.0)
            .expect("windowed audio registered");
        for frame in 0..60 {
            let rgba = vec![128_u8; 64 * 64 * 4];
            encoder
                .write_frame(&rgba, frame as f64 / 30.0)
                .expect("frame writes");
        }
        encoder.finish().expect("finish");

        let info = probe(&output).expect("probe output");
        assert!(
            info.duration > 1.5 && info.duration < 2.5,
            "windowed output duration {:.2}s is not the 2s clip",
            info.duration
        );

        let decoded = scoreline_audio_features::decode_file(&output).expect("output decodes");
        let out_seconds = decoded.samples.len() as f64 / f64::from(decoded.sample_rate);
        assert!(
            out_seconds > 1.5 && out_seconds < 2.5,
            "audio track {out_seconds:.2}s is not trimmed to the window"
        );
        // Source bursts at 1.0s and 2.0s become output bursts at 0.0s
        // and 1.0s; the source's 3.0s burst must not leak in past 2.0s.
        for shift in [0.0_f64, 1.0] {
            let mid = ((shift + 0.05) * f64::from(decoded.sample_rate)) as usize;
            let window = &decoded.samples[mid - RATE as usize / 40..mid + RATE as usize / 40];
            let peak = window.iter().map(|x| x.abs()).fold(0.0_f32, f32::max);
            assert!(
                peak > 0.05,
                "rebased burst at t={shift}s missing (peak {peak:.3})"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codec_options_map_to_hardware_and_software_names() {
        let hardware = codec_options_for(
            &VideoEncoderOptions {
                preset: Some("ultrafast".into()),
                crf: Some(28),
                threads: Some(4),
                ..VideoEncoderOptions::default()
            },
            true,
        );
        assert_eq!(hardware.get("preset"), Some("p1"));
        assert_eq!(hardware.get("rc"), Some("vbr"));
        assert_eq!(hardware.get("cq"), Some("28"));
        assert_eq!(hardware.get("b"), Some("0"));
        assert_eq!(hardware.get("threads"), None, "NVENC ignores thread caps");

        let software = codec_options_for(
            &VideoEncoderOptions {
                preset: Some("medium".into()),
                crf: Some(20),
                threads: Some(4),
                ..VideoEncoderOptions::default()
            },
            false,
        );
        assert_eq!(software.get("preset"), Some("medium"));
        assert_eq!(software.get("crf"), Some("20"));
        assert_eq!(software.get("threads"), Some("4"));
        assert_eq!(software.get("rc"), None);
    }

    #[test]
    fn software_codec_accepts_thread_cap() {
        let dir = std::env::temp_dir().join(format!(
            "scoreline-libx264-threads-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let output = dir.join("soft.mp4");
        let mut encoder = VideoEncoder::create(
            &output,
            (64, 64),
            VideoEncoderOptions {
                codec: Some("libx264".into()),
                preset: Some("ultrafast".into()),
                crf: Some(35),
                threads: Some(2),
                fps: Some(30.0),
            },
        )
        .expect("libx264 opens with a thread cap");
        for frame in 0..4 {
            let rgba = vec![100_u8; 64 * 64 * 4];
            encoder.write_frame(&rgba, frame as f64 / 30.0).unwrap();
        }
        encoder.finish().unwrap();
        let info = probe(&output).expect("probe software output");
        assert!(info.video().is_some());
        assert!(info.duration > 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_quality_auto_codec_encodes_b_frame_reordering() {
        // Regression: the default full-export path (codec auto, preset
        // None → NVENC p4) enables B-frames. With the old fixed 1/1000
        // encoder time base, NVENC emitted DTS ahead of PTS for the
        // reordered packets and the MP4 muxer failed the export with
        // "ffmpeg: Invalid argument" (`pts < dts`) about half a second
        // into the clip. One tick per frame keeps PTS >= DTS.
        let dir = std::env::temp_dir().join(format!(
            "scoreline-auto-bframe-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let output = dir.join("auto_full.mp4");
        let mut encoder = VideoEncoder::create(
            &output,
            (64, 64),
            VideoEncoderOptions {
                codec: Some("auto".into()),
                preset: None,
                crf: None,
                threads: Some(2),
                fps: Some(30.0),
            },
        )
        .expect("auto encoder opens");
        for frame in 0..45 {
            let rgba = vec![(frame * 5) as u8; 64 * 64 * 4];
            encoder
                .write_frame(&rgba, frame as f64 / 30.0)
                .expect("B-frame reorder writes");
        }
        encoder.finish().expect("finish");
        let info = probe(&output).expect("probe auto full output");
        let video = info.video().expect("video stream");
        assert_eq!((video.width, video.height), (64, 64));
        assert!(info.duration > 1.0, "duration {}", info.duration);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_codec_encodes_a_clip_or_falls_back() {
        // Exercises the `auto` path end to end: NVENC when this host can
        // open it, libx264 otherwise. Either way the output must encode.
        let dir = std::env::temp_dir().join(format!(
            "scoreline-auto-codec-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let output = dir.join("auto.mp4");
        let mut encoder = VideoEncoder::create(
            &output,
            (64, 64),
            VideoEncoderOptions {
                codec: Some("auto".into()),
                preset: Some("ultrafast".into()),
                crf: Some(35),
                threads: Some(2),
                fps: Some(30.0),
            },
        )
        .expect("auto encoder opens");
        for frame in 0..6 {
            let rgba = vec![(frame * 30) as u8; 64 * 64 * 4];
            encoder.write_frame(&rgba, frame as f64 / 30.0).unwrap();
        }
        encoder.finish().unwrap();
        let info = probe(&output).expect("probe auto output");
        let video = info.video().expect("video stream");
        assert_eq!((video.width, video.height), (64, 64));
        assert!(info.duration > 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
