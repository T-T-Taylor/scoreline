//! The cpal output thread: drains the [`SampleRing`] into the audio
//! device and advances the [`Clock`] by exactly what it delivered.
//!
//! Runtime-optional like every external dependency here: no audio
//! device, or no configuration the media could be adapted to, yields
//! [`PreviewError::NoAudio`] and the preview runs silent — the clock
//! simply gets advanced by the wall clock instead.

use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::clock::{Clock, SampleRing};
use crate::playback::Playback;
use crate::PreviewError;

/// A live audio output stream. Dropping it stops the device callback;
/// the [`Clock`] it advanced lives on (fetched back by [`AudioOut::clock`]).
pub struct AudioOut {
    _stream: cpal::Stream,
    device_rate: u32,
    clock: Arc<Clock>,
}

impl AudioOut {
    /// The playback clock this stream advances.
    pub fn clock(&self) -> Arc<Clock> {
        Arc::clone(&self.clock)
    }

    /// The device's sample rate — the clock's unit.
    pub fn device_rate(&self) -> u32 {
        self.device_rate
    }
}

/// Opens the host's default output device and starts draining `ring`.
///
/// Every channel (whatever count the device runs at) gets the same mono
/// media sample. When the device rate differs from the media's, the
/// *producer* (not this module) feeds resampled samples — the callback
/// just pops device-rate samples, which is what keeps [`Clock::now`]
/// exact.
pub fn open(
    ring: Arc<SampleRing>,
    media_rate: u32,
    playback: Playback,
) -> Result<AudioOut, PreviewError> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| PreviewError::NoAudio("the host has no default output device".into()))?;

    let candidates = device
        .supported_output_configs()
        .map_err(|error| PreviewError::NoAudio(error.to_string()))?
        .collect::<Vec<_>>();

    // Native media rate first (identity resample), else the device's
    // maximum — on Linux hosts that's the device's own default.
    let native = candidates
        .iter()
        .find_map(|range| range.try_with_sample_rate(media_rate))
        .or_else(|| candidates.first().map(|range| range.with_max_sample_rate()));
    let Some(native) = native else {
        return Err(PreviewError::NoAudio(
            "the output device exposes no configurations".into(),
        ));
    };
    let config: cpal::StreamConfig = native.into();
    let device_rate = config.sample_rate;
    let channels = config.channels.max(1);

    // The callback owns the clock; the caller gets the same Arc back
    // through the AudioOut.
    let clock = Arc::new(Clock::new(device_rate as f64));
    let error_handler = |error| eprintln!("scoreline-preview audio: {error}");
    let stream = device
        .build_output_stream(
            config,
            data_callback(ring, Arc::clone(&clock), channels, playback),
            error_handler,
            None,
        )
        .map_err(|error| PreviewError::NoAudio(format!("can't build output stream: {error}")))?;
    stream
        .play()
        .map_err(|error| PreviewError::NoAudio(format!("can't start output stream: {error}")))?;

    Ok(AudioOut {
        _stream: stream,
        device_rate,
        clock,
    })
}

/// Builds the device callback: pop one mono media sample per frame from
/// the ring, fan it out to every channel (see [`fan_out`]).
fn data_callback(
    ring: Arc<SampleRing>,
    clock: Arc<Clock>,
    channels: u16,
    playback: Playback,
) -> impl FnMut(&mut [f32], &cpal::OutputCallbackInfo) + Send + 'static {
    move |out: &mut [f32], _info: &cpal::OutputCallbackInfo| {
        fan_out(out, &ring, &clock, channels, &playback);
    }
}

/// One callback's worth of output: interleaved frames filled from the
/// ring's mono stream. Every *frame* popped counts once toward the
/// clock, whether it came from the ring or was an underrun zero —
/// silence keeps real elapsed time moving. Samples beyond the last
/// full frame (device buffers are whole frames, so this is just
/// insurance) are zeroed rather than left holding a stale value.
fn fan_out(out: &mut [f32], ring: &SampleRing, clock: &Clock, channels: u16, playback: &Playback) {
    // A paused preview must not consume the ring or advance media time:
    // the last presented frame and the audio position then describe the
    // same instant, which is what a feedback report records.
    if playback.is_paused() {
        out.fill(0.0);
        return;
    }
    let channels = channels.max(1) as usize;
    let frames = out.len() / channels;
    let mut media = vec![0.0_f32; frames];
    let fetched = ring.pop(&mut media) as u64;
    for (frame, value) in media.iter().enumerate() {
        let first = frame * channels;
        out[first..first + channels].fill(*value);
    }
    out[frames * channels..].fill(0.0);
    clock.advance(fetched);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`fan_out`]'s contract, minus the device: mono out of the ring,
    /// fanned out to every channel, clock advanced by frames served.
    #[test]
    fn fan_out_serves_frames_and_advances_the_clock() {
        let ring = SampleRing::new(16);
        ring.push(&[0.0, 3.0, 6.0]); // three media samples
        let clock = Clock::new(8.0);
        let mut out = vec![9.9_f32; 3 * 2 + 1]; // odd tail exercises bounds

        fan_out(&mut out, &ring, &clock, 2, &Playback::new());

        assert_eq!(clock.played(), 3, "three frames served");
        assert_eq!(out[..6], [0.0, 0.0, 3.0, 3.0, 6.0, 6.0]);
        assert_eq!(out[6], 0.0, "underrun tail goes silent, not stale");
    }

    #[test]
    fn a_paused_preview_writes_silence_and_freezes_the_clock() {
        let ring = SampleRing::new(16);
        ring.push(&[0.5, 0.6]);
        let clock = Clock::new(8.0);
        let playback = Playback::new();
        playback.pause();
        let mut out = vec![9.9_f32; 4];

        fan_out(&mut out, &ring, &clock, 2, &playback);

        assert_eq!(out, [0.0; 4], "paused output must not leak the ring");
        assert_eq!(clock.played(), 0, "paused output must not advance media time");
        // The samples stay queued for the resume.
        let mut resumed = vec![0.0_f32; 1];
        playback.resume();
        fan_out(&mut resumed, &ring, &clock, 1, &playback);
        assert_eq!(resumed[0], 0.5, "resume continues from the paused sample");
        assert_eq!(clock.played(), 1);
    }
}
