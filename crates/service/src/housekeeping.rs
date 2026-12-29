//! Periodic cleanup of abandoned/expired artifacts.
//!
//! Runs once at API startup and then hourly:
//! - chunked-upload sessions abandoned for `upload_retention_hours`
//!   (and orphaned `tmp/uploads/*.upload` files);
//! - crashed-render staging files under `tmp/`;
//! - stale OMR scratch directories in the system temp dir;
//! - preview `error.json` markers older than an hour and orphaned
//!   `progress.json` files;
//! - optionally, render outputs older than `output_retention_days` and
//!   preview cache entries older than `preview_retention_days` (both 0 =
//!   keep forever by default);
//! - expired preview build leases.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::AppState;

const PREVIEW_ERROR_TTL: Duration = Duration::from_secs(60 * 60);

/// Path of the scratch file for one in-progress chunked upload.
pub fn upload_temp_path(data_dir: &Path, upload_id: &str) -> PathBuf {
    data_dir
        .join("tmp")
        .join("uploads")
        .join(format!("{upload_id}.upload"))
}

/// Spawns the startup + hourly housekeeping loop. The task is cheap and
/// detached; failures are logged and retried next hour.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        loop {
            if let Err(error) = run_once(&state).await {
                tracing::warn!("housekeeping failed: {error:#}");
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct FileCleanup {
    pub upload_files: u64,
    pub temp_files: u64,
    pub preview_errors: u64,
    pub preview_progress: u64,
    pub preview_dirs: u64,
    pub omr_dirs: u64,
}

pub async fn run_once(state: &AppState) -> anyhow::Result<()> {
    let config = state.config.clone();
    let _ = sqlx::query("DELETE FROM oauth_pending WHERE expires_at < now()")
        .execute(&state.db)
        .await;
    let retention_hours = config.upload_retention_hours as i32;
    let stale_uploads: Vec<String> = sqlx::query_scalar(
        "DELETE FROM uploads
          WHERE updated_at < now() - make_interval(hours => $1)
          RETURNING id",
    )
    .bind(retention_hours)
    .fetch_all(&state.db)
    .await?;
    for id in &stale_uploads {
        let path = upload_temp_path(&config.data_dir, id);
        let _ = tokio::fs::remove_file(path).await;
    }
    if !stale_uploads.is_empty() {
        tracing::info!(count = stale_uploads.len(), "housekeeping removed stale upload sessions");
    }

    if config.output_retention_days > 0 {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, result_key FROM renders
              WHERE result_key IS NOT NULL
                AND status IN ('completed', 'failed', 'cancelled')
                AND updated_at < now() - make_interval(days => $1)",
        )
        .bind(config.output_retention_days as i32)
        .fetch_all(&state.db)
        .await?;
        let mut removed = 0_u64;
        for (id, key) in rows {
            match state.storage.delete(&key) {
                Ok(()) => {
                    sqlx::query(
                        "UPDATE renders SET result_key = NULL WHERE id = $1 AND result_key = $2",
                    )
                    .bind(&id)
                    .bind(&key)
                    .execute(&state.db)
                    .await?;
                    removed += 1;
                }
                Err(error) => {
                    tracing::warn!(%id, %key, "housekeeping could not delete old output: {error}");
                }
            }
        }
        if removed > 0 {
            tracing::info!(count = removed, "housekeeping removed expired render outputs");
        }
    }

    let active_uploads: HashSet<String> = sqlx::query_scalar("SELECT id FROM uploads")
        .fetch_all(&state.db)
        .await?
        .into_iter()
        .collect();
    let data_dir = config.data_dir.clone();
    let preview_retention_days = config.preview_retention_days;
    let retention = Duration::from_secs(config.upload_retention_hours * 3600);
    let stats = tokio::task::spawn_blocking(move || {
        cleanup_files(&data_dir, retention, preview_retention_days, &active_uploads)
    })
    .await?;
    if stats != FileCleanup::default() {
        tracing::info!(?stats, "housekeeping cleaned stale files");
    }

    sqlx::query("DELETE FROM preview_leases WHERE expires_at < now() - interval '1 day'")
        .execute(&state.db)
        .await?;
    Ok(())
}

