//! The render worker: claims queued renders (Postgres
//! `FOR UPDATE SKIP LOCKED` — the database is the queue at this
//! scale), runs each through `scoreline-export`'s `run_job` on a
//! blocking thread, and writes its typed `Progress` events to the
//! `render_events` table for the API's SSE endpoint to relay.
//!
//! Cancellation is cross-process: the cancel endpoint flips a render's
//! `status` to `cancelling`, the event drainer sees it and trips the
//! job's [`CancelToken`], and `run_job` stops at its next phase
//! boundary (matching the documented semantics: a compose already in
//! flight finishes; nothing after it starts).

use std::time::Duration;

use sqlx::PgPool;

use scoreline_core::{
    Color, CropKeyframe, FallingStyle, Rect, StyleType, Theme, TimeoutTextStyle,
};
use scoreline_export::{run_job, CancelToken, ExportError, ExportJob, Progress};
use scoreline_pdf_input::{default_omr_backend, TranscribeOptions};

use crate::models::{Render, STATUS_CANCELLING, STATUS_QUEUED, STATUS_RUNNING};
use crate::AppState;

/// Claims the oldest queued render atomically and returns it, or `None`
/// when the queue is empty.
pub async fn claim_next(db: &PgPool, worker_id: &str) -> anyhow::Result<Option<Render>> {
    let render = sqlx::query_as::<_, Render>(
        "UPDATE renders
            SET status = $2, claimed_at = now(), updated_at = now(), worker_id = $3
          WHERE id = (
                SELECT id FROM renders
                 WHERE status = $1
                 ORDER BY created_at
                 LIMIT 1
                 FOR UPDATE SKIP LOCKED
          )
          RETURNING *",
    )
    .bind(STATUS_QUEUED)
    .bind(STATUS_RUNNING)
    .bind(worker_id)
    .fetch_optional(db)
    .await?;
    Ok(render)
}

