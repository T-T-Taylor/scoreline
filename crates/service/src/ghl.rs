//! GoHighLevel delivery for finished renders.
//!
//! Two optional post-export actions for a tenant connected through GHL
//! OAuth:
//! 1. upload the rendered MP4 to the tenant's GHL Media Library
//!    (`POST /medias/upload-file`), and
//! 2. create a scheduled post in GHL Social Planner
//!    (`POST /social-media-posting/{locationId}/posts`) that uses the
//!    uploaded video.
//!
//! The render worker performs delivery after encoding and before marking
//! the render completed, so the live SSE stream reaches the client with
//! the final delivery outcome. Delivery failures never discard the
//! rendered video: the render still completes and the failure is stored
//! alongside it so it can be retried from the Renders panel.
//!
//! Tenant OAuth access tokens are refreshed here (with a row lock) when
//! they are near expiry or rejected, because deliveries can happen long
//! after sign-in.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, PgPool};

use crate::models::{
    GhlDeliveryInput, GhlDeliveryPlan, Render, Tenant, GHL_DELIVERY_COMPLETED, GHL_DELIVERY_FAILED,
    GHL_DELIVERY_NONE, GHL_DELIVERY_SCHEDULING, GHL_DELIVERY_UPLOADING,
};
use crate::AppState;

/// `Version` header for the GHL Media Library and Social Planner APIs.
pub const GHL_API_VERSION: &str = "v3";
/// OAuth scopes needed by GHL export delivery and the media picker.
pub const SCOPE_MEDIA_READ: &str = "medias.readonly";
pub const SCOPE_MEDIA_WRITE: &str = "medias.write";
pub const SCOPE_SOCIAL_ACCOUNTS: &str = "socialplanner/account.readonly";
pub const SCOPE_SOCIAL_POST: &str = "socialplanner/post.write";

/// GHL Media Library caps uploaded video files at 500 MB.
pub const MAX_MEDIA_BYTES: u64 = 500 * 1024 * 1024;
/// Longest caption any supported Social Planner platform accepts
/// (Facebook). Shorter platform limits are applied by GHL at publish.
pub const MAX_SOCIAL_CAPTION_CHARS: usize = 63_206;
/// Upper bound on social accounts targeted by one scheduled post.
pub const MAX_SOCIAL_ACCOUNTS: usize = 50;
/// GHL rejects scheduled posts less than one minute in the future.
pub const SCHEDULE_MIN_LEAD_SECS: i64 = 60;
/// Refresh a tenant token this long before its recorded expiry.
const TOKEN_REFRESH_MARGIN_SECS: i64 = 120;
/// Per-request timeout for the (possibly large, streamed) Media Library
/// upload. The shared API/worker HTTP client keeps its short default for
/// ordinary JSON calls.
const MEDIA_UPLOAD_TIMEOUT_SECS: u64 = 1800;
/// Timeout for Social Planner post creation and account listing.
const GHL_JSON_TIMEOUT_SECS: u64 = 60;
const MAX_ERROR_CHARS: usize = 400;

// ---------------------------------------------------------------------------
// Request validation
// ---------------------------------------------------------------------------

/// Validates and normalizes the optional GoHighLevel delivery block on a
/// render request. `now` is injected for deterministic tests.
pub fn normalize_delivery_input(
    input: Option<GhlDeliveryInput>,
    preview: bool,
    now: DateTime<Utc>,
) -> Result<Option<GhlDeliveryPlan>, String> {
    let Some(input) = input else {
        return Ok(None);
    };
    let wants_social = input.social_post.is_some();
    if !input.upload_media && !wants_social {
        return Ok(None);
    }
    if preview {
        return Err(
            "GoHighLevel delivery is not available for quick drafts; export the full video instead."
                .to_string(),
        );
    }

    let mut social_account_ids = None;
    let mut social_caption = None;
    let mut social_schedule_at = None;
    let mut social_post_type = crate::models::default_ghl_post_type();

    if let Some(post) = input.social_post {
        let mut accounts = Vec::new();
        for raw in post.account_ids {
            let id = raw.trim().to_string();
            if id.is_empty() {
                return Err("Social post account ids must not be empty".to_string());
            }
            if id.chars().count() > 200 {
                return Err("Social post account ids must be at most 200 characters".to_string());
            }
            if !accounts.contains(&id) {
                accounts.push(id);
            }
        }
        if accounts.is_empty() {
            return Err(
                "Pick at least one GoHighLevel social account for the scheduled post".to_string(),
            );
        }
        if accounts.len() > MAX_SOCIAL_ACCOUNTS {
            return Err(format!(
                "A scheduled post can target at most {MAX_SOCIAL_ACCOUNTS} GoHighLevel accounts"
            ));
        }

        let caption = post.caption.trim().to_string();
        if caption.chars().count() > MAX_SOCIAL_CAPTION_CHARS {
            return Err(format!(
                "Social post caption must be at most {MAX_SOCIAL_CAPTION_CHARS} characters"
            ));
        }

        let kind = post.post_type.trim().to_ascii_lowercase();
        let kind = if kind.is_empty() {
            crate::models::default_ghl_post_type()
        } else {
            kind
        };
        if !matches!(kind.as_str(), "post" | "reel") {
            return Err(format!(
                "social post type must be 'post' or 'reel', got {kind}"
            ));
        }

        let schedule = DateTime::parse_from_rfc3339(post.schedule_at.trim())
            .map_err(|_| {
                "schedule_at must be an RFC 3339 timestamp, e.g. 2026-12-22T15:30:00Z".to_string()
            })?
            .with_timezone(&Utc);
        if schedule < now + TimeDelta::seconds(SCHEDULE_MIN_LEAD_SECS) {
            return Err("Scheduled time must be at least 1 minute in the future".to_string());
        }

        social_account_ids = Some(accounts);
        social_caption = Some(caption);
        social_schedule_at = Some(schedule);
        social_post_type = kind;
    }

    Ok(Some(GhlDeliveryPlan {
        // Social Planner posts need a GHL-hosted media URL, so scheduling
        // a post always includes the Media Library upload.
        upload_media: input.upload_media || wants_social,
        social_account_ids,
        social_caption,
        social_schedule_at,
        social_post_type,
    }))
}

/// Validates an override schedule time used when retrying a failed GHL
/// delivery whose original scheduled time has passed.
pub fn parse_retry_schedule(raw: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    let schedule = DateTime::parse_from_rfc3339(raw.trim())
        .map_err(|_| {
            "schedule_at must be an RFC 3339 timestamp, e.g. 2026-12-22T15:30:00Z".to_string()
        })?
        .with_timezone(&Utc);
    if schedule < now + TimeDelta::seconds(SCHEDULE_MIN_LEAD_SECS) {
        return Err("Scheduled time must be at least 1 minute in the future".to_string());
    }
    Ok(schedule)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum GhlError {
    NotConnected,
    Reconnect(String),
    /// 401/403 that might mean the access token expired and should be
    /// refreshed once before giving up.
    Unauthorized(String),
    /// 401/403 explicitly about missing permissions/scopes, or a stored
    /// token scope string that lacks what the operation needs. Reconnecting
    /// (after enabling the scope on the marketplace app) is required.
    Scope(String),
    Api {
        status: u16,
        message: String,
    },
    Network(String),
    Io(String),
    TooLarge(String),
    InvalidResponse(String),
    Storage(String),
    /// Refreshing an OAuth token failed (expired/revoked refresh token).
    TokenRefresh(String),
}

impl GhlError {
    pub fn needs_reconnect(&self) -> bool {
        matches!(
            self,
            Self::Reconnect(_)
                | Self::Unauthorized(_)
                | Self::Scope(_)
                | Self::NotConnected
                | Self::TokenRefresh(_)
        )
    }

    pub fn user_message(&self) -> String {
        match self {
            Self::NotConnected => {
                "Sign in with GoHighLevel to use GHL Media Library and Social Planner exports."
                    .to_string()
            }
            Self::Reconnect(detail) => detail.clone(),
            Self::Unauthorized(detail) => {
                if detail.trim().is_empty() {
                    "GoHighLevel rejected the connection. Reconnect GoHighLevel and try again."
                        .to_string()
                } else {
                    format!(
                        "GoHighLevel rejected the connection ({}). Reconnect GoHighLevel and try again.",
                        detail.trim()
                    )
                }
            }
            Self::Scope(detail) => format!(
                "GoHighLevel is missing the required permission ({}). Enable medias.readonly, medias.write, socialplanner/account.readonly and socialplanner/post.write on the Scoreline marketplace app, then reconnect GoHighLevel.",
                detail.trim()
            ),
            Self::Api { status, message } => {
                format!("GoHighLevel returned HTTP {status}: {message}")
            }
            Self::Network(message) => format!("Could not reach GoHighLevel: {message}"),
            Self::Io(message) => format!("Could not read the rendered video: {message}"),
            Self::TooLarge(message) => message.clone(),
            Self::InvalidResponse(message) => {
                format!("GoHighLevel returned an unexpected response: {message}")
            }
            Self::Storage(message) => {
                format!("Could not read the GoHighLevel connection: {message}")
            }
            Self::TokenRefresh(message) => message.clone(),
        }
    }
}

impl std::fmt::Display for GhlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for GhlError {}

// ---------------------------------------------------------------------------
// Data shapes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GhlSocialAccount {
    pub id: String,
    pub name: String,
    pub platform: String,
    /// GHL account type (`page`, `location`, `profile`, `business`, …).
    pub kind: String,
    pub is_expired: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct GhlAccountsResponse {
    /// The tenant has a stored GoHighLevel OAuth connection.
    pub connected: bool,
    /// The server has GHL OAuth credentials, so a reconnect button works.
    pub login_available: bool,
    pub accounts: Vec<GhlSocialAccount>,
    pub error: Option<String>,
    pub reconnect_required: bool,
}

/// One file in the tenant's GoHighLevel Media Library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GhlMediaFile {
    pub id: String,
    pub name: String,
    pub url: String,
    /// Byte size when GHL reports it.
    pub size_bytes: Option<u64>,
    /// MIME type or GHL media type when reported.
    pub content_type: Option<String>,
    /// ISO timestamp of the last known change, when reported.
    pub updated_at: Option<String>,
}

