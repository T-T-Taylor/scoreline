//! Container/stream metadata probe.
//!
//! One pass over the container: total duration plus per-stream info. Video
//! streams carry dimensions and frame rate. Step 7 compositing reads the
//! video stream from here to size the overlay canvas.

use std::path::Path;

use ffmpeg_next as ffmpeg;

use crate::VideoError;

/// Which kind of payload a stream carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    /// Compressed picture stream.
    Video,
    /// Compressed sound stream.
    Audio,
    /// Anything else (subtitles, attachments, data tracks).
    Other,
}

/// Everything the compositing step needs to know about one stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamInfo {
    pub index: usize,
    pub media_type: MediaType,
    /// Stream duration in seconds, when the container reports it.
    pub seconds: Option<f64>,
    /// Video only: encoded dimensions (0×0 otherwise).
    pub width: u32,
    pub height: u32,
    /// Video only: average frame rate (0.0 when unknown).
    pub fps: f64,
}

/// A probed container.
#[derive(Debug, Clone)]
pub struct MediaInfo {
    /// Total presentation duration in seconds (0.0 when unknown).
    pub duration: f64,
    pub streams: Vec<StreamInfo>,
}

impl MediaInfo {
    /// First video stream, if any.
    pub fn video(&self) -> Option<&StreamInfo> {
        self.streams
            .iter()
            .find(|s| s.media_type == MediaType::Video)
    }

    /// First audio stream, if any.
    pub fn audio(&self) -> Option<&StreamInfo> {
        self.streams
            .iter()
            .find(|s| s.media_type == MediaType::Audio)
    }
}

/// Opens `path`, reads header-level metadata (no decoding) and returns the
/// summary.
pub fn probe(path: impl AsRef<Path>) -> Result<MediaInfo, VideoError> {
    ffmpeg::init().map_err(ff)?;
    let ictx = ffmpeg::format::input(path.as_ref()).map_err(ff)?;

    let mut streams = Vec::new();
    for (index, stream) in ictx.streams().enumerate() {
        let media_type = match stream.parameters().medium() {
            ffmpeg::media::Type::Video => MediaType::Video,
            ffmpeg::media::Type::Audio => MediaType::Audio,
            _ => MediaType::Other,
        };

        let seconds = if stream.duration() > 0 {
            let tb = stream.time_base();
            Some(f64::from(tb.numerator()) * stream.duration() as f64 / f64::from(tb.denominator()))
        } else {
            None
        };

        let (width, height, fps) = if media_type == MediaType::Video {
            // Dimensions need an opened decoder context; recover gracefully
            // from undecodable video streams by reporting them sans layout.
            ffmpeg::codec::context::Context::from_parameters(stream.parameters())
                .and_then(|context| context.decoder().video())
                .map(|decoder| {
                    (
                        decoder.width(),
                        decoder.height(),
                        rational_to_f64(stream.avg_frame_rate()),
                    )
                })
                .unwrap_or((0, 0, 0.0))
        } else {
            (0, 0, 0.0)
        };

        streams.push(StreamInfo {
            index,
            media_type,
            seconds,
            width,
            height,
            fps,
        });
    }

    let duration = if ictx.duration() > 0 {
        ictx.duration() as f64 / 1_000_000.0
    } else {
        0.0
    };

    Ok(MediaInfo { duration, streams })
}

/// `Rational(num, den)` → f64, 0.0 when degenerate.
fn rational_to_f64(r: ffmpeg::Rational) -> f64 {
    if r.denominator() == 0 {
        0.0
    } else {
        f64::from(r.numerator()) / f64::from(r.denominator())
    }
}

/// Maps an ffmpeg error into ours.
pub(in crate) fn ff(error: ffmpeg::Error) -> VideoError {
    VideoError::Ffmpeg(error.to_string())
}