/// Runs one claimed render to a terminal status. Errors here are
/// logged by the caller; the render row itself is marked failed.
pub async fn process_render(app: &AppState, render: &Render) -> anyhow::Result<()> {
    let rid = render.id.clone();

    // Resolve the two inputs to local paths (local storage is already
    // on the shared volume; extensions preserved from upload).
    let score_asset = fetch_asset(&app.db, &render.score_asset_id).await?;
    let recording_asset = fetch_asset(&app.db, &render.recording_asset_id).await?;
    let score_path = app.storage.read_path(&score_asset)?;
    let recording_path = app.storage.read_path(&recording_asset)?;
    let background_path = match render.background_asset_id.as_deref() {
        Some(id) => {
            let background_asset = fetch_asset(&app.db, id).await?;
            Some(app.storage.read_path(&background_asset)?)
        }
        None => None,
    };

    let style = if render.style == "falling" {
        StyleType::Falling
    } else {
        StyleType::Horizontal
    };
    let theme = parse_optional::<Theme>(render.theme_json.as_deref())?;
    let band = parse_optional::<Rect>(render.band_json.as_deref())?;
    let crop = parse_optional::<Rect>(render.crop_json.as_deref())?;
    let crop_keyframes = parse_optional::<Vec<CropKeyframe>>(render.crop_keyframes_json.as_deref())?
        .unwrap_or_default();
    let output_size = match (render.output_width, render.output_height) {
        (Some(width), Some(height)) if width >= 2 && height >= 2 => {
            Some((width as u32, height as u32))
        }
        _ => None,
    };
    let window = match (render.start_sec, render.end_sec) {
        (Some(start), Some(end)) => Some((start, end)),
        _ => None,
    };

    let output_tmp = app.config.data_dir.join("tmp").join(format!("{rid}.mp4"));
    // Previews get their own result key so a draft never masquerades as
    // the deliverable in storage listings.
    let output_key = if render.preview {
        format!("outputs/{rid}.preview.mp4")
    } else {
        format!("outputs/{rid}.mp4")
    };
    // Final dirs for output staging and the OMR cache are created here:
    // the pipeline's encoder and cache open paths directly, and won't
    // make their own directories.
    if let Some(parent) = output_tmp.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = app.config.omer_cache_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let job = ExportJob {
        score: score_path,
        recording: recording_path,
        output: output_tmp.clone(),
        style,
        window,
        transcribe: TranscribeOptions {
            cache_dir: Some(app.config.omer_cache_dir.clone()),
            // Auto-select the strongest OMR engine available (same
            // policy as the CLI and the preview bundles).
            omr: default_omr_backend(),
            ..TranscribeOptions::default()
        },
        theme,
        band,
        opacity: render.opacity.map(|opacity| opacity as f32),
        uniform_measures: true,
        // ~480p decode + ultrafast encode — the settings loop's
        // look-check; OMR/alignment are identical to delivery.
        preview: render.preview.then_some((854, 480)),
        output_size,
        crop,
        crop_keyframes,
        falling_style: FallingStyle::parse(&render.falling_style)
            .unwrap_or(FallingStyle::Classic),
        background: background_path,
        timeout_sec: render.timeout_sec.map(|seconds| seconds as f32),
        timeout_text: render.timeout_text.clone().unwrap_or_default(),
        timeout_text_scale: render.timeout_text_scale as f32,
        timeout_text_style: TimeoutTextStyle::parse(&render.timeout_text_style)
            .unwrap_or(TimeoutTextStyle::Bold),
        timeout_text_color: Color::from_hex(&render.timeout_text_color)
            .unwrap_or(Color::WHITE),
        timeout_text_x: render.timeout_text_x as f32,
        timeout_text_y: render.timeout_text_y as f32,
    };

    // Stream progress events into a drainer task that persists them and
    // watches for cancels. UnboundedSender::send is sync, so the
    // blocking run_job thread can emit from inside its callback.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Progress>();
    let cancel = CancelToken::default();
    let drainer = {
        let db = app.db.clone();
        let rid = rid.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                let status: Option<String> =
                    sqlx::query_scalar("SELECT status FROM renders WHERE id = $1")
                        .bind(&rid)
                        .fetch_optional(&db)
                        .await
                        .ok()
                        .flatten();
                if status.as_deref() == Some(STATUS_CANCELLING) {
                    cancel.cancel();
                }
                let payload = serde_json::to_string(&event).unwrap_or_default();
                let _ =
                    sqlx::query("INSERT INTO render_events (render_id, payload) VALUES ($1, $2)")
                        .bind(&rid)
                        .bind(&payload)
                        .execute(&db)
                        .await;
                let _ = sqlx::query(
                    "UPDATE renders SET progress_json = $2, updated_at = now() WHERE id = $1",
                )
                .bind(&rid)
                .bind(&payload)
                .execute(&db)
                .await;
            }
        })
    };

    let sender = tx.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut on_progress = |event: Progress| {
            let _ = sender.send(event);
        };
        run_job(&job, &cancel, &mut on_progress)
    })
    .await;

    drop(tx);
    drainer.await.ok();

    match result {
        Ok(Ok(_stats)) => {
            app.storage.put_file(&output_tmp, &output_key)?;
            sqlx::query(
                "UPDATE renders SET status = 'completed', result_key = $2, error = NULL, \
                 updated_at = now() WHERE id = $1",
            )
            .bind(&rid)
            .bind(&output_key)
            .execute(&app.db)
            .await?;
        }
        Ok(Err(ExportError::Cancelled)) => {
            let _ = std::fs::remove_file(&output_tmp);
            sqlx::query(
                "UPDATE renders SET status = 'cancelled', updated_at = now() WHERE id = $1",
            )
            .bind(&rid)
            .execute(&app.db)
            .await?;
        }
        Ok(Err(error)) => {
            let _ = std::fs::remove_file(&output_tmp);
            sqlx::query(
                "UPDATE renders SET status = 'failed', error = $2, updated_at = now() \
                 WHERE id = $1",
            )
            .bind(&rid)
            .bind(error.to_string())
            .execute(&app.db)
            .await?;
        }
        Err(error) => {
            // Panicked or aborted inside the blocking thread.
            let _ = std::fs::remove_file(&output_tmp);
            anyhow::bail!("render thread failed: {error}");
        }
    }
    Ok(())
}

/// The polling cadence the worker main loop uses when the queue is
/// empty.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// One asset row's storage location, by id.
async fn fetch_asset(db: &PgPool, id: &str) -> anyhow::Result<String> {
    let storage_key: Option<String> =
        sqlx::query_scalar("SELECT storage_key FROM assets WHERE id = $1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    storage_key.ok_or_else(|| anyhow::anyhow!("asset {id} not found"))
}

/// Parses an optional JSON override (theme/band) from the render row.
fn parse_optional<T: serde::de::DeserializeOwned>(json: Option<&str>) -> anyhow::Result<Option<T>> {
    match json {
        Some(raw) => Ok(Some(serde_json::from_str(raw)?)),
        None => Ok(None),
    }
}
