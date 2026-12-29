//! Model Context Protocol (MCP) server for Scoreline.
//!
//! Team members connect their chat bot to `POST /mcp` (Streamable HTTP,
//! JSON responses) with a tenant-scoped `slmcp_…` bearer token minted
//! from the web UI. The server exposes the project/asset catalog, full
//! export submission, render status/polling, GHL delivery + retry and
//! time-limited output links. Every query and mutation is scoped to the
//! token's tenant through [`AuthContext`].

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Map, Value};
use sqlx::FromRow;

use crate::auth::{self, AuthContext};
use crate::error::ApiError;
use crate::ghl;
use crate::models::{
    Asset, Project, Render, RenderInput, KIND_BACKGROUND, KIND_RECORDING, KIND_SCORE,
};
use crate::ops;
use crate::AppState;

/// Protocol revisions we understand. The server echoes the client's
/// requested revision when it is in this list, otherwise it answers with
/// the newest revision it supports.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
const SERVER_NAME: &str = "scoreline";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_OUTPUT_LINK_TTL_SECS: i64 = 24 * 60 * 60;
const MAX_OUTPUT_LINK_TTL_SECS: i64 = 30 * 24 * 60 * 60;

/// Instruction block shown to MCP clients after initialization.
const INSTRUCTIONS: &str = "Scoreline turns a sheet-music PDF plus an artist recording into an annotated video. \
Workflow: use list_projects and get_project to find project, score and recording asset IDs; \
use create_export to queue a full-quality export (it returns immediately with a render id; \
poll get_render until status is completed, failed or cancelled — renders usually take minutes, so do not resubmit); \
use get_render_output_link to get a temporary playback/download link for a finished video. \
For GoHighLevel delivery, call get_ghl_social_accounts first (expired accounts cannot publish), then pass ghl.upload_media \
and/or ghl.social_post to create_export. A social post's schedule_at must be an RFC 3339 timestamp at least 60 seconds in the future. \
create_export always renders the full video; quick drafts are only available in the web workspace. \
Report only statuses, IDs and errors returned by the tools.";

// ---------------------------------------------------------------------------
// HTTP transport
// ---------------------------------------------------------------------------

/// `POST /mcp` — the Streamable HTTP JSON-RPC endpoint.
pub async fn http_post(
    State(state): State<AppState>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let base_url = public_base_url(&state, &headers, &uri);
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            return rpc_http_response(
                vec![jsonrpc_error(
                    Value::Null,
                    -32700,
                    &format!("Parse error: {error}"),
                )],
                false,
                &headers,
            );
        }
    };
    let is_batch = parsed.is_array();
    let messages = match parsed {
        Value::Array(items) => {
            if items.is_empty() {
                return rpc_http_response(
                    vec![jsonrpc_error(
                        Value::Null,
                        -32600,
                        "Invalid Request: empty batch",
                    )],
                    true,
                    &headers,
                );
            }
            items
        }
        other => vec![other],
    };
    let mut responses = Vec::new();
    for message in &messages {
        if let Some(response) = handle_message(&state, &ctx, &base_url, message).await {
            responses.push(response);
        }
    }
    rpc_http_response(responses, is_batch, &headers)
}

