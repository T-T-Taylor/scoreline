//! The Scoreline web API (axum). Surface:
//!
//! - `/health` — liveness for compose, plus the served web build's
//!   fingerprint so open tabs can notice a deploy and prompt to refresh
//! - `/api/auth/{login,callback/scoreline,dev,logout,me}` — sessions:
//!   GHL Marketplace OAuth (dormant until `GHL_CLIENT_ID` exists) plus
//!   the env-gated dev login; session is an httpOnly JWT cookie.
//! - projects (create/list/delete) and assets (multipart upload, metadata)
//! - renders (submit configured export jobs, list, status, cancel)
//! - `GET .../events` SSE stream of a render's typed `Progress` events
//! - `GET .../output` and `GET /api/assets/{id}/file` downloads
//! - when `SCORELINE_STATIC_DIR` is set: serves the built Svelte app
//!   with SPA fallback (everything else is API).
//!
//! Every request except `/health` and `/api/auth/*` is authenticated by
//! either a session cookie (production) or the shared `X-Api-Key`
//! (dev/tooling; maps to the `local` tenant). Handlers scope every row
//! to the authenticated tenant — GHL `location_id` in production.

use std::convert::Infallible;

use axum::extract::multipart::Multipart;
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, BufWriter};
use tokio_util::io::ReaderStream;

use scoreline_core::{
    Color, CropKeyframe, FallingStyle, Theme, TimeoutTextStyle, DEFAULT_TIMEOUT_TEXT_SCALE,
    DEFAULT_TIMEOUT_TEXT_X, DEFAULT_TIMEOUT_TEXT_Y, TIMEOUT_TEXT_SCALE_MAX, TIMEOUT_TEXT_SCALE_MIN,
};
use scoreline_feedback::{FeedbackReport, SCHEMA_VERSION};

use scoreline_service::auth::{self, AuthContext};
use scoreline_service::error::ApiError;
use scoreline_service::ghl;
use scoreline_service::housekeeping::upload_temp_path;
use scoreline_service::models::{
    default_ghl_post_type, infer_kind, is_image_extension, is_video_extension, Asset, FeedbackRow,
    Project, Render, RenderInput, GHL_DELIVERY_COMPLETED, GHL_DELIVERY_NONE, GHL_DELIVERY_PENDING,
    KIND_BACKGROUND, KIND_RECORDING, KIND_SCORE,
};
use scoreline_service::preview::{self, PreviewBundle};
use scoreline_service::AppState;

/// Generous cap for one uploaded file (recording videos are large).
const MAX_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
/// Chunk size advertised to clients for resumable uploads. 4 MiB keeps
/// every request well under Cloudflare's 100 MB body cap (and its 100 s
/// proxy timeout even on a slow link), while a 180 MB recording is only
/// ~45 chunks.
const UPLOAD_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
/// Server-side ceiling for a single chunk PUT. Larger bodies are rejected
/// while streaming and never buffered in memory; clients should follow
/// `chunk_size` from the upload session.
const MAX_UPLOAD_CHUNK_BYTES: u64 = 32 * 1024 * 1024;
/// Upper bound on moving crop-frame keyframes in one render request.
const MAX_CROP_KEYFRAMES: usize = 500;

/// Builds the API router. Accepts session cookies or `X-Api-Key`;
/// optionally serves the built frontend from `SCORELINE_STATIC_DIR`.
pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/api/auth/login", get(auth::login))
        .route("/api/auth/callback/scoreline", get(auth::callback))
        .route("/api/auth/dev", post(auth::dev_login))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/me", get(auth::me))
        .route("/api/projects", post(create_project).get(list_projects))
        .route("/api/projects/{project_id}", delete(delete_project))
        .route(
            "/api/projects/{project_id}/assets",
            // Uploads stream to disk with their own 4 GiB cap; JSON
            // endpoints keep axum's default 2 MB body limit.
            post(upload_asset)
                .layer(axum::extract::DefaultBodyLimit::disable())
                .get(list_assets),
        )
        .route("/api/projects/{project_id}/uploads", post(create_upload))
        .route(
            "/api/projects/{project_id}/uploads/{upload_id}",
            get(get_upload).delete(delete_upload),
        )
        .route(
            "/api/projects/{project_id}/uploads/{upload_id}/chunk",
            // Chunk bodies are capped by the handler while streaming;
            // never buffer a chunk in memory or apply the 2 MB JSON cap.
            put(upload_chunk).layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route(
            "/api/projects/{project_id}/uploads/{upload_id}/complete",
            post(complete_upload),
        )
        .route(
            "/api/projects/{project_id}/renders",
            post(create_render).get(list_renders),
        )
        .route(
            "/api/projects/{project_id}/renders/{render_id}",
            get(get_render),
        )
        .route(
            "/api/projects/{project_id}/renders/{render_id}/cancel",
            post(cancel_render),
        )
        .route(
            "/api/projects/{project_id}/renders/{render_id}/events",
            get(render_events),
        )
        .route(
            "/api/projects/{project_id}/renders/{render_id}/output",
            get(download_output),
        )
        .route(
            "/api/projects/{project_id}/renders/{render_id}/ghl-delivery/retry",
            post(retry_ghl_delivery),
        )
        .route("/api/ghl/social-accounts", get(ghl_social_accounts))
        .route(
            "/api/projects/{project_id}/preview-bundle",
            get(get_preview_bundle).post(create_preview_bundle),
        )
        .route(
            "/api/projects/{project_id}/preview-bundle/masks/{mask}",
            get(preview_mask),
        )
        .route(
            "/api/projects/{project_id}/preview-progress",
            get(preview_progress),
        )
        .route(
            "/api/projects/{project_id}/preview-version",
            get(preview_version),
        )
        .route("/api/assets/{asset_id}/file", get(download_asset))
        .route(
            "/api/feedback",
            // Feedback JSON may embed a base64 PNG screenshot (capped at
            // 32 MB encoded), so it gets a larger body limit than the
            // default JSON routes.
            post(create_feedback)
                .layer(axum::extract::DefaultBodyLimit::max(
                    MAX_FEEDBACK_BODY_BYTES,
                ))
                .get(list_feedback),
        )
        .route(
            "/api/feedback/{feedback_id}",
            get(get_feedback).patch(update_feedback_status),
        )
        .route(
            "/api/feedback/{feedback_id}/status",
            post(update_feedback_status),
        )
        .route(
            "/api/feedback/{feedback_id}/report",
            get(download_feedback_report),
        )
        .route(
            "/api/feedback/{feedback_id}/markdown",
            get(download_feedback_markdown),
        )
        .route(
            "/api/feedback/{feedback_id}/screenshot",
            get(download_feedback_screenshot),
        )
        .layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let app = if state.config.static_dir.is_some() {
        api.fallback(spa_fallback)
    } else {
        api
    };
    app.with_state(state)
}

/// The listener loop. Separate from [`router`] so tests can dispatch
/// directly against the router.
pub async fn serve(state: AppState, addr: &str) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("scoreline api listening on http://{addr}");
    axum::serve(listener, router(state)).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = scoreline_service::config::Config::from_env();
    if config.ghl_client_id.is_some() {
        let missing = scoreline_service::ghl::missing_export_scopes(&config.ghl_scope);
        if !missing.is_empty() {
            tracing::warn!(
                ?missing,
                "GHL_SCOPE omits GoHighLevel export scopes; normal sign-in will not request them (the Export panel reconnect flow requests them on demand), so enable medias.write / socialplanner/account.readonly / socialplanner/post.write on the marketplace app and reconnect users"
            );
        }
    }
    let http_addr = config.http_addr.clone();
    let database_url = config.database_url.clone();
    let db =
        scoreline_service::db::connect(&config.database_url, config.db_max_connections).await?;
    let storage = scoreline_service::storage::LocalStorage::new(config.data_dir.clone());
    // Outbound calls (GHL token exchange / profile lookups) must never
    // pin a request task indefinitely on a stalled peer.
    let http = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let preview_jobs = std::sync::Arc::new(scoreline_service::preview::PreviewCoordinator::new(
        config.preview_concurrency,
    ));
    let render_updates = scoreline_service::notifications::channel();
    scoreline_service::notifications::spawn_listener(database_url, render_updates.clone());
    let rate_limiter = std::sync::Arc::new(scoreline_service::rate_limit::RateLimiter::new(
        config.mutation_rate_per_minute,
    ));
    let state = AppState {
        db,
        storage: std::sync::Arc::new(storage),
        http,
        config: std::sync::Arc::new(config),
        preview_jobs,
        render_updates,
        rate_limiter,
    };
    scoreline_service::housekeeping::spawn(state.clone());
    serve(state, &http_addr).await
}

// ---------------------------------------------------------------------------
// Auth guard
// ---------------------------------------------------------------------------

/// Authenticates every request except `/health` and `/api/auth/*`:
/// a valid session cookie first, then the Phase-1 API key fallback
/// (`X-Api-Key`, mapping to the `local` tenant). The resulting
/// [`AuthContext`] rides along as a request extension that handlers
/// read via `Extension<AuthContext>`.
async fn require_auth(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if path == "/health" || path.starts_with("/api/auth/") {
        return next.run(request).await;
    }

    if let Some(claims) = auth::read_session(&state.config.session_secret, request.headers()) {
        request.extensions_mut().insert(AuthContext::Session {
            user_id: claims.sub,
            tenant_id: claims.tenant,
            name: claims.name,
            email: claims.email,
        });
        return next.run(request).await;
    }

    // Tooling and the native preview send the shared API key either as
    // `X-Api-Key` or as a bearer token (the preview's upload path).
    let api_key = request
        .headers()
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            request
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
        });
    let key_matches = api_key.is_some_and(|key| key == state.config.api_key);
    if key_matches {
        request.extensions_mut().insert(AuthContext::ApiKey);
        return next.run(request).await;
    }

    StatusCode::UNAUTHORIZED.into_response()
}

// ---------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------

