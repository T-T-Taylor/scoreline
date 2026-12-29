//! Row types for the Postgres schema, decoded with sqlx's `FromRow`
//! (so `RETURNING *` / `SELECT *` maps straight onto them) and returned
//! to the frontend serialized as JSON.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Render statuses, kept as TEXT in the database so the schema reads
/// plainly.
pub const STATUS_QUEUED: &str = "queued";
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_CANCELLING: &str = "cancelling";
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_CANCELLED: &str = "cancelled";

/// True for statuses a render can never leave.
pub fn status_is_terminal(status: &str) -> bool {
    matches!(status, STATUS_COMPLETED | STATUS_FAILED | STATUS_CANCELLED)
}

/// GHL delivery status values stored on a render.
pub const GHL_DELIVERY_NONE: &str = "none";
pub const GHL_DELIVERY_PENDING: &str = "pending";
pub const GHL_DELIVERY_QUEUED: &str = "queued";
pub const GHL_DELIVERY_UPLOADING: &str = "uploading";
pub const GHL_DELIVERY_SCHEDULING: &str = "scheduling";
pub const GHL_DELIVERY_COMPLETED: &str = "completed";
pub const GHL_DELIVERY_FAILED: &str = "failed";

/// Asset kinds.
pub const KIND_SCORE: &str = "score";
pub const KIND_RECORDING: &str = "recording";
pub const KIND_BACKGROUND: &str = "background";

/// Whether `extension` is a still-image format accepted as a background
/// layer.
pub fn is_image_extension(extension: &str) -> bool {
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp"
    )
}

/// Whether `extension` is a video format accepted as a background
/// layer (the same container set recordings support).
pub fn is_video_extension(extension: &str) -> bool {
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "mp4" | "mov" | "mkv" | "webm" | "m4v"
    )
}

