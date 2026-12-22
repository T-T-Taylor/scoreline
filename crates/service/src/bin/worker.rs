//! The render worker binary. Runs up to `SCORELINE_WORKER_CONCURRENCY`
//! queued renders in parallel (default 1; Postgres `SKIP LOCKED`
//! arbitrates across processes too) and runs the full pipeline
//! in-process. Each running job heartbeats its lease, so several
//! workers can share one queue safely and a crashed worker's job is
//! re-queued after the lease expires.

use std::time::Duration;

use scoreline_service::config::Config;
use scoreline_service::db;
use scoreline_service::storage::LocalStorage;
use scoreline_service::{worker, AppState};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env();
    let db = db::connect(&config.database_url, config.db_max_connections).await?;
    let storage = std::sync::Arc::new(LocalStorage::new(config.data_dir.clone()));
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()?;
    let worker_concurrency = config.worker_concurrency;
    let lease_secs = config.render_lease_secs;
    let preview_jobs = std::sync::Arc::new(scoreline_service::preview::PreviewCoordinator::new(
        config.preview_concurrency,
    ));
    let app = AppState {
        db: db.clone(),
        storage,
        http,
        config: std::sync::Arc::new(config),
        preview_jobs,
        render_updates: scoreline_service::notifications::channel(),
        rate_limiter: std::sync::Arc::new(scoreline_service::rate_limit::RateLimiter::new(0)),
    };

    // Crash recovery: re-queue renders whose worker stopped
    // heartbeating. Only claims older than the lease are taken, so
    // starting an additional worker never steals a live peer's job.
    match worker::requeue_stale(&db, lease_secs).await {
        Ok(0) => {}
        Ok(requeued) => tracing::warn!(requeued, "re-queued stale renders on startup"),
        Err(error) => tracing::warn!("stale render sweep on startup failed: {error}"),
    }
    match worker::requeue_stale_ghl_deliveries(&db, lease_secs).await {
        Ok(0) => {}
        Ok(requeued) => tracing::warn!(requeued, "re-queued stale GHL deliveries on startup"),
        Err(error) => tracing::warn!("stale GHL delivery sweep on startup failed: {error}"),
    }
    tracing::info!(
        concurrency = worker_concurrency,
        lease_secs,
        "scoreline worker up"
    );

    // Periodic sweep: a crashed peer's job recovers without waiting
    // for another worker process to start.
    let reaper_db = db.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await; // skip the immediate tick
        loop {
            interval.tick().await;
            match worker::requeue_stale(&reaper_db, lease_secs).await {
                Ok(0) => {}
                Ok(requeued) => tracing::warn!(requeued, "re-queued stale renders"),
                Err(error) => tracing::warn!("stale render sweep failed: {error}"),
            }
            match worker::requeue_stale_ghl_deliveries(&reaper_db, lease_secs).await {
                Ok(0) => {}
                Ok(requeued) => tracing::warn!(requeued, "re-queued stale GHL deliveries"),
                Err(error) => tracing::warn!("stale GHL delivery sweep failed: {error}"),
            }
        }
    });

    let worker_id = format!("worker-{}", std::process::id());
    let mut running = tokio::task::JoinSet::new();
    loop {
        while let Some(joined) = running.try_join_next() {
            if let Err(error) = joined {
                tracing::error!("render task panicked: {error}");
            }
        }
        if running.len() < worker_concurrency {
            match worker::claim_next(&db, &worker_id).await {
                Ok(Some(render)) => {
                    tracing::info!(render = %render.id, worker = %worker_id, "claimed render");
                    let app = app.clone();
                    let db = db.clone();
                    let worker_id = worker_id.clone();
                    running.spawn(async move {
                        if let Err(error) =
                            worker::process_render(&app, &render, &worker_id).await
                        {
                            tracing::error!(render = %render.id, "render process failed: {error}");
                            let _ = sqlx::query(
                                "UPDATE renders SET status = 'failed', error = $2, updated_at = now() \
                                 WHERE id = $1 AND worker_id = $3 AND status IN ('running', 'cancelling')",
                            )
                            .bind(&render.id)
                            .bind(error.to_string())
                            .bind(&worker_id)
                            .execute(&db)
                            .await;
                        } else {
                            tracing::info!(render = %render.id, "render finished");
                        }
                    });
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::error!("claim failed: {error}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            }
            match worker::claim_next_ghl_delivery(&db, &worker_id).await {
                Ok(Some(render)) => {
                    tracing::info!(render = %render.id, worker = %worker_id, "claimed GHL delivery retry");
                    let app = app.clone();
                    let db = db.clone();
                    let worker_id = worker_id.clone();
                    running.spawn(async move {
                        if let Err(error) =
                            worker::process_ghl_delivery(&app, &render, &worker_id).await
                        {
                            tracing::error!(render = %render.id, "GHL delivery retry failed: {error}");
                            let _ = sqlx::query(
                                "UPDATE renders SET ghl_delivery_status = 'failed', \
                                 ghl_delivery_error = COALESCE(ghl_delivery_error, $2), \
                                 ghl_delivery_updated_at = now(), worker_id = NULL, claimed_at = NULL \
                                 WHERE id = $1 AND worker_id = $3 AND status = 'completed'",
                            )
                            .bind(&render.id)
                            .bind(error.to_string())
                            .bind(&worker_id)
                            .execute(&db)
                            .await;
                        } else {
                            tracing::info!(render = %render.id, "GHL delivery retry finished");
                        }
                    });
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::error!("GHL delivery claim failed: {error}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            }
        }
        // Queue empty or at capacity: wake on a job finishing or poll
        // again shortly.
        tokio::select! {
            joined = running.join_next(), if !running.is_empty() => {
                if let Some(Err(error)) = joined {
                    tracing::error!("render task panicked: {error}");
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}