async fn health(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    let config = &state.config;
    let dev_login = config.auth_dev && auth::is_loopback_request(&headers, &uri);
    let web = web_version(config).await;
    let body = Json(serde_json::json!({
        "ok": true,
        "service": "scoreline",
        "phase": 2,
        "auth": {
            "dev": dev_login,
            "ghl": config.ghl_client_id.is_some() && config.ghl_client_secret.is_some(),
        },
        "web": { "version": web },
    }));
    let mut response = body.into_response();
    // Polled by open tabs to detect new deploys; never cache it.
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

/// Fingerprint of the built web app currently served from
/// `SCORELINE_STATIC_DIR`. Hashes `index.html` (which names Vite's
/// fingerprinted JS/CSS bundles), so any frontend deploy changes it.
/// Re-read on every call so a deploy is visible immediately; `None`
/// when no build is present (or between the old and new `dist/`).
async fn web_version(config: &scoreline_service::config::Config) -> Option<String> {
    let dir = config.static_dir.as_ref()?;
    let bytes = tokio::fs::read(dir.join("index.html")).await.ok()?;
    Some(web_fingerprint(&bytes))
}

/// Stable 64-bit FNV-1a fingerprint as 16 lowercase hex digits. This is
/// a change detector, not a security primitive.
fn web_fingerprint(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------
// Compound static/file fallback
// ---------------------------------------------------------------------------

/// Serves the built frontend from `SCORELINE_STATIC_DIR` with an SPA
/// fallback to `index.html`, keeping unknown `/api/*` paths at 404 so a
/// bad route never masquerades as the app shell.
async fn spa_fallback(State(state): State<AppState>, request: Request) -> Response {
    let Some(dir) = &state.config.static_dir else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let path = request
        .uri()
        .path()
        .trim_start_matches('/')
        .trim_end_matches('/');
    if path.starts_with("api/") || path == "health" || path.contains("..") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let relative = if path.is_empty() { "index.html" } else { path };
    let file = dir.join(relative);
    let target = if file.is_file() {
        file
    } else {
        dir.join("index.html")
    };
    match tokio::fs::read(&target).await {
        Ok(bytes) => {
            let mut response = Response::new(axum::body::Body::from(bytes));
            let content_type = content_type_for(&target);
            if let Ok(value) = header::HeaderValue::from_str(content_type) {
                response.headers_mut().insert(header::CONTENT_TYPE, value);
            }
            // Vite fingerprints everything under assets/, so those files
            // are safe to cache forever; index.html must always revalidate
            // so a deploy is picked up on the next load.
            let cache = if relative.starts_with("assets/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static(cache),
            );
            response
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

fn content_type_for(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("ico") => "image/x-icon",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ProjectId {
    project_id: String,
}

#[derive(Deserialize)]
struct CreateProject {
    name: String,
}

async fn create_project(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(body): Json<CreateProject>,
) -> Result<(StatusCode, Json<Project>), ApiError> {
    check_rate(&state, ctx.tenant_id(), "projects")?;
    let name = body.name.trim();
    if name.is_empty() {
        return Err(ApiError::BadRequest("project name is required".into()));
    }
    if name.chars().count() > 200 {
        return Err(ApiError::BadRequest("project name is too long".into()));
    }
    let row = sqlx::query_as::<_, Project>(
        "INSERT INTO projects (id, tenant_id, name) VALUES ($1, $2, $3) RETURNING *",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(ctx.tenant_id())
    .bind(name)
    .fetch_one(&state.db)
    .await?;
    Ok((StatusCode::CREATED, Json(row)))
}

async fn list_projects(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Result<Json<Vec<Project>>, ApiError> {
    let rows = sqlx::query_as::<_, Project>(
        "SELECT * FROM projects WHERE tenant_id = $1 ORDER BY created_at DESC",
    )
    .bind(ctx.tenant_id())
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

/// Deletes a project and everything under it: assets, renders and their
/// events/results, upload sessions, and preview cache entries. The DB
/// cascade runs in one transaction; stored blobs and scratch files are
/// swept afterwards (best effort — a failed unlink never resurrects the
/// rows). Feedback rows are kept: they are a review log, not project
/// content, and have no cascading FK.
///
/// Any queued/running render rows vanish with the cascade; the worker's
/// lease heartbeat sees the missing row within a second and cancels its
/// job, and a job that somehow finishes after deletion removes its
/// output blob instead of leaving an orphan.
async fn delete_project(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
) -> Result<StatusCode, ApiError> {
    check_rate(&state, ctx.tenant_id(), "projects")?;
    let tenant_id = ctx.tenant_id();
    let mut tx = state.db.begin().await?;

    // Lock the project row so concurrent deletes/renders/uploads see a
    // consistent state; foreign or unknown ids read as not found.
    let locked: Option<String> =
        sqlx::query_scalar("SELECT id FROM projects WHERE id = $1 AND tenant_id = $2 FOR UPDATE")
            .bind(&project.project_id)
            .bind(tenant_id)
            .fetch_optional(&mut *tx)
            .await?;
    if locked.is_none() {
        return Err(ApiError::NotFound);
    }

    // Collect blob keys before the cascade removes their rows.
    let assets: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT id, kind, storage_key, size_bytes
           FROM assets WHERE project_id = $1 AND tenant_id = $2",
    )
    .bind(&project.project_id)
    .bind(tenant_id)
    .fetch_all(&mut *tx)
    .await?;
    let upload_ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM uploads WHERE project_id = $1 AND tenant_id = $2")
            .bind(&project.project_id)
            .bind(tenant_id)
            .fetch_all(&mut *tx)
            .await?;
    let output_keys: Vec<String> = sqlx::query_scalar(
        "SELECT result_key FROM renders
          WHERE project_id = $1 AND tenant_id = $2 AND result_key IS NOT NULL",
    )
    .bind(&project.project_id)
    .bind(tenant_id)
    .fetch_all(&mut *tx)
    .await?;

    // Preview cache entries are keyed per (score, recording) asset pair;
    // each pair in this project gets its own directory, so none are
    // shared with other projects.
    let mut preview_keys = Vec::new();
    for (score_id, kind, score_key, score_size) in &assets {
        if kind != KIND_SCORE {
            continue;
        }
        for (recording_id, recording_kind, recording_key, recording_size) in &assets {
            if recording_kind != KIND_RECORDING {
                continue;
            }
            preview_keys.push(preview::preview_cache_key(
                score_id,
                score_key,
                *score_size,
                recording_id,
                recording_key,
                *recording_size,
            ));
        }
    }
    for key in &preview_keys {
        sqlx::query("DELETE FROM preview_leases WHERE cache_key = $1")
            .bind(key)
            .execute(&mut *tx)
            .await?;
    }

    sqlx::query("DELETE FROM projects WHERE id = $1 AND tenant_id = $2")
        .bind(&project.project_id)
        .bind(tenant_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    // Rows are gone; now sweep the files they pointed at. Deletions are
    // idempotent, so a partial failure here only leaves an unreferenced
    // blob (housekeeping/retention catches up), never a broken row.
    let storage = state.storage.clone();
    let data_dir = state.config.data_dir.clone();
    let preview_root = data_dir.join("previews");
    let asset_keys: Vec<String> = assets.into_iter().map(|(_, _, key, _)| key).collect();
    let sweep = tokio::task::spawn_blocking(move || {
        for key in asset_keys.iter().chain(output_keys.iter()) {
            if let Err(error) = storage.delete(key) {
                tracing::warn!(%key, "could not delete project blob: {error}");
            }
        }
        for id in &upload_ids {
            let _ = std::fs::remove_file(upload_temp_path(&data_dir, id));
        }
        for key in &preview_keys {
            if let Err(error) = std::fs::remove_dir_all(preview_root.join(key)) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(cache_key = %key, "could not delete preview cache: {error}");
                }
            }
        }
    })
    .await;
    if let Err(error) = sweep {
        tracing::warn!("project file cleanup task failed: {error}");
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Assets
// ---------------------------------------------------------------------------

/// Removes a scratch upload on error, or if the request is dropped
/// mid-upload (client disconnect), so `tmp/uploads` never accumulates
/// partial recordings.
struct TempFileGuard(std::path::PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn upload_asset(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<Asset>), ApiError> {
    ensure_project(&state, ctx.tenant_id(), &project.project_id).await?;

    let id = uuid::Uuid::new_v4().to_string();
    // Stream to a temp file under the shared volume instead of buffering
    // the whole upload in memory: recordings are routinely hundreds of MB
    // and the cap is 4 GiB.
    let temp_path = state
        .config
        .data_dir
        .join("tmp")
        .join("uploads")
        .join(format!("{id}.upload"));
    let _cleanup = TempFileGuard(temp_path.clone());

    let result: Result<(StatusCode, Json<Asset>), ApiError> = async {
        let mut file_size: Option<u64> = None;
        let mut file_name: Option<String> = None;
        let mut kind: Option<String> = None;
        let mut written = 0_u64;

        while let Some(mut field) = multipart
            .next_field()
            .await
            .map_err(|error| ApiError::BadRequest(format!("multipart error: {error}")))?
        {
            match field.name() {
                Some("file") => {
                    file_name = field.file_name().map(str::to_owned);
                    if let Some(parent) = temp_path.parent() {
                        tokio::fs::create_dir_all(parent).await.map_err(internal)?;
                    }
                    let file = tokio::fs::File::create(&temp_path).await.map_err(internal)?;
                    // Buffer writes so the multipart chunks don't turn
                    // into one blocking-pool dispatch per small write.
                    let mut file = BufWriter::with_capacity(256 * 1024, file);
                    while let Some(chunk) = field
                        .chunk()
                        .await
                        .map_err(|error| ApiError::BadRequest(format!("upload error: {error}")))?
                    {
                        written += chunk.len() as u64;
                        if written > MAX_UPLOAD_BYTES {
                            return Err(ApiError::BadRequest("file too large".into()));
                        }
                        file.write_all(&chunk).await.map_err(internal)?;
                    }
                    file.flush().await.map_err(internal)?;
                    file_size = Some(written);
                }
                Some("kind") => {
                    kind = Some(
                        field
                            .text()
                            .await
                            .map_err(|error| ApiError::BadRequest(format!("kind field: {error}")))?,
                    );
                }
                _ => {}
            }
        }

        let size = file_size.ok_or_else(|| ApiError::BadRequest("missing file field".into()))?;
        let file_name = file_name
            .filter(|name| !name.is_empty())
            .ok_or_else(|| ApiError::BadRequest("missing file name".into()))?;
        let (extension, kind) = validate_upload_fields(&file_name, kind)?;

        let storage_key = asset_storage_key(&id, &extension);
        let storage = state.storage.clone();
        let tmp = temp_path.clone();
        let key = storage_key.clone();
        tokio::task::spawn_blocking(move || storage.put_file(&tmp, &key))
            .await
            .map_err(|error| ApiError::Internal(format!("upload store task: {error}")))?
            .map_err(internal)?;

        let row = sqlx::query_as::<_, Asset>(
            "INSERT INTO assets (id, tenant_id, project_id, kind, storage_key, original_name, size_bytes)
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
        )
        .bind(&id)
        .bind(ctx.tenant_id())
        .bind(&project.project_id)
        .bind(&kind)
        .bind(&storage_key)
        .bind(&file_name)
        .bind(size as i64)
        .fetch_one(&state.db)
        .await?;
        Ok((StatusCode::CREATED, Json(row)))
    }
    .await;
    result
}

/// Validates a file name/kind pair the same way for multipart and
/// chunked uploads, returning `(extension, kind)`.
fn validate_upload_fields(
    file_name: &str,
    kind: Option<String>,
) -> Result<(String, String), ApiError> {
    let extension = std::path::Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty() && ext.chars().all(|ch| ch.is_ascii_alphanumeric()))
        .unwrap_or("")
        .to_string();
    let kind = kind.unwrap_or_else(|| infer_kind(&extension).to_string());
    if kind != KIND_SCORE && kind != KIND_RECORDING && kind != KIND_BACKGROUND {
        return Err(ApiError::BadRequest(format!("unknown asset kind: {kind}")));
    }
    if kind == KIND_BACKGROUND
        && !is_image_extension(&extension)
        && !is_video_extension(&extension)
    {
        return Err(ApiError::BadRequest(
            "background must be an image (png, jpg, webp, gif, bmp) or video (mp4, mov, mkv, webm)"
                .into(),
        ));
    }
    Ok((extension, kind))
}

fn asset_storage_key(asset_id: &str, extension: &str) -> String {
    if extension.is_empty() {
        format!("assets/{asset_id}")
    } else {
        format!("assets/{asset_id}.{extension}")
    }
}

// ---------------------------------------------------------------------------
// Chunked / resumable uploads
//
// Cloudflare's proxy rejects request bodies over 100 MB, but real
// recording videos run 130–180 MB. The browser creates an upload
// session, appends sequential ~4 MiB chunks to a scratch file (each PUT
// is far below the proxy cap and can be retried independently), then
// finalizes the session into an asset. Sessions are resumable: `GET`
// reports how many bytes the server has, and a mismatched offset
// answers 409 so the client can resync and continue instead of
// restarting from zero. The legacy multipart endpoint stays available
// for small files and tooling.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CreateUpload {
    file_name: String,
    kind: Option<String>,
    size: i64,
}

#[derive(Deserialize)]
struct UploadIds {
    project_id: String,
    upload_id: String,
}

#[derive(Deserialize)]
struct ChunkQuery {
    offset: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct UploadRow {
    id: String,
    kind: String,
    file_name: String,
    extension: String,
    size_bytes: i64,
    received_bytes: i64,
    asset_id: Option<String>,
}

#[derive(Serialize)]
struct UploadSession {
    id: String,
    file_name: String,
    kind: String,
    size_bytes: i64,
    uploaded: i64,
    chunk_size: u64,
    completed: bool,
    asset_id: Option<String>,
}

impl From<UploadRow> for UploadSession {
    fn from(row: UploadRow) -> Self {
        Self {
            id: row.id,
            file_name: row.file_name,
            kind: row.kind,
            size_bytes: row.size_bytes,
            uploaded: row.received_bytes,
            chunk_size: UPLOAD_CHUNK_BYTES,
            completed: row.asset_id.is_some(),
            asset_id: row.asset_id,
        }
    }
}

const UPLOAD_SELECT: &str =
    "SELECT id, kind, file_name, extension, size_bytes, received_bytes, asset_id FROM uploads";

async fn fetch_upload_owned(
    state: &AppState,
    tenant_id: &str,
    project_id: &str,
    upload_id: &str,
) -> Result<UploadRow, ApiError> {
    sqlx::query_as::<_, UploadRow>(&format!(
        "{UPLOAD_SELECT} WHERE id = $1 AND project_id = $2 AND tenant_id = $3"
    ))
    .bind(upload_id)
    .bind(project_id)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)
}

async fn create_upload(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
    Json(body): Json<CreateUpload>,
) -> Result<(StatusCode, Json<UploadSession>), ApiError> {
    ensure_project(&state, ctx.tenant_id(), &project.project_id).await?;
    check_rate(&state, ctx.tenant_id(), "uploads")?;
    if body.file_name.trim().is_empty() {
        return Err(ApiError::BadRequest("file_name is required".into()));
    }
    if body.file_name.chars().count() > 500 {
        return Err(ApiError::BadRequest(
            "file_name must be at most 500 characters".into(),
        ));
    }
    if body.size <= 0 || body.size as u64 > MAX_UPLOAD_BYTES {
        return Err(ApiError::BadRequest(format!(
            "size must be between 1 and {MAX_UPLOAD_BYTES} bytes"
        )));
    }
    let (_extension, kind) = validate_upload_fields(&body.file_name, body.kind)?;
    let id = uuid::Uuid::new_v4().to_string();

    let mut tx = state.db.begin().await?;
    // Serialize upload-session creation per tenant so concurrent requests
    // cannot overshoot the active-upload quota.
    let _locked: Option<String> =
        sqlx::query_scalar("SELECT id FROM tenants WHERE id = $1 FOR UPDATE")
            .bind(ctx.tenant_id())
            .fetch_optional(&mut *tx)
            .await?;
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM uploads
          WHERE tenant_id = $1
            AND asset_id IS NULL
            AND updated_at > now() - make_interval(hours => $2)",
    )
    .bind(ctx.tenant_id())
    .bind(state.config.upload_retention_hours as i32)
    .fetch_one(&mut *tx)
    .await?;
    if active >= state.config.max_active_uploads_per_tenant as i64 {
        return Err(ApiError::TooManyRequests(format!(
            "too many active uploads (limit {}); finish or cancel existing uploads first",
            state.config.max_active_uploads_per_tenant
        )));
    }
    let row = sqlx::query_as::<_, UploadRow>(
        "INSERT INTO uploads (id, tenant_id, project_id, kind, file_name, extension, size_bytes)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING id, kind, file_name, extension, size_bytes, received_bytes, asset_id",
    )
    .bind(&id)
    .bind(ctx.tenant_id())
    .bind(&project.project_id)
    .bind(&kind)
    .bind(&body.file_name)
    .bind(&_extension)
    .bind(body.size)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    // Create the empty scratch file; undo the session row if the volume
    // rejects it so the client can simply retry.
    let temp = upload_temp_path(&state.config.data_dir, &row.id);
    let created = async {
        if let Some(parent) = temp.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::File::create(&temp).await?;
        Ok::<(), std::io::Error>(())
    }
    .await;
    if let Err(error) = created {
        let _ = sqlx::query("DELETE FROM uploads WHERE id = $1")
            .bind(&row.id)
            .execute(&state.db)
            .await;
        return Err(internal(error));
    }
    Ok((StatusCode::CREATED, Json(UploadSession::from(row))))
}

async fn get_upload(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<UploadIds>,
) -> Result<Json<UploadSession>, ApiError> {
    let row = fetch_upload_owned(
        &state,
        ctx.tenant_id(),
        &ids.project_id,
        &ids.upload_id,
    )
    .await?;
    Ok(Json(UploadSession::from(row)))
}

async fn upload_chunk(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<UploadIds>,
    Query(query): Query<ChunkQuery>,
    body: axum::body::Body,
) -> Result<Json<UploadSession>, ApiError> {
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, UploadRow>(&format!(
        "{UPLOAD_SELECT} WHERE id = $1 AND project_id = $2 AND tenant_id = $3 FOR UPDATE"
    ))
    .bind(&ids.upload_id)
    .bind(&ids.project_id)
    .bind(ctx.tenant_id())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ApiError::NotFound)?;
    if row.asset_id.is_some() {
        return Err(ApiError::Conflict("upload already completed".into()));
    }
    let Some(offset) = query.offset else {
        return Err(ApiError::BadRequest(
            "offset query parameter is required".into(),
        ));
    };
    if offset < 0 {
        return Err(ApiError::BadRequest("offset must be >= 0".into()));
    }
    if offset != row.received_bytes {
        return Err(ApiError::Conflict(format!(
            "offset mismatch: upload is at {} bytes",
            row.received_bytes
        )));
    }

    let temp = upload_temp_path(&state.config.data_dir, &row.id);
    if let Some(parent) = temp.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(internal)?;
    }
    let existing_len = tokio::fs::metadata(&temp)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if existing_len != row.received_bytes as u64 {
        // The scratch file and DB diverged (crash mid-chunk, manual
        // cleanup). Truncate the file to the declared size if needed and
        // resync the row so the client's next status check resumes from
        // what actually exists on disk.
        let actual = existing_len.min(row.size_bytes as u64);
        if existing_len > actual {
            if let Ok(file) = tokio::fs::OpenOptions::new().write(true).open(&temp).await {
                let _ = file.set_len(actual).await;
            }
        }
        sqlx::query("UPDATE uploads SET received_bytes = $2, updated_at = now() WHERE id = $1")
            .bind(&row.id)
            .bind(actual as i64)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Err(ApiError::Conflict(format!(
            "upload state resynced to {actual} bytes"
        )));
    }

    let offset_bytes = offset as u64;
    let result: Result<u64, ApiError> = async {
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .open(&temp)
            .await
            .map_err(internal)?;
        let mut file = file;
        file.seek(std::io::SeekFrom::Start(offset_bytes))
            .await
            .map_err(internal)?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        let mut written = 0_u64;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_err(|error| ApiError::BadRequest(format!("upload chunk read error: {error}")))?;
            written += chunk.len() as u64;
            if written > MAX_UPLOAD_CHUNK_BYTES {
                return Err(ApiError::BadRequest(format!(
                    "chunk is too large (max {MAX_UPLOAD_CHUNK_BYTES} bytes)"
                )));
            }
            if offset_bytes + written > row.size_bytes as u64 {
                return Err(ApiError::BadRequest(
                    "chunk exceeds the declared file size".into(),
                ));
            }
            writer.write_all(&chunk).await.map_err(internal)?;
        }
        writer.flush().await.map_err(internal)?;
        Ok(written)
    }
    .await;

    match result {
        Ok(written) => {
            let new_received = row.received_bytes.saturating_add(written as i64);
            let updated = sqlx::query(
                "UPDATE uploads SET received_bytes = $2, updated_at = now() WHERE id = $1",
            )
            .bind(&row.id)
            .bind(new_received)
            .execute(&mut *tx)
            .await;
            match updated {
                Ok(_) => {
                    tx.commit().await?;
                    let mut session = UploadSession::from(row);
                    session.uploaded = new_received;
                    Ok(Json(session))
                }
                Err(error) => {
                    drop(tx);
                    truncate_upload_file(&temp, offset_bytes).await;
                    Err(error.into())
                }
            }
        }
        Err(error) => {
            drop(tx);
            truncate_upload_file(&temp, offset_bytes).await;
            Err(error)
        }
    }
}

async fn truncate_upload_file(path: &std::path::Path, len: u64) {
    if let Ok(file) = tokio::fs::OpenOptions::new().write(true).open(path).await {
        let _ = file.set_len(len).await;
    }
}

async fn complete_upload(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<UploadIds>,
) -> Result<(StatusCode, Json<Asset>), ApiError> {
    check_rate(&state, ctx.tenant_id(), "uploads")?;
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, UploadRow>(&format!(
        "{UPLOAD_SELECT} WHERE id = $1 AND project_id = $2 AND tenant_id = $3 FOR UPDATE"
    ))
    .bind(&ids.upload_id)
    .bind(&ids.project_id)
    .bind(ctx.tenant_id())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ApiError::NotFound)?;

    // Idempotent retry: if the asset was already created (the response was
    // lost in transit), return it instead of failing with "not found".
    if let Some(asset_id) = row.asset_id.as_deref() {
        let asset = sqlx::query_as::<_, Asset>(
            "SELECT * FROM assets WHERE id = $1 AND tenant_id = $2 AND project_id = $3",
        )
        .bind(asset_id)
        .bind(ctx.tenant_id())
        .bind(&ids.project_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        return asset
            .map(|asset| (StatusCode::CREATED, Json(asset)))
            .ok_or(ApiError::NotFound);
    }

    if row.received_bytes != row.size_bytes {
        return Err(ApiError::Conflict(format!(
            "upload is incomplete: {} of {} bytes received",
            row.received_bytes, row.size_bytes
        )));
    }
    let temp = upload_temp_path(&state.config.data_dir, &row.id);
    let actual = tokio::fs::metadata(&temp)
        .await
        .map(|metadata| metadata.len())
        .map_err(|_| ApiError::Conflict("upload data is missing; restart the upload".into()))?;
    if actual != row.size_bytes as u64 {
        return Err(ApiError::Conflict(format!(
            "upload data length mismatch: {actual} of {} bytes on disk",
            row.size_bytes
        )));
    }

    let asset_id = uuid::Uuid::new_v4().to_string();
    let storage_key = asset_storage_key(&asset_id, &row.extension);
    let storage = state.storage.clone();
    let temp_clone = temp.clone();
    let key_clone = storage_key.clone();
    let moved = tokio::task::spawn_blocking(move || storage.put_file(&temp_clone, &key_clone))
        .await
        .map_err(|error| ApiError::Internal(format!("upload store task: {error}")))?
        .map_err(internal);
    if let Err(error) = moved {
        return Err(error);
    }
    let asset = sqlx::query_as::<_, Asset>(
        "INSERT INTO assets (id, tenant_id, project_id, kind, storage_key, original_name, size_bytes)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING *",
    )
    .bind(&asset_id)
    .bind(ctx.tenant_id())
    .bind(&ids.project_id)
    .bind(&row.kind)
    .bind(&storage_key)
    .bind(&row.file_name)
    .bind(row.size_bytes)
    .fetch_one(&mut *tx)
    .await;
    let asset = match asset {
        Ok(asset) => asset,
        Err(error) => {
            drop(tx);
            let _ = state.storage.delete(&storage_key);
            return Err(error.into());
        }
    };
    if let Err(error) = sqlx::query(
        "UPDATE uploads SET asset_id = $2, received_bytes = size_bytes, updated_at = now() WHERE id = $1",
    )
    .bind(&row.id)
    .bind(&asset_id)
    .execute(&mut *tx)
    .await
    {
        drop(tx);
        let _ = state.storage.delete(&storage_key);
        return Err(error.into());
    }
    if let Err(error) = tx.commit().await {
        let _ = state.storage.delete(&storage_key);
        return Err(error.into());
    }
    Ok((StatusCode::CREATED, Json(asset)))
}

async fn delete_upload(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<UploadIds>,
) -> Result<StatusCode, ApiError> {
    let row = fetch_upload_owned(
        &state,
        ctx.tenant_id(),
        &ids.project_id,
        &ids.upload_id,
    )
    .await?;
    // The scratch path is keyed by the upload session id; once completed
    // the data lives under the asset's own key, so any leftover here is
    // just an empty/pre-completion file. Remove it unconditionally.
    let _ = tokio::fs::remove_file(upload_temp_path(&state.config.data_dir, &row.id)).await;
    sqlx::query("DELETE FROM uploads WHERE id = $1")
        .bind(&row.id)
        .execute(&state.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_assets(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
) -> Result<Json<Vec<Asset>>, ApiError> {
    ensure_project(&state, ctx.tenant_id(), &project.project_id).await?;
    let rows = sqlx::query_as::<_, Asset>(
        "SELECT * FROM assets WHERE project_id = $1 AND tenant_id = $2 ORDER BY created_at DESC",
    )
    .bind(&project.project_id)
    .bind(ctx.tenant_id())
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

async fn download_asset(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<(String,)>,
    headers: HeaderMap,
    Query(query): Query<DownloadQuery>,
) -> Result<Response, ApiError> {
    let asset = fetch_asset_owned(&state, ctx.tenant_id(), &ids.0).await?;
    stream_file(
        &state,
        &asset.storage_key,
        &asset.original_name,
        wants_download(&query),
        range_header(&headers),
    )
    .await
}

// ---------------------------------------------------------------------------
// Renders
// ---------------------------------------------------------------------------

async fn create_render(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
    Json(body): Json<RenderInput>,
) -> Result<(StatusCode, Json<Render>), ApiError> {
    ensure_project(&state, ctx.tenant_id(), &project.project_id).await?;
    check_rate(&state, ctx.tenant_id(), "renders")?;

    let score_kind = fetch_asset_kind(
        &state,
        ctx.tenant_id(),
        &project.project_id,
        &body.score_asset_id,
    )
    .await?;
    if score_kind != "score" {
        return Err(ApiError::BadRequest(
            "score_asset_id must reference a PDF asset".into(),
        ));
    }
    let recording_kind = fetch_asset_kind(
        &state,
        ctx.tenant_id(),
        &project.project_id,
        &body.recording_asset_id,
    )
    .await?;
    if recording_kind != "recording" {
        return Err(ApiError::BadRequest(
            "recording_asset_id must reference a recording asset".into(),
        ));
    }
    if let Some(background_id) = body.background_asset_id.as_deref() {
        let background_kind =
            fetch_asset_kind(&state, ctx.tenant_id(), &project.project_id, background_id).await?;
        if background_kind != KIND_BACKGROUND {
            return Err(ApiError::BadRequest(
                "background_asset_id must reference a background asset".into(),
            ));
        }
    }
    let falling_style = match body.falling_style.as_deref() {
        None => FallingStyle::Classic,
        Some(value) => FallingStyle::parse(value).ok_or_else(|| {
            ApiError::BadRequest(format!(
                "falling_style must be 'classic', 'neon', or 'minimal', got {value}"
            ))
        })?,
    };
    let falling_style = falling_style.as_str().to_owned();
    if let Some(seconds) = body.timeout_sec {
        if !seconds.is_finite() || !(0.0..=86_400.0).contains(&seconds) {
            return Err(ApiError::BadRequest(
                "timeout_sec must be between 0 and 86400 seconds".into(),
            ));
        }
    }
    if body
        .timeout_text
        .as_deref()
        .is_some_and(|text| text.chars().count() > 2000)
    {
        return Err(ApiError::BadRequest(
            "timeout_text must be at most 2000 characters".into(),
        ));
    }
    if let Some(scale) = body.timeout_text_scale {
        if !scale.is_finite()
            || !(f64::from(TIMEOUT_TEXT_SCALE_MIN)..=f64::from(TIMEOUT_TEXT_SCALE_MAX))
                .contains(&scale)
        {
            return Err(ApiError::BadRequest(format!(
                "timeout_text_scale must be between {TIMEOUT_TEXT_SCALE_MIN} and {TIMEOUT_TEXT_SCALE_MAX}"
            )));
        }
    }
    let timeout_text_style = match body.timeout_text_style.as_deref() {
        None => TimeoutTextStyle::Bold,
        Some(value) => TimeoutTextStyle::parse(value).ok_or_else(|| {
            ApiError::BadRequest(format!(
                "timeout_text_style must be 'bold', 'regular', 'italic', or 'bold-italic', got {value}"
            ))
        })?,
    };
    let timeout_text_style = timeout_text_style.as_str().to_owned();
    let timeout_text_color = match body.timeout_text_color.as_deref() {
        None => "#FFFFFF".to_owned(),
        Some(value) => Color::from_hex(value)
            .ok_or_else(|| {
                ApiError::BadRequest(format!(
                    "timeout_text_color must be a hex color like #RRGGBB, got {value}"
                ))
            })?
            .to_hex(),
    };
    let timeout_text_scale = body
        .timeout_text_scale
        .unwrap_or(f64::from(DEFAULT_TIMEOUT_TEXT_SCALE));
    let timeout_text_x = match body.timeout_text_x {
        None => f64::from(DEFAULT_TIMEOUT_TEXT_X),
        Some(value) if value.is_finite() && (0.0..=1.0).contains(&value) => value,
        Some(_) => {
            return Err(ApiError::BadRequest(
                "timeout_text_x must be between 0 and 1".into(),
            ))
        }
    };
    let timeout_text_y = match body.timeout_text_y {
        None => f64::from(DEFAULT_TIMEOUT_TEXT_Y),
        Some(value) if value.is_finite() && (0.0..=1.0).contains(&value) => value,
        Some(_) => {
            return Err(ApiError::BadRequest(
                "timeout_text_y must be between 0 and 1".into(),
            ))
        }
    };

    let style = body.style.unwrap_or_else(|| "sheet".into());
    let style = style.to_ascii_lowercase();
    if !matches!(style.as_str(), "sheet" | "falling") {
        return Err(ApiError::BadRequest(format!(
            "style must be 'sheet' or 'falling', got {style}"
        )));
    }
    if body.start_sec.is_some() != body.end_sec.is_some() {
        return Err(ApiError::BadRequest(
            "start_sec and end_sec go together".into(),
        ));
    }
    if let (Some(start), Some(end)) = (body.start_sec, body.end_sec) {
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end < start {
            return Err(ApiError::BadRequest(
                "window must satisfy 0 ≤ start_sec ≤ end_sec".into(),
            ));
        }
    }
    if body.output_width.is_some() != body.output_height.is_some() {
        return Err(ApiError::BadRequest(
            "output_width and output_height go together".into(),
        ));
    }
    if let (Some(width), Some(height)) = (body.output_width, body.output_height) {
        if !(2..=8192).contains(&width) || !(2..=8192).contains(&height) {
            return Err(ApiError::BadRequest(
                "output_width and output_height must be between 2 and 8192 px".into(),
            ));
        }
    }
    // Validate the overrides parse to real theme/band/crop types rather
    // than storing user-supplied JSON the worker would choke on later.
    let theme_json = validate_override::<Theme>(body.theme, "theme")?;
    let band_json = validate_override::<scoreline_core::Rect>(body.band, "band")?;
    let crop_json = match body.crop {
        None => None,
        Some(value) => {
            let rect: scoreline_core::Rect = serde_json::from_value(value)
                .map_err(|error| ApiError::BadRequest(format!("crop: {error}")))?;
            if !rect.is_valid_crop() {
                return Err(ApiError::BadRequest(
                    "crop must be a normalized rectangle inside 0..1 with positive width and height"
                        .into(),
                ));
            }
            Some(
                serde_json::to_string(&rect)
                    .map_err(|error| ApiError::Internal(format!("serializing crop: {error}")))?,
            )
        }
    };
    let crop_keyframes_json = validate_crop_keyframes(body.crop_keyframes)?;

    let ghl_plan =
        ghl::normalize_delivery_input(body.ghl.clone(), body.preview, chrono::Utc::now())
            .map_err(ApiError::BadRequest)?;
    if ghl_plan.is_some() {
        let connected = ghl::tenant_has_ghl_connection(&state.db, ctx.tenant_id()).await?;
        if !connected {
            return Err(ApiError::BadRequest(
                "GoHighLevel delivery is only available when signed in with GoHighLevel.".into(),
            ));
        }
    }
    let ghl_user_id: Option<String> = if ghl_plan.is_some() {
        match ctx.user_id() {
            Some(user_id) => {
                sqlx::query_scalar("SELECT ghl_user_id FROM users WHERE id = $1 AND tenant_id = $2")
                    .bind(user_id)
                    .bind(ctx.tenant_id())
                    .fetch_optional(&state.db)
                    .await?
                    .flatten()
                    // Fallback synthetic ids ("location-…") are not real GHL users.
                    .filter(|id: &String| !id.trim().is_empty() && !id.starts_with("location-"))
            }
            None => None,
        }
    } else {
        None
    };
    let ghl_upload_media = ghl_plan.as_ref().is_some_and(|plan| plan.upload_media);
    let ghl_social_account_ids_json = match ghl_plan
        .as_ref()
        .and_then(|plan| plan.social_account_ids.as_ref())
    {
        Some(ids) => Some(serde_json::to_string(ids).map_err(|error| {
            ApiError::Internal(format!("serializing social accounts: {error}"))
        })?),
        None => None,
    };
    let ghl_social_caption = ghl_plan
        .as_ref()
        .and_then(|plan| plan.social_caption.clone());
    let ghl_social_schedule_at = ghl_plan.as_ref().and_then(|plan| plan.social_schedule_at);
    let ghl_social_post_type = ghl_plan
        .as_ref()
        .map(|plan| plan.social_post_type.clone())
        .unwrap_or_else(default_ghl_post_type);
    let ghl_delivery_status = if ghl_plan.is_some() {
        GHL_DELIVERY_PENDING
    } else {
        GHL_DELIVERY_NONE
    };
    let ghl_media_status = if ghl_upload_media { "pending" } else { "none" };
    let ghl_social_status = if ghl_social_account_ids_json.is_some() {
        "pending"
    } else {
        "none"
    };
    let ghl_delivery_updated_at = ghl_plan.is_some().then(chrono::Utc::now);

    // Previews default to the first 15 s when the caller gave no window —
    // the point is a fast look-check, not the whole song.
    let (start_sec, end_sec) = if body.preview && body.start_sec.is_none() && body.end_sec.is_none()
    {
        (Some(0.0), Some(15.0))
    } else {
        (body.start_sec, body.end_sec)
    };

    // Serialize queue admission per tenant so parallel requests cannot
    // overshoot the per-tenant active-render quota. The count includes
    // every non-terminal render (queued, running, cancelling), keeping
    // one workspace from monopolizing the shared FIFO.
    let mut tx = state.db.begin().await?;
    let _locked: Option<String> =
        sqlx::query_scalar("SELECT id FROM tenants WHERE id = $1 FOR UPDATE")
            .bind(ctx.tenant_id())
            .fetch_optional(&mut *tx)
            .await?;
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM renders
          WHERE tenant_id = $1 AND status IN ('queued', 'running', 'cancelling')",
    )
    .bind(ctx.tenant_id())
    .fetch_one(&mut *tx)
    .await?;
    if active >= state.config.max_active_renders_per_tenant as i64 {
        return Err(ApiError::TooManyRequests(format!(
            "too many active renders (limit {}); wait for or cancel an existing render",
            state.config.max_active_renders_per_tenant
        )));
    }
    let row = sqlx::query_as::<_, Render>(
        "INSERT INTO renders
            (id, tenant_id, project_id, score_asset_id, recording_asset_id, style,
             theme_json, band_json, start_sec, end_sec, opacity, output_width,
             output_height, crop_json, crop_keyframes_json, background_asset_id,
             falling_style, timeout_sec, timeout_text, timeout_text_scale,
             timeout_text_style, timeout_text_color, timeout_text_x, timeout_text_y,
             preview, ghl_upload_media, ghl_social_account_ids_json, ghl_social_caption,
             ghl_social_schedule_at, ghl_social_post_type, ghl_user_id,
             ghl_delivery_status, ghl_media_status, ghl_social_status,
             ghl_delivery_updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, $30, $31, $32, $33, $34, $35)
         RETURNING *",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(ctx.tenant_id())
    .bind(&project.project_id)
    .bind(&body.score_asset_id)
    .bind(&body.recording_asset_id)
    .bind(&style)
    .bind(theme_json)
    .bind(band_json)
    .bind(start_sec)
    .bind(end_sec)
    .bind(body.opacity)
    .bind(body.output_width.map(|value| value as i32))
    .bind(body.output_height.map(|value| value as i32))
    .bind(crop_json)
    .bind(crop_keyframes_json)
    .bind(&body.background_asset_id)
    .bind(&falling_style)
    .bind(body.timeout_sec)
    .bind(body.timeout_text.as_deref())
    .bind(timeout_text_scale)
    .bind(&timeout_text_style)
    .bind(&timeout_text_color)
    .bind(timeout_text_x)
    .bind(timeout_text_y)
    .bind(body.preview)
    .bind(ghl_upload_media)
    .bind(ghl_social_account_ids_json.as_deref())
    .bind(ghl_social_caption.as_deref())
    .bind(ghl_social_schedule_at)
    .bind(&ghl_social_post_type)
    .bind(ghl_user_id.as_deref())
    .bind(ghl_delivery_status)
    .bind(ghl_media_status)
    .bind(ghl_social_status)
    .bind(ghl_delivery_updated_at)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(row)))
}

async fn list_renders(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
) -> Result<Json<Vec<Render>>, ApiError> {
    let rows = sqlx::query_as::<_, Render>(
        "SELECT * FROM renders WHERE project_id = $1 AND tenant_id = $2 ORDER BY created_at DESC",
    )
    .bind(&project.project_id)
    .bind(ctx.tenant_id())
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
struct RenderIds {
    project_id: String,
    render_id: String,
}

async fn get_render(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<RenderIds>,
) -> Result<Json<Render>, ApiError> {
    let row = sqlx::query_as::<_, Render>(
        "SELECT * FROM renders WHERE id = $1 AND project_id = $2 AND tenant_id = $3",
    )
    .bind(&ids.render_id)
    .bind(&ids.project_id)
    .bind(ctx.tenant_id())
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)?;
    Ok(Json(row))
}

async fn cancel_render(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<RenderIds>,
) -> Result<Json<Render>, ApiError> {
    // A queued render never starts — mark it cancelled outright. A
    // running one can't be interrupted mid-phase, so flag `cancelling`
    // and let the worker stop it at the next phase boundary.
    let row = sqlx::query_as::<_, Render>(
        "UPDATE renders
            SET status = CASE WHEN status = 'queued' THEN 'cancelled' ELSE 'cancelling' END,
                updated_at = now()
          WHERE id = $1 AND project_id = $2 AND tenant_id = $3 AND status IN ('queued', 'running')
          RETURNING *",
    )
    .bind(&ids.render_id)
    .bind(&ids.project_id)
    .bind(ctx.tenant_id())
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| {
        ApiError::BadRequest("render is not queued/running (already terminal or unknown)".into())
    })?;
    Ok(Json(row))
}

// ---------------------------------------------------------------------------
// Live preview bundles
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct PreviewBundleRequest {
    score_asset_id: String,
    recording_asset_id: String,
}

#[derive(Deserialize)]
struct PreviewQuery {
    score_asset_id: String,
    recording_asset_id: String,
}

/// Cache keys for one preview pair's files, plus the error marker left
/// behind when a background build fails.
#[derive(Clone)]
struct PreviewKeys {
    cache_key: String,
    bundle: String,
    ink: String,
    line: String,
    meta: String,
    progress: String,
    error: String,
}

impl PreviewKeys {
    fn new(cache_key: String) -> Self {
        let base = format!("previews/{cache_key}");
        Self {
            bundle: format!("{base}/bundle.json"),
            ink: format!("{base}/ink.png"),
            line: format!("{base}/line.png"),
            meta: format!("{base}/meta.json"),
            progress: format!("{base}/progress.json"),
            error: format!("{base}/error.json"),
            cache_key,
        }
    }
}

/// Streams the cached bundle when all three files exist and the schema
/// version matches `BUNDLE_VERSION`. A hit is one tiny sidecar read +
/// stat + streamed file — never a read/parse of the tens-of-MB JSON.
/// Legacy entries without the sidecar are verified (and upgraded) once.
async fn serve_cached_preview_bundle(state: &AppState, keys: &PreviewKeys) -> Option<Response> {
    let bundle_path = state.storage.read_path(&keys.bundle).ok()?;
    if !state.storage.exists(&keys.ink) || !state.storage.exists(&keys.line) {
        return None;
    }
    let mut version = None;
    if let Ok(meta_path) = state.storage.read_path(&keys.meta) {
        if let Ok(bytes) = tokio::fs::read(&meta_path).await {
            version = serde_json::from_slice::<preview::BundleMeta>(&bytes)
                .ok()
                .map(|meta| meta.version);
        }
    }
    let version = match version {
        Some(version) => version,
        None => {
            // Legacy cache entry (no meta sidecar): verify by reading
            // the bundle once, then install the sidecar so later hits
            // are a single stat + stream.
            let bytes = tokio::fs::read(&bundle_path).await.ok()?;
            match serde_json::from_slice::<PreviewBundle>(&bytes) {
                Ok(bundle) if bundle.version == preview::BUNDLE_VERSION => {
                    let meta = preview::BundleMeta {
                        version: preview::BUNDLE_VERSION,
                    };
                    if let Ok(bytes) = serde_json::to_vec(&meta) {
                        let storage = state.storage.clone();
                        let key = keys.meta.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = storage.put_bytes(&key, &bytes);
                        })
                        .await;
                    }
                    bundle.version
                }
                Ok(_) => {
                    tracing::warn!("cached preview bundle version is stale; rebuilding");
                    return None;
                }
                Err(error) => {
                    tracing::warn!(%error, "cached preview bundle is unreadable; rebuilding");
                    return None;
                }
            }
        }
    };
    if version != preview::BUNDLE_VERSION {
        tracing::warn!("cached preview bundle version is stale; rebuilding");
        return None;
    }
    let mut response = stream_static_bytes(&bundle_path, "application/json", "no-store")
        .await
        .ok()?;
    attach_bundle_revision(state, &keys.bundle, &mut response).await;
    Some(response)
}

async fn read_preview_progress(state: &AppState, key: &str) -> Option<preview::PreviewProgress> {
    let path = state.storage.read_path(key).ok()?;
    let bytes = tokio::fs::read(&path).await.ok()?;
    serde_json::from_slice::<preview::PreviewProgress>(&bytes).ok()
}

async fn read_preview_error(state: &AppState, key: &str) -> Option<String> {
    let path = state.storage.read_path(key).ok()?;
    let bytes = tokio::fs::read(&path).await.ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.as_str())
                .map(str::to_owned)
        })
}

