//! Shared application operations used by both the HTTP handlers and the
//! MCP tool surface. Keeping validation, rate limiting and row writes here
//! means a chat-bot export follows the exact same rules as one created in
//! the web app.

use chrono::Utc;
use scoreline_core::{
    Color, CropKeyframe, FallingStyle, Theme, TimeoutTextStyle, DEFAULT_TIMEOUT_TEXT_SCALE,
    DEFAULT_TIMEOUT_TEXT_X, DEFAULT_TIMEOUT_TEXT_Y, TIMEOUT_TEXT_SCALE_MAX, TIMEOUT_TEXT_SCALE_MIN,
};

use crate::auth::AuthContext;
use crate::error::ApiError;
use crate::ghl;
use crate::models::{
    default_ghl_post_type, Asset, Project, Render, RenderInput, GHL_DELIVERY_COMPLETED,
    GHL_DELIVERY_NONE, GHL_DELIVERY_PENDING, KIND_BACKGROUND, KIND_RECORDING, KIND_SCORE,
};
use crate::AppState;

/// Upper bound on moving crop-frame keyframes in one render request.
pub const MAX_CROP_KEYFRAMES: usize = 500;

/// Enforces the per-tenant mutation budget; returns 429 with a retry hint.
pub fn check_rate(state: &AppState, tenant_id: &str, action: &str) -> Result<(), ApiError> {
    state
        .rate_limiter
        .check(tenant_id, action)
        .map_err(|retry_after| {
            ApiError::TooManyRequests(format!("rate limit exceeded; try again in {retry_after}s"))
        })
}

