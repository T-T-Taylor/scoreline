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
//!
//! Liveness is lease-based: while a job runs, its drainer heartbeats
//! `renders.claimed_at` every second; [`requeue_stale`] re-queues (or,
//! for `cancelling`, finalizes as cancelled) only renders whose claim
//! is older than the lease. That makes multiple worker processes and
//! in-process concurrency safe: a starting worker can no longer steal
//! a live peer's job, and a crashed worker's job recovers after the
//! lease expires.

use std::time::Duration;

use sqlx::PgPool;

use scoreline_core::{Color, CropKeyframe, FallingStyle, Rect, StyleType, Theme, TimeoutTextStyle};
use scoreline_export::{run_job, CancelToken, ExportError, ExportJob, Progress};
use scoreline_pdf_input::{default_omr_backend, TranscribeOptions};

use crate::ghl;
use crate::models::{
    Render, GHL_DELIVERY_NONE, GHL_DELIVERY_QUEUED, STATUS_CANCELLED, STATUS_CANCELLING,
    STATUS_QUEUED, STATUS_RUNNING,
};
use crate::AppState;

/// Re-queues renders whose worker stopped heartbeating: `running`
/// renders older than `lease_secs` go back to `queued`; `cancelling`
/// ones are finalized as `cancelled` (the worker that would have
/// stopped them is gone). Returns how many rows were recovered.
pub async fn requeue_stale(db: &PgPool, lease_secs: u64) -> anyhow::Result<u64> {
    let result = sqlx::query(
        "UPDATE renders
            SET status = CASE WHEN status = $2 THEN $3 ELSE $4 END,
                claimed_at = NULL,
                worker_id = NULL,
                updated_at = now()
          WHERE status IN ($5, $2)
            AND (claimed_at IS NULL OR claimed_at < now() - make_interval(secs => $1))",
    )
    .bind(lease_secs as f64)
    .bind(STATUS_CANCELLING)
    .bind(STATUS_CANCELLED)
    .bind(STATUS_QUEUED)
    .bind(STATUS_RUNNING)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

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

/// Claims the oldest completed render whose GoHighLevel delivery retry is
/// queued. Delivery-only retries reuse the stored MP4 instead of
/// re-encoding. The claim records our worker id so delivery updates are
/// fenced against reaping/reclaiming; the render's own `status` stays
/// `completed`.
pub async fn claim_next_ghl_delivery(
    db: &PgPool,
    worker_id: &str,
) -> anyhow::Result<Option<Render>> {
    let render = sqlx::query_as::<_, Render>(
        "UPDATE renders
            SET ghl_delivery_status = 'pending',
                claimed_at = now(),
                worker_id = $2,
                ghl_delivery_updated_at = now()
          WHERE id = (
                SELECT id FROM renders
                 WHERE status = 'completed'
                   AND result_key IS NOT NULL
                   AND ghl_delivery_status = $1
                 ORDER BY ghl_delivery_updated_at NULLS FIRST, created_at
                 LIMIT 1
                 FOR UPDATE SKIP LOCKED
          )
          RETURNING *",
    )
    .bind(GHL_DELIVERY_QUEUED)
    .bind(worker_id)
    .fetch_optional(db)
    .await?;
    Ok(render)
}

/// Re-queues retried GHL deliveries whose worker stopped heartbeating.
/// The rendered video is already complete (`status = 'completed'`), so
/// only in-flight delivery states are reset; already uploaded/scheduled
/// stages are preserved so a retry never duplicates them.
pub async fn requeue_stale_ghl_deliveries(db: &PgPool, lease_secs: u64) -> anyhow::Result<u64> {
    let result = sqlx::query(
        "UPDATE renders
            SET ghl_delivery_status = 'queued',
                ghl_media_status = CASE
                    WHEN ghl_media_status = 'uploaded' THEN 'uploaded'
                    WHEN ghl_upload_media THEN 'pending'
                    ELSE 'none'
                END,
                ghl_media_error = NULL,
                ghl_social_status = CASE
                    WHEN ghl_social_status = 'scheduled' THEN 'scheduled'
                    WHEN ghl_social_account_ids_json IS NOT NULL THEN 'pending'
                    ELSE 'none'
                END,
                ghl_social_error = NULL,
                ghl_delivery_error = NULL,
                worker_id = NULL,
                claimed_at = NULL,
                ghl_delivery_updated_at = now(),
                updated_at = now()
          WHERE status = 'completed'
            AND result_key IS NOT NULL
            AND ghl_delivery_status IN ('pending', 'uploading', 'scheduling')
            AND (claimed_at IS NULL OR claimed_at < now() - make_interval(secs => $1))",
    )
    .bind(lease_secs as f64)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Runs one claimed GHL delivery retry for an already completed render.
pub async fn process_ghl_delivery(
    app: &AppState,
    render: &Render,
    worker_id: &str,
) -> anyhow::Result<()> {
    let rid = render.id.clone();
    let worker_id = worker_id.to_string();
    let Some(result_key) = render.result_key.as_deref() else {
        anyhow::bail!("render {rid} has no stored output to deliver");
    };
    let media_path = app.storage.read_path(result_key).ok();
    let project_name: Option<String> =
        sqlx::query_scalar("SELECT name FROM projects WHERE id = $1 AND tenant_id = $2")
            .bind(&render.project_id)
            .bind(&render.tenant_id)
            .fetch_optional(&app.db)
            .await?;

    // Keep the retry claim alive while the video uploads/posts. A long
    // upload must not look like a dead worker to the lease sweeper.
    let heartbeat = {
        let db = app.db.clone();
        let rid = rid.clone();
        let worker_id = worker_id.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                interval.tick().await;
                let owned = sqlx::query_scalar::<_, String>(
                    "UPDATE renders
                        SET claimed_at = now()
                      WHERE id = $1 AND worker_id = $2 AND status = 'completed'
                        AND ghl_delivery_status IN ('pending', 'uploading', 'scheduling')
                      RETURNING id",
                )
                .bind(&rid)
                .bind(&worker_id)
                .fetch_optional(&db)
                .await;
                if let Ok(None) = owned {
                    break;
                }
            }
        })
    };

    let outcome = ghl::deliver_render_to_ghl(
        app,
        render,
        &worker_id,
        media_path.as_deref(),
        project_name.as_deref().unwrap_or("Scoreline"),
        None,
    )
    .await;
    heartbeat.abort();
    let _ = heartbeat.await;

    match outcome {
        Ok(()) => {
            sqlx::query(
                "UPDATE renders SET worker_id = NULL, claimed_at = NULL
                  WHERE id = $1 AND worker_id = $2 AND status = 'completed'",
            )
            .bind(&rid)
            .bind(&worker_id)
            .execute(&app.db)
            .await?;
        }
        Err(error) => {
            let message = format!("GoHighLevel delivery failed unexpectedly: {error}");
            sqlx::query(
                "UPDATE renders
                    SET ghl_delivery_status = 'failed',
                        ghl_delivery_error = COALESCE(ghl_delivery_error, $3),
                        ghl_media_status = CASE WHEN ghl_media_status IN ('pending', 'uploading') THEN 'failed' ELSE ghl_media_status END,
                        ghl_social_status = CASE WHEN ghl_social_status IN ('pending', 'scheduling') THEN 'failed' ELSE ghl_social_status END,
                        ghl_delivery_updated_at = now(),
                        worker_id = NULL,
                        claimed_at = NULL
                  WHERE id = $1 AND worker_id = $2 AND status = 'completed'",
            )
            .bind(&rid)
            .bind(&worker_id)
            .bind(&message)
            .execute(&app.db)
            .await?;
            return Err(error);
        }
    }
    Ok(())
}

