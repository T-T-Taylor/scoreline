//! Audio decoding via symphonia: any supported format → mono `f32` samples.
//!
//! Today a single stereo/multichannel file is downmixed to mono (the v1
//! assumption; handoff §4.4). Multi-track (per-stem) alignment will later run
//! this same decode per source, so the decoder stays source-agnostic here.
//! Video tracks inside containers (e.g. mp4 with cover video) are skipped by
//! preferring streams that declare a sample rate.

use std::path::Path;

use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::audio::SampleBuffer;
use symphonia::default as symphonia_default;

use crate::error::{AudioError, io_with_path};

/// A fully decoded file: mono samples at `sample_rate`.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedAudio {
    /// Mono samples (source channels averaged per frame).
    pub samples: Vec<f32>,
    pub sample_rate: u32,
}

impl DecodedAudio {
    pub fn duration(&self) -> f64 {
        self.samples.len() as f64 / f64::from(self.sample_rate)
    }
}

/// Decodes `path`, downmixing all channels to mono `f32`.
pub fn decode_file(path: impl AsRef<Path>) -> Result<DecodedAudio, AudioError> {
    let path = path.as_ref();
    let source = std::fs::File::open(path).map_err(|source| io_with_path(path, source))?;
    let mss = MediaSourceStream::new(Box::new(source), Default::default());

    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(std::ffi::OsStr::to_str) {
        hint.with_extension(extension);
    }

    let mut format = symphonia_default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )?
        .format;

    // First stream that can produce audio: has a codec and a sample rate
    // (video streams don't carry sample rates, which skips them safely).
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some())
        .ok_or_else(|| AudioError::NoAudioStream {
            path: path.to_path_buf(),
        })?;

    let sample_rate = track
        .codec_params
        .sample_rate
        .filter(|rate| *rate > 0)
        .ok_or(AudioError::NoSampleRate)?;
    let track_id = track.id;

    let mut decoder =
        symphonia_default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;

    let mut samples: Vec<f32> = Vec::new();
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            // Clean end of stream.
            Err(SymphoniaError::IoError(ref error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(error) => return Err(error.into()),
        };
        if packet.track_id() != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(decoded) => {
                // Allocate the (single) sample buffer for the largest frame.
                let duration_in_frames = decoded.capacity() as u64;
                let spec = *decoded.spec();
                if sample_buf.is_none() {
                    sample_buf = Some(SampleBuffer::<f32>::new(duration_in_frames, spec));
                }

                if let Some(buffer) = sample_buf.as_mut() {
                    buffer.copy_interleaved_ref(decoded);
                    let channels = spec.channels.count() as f32;
                    samples.extend(
                        buffer
                            .samples()
                            .chunks_exact(spec.channels.count())
                            .map(|frame| frame.iter().copied().sum::<f32>() / channels),
                    );
                }
            }
            // Tolerate a bad packet; skip it and keep decoding.
            Err(SymphoniaError::DecodeError(_)) | Err(SymphoniaError::Unsupported(_)) => {
                continue;
            }
            Err(error) => return Err(error.into()),
        }
    }

    Ok(DecodedAudio {
        samples,
        sample_rate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a complete 16-bit PCM WAV file from interleaved samples.
    fn wav_bytes(interleaved: &[i16], channels: u16, rate: u32) -> Vec<u8> {
        let mut file = Vec::new();
        let data_len = (interleaved.len() * 2) as u32;
        let block_align = channels * 2;
        file.extend_from_slice(b"RIFF");
        file.extend_from_slice(&(36 + data_len).to_le_bytes());
        file.extend_from_slice(b"WAVE");
        // fmt chunk
        file.extend_from_slice(b"fmt ");
        file.extend_from_slice(&16u32.to_le_bytes());
        file.extend_from_slice(&1u16.to_le_bytes()); // PCM
        file.extend_from_slice(&channels.to_le_bytes());
        file.extend_from_slice(&rate.to_le_bytes());
        file.extend_from_slice(&(rate * u32::from(block_align)).to_le_bytes()); // byte rate
        file.extend_from_slice(&(block_align).to_le_bytes());
        file.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        // data chunk
        file.extend_from_slice(b"data");
        file.extend_from_slice(&data_len.to_le_bytes());
        for &sample in interleaved {
            file.extend_from_slice(&sample.to_le_bytes());
        }
        file
    }

    fn sine_i16(freq_hz: f64, rate: f64, seconds: f64, amplitude: f64) -> Vec<i16> {
        (0..(seconds * rate) as usize)
            .map(|i| (amplitude * (std::f64::consts::TAU * freq_hz * i as f64 / rate).sin()) as i16)
            .collect()
    }

    fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, bytes).expect("write wav");
        path
    }

    #[test]
    fn decodes_mono_wav_completely() {
        let samples = sine_i16(440.0, 44100.0, 1.0, 10000.0);
        assert_eq!(samples.len(), 44100);
        let path = temp_file("scoreline_test_mono.wav", &wav_bytes(&samples, 1, 44100));

        let decoded = decode_file(&path).expect("decode");
        assert_eq!(decoded.sample_rate, 44100);
        assert_eq!(decoded.samples.len(), 44100);
        assert!((decoded.duration() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn stereo_wav_downmixes_and_keeps_both_tones() {
        // C4 on the left channel, E4 (MIDI 64, 329.63 Hz) on the right.
        let left = sine_i16(261.63, 44100.0, 1.0, 8000.0);
        let right = sine_i16(329.63, 44100.0, 1.0, 8000.0);
        let interleaved: Vec<i16> = left
            .iter()
            .zip(right.iter())
            .flat_map(|(&l, &r)| [l, r])
            .collect();
        let path = temp_file("scoreline_test_stereo.wav", &wav_bytes(&interleaved, 2, 44100));

        let decoded = decode_file(&path).expect("decode");
        assert_eq!(decoded.samples.len(), 44100);

        // Downmix preserved both pitches → chroma has C (bin 0) and E (bin 4).
        let chroma = crate::extract_chroma(&decoded.samples, decoded.sample_rate, Default::default());
        let frame = chroma.frames[10];
        assert!(frame[0] > 0.25, "C4 in downmix: {frame:?}");
        assert!(frame[4] > 0.25, "E4 in downmix: {frame:?}");
    }

    #[test]
    fn garbage_file_is_an_error_not_a_crash() {
        let path = temp_file("scoreline_test_junk.wav", b"not an audio file at all");
        assert!(decode_file(&path).is_err());
        assert!(decode_file("/tmp/opencode/definitely/not/here.wav").is_err());
        std::fs::remove_file(&path).ok();
    }
}