/// Starts a background build for a preview pair unless one is already
/// running in this process or another API replica (cross-process lease).
/// Returns `true` when this call owns the build. The coordinator's
/// single-flight claim prevents duplicate builds inside one process; the
/// `preview_leases` row prevents them across replicas. Progress lands in
/// `progress.json`; success installs the bundle + sidecar; failure writes
/// `error.json` for `GET /preview-bundle` to report.
async fn start_preview_build(
    state: &AppState,
    keys: PreviewKeys,
    score_path: std::path::PathBuf,
    recording_path: std::path::PathBuf,
    ink_url: String,
    line_url: String,
) -> bool {
    let Some(claim) = state.preview_jobs.claim(&keys.cache_key) else {
        return false;
    };
    let owner = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4());
    let lease_acquired = match preview::try_acquire_lease(&state.db, &keys.cache_key, &owner).await
    {
        Ok(true) => true,
        Ok(false) => {
            // Another API replica is building this pair right now.
            drop(claim);
            return false;
        }
        Err(error) => {
            // Lease storage unavailable: keep the local single-flight and
            // build rather than stalling previews on a DB hiccup.
            tracing::warn!(
                cache_key = %keys.cache_key,
                "preview lease claim failed: {error}"
            );
            false
        }
    };
    let state = state.clone();
    tokio::spawn(async move {
        let _claim = claim;
        let storage = state.storage.clone();
        let _ = storage.delete(&keys.error);
        let _ = storage.delete(&keys.progress);
        tracing::info!(
            cache_key = %keys.cache_key,
            score = %score_path.display(),
            recording = %recording_path.display(),
            "building live-preview bundle"
        );
        let progress_key = keys.progress.clone();
        let progress_storage = state.storage.clone();
        let mut report_progress = move |update: preview::PreviewProgress| {
            if let Ok(bytes) = serde_json::to_vec(&update) {
                let _ = progress_storage.put_bytes(&progress_key, &bytes);
            }
        };
        let omer_cache_dir = state.config.omer_cache_dir.clone();
        let key_for_lease = keys.cache_key.clone();
        let owner_for_lease = owner.clone();
        let state_for_lease = state.clone();

        // The work future owns the bounded preview slot + build; the
        // select loop below heartbeats the cross-process lease while it
        // runs (including any time spent queued for a slot).
        let work = async {
            let _permit = state.preview_jobs.acquire_slot().await;
            let built = tokio::task::spawn_blocking(move || {
                preview::build_preview_bundle(
                    &score_path,
                    &recording_path,
                    &omer_cache_dir,
                    ink_url,
                    line_url,
                    &mut report_progress,
                )
            })
            .await;
            let outcome: anyhow::Result<()> = async {
                let built = match built {
                    Ok(result) => result?,
                    Err(error) => anyhow::bail!("preview task failed: {error}"),
                };
                let bundle_bytes = serde_json::to_vec(&built.bundle)?;
                let meta_bytes = serde_json::to_vec(&preview::BundleMeta {
                    version: preview::BUNDLE_VERSION,
                })?;
                let storage = state.storage.clone();
                let ink_key = keys.ink.clone();
                let line_key = keys.line.clone();
                let bundle_key = keys.bundle.clone();
                let meta_key = keys.meta.clone();
                tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    storage.put_bytes(&ink_key, &built.ink_png)?;
                    storage.put_bytes(&line_key, &built.line_png)?;
                    // Bundle before meta: the meta sidecar is the commit
                    // marker that cache lookups trust.
                    storage.put_bytes(&bundle_key, &bundle_bytes)?;
                    storage.put_bytes(&meta_key, &meta_bytes)?;
                    Ok(())
                })
                .await
                .map_err(|error| anyhow::anyhow!("preview store task failed: {error}"))??;
                Ok(())
            }
            .await;
            outcome
        };
        tokio::pin!(work);
        let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(10));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await; // consume the immediate first tick
        let outcome = loop {
            tokio::select! {
                result = &mut work => break result,
                _ = heartbeat.tick() => {
                    if lease_acquired {
                        if let Err(error) = preview::refresh_lease(
                            &state_for_lease.db,
                            &key_for_lease,
                            &owner_for_lease,
                        )
                        .await
                        {
                            tracing::warn!(
                                cache_key = %key_for_lease,
                                "preview lease heartbeat failed: {error}"
                            );
                        }
                    }
                }
            }
        };
        match outcome {
            Ok(()) => {
                let _ = state.storage.delete(&keys.error);
                tracing::info!(cache_key = %keys.cache_key, "live-preview bundle ready");
            }
            Err(error) => {
                let message = format!("preparing preview: {error:#}");
                tracing::error!(
                    cache_key = %keys.cache_key,
                    "preview bundle build failed: {error:#}"
                );
                if let Ok(bytes) = serde_json::to_vec(&serde_json::json!({ "error": message })) {
                    let _ = state.storage.put_bytes(&keys.error, &bytes);
                }
            }
        }
        let _ = state.storage.delete(&keys.progress);
        if lease_acquired {
            preview::release_lease(&state.db, &keys.cache_key, &owner).await;
        }
    });
    true
}

