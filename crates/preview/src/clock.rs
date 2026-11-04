//! The preview's sync core — pure, deterministic, unit-tested.
//!
//! One clock drives everything: the audio callback counts the *device*
//! samples it has actually delivered, and media time is simply
//! `device_samples_played / device_rate`. Linear resampling preserves
//! wall-clock alignment (one device sample is one `1/device_rate`
//! second, whatever the media rate was), so a rate mismatch never bends
//! the timeline — it only makes [`resample::resample_at`] math
//! non-trivial. Video frame *t* is presented when `clock.now() ≥ t`;
//! if the audio device is missing, the same [`Clock`] is advanced by a
//! plain wall-clock ticker instead and the preview plays silently.

/// The playback clock: device samples delivered so far.
///
/// Shared between the audio callback (which advances it) and the
/// frame loop (which waits on it). One `f64` multiply per read.
#[derive(Debug)]
pub struct Clock {
    played: std::sync::atomic::AtomicU64,
    rate: f64,
}

impl Clock {
    pub fn new(device_rate: f64) -> Self {
        Self {
            played: std::sync::atomic::AtomicU64::new(0),
            rate: device_rate,
        }
    }

    /// Media time in seconds — `device_samples_played / device_rate`.
    pub fn now(&self) -> f64 {
        self.played
            .load(std::sync::atomic::Ordering::Relaxed) as f64
            / self.rate
    }

    /// The audio callback reports the samples it just delivered.
    pub fn advance(&self, device_samples: u64) {
        self.played
            .fetch_add(device_samples, std::sync::atomic::Ordering::Relaxed);
    }

