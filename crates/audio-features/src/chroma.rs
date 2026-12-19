//! Chroma computation: windowed FFT → soft pitch-class folding → L2 norm.
//!
//! Output layout: one `[f32; 12]` per hop, bin 0 = C, 1 = C#, …, 11 = B.
//! Frames are L2-normalized so the alignment core can compare with cosine
//! distance; all-zero frames (silence) stay all-zero.

use rustfft::num_complex::Complex;
use rustfft::FftPlanner;

use crate::decode::decode_file;
use crate::error::AudioError;

/// Human-readable pitch class names, index = chroma bin.
pub const PITCH_CLASSES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// Chroma extraction parameters. Keep the `hop_size` consistent with the
/// alignment core's score-chroma frame grid — that is what keeps both time
/// axes commensurate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChromaOptions {
    /// Analysis window in samples (2048 ≈ 46 ms at 44.1 kHz).
    pub window_size: usize,
    /// Hop between window centers in samples (512 ≈ 11.6 ms at 44.1 kHz).
    pub hop_size: usize,
    /// Concert pitch reference (A4) in Hz.
    pub reference: f32,
    /// Lowest frequency folded into the chroma, Hz (C2 by default).
    pub min_frequency: f32,
    /// Highest frequency folded into the chroma, Hz (C7 by default).
    pub max_frequency: f32,
}

impl Default for ChromaOptions {
    fn default() -> Self {
        Self {
            window_size: 4096,
            hop_size: 512,
            reference: 440.0, // A4
            min_frequency: 65.41,
            max_frequency: 2093.0,
        }
    }
}

/// Chroma feature set for one piece of audio.
#[derive(Debug, Clone, PartialEq)]
pub struct ChromaFeatures {
    /// One 12-bin spectral chroma vector per hop; L2-normalized.
    pub frames: Vec<[f32; 12]>,
    /// Pitched salience of each frame, in the same order as `frames`:
    /// the L2 norm of the chroma vector before normalization. This keeps
    /// the magnitude the normalized vectors throw away, so callers can
    /// tell a real attack from a quiet sustain or room noise.
    pub energies: Vec<f32>,
    /// Broadband spectral-flux onset strength per frame, in the same
    /// order as `frames`: the mean positive log-magnitude change across
    /// FFT bins from 65 Hz to 4 kHz between consecutive frames. A struck
    /// note (even a soft one over a ringing chord, or a repeat of the
    /// same pitch) lifts many bins at once and spikes here; a decaying
    /// chord only reshuffles partials and barely moves it. Empty on
    /// synthetic/manual features that did not come from an FFT.
    pub onset_strength: Vec<f32>,
    /// Wiener entropy / spectral flatness per frame, in the same order as
    /// `frames`: geometric mean over arithmetic mean of the power spectrum
    /// between 100 Hz and 4 kHz. Tonal piano frames sit far below 0.003
    /// (many sharp partials, most bins near zero); speech, noise and
    /// silence approach or reach much higher values, which makes this a
    /// reliable music/non-music separator for trimming spoken intros and
    /// outros. Empty on synthetic/manual features that did not come from
    /// an FFT.
    pub spectral_flatness: Vec<f32>,
    /// Broadband RMS level of each frame, in the same order as `frames`
    /// (Hann-window normalized, so a full-scale sine reads ~0.707).
    /// Constrains tonal-note salience: a quiet decaying tail and a loud
    /// spoken outro can both be non-musical by flatness, but only the
    /// spoken outro carries sustained level. Empty on synthetic/manual
    /// features that did not come from an FFT.
    pub levels: Vec<f32>,
    /// Real-world time covered by one frame = `hop_size / sample_rate`.
    pub hop_time: f64,
    /// Native sample rate of the decoded audio (no resampling performed).
    pub sample_rate: u32,
    /// Exact duration of the decoded audio, seconds.
    pub audio_duration: f64,
    /// The options these features were extracted with.
    pub options: ChromaOptions,
}

impl ChromaFeatures {
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Center-ish time of `frame` (its window *start*), seconds.
    pub fn feature_time(&self, frame: usize) -> f64 {
        frame as f64 * self.hop_time
    }