/// `GET /mcp` — this stateless server does not open a server-initiated
/// SSE stream, so the Streamable HTTP spec's 405 fallback applies.
pub async fn http_get() -> Response {
    let mut response = StatusCode::METHOD_NOT_ALLOWED.into_response();
    response.headers_mut().insert(
        header::ALLOW,
        header::HeaderValue::from_static("POST, DELETE"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

/// `DELETE /mcp` — stateless: no session to terminate.
pub async fn http_delete() -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn rpc_http_response(responses: Vec<Value>, is_batch: bool, headers: &HeaderMap) -> Response {
    if responses.is_empty() {
        // JSON-RPC notifications (no `id`) succeed with an empty 202.
        return StatusCode::ACCEPTED.into_response();
    }
    let accepts_json = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.contains("application/json") || value.contains("*/*"))
        .unwrap_or(true);
    let wants_sse = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"));
    if wants_sse && !accepts_json {
        let mut body = String::new();
        for response in &responses {
            if let Ok(text) = serde_json::to_string(response) {
                body.push_str("event: message\ndata: ");
                body.push_str(&text);
                body.push_str("\n\n");
            }
        }
        let mut response = Response::new(axum::body::Body::from(body));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/event-stream"),
        );
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        return response;
    }
    let payload = if is_batch {
        Value::Array(responses)
    } else {
        responses.into_iter().next().unwrap_or(Value::Null)
    };
    let mut response = Json(payload).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn public_base_url(state: &AppState, headers: &HeaderMap, uri: &Uri) -> String {
    let header_value = |name: header::HeaderName| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(',').next().unwrap_or(value).trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let host = header_value(header::HeaderName::from_static("x-forwarded-host"))
        .or_else(|| header_value(header::HOST))
        .or_else(|| uri.authority().map(|authority| authority.to_string()));
    let proto = header_value(header::HeaderName::from_static("x-forwarded-proto"))
        .or_else(|| uri.scheme_str().map(str::to_string))
        .unwrap_or_else(|| {
            let local = host.as_deref().is_some_and(|host| {
                host.starts_with("localhost")
                    || host.starts_with("127.0.0.1")
                    || host.starts_with("[::1]")
            });
            if local {
                "http".into()
            } else {
                "https".into()
            }
        });
    match host {
        Some(host) => format!("{}://{}", proto.trim_end_matches("://"), host),
        None => state.config.app_url.trim_end_matches('/').to_string(),
    }
}

// ---------------------------------------------------------------------------
// JSON-RPC dispatch
// ---------------------------------------------------------------------------

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

async fn handle_message(
    state: &AppState,
    ctx: &AuthContext,
    base_url: &str,
    message: &Value,
) -> Option<Value> {
    let Some(object) = message.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: expected a JSON object",
        ));
    };
    let id = object.get("id").cloned();
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    if !object.contains_key("method") || method.is_empty() {
        return id.map(|id| jsonrpc_error(id, -32600, "Invalid Request: missing method"));
    }
    // Notifications (no `id`) never get a response, even for unknown
    // methods like `notifications/cancelled`.
    let Some(id) = id else {
        return None;
    };
    let response = match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let protocol_version = SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .copied()
                .find(|version| *version == requested)
                .unwrap_or(LATEST_PROTOCOL_VERSION);
            jsonrpc_result(
                id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
                    "instructions": INSTRUCTIONS
                }),
            )
        }
        "ping" => jsonrpc_result(id, json!({})),
        "logging/setLevel" => jsonrpc_result(id, json!({})),
        "resources/list" => jsonrpc_result(id, json!({ "resources": [] })),
        "prompts/list" => jsonrpc_result(id, json!({ "prompts": [] })),
        "tools/list" => jsonrpc_result(id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(jsonrpc_error(
                    id,
                    -32602,
                    "Invalid params: tools/call requires a tool name",
                ));
            };
            if !is_known_tool(name) {
                return Some(jsonrpc_error(id, -32602, &format!("Unknown tool: {name}")));
            }
            let arguments = match params.get("arguments") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(map)) => map.clone(),
                Some(_) => {
                    return Some(jsonrpc_error(
                        id,
                        -32602,
                        "Invalid params: tool arguments must be an object",
                    ));
                }
            };
            let result = match dispatch_tool(state, ctx, base_url, name, &arguments).await {
                Ok(value) => tool_ok(value),
                Err(message) => tool_error(&message),
            };
            jsonrpc_result(id, result)
        }
        _ => jsonrpc_error(id, -32601, &format!("Method not found: {method}")),
    };
    Some(response)
}

// ---------------------------------------------------------------------------
// Tool schemas
// ---------------------------------------------------------------------------

fn rect_schema(description: &str) -> Value {
    json!({
        "type": "object",
        "description": description,
        "properties": {
            "x": { "type": "number", "minimum": 0, "maximum": 1 },
            "y": { "type": "number", "minimum": 0, "maximum": 1 },
            "width": { "type": "number", "exclusiveMinimum": 0, "maximum": 1 },
            "height": { "type": "number", "exclusiveMinimum": 0, "maximum": 1 }
        },
        "required": ["x", "y", "width", "height"],
        "additionalProperties": false
    })
}