/// Directory of Media Library files for the import picker. Like the
/// Social Planner directory, connection/scope problems are data so the
/// UI can offer a reconnect prompt instead of a hard error.
#[derive(Debug, Clone, Serialize)]
pub struct GhlMediaResponse {
    pub connected: bool,
    pub login_available: bool,
    pub files: Vec<GhlMediaFile>,
    pub error: Option<String>,
    pub reconnect_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhlUploadedMedia {
    pub file_id: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhlCreatedPost {
    pub post_id: Option<String>,
    pub status: Option<String>,
}

// ---------------------------------------------------------------------------
// HTTP client (Media Library + Social Planner)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct GhlClient<'a> {
    http: &'a reqwest::Client,
    base: &'a str,
}

impl<'a> GhlClient<'a> {
    pub fn new(http: &'a reqwest::Client, base: &'a str) -> Self {
        Self {
            http,
            base: base.trim_end_matches('/'),
        }
    }

    /// Lists files in the tenant's Media Library.
    pub async fn list_media(
        &self,
        token: &str,
        location_id: &str,
        query: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<GhlMediaFile>, GhlError> {
        let url = format!("{}/medias/files", self.base);
        let limit = limit.clamp(1, 100).to_string();
        let offset = offset.to_string();
        let mut params: Vec<(&str, String)> = vec![
            ("altType", "location".to_string()),
            ("altId", location_id.to_string()),
            ("sortBy", "createdAt".to_string()),
            ("sortOrder", "desc".to_string()),
            ("type", "file".to_string()),
            ("limit", limit),
            ("offset", offset),
        ];
        if let Some(query) = query.map(str::trim).filter(|value| !value.is_empty()) {
            params.push(("query", query.to_string()));
        }
        let response = self
            .http
            .get(&url)
            .bearer_auth(token)
            .header("Version", GHL_API_VERSION)
            .header(reqwest::header::ACCEPT, "application/json")
            .query(&params)
            .timeout(Duration::from_secs(GHL_JSON_TIMEOUT_SECS))
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(status_error(status.as_u16(), &text));
        }
        parse_media_response(&text)
    }

    /// Lists connected Social Planner accounts for a location.
    pub async fn list_accounts(
        &self,
        token: &str,
        location_id: &str,
    ) -> Result<Vec<GhlSocialAccount>, GhlError> {
        let url = format!(
            "{}/social-media-posting/{}/accounts",
            self.base, location_id
        );
        let response = self
            .http
            .get(&url)
            .bearer_auth(token)
            .header("Version", GHL_API_VERSION)
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(GHL_JSON_TIMEOUT_SECS))
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(status_error(status.as_u16(), &text));
        }
        parse_accounts_response(&text)
    }

    /// Uploads a rendered MP4 to the tenant's Media Library. The file is
    /// streamed from disk (not buffered in memory).
    pub async fn upload_media(
        &self,
        token: &str,
        path: &Path,
        file_name: &str,
    ) -> Result<GhlUploadedMedia, GhlError> {
        let metadata = tokio::fs::metadata(path)
            .await
            .map_err(|error| GhlError::Io(error.to_string()))?;
        if metadata.len() > MAX_MEDIA_BYTES {
            return Err(GhlError::TooLarge(format!(
                "Rendered video is {:.0} MB; GoHighLevel Media Library accepts video files up to 500 MB.",
                metadata.len() as f64 / (1024.0 * 1024.0)
            )));
        }
        let part = reqwest::multipart::Part::file(path)
            .await
            .map_err(|error| GhlError::Io(error.to_string()))?
            .file_name(file_name.to_string())
            .mime_str("video/mp4")
            .map_err(|error| GhlError::InvalidResponse(error.to_string()))?;
        let form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("name", file_name.to_string());
        let url = format!("{}/medias/upload-file", self.base);
        let response = self
            .http
            .post(&url)
            .bearer_auth(token)
            .header("Version", GHL_API_VERSION)
            .header(reqwest::header::ACCEPT, "application/json")
            .multipart(form)
            .timeout(Duration::from_secs(MEDIA_UPLOAD_TIMEOUT_SECS))
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(status_error(status.as_u16(), &text));
        }
        parse_upload_response(&text)
    }

    /// Creates a scheduled Social Planner post from a JSON body.
    pub async fn create_post(
        &self,
        token: &str,
        location_id: &str,
        body: &Value,
    ) -> Result<GhlCreatedPost, GhlError> {
        let url = format!("{}/social-media-posting/{}/posts", self.base, location_id);
        let response = self
            .http
            .post(&url)
            .bearer_auth(token)
            .header("Version", GHL_API_VERSION)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(body)
            .timeout(Duration::from_secs(GHL_JSON_TIMEOUT_SECS))
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(status_error(status.as_u16(), &text));
        }
        parse_create_post_response(&text)
    }
}

fn network_error(error: reqwest::Error) -> GhlError {
    if error.is_timeout() {
        GhlError::Network("request timed out".to_string())
    } else {
        GhlError::Network(error.without_url().to_string())
    }
}

fn db_error(error: sqlx::Error) -> GhlError {
    GhlError::Storage(error.to_string())
}

fn truncate_chars(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max).collect();
    out.push('…');
    out
}

/// Pulls a concise message from a GHL error body (JSON or plain text).
pub fn extract_error_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        for pointer in [
            "/message",
            "/error_description",
            "/error",
            "/meta/message",
            "/meta/error",
        ] {
            if let Some(message) = value.pointer(pointer).and_then(Value::as_str) {
                let message = truncate_chars(message, 300);
                if !message.is_empty() {
                    return message;
                }
            }
        }
    }
    let fallback = truncate_chars(body, 300);
    if fallback.is_empty() {
        "request failed".to_string()
    } else {
        fallback
    }
}

fn status_error(status: u16, body: &str) -> GhlError {
    let message = extract_error_message(body);
    let lower = format!("{message} {}", body.to_ascii_lowercase());
    if status == 401 || status == 403 {
        if status == 403
            || lower.contains("scope")
            || lower.contains("permission")
            || lower.contains("not authorized")
        {
            return GhlError::Scope(message);
        }
        return GhlError::Unauthorized(message);
    }
    GhlError::Api { status, message }
}

fn json_string_field(object: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

fn json_u64_field(object: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| match object.get(*key) {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    })
}

/// Parses `GET /medias/files` (`{ files: [{ id, name, url, size, … }] }`,
/// with tolerant field aliases across GHL API versions). Folders and
/// entries without a usable id + URL are skipped.
pub fn parse_media_response(text: &str) -> Result<Vec<GhlMediaFile>, GhlError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| GhlError::InvalidResponse(format!("media files JSON: {error}")))?;
    if value.get("success") == Some(&Value::Bool(false)) {
        return Err(GhlError::Api {
            status: 400,
            message: extract_error_message(text),
        });
    }
    let files = value
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| GhlError::InvalidResponse("media files list missing".to_string()))?;
    let mut out = Vec::with_capacity(files.len());
    for file in files {
        let Some(object) = file.as_object() else {
            continue;
        };
        let Some(id) = json_string_field(file, &["_id", "id", "fileId"]) else {
            continue;
        };
        let Some(url) = json_string_field(file, &["url", "fileUrl", "link", "downloadUrl"])
            .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
        else {
            continue;
        };
        let folder = object
            .get("isFolder")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || object
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("folder"));
        if folder {
            continue;
        }
        let name = json_string_field(file, &["name", "fileName", "filename", "originalName"])
            .unwrap_or_else(|| {
                url.rsplit('/')
                    .next()
                    .unwrap_or("media file")
                    .split('?')
                    .next()
                    .unwrap_or("media file")
                    .to_string()
            });
        out.push(GhlMediaFile {
            id,
            name,
            url,
            size_bytes: json_u64_field(file, &["size", "fileSize", "sizeBytes", "bytes"]),
            content_type: json_string_field(
                file,
                &["mimeType", "contentType", "fileType", "contentTypeLabel"],
            ),
            updated_at: json_string_field(
                file,
                &["updatedAt", "createdAt", "dateAdded", "lastModified"],
            ),
        });
    }
    Ok(out)
}

/// Parses `GET /social-media-posting/{locationId}/accounts`.
pub fn parse_accounts_response(text: &str) -> Result<Vec<GhlSocialAccount>, GhlError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| GhlError::InvalidResponse(format!("accounts JSON: {error}")))?;
    if value.get("success") == Some(&Value::Bool(false)) {
        return Err(GhlError::Api {
            status: 400,
            message: extract_error_message(text),
        });
    }
    let accounts = value
        .pointer("/results/accounts")
        .or_else(|| value.get("accounts"))
        .and_then(Value::as_array)
        .ok_or_else(|| GhlError::InvalidResponse("accounts list missing".to_string()))?;
    let mut out = Vec::with_capacity(accounts.len());
    for account in accounts {
        let Some(id) = account
            .get("id")
            .or_else(|| account.get("_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let name = account
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("Social account")
            .to_string();
        let platform = account
            .get("platform")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let kind = account
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let is_expired = ["isExpired", "is_expired"]
            .iter()
            .find_map(|key| account.get(*key).and_then(Value::as_bool))
            .unwrap_or(false);
        out.push(GhlSocialAccount {
            id: id.to_string(),
            name,
            platform,
            kind,
            is_expired,
        });
    }
    Ok(out)
}

/// Parses `POST /medias/upload-file` (`{ fileId, url }`, with tolerant
/// handling of wrapped `results`/`data` payloads).
pub fn parse_upload_response(text: &str) -> Result<GhlUploadedMedia, GhlError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| GhlError::InvalidResponse(format!("media upload JSON: {error}")))?;
    if value.get("success") == Some(&Value::Bool(false)) {
        return Err(GhlError::Api {
            status: 400,
            message: extract_error_message(text),
        });
    }
    let scopes = [
        &value,
        value.get("results").unwrap_or(&Value::Null),
        value.get("data").unwrap_or(&Value::Null),
    ];
    let mut file_id = None;
    let mut url = None;
    for scope in scopes {
        if file_id.is_none() {
            file_id = ["fileId", "file_id", "_id", "id"]
                .iter()
                .find_map(|key| scope.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
        }
        if url.is_none() {
            url = ["url", "fileUrl", "file_url"]
                .iter()
                .find_map(|key| scope.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_string);
        }
    }
    let Some(url) = url else {
        return Err(GhlError::InvalidResponse(
            "media upload response is missing its url".to_string(),
        ));
    };
    Ok(GhlUploadedMedia { file_id, url })
}