/// Infers an asset's kind from its file extension. PDFs are scores,
/// images are backgrounds, and everything else is the recording (audio
/// or video; a background video needs its explicit `kind=background`).
pub fn infer_kind(extension: &str) -> &'static str {
    if extension.eq_ignore_ascii_case("pdf") {
        KIND_SCORE
    } else if is_image_extension(extension) {
        KIND_BACKGROUND
    } else {
        KIND_RECORDING
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Project {
    pub id: String,
    pub tenant_id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Asset {
    pub id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub kind: String,
    pub storage_key: String,
    pub original_name: String,
    pub size_bytes: i64,
    pub created_at: DateTime<Utc>,
}

/// One render (export job) row. The theme/band/window overrides are
/// stored as the raw JSON strings the API validated on submit; the
/// worker parses them into `scoreline-core` types.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Render {
    pub id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub score_asset_id: String,
    pub recording_asset_id: String,
    pub style: String,
    pub theme_json: Option<String>,
    pub band_json: Option<String>,
    pub start_sec: Option<f64>,
    pub end_sec: Option<f64>,
    pub opacity: Option<f64>,
    /// Requested delivery frame dimensions, px (`NULL` keeps the source).
    pub output_width: Option<i32>,
    pub output_height: Option<i32>,
    /// Normalized source-video crop rectangle as raw JSON (`Rect`).
    pub crop_json: Option<String>,
    /// Animated crop-frame keyframes as raw JSON (`Vec<CropKeyframe>`).
    pub crop_keyframes_json: Option<String>,
    /// Optional background asset replacing the recording's picture.
    pub background_asset_id: Option<String>,
    /// Falling-notes visual variant (`classic` | `neon` | `minimal` | `rousseau`).
    pub falling_style: String,
    /// Seconds after which the visualization fades out for a teaser.
    pub timeout_sec: Option<f64>,
    /// Promo text shown after the timeout fade.
    pub timeout_text: Option<String>,
    /// Size multiplier for the timeout promo text (`1.0` default).
    pub timeout_text_scale: f64,
    /// Timeout promo font style (`bold` | `regular` | `italic` | `bold-italic`).
    pub timeout_text_style: String,
    /// Timeout promo text color as `#RRGGBB`.
    pub timeout_text_color: String,
    /// Horizontal centre of the promo card, normalized 0.0–1.0 (`0.5` centered).
    pub timeout_text_x: f64,
    /// Vertical centre of the promo card, normalized 0.0–1.0 (`0.5` centered).
    pub timeout_text_y: f64,
    /// Quick low-res draft (`ultrafast` + downscaled source) for the
    /// settings loop — cheap to iterate on, not for delivery.
    pub preview: bool,
    /// Explicit user override: keep a best-effort alignment even when
    /// the note-level reliability guard fails.
    pub allow_unreliable_alignment: bool,
    /// GoHighLevel Media Library upload requested for this render.
    pub ghl_upload_media: bool,
    /// JSON array of GHL Social Planner account ids when a scheduled post
    /// was requested (`NULL` otherwise).
    pub ghl_social_account_ids_json: Option<String>,
    /// Caption for the scheduled GHL social post.
    pub ghl_social_caption: Option<String>,
    /// When the GHL social post should publish (UTC).
    pub ghl_social_schedule_at: Option<DateTime<Utc>>,
    /// GHL post format: `post` or `reel`.
    pub ghl_social_post_type: String,
    /// GHL user id of the person who requested the export, passed to
    /// Social Planner when creating the post.
    pub ghl_user_id: Option<String>,
    /// Overall GoHighLevel delivery state (`none`, `pending`, `queued`,
    /// `uploading`, `scheduling`, `completed`, `failed`).
    pub ghl_delivery_status: String,
    /// Summary error for the overall GoHighLevel delivery.
    pub ghl_delivery_error: Option<String>,
    /// Media Library upload state (`none`, `pending`, `uploading`,
    /// `uploaded`, `failed`).
    pub ghl_media_status: String,
    pub ghl_media_file_id: Option<String>,
    pub ghl_media_url: Option<String>,
    pub ghl_media_error: Option<String>,
    /// Scheduled social post state (`none`, `pending`, `scheduling`,
    /// `scheduled`, `failed`).
    pub ghl_social_status: String,
    pub ghl_social_post_id: Option<String>,
    pub ghl_social_error: Option<String>,
    pub ghl_delivery_updated_at: Option<DateTime<Utc>>,
    pub status: String,
    pub progress_json: Option<String>,
    pub error: Option<String>,
    pub result_key: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Render {
    pub fn is_terminal(&self) -> bool {
        status_is_terminal(&self.status)
    }
}

/// The fields a render row that created in response carries; request
/// bodies are separate (see `api`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderInput {
    pub score_asset_id: String,
    pub recording_asset_id: String,
    pub style: Option<String>,
    pub theme: Option<serde_json::Value>,
    pub start_sec: Option<f64>,
    pub end_sec: Option<f64>,
    pub band: Option<serde_json::Value>,
    pub opacity: Option<f64>,
    /// Requested delivery size in pixels; both fields go together.
    pub output_width: Option<u32>,
    pub output_height: Option<u32>,
    /// Normalized region of the source video to export (x/y/width/height
    /// in 0..=1). `None` keeps the whole source frame.
    pub crop: Option<serde_json::Value>,
    /// Moving crop-frame keyframes: `[{time, x, y, width, height}, …]`
    /// sorted by increasing time (recording seconds). Non-empty keyframes
    /// take precedence over `crop`.
    pub crop_keyframes: Option<serde_json::Value>,
    /// Optional background asset (image or video) replacing the
    /// recording's video picture in the export and preview.
    pub background_asset_id: Option<String>,
    /// Optional GoHighLevel delivery: upload the finished video to the
    /// tenant's GHL Media Library and/or schedule a GHL Social Planner
    /// post that uses it. Ignored/forbidden for quick drafts.
    #[serde(default)]
    pub ghl: Option<GhlDeliveryInput>,
    /// Falling-notes visual variant: `classic`, `neon`, `minimal`, or `rousseau`.
    pub falling_style: Option<String>,
    /// Seconds from the start of the rendered video after which the
    /// visualization fades out and `timeout_text` appears. `None` keeps
    /// the visualization for the whole video.
    pub timeout_sec: Option<f64>,
    /// Custom promo text shown after the timeout (newlines separate
    /// paragraphs). Ignored when `timeout_sec` is `None`.
    pub timeout_text: Option<String>,
    /// Size multiplier for the timeout promo text (0.25–4.0, default 1.0).
    pub timeout_text_scale: Option<f64>,
    /// Timeout promo font style: `bold`, `regular`, `italic`, or `bold-italic`.
    pub timeout_text_style: Option<String>,
    /// Timeout promo text color as a hex string (`#RRGGBB`).
    pub timeout_text_color: Option<String>,
    /// Horizontal centre of the promo card, normalized 0.0–1.0
    /// (`0.5` = centered).
    pub timeout_text_x: Option<f64>,
    /// Vertical centre of the promo card, normalized 0.0–1.0
    /// (`0.5` = centered).
    pub timeout_text_y: Option<f64>,
    /// Quick low-res draft for the settings loop; default full quality.
    #[serde(default)]
    pub preview: bool,
    /// Explicit user override: keep a best-effort alignment even when
    /// the note-level reliability guard fails. Defaults to false.
    #[serde(default)]
    pub allow_unreliable_alignment: bool,
}

/// GoHighLevel delivery options on a render request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GhlDeliveryInput {
    /// Upload the finished video to the tenant's GHL Media Library.
    /// Automatically true when `social_post` is set, because Social
    /// Planner posts need a GHL-hosted media URL.
    #[serde(default)]
    pub upload_media: bool,
    /// Schedule a GoHighLevel Social Planner post using the uploaded
    /// video.
    #[serde(default)]
    pub social_post: Option<GhlSocialPostInput>,
}