    /// Device samples delivered so far (the clock's raw counter).
    pub fn played(&self) -> u64 {
        self.played
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The device sample rate this clock counts in.
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Rewinds/rewrites the clock (preview from an offset).
    pub fn set(&self, device_samples: u64) {
        self.played
            .store(device_samples, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A single-producer/single-consumer lock-free ring of `f32` samples.
///
/// Positions are absolute (never wrap); slots are addressed modulo the
/// capacity, so producer and consumer never contend — the producer may
/// be ahead by at most `capacity` samples, the consumer can never
/// observe a torn write (samples fully written before the cursor is
/// advanced).
///
/// SAFETY (the `unsafe impl`s below): slots are accessed through raw
/// element pointers only, never through shared section references, and
/// the two cursors guarantee *disjoint* index ranges: the producer
/// touches only `[written, …written+p)`, the consumer only
/// `[read …read+r)` with `r ≤ p` and `written ≥ read` always held, so
/// no slot is ever read and written concurrently. Reads observe fully
/// written values via the cursor release/acquire pairing.
#[derive(Debug)]
pub struct SampleRing {
    slots: Box<[std::cell::UnsafeCell<f32>]>,
    written: std::sync::atomic::AtomicU64,
    read: std::sync::atomic::AtomicU64,
}

unsafe impl Send for SampleRing {}
unsafe impl Sync for SampleRing {}

impl SampleRing {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            slots: (0..capacity)
                .map(|_| std::cell::UnsafeCell::new(0.0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            written: 0.into(),
            read: 0.into(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Samples available to read right now.
    pub fn available(&self) -> u64 {
        self.written.load(std::sync::atomic::Ordering::Acquire)
            - self.read.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Absolute count of samples ever pushed — the device index of the
    /// *next* slot the (sole) producer will fill, which is exactly the
    /// index [`resample_at`] expects.
    pub fn written(&self) -> u64 {
        self.written.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Pushes as many of `source` as fit, returning how many went in.
    /// Cursors are read once per call (both monotonic); per-slot modulo
    /// addressing keeps the wraparound trivial at callback sizes.
    pub fn push(&self, source: &[f32]) -> usize {
        use std::sync::atomic::Ordering::{Acquire, Release};
        let capacity = self.slots.len() as u64;
        let write = self.written.load(Acquire);
        let read = self.read.load(Acquire);
        let space = capacity - (write - read);
        let count = (source.len() as u64).min(space) as usize;
        // SAFETY: sole-producer writes to slots [write, write+count);
        // see the struct comment for why consumers never hit these.
        let slots = self.slots.as_ptr();
        for (offset, &value) in source[..count].iter().enumerate() {
            let slot = ((write + offset as u64) % capacity) as usize;
            unsafe {
                *(*slots.add(slot)).get() = value;
            };
        }
        self.written.store(write + count as u64, Release);
        count
    }

    /// Pops up to `out.len()` samples, zero-filling the rest (underrun
    /// plays silence — the clock keeps flowing, media time stays true).
    /// Returns how many came from the ring.
    pub fn pop(&self, out: &mut [f32]) -> usize {
        use std::sync::atomic::Ordering::{Acquire, Release};
        let fresh = self.written.load(Acquire);
        let read = self.read.load(Acquire);
        let fetched = out.len().min((fresh - read) as usize);
        // SAFETY: sole-consumer reads of slots [read, read+fetched);
        // the producer never writes a slot before the `written` cursor
        // advertises it — see the struct comment.
        let slots = self.slots.as_ptr();
        for (slot, out) in out[..fetched].iter_mut().enumerate() {
            let position = (read + slot as u64) % self.slots.len() as u64;
            *out = unsafe { *(*slots.add(position as usize)).get() };
        }
        self.read.store(read + fetched as u64, Release);
        for out in out[fetched..].iter_mut() {
            *out = 0.0;
        }
        fetched
    }
}

/// Linear-interpolated resample of `media` (at `media_rate`) into the
/// device clock: device sample `n` reads media position
/// `n · media_rate/device_rate`. Stateless by design — position is a
/// pure function of the device index, so producer and clock can never
/// disagree about where we are.
///
/// Past the end of `media` (end of the recording), the last sample
/// repeats; callers stop feeding before that matters.
pub fn resample_at(
    media: &[f32],
    media_rate: f64,
    device_rate: f64,
    device_index: u64,
) -> f32 {
    let position = device_index as f64 * media_rate / device_rate;
    let index = position.floor();
    if index < 0.0 {
        return 0.0;
    }
    let index = index as usize;
    let fraction = (position - index as f64) as f32;
    let here = media.get(index).copied().unwrap_or(0.0);
    let next = media.get(index + 1).copied().unwrap_or(here);
    here + (next - here) * fraction
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_counts_samples_at_its_rate() {
        let clock = Clock::new(48_000.0);
        assert_eq!(clock.now(), 0.0);
        clock.advance(48_000);
        assert!((clock.now() - 1.0).abs() < 1e-12, "48k samples @48 kHz = 1s");
        clock.set(2 * 48_000);
        assert_eq!(clock.now(), 2.0);
    }

    #[test]
    fn ring_carries_samples_through_wraparound() {
        // Capacity 7 (deliberately awkward vs the 5-sample callbacks).
        let ring = SampleRing::new(7);
        let source: Vec<f32> = (1..=20).map(|n| n as f32).collect();
        let mut delivered: Vec<f32> = Vec::new();
        let mut produced = 0;
        while delivered.len() < source.len() {
            produced += ring.push(&source[produced..]);
            let mut out = [0.0_f32; 5];
            ring.pop(&mut out);
            delivered.extend_from_slice(&out);
        }
        delivered.truncate(source.len());
        assert_eq!(delivered, source, "every sample survives the wrap");
    }

    #[test]
    fn ring_underrun_plays_silence_and_keeps_position() {
        let ring = SampleRing::new(4);
        let mut out = [7.7_f32; 3];
        assert_eq!(ring.pop(&mut out), 0);
        assert_eq!(out, [0.0; 3], "underrun → zeros, not garbage");
        ring.push(&[1.0]);
        let mut out = [7.7_f32; 3];
        assert_eq!(ring.pop(&mut out), 1);
        assert_eq!(out, [1.0, 0.0, 0.0]);
    }

    #[test]
    fn resample_identity_at_matching_rates() {
        let media: Vec<f32> = vec![0.0, 1.0, 2.0, 3.0];
        for n in 0..3_u64 {
            let value = resample_at(&media, 44_100.0, 44_100.0, n);
            assert!((value - n as f32).abs() < 1e-6, "sample {n}: {value}");
        }
    }

    #[test]
    fn resample_upsample_holds_last_sample_at_the_end() {
        // Two-device-samples per media sample; reading one device
        // sample past the media end interpolates media[1] with the
        // repeat of itself (the documented end-of-track clamp).
        let media = vec![0.0_f32, 2.0];
        assert_eq!(resample_at(&media, 1.0, 2.0, 0), 0.0); // media pos 0.0
        assert_eq!(resample_at(&media, 1.0, 2.0, 1), 1.0); // pos 0.5: midpoint
        assert_eq!(resample_at(&media, 1.0, 2.0, 2), 2.0); // pos 1.0
        assert_eq!(resample_at(&media, 1.0, 2.0, 3), 2.0); // pos 1.5: clamp
    }

    #[test]
    fn resample_across_rate_mismatch_hits_media_samples() {
        // 50 Hz media, 100 Hz device: every media sample lands on an
        // even device index and odd ones interpolate between.
        let media: Vec<f32> = (0..10).map(|n| (n * 10) as f32).collect(); // 0,10,20…
        assert_eq!(resample_at(&media, 50.0, 100.0, 0), 0.0);
        assert_eq!(resample_at(&media, 50.0, 100.0, 2), 10.0);
        assert_eq!(resample_at(&media, 50.0, 100.0, 1), 5.0, "odd halves midway");
        assert_eq!(resample_at(&media, 50.0, 100.0, 4), 20.0);
    }
}
