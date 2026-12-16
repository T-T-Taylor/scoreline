//! Object storage behind a small trait: local disk for Phase 1 (a
//! Docker named volume), S3/MinIO to follow. Keeping every handler and
//! the worker behind the trait means the swap touches one file — and
//! presigned upload URLs slot in as a companion method.

use std::fs;
use std::path::{Path, PathBuf};

/// A place to read and write blobs by a stable key. Synchronous on
/// purpose: local-disk reads are fast and the S3 implementation can
/// bring its own runtime.
pub trait Storage: Send + Sync + 'static {
    /// Writes `bytes` at `key`, creating parent directories.
    fn put_bytes(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()>;
    /// Copies an existing local file into storage at `key`.
    fn copy_file(&self, src: &Path, key: &str) -> anyhow::Result<()>;
    /// Stores an existing local file at `key`. Unlike `copy_file`, the
    /// source may be moved (local storage renames when it can, so large
    /// uploads and render outputs never pay a second full write).
    fn put_file(&self, src: &Path, key: &str) -> anyhow::Result<()>;
    /// A local path this process can read the blob at (the key already
    /// being on local disk in this implementation).
    fn read_path(&self, key: &str) -> anyhow::Result<PathBuf>;
    /// Whether the key exists.
    fn exists(&self, key: &str) -> bool;
    /// Removes a blob. Missing keys are fine — deletion is always
    /// best-effort housekeeping (progress files, failed uploads).
    fn delete(&self, key: &str) -> anyhow::Result<()>;
}

/// Blobs under one root directory. The `api` writes uploads; the
/// `worker` reads them and writes outputs; both mount the same volume.
#[derive(Debug, Clone)]
pub struct LocalStorage {
    root: PathBuf,
}

impl LocalStorage {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.root.join(key)
    }
}

impl Storage for LocalStorage {
    fn put_bytes(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let path = self.path(key);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, bytes)?;
        Ok(())
    }

    fn copy_file(&self, src: &Path, key: &str) -> anyhow::Result<()> {
        let path = self.path(key);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, &path)?;
        Ok(())
    }

    fn put_file(&self, src: &Path, key: &str) -> anyhow::Result<()> {
        let path = self.path(key);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::rename(src, &path).is_err() {
            fs::copy(src, &path)?;
            let _ = fs::remove_file(src);
        }
        Ok(())
    }

    fn read_path(&self, key: &str) -> anyhow::Result<PathBuf> {
        let path = self.path(key);
        if !path.exists() {
            anyhow::bail!("storage key {key} not found");
        }
        Ok(path)
    }

    fn exists(&self, key: &str) -> bool {
        self.path(key).exists()
    }

    fn delete(&self, key: &str) -> anyhow::Result<()> {
        match fs::remove_file(self.path(key)) {
            Ok(()) => Ok(()),
            // Already gone is success for best-effort cleanup.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}