/// Starts (or joins) a background build for a score/recording pair.
/// Returns the cached bundle (200) when ready, otherwise 202 while the
/// build runs. Cold builds take minutes (OMR), so they never hold an
/// HTTP request open: proxies time out long-lived POSTs, and a dropped
/// connection must not discard shared work. Poll `GET` on the same path
/// for progress and the finished bundle.
async fn create_preview_bundle(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
    Json(body): Json<PreviewBundleRequest>,
) -> Result<Response, ApiError> {
    ensure_project(&state, ctx.tenant_id(), &project.project_id).await?;
    let (score, recording, cache_key) = resolve_preview_pair(
        &state,
        ctx.tenant_id(),
        &project.project_id,
        &body.score_asset_id,
        &body.recording_asset_id,
    )
    .await?;
    let keys = PreviewKeys::new(cache_key);
    if let Some(response) = serve_cached_preview_bundle(&state, &keys).await {
        return Ok(response);
    }
    let score_path = state
        .storage
        .read_path(&score.storage_key)
        .map_err(|_| ApiError::NotFound)?;
    let recording_path = state
        .storage
        .read_path(&recording.storage_key)
        .map_err(|_| ApiError::NotFound)?;
    let mask_base = format!("/api/projects/{}/preview-bundle/masks", project.project_id);
    let query = format!(
        "score_asset_id={}&recording_asset_id={}",
        body.score_asset_id, body.recording_asset_id
    );
    start_preview_build(
        &state,
        keys,
        score_path,
        recording_path,
        format!("{mask_base}/ink?{query}"),
        format!("{mask_base}/line?{query}"),
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "state": "building" })),
    )
        .into_response())
}