/// Synchronous filesystem cleanup, kept separate from the DB work so it
/// can run on a blocking thread and be unit-tested.
pub fn cleanup_files(
    data_dir: &Path,
    retention: Duration,
    preview_retention_days: u64,
    active_uploads: &HashSet<String>,
) -> FileCleanup {
    let now = SystemTime::now();
    let mut stats = FileCleanup::default();
    let older_than = |path: &Path, max_age: Duration| -> bool {
        path.metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > max_age)
    };

    // Orphaned chunked-upload scratch files (no live DB session).
    let uploads_dir = data_dir.join("tmp").join("uploads");
    if let Ok(entries) = std::fs::read_dir(&uploads_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(id) = name.strip_suffix(".upload") else {
                continue;
            };
            if active_uploads.contains(id) || !older_than(&path, retention) {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                stats.upload_files += 1;
            }
        }
    }

    // Crashed-render staging files under tmp/ (not subdirectories).
    let tmp_dir = data_dir.join("tmp");
    if let Ok(entries) = std::fs::read_dir(&tmp_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && older_than(&path, retention) && std::fs::remove_file(&path).is_ok()
            {
                stats.temp_files += 1;
            }
        }
    }

    // Stale per-run OMR scratch dirs left by a crashed process.
    let system_tmp = std::env::temp_dir();
    if let Ok(entries) = std::fs::read_dir(&system_tmp) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with("scoreline-omr-")
                && path.is_dir()
                && older_than(&path, retention)
                && std::fs::remove_dir_all(&path).is_ok()
            {
                stats.omr_dirs += 1;
            }
        }
    }

    // Preview cache housekeeping.
    let previews_dir = data_dir.join("previews");
    if let Ok(entries) = std::fs::read_dir(&previews_dir) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let error = dir.join("error.json");
            if error.is_file() && older_than(&error, PREVIEW_ERROR_TTL) {
                if std::fs::remove_file(&error).is_ok() {
                    stats.preview_errors += 1;
                }
            }
            let progress = dir.join("progress.json");
            if progress.is_file() && older_than(&progress, retention) {
                if std::fs::remove_file(&progress).is_ok() {
                    stats.preview_progress += 1;
                }
            }
            let expired = preview_retention_days > 0
                && dir_older_than(&dir, Duration::from_secs(preview_retention_days * 86_400), now);
            if expired {
                if std::fs::remove_dir_all(&dir).is_ok() {
                    stats.preview_dirs += 1;
                    continue;
                }
            }
            // Drop an empty directory left behind by error/progress cleanup.
            let empty = std::fs::read_dir(&dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = std::fs::remove_dir(&dir);
            }
        }
    }
    stats
}

/// True when every file inside `dir` is older than `max_age` (an empty
/// directory counts as old).
fn dir_older_than(dir: &Path, max_age: Duration, now: SystemTime) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if !dir_older_than(&path, max_age, now) {
                return false;
            }
            continue;
        }
        let old = path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > max_age);
        if !old {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "scoreline-housekeeping-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn age_file(path: &Path, seconds: u64) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(seconds))
            .unwrap();
    }

    #[test]
    fn cleanup_removes_stale_artifacts_and_keeps_fresh_ones() {
        let root = temp_root("files");
        let uploads = root.join("tmp").join("uploads");
        std::fs::create_dir_all(&uploads).unwrap();
        let stale_upload = uploads.join("stale.upload");
        let active_upload = uploads.join("active.upload");
        std::fs::write(&stale_upload, b"old").unwrap();
        std::fs::write(&active_upload, b"live").unwrap();
        age_file(&stale_upload, 72 * 3600);
        age_file(&active_upload, 72 * 3600);

        let temp_mp4 = root.join("tmp").join("crashed.mp4");
        std::fs::write(&temp_mp4, b"old").unwrap();
        age_file(&temp_mp4, 72 * 3600);

        let preview = root.join("previews").join("abc");
        std::fs::create_dir_all(&preview).unwrap();
        std::fs::write(preview.join("bundle.json"), b"{}").unwrap();
        age_file(&preview.join("bundle.json"), 72 * 3600);
        std::fs::write(preview.join("error.json"), b"{}").unwrap();
        age_file(&preview.join("error.json"), 2 * 3600);

        let active: HashSet<String> = ["active".to_string()].into_iter().collect();
        let stats = cleanup_files(&root, Duration::from_secs(24 * 3600), 0, &active);
        assert_eq!(stats.upload_files, 1);
        assert!(!stale_upload.exists());
        assert!(active_upload.exists(), "active uploads must survive");
        assert!(!temp_mp4.exists());
        assert_eq!(stats.temp_files, 1);
        assert!(!preview.join("error.json").exists());
        assert!(preview.join("bundle.json").exists(), "bundle survives while preview retention is off");

        // Preview retention removes the whole directory only once old.
        let stats = cleanup_files(&root, Duration::from_secs(24 * 3600), 1, &active);
        assert_eq!(stats.preview_dirs, 1);
        assert!(!preview.exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