/// Parses `POST /social-media-posting/{locationId}/posts`.
pub fn parse_create_post_response(text: &str) -> Result<GhlCreatedPost, GhlError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| GhlError::InvalidResponse(format!("social post JSON: {error}")))?;
    if value.get("success") == Some(&Value::Bool(false)) {
        return Err(GhlError::Api {
            status: 400,
            message: extract_error_message(text),
        });
    }
    let post = value.pointer("/results/post").unwrap_or(&Value::Null);
    let post_id = [
        post.get("_id"),
        post.get("id"),
        value.pointer("/results/_id"),
        value.pointer("/results/id"),
        value.get("_id"),
        value.get("id"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_str)
    .map(str::trim)
    .filter(|id| !id.is_empty())
    .map(str::to_string);
    let status = post
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(GhlCreatedPost { post_id, status })
}

/// Builds the JSON body for `POST /social-media-posting/{locationId}/posts`.
pub fn build_create_post_body(
    account_ids: &[String],
    caption: &str,
    media_url: &str,
    schedule_at: DateTime<Utc>,
    post_type: &str,
    ghl_user_id: Option<&str>,
) -> Value {
    let schedule = schedule_at
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut body = json!({
        "accountIds": account_ids,
        "summary": caption,
        "media": [{ "url": media_url, "type": "video/mp4" }],
        "status": "scheduled",
        "scheduleDate": schedule,
        "type": post_type,
    });
    if let Some(user_id) = ghl_user_id.map(str::trim).filter(|value| !value.is_empty()) {
        body["userId"] = json!(user_id);
    }
    body
}

/// Filename-safe project slug for the uploaded Media Library file.
pub fn media_file_name(project_name: &str, render_id: &str) -> String {
    let mut stem = String::new();
    let mut last_dash = false;
    for ch in project_name.chars() {
        if ch.is_ascii_alphanumeric() {
            stem.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !stem.is_empty() {
            stem.push('-');
            last_dash = true;
        }
        if stem.len() >= 48 {
            break;
        }
    }
    let stem = stem.trim_matches('-');
    let short = &render_id[..render_id.len().min(8)];
    if stem.is_empty() {
        format!("scoreline-{short}.mp4")
    } else {
        format!("scoreline-{stem}-{short}.mp4")
    }
}

// ---------------------------------------------------------------------------
// Tenant tokens
// ---------------------------------------------------------------------------

pub fn has_scope(scope: &str, wanted: &str) -> bool {
    scope
        .split(|ch: char| ch.is_whitespace() || ch == ',')
        .any(|item| item.trim() == wanted)
}

/// Scopes reserved for agency-level (Company) tokens. A Location token
/// cannot use these, and GHL's account-level OAuth flow rejects them, so
/// never request them on the account sign-in path.
const AGENCY_ONLY_SCOPES: [&str; 2] = ["oauth.readonly", "oauth.write"];

/// Removes agency-only scopes from a login scope string. Account-level
/// users sign in with the remaining sub-account scopes only.
pub fn scope_for_account_login(configured_scope: &str) -> String {
    configured_scope
        .split(|ch: char| ch.is_whitespace() || ch == ',')
        .map(str::trim)
        .filter(|item| !item.is_empty() && !AGENCY_ONLY_SCOPES.contains(item))
        .collect::<Vec<_>>()
        .join(" ")
}

fn missing_scope(scope: Option<&str>, wanted: &str) -> Option<String> {
    let scope = scope?.trim();
    if scope.is_empty() || has_scope(scope, wanted) {
        None
    } else {
        Some(wanted.to_string())
    }
}

/// Export-delivery scopes absent from the configured login scope string.
pub fn missing_export_scopes(configured_scope: &str) -> Vec<&'static str> {
    [
        SCOPE_MEDIA_READ,
        SCOPE_MEDIA_WRITE,
        SCOPE_SOCIAL_ACCOUNTS,
        SCOPE_SOCIAL_POST,
    ]
    .into_iter()
    .filter(|wanted| !has_scope(configured_scope, wanted))
    .collect()
}

/// The configured login scope plus any missing export-delivery scopes.
/// Used by the explicit reconnect flow from the Export panel so existing
/// deployments can pick up new scopes without editing `GHL_SCOPE` first
/// (the marketplace app must still have those scopes enabled).
pub fn scope_with_export_scopes(configured_scope: &str) -> String {
    let mut scope = configured_scope.trim().to_string();
    for wanted in [
        SCOPE_MEDIA_READ,
        SCOPE_MEDIA_WRITE,
        SCOPE_SOCIAL_ACCOUNTS,
        SCOPE_SOCIAL_POST,
    ] {
        if !has_scope(&scope, wanted) {
            if !scope.is_empty() {
                scope.push(' ');
            }
            scope.push_str(wanted);
        }
    }
    scope
}

#[derive(Debug, Clone)]
struct TenantAuth {
    access_token: String,
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RefreshTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<String>,
}

/// Response of `POST /oauth/location-token` (GHL returns both snake_case
/// and camelCase copies of these fields).
#[derive(Debug, Clone, Deserialize)]
pub struct LocationTokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub scope: Option<String>,
}

/// Parses a GHL token payload into `T`. GHL sometimes returns the same
/// field twice (for example `access_token` and `accessToken`); serde
/// rejects duplicate aliases, so camelCase copies are folded into the
/// snake_case keys before deserializing.
fn parse_token_payload<T: serde::de::DeserializeOwned>(
    text: &str,
    what: &str,
) -> Result<T, GhlError> {
    let mut value: Value = serde_json::from_str(text)
        .map_err(|error| GhlError::InvalidResponse(format!("{what}: {error}")))?;
    if let Some(object) = value.as_object_mut() {
        for (camel, snake) in [
            ("accessToken", "access_token"),
            ("refreshToken", "refresh_token"),
            ("expiresIn", "expires_in"),
            ("tokenType", "token_type"),
        ] {
            let camel_value = object.remove(camel);
            if !object.contains_key(snake) {
                if let Some(camel_value) = camel_value {
                    object.insert(snake.to_string(), camel_value);
                }
            }
        }
    }
    serde_json::from_value::<T>(value)
        .map_err(|error| GhlError::InvalidResponse(format!("{what}: {error}")))
}

/// Exchanges an agency-level Company access token for a Location access
/// token for `location_id`. Media Library and Social Planner endpoints
/// reject Company tokens, so tenant rows store the Location token.
pub async fn exchange_location_token(
    state: &AppState,
    company_access_token: &str,
    company_id: &str,
    location_id: &str,
) -> Result<LocationTokenResponse, GhlError> {
    let url = format!(
        "{}/oauth/location-token",
        state.config.ghl_api_base.trim_end_matches('/')
    );
    let response = state
        .http
        .post(&url)
        .bearer_auth(company_access_token)
        .header("Version", GHL_API_VERSION)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[("companyId", company_id), ("locationId", location_id)])
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(network_error)?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(status_error(status.as_u16(), &text));
    }
    parse_token_payload::<LocationTokenResponse>(&text, "location-token response")
}

#[derive(Debug, Clone)]
struct TokenClaimsInfo {
    auth_class: Option<String>,
    auth_class_id: Option<String>,
}

/// Reads the unverified `authClass` / `authClassId` claims from a GHL
/// JWT to decide whether a stored token is an agency (Company) token
/// that must be exchanged for a Location token. The token is only ever
/// sent back to GHL, which verifies its signature.
fn token_claims_info(token: &str) -> Option<TokenClaimsInfo> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    Some(TokenClaimsInfo {
        auth_class: value
            .get("authClass")
            .and_then(Value::as_str)
            .map(str::to_string),
        auth_class_id: value
            .get("authClassId")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

pub async fn tenant_has_ghl_connection(db: &PgPool, tenant_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM tenants
             WHERE id = $1
               AND ghl_access_token IS NOT NULL
               AND btrim(ghl_access_token) <> ''
         )",
    )
    .bind(tenant_id)
    .fetch_one(db)
    .await
}

fn nonempty_owned(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

async fn request_refresh_token(
    state: &AppState,
    refresh_token: &str,
    user_type: &str,
) -> Result<RefreshTokenResponse, GhlError> {
    let client_id = state
        .config
        .ghl_client_id
        .clone()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            GhlError::Reconnect("GoHighLevel login is not configured on this server.".to_string())
        })?;
    let client_secret = state
        .config
        .ghl_client_secret
        .clone()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            GhlError::Reconnect("GoHighLevel login is not configured on this server.".to_string())
        })?;
    let response = state
        .http
        .post(&state.config.ghl_token_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("refresh_token", refresh_token),
            ("user_type", user_type),
        ])
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(network_error)?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = extract_error_message(&text);
        tracing::warn!(
            status = status.as_u16(),
            user_type,
            %detail,
            "GHL token refresh failed"
        );
        return Err(GhlError::TokenRefresh(format!(
            "GoHighLevel session expired or was revoked (HTTP {}: {}). Reconnect GoHighLevel.",
            status.as_u16(),
            detail
        )));
    }
    parse_token_payload::<RefreshTokenResponse>(&text, "token refresh response")
}