    /// Total time the feature frames span, seconds.
    pub fn total_feature_time(&self) -> f64 {
        self.frames.len() as f64 * self.hop_time
    }
}

/// Extracts chroma from an audio file (MP3/WAV/FLAC/m4a/AAC/OGG…).
pub fn extract_chroma_file(
    path: impl AsRef<std::path::Path>,
) -> Result<ChromaFeatures, AudioError> {
    extract_chroma_file_with(path, ChromaOptions::default())
}

/// Extracts chroma from an audio file with custom [`ChromaOptions`].
pub fn extract_chroma_file_with(
    path: impl AsRef<std::path::Path>,
    options: ChromaOptions,
) -> Result<ChromaFeatures, AudioError> {
    let decoded = decode_file(&path)?;
    Ok(extract_chroma(
        &decoded.samples,
        decoded.sample_rate,
        options,
    ))
}

/// Extracts chroma from already-decoded mono samples.
pub fn extract_chroma(samples: &[f32], sample_rate: u32, options: ChromaOptions) -> ChromaFeatures {
    let hop_time = if sample_rate > 0 {
        options.hop_size as f64 / f64::from(sample_rate)
    } else {
        0.0
    };

    if sample_rate == 0 || samples.is_empty() || options.window_size < 2 || options.hop_size == 0 {
        return ChromaFeatures {
            frames: Vec::new(),
            energies: Vec::new(),
            onset_strength: Vec::new(),
            spectral_flatness: Vec::new(),
            levels: Vec::new(),
            hop_time,
            sample_rate,
            audio_duration: if sample_rate > 0 {
                samples.len() as f64 / f64::from(sample_rate)
            } else {
                0.0
            },
            options,
        };
    }

    // Windows are centered on each frame's time `frame * hop_time`, so a
    // transient's onset lands on its true clock instant and a longer
    // analysis window does not bias timing. Frames tile the track at the
    // hop rate; edges are zero-padded.
    let frame_count = samples.len().div_ceil(options.hop_size).max(1);
    let mut frames = Vec::with_capacity(frame_count);
    let mut energies = Vec::with_capacity(frame_count);
    let mut onset_strength = Vec::with_capacity(frame_count);
    let mut spectral_flatness = Vec::with_capacity(frame_count);
    let mut levels = Vec::with_capacity(frame_count);

    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(options.window_size);
    let mut scratch = vec![Complex::new(0.0, 0.0); fft.get_inplace_scratch_len()];
    let mut windowed: Vec<Complex<f32>> = vec![Complex::new(0.0, 0.0); options.window_size];
    let hann = hann_window(options.window_size);
    let half = options.window_size as isize / 2;
    // Spectral-flux band, 65 Hz–4 kHz: broad enough to see both low
    // piano fundamentals and the upper partials / hammer transient that
    // make a strike stand out from a decaying chord.
    let bins_per_hz = options.window_size as f64 / f64::from(sample_rate);
    let flux_lo = ((65.0 * bins_per_hz).ceil() as usize).max(1);
    let flux_hi = ((4000.0 * bins_per_hz).floor() as usize)
        .min(options.window_size / 2 - 1)
        .max(flux_lo);
    let flux_bins = (flux_hi - flux_lo + 1).max(1) as f32;
    // Spectral-flatness band, 100 Hz–4 kHz: broad enough that speech
    // fricatives and room noise flatten it while the piano's harmonic
    // peaks keep the geometric mean tiny. The 1e-12 floor keeps digital
    // silence at flatness 1.0 (no bins, so no music).
    let flat_lo = ((100.0 * bins_per_hz).ceil() as usize).max(1);
    let flat_hi = ((4000.0 * bins_per_hz).floor() as usize)
        .min(options.window_size / 2 - 1)
        .max(flat_lo);
    let mut previous_log_magnitude: Vec<f32> = Vec::new();
    let hann_energy: f32 = hann.iter().map(|weight| weight * weight).sum::<f32>();
    let hann_energy = hann_energy.max(1e-12);

    for frame in 0..frame_count {
        let start = frame as isize * options.hop_size as isize - half;
        for slot in windowed.iter_mut() {
            *slot = Complex::new(0.0, 0.0);
        }
        let from = start.max(0) as usize;
        let to = (start + options.window_size as isize).min(samples.len() as isize).max(0) as usize;
        let mut window_energy = 0.0_f32;
        for sample_index in from..to {
            let window_index = (sample_index as isize - start) as usize;
            let value = samples[sample_index] * hann[window_index];
            window_energy += value * value;
            windowed[window_index] = Complex::new(value, 0.0);
        }
        levels.push((window_energy / hann_energy).max(0.0).sqrt());
        fft.process_with_scratch(&mut windowed, &mut scratch);
        // Broadband onset strength before chroma folding: log magnitude
        // compresses loudness so soft passages still show attacks, and
        // positive-only differences ignore releases and fading partials.
        let current_log_magnitude: Vec<f32> = (flux_lo..=flux_hi)
            .map(|bin| windowed[bin].norm().ln_1p())
            .collect();
        let flux = if frame == 0 {
            0.0_f32
        } else {
            current_log_magnitude
                .iter()
                .zip(&previous_log_magnitude)
                .map(|(current, previous)| (current - previous).max(0.0))
                .sum::<f32>()
                / flux_bins
        };
        onset_strength.push(flux);
        previous_log_magnitude = current_log_magnitude;
        let mut log_sum = 0.0_f64;
        let mut power_sum = 0.0_f64;
        let flat_count = (flat_hi - flat_lo + 1).max(1) as f64;
        for bin in &windowed[flat_lo..=flat_hi] {
            let power = f64::from(bin.norm_sqr()) + 1e-12;
            log_sum += power.ln();
            power_sum += power;
        }
        let arithmetic = (power_sum / flat_count).max(1e-12);
        let geometric = (log_sum / flat_count).exp();
        spectral_flatness.push((geometric / arithmetic).clamp(0.0, 1.0) as f32);
        let (chroma, energy) = spectral_bins_to_chroma(&windowed, sample_rate, &options);
        frames.push(chroma);
        energies.push(energy);
    }

    ChromaFeatures {
        frames,
        energies,
        onset_strength,
        spectral_flatness,
        levels,
        hop_time,
        sample_rate,
        audio_duration: samples.len() as f64 / f64::from(sample_rate),
        options,
    }
}

