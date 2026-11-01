use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("failed to read audio file {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("audio decode error: {0}")]
    Symphonia(#[from] symphonia::core::errors::Error),

    #[error("no supported audio stream found in {}", path.display())]
    NoAudioStream { path: PathBuf },

    #[error("audio stream declares no sample rate")]
    NoSampleRate,
}

/// Wraps I/O errors with the file path, mirroring `midi-input`'s error shape.
pub fn io_with_path(path: impl AsRef<Path>, source: std::io::Error) -> AudioError {
    AudioError::Io {
        path: path.as_ref().to_path_buf(),
        source,
    }
}