fn create_export_tool() -> Value {
    let ghl_schema = json!({
        "type": "object",
        "description": "Optional GoHighLevel delivery performed after the export finishes",
        "properties": {
            "upload_media": { "type": "boolean", "default": false, "description": "Upload the finished MP4 to the GHL Media Library" },
            "social_post": {
                "type": "object",
                "description": "Schedule a GHL Social Planner post using the uploaded video (implies Media Library upload)",
                "properties": {
                    "account_ids": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 50, "description": "GHL Social Planner account IDs from get_ghl_social_accounts" },
                    "caption": { "type": "string", "description": "Post caption (may be empty)" },
                    "schedule_at": { "type": "string", "description": "RFC 3339 publish time at least 60 seconds in the future, e.g. 2026-12-22T15:30:00Z" },
                    "post_type": { "type": "string", "enum": ["post", "reel"], "default": "post" }
                },
                "required": ["account_ids", "schedule_at"],
                "additionalProperties": false
            }
        },
        "additionalProperties": false
    });
    let keyframes_schema = json!({
        "type": "array",
        "description": "Optional moving crop keyframes in recording seconds, sorted by strictly increasing time; each replaces the static crop over time",
        "items": {
            "type": "object",
            "properties": {
                "time": { "type": "number", "minimum": 0 },
                "x": { "type": "number", "minimum": 0, "maximum": 1 },
                "y": { "type": "number", "minimum": 0, "maximum": 1 },
                "width": { "type": "number", "exclusiveMinimum": 0, "maximum": 1 },
                "height": { "type": "number", "exclusiveMinimum": 0, "maximum": 1 }
            },
            "required": ["time", "x", "y", "width", "height"],
            "additionalProperties": false
        }
    });
    let mut properties = Map::new();
    let base_properties = json!({
        "project_id": { "type": "string" },
        "score_asset_id": { "type": "string", "description": "Asset ID of kind 'score' in this project" },
        "recording_asset_id": { "type": "string", "description": "Asset ID of kind 'recording' in this project" },
        "style": { "type": "string", "enum": ["sheet", "falling"], "default": "sheet", "description": "sheet = scrolling printed notation; falling = falling notes" },
        "falling_style": { "type": "string", "enum": ["classic", "neon", "minimal", "rousseau"], "default": "classic", "description": "classic, neon, minimal, or rousseau (transparent stage over the video, tall glossy keys, rounded bars, selected track/hand colors with white-hot cores and sparks)" },
        "start_sec": { "type": "number", "minimum": 0, "description": "Clip start in recording seconds; must be paired with end_sec (omit both for the full recording)" },
        "end_sec": { "type": "number", "minimum": 0, "description": "Clip end in recording seconds; must be paired with start_sec" },
        "opacity": { "type": "number", "minimum": 0, "maximum": 1, "description": "Overlay opacity (default theme value when omitted)" },
        "background_asset_id": { "type": "string", "description": "Optional background asset ID (image or video) from this project" },
        "theme": { "type": "object", "description": "Optional theme override object: {active_color, highlight_effect, grid_color, show_line, paper_color, paper_opacity, ink_color, edge_fade, smoke, note_colors}. Omit for defaults." },
        "band": rect_schema("Optional normalized sheet-scroll band rectangle (x, y, width, height in 0..1)"),
        "output_width": { "type": "integer", "minimum": 2, "maximum": 8192, "description": "Output frame width in px; pair with output_height" },
        "output_height": { "type": "integer", "minimum": 2, "maximum": 8192, "description": "Output frame height in px; pair with output_width" },
        "crop": rect_schema("Optional static normalized crop of the recording frame (0..1); use for aspect-ratio framing"),
        "timeout_sec": { "type": "number", "minimum": 0, "maximum": 86400, "description": "Teaser: seconds from video start after which the visualization fades out to the promo card" },
        "timeout_text": { "type": "string", "maxLength": 2000, "description": "Promo text shown after timeout_sec (newlines separate paragraphs)" },
        "timeout_text_scale": { "type": "number", "minimum": 0.25, "maximum": 4, "description": "Promo text size multiplier (default 1)" },
        "timeout_text_style": { "type": "string", "enum": ["bold", "regular", "italic", "bold-italic"], "default": "bold" },
        "timeout_text_color": { "type": "string", "description": "Promo text color like #FFFFFF" },
        "timeout_text_x": { "type": "number", "minimum": 0, "maximum": 1, "description": "Promo card horizontal centre (0..1, default 0.5)" },
        "timeout_text_y": { "type": "number", "minimum": 0, "maximum": 1, "description": "Promo card vertical centre (0..1, default 0.5)" }
    });
    if let Some(map) = base_properties.as_object() {
        for (key, value) in map {
            properties.insert(key.clone(), value.clone());
        }
    }
    properties.insert("crop_keyframes".into(), keyframes_schema);
    properties.insert("ghl".into(), ghl_schema);
    json!({
        "name": "create_export",
        "description": "Queue a full-quality Scoreline export from a project's score PDF + recording. Returns immediately with a queued render; poll get_render until terminal (rendering usually takes minutes). Supports clip window, sheet/falling styles, background, crop frame/keyframes, teaser timeout promo card, output dimensions, and optional GoHighLevel Media Library upload / scheduled Social Planner post. Call get_project first for asset IDs and get_ghl_social_accounts before scheduling social posts. Never use this for quick drafts.",
        "inputSchema": {
            "type": "object",
            "properties": Value::Object(properties),
            "required": ["project_id", "score_asset_id", "recording_asset_id"],
            "additionalProperties": false
        }
    })
}

fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "list_projects",
            "description": "List Scoreline projects in this workspace with IDs, names, asset/render counts and web workspace links. Start here when the user names a project.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "get_project",
            "description": "Get one Scoreline project with its uploaded assets (score PDFs, recordings, background images/videos) and recent render/export jobs. Use the asset IDs from here when calling create_export. Returns workspace_url for the interactive editor where files are uploaded/cropped.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Project ID from list_projects" }
                },
                "required": ["project_id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "create_project",
            "description": "Create a new empty Scoreline project. Upload the score PDF and recording in the web workspace (workspace_url) before exporting.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "minLength": 1, "maxLength": 200, "description": "Project name" }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_renders",
            "description": "List export/render jobs for a project, newest first, with status and GoHighLevel delivery state. Quick draft previews are hidden unless include_previews is true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "include_previews": { "type": "boolean", "default": false, "description": "Include low-res quick draft previews" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 }
                },
                "required": ["project_id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "get_render",
            "description": "Get the current status, progress, errors, GoHighLevel delivery results and (when completed) a temporary output link for one export. Poll this after create_export until status is completed, failed or cancelled.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "render_id": { "type": "string", "description": "Render/export ID returned by create_export or list_renders" }
                },
                "required": ["project_id", "render_id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        }),
        create_export_tool(),
        json!({
            "name": "cancel_render",
            "description": "Cancel a queued or running export. Queued renders cancel immediately; running renders stop at the next phase boundary.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "render_id": { "type": "string" }
                },
                "required": ["project_id", "render_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "retry_ghl_delivery",
            "description": "Retry failed GoHighLevel delivery for a completed export without re-rendering. Reuses an already uploaded Media Library video. If a scheduled social post's original publish time has passed, pass a new schedule_at at least 60 seconds in the future.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "render_id": { "type": "string" },
                    "schedule_at": { "type": "string", "description": "Optional new RFC 3339 publish time for a failed/rescheduled social post" }
                },
                "required": ["project_id", "render_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_render_output_link",
            "description": "Create a temporary signed link to play or download the finished MP4 of a completed export. Anyone with the link can view it until it expires.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "render_id": { "type": "string" },
                    "expires_in_seconds": { "type": "integer", "minimum": 60, "maximum": 2592000, "default": 86400, "description": "Link lifetime in seconds (default 24 hours, max 30 days)" }
                },
                "required": ["project_id", "render_id"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "get_ghl_social_accounts",
            "description": "List the GoHighLevel Social Planner accounts connected to this workspace, including whether each is expired. Expired accounts cannot publish scheduled posts; the user must reconnect them in GHL.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        }),
    ]
}

fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "list_projects"
            | "get_project"
            | "create_project"
            | "list_renders"
            | "get_render"
            | "create_export"
            | "cancel_render"
            | "retry_ghl_delivery"
            | "get_render_output_link"
            | "get_ghl_social_accounts"
    )
}

// ---------------------------------------------------------------------------
// Tool implementations
// ---------------------------------------------------------------------------