/// Runs one claimed render to a terminal status. Errors here are
/// logged by the caller; the render row itself is marked failed.
/// `worker_id` must be the id the render was claimed with: progress,
/// heartbeat, and terminal updates are all guarded by it so a render
/// reclaimed by another worker can never be clobbered.
pub async fn process_render(
    app: &AppState,
    render: &Render,
    worker_id: &str,
) -> anyhow::Result<()> {
    let rid = render.id.clone();
    let worker_id = worker_id.to_string();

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
    let crop_keyframes =
        parse_optional::<Vec<CropKeyframe>>(render.crop_keyframes_json.as_deref())?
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

    let ghl_requested = render.ghl_delivery_status != GHL_DELIVERY_NONE
        && (render.ghl_upload_media || render.ghl_social_account_ids_json.is_some());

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
        allow_unreliable_alignment: render.allow_unreliable_alignment,
        // ~480p decode + ultrafast encode — the settings loop's
        // look-check; OMR/alignment are identical to delivery.
        preview: render.preview.then_some((854, 480)),
        output_size,
        crop,
        crop_keyframes,
        falling_style: FallingStyle::parse(&render.falling_style).unwrap_or(FallingStyle::Classic),
        background: background_path,
        timeout_sec: render.timeout_sec.map(|seconds| seconds as f32),
        timeout_text: render.timeout_text.clone().unwrap_or_default(),
        timeout_text_scale: render.timeout_text_scale as f32,
        timeout_text_style: TimeoutTextStyle::parse(&render.timeout_text_style)
            .unwrap_or(TimeoutTextStyle::Bold),
        timeout_text_color: Color::from_hex(&render.timeout_text_color).unwrap_or(Color::WHITE),
        timeout_text_x: render.timeout_text_x as f32,
        timeout_text_y: render.timeout_text_y as f32,
        encoder_codec: match app.config.video_encoder.as_str() {
            "libx264" => Some("libx264".to_string()),
            "h264_nvenc" => Some("h264_nvenc".to_string()),
            _ => Some("auto".to_string()),
        },
        encoder_threads: app.config.encode_threads,
    };
    tracing::info!(
        render = %rid,
        encoder = ?job.encoder_codec,
        threads = ?job.encoder_threads,
        "running export job"
    );

    // Persist progress events and watch for cancels. Each tick also
    // heartbeats `claimed_at` (the job lease) and checks cancellation,
    // so a cancel lands during a long phase that emits no events and a
    // live job is never mistaken for a dead one. UnboundedSender::send
    // is sync, so the blocking run_job thread can emit from inside its
    // callback.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let cancel = CancelToken::default();
    let drainer = {
        let db = app.db.clone();
        let rid = rid.clone();
        let cancel = cancel.clone();
        let worker_id = worker_id.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // consume the immediate first tick
            loop {
                tokio::select! {
                    event = rx.recv() => {
                        let Some(payload) = event else { break };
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
                        let _ = sqlx::query(
                            "INSERT INTO render_events (render_id, payload) VALUES ($1, $2)",
                        )
                        .bind(&rid)
                        .bind(&payload)
                        .execute(&db)
                        .await;
                        let _ = sqlx::query(
                            "UPDATE renders SET progress_json = $2, updated_at = now() \
                             WHERE id = $1 AND worker_id = $3",
                        )
                        .bind(&rid)
                        .bind(&payload)
                        .bind(&worker_id)
                        .execute(&db)
                        .await;
                    }
                    _ = ticker.tick() => {
                        let heartbeat = sqlx::query_scalar::<_, String>(
                            "UPDATE renders SET claimed_at = now() \
                              WHERE id = $1 AND worker_id = $2 AND status = $3 \
                              RETURNING status",
                        )
                        .bind(&rid)
                        .bind(&worker_id)
                        .bind(STATUS_RUNNING)
                        .fetch_optional(&db)
                        .await;
                        if let Ok(None) = heartbeat {
                            // Not running under our claim anymore: either
                            // a cancel was requested, or the row was
                            // reclaimed/deleted/finalized elsewhere and
                            // this run must stop duplicating work.
                            match sqlx::query_scalar::<_, String>(
                                "SELECT status FROM renders WHERE id = $1",
                            )
                            .bind(&rid)
                            .fetch_optional(&db)
                            .await
                            {
                                Ok(Some(status)) if status == STATUS_CANCELLING => cancel.cancel(),
                                Ok(Some(status)) if status == STATUS_RUNNING => {}
                                Ok(_) => cancel.cancel(),
                                Err(_) => {}
                            }
                        }
                    }
                }
            }
        })
    };

    let sender = tx.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut on_progress = |event: Progress| {
            let _ = sender.send(serde_json::to_string(&event).unwrap_or_default());
        };
        run_job(&job, &cancel, &mut on_progress)
    })
    .await;

    match result {
        Ok(Ok(_stats)) => {
            let storage = app.storage.clone();
            let tmp = output_tmp.clone();
            let key = output_key.clone();
            tokio::task::spawn_blocking(move || storage.put_file(&tmp, &key))
                .await
                .map_err(|error| anyhow::anyhow!("store output task failed: {error}"))??;

            if ghl_requested {
                // Claim the delivery stages before touching GHL. The
                // update also fences against a render deleted/reclaimed
                // while the last frames were encoding.
                let owned = sqlx::query_scalar::<_, String>(
                    "UPDATE renders
                        SET ghl_delivery_status = 'pending',
                            ghl_media_status = CASE WHEN ghl_media_status = 'uploaded' THEN 'uploaded' WHEN ghl_upload_media THEN 'pending' ELSE 'none' END,
                            ghl_social_status = CASE WHEN ghl_social_status = 'scheduled' THEN 'scheduled' WHEN ghl_social_account_ids_json IS NOT NULL THEN 'pending' ELSE 'none' END,
                            ghl_media_file_id = CASE WHEN ghl_media_status = 'uploaded' THEN ghl_media_file_id ELSE NULL END,
                            ghl_media_url = CASE WHEN ghl_media_status = 'uploaded' THEN ghl_media_url ELSE NULL END,
                            ghl_media_error = NULL,
                            ghl_social_post_id = CASE WHEN ghl_social_status = 'scheduled' THEN ghl_social_post_id ELSE NULL END,
                            ghl_social_error = NULL,
                            ghl_delivery_error = NULL,
                            ghl_delivery_updated_at = now()
                      WHERE id = $1 AND worker_id = $2 AND status = $3
                      RETURNING id",
                )
                .bind(&rid)
                .bind(&worker_id)
                .bind(STATUS_RUNNING)
                .fetch_optional(&app.db)
                .await?;
                if owned.is_some() {
                    let project_name: Option<String> = sqlx::query_scalar(
                        "SELECT name FROM projects WHERE id = $1 AND tenant_id = $2",
                    )
                    .bind(&render.project_id)
                    .bind(&render.tenant_id)
                    .fetch_optional(&app.db)
                    .await?;
                    let media_path = app.storage.read_path(&output_key).ok();
                    // Keep `tx` alive until delivery completes so the
                    // drainer keeps heartbeating the render lease and
                    // forwards delivery progress after export events.
                    if let Err(error) = ghl::deliver_render_to_ghl(
                        app,
                        render,
                        &worker_id,
                        media_path.as_deref(),
                        project_name.as_deref().unwrap_or("Scoreline"),
                        Some(&tx),
                    )
                    .await
                    {
                        tracing::error!(render = %rid, "GHL delivery task failed: {error:#}");
                        let message = format!("GoHighLevel delivery failed unexpectedly: {error}");
                        let _ = sqlx::query(
                            "UPDATE renders
                                SET ghl_delivery_status = 'failed',
                                    ghl_delivery_error = COALESCE(ghl_delivery_error, $3),
                                    ghl_media_status = CASE WHEN ghl_media_status IN ('pending', 'uploading') THEN 'failed' ELSE ghl_media_status END,
                                    ghl_social_status = CASE WHEN ghl_social_status IN ('pending', 'scheduling') THEN 'failed' ELSE ghl_social_status END,
                                    ghl_delivery_updated_at = now()
                              WHERE id = $1 AND worker_id = $2",
                        )
                        .bind(&rid)
                        .bind(&worker_id)
                        .bind(&message)
                        .execute(&app.db)
                        .await;
                    }
                }
            }

            drop(tx);
            drainer.await.ok();
            let stored = sqlx::query(
                "UPDATE renders SET status = 'completed', result_key = $2, error = NULL, \
                 updated_at = now() WHERE id = $1 AND worker_id = $3",
            )
            .bind(&rid)
            .bind(&output_key)
            .bind(&worker_id)
            .execute(&app.db)
            .await?;
            if stored.rows_affected() == 0 {
                // The render (or its project) was deleted while the last
                // frames encoded; don't leave an unreferenced output blob.
                let storage = app.storage.clone();
                let key = output_key.clone();
                let _ = tokio::task::spawn_blocking(move || storage.delete(&key)).await;
            }
        }
        Ok(Err(ExportError::Cancelled)) => {
            drop(tx);
            drainer.await.ok();
            let _ = tokio::fs::remove_file(&output_tmp).await;
            sqlx::query(
                "UPDATE renders SET status = 'cancelled', updated_at = now() \
                 WHERE id = $1 AND worker_id = $2",
            )
            .bind(&rid)
            .bind(&worker_id)
            .execute(&app.db)
            .await?;
        }
        Ok(Err(error)) => {
            drop(tx);
            drainer.await.ok();
            let _ = tokio::fs::remove_file(&output_tmp).await;
            sqlx::query(
                "UPDATE renders SET status = 'failed', error = $2, updated_at = now() \
                 WHERE id = $1 AND worker_id = $3",
            )
            .bind(&rid)
            .bind(error.to_string())
            .bind(&worker_id)
            .execute(&app.db)
            .await?;
        }
        Err(error) => {
            // Panicked or aborted inside the blocking thread.
            drop(tx);
            drainer.await.ok();
            let _ = tokio::fs::remove_file(&output_tmp).await;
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
