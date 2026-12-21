//! The Scoreline web API (axum). Surface:
//!
//! - `/health` — liveness for compose, plus the served web build's
//!   fingerprint so open tabs can notice a deploy and prompt to refresh
//! - `/api/auth/{login,callback/scoreline,dev,logout,me}` — sessions:
//!   GHL Marketplace OAuth (dormant until `GHL_CLIENT_ID` exists) plus
//!   the env-gated dev login; session is an httpOnly JWT cookie.
//! - projects (create/list) and assets (multipart upload, metadata)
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
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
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
use scoreline_service::models::{
    infer_kind, is_image_extension, is_video_extension, Asset, FeedbackRow, Project, Render,
    RenderInput, KIND_BACKGROUND, KIND_RECORDING, KIND_SCORE,
};
use scoreline_service::preview::{self, PreviewBundle};
use scoreline_service::AppState;

/// Generous cap for one uploaded file (recording videos are large).
const MAX_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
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
        .route(
            "/api/projects/{project_id}/assets",
            // Uploads stream to disk with their own 4 GiB cap; JSON
            // endpoints keep axum's default 2 MB body limit.
            post(upload_asset)
                .layer(axum::extract::DefaultBodyLimit::disable())
                .get(list_assets),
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
    let http_addr = config.http_addr.clone();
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
    let state = AppState {
        db,
        storage: std::sync::Arc::new(storage),
        http,
        config: std::sync::Arc::new(config),
        preview_jobs,
    };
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
        let extension = std::path::Path::new(&file_name)
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| !ext.is_empty() && ext.chars().all(|ch| ch.is_ascii_alphanumeric()))
            .unwrap_or("");
        let kind = kind.unwrap_or_else(|| infer_kind(extension).to_string());
        if kind != KIND_SCORE && kind != KIND_RECORDING && kind != KIND_BACKGROUND {
            return Err(ApiError::BadRequest(format!("unknown asset kind: {kind}")));
        }
        if kind == KIND_BACKGROUND
            && !is_image_extension(extension)
            && !is_video_extension(extension)
        {
            return Err(ApiError::BadRequest(
                "background must be an image (png, jpg, webp, gif, bmp) or video (mp4, mov, mkv, webm)"
                    .into(),
            ));
        }

        let storage_key = if extension.is_empty() {
            format!("assets/{id}")
        } else {
            format!("assets/{id}.{extension}")
        };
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

    // Previews default to the first 15 s when the caller gave no window —
    // the point is a fast look-check, not the whole song.
    let (start_sec, end_sec) = if body.preview && body.start_sec.is_none() && body.end_sec.is_none()
    {
        (Some(0.0), Some(15.0))
    } else {
        (body.start_sec, body.end_sec)
    };

    let row = sqlx::query_as::<_, Render>(
        "INSERT INTO renders
            (id, tenant_id, project_id, score_asset_id, recording_asset_id, style,
             theme_json, band_json, start_sec, end_sec, opacity, output_width,
             output_height, crop_json, crop_keyframes_json, background_asset_id,
             falling_style, timeout_sec, timeout_text, timeout_text_scale,
             timeout_text_style, timeout_text_color, timeout_text_x, timeout_text_y,
             preview)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25)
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
    .fetch_one(&state.db)
    .await?;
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

/// Starts a background build for a preview pair, or joins the one
/// already in flight. The single-flight claim guarantees one build per
/// pair, and `PreviewCoordinator` bounds how many run at once. Progress
/// lands in `progress.json`; success installs the bundle + sidecar;
/// failure writes `error.json` for `GET /preview-bundle` to report.
fn start_preview_build(
    state: &AppState,
    keys: PreviewKeys,
    score_path: std::path::PathBuf,
    recording_path: std::path::PathBuf,
    ink_url: String,
    line_url: String,
) {
    let Some(claim) = state.preview_jobs.claim(&keys.cache_key) else {
        return;
    };
    let state = state.clone();
    tokio::spawn(async move {
        let _claim = claim;
        let _permit = state.preview_jobs.acquire_slot().await;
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
    });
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
    );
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
    if !state.preview_jobs.is_in_flight(&keys.cache_key) {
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
        );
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

            tokio::time::sleep(std::time::Duration::from_millis(750)).await;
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
