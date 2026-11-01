//! Chroma feature extraction, wrapper for the decode + chroma modules.
//!
//! Pipeline (handoff §4.4):
//! 1. decode MP3/WAV/FLAC/AAC/m4a/OGG via symphonia → mono `f32` samples
//! 2. windowed FFT (Hann), window 2048 / hop 512 (~11.6 ms at 44.1 kHz)
//! 3. soft-fold spectral power into the 12 pitch classes
//! 4. L2-normalize each frame so DTW can use cosine distance
//!
//! Note on the "resample to 44.1 kHz" step from the handoff: it is *not*
//! needed here. Chroma bins are derived from actual FFT bin frequencies
//! (`bin_index * sample_rate / window_size`), so any sample rate works.
//! Instead of resampling, each [`ChromaFeatures`] records its `hop_time`
//! (= hop / sample rate), which the alignment core uses as the frame clock.

pub mod chroma;
pub mod decode;
pub mod error;

pub use chroma::{ChromaFeatures, ChromaOptions, PITCH_CLASSES, extract_chroma,
                 extract_chroma_file, extract_chroma_file_with};
pub use decode::{DecodedAudio, decode_file};
pub use error::AudioError;