async fn dispatch_tool(
    state: &AppState,
    ctx: &AuthContext,
    base_url: &str,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    match name {
        "list_projects" => tool_list_projects(state, ctx, base_url).await,
        "get_project" => {
            let project_id = required_string(args, "project_id")?;
            tool_get_project(state, ctx, base_url, &project_id).await
        }
        "create_project" => {
            let name = required_string(args, "name")?;
            let project = ops::create_project(state, ctx, &name)
                .await
                .map_err(api_error)?;
            Ok(json!({
                "project": project_value(&project, base_url),
                "workspace_url": workspace_url(base_url, &project.id),
                "next_step": "Upload a score PDF and a recording in the web workspace, then use get_project to read their asset IDs."
            }))
        }
        "list_renders" => tool_list_renders(state, ctx, base_url, args).await,
        "get_render" => {
            let project_id = required_string(args, "project_id")?;
            let render_id = required_string(args, "render_id")?;
            tool_get_render(state, ctx, base_url, &project_id, &render_id).await
        }
        "create_export" => {
            let project_id = required_string(args, "project_id")?;
            tool_create_export(state, ctx, base_url, &project_id, args).await
        }
        "cancel_render" => {
            let project_id = required_string(args, "project_id")?;
            let render_id = required_string(args, "render_id")?;
            let render = ops::cancel_render(state, ctx.tenant_id(), &project_id, &render_id)
                .await
                .map_err(api_error)?;
            Ok(json!({
                "render": render_value(&render),
                "workspace_url": workspace_url(base_url, &project_id)
            }))
        }
        "retry_ghl_delivery" => {
            let project_id = required_string(args, "project_id")?;
            let render_id = required_string(args, "render_id")?;
            let schedule_at = match args.get("schedule_at") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.clone()),
                Some(_) => return Err("schedule_at must be an RFC 3339 string".into()),
            };
            let render = ops::retry_ghl_delivery(state, ctx, &project_id, &render_id, schedule_at)
                .await
                .map_err(api_error)?;
            Ok(json!({
                "render": render_value(&render),
                "workspace_url": workspace_url(base_url, &project_id)
            }))
        }
        "get_render_output_link" => {
            let project_id = required_string(args, "project_id")?;
            let render_id = required_string(args, "render_id")?;
            let ttl = optional_integer(args, "expires_in_seconds")?
                .unwrap_or(DEFAULT_OUTPUT_LINK_TTL_SECS)
                .clamp(60, MAX_OUTPUT_LINK_TTL_SECS);
            let render = ops::get_render(state, ctx.tenant_id(), &project_id, &render_id)
                .await
                .map_err(api_error)?;
            output_link(state, &render, base_url, ttl)
        }
        "get_ghl_social_accounts" => {
            let directory = ghl::social_accounts_directory(state, ctx.tenant_id()).await;
            let any_expired = directory.accounts.iter().any(|account| account.is_expired);
            let active_account_count = directory
                .accounts
                .iter()
                .filter(|account| !account.is_expired)
                .count();
            let note = if !directory.connected {
                "This workspace is not connected to GoHighLevel. Sign in with GoHighLevel in the web app first."
            } else if let Some(error) = directory.error.as_deref() {
                if directory.reconnect_required {
                    "The GoHighLevel connection needs to be reconnected in the web app before delivery or account listing works."
                } else {
                    // The error is surfaced verbatim; the note just keeps it visible.
                    error
                }
            } else if any_expired && active_account_count == 0 {
                "All connected Social Planner accounts are expired. The user must reconnect them in GoHighLevel before scheduled posts can publish."
            } else if any_expired {
                "Some Social Planner accounts are expired and cannot publish; choose only active account IDs."
            } else {
                "All connected Social Planner accounts are active."
            };
            let mut value = serde_json::to_value(&directory)
                .map_err(|error| format!("serializing social accounts: {error}"))?;
            if let Some(object) = value.as_object_mut() {
                object.insert("any_expired".into(), json!(any_expired));
                object.insert("active_account_count".into(), json!(active_account_count));
                object.insert("note".into(), json!(note));
            }
            Ok(value)
        }
        _ => Err(format!("Unknown tool: {name}")),
    }
}

#[derive(FromRow)]
struct ProjectRow {
    id: String,
    tenant_id: String,
    name: String,
    created_at: DateTime<Utc>,
}

fn project_value(project: &Project, base_url: &str) -> Value {
    json!({
        "id": project.id,
        "tenant_id": project.tenant_id,
        "name": project.name,
        "created_at": project.created_at,
        "workspace_url": workspace_url(base_url, &project.id)
    })
}

fn workspace_url(base_url: &str, project_id: &str) -> String {
    format!("{base_url}/?project={project_id}")
}

fn api_error(error: ApiError) -> String {
    match error {
        ApiError::NotFound => "not found (check the project, asset or render ID and that it belongs to this workspace)".into(),
        ApiError::Unauthorized => "unauthorized".into(),
        ApiError::Forbidden(message)
        | ApiError::BadRequest(message)
        | ApiError::Conflict(message)
        | ApiError::TooManyRequests(message)
        | ApiError::Internal(message) => message,
    }
}

fn required_string(args: &Map<String, Value>, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{key} is required and must be a non-empty string"))
}

fn optional_integer(args: &Map<String, Value>, key: &str) -> Result<Option<i64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be an integer")),
        Some(_) => Err(format!("{key} must be an integer")),
    }
}

fn asset_value(asset: &Asset) -> Value {
    json!({
        "id": asset.id,
        "kind": asset.kind,
        "original_name": asset.original_name,
        "size_bytes": asset.size_bytes,
        "created_at": asset.created_at
    })
}