/// Refreshes an OAuth refresh token. Company refresh tokens may have been
/// issued against either token type, so a failed Company request falls
/// back once to `user_type=Location`.
async fn refresh_oauth_tokens(
    state: &AppState,
    refresh_token: &str,
    primary_user_type: &str,
) -> Result<RefreshTokenResponse, GhlError> {
    match request_refresh_token(state, refresh_token, primary_user_type).await {
        Ok(refreshed) => Ok(refreshed),
        Err(GhlError::TokenRefresh(_)) if primary_user_type != "Location" => {
            request_refresh_token(state, refresh_token, "Location").await
        }
        Err(error) => Err(error),
    }
}

fn expiry_from_seconds(seconds: Option<i64>, default_seconds: i64) -> Option<DateTime<Utc>> {
    let seconds = seconds
        .unwrap_or(default_seconds)
        .clamp(60, 7 * 24 * 3600);
    Some(Utc::now() + TimeDelta::seconds(seconds))
}

async fn store_location_tokens(
    conn: &mut PgConnection,
    tenant_id: &str,
    location_tokens: &LocationTokenResponse,
    fallback_scope: Option<&str>,
    company_id: Option<&str>,
    company_refresh_token: Option<&str>,
) -> Result<TenantAuth, GhlError> {
    let expires_at = expiry_from_seconds(location_tokens.expires_in, 86_400);
    let scope = nonempty_owned(location_tokens.scope.as_deref())
        .or_else(|| nonempty_owned(fallback_scope));
    sqlx::query(
        "UPDATE tenants
            SET ghl_access_token = $2,
                ghl_refresh_token = COALESCE($3, ghl_refresh_token),
                ghl_expires_at = $4,
                ghl_scope = COALESCE($5, ghl_scope),
                ghl_company_id = COALESCE($6, ghl_company_id),
                ghl_company_refresh_token = COALESCE($7, ghl_company_refresh_token)
          WHERE id = $1",
    )
    .bind(tenant_id)
    .bind(&location_tokens.access_token)
    .bind(nonempty_owned(location_tokens.refresh_token.as_deref()))
    .bind(expires_at)
    .bind(scope.as_deref())
    .bind(nonempty_owned(company_id))
    .bind(nonempty_owned(company_refresh_token))
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    Ok(TenantAuth {
        access_token: location_tokens.access_token.clone(),
        scope,
    })
}

async fn store_refreshed_tokens(
    conn: &mut PgConnection,
    tenant_id: &str,
    refreshed: &RefreshTokenResponse,
    fallback_scope: Option<&str>,
) -> Result<TenantAuth, GhlError> {
    let expires_at = expiry_from_seconds(refreshed.expires_in, 3600);
    let scope = nonempty_owned(refreshed.scope.as_deref())
        .or_else(|| nonempty_owned(fallback_scope));
    sqlx::query(
        "UPDATE tenants
            SET ghl_access_token = $2,
                ghl_refresh_token = COALESCE($3, ghl_refresh_token),
                ghl_expires_at = $4,
                ghl_scope = COALESCE($5, ghl_scope)
          WHERE id = $1",
    )
    .bind(tenant_id)
    .bind(&refreshed.access_token)
    .bind(nonempty_owned(refreshed.refresh_token.as_deref()))
    .bind(expires_at)
    .bind(scope.as_deref())
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    Ok(TenantAuth {
        access_token: refreshed.access_token.clone(),
        scope,
    })
}

async fn store_company_tokens(
    conn: &mut PgConnection,
    tenant_id: &str,
    refreshed: &RefreshTokenResponse,
    company_id: &str,
    fallback_scope: Option<&str>,
    company_refresh_token: Option<&str>,
) -> Result<(), GhlError> {
    let expires_at = expiry_from_seconds(refreshed.expires_in, 86_400);
    let scope = nonempty_owned(refreshed.scope.as_deref())
        .or_else(|| nonempty_owned(fallback_scope));
    let refresh = nonempty_owned(refreshed.refresh_token.as_deref())
        .or_else(|| nonempty_owned(company_refresh_token));
    sqlx::query(
        "UPDATE tenants
            SET ghl_access_token = $2,
                ghl_refresh_token = COALESCE($3, ghl_refresh_token),
                ghl_expires_at = $4,
                ghl_scope = COALESCE($5, ghl_scope),
                ghl_company_id = COALESCE($6, ghl_company_id),
                ghl_company_refresh_token = COALESCE($3, ghl_company_refresh_token)
          WHERE id = $1",
    )
    .bind(tenant_id)
    .bind(&refreshed.access_token)
    .bind(refresh.as_deref())
    .bind(expires_at)
    .bind(scope.as_deref())
    .bind(nonempty_owned(Some(company_id)))
    .execute(&mut *conn)
    .await
    .map_err(db_error)?;
    Ok(())
}

/// Returns a usable tenant Location access token, refreshing it (under a
/// row lock) when it is near expiry or when `force_refresh` is set.
///
/// Tenants that signed in through an agency/bulk install may still hold a
/// Company token (or a newly refreshed/reconnected legacy row). Company
/// tokens are transparently exchanged for a Location token for the
/// tenant's sub-account, since Media Library and Social Planner APIs
/// reject agency tokens. Minted Location tokens carry their own refresh
/// token; the Company refresh token is kept as a fallback to mint again.
async fn tenant_access_token(
    state: &AppState,
    tenant_id: &str,
    force_refresh: bool,
) -> Result<TenantAuth, GhlError> {
    let mut tx = state.db.begin().await.map_err(db_error)?;
    let tenant: Option<Tenant> = sqlx::query_as("SELECT * FROM tenants WHERE id = $1 FOR UPDATE")
        .bind(tenant_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?;
    let tenant = tenant.ok_or(GhlError::NotConnected)?;
    let Some(access_token) = tenant
        .ghl_access_token
        .clone()
        .filter(|token| !token.trim().is_empty())
    else {
        return Err(GhlError::NotConnected);
    };
    let expires_soon = tenant
        .ghl_expires_at
        .map(|expires| expires <= Utc::now() + TimeDelta::seconds(TOKEN_REFRESH_MARGIN_SECS))
        .unwrap_or(false);
    let claims = token_claims_info(&access_token);
    let is_company_token =
        claims.as_ref().and_then(|info| info.auth_class.as_deref()) == Some("Company");

    if is_company_token {
        if tenant.id == crate::db::LOCAL_TENANT {
            return Err(GhlError::NotConnected);
        }
        let company_id = nonempty_owned(tenant.ghl_company_id.as_deref())
            .or_else(|| {
                claims
                    .as_ref()
                    .and_then(|info| nonempty_owned(info.auth_class_id.as_deref()))
            })
            .ok_or_else(|| {
                GhlError::Reconnect(
                    "GoHighLevel agency token is missing its company id. Reconnect GoHighLevel."
                        .to_string(),
                )
            })?;
        let refresh_token = tenant
            .ghl_refresh_token
            .clone()
            .filter(|token| !token.trim().is_empty());
        let refresh_is_company = refresh_token
            .as_deref()
            .and_then(token_claims_info)
            .and_then(|info| info.auth_class)
            .as_deref()
            == Some("Company");
        let company_refresh = nonempty_owned(tenant.ghl_company_refresh_token.as_deref())
            .or_else(|| {
                refresh_is_company
                    .then(|| refresh_token.clone())
                    .flatten()
            });

        // Fast path: current Company access token can still mint a fresh
        // Location token for this sub-account.
        if !force_refresh && !expires_soon {
            match exchange_location_token(state, &access_token, &company_id, tenant_id).await {
                Ok(location_tokens) => {
                    let auth = store_location_tokens(
                        &mut tx,
                        tenant_id,
                        &location_tokens,
                        tenant.ghl_scope.as_deref(),
                        Some(&company_id),
                        company_refresh.as_deref(),
                    )
                    .await?;
                    tx.commit().await.map_err(db_error)?;
                    return Ok(auth);
                }
                Err(GhlError::Unauthorized(detail)) => {
                    tracing::info!(
                        %detail,
                        "GHL company access token was rejected while minting a location token; refreshing"
                    );
                }
                Err(error) => return Err(error),
            }
        }

        let Some(company_refresh) = company_refresh else {
            return Err(GhlError::Reconnect(
                "GoHighLevel agency session expired and cannot be refreshed. Reconnect GoHighLevel."
                    .to_string(),
            ));
        };
        let refreshed = refresh_oauth_tokens(state, &company_refresh, "Company").await?;
        let location_tokens = match exchange_location_token(
            state,
            &refreshed.access_token,
            &company_id,
            tenant_id,
        )
        .await
        {
            Ok(tokens) => tokens,
            Err(error) => {
                // Persist the fresh Company tokens so a later attempt does
                // not start from an expired Company token again.
                let _ = store_company_tokens(
                    &mut tx,
                    tenant_id,
                    &refreshed,
                    &company_id,
                    tenant.ghl_scope.as_deref(),
                    Some(&company_refresh),
                )
                .await;
                let _ = tx.commit().await;
                return Err(error);
            }
        };
        let new_company_refresh = nonempty_owned(refreshed.refresh_token.as_deref())
            .or(Some(company_refresh));
        let auth = store_location_tokens(
            &mut tx,
            tenant_id,
            &location_tokens,
            refreshed
                .scope
                .as_deref()
                .or(tenant.ghl_scope.as_deref()),
            Some(&company_id),
            new_company_refresh.as_deref(),
        )
        .await?;
        tx.commit().await.map_err(db_error)?;
        return Ok(auth);
    }

    // Normal Location-token path.
    if !force_refresh && !expires_soon {
        tx.commit().await.map_err(db_error)?;
        return Ok(TenantAuth {
            access_token,
            scope: tenant.ghl_scope,
        });
    }

    let refresh_result = match tenant
        .ghl_refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        Some(refresh_token) => refresh_oauth_tokens(state, refresh_token, "Location").await,
        None => Err(GhlError::TokenRefresh(
            "GoHighLevel session expired and has no refresh token. Reconnect GoHighLevel."
                .to_string(),
        )),
    };
    match refresh_result {
        Ok(refreshed) => {
            let auth = store_refreshed_tokens(
                &mut tx,
                tenant_id,
                &refreshed,
                tenant.ghl_scope.as_deref(),
            )
            .await?;
            tx.commit().await.map_err(db_error)?;
            Ok(auth)
        }
        Err(error) => {
            // Fallback: refresh the stored Company token and mint a new
            // Location token for the sub-account.
            let company_refresh =
                nonempty_owned(tenant.ghl_company_refresh_token.as_deref());
            let company_id = nonempty_owned(tenant.ghl_company_id.as_deref());
            let (Some(company_refresh), Some(company_id)) = (company_refresh, company_id) else {
                return Err(GhlError::TokenRefresh(error.user_message()));
            };
            let refreshed =
                refresh_oauth_tokens(state, &company_refresh, "Company").await?;
            let location_tokens = match exchange_location_token(
                state,
                &refreshed.access_token,
                &company_id,
                tenant_id,
            )
            .await
            {
                Ok(tokens) => tokens,
                Err(exchange_error) => {
                    let _ = store_company_tokens(
                        &mut tx,
                        tenant_id,
                        &refreshed,
                        &company_id,
                        tenant.ghl_scope.as_deref(),
                        Some(&company_refresh),
                    )
                    .await;
                    let _ = tx.commit().await;
                    return Err(exchange_error);
                }
            };
            let new_company_refresh = nonempty_owned(refreshed.refresh_token.as_deref())
                .or(Some(company_refresh));
            let auth = store_location_tokens(
                &mut tx,
                tenant_id,
                &location_tokens,
                refreshed
                    .scope
                    .as_deref()
                    .or(tenant.ghl_scope.as_deref()),
                Some(&company_id),
                new_company_refresh.as_deref(),
            )
            .await?;
            tx.commit().await.map_err(db_error)?;
            Ok(auth)
        }
    }
}