/// Every project-scoped operation checks the project is the tenant's —
/// foreign rows read as "not found", never as a leak.
pub async fn ensure_project(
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

pub async fn fetch_asset_kind(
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

/// Validates moving output-frame keyframes and canonicalizes them to the
/// JSON string stored on the render row: finite non-negative times in
/// strictly increasing order, each rectangle normalized inside 0..1.
pub fn validate_crop_keyframes(
    value: Option<serde_json::Value>,
) -> Result<Option<String>, ApiError> {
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

/// Serializes an optional validated JSON override back to its string
/// (overrides are stored as raw JSON strings the worker reparses).
/// Rejects values that don't deserialize to the typed model.
pub fn validate_override<T: serde::de::DeserializeOwned + serde::Serialize>(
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

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

pub async fn create_project(
    state: &AppState,
    ctx: &AuthContext,
    name: &str,
) -> Result<Project, ApiError> {
    check_rate(state, ctx.tenant_id(), "projects")?;
    let name = name.trim();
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
    Ok(row)
}

pub async fn list_projects(state: &AppState, ctx: &AuthContext) -> Result<Vec<Project>, ApiError> {
    let rows = sqlx::query_as::<_, Project>(
        "SELECT * FROM projects WHERE tenant_id = $1 ORDER BY created_at DESC",
    )
    .bind(ctx.tenant_id())
    .fetch_all(&state.db)
    .await?;
    Ok(rows)
}

pub async fn list_assets(
    state: &AppState,
    tenant_id: &str,
    project_id: &str,
) -> Result<Vec<Asset>, ApiError> {
    ensure_project(state, tenant_id, project_id).await?;
    let rows = sqlx::query_as::<_, Asset>(
        "SELECT * FROM assets WHERE project_id = $1 AND tenant_id = $2 ORDER BY created_at DESC",
    )
    .bind(project_id)
    .bind(tenant_id)
    .fetch_all(&state.db)
    .await?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Renders
// ---------------------------------------------------------------------------

/// Validates and inserts a render job. The returned row is the durable
/// queue entry the worker will pick up; callers wrap it as needed.
pub async fn create_render(
    state: &AppState,
    ctx: &AuthContext,
    project_id: &str,
    body: RenderInput,
) -> Result<Render, ApiError> {
    let tenant_id = ctx.tenant_id();
    ensure_project(state, tenant_id, project_id).await?;
    check_rate(state, tenant_id, "renders")?;

    let score_kind = fetch_asset_kind(state, tenant_id, project_id, &body.score_asset_id).await?;
    if score_kind != KIND_SCORE {
        return Err(ApiError::BadRequest(
            "score_asset_id must reference a PDF asset".into(),
        ));
    }
    let recording_kind =
        fetch_asset_kind(state, tenant_id, project_id, &body.recording_asset_id).await?;
    if recording_kind != KIND_RECORDING {
        return Err(ApiError::BadRequest(
            "recording_asset_id must reference a recording asset".into(),
        ));
    }
    if let Some(background_id) = body.background_asset_id.as_deref() {
        let background_kind = fetch_asset_kind(state, tenant_id, project_id, background_id).await?;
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
                "falling_style must be 'classic', 'neon', 'minimal', or 'rousseau', got {value}"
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

    let ghl_plan = ghl::normalize_delivery_input(body.ghl.clone(), body.preview, Utc::now())
        .map_err(ApiError::BadRequest)?;
    if ghl_plan.is_some() {
        let connected = ghl::tenant_has_ghl_connection(&state.db, tenant_id).await?;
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
                    .bind(tenant_id)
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
    let ghl_delivery_updated_at = ghl_plan.is_some().then(Utc::now);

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
            .bind(tenant_id)
            .fetch_optional(&mut *tx)
            .await?;
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM renders
          WHERE tenant_id = $1 AND status IN ('queued', 'running', 'cancelling')",
    )
    .bind(tenant_id)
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
             ghl_delivery_updated_at, allow_unreliable_alignment)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, $30, $31, $32, $33, $34, $35, $36)
         RETURNING *",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(tenant_id)
    .bind(project_id)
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
    .bind(body.allow_unreliable_alignment)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

pub async fn list_renders(
    state: &AppState,
    tenant_id: &str,
    project_id: &str,
) -> Result<Vec<Render>, ApiError> {
    let rows = sqlx::query_as::<_, Render>(
        "SELECT * FROM renders WHERE project_id = $1 AND tenant_id = $2 ORDER BY created_at DESC",
    )
    .bind(project_id)
    .bind(tenant_id)
    .fetch_all(&state.db)
    .await?;
    Ok(rows)
}

pub async fn get_render(
    state: &AppState,
    tenant_id: &str,
    project_id: &str,
    render_id: &str,
) -> Result<Render, ApiError> {
    sqlx::query_as::<_, Render>(
        "SELECT * FROM renders WHERE id = $1 AND project_id = $2 AND tenant_id = $3",
    )
    .bind(render_id)
    .bind(project_id)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)
}

pub async fn cancel_render(
    state: &AppState,
    tenant_id: &str,
    project_id: &str,
    render_id: &str,
) -> Result<Render, ApiError> {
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
    .bind(render_id)
    .bind(project_id)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| {
        ApiError::BadRequest("render is not queued/running (already terminal or unknown)".into())
    })?;
    Ok(row)
}

/// Re-queues GoHighLevel delivery for a completed export. An already
/// uploaded Media Library file is reused; a failed social post is retried
/// without re-encoding the video.
pub async fn retry_ghl_delivery(
    state: &AppState,
    ctx: &AuthContext,
    project_id: &str,
    render_id: &str,
    schedule_at: Option<String>,
) -> Result<Render, ApiError> {
    let tenant_id = ctx.tenant_id();
    check_rate(state, tenant_id, "renders")?;
    let render = get_render(state, tenant_id, project_id, render_id).await?;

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
    let new_schedule = match schedule_at.as_deref() {
        Some(raw) => {
            if !social_requested {
                return Err(ApiError::BadRequest(
                    "This export has no scheduled social post to reschedule.".into(),
                ));
            }
            Some(ghl::parse_retry_schedule(raw, Utc::now()).map_err(ApiError::BadRequest)?)
        }
        None => None,
    };
    let connected = ghl::tenant_has_ghl_connection(&state.db, tenant_id).await?;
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
    .bind(render_id)
    .bind(project_id)
    .bind(tenant_id)
    .bind(media_status)
    .bind(social_status)
    .bind(new_schedule)
    .fetch_optional(&state.db)
    .await?
    .ok_or(ApiError::NotFound)?;
    Ok(updated)
}