fn render_value(render: &Render) -> Value {
    let progress = render
        .progress_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or(Value::Null);
    let social_account_ids = render
        .ghl_social_account_ids_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or(Value::Null);
    json!({
        "id": render.id,
        "project_id": render.project_id,
        "status": render.status,
        "preview": render.preview,
        "style": render.style,
        "falling_style": render.falling_style,
        "score_asset_id": render.score_asset_id,
        "recording_asset_id": render.recording_asset_id,
        "start_sec": render.start_sec,
        "end_sec": render.end_sec,
        "opacity": render.opacity,
        "output_width": render.output_width,
        "output_height": render.output_height,
        "background_asset_id": render.background_asset_id,
        "timeout_sec": render.timeout_sec,
        "progress": progress,
        "error": render.error,
        "output_available": render.status == "completed" && render.result_key.is_some(),
        "ghl": {
            "requested": render.ghl_delivery_status != "none",
            "upload_media": render.ghl_upload_media,
            "delivery_status": render.ghl_delivery_status,
            "delivery_error": render.ghl_delivery_error,
            "media_status": render.ghl_media_status,
            "media_file_id": render.ghl_media_file_id,
            "media_url": render.ghl_media_url,
            "media_error": render.ghl_media_error,
            "social_status": render.ghl_social_status,
            "social_post_id": render.ghl_social_post_id,
            "social_error": render.ghl_social_error,
            "social_account_ids": social_account_ids,
            "social_caption": render.ghl_social_caption,
            "social_schedule_at": render.ghl_social_schedule_at,
            "social_post_type": render.ghl_social_post_type
        },
        "created_at": render.created_at,
        "updated_at": render.updated_at
    })
}

async fn tool_list_projects(
    state: &AppState,
    ctx: &AuthContext,
    base_url: &str,
) -> Result<Value, String> {
    #[derive(FromRow)]
    struct Row {
        id: String,
        tenant_id: String,
        name: String,
        created_at: DateTime<Utc>,
        asset_count: i64,
        render_count: i64,
    }
    let rows = sqlx::query_as::<_, Row>(
        "SELECT p.id, p.tenant_id, p.name, p.created_at,
                (SELECT count(*) FROM assets a WHERE a.project_id = p.id) AS asset_count,
                (SELECT count(*) FROM renders r WHERE r.project_id = p.id) AS render_count
           FROM projects p
          WHERE p.tenant_id = $1
          ORDER BY p.created_at DESC",
    )
    .bind(ctx.tenant_id())
    .fetch_all(&state.db)
    .await
    .map_err(|error| api_error(error.into()))?;
    let projects: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "tenant_id": row.tenant_id,
                "name": row.name,
                "created_at": row.created_at,
                "asset_count": row.asset_count,
                "render_count": row.render_count,
                "workspace_url": workspace_url(base_url, &row.id)
            })
        })
        .collect();
    Ok(json!({ "count": projects.len(), "projects": projects }))
}

async fn tool_get_project(
    state: &AppState,
    ctx: &AuthContext,
    base_url: &str,
    project_id: &str,
) -> Result<Value, String> {
    let tenant_id = ctx.tenant_id();
    ops::ensure_project(state, tenant_id, project_id)
        .await
        .map_err(api_error)?;
    let project = sqlx::query_as::<_, ProjectRow>(
        "SELECT id, tenant_id, name, created_at FROM projects WHERE id = $1 AND tenant_id = $2",
    )
    .bind(project_id)
    .bind(tenant_id)
    .fetch_one(&state.db)
    .await
    .map_err(|error| api_error(error.into()))?;
    let assets = ops::list_assets(state, tenant_id, project_id)
        .await
        .map_err(api_error)?;
    let renders = ops::list_renders(state, tenant_id, project_id)
        .await
        .map_err(api_error)?;
    let scores = assets.iter().filter(|a| a.kind == KIND_SCORE).count();
    let recordings = assets.iter().filter(|a| a.kind == KIND_RECORDING).count();
    let backgrounds = assets.iter().filter(|a| a.kind == KIND_BACKGROUND).count();
    let recent: Vec<Value> = renders.iter().take(10).map(render_value).collect();
    let project = Project {
        id: project.id,
        tenant_id: project.tenant_id,
        name: project.name,
        created_at: project.created_at,
    };
    Ok(json!({
        "project": project_value(&project, base_url),
        "assets": assets.iter().map(asset_value).collect::<Vec<_>>(),
        "asset_counts": { "score": scores, "recording": recordings, "background": backgrounds },
        "render_count": renders.len(),
        "recent_renders": recent,
        "workspace_url": workspace_url(base_url, project_id),
        "hint": "Use a score asset ID and a recording asset ID with create_export. Upload new files in the web workspace."
    }))
}

