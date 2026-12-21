//! Cross-process render change notifications.
//!
//! Postgres triggers on `renders` and `render_events` publish
//! `pg_notify('scoreline_renders', render_id)`. The API runs one
//! `PgListener` connection and fans notifications out through a
//! `broadcast` channel; each SSE watcher waits for its own render id (or a
//! periodic fallback tick) instead of polling the database several times a
//! second. Notifications are only hints: watchers still query the tables
//! to read events and status, so a missed notification costs latency
//! (bounded by the fallback poll), never correctness.

use std::time::Duration;

use sqlx::postgres::PgListener;
use tokio::sync::broadcast;

/// Postgres NOTIFY channel used by the render triggers.
pub const RENDER_CHANNEL: &str = "scoreline_renders";

/// Creates the broadcast channel stored in [`crate::AppState`].
pub fn channel() -> broadcast::Sender<String> {
    broadcast::channel(1024).0
}

/// Spawns the reconnecting LISTEN task for `database_url`.
pub fn spawn_listener(database_url: String, updates: broadcast::Sender<String>) {
    tokio::spawn(async move {
        loop {
            match PgListener::connect(&database_url).await {
                Ok(mut listener) => match listener.listen(RENDER_CHANNEL).await {
                    Ok(()) => {
                        tracing::info!("listening for render notifications");
                        loop {
                            match listener.recv().await {
                                Ok(notification) => {
                                    let id = notification.payload().to_string();
                                    if !id.is_empty() {
                                        // No receivers is fine (no open SSE streams).
                                        let _ = updates.send(id);
                                    }
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        "render notification listener disconnected: {error}"
                                    );
                                    break;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!("render notification LISTEN failed: {error}");
                    }
                },
                Err(error) => {
                    tracing::warn!("render notification listener connect failed: {error}");
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}