/// Poll endpoint for a preview build: 200 streams the cached bundle;
/// 202 carries `{ state: "building", progress }` while it runs (and
/// restarts one if the API restarted mid-build); a failed build returns
/// 500 `{ error }`.
async fn get_preview_bundle(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
    Query(query): Query<PreviewQuery>,
) -> Result<Response, ApiError> {
    ensure_project(&state, ctx.tenant_id(), &project.project_id).await?;
    let (score, recording, cache_key) = resolve_preview_pair(
        &state,
        ctx.tenant_id(),
        &project.project_id,
        &query.score_asset_id,
        &query.recording_asset_id,
    )
    .await?;
    let keys = PreviewKeys::new(cache_key);
    if let Some(response) = serve_cached_preview_bundle(&state, &keys).await {
        return Ok(response);
    }
    let locally_building = state.preview_jobs.is_in_flight(&keys.cache_key);
    let remotely_building = if locally_building {
        false
    } else {
        match preview::lease_active(&state.db, &keys.cache_key).await {
            Ok(active) => active,
            Err(error) => {
                tracing::warn!(
                    cache_key = %keys.cache_key,
                    "preview lease lookup failed: {error}"
                );
                false
            }
        }
    };
    if !locally_building && !remotely_building {
        if let Some(message) = read_preview_error(&state, &keys.error).await {
            return Err(ApiError::Internal(message));
        }
        // Re-check the cache before restarting: a build may have
        // finished between the two checks above.
        if let Some(response) = serve_cached_preview_bundle(&state, &keys).await {
            return Ok(response);
        }
        let score_path = state
            .storage
            .read_path(&score.storage_key)
            .map_err(|_| ApiError::NotFound)?;
        let recording_path = state
            .storage
            .read_path(&recording.storage_key)
            .map_err(|_| ApiError::NotFound)?;
        let mask_base = format!("/api/projects/{}/preview-bundle/masks", project.project_id);
        let query = format!(
            "score_asset_id={}&recording_asset_id={}",
            query.score_asset_id, query.recording_asset_id
        );
        start_preview_build(
            &state,
            keys.clone(),
            score_path,
            recording_path,
            format!("{mask_base}/ink?{query}"),
            format!("{mask_base}/line?{query}"),
        )
        .await;
    }
    let progress = read_preview_progress(&state, &keys.progress).await;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "state": "building", "progress": progress })),
    )
        .into_response())
}