async fn tool_list_renders(
    state: &AppState,
    ctx: &AuthContext,
    base_url: &str,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let project_id = required_string(args, "project_id")?;
    let include_previews = args
        .get("include_previews")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = optional_integer(args, "limit")?.unwrap_or(20).clamp(1, 100);
    ops::ensure_project(state, ctx.tenant_id(), &project_id)
        .await
        .map_err(api_error)?;
    let rows = sqlx::query_as::<_, Render>(
        "SELECT * FROM renders
          WHERE project_id = $1 AND tenant_id = $2 AND ($3 OR preview = FALSE)
          ORDER BY created_at DESC
          LIMIT $4",
    )
    .bind(&project_id)
    .bind(ctx.tenant_id())
    .bind(include_previews)
    .bind(limit)
    .fetch_all(&state.db)
    .await
    .map_err(|error| api_error(error.into()))?;
    Ok(json!({
        "project_id": project_id,
        "count": rows.len(),
        "renders": rows.iter().map(render_value).collect::<Vec<_>>(),
        "workspace_url": workspace_url(base_url, &project_id)
    }))
}

async fn tool_get_render(
    state: &AppState,
    ctx: &AuthContext,
    base_url: &str,
    project_id: &str,
    render_id: &str,
) -> Result<Value, String> {
    let render = ops::get_render(state, ctx.tenant_id(), project_id, render_id)
        .await
        .map_err(api_error)?;
    let mut value = render_value(&render);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "workspace_url".into(),
            json!(workspace_url(base_url, project_id)),
        );
        if render.status == "completed" && render.result_key.is_some() {
            if let Ok(link) = output_link(state, &render, base_url, DEFAULT_OUTPUT_LINK_TTL_SECS) {
                if let Some(link_object) = link.as_object() {
                    object.insert(
                        "output_url".into(),
                        link_object.get("url").cloned().unwrap_or(Value::Null),
                    );
                    object.insert(
                        "output_download_url".into(),
                        link_object
                            .get("download_url")
                            .cloned()
                            .unwrap_or(Value::Null),
                    );
                    object.insert(
                        "output_url_expires_at".into(),
                        link_object
                            .get("expires_at")
                            .cloned()
                            .unwrap_or(Value::Null),
                    );
                }
            }
        }
    }
    Ok(value)
}

fn output_link(
    state: &AppState,
    render: &Render,
    base_url: &str,
    ttl_secs: i64,
) -> Result<Value, String> {
    if render.status != "completed" || render.result_key.is_none() {
        return Err(format!(
            "render {} is not completed yet (status: {}); wait for status 'completed' before requesting an output link",
            render.id, render.status
        ));
    }
    let ttl = ttl_secs.clamp(60, MAX_OUTPUT_LINK_TTL_SECS);
    let token = auth::issue_output_share(
        &state.config.session_secret,
        &render.tenant_id,
        &render.project_id,
        &render.id,
        ttl,
    )
    .map_err(api_error)?;
    let expires_at = Utc::now() + TimeDelta::seconds(ttl);
    Ok(json!({
        "project_id": render.project_id,
        "render_id": render.id,
        "url": format!("{base_url}/api/share/render-output?token={token}"),
        "download_url": format!("{base_url}/api/share/render-output?token={token}&download=1"),
        "expires_at": expires_at.to_rfc3339(),
        "expires_in_seconds": ttl
    }))
}

async fn tool_create_export(
    state: &AppState,
    ctx: &AuthContext,
    base_url: &str,
    project_id: &str,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    if args
        .get("preview")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(
            "create_export always creates a full-quality export; quick drafts are only available in the web workspace".into(),
        );
    }
    const EXPORT_OPTIONS: &[&str] = &[
        "project_id",
        "score_asset_id",
        "recording_asset_id",
        "style",
        "falling_style",
        "start_sec",
        "end_sec",
        "opacity",
        "background_asset_id",
        "theme",
        "band",
        "output_width",
        "output_height",
        "crop",
        "crop_keyframes",
        "timeout_sec",
        "timeout_text",
        "timeout_text_scale",
        "timeout_text_style",
        "timeout_text_color",
        "timeout_text_x",
        "timeout_text_y",
        "ghl",
    ];
    for key in args.keys() {
        if !EXPORT_OPTIONS.contains(&key.as_str()) {
            return Err(format!(
                "unknown create_export option '{key}'; see the create_export tool schema for supported options"
            ));
        }
    }
    let mut input = Map::new();
    for (key, value) in args {
        if key == "project_id" || key == "preview" {
            continue;
        }
        input.insert(key.clone(), value.clone());
    }
    // MCP-created exports are always full-quality.
    input.insert("preview".into(), json!(false));
    let body: RenderInput = serde_json::from_value(Value::Object(input))
        .map_err(|error| format!("invalid export options: {error}"))?;
    let render = ops::create_render(state, ctx, project_id, body)
        .await
        .map_err(api_error)?;
    Ok(json!({
        "render_id": render.id,
        "status": render.status,
        "render": render_value(&render),
        "workspace_url": workspace_url(base_url, project_id),
        "next_step": format!(
            "Poll get_render with project_id='{project_id}' and render_id='{}' until status is completed, failed or cancelled. Rendering takes minutes; do not submit a duplicate export.",
            render.id
        )
    }))
}