/// One scheduled GoHighLevel social post.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GhlSocialPostInput {
    /// GHL Social Planner account ids (from `GET /social-media-posting/…/accounts`).
    pub account_ids: Vec<String>,
    /// Post caption (may be empty).
    #[serde(default)]
    pub caption: String,
    /// RFC 3339 timestamp; converted to UTC and stored as `TIMESTAMPTZ`.
    pub schedule_at: String,
    /// `post` (default) or `reel`.
    #[serde(default = "default_ghl_post_type")]
    pub post_type: String,
}

pub fn default_ghl_post_type() -> String {
    "post".to_string()
}

/// Normalized GoHighLevel delivery request ready for the `renders` row.
#[derive(Debug, Clone, PartialEq)]
pub struct GhlDeliveryPlan {
    pub upload_media: bool,
    pub social_account_ids: Option<Vec<String>>,
    pub social_caption: Option<String>,
    pub social_schedule_at: Option<DateTime<Utc>>,
    pub social_post_type: String,
}

/// One tenant: a GHL `location_id` in production, the `local` tenant in
/// dev. Carries its GHL OAuth tokens so later API calls (refresh,
/// notifications) can act as the tenant.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Tenant {
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub ghl_access_token: Option<String>,
    pub ghl_refresh_token: Option<String>,
    pub ghl_expires_at: Option<DateTime<Utc>>,
    pub ghl_scope: Option<String>,
    /// GHL company (agency) id when the connection came from a Company
    /// token; needed to mint Location tokens for sub-account APIs.
    pub ghl_company_id: Option<String>,
    /// Company refresh token kept alongside a minted Location token so a
    /// new Location token can be minted if the Location refresh expires.
    pub ghl_company_refresh_token: Option<String>,
    pub status: String,
}

/// One user of the app, attached to a tenant. `ghl_user_id` is the GHL
/// user identity (NULL for the built-in dev user); sessions carry the
/// row's `id`.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct User {
    pub id: String,
    pub tenant_id: String,
    pub ghl_user_id: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub last_login_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// One filed issue/feature request. The full report bundle lives in
/// object storage under `report_key`/`markdown_key`/`screenshot_key`;
/// this row is what the review list reads.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct FeedbackRow {
    pub id: String,
    pub tenant_id: String,
    pub user_id: Option<String>,
    pub project_id: Option<String>,
    pub render_id: Option<String>,
    pub kind: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub report_key: String,
    pub markdown_key: String,
    pub screenshot_key: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_terminal_set_is_exact() {
        assert!(status_is_terminal(STATUS_COMPLETED));
        assert!(status_is_terminal(STATUS_FAILED));
        assert!(status_is_terminal(STATUS_CANCELLED));
        assert!(!status_is_terminal(STATUS_QUEUED));
        assert!(!status_is_terminal(STATUS_RUNNING));
        assert!(!status_is_terminal(STATUS_CANCELLING));
    }

    #[test]
    fn kind_inference_pdfs_go_to_omr_everything_else_records() {
        assert_eq!(infer_kind("pdf"), KIND_SCORE);
        assert_eq!(infer_kind("PDF"), KIND_SCORE);
        assert_eq!(infer_kind("mp4"), KIND_RECORDING);
        assert_eq!(infer_kind("wav"), KIND_RECORDING);
        assert_eq!(infer_kind("mp4"), KIND_RECORDING);
        assert_eq!(infer_kind("jpeg"), KIND_BACKGROUND);
        assert_eq!(infer_kind("PNG"), KIND_BACKGROUND);
        assert_eq!(infer_kind("webp"), KIND_BACKGROUND);
    }
}