/// Folds the power spectrum of one FFT frame into the 12 pitch classes.
///
/// Only **spectral peaks** contribute, with a minimum separation of ~3 bins
/// (main-lobe width): strongest-first acceptance suppresses the shoulders a
/// short window produces next to a real tone, which would otherwise map to
/// neighboring pitch classes and blur the chroma. Peak bins then fold softly
/// into the two nearest pitch classes, weighted by how far the bin frequency
/// is from an exact equal-tempered pitch. Bins outside
/// `min_frequency..max_frequency` and the Nyquist region are ignored, as is DC.
fn spectral_bins_to_chroma(
    bins: &[Complex<f32>],
    sample_rate: u32,
    options: &ChromaOptions,
) -> ([f32; 12], f32) {
    let mut chroma = [0.0_f32; 12];

    let bins_per_hz = bins.len() as f64 / f64::from(sample_rate);
    let first = ((options.min_frequency as f64 * bins_per_hz).ceil() as usize).max(1);
    let last = (options.max_frequency as f64 * bins_per_hz).floor() as usize;
    let last = last.min(bins.len() / 2 - 1); // stay clear of Nyquist/DC folding
    let power = |i: usize| bins[i].norm_sqr() as f64;

    // Candidate peaks: local power maxima (plateaux keep one representative).
    let mut peaks: Vec<(usize, f64)> = (first..=last)
        .filter(|&i| {
            let this = power(i);
            this > 0.0 && power(i - 1) < this && power(i + 1) <= this
        })
        .map(|i| (i, power(i)))
        .collect();
    peaks.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // Accept strongest-first, keeping peaks ≥ 3 bins apart so a tone's own
    // main-lobe shoulders (≤ 2 bins away) can't slip in as fake notes.
    const MIN_PEAK_SEPARATION: usize = 3;
    let mut accepted: Vec<(usize, f64)> = Vec::new();
    for (i, peak_power) in peaks {
        if accepted
            .iter()
            .all(|&(j, _)| (i as i64).abs_diff(j as i64) >= MIN_PEAK_SEPARATION as u64)
        {
            accepted.push((i, peak_power));
        }
    }

    for (i, peak_power) in accepted {
        // Refine the peak's fractional bin by parabolic interpolation on the
        // log-power curve — FFT bin spacing (21.5 Hz at 2048) is coarser than
        // a semitone at the piano's low end, so raw bin centers would smear
        // scores of a tone's power onto the neighboring pitch class.
        let refined = parabolic_peak(power, i);
        let frequency = refined / bins_per_hz;
        // Float pitch in semitones relative to concert A: A4=440 → 69.
        let pitch = 69.0 + 12.0 * (frequency / f64::from(options.reference)).log2();
        let nearest = pitch.floor();
        let frac = pitch - nearest;
        let bin = (nearest as i64).rem_euclid(12) as usize;
        chroma[bin] += (peak_power * (1.0 - frac)) as f32;
        chroma[(bin + 1) % 12] += (peak_power * frac) as f32;
    }

    let energy = chroma.iter().map(|v| v * v).sum::<f32>().sqrt();
    l2_normalize(&mut chroma);
    (chroma, energy)
}