// ---------------------------------------------------------------------------
// Tool results
// ---------------------------------------------------------------------------

fn tool_ok(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": value,
        "isError": false
    })
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": format!("Error: {message}") }],
        "isError": true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_version_is_negotiated() {
        for version in SUPPORTED_PROTOCOL_VERSIONS {
            assert!(SUPPORTED_PROTOCOL_VERSIONS.contains(version));
        }
        let latest = SUPPORTED_PROTOCOL_VERSIONS.iter().max().copied().unwrap();
        assert_eq!(latest, LATEST_PROTOCOL_VERSION);
    }

    #[test]
    fn tool_names_are_unique_and_known() {
        let defs = tool_definitions();
        let mut names = std::collections::HashSet::new();
        for def in &defs {
            let name = def["name"].as_str().expect("tool name");
            assert!(names.insert(name.to_string()), "duplicate tool {name}");
            assert!(
                is_known_tool(name),
                "definition not in is_known_tool: {name}"
            );
            assert_eq!(def["inputSchema"]["type"], "object");
        }
        assert_eq!(names.len(), defs.len());
        assert!(names.contains("create_export"));
        assert!(names.contains("get_render"));
        assert!(names.contains("get_ghl_social_accounts"));
    }

    #[test]
    fn required_string_trims_and_rejects_empty() {
        let mut args = Map::new();
        assert!(required_string(&args, "project_id").is_err());
        args.insert("project_id".into(), json!("   "));
        assert!(required_string(&args, "project_id").is_err());
        args.insert("project_id".into(), json!("  abc  "));
        assert_eq!(required_string(&args, "project_id").unwrap(), "abc");
    }

    #[test]
    fn render_value_exposes_ghl_delivery_state() {
        let render = Render {
            id: "r1".into(),
            tenant_id: "t1".into(),
            project_id: "p1".into(),
            score_asset_id: "s1".into(),
            recording_asset_id: "a1".into(),
            style: "sheet".into(),
            theme_json: None,
            band_json: None,
            start_sec: None,
            end_sec: None,
            opacity: None,
            output_width: None,
            output_height: None,
            crop_json: None,
            crop_keyframes_json: None,
            background_asset_id: None,
            falling_style: "classic".into(),
            timeout_sec: None,
            timeout_text: None,
            timeout_text_scale: 1.0,
            timeout_text_style: "bold".into(),
            timeout_text_color: "#FFFFFF".into(),
            timeout_text_x: 0.5,
            timeout_text_y: 0.5,
            preview: false,
            allow_unreliable_alignment: false,
            ghl_upload_media: true,
            ghl_social_account_ids_json: Some("[\"acct-1\"]".into()),
            ghl_social_caption: Some("Hello".into()),
            ghl_social_schedule_at: None,
            ghl_social_post_type: "post".into(),
            ghl_user_id: None,
            ghl_delivery_status: "completed".into(),
            ghl_delivery_error: None,
            ghl_media_status: "uploaded".into(),
            ghl_media_file_id: Some("file-1".into()),
            ghl_media_url: Some("https://example.test/video.mp4".into()),
            ghl_media_error: None,
            ghl_social_status: "scheduled".into(),
            ghl_social_post_id: Some("post-1".into()),
            ghl_social_error: None,
            ghl_delivery_updated_at: None,
            status: "completed".into(),
            progress_json: Some("{\"ComposeStarted\":null}".into()),
            error: None,
            result_key: Some("outputs/r1.mp4".into()),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let value = render_value(&render);
        assert_eq!(value["ghl"]["requested"], true);
        assert_eq!(value["ghl"]["social_account_ids"][0], "acct-1");
        assert_eq!(value["output_available"], true);
        assert_eq!(value["progress"]["ComposeStarted"], Value::Null);
    }
}