/// The bundle's build identity: the stored `bundle.json`'s modification
/// time. The frontend compares it against `preview_version` when the
/// tab regains visibility — a long-lived tab that loaded the bundle
/// before a rebuild must not go on playing stale ink and stale
/// highlights (the exact way a rebuild reached everything but the
/// user's open page). Mask URLs get the revision appended client-side,
/// so each rebuild's PNGs form their own cache entry.
async fn attach_bundle_revision(state: &AppState, bundle_key: &str, response: &mut Response) {
    if let Some(revision) = bundle_revision(state, bundle_key).await {
        if let Ok(value) = header::HeaderValue::from_str(&revision) {
            response.headers_mut().insert(
                header::HeaderName::from_static("x-scoreline-revision"),
                value,
            );
        }
    }
}

async fn bundle_revision(state: &AppState, bundle_key: &str) -> Option<String> {
    let path = state.storage.read_path(bundle_key).ok()?;
    let metadata = tokio::fs::metadata(&path).await.ok()?;
    let modified = metadata.modified().ok()?;
    let unix = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("v{unix}"))
}

/// The cheap staleness probe: the bundle's build identity without the
/// bundle itself. A 25 MB re-POST on every tab focus would be absurd;
/// this is one stat call.
async fn preview_version(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
    Query(query): Query<PreviewQuery>,
) -> Result<Json<std::collections::BTreeMap<String, String>>, ApiError> {
    ensure_project(&state, ctx.tenant_id(), &project.project_id).await?;
    let (_, _, cache_key) = resolve_preview_pair(
        &state,
        ctx.tenant_id(),
        &project.project_id,
        &query.score_asset_id,
        &query.recording_asset_id,
    )
    .await?;
    let bundle_key = format!("previews/{cache_key}/bundle.json");
    let mut body = std::collections::BTreeMap::new();
    body.insert(
        "revision".to_string(),
        bundle_revision(&state, &bundle_key)
            .await
            .unwrap_or_default(),
    );
    Ok(Json(body))
}

/// Serves one of a cached preview bundle's mask PNGs.
async fn preview_mask(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path((project_id, mask)): Path<(String, String)>,
    Query(query): Query<PreviewQuery>,
) -> Result<Response, ApiError> {
    if !matches!(mask.as_str(), "ink" | "line") {
        return Err(ApiError::NotFound);
    }
    ensure_project(&state, ctx.tenant_id(), &project_id).await?;
    let (_, _, cache_key) = resolve_preview_pair(
        &state,
        ctx.tenant_id(),
        &project_id,
        &query.score_asset_id,
        &query.recording_asset_id,
    )
    .await?;
    let key = format!("previews/{cache_key}/{mask}.png");
    let path = state
        .storage
        .read_path(&key)
        .map_err(|_| ApiError::NotFound)?;
    // Stream instead of buffering the multi-MB mask per request.
    stream_static_bytes(&path, "image/png", "private, max-age=31536000, immutable").await
}

/// The live progress of a running preview-bundle build, if one is
/// running: the builder writes `previews/<key>/progress.json` on every
/// OMR page event and this relays it. 404 when no build is running or
/// its progress file is gone — both mean "no bar". (The newer
/// `GET /preview-bundle` poll response embeds the same progress.)
async fn preview_progress(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
    Query(query): Query<PreviewQuery>,
) -> Result<Json<preview::PreviewProgress>, ApiError> {
    ensure_project(&state, ctx.tenant_id(), &project.project_id).await?;
    let (_, _, cache_key) = resolve_preview_pair(
        &state,
        ctx.tenant_id(),
        &project.project_id,
        &query.score_asset_id,
        &query.recording_asset_id,
    )
    .await?;
    let key = format!("previews/{cache_key}/progress.json");
    read_preview_progress(&state, &key)
        .await
        .map(Json)
        .ok_or(ApiError::NotFound)
}

/// Validates both source assets belong to the project/tenant with the
/// right kinds, and returns them plus the bundle cache key.
async fn resolve_preview_pair(
    state: &AppState,
    tenant_id: &str,
    project_id: &str,
    score_asset_id: &str,
    recording_asset_id: &str,
) -> Result<(Asset, Asset, String), ApiError> {
    let score = fetch_project_asset(state, tenant_id, project_id, score_asset_id).await?;
    if score.kind != "score" {
        return Err(ApiError::BadRequest(
            "score_asset_id must reference a PDF asset".into(),
        ));
    }
    let recording = fetch_project_asset(state, tenant_id, project_id, recording_asset_id).await?;
    if recording.kind != "recording" {
        return Err(ApiError::BadRequest(
            "recording_asset_id must reference a recording asset".into(),
        ));
    }
    let key = preview::preview_cache_key(
        &score.id,
        &score.storage_key,
        score.size_bytes,
        &recording.id,
        &recording.storage_key,
        recording.size_bytes,
    );
    Ok((score, recording, key))
}

// ---------------------------------------------------------------------------
// Feedback
// ---------------------------------------------------------------------------

/// A generous ceiling for the embedded PNG (base64). A 1080p screenshot
/// is a few hundred KB; this only stops an accidental multi-megabyte
/// paste from filling the database/storage path.
const MAX_SCREENSHOT_BASE64: usize = 32 * 1024 * 1024;
/// Request-body cap for `POST /api/feedback` (base64 screenshot plus
/// the rest of the report); every other JSON route keeps axum's 2 MB cap.
const MAX_FEEDBACK_BODY_BYTES: usize = 48 * 1024 * 1024;
const MAX_FEEDBACK_TEXT: usize = 40_000;
const FEEDBACK_STATUSES: [&str; 5] = ["open", "reviewed", "planned", "declined", "fixed"];

/// Files a structured issue report or feature request. The same report
/// shape is written locally by the desktop preview; the hosted app posts
/// it here, and both the JSON and a Markdown review copy are stored under
/// `feedback/<id>/` in the shared volume.
async fn create_feedback(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Json(mut report): Json<FeedbackReport>,
) -> Result<(StatusCode, Json<FeedbackRow>), ApiError> {
    check_rate(&state, ctx.tenant_id(), "feedback")?;
    if report.schema > SCHEMA_VERSION {
        return Err(ApiError::BadRequest(format!(
            "feedback schema {} is newer than this server supports ({SCHEMA_VERSION})",
            report.schema
        )));
    }
    if report.title.trim().is_empty() {
        return Err(ApiError::BadRequest("a feedback title is required".into()));
    }
    if report.title.len() > 500 || report.description.len() > MAX_FEEDBACK_TEXT {
        return Err(ApiError::BadRequest("feedback text is too long".into()));
    }
    if let Some(contact) = &report.contact {
        if contact.len() > 500 {
            return Err(ApiError::BadRequest("contact is too long".into()));
        }
    }

    // A report may name a project/render so the reviewer can reproduce
    // it. Foreign ids must read as 404, never confirm another tenant's
    // row exists.
    if let Some(project_id) = report.source.project_id.clone() {
        ensure_project(&state, ctx.tenant_id(), &project_id).await?;
    }
    if let Some(render_id) = report.source.render_id.clone() {
        let render_project: Option<String> =
            sqlx::query_scalar("SELECT project_id FROM renders WHERE id = $1 AND tenant_id = $2")
                .bind(&render_id)
                .bind(ctx.tenant_id())
                .fetch_optional(&state.db)
                .await?;
        let Some(render_project) = render_project else {
            return Err(ApiError::NotFound);
        };
        match &report.source.project_id {
            Some(project_id) if project_id != &render_project => {
                return Err(ApiError::NotFound);
            }
            Some(_) => {}
            None => report.source.project_id = Some(render_project),
        }
    }

    let screenshot_bytes = match &report.screenshot {
        Some(shot) => {
            if shot.mime != "image/png" {
                return Err(ApiError::BadRequest("screenshots must be image/png".into()));
            }
            if shot.data_base64.len() > MAX_SCREENSHOT_BASE64 {
                return Err(ApiError::BadRequest("screenshot is too large".into()));
            }
            Some(
                shot.decode()
                    .map_err(|error| ApiError::BadRequest(format!("screenshot: {error}")))?,
            )
        }
        None => None,
    };

    let id = uuid::Uuid::new_v4().to_string();
    report.id = id.clone();
    let report_json = serde_json::to_vec_pretty(&report)
        .map_err(|error| ApiError::Internal(format!("serializing feedback: {error}")))?;
    let markdown = report.to_markdown();
    let base = format!("feedback/{id}");
    let report_key = format!("{base}/report.json");
    let markdown_key = format!("{base}/report.md");
    let screenshot_key = screenshot_bytes
        .as_ref()
        .map(|_| format!("{base}/screenshot.png"));
    // Disk writes are small but synchronous; keep them off the async
    // runtime's worker threads.
    let storage = state.storage.clone();
    let report_key_write = report_key.clone();
    let markdown_key_write = markdown_key.clone();
    let screenshot_key_write = screenshot_key.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        storage.put_bytes(&report_key_write, &report_json)?;
        storage.put_bytes(&markdown_key_write, markdown.as_bytes())?;
        if let (Some(key), Some(bytes)) = (screenshot_key_write, screenshot_bytes) {
            storage.put_bytes(&key, &bytes)?;
        }
        Ok(())
    })
    .await
    .map_err(|error| ApiError::Internal(format!("feedback store task: {error}")))?
    .map_err(internal)?;

    let row = sqlx::query_as::<_, FeedbackRow>(
        "INSERT INTO feedback
            (id, tenant_id, user_id, project_id, render_id, kind, title, description,
             status, report_key, markdown_key, screenshot_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'open', $9, $10, $11)
         RETURNING *",
    )
    .bind(&id)
    .bind(ctx.tenant_id())
    .bind(ctx.user_id())
    .bind(&report.source.project_id)
    .bind(&report.source.render_id)
    .bind(report.kind.as_str())
    .bind(report.title.trim())
    .bind(report.description.trim())
    .bind(&report_key)
    .bind(&markdown_key)
    .bind(&screenshot_key)
    .fetch_one(&state.db)
    .await?;
    Ok((StatusCode::CREATED, Json(row)))
}

#[derive(Deserialize)]
struct FeedbackQuery {
    kind: Option<String>,
    project_id: Option<String>,
}

async fn list_feedback(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Query(query): Query<FeedbackQuery>,
) -> Result<Json<Vec<FeedbackRow>>, ApiError> {
    let kind = query.kind.as_deref();
    if let Some(kind) = kind {
        if !matches!(kind, "issue" | "feature") {
            return Err(ApiError::BadRequest(
                "kind must be 'issue' or 'feature'".into(),
            ));
        }
    }
    let rows = sqlx::query_as::<_, FeedbackRow>(
        "SELECT * FROM feedback
          WHERE tenant_id = $1
            AND ($2::text IS NULL OR kind = $2)
            AND ($3::text IS NULL OR project_id = $3)
          ORDER BY created_at DESC
          LIMIT 200",
    )
    .bind(ctx.tenant_id())
    .bind(kind)
    .bind(&query.project_id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
struct FeedbackId {
    feedback_id: String,
}

async fn get_feedback(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<FeedbackId>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let row = fetch_feedback_owned(&state, ctx.tenant_id(), &ids.feedback_id).await?;
    let path = state
        .storage
        .read_path(&row.report_key)
        .map_err(|_| ApiError::NotFound)?;
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let report: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| ApiError::Internal(format!("stored feedback is not JSON: {error}")))?;
    Ok(Json(serde_json::json!({
        "row": row,
        "report": report,
    })))
}

#[derive(Deserialize)]
struct FeedbackStatusInput {
    status: String,
}

async fn update_feedback_status(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<FeedbackId>,
    Json(body): Json<FeedbackStatusInput>,
) -> Result<Json<FeedbackRow>, ApiError> {
    let status = body.status.to_ascii_lowercase();
    if !FEEDBACK_STATUSES.contains(&status.as_str()) {
        return Err(ApiError::BadRequest(format!(
            "status must be one of {FEEDBACK_STATUSES:?}"
        )));
    }
    let row = sqlx::query_as::<_, FeedbackRow>(
        "UPDATE feedback SET status = $1 WHERE id = $2 AND tenant_id = $3 RETURNING *",
    )
    .bind(&status)
    .bind(&ids.feedback_id)
    .bind(ctx.tenant_id())
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)?;
    Ok(Json(row))
}

