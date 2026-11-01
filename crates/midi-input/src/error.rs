use midly::Error as MidlyError;
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum MidiError {
    #[error("failed to read MIDI file {}: {source}", path.display())]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid Standard MIDI File: {0}")]
    Parse(#[from] MidlyError),

    #[error("malformed timing division: {0}")]
    InvalidTiming(String),
}

/// Reads `path` with I/O errors wrapped as [`MidiError::Io`].
pub fn read_file(path: impl AsRef<Path>) -> Result<Vec<u8>, MidiError> {
    std::fs::read(path.as_ref()).map_err(|source| MidiError::Io {
        path: path.as_ref().to_path_buf(),
        source,
    })
}
