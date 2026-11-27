//! The Scoreline web API (axum). Surface:
//!
//! - `/health` — liveness for compose
//! - `/api/auth/{login,callback/gohighlevel,dev,logout,me}` — sessions:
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
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use sqlx::Row;
use tokio_util::io::ReaderStream;

use scoreline_core::Theme;
use scoreline_feedback::{FeedbackReport, SCHEMA_VERSION};

use scoreline_service::auth::{self, AuthContext};
use scoreline_service::error::ApiError;
use scoreline_service::models::{infer_kind, Asset, FeedbackRow, Project, Render, RenderInput};
use scoreline_service::AppState;

/// Generous cap for one uploaded file (recording videos are large).
const MAX_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB

/// Builds the API router. Accepts session cookies or `X-Api-Key`;
/// optionally serves the built frontend from `SCORELINE_STATIC_DIR`.
pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/api/auth/login", get(auth::login))
        .route("/api/auth/callback/gohighlevel", get(auth::callback))
        .route("/api/auth/dev", post(auth::dev_login))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/me", get(auth::me))
        .route("/api/projects", post(create_project).get(list_projects))
        .route(
            "/api/projects/{project_id}/assets",
            post(upload_asset).get(list_assets),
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
        .route("/api/assets/{asset_id}/file", get(download_asset))
        .route("/api/feedback", post(create_feedback).get(list_feedback))
        .route("/api/feedback/{feedback_id}", get(get_feedback))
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
        // Recordings are big; uploads buffer in full before parsing.
        .layer(axum::extract::DefaultBodyLimit::disable())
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
    let db = scoreline_service::db::connect(&config.database_url).await?;
    let storage = scoreline_service::storage::LocalStorage::new(config.data_dir.clone());
    let state = AppState {
        db,
        storage: std::sync::Arc::new(storage),
        http: reqwest::Client::new(),
        config: std::sync::Arc::new(config),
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

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let config = &state.config;
    Json(serde_json::json!({
        "ok": true,
        "service": "scoreline",
        "phase": 2,
        "auth": {
            "dev": config.auth_dev,
            "ghl": config.ghl_client_id.is_some(),
        },
    }))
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
    let row = sqlx::query_as::<_, Project>(
        "INSERT INTO projects (id, tenant_id, name) VALUES ($1, $2, $3) RETURNING *",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(ctx.tenant_id())
    .bind(body.name.trim().to_string())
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

async fn upload_asset(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(project): Path<ProjectId>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<Asset>), ApiError> {
    ensure_project(&state, ctx.tenant_id(), &project.project_id).await?;

    let mut file_bytes: Option<Vec<u8>> = None;
    let mut file_name: Option<String> = None;
    let mut kind: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| ApiError::BadRequest(format!("multipart error: {error}")))?
    {
        match field.name() {
            Some("file") => {
                file_name = field.file_name().map(str::to_owned);
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| ApiError::BadRequest(format!("upload error: {error}")))?
                    .to_vec();
                if bytes.len() as u64 > MAX_UPLOAD_BYTES {
                    return Err(ApiError::BadRequest("file too large".into()));
                }
                file_bytes = Some(bytes);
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

    let bytes = file_bytes.ok_or_else(|| ApiError::BadRequest("missing file field".into()))?;
    let file_name = file_name
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ApiError::BadRequest("missing file name".into()))?;
    let extension = std::path::Path::new(&file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("");
    let kind = kind.unwrap_or_else(|| infer_kind(extension).to_string());
    if kind != "score" && kind != "recording" {
        return Err(ApiError::BadRequest(format!("unknown asset kind: {kind}")));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let storage_key = if extension.is_empty() {
        format!("assets/{id}")
    } else {
        format!("assets/{id}.{extension}")
    };
    state
        .storage
        .put_bytes(&storage_key, &bytes)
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
    .bind(bytes.len() as i64)
    .fetch_one(&state.db)
    .await?;
    Ok((StatusCode::CREATED, Json(row)))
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
) -> Result<Response, ApiError> {
    let asset = fetch_asset_owned(&state, ctx.tenant_id(), &ids.0).await?;
    stream_file(&state, &asset.storage_key, &asset.original_name).await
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

    let score_kind = fetch_asset_kind(&state, ctx.tenant_id(), &body.score_asset_id).await?;
    if score_kind != "score" {
        return Err(ApiError::BadRequest(
            "score_asset_id must reference a PDF asset".into(),
        ));
    }
    let recording_kind =
        fetch_asset_kind(&state, ctx.tenant_id(), &body.recording_asset_id).await?;
    if recording_kind != "recording" {
        return Err(ApiError::BadRequest(
            "recording_asset_id must reference a recording asset".into(),
        ));
    }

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
    // Validate the overrides parse to real theme/band types rather than
    // storing user-supplied JSON the worker would choke on later.
    let theme_json = validate_override::<Theme>(body.theme, "theme")?;
    let band_json = validate_override::<scoreline_core::Rect>(body.band, "band")?;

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
             theme_json, band_json, start_sec, end_sec, opacity, preview)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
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
// Feedback
// ---------------------------------------------------------------------------

/// A generous ceiling for the embedded PNG (base64). A 1080p screenshot
/// is a few hundred KB; this only stops an accidental multi-megabyte
/// paste from filling the database/storage path.
const MAX_SCREENSHOT_BASE64: usize = 32 * 1024 * 1024;
const MAX_FEEDBACK_TEXT: usize = 40_000;
const FEEDBACK_STATUSES: [&str; 4] = ["open", "reviewed", "planned", "declined"];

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
    if report.description.trim().is_empty() {
        return Err(ApiError::BadRequest(
            "a feedback description is required".into(),
        ));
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

    if let Some(shot) = &report.screenshot {
        if shot.mime != "image/png" {
            return Err(ApiError::BadRequest("screenshots must be image/png".into()));
        }
        if shot.data_base64.len() > MAX_SCREENSHOT_BASE64 {
            return Err(ApiError::BadRequest("screenshot is too large".into()));
        }
        shot.decode()
            .map_err(|error| ApiError::BadRequest(format!("screenshot: {error}")))?;
    }

    let id = uuid::Uuid::new_v4().to_string();
    report.id = id.clone();
    let report_json = serde_json::to_vec_pretty(&report)
        .map_err(|error| ApiError::Internal(format!("serializing feedback: {error}")))?;
    let markdown = report.to_markdown();
    let base = format!("feedback/{id}");
    let report_key = format!("{base}/report.json");
    let markdown_key = format!("{base}/report.md");
    state
        .storage
        .put_bytes(&report_key, &report_json)
        .map_err(internal)?;
    state
        .storage
        .put_bytes(&markdown_key, markdown.as_bytes())
        .map_err(internal)?;
    let screenshot_key = match &report.screenshot {
        Some(shot) => {
            let key = format!("{base}/screenshot.png");
            let bytes = shot
                .decode()
                .map_err(|error| ApiError::BadRequest(format!("screenshot: {error}")))?;
            state.storage.put_bytes(&key, &bytes).map_err(internal)?;
            Some(key)
        }
        None => None,
    };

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
    stream_file(&state, &row.report_key, "report.json").await
}

async fn download_feedback_markdown(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<FeedbackId>,
) -> Result<Response, ApiError> {
    let row = fetch_feedback_owned(&state, ctx.tenant_id(), &ids.feedback_id).await?;
    stream_file(&state, &row.markdown_key, "report.md").await
}

async fn download_feedback_screenshot(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<FeedbackId>,
) -> Result<Response, ApiError> {
    let row = fetch_feedback_owned(&state, ctx.tenant_id(), &ids.feedback_id).await?;
    let key = row.screenshot_key.ok_or(ApiError::NotFound)?;
    stream_file(&state, &key, "screenshot.png").await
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

async fn download_output(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    Path(ids): Path<RenderIds>,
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
    stream_file(&state, &key, "annotated.mp4").await
}

async fn stream_file(
    state: &AppState,
    key: &str,
    display_name: &str,
) -> Result<Response, ApiError> {
    let path = state
        .storage
        .read_path(key)
        .map_err(|_| ApiError::NotFound)?;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| ApiError::Internal(error.to_string()))?;
    let body = axum::body::Body::from_stream(ReaderStream::new(file));
    let mut response = Response::new(body);
    let content_type = match std::path::Path::new(key)
        .extension()
        .and_then(|extension| extension.to_str())
    {
        Some("mp4") => "video/mp4",
        Some("json") => "application/json",
        Some("md") => "text/markdown; charset=utf-8",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    };
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    let disposition = format!("attachment; filename=\"{}\"", percent_encoded(display_name));
    if let Ok(value) = header::HeaderValue::from_str(&disposition) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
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

async fn fetch_asset_kind(state: &AppState, tenant_id: &str, id: &str) -> Result<String, ApiError> {
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM assets WHERE id = $1 AND tenant_id = $2")
            .bind(id)
            .bind(tenant_id)
            .fetch_optional(&state.db)
            .await?;
    kind.ok_or(ApiError::NotFound)
}

/// Wraps a non-API error as an internal one.
fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError::Internal(error.to_string())
}

/// Serializes an optional validated JSON override back to its string
/// (overrides are stored as raw JSON strings the worker reparses).
/// Rejects values that don't deserialize to the typed model.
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