async fn download_feedback_report(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<FeedbackId>,
) -> Result<Response, ApiError> {
    let row = fetch_feedback_owned(&state, ctx.tenant_id(), &ids.feedback_id).await?;
    stream_file(&state, &row.report_key, "report.json", true, None).await
}

async fn download_feedback_markdown(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<FeedbackId>,
) -> Result<Response, ApiError> {
    let row = fetch_feedback_owned(&state, ctx.tenant_id(), &ids.feedback_id).await?;
    stream_file(&state, &row.markdown_key, "report.md", true, None).await
}

async fn download_feedback_screenshot(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<FeedbackId>,
) -> Result<Response, ApiError> {
    let row = fetch_feedback_owned(&state, ctx.tenant_id(), &ids.feedback_id).await?;
    let key = row.screenshot_key.ok_or(ApiError::NotFound)?;
    stream_file(&state, &key, "screenshot.png", false, None).await
}

async fn fetch_feedback_owned(
    state: &AppState,
    tenant_id: &str,
    id: &str,
) -> Result<FeedbackRow, ApiError> {
    sqlx::query_as::<_, FeedbackRow>("SELECT * FROM feedback WHERE id = $1 AND tenant_id = $2")
        .bind(id)
        .bind(tenant_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::NotFound)
}

// ---------------------------------------------------------------------------
// Render events (SSE)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct After {
    /// Resume after this event id (exclusive); 0 / absent starts fresh.
    after: Option<i64>,
}

const TERMINAL: [&str; 3] = ["completed", "failed", "cancelled"];

/// Streams a render's `Progress` events as server-sent events, followed
/// by a final `status` event and the stream closing when the render
/// reaches a terminal state. Clients reconnect with `?after=<id>` to
/// resume exactly where they left off.
async fn render_events(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<RenderIds>,
    Query(after): Query<After>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, ApiError> {
    use async_stream::stream;

    let tenant_id = ctx.tenant_id().to_string();
    let owned = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM renders WHERE id = $1 AND project_id = $2 AND tenant_id = $3)",
    )
    .bind(&ids.render_id)
    .bind(&ids.project_id)
    .bind(&tenant_id)
    .fetch_one(&state.db)
    .await?;
    if !owned {
        return Err(ApiError::NotFound);
    }

    let db = state.db.clone();
    let rid = ids.render_id.clone();
    let mut updates = state.render_updates.subscribe();

    let stream = stream! {
        let mut cursor = after.after.unwrap_or(0);
        loop {
            // Emit any events newer than the cursor.
            let events = sqlx::query(
                "SELECT id, payload FROM render_events WHERE render_id = $1 AND id > $2 ORDER BY id",
            )
                .bind(&rid)
                .bind(cursor)
                .fetch_all(&db)
                .await;
            match events {
                Ok(events) => {
                    for row in events {
                        let id: i64 = row.get(0);
                        let payload: String = row.get(1);
                        cursor = cursor.max(id);
                        yield Ok(Event::default()
                            .event("progress")
                            .data(format!(r#"{{"id":{id},"payload":{payload}}}"#)));
                    }
                }
                Err(error) => {
                    yield Ok(Event::default().event("error").data(error.to_string()));
                    break;
                }
            }

            // Terminal renders close the stream after their last event.
            let status: Option<String> = sqlx::query_scalar(
                "SELECT status FROM renders WHERE id = $1 AND tenant_id = $2",
            )
                .bind(&rid)
                .bind(&tenant_id)
                .fetch_optional(&db)
                .await
                .ok()
                .flatten();
            match status {
                Some(status) if TERMINAL.contains(&status.as_str()) => {
                    let render: Option<Render> = sqlx::query_as::<_, Render>(
                        "SELECT * FROM renders WHERE id = $1 AND tenant_id = $2",
                    )
                        .bind(&rid)
                        .bind(&tenant_id)
                        .fetch_optional(&db)
                        .await
                        .ok()
                        .flatten();
                    if let Some(render) = render {
                        let json = serde_json::to_string(&render).unwrap_or_default();
                        yield Ok(Event::default().event("status").data(json));
                    }
                    break;
                }
                None => {
                    yield Ok(Event::default().event("error").data("render not found"));
                    break;
                }
                _ => {}
            }

            // Wait for a NOTIFY for this render (progress/status updates
            // trigger one, including cancels from this API), with a 5 s
            // fallback poll in case a notification was missed.
            let wait_for_update = async {
                loop {
                    match updates.recv().await {
                        Ok(id) if id == rid => break,
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                            break;
                        }
                    }
                }
            };
            tokio::select! {
                _ = wait_for_update => {}
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15))))
}

// ---------------------------------------------------------------------------
// Downloads
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct DownloadQuery {
    download: Option<String>,
}

fn wants_download(query: &DownloadQuery) -> bool {
    matches!(
        query.download.as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

fn range_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
}

#[derive(Deserialize, Default)]
struct RetryGhlDeliveryInput {
    /// Optional replacement publish time when the original schedule has
    /// passed by the time delivery is retried.
    schedule_at: Option<String>,
}

/// Re-queues GoHighLevel delivery for a completed export. An already
/// uploaded Media Library file is reused; a failed social post is retried
/// without re-encoding the video.
async fn retry_ghl_delivery(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<RenderIds>,
    body: Option<Json<RetryGhlDeliveryInput>>,
) -> Result<Json<Render>, ApiError> {
    check_rate(&state, ctx.tenant_id(), "renders")?;
    let input = body.map(|Json(body)| body).unwrap_or_default();
    let render = sqlx::query_as::<_, Render>(
        "SELECT * FROM renders WHERE id = $1 AND project_id = $2 AND tenant_id = $3",
    )
    .bind(&ids.render_id)
    .bind(&ids.project_id)
    .bind(ctx.tenant_id())
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)?;

    if render.status != "completed" || render.result_key.is_none() {
        return Err(ApiError::BadRequest(
            "Only completed exports can be retried for GoHighLevel delivery.".into(),
        ));
    }
    if render.ghl_delivery_status == GHL_DELIVERY_NONE {
        return Err(ApiError::BadRequest(
            "This export was not configured for GoHighLevel delivery.".into(),
        ));
    }
    if render.ghl_delivery_status == GHL_DELIVERY_COMPLETED
        || render.ghl_social_status == "scheduled"
    {
        return Err(ApiError::BadRequest(
            "GoHighLevel delivery is already complete for this export.".into(),
        ));
    }

    let social_requested = render.ghl_social_account_ids_json.is_some();
    let new_schedule = match input.schedule_at.as_deref() {
        Some(raw) => {
            if !social_requested {
                return Err(ApiError::BadRequest(
                    "This export has no scheduled social post to reschedule.".into(),
                ));
            }
            Some(ghl::parse_retry_schedule(raw, chrono::Utc::now()).map_err(ApiError::BadRequest)?)
        }
        None => None,
    };
    let connected = ghl::tenant_has_ghl_connection(&state.db, ctx.tenant_id()).await?;
    if !connected {
        return Err(ApiError::BadRequest(
            "GoHighLevel delivery is only available when signed in with GoHighLevel.".into(),
        ));
    }

    let retain_media = render.ghl_media_status == "uploaded" && render.ghl_media_url.is_some();
    let media_status = if retain_media {
        "uploaded"
    } else if render.ghl_upload_media || social_requested {
        "pending"
    } else {
        "none"
    };
    let social_status = if social_requested { "pending" } else { "none" };

    let updated = sqlx::query_as::<_, Render>(
        "UPDATE renders
            SET ghl_delivery_status = 'queued',
                ghl_delivery_error = NULL,
                ghl_media_status = $4,
                ghl_media_file_id = CASE WHEN $4::text = 'uploaded' THEN ghl_media_file_id ELSE NULL END,
                ghl_media_url = CASE WHEN $4::text = 'uploaded' THEN ghl_media_url ELSE NULL END,
                ghl_media_error = NULL,
                ghl_social_status = $5,
                ghl_social_post_id = NULL,
                ghl_social_error = NULL,
                ghl_social_schedule_at = COALESCE($6, ghl_social_schedule_at),
                worker_id = NULL,
                claimed_at = NULL,
                ghl_delivery_updated_at = now(),
                updated_at = now()
          WHERE id = $1 AND project_id = $2 AND tenant_id = $3 AND status = 'completed'
          RETURNING *",
    )
    .bind(&ids.render_id)
    .bind(&ids.project_id)
    .bind(ctx.tenant_id())
    .bind(media_status)
    .bind(social_status)
    .bind(new_schedule)
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)?;
    Ok(Json(updated))
}

async fn ghl_social_accounts(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
) -> Json<ghl::GhlAccountsResponse> {
    Json(ghl::social_accounts_directory(&state, ctx.tenant_id()).await)
}

async fn download_output(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<RenderIds>,
    headers: HeaderMap,
    Query(query): Query<DownloadQuery>,
) -> Result<Response, ApiError> {
    let render: Render = sqlx::query_as::<_, Render>(
        "SELECT * FROM renders WHERE id = $1 AND project_id = $2 AND tenant_id = $3",
    )
    .bind(&ids.render_id)
    .bind(&ids.project_id)
    .bind(ctx.tenant_id())
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)?;
    let key = render
        .result_key
        .ok_or_else(|| ApiError::BadRequest("render has no output yet".into()))?;
    let display_name = if render.preview {
        "annotated-preview.mp4"
    } else {
        "annotated.mp4"
    };
    stream_file(
        &state,
        &key,
        display_name,
        wants_download(&query),
        range_header(&headers),
    )
    .await
}

/// One parsed `Range` request against a known file length.
#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
    /// No usable range — serve the whole file with 200.
    Full,
    /// Inclusive `[start, end]` byte range — serve with 206.
    Partial(u64, u64),
    /// The header asked for bytes past the end — 416.
    Unsatisfiable,
}

/// Parses a single `bytes=` range (RFC 9110 forms: `a-b`, `a-`, `-n`).
/// Multi-range requests fall back to the full body rather than guessing.
fn parse_range(header_value: Option<&str>, len: u64) -> ByteRange {
    let Some(value) = header_value else {
        return ByteRange::Full;
    };
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return ByteRange::Full;
    };
    if spec.contains(',') {
        return ByteRange::Full;
    }
    let Some((start_str, end_str)) = spec.split_once('-') else {
        return ByteRange::Full;
    };
    let start_str = start_str.trim();
    let end_str = end_str.trim();
    if len == 0 {
        return ByteRange::Unsatisfiable;
    }
    if start_str.is_empty() {
        // Suffix form `bytes=-N`: the final N bytes.
        let Ok(suffix) = end_str.parse::<u64>() else {
            return ByteRange::Full;
        };
        if suffix == 0 {
            return ByteRange::Unsatisfiable;
        }
        let start = len.saturating_sub(suffix);
        return ByteRange::Partial(start, len - 1);
    }
    let Ok(start) = start_str.parse::<u64>() else {
        return ByteRange::Full;
    };
    let last = len - 1;
    let end = if end_str.is_empty() {
        last
    } else {
        match end_str.parse::<u64>() {
            Ok(end) => end.min(last),
            Err(_) => return ByteRange::Full,
        }
    };
    if start > last || end < start {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Partial(start, end)
}

fn media_content_type(key: &str) -> &'static str {
    match std::path::Path::new(key)
        .extension()
        .and_then(|extension| extension.to_str())
    {
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("m4a") => "audio/mp4",
        Some("flac") => "audio/flac",
        Some("ogg") => "audio/ogg",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("md") => "text/markdown; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("m4v") => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// Streams a stored file with single-range support so `<video>` seeking
/// works, plus inline/attachment disposition: viewing and playback stay
/// inline; `?download=1` asks the browser to save the file.
async fn stream_file(
    state: &AppState,
    key: &str,
    display_name: &str,
    download: bool,
    range: Option<&str>,
) -> Result<Response, ApiError> {
    let path = state
        .storage
        .read_path(key)
        .map_err(|_| ApiError::NotFound)?;
    let len = tokio::fs::metadata(&path).await.map_err(internal)?.len();
    let mut file = tokio::fs::File::open(&path).await.map_err(internal)?;

    let (status, start, end) = match parse_range(range, len) {
        ByteRange::Full => (StatusCode::OK, 0, len.saturating_sub(1)),
        ByteRange::Partial(start, end) => (StatusCode::PARTIAL_CONTENT, start, end),
        ByteRange::Unsatisfiable => {
            let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            if let Ok(value) = header::HeaderValue::from_str(&format!("bytes */{len}")) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            return Ok(response);
        }
    };
    let body_len = if len == 0 { 0 } else { end - start + 1 };
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(internal)?;
    }
    let reader = BufReader::with_capacity(256 * 1024, file);
    let body = axum::body::Body::from_stream(ReaderStream::with_capacity(
        reader.take(body_len),
        64 * 1024,
    ));
    let mut response = Response::new(body);
    *response.status_mut() = status;

    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(media_content_type(key)),
    );
    headers.insert(
        header::ACCEPT_RANGES,
        header::HeaderValue::from_static("bytes"),
    );
    if let Ok(value) = header::HeaderValue::from_str(&body_len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if status == StatusCode::PARTIAL_CONTENT {
        if let Ok(value) = header::HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")) {
            headers.insert(header::CONTENT_RANGE, value);
        }
    }
    let kind = if download { "attachment" } else { "inline" };
    let disposition = format!("{kind}; filename=\"{}\"", percent_encoded(display_name));
    if let Ok(value) = header::HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

