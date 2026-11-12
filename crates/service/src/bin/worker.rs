//! The render worker binary. Claims one queued render at a time and
//! runs the full pipeline in-process. A single worker (or two) on one
//! VPS; Postgres `SKIP LOCKED` arbitrates between them.

use std::time::Duration;

use scoreline_service::config::Config;
use scoreline_service::db;
use scoreline_service::storage::LocalStorage;
use scoreline_service::{AppState, worker};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env();
    let db = db::connect(&config.database_url).await?;
    let storage = std::sync::Arc::new(LocalStorage::new(config.data_dir.clone()));
    let app = AppState {
        db: db.clone(),
        storage,
        http: reqwest::Client::new(),
        config: std::sync::Arc::new(config),
    };

    // A crash mid-job leaves `running` renders orphaned; this worker
    // re-queues them on startup. With a single worker that's the whole
    // story; a multi-worker deployment gets lease heartbeats instead.
    let requeued = sqlx::query(
        "UPDATE renders SET status = 'queued', claimed_at = NULL, worker_id = NULL \
         WHERE status IN ('running', 'cancelling')",
    )
    .execute(&db)
    .await?;
    tracing::info!(requeued = requeued.rows_affected(), "scoreline worker up");

    let worker_id = format!("worker-{}", std::process::id());
    loop {
        match worker::claim_next(&db, &worker_id).await {
            Ok(Some(render)) => {
                tracing::info!(render = %render.id, "claimed render");
                if let Err(error) = worker::process_render(&app, &render).await {
                    tracing::error!(render = %render.id, "render process failed: {error}");
                    let _ = sqlx::query(
                        "UPDATE renders SET status = 'failed', error = $2, updated_at = now() \
                         WHERE id = $1 AND NOT status = 'completed'",
                    )
                    .bind(&render.id)
                    .bind(error.to_string())
                    .execute(&db)
                    .await;
                } else {
                    tracing::info!(render = %render.id, "render finished");
                }
            }
            Ok(None) => tokio::time::sleep(Duration::from_secs(1)).await,
            Err(error) => {
                tracing::error!("claim failed: {error}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}