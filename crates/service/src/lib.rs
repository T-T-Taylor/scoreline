//! Scoreline's web backend: an axum HTTP API plus a render worker,
//! sharing one data model in Postgres.
//!
//! The two binaries are `api` (the HTTP service) and `worker` (the job
//! runner). Both are thin over `scoreline-export`'s `run_job` — the
//! same transcribe → extract → align → compose chain the desktop CLI
//! drives — with every row keyed by tenant so the GoHighLevel OAuth
//! layer (Phase 2) hangs off the same schema.

pub mod auth;
pub mod config;
pub mod db;
pub mod error;
pub mod ghl;
pub mod housekeeping;
pub mod mcp;
pub mod models;
pub mod notifications;
pub mod ops;
pub mod preview;
pub mod rate_limit;
pub mod storage;
pub mod worker;

use std::sync::Arc;

use sqlx::PgPool;

use crate::config::Config;
use crate::storage::Storage;

/// Everything a handler or the worker needs: the database, object
/// storage, the shared HTTP client (GHL OAuth calls), and process
/// configuration. Cloned cheaply per request.
#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub storage: Arc<dyn Storage>,
    pub http: reqwest::Client,
    pub config: Arc<Config>,
    /// Single-flight + bounded-concurrency gate for live-preview bundle
    /// builds (API process; unused by the worker).
    pub preview_jobs: Arc<preview::PreviewCoordinator>,
    /// Cross-process fan-out of `scoreline_renders` NOTIFY payloads (API
    /// process; the worker gets an unused channel).
    pub render_updates: tokio::sync::broadcast::Sender<String>,
    /// Per-tenant mutation rate limiter (API process).
    pub rate_limiter: Arc<rate_limit::RateLimiter>,
}