/// Streams a stored file with an explicit content type and cache
/// policy (used for preview masks and cached bundles, which can be
/// tens of MB and should never be read into memory per request).
async fn stream_static_bytes(
    path: &std::path::Path,
    content_type: &'static str,
    cache_control: &'static str,
) -> Result<Response, ApiError> {
    let file = tokio::fs::File::open(path).await.map_err(internal)?;
    let len = file.metadata().await.map_err(internal)?.len();
    let reader = BufReader::with_capacity(256 * 1024, file);
    let body =
        axum::body::Body::from_stream(ReaderStream::with_capacity(reader.take(len), 64 * 1024));
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(cache_control),
    );
    if let Ok(value) = header::HeaderValue::from_str(&len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    Ok(response)
}

/// Minimal percent-encoding for a filename in a `Content-Disposition`
/// header (space and quotes are the practical cases).
fn percent_encoded(name: &str) -> String {
    name.chars()
        .map(|ch| match ch {
            ' ' | '"' | '\\' | '%' => format!("%{:02X}", ch as u32),
            other => other.to_string(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// Enforces the per-tenant mutation budget; returns 429 with a retry hint.
fn check_rate(state: &AppState, tenant_id: &str, action: &str) -> Result<(), ApiError> {
    state
        .rate_limiter
        .check(tenant_id, action)
        .map_err(|retry_after| {
            ApiError::TooManyRequests(format!(
                "rate limit exceeded; try again in {retry_after}s"
            ))
        })
}

/// Every project-scoped handler checks the project is the tenant's —
/// foreign rows read as "not found", never as a leak.
async fn ensure_project(
    state: &AppState,
    tenant_id: &str,
    project_id: &str,
) -> Result<(), ApiError> {
    let owned = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id = $1 AND tenant_id = $2)",
    )
    .bind(project_id)
    .bind(tenant_id)
    .fetch_one(&state.db)
    .await?;
    if owned {
        Ok(())
    } else {
        Err(ApiError::NotFound)
    }
}

async fn fetch_asset_owned(state: &AppState, tenant_id: &str, id: &str) -> Result<Asset, ApiError> {
    sqlx::query_as::<_, Asset>("SELECT * FROM assets WHERE id = $1 AND tenant_id = $2")
        .bind(id)
        .bind(tenant_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::NotFound)
}

async fn fetch_asset_kind(
    state: &AppState,
    tenant_id: &str,
    project_id: &str,
    id: &str,
) -> Result<String, ApiError> {
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT kind FROM assets WHERE id = $1 AND tenant_id = $2 AND project_id = $3",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(project_id)
    .fetch_optional(&state.db)
    .await?;
    kind.ok_or(ApiError::NotFound)
}

/// Fetches a full asset row scoped to the project/tenant.
async fn fetch_project_asset(
    state: &AppState,
    tenant_id: &str,
    project_id: &str,
    id: &str,
) -> Result<Asset, ApiError> {
    sqlx::query_as::<_, Asset>(
        "SELECT * FROM assets WHERE id = $1 AND tenant_id = $2 AND project_id = $3",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(project_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)
}

/// Wraps a non-API error as an internal one.
fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError::Internal(error.to_string())
}

/// Serializes an optional validated JSON override back to its string
/// (overrides are stored as raw JSON strings the worker reparses).
/// Rejects values that don't deserialize to the typed model.
/// Validates moving output-frame keyframes and canonicalizes them to the
/// JSON string stored on the render row: finite non-negative times in
/// strictly increasing order, each rectangle normalized inside 0..1.
fn validate_crop_keyframes(value: Option<serde_json::Value>) -> Result<Option<String>, ApiError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let keyframes: Vec<CropKeyframe> = serde_json::from_value(value)
        .map_err(|error| ApiError::BadRequest(format!("crop_keyframes: {error}")))?;
    if keyframes.len() > MAX_CROP_KEYFRAMES {
        return Err(ApiError::BadRequest(format!(
            "crop_keyframes must contain at most {MAX_CROP_KEYFRAMES} keyframes"
        )));
    }
    let mut previous: Option<f64> = None;
    for (index, keyframe) in keyframes.iter().enumerate() {
        if !keyframe.time.is_finite() || keyframe.time < 0.0 {
            return Err(ApiError::BadRequest(format!(
                "crop_keyframes[{index}].time must be a finite number >= 0"
            )));
        }
        if previous.is_some_and(|previous| keyframe.time <= previous) {
            return Err(ApiError::BadRequest(
                "crop_keyframes must be sorted by strictly increasing time".into(),
            ));
        }
        previous = Some(keyframe.time);
        if !keyframe.rect().is_valid_crop() {
            return Err(ApiError::BadRequest(format!(
                "crop_keyframes[{index}] must be a normalized rectangle inside 0..1 with positive width and height"
            )));
        }
    }
    if keyframes.is_empty() {
        return Ok(None);
    }
    serde_json::to_string(&keyframes)
        .map(Some)
        .map_err(|error| ApiError::Internal(format!("serializing crop_keyframes: {error}")))
}

fn validate_override<T: serde::de::DeserializeOwned + serde::Serialize>(
    value: Option<serde_json::Value>,
    label: &str,
) -> Result<Option<String>, ApiError> {
    match value {
        Some(json) => {
            let typed: T = serde_json::from_value(json)
                .map_err(|error| ApiError::BadRequest(format!("{label}: {error}")))?;
            serde_json::to_string(&typed)
                .map(Some)
                .map_err(|error| ApiError::Internal(format!("serializing {label}: {error}")))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parsing_handles_the_standard_forms() {
        assert_eq!(parse_range(None, 100), ByteRange::Full);
        assert_eq!(
            parse_range(Some("bytes=0-9"), 100),
            ByteRange::Partial(0, 9)
        );
        assert_eq!(
            parse_range(Some("bytes=90-"), 100),
            ByteRange::Partial(90, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=-10"), 100),
            ByteRange::Partial(90, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=50-500"), 100),
            ByteRange::Partial(50, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=-500"), 100),
            ByteRange::Partial(0, 99)
        );
        // Multi-range falls back to the full body.
        assert_eq!(parse_range(Some("bytes=0-1,5-6"), 100), ByteRange::Full);
        // Nonsense headers are ignored (serve full).
        assert_eq!(parse_range(Some("items=0-1"), 100), ByteRange::Full);
        assert_eq!(parse_range(Some("bytes=x-1"), 100), ByteRange::Full);
    }

    #[test]
    fn range_parsing_reports_unsatisfiable_ranges() {
        assert_eq!(
            parse_range(Some("bytes=100-"), 100),
            ByteRange::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=50-10"), 100),
            ByteRange::Unsatisfiable
        );
        assert_eq!(parse_range(Some("bytes=0-"), 0), ByteRange::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=-0"), 100), ByteRange::Unsatisfiable);
    }

    #[test]
    fn upload_validation_infers_kind_and_rejects_bad_backgrounds() {
        assert_eq!(
            validate_upload_fields("Score.PDF", None).unwrap(),
            ("PDF".to_string(), "score".to_string())
        );
        assert_eq!(
            validate_upload_fields("recording.mp4", Some("recording".into()))
                .unwrap()
                .1,
            "recording"
        );
        assert_eq!(
            validate_upload_fields("cover.png", Some("background".into()))
                .unwrap()
                .1,
            "background"
        );
        assert!(matches!(
            validate_upload_fields("song.pdf", Some("background".into())),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            validate_upload_fields("song.mp3", Some("bogus".into())),
            Err(ApiError::BadRequest(_))
        ));
    }

    #[test]
    fn web_fingerprint_is_stable_and_changes_with_the_build() {
        // FNV-1a 64 test vectors.
        assert_eq!(web_fingerprint(b""), "cbf29ce484222325");
        assert_eq!(web_fingerprint(b"a"), "af63dc4c8601ec8c");
        assert_eq!(web_fingerprint(b"foobar"), "85944171f73967e8");
        // A rebuilt index.html (new asset hashes) changes the version.
        let before = br#"<script src="/assets/index-aaa.js"></script>"#;
        let after = br#"<script src="/assets/index-bbb.js"></script>"#;
        assert_ne!(web_fingerprint(before), web_fingerprint(after));
    }

    #[test]
    fn media_types_cover_uploads_and_outputs() {
        assert_eq!(media_content_type("assets/x.pdf"), "application/pdf");
        assert_eq!(media_content_type("outputs/x.mp4"), "video/mp4");
        assert_eq!(media_content_type("outputs/x.preview.mp4"), "video/mp4");
        assert_eq!(
            media_content_type("feedback/x/report.md"),
            "text/markdown; charset=utf-8"
        );
        assert_eq!(media_content_type("mystery"), "application/octet-stream");
    }

    #[test]
    fn percent_encoded_escapes_header_breakers() {
        assert_eq!(percent_encoded("My Score.pdf"), "My%20Score.pdf");
        assert_eq!(percent_encoded("a\"b\\c%d"), "a%22b%5Cc%25d");
    }

    fn keyframe_error(value: serde_json::Value) -> String {
        match validate_crop_keyframes(Some(value)) {
            Err(ApiError::BadRequest(message)) => message,
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[test]
    fn crop_keyframes_validate_order_times_and_bounds() {
        assert!(validate_crop_keyframes(None).unwrap().is_none());
        assert!(validate_crop_keyframes(Some(serde_json::json!([])))
            .unwrap()
            .is_none());

        let stored = validate_crop_keyframes(Some(serde_json::json!([
            {"time": 0.5, "x": 0.0, "y": 0.0, "width": 0.5, "height": 1.0},
            {"time": 2.5, "x": 0.5, "y": 0.0, "width": 0.5, "height": 1.0}
        ])))
        .unwrap()
        .expect("two keyframes persist");
        let round_trip: Vec<CropKeyframe> = serde_json::from_str(&stored).unwrap();
        assert_eq!(round_trip.len(), 2);
        assert_eq!(round_trip[0].time, 0.5);
        assert_eq!(round_trip[1].time, 2.5);
        assert_eq!(round_trip[0].rect().width, 0.5);

        // Unsorted or duplicate times are rejected: the compositor and
        // preview both rely on a strictly increasing timeline.
        assert_eq!(
            keyframe_error(serde_json::json!([
                {"time": 2.5, "x": 0.0, "y": 0.0, "width": 0.5, "height": 1.0},
                {"time": 0.5, "x": 0.5, "y": 0.0, "width": 0.5, "height": 1.0}
            ])),
            "crop_keyframes must be sorted by strictly increasing time"
        );
        assert_eq!(
            keyframe_error(serde_json::json!([
                {"time": 0.5, "x": 0.0, "y": 0.0, "width": 0.5, "height": 1.0},
                {"time": 0.5, "x": 0.5, "y": 0.0, "width": 0.5, "height": 1.0}
            ])),
            "crop_keyframes must be sorted by strictly increasing time"
        );
        assert_eq!(
            keyframe_error(serde_json::json!([
                {"time": -0.1, "x": 0.0, "y": 0.0, "width": 0.5, "height": 1.0}
            ])),
            "crop_keyframes[0].time must be a finite number >= 0"
        );
        assert_eq!(
            keyframe_error(serde_json::json!([
                {"time": 0.5, "x": 0.8, "y": 0.0, "width": 0.5, "height": 1.0}
            ])),
            "crop_keyframes[0] must be a normalized rectangle inside 0..1 with positive width and height"
        );
        // Malformed entries name the field instead of failing later in
        // the worker.
        assert!(keyframe_error(serde_json::json!([
            {"time": 0.5, "x": 0.0, "y": 0.0, "width": 0.5}
        ]))
        .starts_with("crop_keyframes:"));
    }
}