/// Calls a GHL API with a tenant token, refreshing once on a generic 401
/// (expired/revoked access token) and turning missing scopes into a clear
/// reconnect error.
async fn call_with_tenant_token<T, F, Fut>(
    state: &AppState,
    tenant_id: &str,
    required_scope: &str,
    mut call: F,
) -> Result<T, GhlError>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<T, GhlError>>,
{
    let auth = tenant_access_token(state, tenant_id, false).await?;
    if let Some(missing) = missing_scope(auth.scope.as_deref(), required_scope) {
        return Err(GhlError::Scope(format!("missing {missing}")));
    }
    match call(auth.access_token).await {
        Err(GhlError::Unauthorized(first_detail)) => {
            let refreshed = match tenant_access_token(state, tenant_id, true).await {
                Ok(refreshed) => refreshed,
                Err(GhlError::NotConnected) => {
                    return Err(GhlError::Unauthorized(first_detail));
                }
                Err(error) => return Err(error),
            };
            if let Some(missing) = missing_scope(refreshed.scope.as_deref(), required_scope) {
                return Err(GhlError::Scope(format!("missing {missing}")));
            }
            match call(refreshed.access_token).await {
                Err(GhlError::Unauthorized(second_detail)) => {
                    let detail = if second_detail.trim().is_empty() {
                        first_detail
                    } else {
                        second_detail
                    };
                    Err(GhlError::Unauthorized(detail))
                }
                other => other,
            }
        }
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Account directory (API)
// ---------------------------------------------------------------------------

/// Directory of Social Planner accounts for the export panel. Never fails
/// the HTTP request: connection/scope problems are returned as data so the
/// panel can show a reconnect prompt.
pub async fn social_accounts_directory(state: &AppState, tenant_id: &str) -> GhlAccountsResponse {
    let login_available =
        state.config.ghl_client_id.is_some() && state.config.ghl_client_secret.is_some();
    let connected = match tenant_has_ghl_connection(&state.db, tenant_id).await {
        Ok(connected) => connected,
        Err(error) => {
            return GhlAccountsResponse {
                connected: false,
                login_available,
                accounts: Vec::new(),
                error: Some(format!(
                    "Could not read the GoHighLevel connection: {error}"
                )),
                reconnect_required: false,
            };
        }
    };
    if !connected {
        return GhlAccountsResponse {
            connected: false,
            login_available,
            accounts: Vec::new(),
            error: None,
            reconnect_required: false,
        };
    }

    let client = GhlClient::new(&state.http, &state.config.ghl_api_base);
    let location_id = tenant_id.to_string();
    let result = call_with_tenant_token(state, tenant_id, SCOPE_SOCIAL_ACCOUNTS, move |token| {
        let location_id = location_id.clone();
        async move { client.list_accounts(&token, &location_id).await }
    })
    .await;
    match result {
        Ok(accounts) => GhlAccountsResponse {
            connected: true,
            login_available,
            accounts,
            error: None,
            reconnect_required: false,
        },
        Err(error) => GhlAccountsResponse {
            connected: true,
            login_available,
            accounts: Vec::new(),
            error: Some(error.user_message()),
            reconnect_required: error.needs_reconnect(),
        },
    }
}

/// Directory of Media Library files for the asset-import picker. Same
/// failure-as-data contract as [`social_accounts_directory`].
pub async fn media_directory(
    state: &AppState,
    tenant_id: &str,
    query: Option<String>,
    limit: u32,
) -> GhlMediaResponse {
    let login_available =
        state.config.ghl_client_id.is_some() && state.config.ghl_client_secret.is_some();
    let connected = match tenant_has_ghl_connection(&state.db, tenant_id).await {
        Ok(connected) => connected,
        Err(error) => {
            return GhlMediaResponse {
                connected: false,
                login_available,
                files: Vec::new(),
                error: Some(format!(
                    "Could not read the GoHighLevel connection: {error}"
                )),
                reconnect_required: false,
            };
        }
    };
    if !connected {
        return GhlMediaResponse {
            connected: false,
            login_available,
            files: Vec::new(),
            error: None,
            reconnect_required: false,
        };
    }
    let client = GhlClient::new(&state.http, &state.config.ghl_api_base);
    let location_id = tenant_id.to_string();
    let result = call_with_tenant_token(state, tenant_id, SCOPE_MEDIA_READ, move |token| {
        let location_id = location_id.clone();
        let query = query.clone();
        async move {
            client
                .list_media(&token, &location_id, query.as_deref(), limit, 0)
                .await
        }
    })
    .await;
    match result {
        Ok(files) => GhlMediaResponse {
            connected: true,
            login_available,
            files,
            error: None,
            reconnect_required: false,
        },
        Err(error) => GhlMediaResponse {
            connected: true,
            login_available,
            files: Vec::new(),
            error: Some(error.user_message()),
            reconnect_required: error.needs_reconnect(),
        },
    }
}

// ---------------------------------------------------------------------------
// Render delivery (worker)
// ---------------------------------------------------------------------------

/// Emits a GoHighLevel delivery progress line. For initial exports the
/// payload goes through the worker's progress drainer (ordered after all
/// export phases); retries have no open drainer, so the event is written
/// directly.
async fn emit_progress(
    state: &AppState,
    render_id: &str,
    worker_id: &str,
    progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
    stage: &str,
    error: Option<&str>,
) -> anyhow::Result<()> {
    let mut detail = Map::new();
    detail.insert("stage".to_string(), json!(stage));
    if let Some(error) = error {
        detail.insert(
            "error".to_string(),
            json!(truncate_chars(error, MAX_ERROR_CHARS)),
        );
    }
    let payload = serde_json::to_string(&json!({ "GhlDelivery": detail }))?;
    if let Some(tx) = progress_tx {
        let _ = tx.send(payload);
    } else {
        let updated = sqlx::query(
            "UPDATE renders SET progress_json = $3, updated_at = now()
              WHERE id = $1 AND worker_id = $2",
        )
        .bind(render_id)
        .bind(worker_id)
        .bind(&payload)
        .execute(&state.db)
        .await?;
        if updated.rows_affected() > 0 {
            let _ = sqlx::query("INSERT INTO render_events (render_id, payload) VALUES ($1, $2)")
                .bind(render_id)
                .bind(&payload)
                .execute(&state.db)
                .await;
        }
    }
    Ok(())
}

async fn set_media_state(
    state: &AppState,
    render_id: &str,
    worker_id: &str,
    status: &str,
    file_id: Option<&str>,
    url: Option<&str>,
    error: Option<&str>,
) -> anyhow::Result<bool> {
    let result = sqlx::query(
        "UPDATE renders
            SET ghl_media_status = $3,
                ghl_media_file_id = $4,
                ghl_media_url = $5,
                ghl_media_error = $6,
                ghl_delivery_updated_at = now()
          WHERE id = $1 AND worker_id = $2",
    )
    .bind(render_id)
    .bind(worker_id)
    .bind(status)
    .bind(file_id)
    .bind(url)
    .bind(error)
    .execute(&state.db)
    .await?;
    Ok(result.rows_affected() > 0)
}

async fn set_social_state(
    state: &AppState,
    render_id: &str,
    worker_id: &str,
    status: &str,
    post_id: Option<&str>,
    error: Option<&str>,
) -> anyhow::Result<bool> {
    let result = sqlx::query(
        "UPDATE renders
            SET ghl_social_status = $3,
                ghl_social_post_id = COALESCE($4, ghl_social_post_id),
                ghl_social_error = $5,
                ghl_delivery_updated_at = now()
          WHERE id = $1 AND worker_id = $2",
    )
    .bind(render_id)
    .bind(worker_id)
    .bind(status)
    .bind(post_id)
    .bind(error)
    .execute(&state.db)
    .await?;
    Ok(result.rows_affected() > 0)
}

async fn set_overall_state(
    state: &AppState,
    render_id: &str,
    worker_id: &str,
    status: &str,
    error: Option<&str>,
) -> anyhow::Result<bool> {
    let result = sqlx::query(
        "UPDATE renders
            SET ghl_delivery_status = $3,
                ghl_delivery_error = $4,
                ghl_delivery_updated_at = now()
          WHERE id = $1 AND worker_id = $2",
    )
    .bind(render_id)
    .bind(worker_id)
    .bind(status)
    .bind(error)
    .execute(&state.db)
    .await?;
    Ok(result.rows_affected() > 0)
}

fn unowned_error(render_id: &str) -> anyhow::Error {
    anyhow::anyhow!("render {render_id} is no longer owned by this worker; aborting GHL delivery")
}

/// Runs the requested GoHighLevel delivery stages for one render, updating
/// the delivery columns and progress stream as it goes.
///
/// Delivery errors are recorded on the render and return `Ok(())`;
/// `Err` is reserved for database failures or losing ownership of the
/// render mid-delivery. Initial exports still finalize the render as
/// completed either way; a failed delivery can be retried later.
pub async fn deliver_render_to_ghl(
    state: &AppState,
    render: &Render,
    worker_id: &str,
    media_path: Option<&Path>,
    project_name: &str,
    progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
) -> anyhow::Result<()> {
    let wants_social = render.ghl_social_account_ids_json.is_some();
    let wants_upload = render.ghl_upload_media || wants_social;
    if !wants_upload || render.ghl_delivery_status == GHL_DELIVERY_NONE {
        return Ok(());
    }
    let render_id = render.id.as_str();

    // Normalize the stored request. Older/hand-written rows still get a
    // clear failure instead of a panic.
    let social_accounts: Result<Vec<String>, String> =
        match render.ghl_social_account_ids_json.as_deref() {
            None => Ok(Vec::new()),
            Some(raw) => serde_json::from_str::<Vec<String>>(raw)
                .map_err(|error| format!("Invalid social account list: {error}"))
                .and_then(|ids| {
                    let ids: Vec<String> = ids
                        .into_iter()
                        .map(|id| id.trim().to_string())
                        .filter(|id| !id.is_empty())
                        .collect();
                    if ids.is_empty() {
                        Err("No social accounts were selected for the scheduled post.".to_string())
                    } else {
                        Ok(ids)
                    }
                }),
        };

    // A retry of a partially failed delivery reuses an already-uploaded
    // Media Library file instead of duplicating it.
    let mut media_url = if render.ghl_media_status == "uploaded" {
        render
            .ghl_media_url
            .clone()
            .filter(|url| !url.trim().is_empty())
    } else {
        None
    };

    if media_url.is_none() {
        if !wants_upload {
            return Ok(());
        }
        if !set_media_state(state, render_id, worker_id, "uploading", None, None, None).await? {
            return Err(unowned_error(render_id));
        }
        if !set_overall_state(state, render_id, worker_id, GHL_DELIVERY_UPLOADING, None).await? {
            return Err(unowned_error(render_id));
        }
        emit_progress(
            state,
            render_id,
            worker_id,
            progress_tx,
            "uploading_media",
            None,
        )
        .await?;

        let upload_result = match media_path {
            None => Err(GhlError::Io("rendered file is missing".to_string())),
            Some(path) => {
                let file_name = media_file_name(project_name, render_id);
                let client = GhlClient::new(&state.http, &state.config.ghl_api_base);
                let tenant_id = render.tenant_id.clone();
                call_with_tenant_token(state, &tenant_id, SCOPE_MEDIA_WRITE, move |token| {
                    let path = path.to_path_buf();
                    let file_name = file_name.clone();
                    async move { client.upload_media(&token, &path, &file_name).await }
                })
                .await
            }
        };

        match upload_result {
            Ok(uploaded) => {
                if !set_media_state(
                    state,
                    render_id,
                    worker_id,
                    "uploaded",
                    uploaded.file_id.as_deref(),
                    Some(&uploaded.url),
                    None,
                )
                .await?
                {
                    return Err(unowned_error(render_id));
                }
                media_url = Some(uploaded.url);
                emit_progress(
                    state,
                    render_id,
                    worker_id,
                    progress_tx,
                    "media_uploaded",
                    None,
                )
                .await?;
            }
            Err(error) => {
                let message = error.user_message();
                tracing::warn!(render = %render_id, %message, "GHL Media Library upload failed");
                set_media_state(
                    state,
                    render_id,
                    worker_id,
                    "failed",
                    None,
                    None,
                    Some(&message),
                )
                .await?;
                if wants_social {
                    set_social_state(
                        state,
                        render_id,
                        worker_id,
                        "failed",
                        None,
                        Some("Skipped because the GoHighLevel Media Library upload failed."),
                    )
                    .await?;
                }
                set_overall_state(
                    state,
                    render_id,
                    worker_id,
                    GHL_DELIVERY_FAILED,
                    Some(&message),
                )
                .await?;
                emit_progress(
                    state,
                    render_id,
                    worker_id,
                    progress_tx,
                    "failed",
                    Some(&message),
                )
                .await?;
                return Ok(());
            }
        }
    }

    if wants_social {
        // A crash between saving the scheduled post and the overall status
        // must not create a duplicate post on retry/recovery.
        if render.ghl_social_status == "scheduled" {
            if !set_overall_state(state, render_id, worker_id, GHL_DELIVERY_COMPLETED, None).await?
            {
                return Err(unowned_error(render_id));
            }
            emit_progress(state, render_id, worker_id, progress_tx, "completed", None).await?;
            return Ok(());
        }
        let fail_social = |message: String| async move {
            let _ =
                set_social_state(state, render_id, worker_id, "failed", None, Some(&message)).await;
            let _ = set_overall_state(
                state,
                render_id,
                worker_id,
                GHL_DELIVERY_FAILED,
                Some(&message),
            )
            .await;
            let _ = emit_progress(
                state,
                render_id,
                worker_id,
                progress_tx,
                "failed",
                Some(&message),
            )
            .await;
        };

        let accounts = match social_accounts {
            Ok(accounts) => accounts,
            Err(message) => {
                fail_social(message).await;
                return Ok(());
            }
        };
        let Some(schedule_at) = render.ghl_social_schedule_at else {
            fail_social("Scheduled post is missing its publish time.".to_string()).await;
            return Ok(());
        };
        if schedule_at < Utc::now() + TimeDelta::seconds(SCHEDULE_MIN_LEAD_SECS) {
            fail_social(format!(
                "The scheduled time {} has passed or is less than 1 minute away by the time the export finished. Choose a later time and retry.",
                schedule_at.to_rfc3339_opts(SecondsFormat::Secs, true)
            ))
            .await;
            return Ok(());
        }
        let Some(post_media_url) = media_url.as_deref() else {
            fail_social(
                "The GoHighLevel Media Library upload did not produce a video URL.".to_string(),
            )
            .await;
            return Ok(());
        };
        let post_type = match render
            .ghl_social_post_type
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "reel" => "reel",
            "post" | "" => "post",
            other => {
                fail_social(format!("Unsupported social post type '{other}'.")).await;
                return Ok(());
            }
        };

        if !set_social_state(state, render_id, worker_id, "scheduling", None, None).await? {
            return Err(unowned_error(render_id));
        }
        if !set_overall_state(state, render_id, worker_id, GHL_DELIVERY_SCHEDULING, None).await? {
            return Err(unowned_error(render_id));
        }
        emit_progress(
            state,
            render_id,
            worker_id,
            progress_tx,
            "scheduling_post",
            None,
        )
        .await?;

        let caption = render.ghl_social_caption.clone().unwrap_or_default();
        let body = build_create_post_body(
            &accounts,
            &caption,
            post_media_url,
            schedule_at,
            post_type,
            render.ghl_user_id.as_deref(),
        );
        let client = GhlClient::new(&state.http, &state.config.ghl_api_base);
        let call_tenant = render.tenant_id.clone();
        let location_id = call_tenant.clone();
        let post_result =
            call_with_tenant_token(state, &call_tenant, SCOPE_SOCIAL_POST, move |token| {
                let body = body.clone();
                let location_id = location_id.clone();
                async move { client.create_post(&token, &location_id, &body).await }
            })
            .await;

        match post_result {
            Ok(created) => {
                if !set_social_state(
                    state,
                    render_id,
                    worker_id,
                    "scheduled",
                    created.post_id.as_deref(),
                    None,
                )
                .await?
                {
                    return Err(unowned_error(render_id));
                }
                if !set_overall_state(state, render_id, worker_id, GHL_DELIVERY_COMPLETED, None)
                    .await?
                {
                    return Err(unowned_error(render_id));
                }
                emit_progress(
                    state,
                    render_id,
                    worker_id,
                    progress_tx,
                    "post_scheduled",
                    None,
                )
                .await?;
                emit_progress(state, render_id, worker_id, progress_tx, "completed", None).await?;
            }
            Err(error) => {
                let message = error.user_message();
                tracing::warn!(render = %render_id, %message, "GHL social post scheduling failed");
                fail_social(message).await;
            }
        }
        return Ok(());
    }

    // Media Library only.
    if !set_overall_state(state, render_id, worker_id, GHL_DELIVERY_COMPLETED, None).await? {
        return Err(unowned_error(render_id));
    }
    emit_progress(state, render_id, worker_id, progress_tx, "completed", None).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Multipart, Path as AxPath, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::{Arc, Mutex};

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn delivery_input_normalizes_upload_and_social() {
        let now = utc("2026-12-21T12:00:00Z");
        assert!(normalize_delivery_input(None, false, now)
            .unwrap()
            .is_none());
        assert!(
            normalize_delivery_input(Some(GhlDeliveryInput::default()), false, now)
                .unwrap()
                .is_none()
        );

        let upload_only = normalize_delivery_input(
            Some(GhlDeliveryInput {
                upload_media: true,
                social_post: None,
            }),
            false,
            now,
        )
        .unwrap()
        .unwrap();
        assert!(upload_only.upload_media);
        assert!(upload_only.social_account_ids.is_none());
        assert_eq!(upload_only.social_post_type, "post");

        // Requesting a social post implies the Media Library upload.
        let both = normalize_delivery_input(
            Some(GhlDeliveryInput {
                upload_media: false,
                social_post: Some(crate::models::GhlSocialPostInput {
                    account_ids: vec![" acct_1 ".into(), "acct_1".into(), "acct_2".into()],
                    caption: "  Sunday morning hymn  ".into(),
                    schedule_at: "2026-12-22T15:30:00-05:00".into(),
                    post_type: "Reel".into(),
                }),
            }),
            false,
            now,
        )
        .unwrap()
        .unwrap();
        assert!(both.upload_media);
        assert_eq!(
            both.social_account_ids,
            Some(vec!["acct_1".to_string(), "acct_2".to_string()])
        );
        assert_eq!(both.social_caption.as_deref(), Some("Sunday morning hymn"));
        assert_eq!(both.social_schedule_at, Some(utc("2026-12-22T20:30:00Z")));
        assert_eq!(both.social_post_type, "reel");
    }

    #[test]
    fn delivery_input_rejects_bad_requests() {
        let now = utc("2026-12-21T12:00:00Z");
        let preview = normalize_delivery_input(
            Some(GhlDeliveryInput {
                upload_media: true,
                social_post: None,
            }),
            true,
            now,
        )
        .unwrap_err();
        assert!(preview.contains("quick drafts"));

        let social =
            |account_ids: Vec<String>, schedule_at: &str, post_type: &str, caption: &str| {
                Some(GhlDeliveryInput {
                    upload_media: false,
                    social_post: Some(crate::models::GhlSocialPostInput {
                        account_ids,
                        caption: caption.to_string(),
                        schedule_at: schedule_at.to_string(),
                        post_type: post_type.to_string(),
                    }),
                })
            };
        let err = normalize_delivery_input(
            social(vec![], "2026-12-21T13:00:00Z", "post", ""),
            false,
            now,
        )
        .unwrap_err();
        assert!(err.contains("at least one"));

        let err = normalize_delivery_input(
            social(vec![" ".into()], "2026-12-21T13:00:00Z", "post", ""),
            false,
            now,
        )
        .unwrap_err();
        assert!(err.contains("must not be empty"));

        let err = normalize_delivery_input(
            social(vec!["a".into()], "2026-12-21T12:00:30Z", "post", ""),
            false,
            now,
        )
        .unwrap_err();
        assert!(err.contains("at least 1 minute"));

        let err = normalize_delivery_input(
            social(vec!["a".into()], "not-a-date", "post", ""),
            false,
            now,
        )
        .unwrap_err();
        assert!(err.contains("RFC 3339"));

        let err = normalize_delivery_input(
            social(vec!["a".into()], "2026-12-21T13:00:00Z", "story", ""),
            false,
            now,
        )
        .unwrap_err();
        assert!(err.contains("'post' or 'reel'"));

        let too_long = "x".repeat(MAX_SOCIAL_CAPTION_CHARS + 1);
        let err = normalize_delivery_input(
            social(vec!["a".into()], "2026-12-21T13:00:00Z", "post", &too_long),
            false,
            now,
        )
        .unwrap_err();
        assert!(err.contains("at most"));
    }

    #[test]
    fn retry_schedule_enforces_minimum_lead() {
        let now = utc("2026-12-21T12:00:00Z");
        assert_eq!(
            parse_retry_schedule("2026-12-21T13:00:00Z", now).unwrap(),
            utc("2026-12-21T13:00:00Z")
        );
        assert!(parse_retry_schedule("2026-12-21T12:00:30Z", now).is_err());
        assert!(parse_retry_schedule("garbage", now).is_err());
    }

    #[test]
    fn build_post_body_matches_ghl_shape() {
        let body = build_create_post_body(
            &["acct_1".into(), "acct_2".into()],
            "New hymn video",
            "https://storage.googleapis.com/bucket/v.mp4",
            utc("2026-12-22T15:30:00Z"),
            "reel",
            Some("ghl_user_1"),
        );
        assert_eq!(body["accountIds"], json!(["acct_1", "acct_2"]));
        assert_eq!(body["summary"], json!("New hymn video"));
        assert_eq!(
            body["media"],
            json!([{"url": "https://storage.googleapis.com/bucket/v.mp4", "type": "video/mp4"}])
        );
        assert_eq!(body["status"], json!("scheduled"));
        assert_eq!(body["scheduleDate"], json!("2026-12-22T15:30:00.000Z"));
        assert_eq!(body["type"], json!("reel"));
        assert_eq!(body["userId"], json!("ghl_user_1"));
        let body_no_user = build_create_post_body(
            &["acct_1".into()],
            "",
            "https://example.com/v.mp4",
            utc("2026-12-22T15:30:00Z"),
            "post",
            None,
        );
        assert!(body_no_user.get("userId").is_none());
        assert_eq!(body_no_user["summary"], json!(""));
    }

    #[test]
    fn parses_accounts_upload_and_post_responses() {
        let accounts = parse_accounts_response(
            r#"{"success":true,"results":{"accounts":[
                {"id":"a1","name":"Piano Page","platform":"facebook","type":"page","isExpired":false},
                {"id":"a2","name":"Old IG","platform":"instagram","type":"profile","isExpired":true},
                {"name":"missing id"}
            ],"groups":[]}}"#,
        )
        .unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].name, "Piano Page");
        assert_eq!(accounts[0].platform, "facebook");
        assert_eq!(accounts[0].kind, "page");
        assert!(!accounts[0].is_expired);
        assert!(accounts[1].is_expired);

        let uploaded =
            parse_upload_response(r#"{"fileId":"f_1","url":"https://cdn.example/v.mp4"}"#).unwrap();
        assert_eq!(uploaded.file_id.as_deref(), Some("f_1"));
        assert_eq!(uploaded.url, "https://cdn.example/v.mp4");
        let wrapped = parse_upload_response(
            r#"{"results":{"fileId":"f_2","url":"https://cdn.example/v2.mp4"}}"#,
        )
        .unwrap();
        assert_eq!(wrapped.file_id.as_deref(), Some("f_2"));
        assert!(parse_upload_response(r#"{"fileId":"f"}"#).is_err());

        let created = parse_create_post_response(
            r#"{"success":true,"results":{"post":{"_id":"post_123","status":"scheduled"}}}"#,
        )
        .unwrap();
        assert_eq!(created.post_id.as_deref(), Some("post_123"));
        assert_eq!(created.status.as_deref(), Some("scheduled"));
        let failed = parse_create_post_response(
            r#"{"success":false,"message":"scheduleDate must be in the future"}"#,
        )
        .unwrap_err();
        assert!(failed.user_message().contains("scheduleDate"));
    }

    #[test]
    fn parses_media_library_listing_tolerantly() {
        let files = parse_media_response(
            r#"{"files":[
                {"_id":"m1","name":"Morning Has Broken.pdf","url":"https://assets.cdn.filesafe.space/loc/media/m1.pdf","size":108856,"type":"file"},
                {"id":"m2","fileName":"clip.mp4","url":"https://storage.googleapis.com/msgsndr/loc/media/m2.mp4","sizeBytes":"1024","mimeType":"video/mp4","updatedAt":"2026-12-23T00:00:00Z"},
                {"id":"folder1","name":"Folder","type":"folder","url":"https://example.invalid/folder"},
                {"id":"bad","name":"relative","url":"/relative/path"},
                {"name":"no id","url":"https://assets.cdn.filesafe.space/loc/media/x.pdf"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].id, "m1");
        assert_eq!(files[0].name, "Morning Has Broken.pdf");
        assert_eq!(files[0].size_bytes, Some(108_856));
        assert_eq!(files[1].id, "m2");
        assert_eq!(files[1].name, "clip.mp4");
        assert_eq!(files[1].content_type.as_deref(), Some("video/mp4"));
        assert_eq!(files[1].size_bytes, Some(1024));
        assert!(parse_media_response(r#"{"success":false,"message":"bad"}"#).is_err());
    }

    #[test]
    fn error_mapping_and_scope_checks() {
        let scope = status_error(
            401,
            r#"{"message":"The token is not authorized for this scope."}"#,
        );
        assert!(matches!(scope, GhlError::Scope(_)));
        assert!(scope.needs_reconnect());
        assert!(scope.user_message().contains("socialplanner/post.write"));

        let unauthorized = status_error(401, r#"{"message":"Invalid JWT"}"#);
        assert!(matches!(unauthorized, GhlError::Unauthorized(_)));
        let api = status_error(422, r#"{"message":"bad schedule"}"#);
        assert!(matches!(api, GhlError::Api { status: 422, .. }));
        assert!(api.user_message().contains("HTTP 422"));

        assert!(has_scope("locations.readonly medias.write", "medias.write"));
        assert!(has_scope("locations.readonly,medias.write", "medias.write"));
        assert!(!has_scope("locations.readonly", "medias.write"));
        assert_eq!(
            missing_scope(Some("locations.readonly"), "medias.write").as_deref(),
            Some("medias.write")
        );
        assert_eq!(missing_scope(None, "medias.write"), None);
        assert_eq!(missing_scope(Some("medias.write"), "medias.write"), None);
        assert!(missing_export_scopes(
            "locations.readonly oauth.readonly medias.readonly medias.write socialplanner/account.readonly socialplanner/post.write"
        )
        .is_empty());
        assert_eq!(
            missing_export_scopes("locations.readonly oauth.readonly"),
            vec![
                SCOPE_MEDIA_READ,
                SCOPE_MEDIA_WRITE,
                SCOPE_SOCIAL_ACCOUNTS,
                SCOPE_SOCIAL_POST,
            ]
        );
        assert_eq!(
            scope_with_export_scopes("locations.readonly oauth.readonly"),
            "locations.readonly oauth.readonly medias.readonly medias.write socialplanner/account.readonly socialplanner/post.write"
        );
        assert_eq!(
            scope_with_export_scopes(
                "locations.readonly medias.readonly medias.write socialplanner/account.readonly socialplanner/post.write oauth.readonly"
            ),
            "locations.readonly medias.readonly medias.write socialplanner/account.readonly socialplanner/post.write oauth.readonly"
        );
    }

    #[test]
    fn account_login_scope_drops_agency_only_permissions() {
        assert_eq!(
            scope_for_account_login(
                "locations.readonly oauth.readonly medias.readonly oauth.write socialplanner/post.write"
            ),
            "locations.readonly medias.readonly socialplanner/post.write"
        );
        assert_eq!(scope_for_account_login("oauth.readonly oauth.write"), "");
        assert_eq!(
            scope_for_account_login("locations.readonly,medias.readonly"),
            "locations.readonly medias.readonly"
        );
    }

    #[test]
    fn token_claims_detect_company_and_location_tokens() {
        use base64::Engine as _;
        let make = |payload: Value| {
            let enc = |value: &Value| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(serde_json::to_vec(value).unwrap())
            };
            format!(
                "{}.{}.sig",
                enc(&json!({"alg": "RS256", "typ": "JWT"})),
                enc(&payload)
            )
        };
        let company = make(json!({
            "authClass": "Company",
            "authClassId": "comp_123",
            "oauthMeta": {"scopes": ["locations.readonly"]}
        }));
        let claims = token_claims_info(&company).unwrap();
        assert_eq!(claims.auth_class.as_deref(), Some("Company"));
        assert_eq!(claims.auth_class_id.as_deref(), Some("comp_123"));

        let location = make(json!({
            "authClass": "Location",
            "authClassId": "loc_456"
        }));
        let claims = token_claims_info(&location).unwrap();
        assert_eq!(claims.auth_class.as_deref(), Some("Location"));
        assert_eq!(claims.auth_class_id.as_deref(), Some("loc_456"));
        assert!(token_claims_info("not-a-jwt").is_none());
        assert!(GhlError::TokenRefresh("expired".into()).needs_reconnect());
    }

    #[test]
    fn token_payload_handles_duplicate_camel_and_snake_fields() {
        let location = parse_token_payload::<LocationTokenResponse>(
            &json!({
                "access_token": "loc-access",
                "accessToken": "loc-access",
                "refresh_token": "loc-refresh",
                "refreshToken": "loc-refresh",
                "expires_in": 86400,
                "expiresIn": 86400,
                "scope": "medias.write"
            })
            .to_string(),
            "location-token response",
        )
        .unwrap();
        assert_eq!(location.access_token, "loc-access");
        assert_eq!(location.refresh_token.as_deref(), Some("loc-refresh"));
        assert_eq!(location.expires_in, Some(86_400));
        assert_eq!(location.scope.as_deref(), Some("medias.write"));

        let refreshed = parse_token_payload::<RefreshTokenResponse>(
            &json!({
                "accessToken": "new-access",
                "refreshToken": "new-refresh",
                "expiresIn": 3600
            })
            .to_string(),
            "token refresh response",
        )
        .unwrap();
        assert_eq!(refreshed.access_token, "new-access");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("new-refresh"));
        assert_eq!(refreshed.expires_in, Some(3600));
    }

    #[test]
    fn media_file_name_is_safe() {
        assert_eq!(
            media_file_name("Tell Me the Stories of Jesus!", "abcdef12-3456"),
            "scoreline-tell-me-the-stories-of-jesus-abcdef12.mp4"
        );
        assert_eq!(
            media_file_name("!!!", "abcdef12-3456"),
            "scoreline-abcdef12.mp4"
        );
        assert!(media_file_name(&"A very long project name ".repeat(10), "abcdef12").len() <= 75);
    }

    #[derive(Clone, Default)]
    struct MockState {
        accounts_status: Arc<Mutex<u16>>,
        last_post_body: Arc<Mutex<Option<Value>>>,
        last_upload: Arc<Mutex<Option<(String, String, Vec<u8>)>>>,
        auth_headers: Arc<Mutex<Vec<(String, String)>>>,
    }

    async fn mock_accounts(
        State(state): State<MockState>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let version = headers
            .get("version")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        state.auth_headers.lock().unwrap().push((auth, version));
        let status = *state.accounts_status.lock().unwrap();
        if status != 200 {
            return (
                StatusCode::from_u16(status).unwrap(),
                Json(json!({"message":"The token is not authorized for this scope."})),
            );
        }
        (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "results": { "accounts": [
                    {"id":"acct_1","name":"Piano Page","platform":"facebook","type":"page","isExpired":false}
                ]}
            })),
        )
    }

    async fn mock_upload(
        State(state): State<MockState>,
        headers: HeaderMap,
        mut multipart: Multipart,
    ) -> Json<Value> {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let version = headers
            .get("version")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        state.auth_headers.lock().unwrap().push((auth, version));
        let mut file_name = String::new();
        let mut bytes = Vec::new();
        let mut display_name = String::new();
        while let Some(field) = multipart.next_field().await.unwrap() {
            match field.name().unwrap_or("") {
                "file" => {
                    file_name = field.file_name().unwrap_or("").to_string();
                    bytes = field.bytes().await.unwrap().to_vec();
                }
                "name" => display_name = field.text().await.unwrap_or_default(),
                _ => {}
            }
        }
        *state.last_upload.lock().unwrap() = Some((file_name, display_name, bytes));
        Json(json!({"fileId":"media_42","url":"https://storage.example/media_42.mp4"}))
    }

    async fn mock_create_post(
        State(state): State<MockState>,
        AxPath(location): AxPath<String>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let version = headers
            .get("version")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        state.auth_headers.lock().unwrap().push((auth, version));
        assert_eq!(location, "loc_1");
        *state.last_post_body.lock().unwrap() = Some(body);
        (
            StatusCode::CREATED,
            Json(json!({"success":true,"results":{"post":{"_id":"post_99","status":"scheduled"}}})),
        )
    }

    #[tokio::test]
    async fn client_calls_ghl_endpoints_with_headers_and_shapes() {
        let mock = MockState::default();
        *mock.accounts_status.lock().unwrap() = 200;
        let app = Router::new()
            .route(
                "/social-media-posting/{location}/accounts",
                get(mock_accounts),
            )
            .route("/medias/upload-file", post(mock_upload))
            .route(
                "/social-media-posting/{location}/posts",
                post(mock_create_post),
            )
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");
        let http = reqwest::Client::new();
        let client = GhlClient::new(&http, &base);

        let accounts = client.list_accounts("tok_1", "loc_1").await.unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].id, "acct_1");

        let path = std::env::temp_dir().join(format!(
            "scoreline-ghl-upload-{}-{}.mp4",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        tokio::fs::write(&path, b"fake-mp4-bytes").await.unwrap();
        let uploaded = client
            .upload_media("tok_1", &path, "scoreline-demo-abcd1234.mp4")
            .await
            .unwrap();
        let _ = tokio::fs::remove_file(&path).await;
        assert_eq!(uploaded.file_id.as_deref(), Some("media_42"));
        assert_eq!(uploaded.url, "https://storage.example/media_42.mp4");
        let (file_name, display_name, bytes) = mock.last_upload.lock().unwrap().clone().unwrap();
        assert_eq!(file_name, "scoreline-demo-abcd1234.mp4");
        assert_eq!(display_name, "scoreline-demo-abcd1234.mp4");
        assert_eq!(bytes, b"fake-mp4-bytes");

        let body = build_create_post_body(
            &["acct_1".into()],
            "caption",
            &uploaded.url,
            utc("2026-12-22T15:30:00Z"),
            "post",
            Some("user_1"),
        );
        let created = client.create_post("tok_1", "loc_1", &body).await.unwrap();
        assert_eq!(created.post_id.as_deref(), Some("post_99"));
        assert_eq!(created.status.as_deref(), Some("scheduled"));
        let sent = mock.last_post_body.lock().unwrap().clone().unwrap();
        assert_eq!(sent["status"], "scheduled");
        assert_eq!(
            sent["media"][0]["url"],
            "https://storage.example/media_42.mp4"
        );

        let seen = mock.auth_headers.lock().unwrap().clone();
        assert_eq!(seen.len(), 3);
        for (auth, version) in seen {
            assert_eq!(auth, "Bearer tok_1");
            assert_eq!(version, GHL_API_VERSION);
        }

        // A scope 401 maps to GhlError::Scope with a reconnect hint.
        *mock.accounts_status.lock().unwrap() = 401;
        let err = client.list_accounts("tok_1", "loc_1").await.unwrap_err();
        assert!(matches!(err, GhlError::Scope(_)));
    }
}