/// Parabolic vertex estimate of the peak position near bin `center`, in the
/// same units as bin indices (`center + δ`, δ ∈ [−0.5, 0.5]).
fn parabolic_peak(power: impl Fn(usize) -> f64, center: usize) -> f64 {
    // In log domain the windowed sinusoid's main lobe is a parabola.
    let log = |v: f64| -> f64 {
        if v > 0.0 {
            v.ln()
        } else {
            f64::NEG_INFINITY
        }
    };
    let y0 = log(power(center - 1));
    let y1 = log(power(center));
    let y2 = log(power(center + 1));
    let denom = y0 - 2.0 * y1 + y2;
    if !y0.is_finite() || !y2.is_finite() || denom >= 0.0 {
        return center as f64;
    }
    let delta = 0.5 * (y0 - y2) / denom;
    if delta.abs() >= 0.5 {
        center as f64
    } else {
        center as f64 + delta
    }
}

/// In-place L2 normalization (unit norm). An all-zero frame stays all-zero
/// — silence yields a zero vector rather than a synthetic pitch.
pub fn l2_normalize(frame: &mut [f32; 12]) {
    let norm: f32 = frame.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for value in frame.iter_mut() {
            *value /= norm;
        }
    }
}

/// Periodic Hann window (divisor `n`, standard for spectral analysis).
fn hann_window(n: usize) -> Vec<f32> {
    const TAU: f32 = std::f32::consts::TAU;
    (0..n)
        .map(|i| 0.5 * (1.0 - (TAU * i as f32 / n as f32).cos()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Equal-tempered frequency for MIDI pitch `p`, A4 = 440 Hz.
    fn freq(pitch: f32) -> f32 {
        ChromaOptions::default().reference * ((pitch - 69.0) / 12.0).exp2()
    }

    fn sine(freq_hz: f32, seconds: f32, amplitude: f32) -> Vec<f32> {
        let rate = 44100.0;
        (0..(seconds * rate) as usize)
            .map(|i| amplitude * (std::f32::consts::TAU * freq_hz * i as f32 / rate).sin())
            .collect()
    }

    fn extract(samples: &[f32]) -> ChromaFeatures {
        extract_chroma(samples, 44100, ChromaOptions::default())
    }

    fn dominant_bin(frame: [f32; 12]) -> usize {
        frame
            .iter()
            .enumerate()
            .max_by(|l, r| l.1.total_cmp(r.1))
            .unwrap()
            .0
    }

    #[test]
    fn pure_tones_land_on_their_pitch_class() {
        // C4=261.63 → bin 0, A4=440 → bin 9, B4=493.88 → bin 11.
        for (pitch, expected_bin) in [(60.0, 0usize), (69.0, 9), (71.0, 11)] {
            let chroma = extract(&sine(freq(pitch), 1.0, 0.5));
            assert_eq!(chroma.frame_count(), 87, "pitch {pitch}");
            assert_eq!(
                dominant_bin(chroma.frames[10]),
                expected_bin,
                "pitch {pitch}"
            );
        }
    }

    #[test]
    fn two_tones_appear_together() {
        let mut samples = sine(freq(60.0), 1.0, 0.4);
        for (i, &s) in sine(freq(64.0), 1.0, 0.4).iter().enumerate() {
            samples[i] += s;
        }
        let frame = extract(&samples).frames[10];
        assert_eq!(dominant_bin(frame), 0, "C4 hits first");
        assert!(frame[4] > 0.25, "E4 must carry real weight: {frame:?}");
        // Both tones together dominate everything else.
        let others = frame
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 0 && *i != 4)
            .map(|(_, v)| *v)
            .fold(0.0_f32, f32::max);
        assert!(
            others < 0.15,
            "off-pitch classes must stay quiet: {frame:?}"
        );
    }

    #[test]
    fn a_whole_step_dyad_resolves_into_both_tones() {
        // D4 + E4 (a whole step at ~294/330 Hz) are only ~3.4 FFT bins
        // apart at 4096 points; the old 2048-point window merged them
        // into a phantom D#. Both real pitch classes must survive.
        let mut samples = sine(freq(62.0), 1.0, 0.4);
        for (i, &s) in sine(freq(64.0), 1.0, 0.4).iter().enumerate() {
            samples[i] += s;
        }
        let frame = extract(&samples).frames[20];
        assert!(frame[2] > 0.25, "D4 must carry real weight: {frame:?}");
        assert!(frame[4] > 0.25, "E4 must carry real weight: {frame:?}");
        assert!(
            frame[3] < frame[2].min(frame[4]),
            "no phantom D# between them: {frame:?}"
        );
    }

    #[test]
    fn silence_stays_zero() {
        let chroma = extract(&vec![0.0; 44100]);
        assert_eq!(chroma.frame_count(), 87);
        assert!(chroma.frames.iter().all(|f| f.iter().all(|&v| v == 0.0)));
        assert!(chroma.energies.iter().all(|&e| e == 0.0));
    }

    #[test]
    fn normalization_scales_out_loudness() {
        let loud = extract(&sine(freq(69.0), 0.5, 0.8));
        let quiet = extract(&sine(freq(69.0), 0.5, 0.008));
        for (&l, &q) in loud.frames[20].iter().zip(quiet.frames[20].iter()) {
            assert!((l - q).abs() < 1e-5, "{l} vs {q}");
        }
        // Normalization hides loudness in the bins, but the salience
        // keeps it so a tail can be told from a played attack.
        assert!(
            loud.energies[20] > quiet.energies[20] * 10.0,
            "{} vs {}",
            loud.energies[20],
            quiet.energies[20]
        );
    }

    #[test]
    fn frames_cover_full_duration_including_lead_out() {
        // 1 s @ 44.1 kHz, hop 512: frames are centered on 0, 512, …, and
        // the track's length is tiled at the hop rate → ceil(44100/512)=87.
        let chroma = extract(&vec![0.0; 44100]);
        assert_eq!(chroma.frame_count(), 87);
        assert!((chroma.hop_time - 512.0 / 44100.0).abs() < 1e-12);

        let short = extract(&vec![0.0; 100]); // shorter than one window
        assert_eq!(short.frame_count(), 1, "partial frame still produced");
        assert_eq!(extract(&[]).frame_count(), 0);
    }

    #[test]
    fn pitch_classes_indexing_is_convention() {
        assert_eq!(PITCH_CLASSES[0], "C");
        assert_eq!(PITCH_CLASSES[9], "A");
        assert_eq!(PITCH_CLASSES[11], "B");
    }
}
