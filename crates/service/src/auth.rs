//! Authentication for the web API.
//!
//! Two authenticators, both resolving to a [`AuthContext`] the API's
//! guard middleware attaches to every request:
//!
//! 1. **Session cookie** (production): an httpOnly JWT (HS256) issued
//!    at login. Clients log in with their GoHighLevel account — the
//!    GHL Marketplace authorization-code flow is implemented here but
//!    stays dormant until `GHL_CLIENT_ID`/`GHL_CLIENT_SECRET` exist.
//! 2. **API key fallback** (dev/tooling): Phase-1 `X-Api-Key`, mapped
//!    to the `local` tenant.
//!
//! While the GHL credentials are unset, `POST /api/auth/dev`
//! (gated by `SCORELINE_AUTH_DEV=true`) issues a session for the
//! built-in dev user so the whole stack except the real OAuth round
//! trip can be exercised.

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use chrono::{TimeDelta, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;

use crate::config::Config;
use crate::db::LOCAL_TENANT;
use crate::error::ApiError;
use crate::models::User;
use crate::AppState;

// ---------------------------------------------------------------------------
// Cookies & session tokens
// ---------------------------------------------------------------------------

/// Name of the httpOnly session cookie.
pub const SESSION_COOKIE: &str = "scoreline_session";
/// Short-lived CSRF token cookie for the OAuth state round trip.
pub const OAUTH_STATE_COOKIE: &str = "scoreline_oauth_state";
/// Short-lived cookie tying a pending sign-in to this browser while the
/// user chooses which installed GoHighLevel workspace to open.
pub const OAUTH_PENDING_COOKIE: &str = "scoreline_oauth_pending";
/// Sessions last 30 days.
const SESSION_LIFETIME_SECS: i64 = 30 * 24 * 60 * 60;
/// OAuth state must be redeemed within 10 minutes.
const STATE_LIFETIME_SECS: i64 = 600;
/// A pending workspace choice likewise expires after 10 minutes.
const PENDING_LIFETIME_SECS: i64 = 600;
/// `Version` header for the GHL profile lookups (`/locations/{id}`,
/// `/users/{id}`). The OAuth token endpoint itself takes no Version.
const GHL_API_VERSION: &str = "v3";
/// Sub-account (location) installs exchange their code for a Location
/// token; the marketplace app is configured with Target User: Sub-account.
const GHL_USER_TYPE: &str = "Location";

/// What a session authorizes: the user and the tenant (GHL `location_id`
/// or `local` in dev) all their rows hang off.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionClaims {
    /// users.id
    pub sub: String,
    /// tenants.id — the scoping key for every resource.
    pub tenant: String,
    /// Display name (for the UI; never trusted for authorization).
    pub name: String,
    #[serde(default)]
    pub email: Option<String>,
    pub iat: i64,
    pub exp: i64,
}

/// The authenticated identity a handler sees. Handlers never read this
/// directly — the guard inserts it into request extensions and handlers
/// take it as `Extension<AuthContext>`.
#[derive(Debug, Clone)]
pub enum AuthContext {
    /// Browser session issued at login.
    Session {
        user_id: String,
        tenant_id: String,
        name: String,
        email: Option<String>,
    },
    /// Tenant-scoped bearer token created for an external MCP client
    /// (a team member's chat bot). Carries the creating user so GHL
    /// Social Planner posts keep their author.
    McpToken {
        token_id: String,
        user_id: Option<String>,
        tenant_id: String,
    },
    /// Phase-1 API key fallback; everything scopes to the `local` tenant.
    ApiKey,
}

impl AuthContext {
    /// The tenant every row touched by this request belongs to.
    pub fn tenant_id(&self) -> &str {
        match self {
            Self::Session { tenant_id, .. } | Self::McpToken { tenant_id, .. } => tenant_id,
            Self::ApiKey => LOCAL_TENANT,
        }
    }

    /// The signed-in user's id, when the credential carries one (the API
    /// key fallback has no user).
    pub fn user_id(&self) -> Option<&str> {
        match self {
            Self::Session { user_id, .. } => Some(user_id),
            Self::McpToken { user_id, .. } => user_id.as_deref(),
            Self::ApiKey => None,
        }
    }

    /// True for a browser session or the shared tooling key. MCP tokens
    /// are deliberately excluded from minting/list/revoking more tokens.
    pub fn can_manage_mcp_tokens(&self) -> bool {
        matches!(self, Self::Session { .. } | Self::ApiKey)
    }
}

/// Prefix for tenant-scoped MCP bearer tokens. The prefix makes tokens
/// easy to recognize (and to scrub from logs) without being secret.
pub const MCP_TOKEN_PREFIX: &str = "slmcp_";

/// Generates a fresh MCP token: `slmcp_` followed by 64 hex characters
/// (256 bits from two v4 UUIDs).
pub fn generate_mcp_token() -> String {
    format!(
        "{MCP_TOKEN_PREFIX}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// SHA-256 hex digest stored in `mcp_tokens.token_hash`.
pub fn hash_mcp_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Short, non-secret display prefix for the token list UI.
pub fn mcp_token_preview(token: &str) -> String {
    let short: String = token.chars().take(MCP_TOKEN_PREFIX.len() + 8).collect();
    format!("{short}…")
}

/// Signed claims for a time-limited render output link returned to an
/// MCP client (or anyone the link is shared with).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputShareClaims {
    /// Always `render_output`; separates these links from session JWTs.
    pub typ: String,
    /// tenants.id that owns the render.
    pub tenant: String,
    pub project: String,
    pub render: String,
    pub iat: i64,
    pub exp: i64,
}

/// Signs a time-limited download/playback link for a finished render.
pub fn issue_output_share(
    secret: &str,
    tenant_id: &str,
    project_id: &str,
    render_id: &str,
    ttl_secs: i64,
) -> Result<String, ApiError> {
    let now = Utc::now().timestamp();
    let claims = OutputShareClaims {
        typ: "render_output".into(),
        tenant: tenant_id.to_string(),
        project: project_id.to_string(),
        render: render_id.to_string(),
        iat: now,
        exp: now + ttl_secs.max(60),
    };
    jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|error| ApiError::Internal(format!("signing output link: {error}")))
}

/// Verifies a render output share token.
pub fn verify_output_share(secret: &str, token: &str) -> Result<OutputShareClaims, ApiError> {
    let claims = jsonwebtoken::decode::<OutputShareClaims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &Validation::new(Algorithm::HS256),
    )
    .map_err(|_| ApiError::Unauthorized)?
    .claims;
    if claims.typ != "render_output" {
        return Err(ApiError::Unauthorized);
    }
    Ok(claims)
}

/// True when a request came directly from a loopback origin
/// (`localhost`, `*.localhost`, `127.0.0.1`, or `::1`) and carries no
/// forwarding headers. This keeps the dev login local-only even when
/// `SCORELINE_AUTH_DEV=true` is set for development: on the public
/// hostname (Cloudflare tunnel, Caddy, any reverse proxy) `/health`
/// reports `dev: false` and `POST /api/auth/dev` returns 404.
pub fn is_loopback_request(headers: &HeaderMap, uri: &Uri) -> bool {
    if ["x-forwarded-for", "forwarded", "cf-connecting-ip", "cf-ray"]
        .iter()
        .any(|name| headers.contains_key(*name))
    {
        return false;
    }
    let raw = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| uri.authority().map(|authority| authority.as_str()));
    let Some(raw) = raw else {
        return false;
    };
    let host = if let Some(rest) = raw.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else if raw.matches(':').count() == 1 {
        raw.split(':').next().unwrap_or("")
    } else {
        raw
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost") || host == "127.0.0.1" || host == "::1"
}

/// Signs a session JWT.
pub fn issue_session(secret: &str, claims: &SessionClaims) -> Result<String, ApiError> {
    jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|error| ApiError::Internal(format!("signing session: {error}")))
}

/// Verifies a session JWT (signature + `exp`). Any invalid token is
/// simply unauthenticated.
pub fn verify_session(secret: &str, token: &str) -> Result<SessionClaims, ApiError> {
    jsonwebtoken::decode::<SessionClaims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &Validation::new(Algorithm::HS256),
    )
    .map(|data| data.claims)
    .map_err(|_| ApiError::Unauthorized)
}

/// Reads and validates the session cookie, if present.
pub fn read_session(secret: &str, headers: &HeaderMap) -> Option<SessionClaims> {
    let token = read_cookie(headers, SESSION_COOKIE)?;
    verify_session(secret, &token).ok()
}

/// Extracts one cookie's value from a request. Rejects `[`/`]`-bracket
/// syntax (we never set it) to keep the parser honest.
pub fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    cookies.split(';').find_map(|pair| {
        let (key, value) = pair.trim().split_once('=')?;
        (key == name).then(|| value.to_string())
    })
}

fn attach_cookie(response: &mut Response, name: &str, value: &str, max_age: i64, secure: bool) {
    let mut cookie = format!("{name}={value}; Max-Age={max_age}; Path=/; HttpOnly; SameSite=Lax");
    if secure {
        cookie.push_str("; Secure");
    }
    if let Ok(value) = header::HeaderValue::from_str(&cookie) {
        // Append, never insert: one response often carries both the
        // session cookie and the state-cookie clear.
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}

/// Attaches the session cookie to a login response.
pub fn set_session_cookie(response: &mut Response, token: &str, secure: bool) {
    attach_cookie(
        response,
        SESSION_COOKIE,
        token,
        SESSION_LIFETIME_SECS,
        secure,
    );
}

/// Expires the session cookie (logout).
pub fn clear_session_cookie(response: &mut Response, secure: bool) {
    attach_cookie(response, SESSION_COOKIE, "", 0, secure);
}

fn set_state_cookie(response: &mut Response, token: &str, secure: bool) {
    attach_cookie(
        response,
        OAUTH_STATE_COOKIE,
        token,
        STATE_LIFETIME_SECS,
        secure,
    );
}

fn clear_state_cookie(response: &mut Response, secure: bool) {
    attach_cookie(response, OAUTH_STATE_COOKIE, "", 0, secure);
}

fn set_pending_cookie(response: &mut Response, token: &str, secure: bool) {
    attach_cookie(
        response,
        OAUTH_PENDING_COOKIE,
        token,
        PENDING_LIFETIME_SECS,
        secure,
    );
}

fn clear_pending_cookie(response: &mut Response, secure: bool) {
    attach_cookie(response, OAUTH_PENDING_COOKIE, "", 0, secure);
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct LoginQuery {
    /// `scope=export` adds the GHL Media Library + Social Planner scopes
    /// to the authorize request (used by the Export panel's reconnect
    /// button so existing deployments can grant them on demand).
    #[serde(default)]
    pub scope: Option<String>,
    /// `flow=agency` selects GHL's v2 reconnect/workspace chooser. The
    /// default is the account-user flow: GHL's standard OAuth chooser
    /// without `reconnect=true`, which is the only flow location-only
    /// users can complete (GHL's reconnect screen asks them to load
    /// agency sub-accounts and fails).
    #[serde(default)]
    pub flow: Option<String>,
}

/// Starts the GHL OAuth dance: returns the marketplace authorize URL the
/// browser should navigate to (and sets the CSRF state cookie).
pub async fn login(
    State(state): State<AppState>,
    Query(query): Query<LoginQuery>,
) -> Result<Response, ApiError> {
    let config = &*state.config;
    let client_id = config
        .ghl_client_id
        .clone()
        .ok_or_else(|| ApiError::BadRequest("GoHighLevel OAuth is not configured".into()))?;
    if config.ghl_client_secret.is_none() {
        return Err(ApiError::BadRequest(
            "GoHighLevel OAuth is not configured (GHL_CLIENT_SECRET missing)".into(),
        ));
    }

    // 32 random hex bytes; the callback must echo it back (CSRF).
    let state_token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let agency_flow = query
        .flow
        .as_deref()
        .is_some_and(|flow| flow.eq_ignore_ascii_case("agency"));
    let scope = if query
        .scope
        .as_deref()
        .is_some_and(|scope| scope.eq_ignore_ascii_case("export"))
    {
        crate::ghl::scope_with_export_scopes(&config.ghl_scope)
    } else {
        config.ghl_scope.clone()
    };
    let url = if agency_flow {
        build_authorize_url(
            &config.ghl_marketplace_base,
            &client_id,
            &config.ghl_redirect_uri,
            &scope,
            &state_token,
            config.ghl_version_id.as_deref(),
        )?
        .to_string()
    } else {
        let account_scope = crate::ghl::scope_for_account_login(&scope);
        build_account_authorize_url(
            &config.ghl_marketplace_base,
            &client_id,
            &config.ghl_redirect_uri,
            &account_scope,
            &state_token,
            config.ghl_version_id.as_deref(),
        )?
    };

    let mut response = Json(json!({ "url": url.as_str() })).into_response();
    set_state_cookie(&mut response, &state_token, config.cookie_secure);
    Ok(response)
}

/// Builds the marketplace chooselocation URL for the agency/workspace flow.
/// `loginWindowOpenMode=self` keeps the consent/login flow in the same tab
/// the app started it in (GHL otherwise opens a new tab when the user needs
/// to log in). `reconnect=true` selects GHL's account-picker/reconnect flow,
/// which stays usable when the app is already installed on a sub-account
/// (including reconnecting installed sub-accounts and installing on new
/// ones). That reconnect screen is agency-only in practice: location-scoped
/// users land on a sub-account picker that fails with "Failed to load
/// locations", so account sign-in uses [`build_account_authorize_url`].
fn build_authorize_url(
    marketplace_base: &str,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    state: &str,
    version_id: Option<&str>,
) -> Result<Url, ApiError> {
    let base = marketplace_base.trim_end_matches('/');
    let mut url = Url::parse(&format!("{base}/v2/oauth/chooselocation"))
        .map_err(|error| ApiError::Internal(format!("bad GHL_AUTHORIZE_URL: {error}")))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", scope)
            .append_pair("state", state)
            .append_pair("loginWindowOpenMode", "self")
            .append_pair("reconnect", "true");
        if let Some(version_id) = version_id.map(str::trim).filter(|value| !value.is_empty()) {
            query.append_pair("version_id", version_id);
        }
    }
    Ok(url)
}

/// Builds the standard OAuth chooser URL a location-scoped user can
/// complete. It is GHL's v1 `/oauth/chooselocation` flow (no
/// `reconnect=true`), wrapped in `/oauth/login?mktph=...` so GHL signs the
/// user in first and then returns them to the chooser. The legacy chooser
/// opens the account picker and authorizes the selected location even when
/// Scoreline is already installed there; the v2 reconnect screen instead
/// asks location users to load agency sub-accounts and fails.
///
/// `scope` must not include agency-only permissions (see
/// [`crate::ghl::scope_for_account_login`]).
fn build_account_authorize_url(
    marketplace_base: &str,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    state: &str,
    version_id: Option<&str>,
) -> Result<String, ApiError> {
    let base = marketplace_base.trim_end_matches('/');
    let mut chooser = Url::parse(&format!("{base}/oauth/chooselocation"))
        .map_err(|error| ApiError::Internal(format!("bad GHL_AUTHORIZE_URL: {error}")))?;
    {
        let mut query = chooser.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", scope)
            .append_pair("state", state)
            .append_pair("loginWindowOpenMode", "self");
        if let Some(version_id) = version_id.map(str::trim).filter(|value| !value.is_empty()) {
            query.append_pair("version_id", version_id);
        }
    }
    // GHL's `/oauth/login?mktph=` expects raw standard base64 in the query
    // string (the page reads it with a regex, not URLSearchParams), so build
    // this URL with format! rather than query_pairs_mut.
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(chooser.as_str());
    Ok(format!("{base}/oauth/login?mktph={encoded}"))
}

/// The marketplace redirects here with `code` (+ `location` and the CSRF
/// `state`). Exchanges the code, learns who the user is, upserts their
/// tenant/location and user row, issues a session, and lands the browser
/// back on the app. Any failure redirects back to the login page with a
/// readable `login_error` instead of stranding the user on raw JSON.
pub async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<CallbackParams>,
) -> Response {
    let config = state.config.clone();
    match complete_callback(&state, &headers, params).await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(error = %error, "GoHighLevel sign-in failed");
            let message = match &error {
                ApiError::BadRequest(message) => message.clone(),
                _ => "Sign-in failed because of a server error. Please try again.".into(),
            };
            let mut response = redirect_to_app(&config, &[("login_error", message.as_str())]);
            clear_state_cookie(&mut response, config.cookie_secure);
            clear_pending_cookie(&mut response, config.cookie_secure);
            response
        }
    }
}

fn redirect_to_app(config: &Config, params: &[(&str, &str)]) -> Response {
    let base = format!("{}/", config.app_url.trim_end_matches('/'));
    let mut url =
        Url::parse(&base).unwrap_or_else(|_| Url::parse("http://localhost/").expect("static URL"));
    if !params.is_empty() {
        let mut query = url.query_pairs_mut();
        for (key, value) in params {
            query.append_pair(key, value);
        }
    }
    Redirect::to(url.as_str()).into_response()
}

async fn complete_callback(
    state: &AppState,
    headers: &HeaderMap,
    params: CallbackParams,
) -> Result<Response, ApiError> {
    let config = &*state.config;
    let client_id = config
        .ghl_client_id
        .clone()
        .ok_or_else(|| ApiError::BadRequest("GoHighLevel login is not configured".into()))?;
    let client_secret = config
        .ghl_client_secret
        .clone()
        .ok_or_else(|| ApiError::BadRequest("GoHighLevel login is not configured".into()))?;

    if let Some(error) = params.error.as_deref().filter(|value| !value.is_empty()) {
        let detail = params
            .error_description
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(error);
        return Err(ApiError::BadRequest(format!(
            "GoHighLevel sign-in was not completed: {detail}"
        )));
    }

    // The CSRF state cookie must exist and match the callback's state.
    let expected = read_cookie(headers, OAUTH_STATE_COOKIE).ok_or_else(|| {
        ApiError::BadRequest("Sign-in session expired. Start again from the login page.".into())
    })?;
    if params.state.as_deref() != Some(expected.as_str()) {
        return Err(ApiError::BadRequest(
            "Sign-in security check failed (OAuth state mismatch). Start again from the login page."
                .into(),
        ));
    }

    let code = params
        .code
        .clone()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ApiError::BadRequest("GoHighLevel did not return an authorization code.".into())
        })?;

    let tokens = exchange_code(state, &client_id, &client_secret, &code).await?;
    tracing::info!(
        user_type = ?tokens.user_type,
        location_id = ?tokens.location_id,
        company_id = ?tokens.company_id,
        approved_locations = ?tokens.approved_locations,
        is_bulk_installation = tokens.is_bulk_installation,
        approve_all_locations = tokens.approve_all_locations,
        install_to_future_locations = tokens.install_to_future_locations,
        scope = ?tokens.scope,
        "GHL OAuth token exchange succeeded"
    );

    let resolution =
        resolve_location_id(state, &tokens, &client_id, params.location.as_deref()).await?;
    let mut response = match resolution {
        LocationResolution::One(location_id) => {
            let session =
                finish_sign_in(state, sign_in_material_from_tokens(&tokens), &location_id).await?;
            let token = issue_session(&config.session_secret, &session)?;
            let mut response = redirect_to_app(config, &[("signed_in", "1")]);
            set_session_cookie(&mut response, &token, config.cookie_secure);
            response
        }
        LocationResolution::Choose(workspaces) => {
            let company_id = tokens
                .company_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    ApiError::BadRequest(
                        "GoHighLevel did not return an agency id for the workspace choice.".into(),
                    )
                })?;
            let pending_id =
                create_pending_login(state, &tokens, company_id, &workspaces).await?;
            tracing::info!(
                workspaces = workspaces.len(),
                "GoHighLevel sign-in has multiple installed workspaces; asking the user to choose"
            );
            let mut response = redirect_to_app(config, &[("choose_workspace", "1")]);
            // Never let the previous tenant's session bypass the chooser:
            // the user explicitly asked to sign in to a workspace.
            clear_session_cookie(&mut response, config.cookie_secure);
            set_pending_cookie(&mut response, &pending_id, config.cookie_secure);
            response
        }
    };
    clear_state_cookie(&mut response, config.cookie_secure);
    Ok(response)
}

/// One selectable workspace option returned to the browser while choosing
/// which GoHighLevel sub-account to open.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceOption {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct PendingWorkspacesResponse {
    pub workspaces: Vec<WorkspaceOption>,
}

#[derive(Debug, Deserialize)]
pub struct ChooseWorkspaceRequest {
    pub location_id: String,
}

/// Lists the installed GoHighLevel workspaces for the browser's pending
/// sign-in. Requires the short-lived pending cookie set by the callback.
pub async fn pending_workspaces(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<PendingWorkspacesResponse>, ApiError> {
    let pending_id = read_cookie(&headers, OAUTH_PENDING_COOKIE)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ApiError::BadRequest(
                "No GoHighLevel sign-in is waiting for a workspace choice. Start again from the login page."
                    .into(),
            )
        })?;
    let pending = load_pending_login(&state, &pending_id).await?;
    let workspaces = parse_pending_workspaces(&pending.locations_json)?;
    Ok(Json(PendingWorkspacesResponse { workspaces }))
}

/// Completes a pending sign-in under the workspace the user picked.
pub async fn choose_workspace(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ChooseWorkspaceRequest>,
) -> Result<Response, ApiError> {
    let pending_id = read_cookie(&headers, OAUTH_PENDING_COOKIE)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            ApiError::BadRequest(
                "Workspace selection expired. Start sign-in again from the login page.".into(),
            )
        })?;
    let pending = load_pending_login(&state, &pending_id).await?;
    let workspaces = parse_pending_workspaces(&pending.locations_json)?;
    let location_id = body.location_id.trim();
    let chosen = workspaces
        .into_iter()
        .find(|workspace| workspace.id == location_id)
        .ok_or_else(|| {
            ApiError::BadRequest(
                "Choose one of the GoHighLevel workspaces from the list. Start sign-in again if the list is out of date."
                    .into(),
            )
        })?;
    let material = SignInMaterial {
        access_token: pending.access_token,
        refresh_token: pending.refresh_token.clone(),
        scope: pending.scope.clone(),
        expires_in: pending
            .access_expires_at
            .map(|expires_at| (expires_at - Utc::now()).num_seconds().max(60)),
        user_id: pending.ghl_user_id.clone(),
        company_id: Some(pending.company_id.clone()),
        company_refresh_token: pending.refresh_token,
        already_location_token: false,
    };
    let session = finish_sign_in(&state, material, &chosen.id).await?;
    sqlx::query("DELETE FROM oauth_pending WHERE id = $1")
        .bind(&pending_id)
        .execute(&state.db)
        .await?;
    let token = issue_session(&state.config.session_secret, &session)?;
    let me = me_response(&state, &session).await?;
    let mut response = Json(me).into_response();
    set_session_cookie(&mut response, &token, state.config.cookie_secure);
    clear_pending_cookie(&mut response, state.config.cookie_secure);
    clear_state_cookie(&mut response, state.config.cookie_secure);
    Ok(response)
}

/// Dev-only, non-GHL login. `POST /api/auth/dev` issues a session for
/// the `local` tenant when `SCORELINE_AUTH_DEV=true` and the request is
/// a direct loopback request. Public origins (tunnels, reverse proxies,
/// forwarded requests) get 404 and never see the dev login button.
pub async fn dev_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    if !state.config.auth_dev || !is_loopback_request(&headers, &uri) {
        return Err(ApiError::NotFound);
    }
    let user = sqlx::query_as::<_, User>(
        "INSERT INTO users (id, tenant_id, ghl_user_id, email, name, last_login_at)
         VALUES ($1, $2, NULL, $3, $4, now())
         ON CONFLICT (id) DO UPDATE SET last_login_at = now()
         RETURNING *",
    )
    .bind("dev-user")
    .bind(LOCAL_TENANT)
    .bind("dev@scoreline.local")
    .bind("Dev User")
    .fetch_one(&state.db)
    .await?;

    let session = build_claims(&user, LOCAL_TENANT);
    let token = issue_session(&state.config.session_secret, &session)?;
    let mut response = Json(me_response(&state, &session).await?).into_response();
    set_session_cookie(&mut response, &token, state.config.cookie_secure);
    Ok(response)
}

/// Who am I? Returns the current session (or 401). The browser calls
/// this on boot to decide between the login screen and the dashboard.
pub async fn me(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<MeResponse>, ApiError> {
    let session =
        read_session(&state.config.session_secret, &headers).ok_or(ApiError::Unauthorized)?;
    let response = me_response(&state, &session).await?;
    Ok(Json(response))
}

/// Logs out by expiring the session cookie. Idempotent.
pub async fn logout(State(state): State<AppState>) -> Response {
    let mut response = Json(json!({ "ok": true })).into_response();
    clear_session_cookie(&mut response, state.config.cookie_secure);
    response
}

// ---------------------------------------------------------------------------
// GHL OAuth plumbing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct CallbackParams {
    pub code: Option<String>,
    pub state: Option<String>,
    /// The location picked on the marketplace's chooselocation screen
    /// (when the callback echoes it; token responses carry it too).
    /// GHL has used both `location` and `locationId` for this echo.
    #[serde(default, alias = "locationId")]
    pub location: Option<String>,
    /// OAuth error fields when consent/authorization failed upstream.
    pub error: Option<String>,
    pub error_description: Option<String>,
}

/// The success body of `POST {token_url}` (authorization-code grant).
#[derive(Debug, Clone, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default, rename = "userType")]
    user_type: Option<String>,
    #[serde(default, rename = "locationId")]
    location_id: Option<String>,
    #[serde(default, rename = "companyId")]
    company_id: Option<String>,
    #[serde(default, rename = "userId")]
    user_id: Option<String>,
    /// Sub-accounts approved in an agency/bulk install.
    #[serde(default, rename = "approvedLocations")]
    approved_locations: Vec<String>,
    #[serde(default, rename = "isBulkInstallation")]
    is_bulk_installation: bool,
    #[serde(default, rename = "approveAllLocations")]
    approve_all_locations: bool,
    #[serde(default, rename = "installToFutureLocations")]
    install_to_future_locations: bool,
}

/// One row of `GET /oauth/installed-locations`.
#[derive(Debug, Clone, Deserialize)]
struct InstalledLocation {
    #[serde(rename = "_id")]
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "isInstalled")]
    is_installed: Option<bool>,
    #[serde(default, rename = "installedAt")]
    installed_at: Option<String>,
}

impl InstalledLocation {
    fn workspace_option(&self) -> WorkspaceOption {
        let name = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("GoHighLevel workspace ({})", self.id));
        WorkspaceOption {
            id: self.id.clone(),
            name,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct InstalledLocationsPagination {
    #[serde(default, rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct InstalledLocationsResponse {
    #[serde(default)]
    items: Vec<InstalledLocation>,
    #[serde(default)]
    pagination: Option<InstalledLocationsPagination>,
}

/// Outcome of mapping an OAuth token to a Scoreline workspace.
enum LocationResolution {
    /// Exactly one sub-account applies: sign straight in.
    One(String),
    /// The token covers several installed sub-accounts: make the user choose.
    Choose(Vec<WorkspaceOption>),
}

/// Row of `oauth_pending`: a browser waiting on a workspace choice.
#[derive(Debug, Clone, sqlx::FromRow)]
struct PendingLogin {
    company_id: String,
    access_token: String,
    access_expires_at: Option<chrono::DateTime<Utc>>,
    refresh_token: Option<String>,
    scope: Option<String>,
    ghl_user_id: Option<String>,
    locations_json: String,
}

/// Everything needed to turn a resolved sub-account into a Scoreline
/// session. Built either from the OAuth token exchange (direct login) or
/// from a pending workspace-choice row.
struct SignInMaterial {
    access_token: String,
    refresh_token: Option<String>,
    scope: Option<String>,
    expires_in: Option<i64>,
    user_id: Option<String>,
    company_id: Option<String>,
    company_refresh_token: Option<String>,
    already_location_token: bool,
}

/// `GET /locations/{locationId}` wraps the location in `{ "location": … }`.
#[derive(Debug, Clone, Deserialize)]
struct LocationEnvelope {
    #[serde(default)]
    location: Option<LocationInfo>,
}

#[derive(Debug, Clone, Deserialize)]
struct LocationInfo {
    #[serde(default)]
    name: Option<String>,
}

/// `GET /users/{userId}` returns the user object directly.
#[derive(Debug, Clone, Deserialize)]
struct UserProfile {
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "firstName")]
    first_name: Option<String>,
    #[serde(default, rename = "lastName")]
    last_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

impl UserProfile {
    fn display_name(&self) -> Option<String> {
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            return Some(name.to_string());
        }
        let combined = [self.first_name.as_deref(), self.last_name.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        (!combined.is_empty()).then_some(combined)
    }
}

/// Pulls a short human-readable message out of a GHL error body.
fn extract_ghl_error(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let candidate = value
        .get("error_description")
        .or_else(|| value.get("message"))
        .or_else(|| value.get("error"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|message| !message.is_empty())?;
    let mut message: String = candidate.chars().take(200).collect();
    if candidate.chars().count() > 200 {
        message.push('…');
    }
    Some(message)
}

async fn exchange_code(
    state: &AppState,
    client_id: &str,
    client_secret: &str,
    code: &str,
) -> Result<TokenResponse, ApiError> {
    let response = state
        .http
        .post(&state.config.ghl_token_url)
        .header(header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code),
            ("redirect_uri", state.config.ghl_redirect_uri.as_str()),
            ("user_type", GHL_USER_TYPE),
        ])
        .send()
        .await
        .map_err(|error| ApiError::Internal(format!("GHL token exchange failed: {error}")))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| ApiError::Internal(format!("reading GHL token response: {error}")))?;
    if !status.is_success() {
        tracing::error!(status = %status, body = %text, "GHL token exchange failed");
        let message = match extract_ghl_error(&text) {
            Some(detail) => format!(
                "GoHighLevel rejected the sign-in (HTTP {}): {detail}",
                status.as_u16()
            ),
            None => format!(
                "GoHighLevel rejected the sign-in (HTTP {}).",
                status.as_u16()
            ),
        };
        return Err(ApiError::BadRequest(message));
    }
    serde_json::from_str(&text)
        .map_err(|error| ApiError::Internal(format!("parsing GHL token response: {error}")))
}

/// Works out which sub-account (tenant) this sign-in belongs to.
///
/// Direct Location tokens carry `locationId`. Agency/bulk installs return a
/// Company token with no `locationId`: prefer the callback's `location` /
/// `locationId`, then a single `approvedLocations` entry. Otherwise list the
/// app's installed sub-accounts (restricted to locations this user can
/// access): one choice signs straight in, while several are handed back to
/// the user instead of guessing the newest install.
async fn resolve_location_id(
    state: &AppState,
    tokens: &TokenResponse,
    client_id: &str,
    callback_location: Option<&str>,
) -> Result<LocationResolution, ApiError> {
    if let Some(location_id) = tokens
        .location_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(LocationResolution::One(location_id.to_string()));
    }
    if let Some(location) = callback_location
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(LocationResolution::One(location.to_string()));
    }
    let approved: Vec<String> = tokens
        .approved_locations
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    if approved.len() == 1 {
        return Ok(LocationResolution::One(approved[0].clone()));
    }

    let company_id = tokens
        .company_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(company_id) = company_id else {
        return Err(ApiError::BadRequest(
            "GoHighLevel did not return a sub-account (location) for this sign-in.".into(),
        ));
    };

    // `oauth.readonly` is an agency-only scope. Account sign-in deliberately
    // omits it so location users can authenticate; an agency-level login
    // that lands on the account path therefore cannot list sub-accounts and
    // should be sent to the agency flow instead of failing with a raw 403.
    if let Some(scope) = tokens
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
    {
        if !crate::ghl::has_scope(scope, "oauth.readonly") {
            return Err(ApiError::BadRequest(
                "This GoHighLevel login is an agency login. Return to the login page and choose Agency sign-in to select a workspace."
                    .into(),
            ));
        }
    }

    // `client_id` is `<appId>-<keySuffix>`.
    let app_id = client_id.split('-').next().unwrap_or(client_id);
    let installed =
        fetch_installed_locations(state, &tokens.access_token, company_id, app_id).await?;
    let workspaces = installed_workspaces(installed, &approved);
    match workspaces.len() {
        0 => Err(ApiError::BadRequest(
            "GoHighLevel returned an agency-level token, but Scoreline is not installed on any sub-account you can access. Install Scoreline on a sub-account and try again."
                .into(),
        )),
        1 => Ok(LocationResolution::One(
            workspaces.into_iter().next().expect("length checked").id,
        )),
        _ => Ok(LocationResolution::Choose(workspaces)),
    }
}

/// Filters the installed-location rows to usable workspaces, newest install
/// first, and maps them to the small option shape the chooser returns.
fn installed_workspaces(
    mut locations: Vec<InstalledLocation>,
    approved: &[String],
) -> Vec<WorkspaceOption> {
    locations.retain(|location| location.is_installed != Some(false));
    if !approved.is_empty() {
        locations.retain(|location| approved.contains(&location.id));
    }
    locations.sort_by(|a, b| b.installed_at.cmp(&a.installed_at));
    let mut seen = std::collections::HashSet::new();
    locations
        .into_iter()
        .filter(|location| seen.insert(location.id.clone()))
        .map(|location| location.workspace_option())
        .collect()
}

async fn fetch_installed_locations(
    state: &AppState,
    access_token: &str,
    company_id: &str,
    app_id: &str,
) -> Result<Vec<InstalledLocation>, ApiError> {
    let url = format!(
        "{}/oauth/installed-locations",
        state.config.ghl_api_base.trim_end_matches('/')
    );
    let mut all = Vec::new();
    let mut page_token: Option<String> = None;
    for _ in 0..20 {
        let mut query = vec![
            ("companyId", company_id.to_string()),
            ("appId", app_id.to_string()),
            ("isInstalled", "true".to_string()),
            ("restrictToUserLocations", "true".to_string()),
            ("pageSize", "100".to_string()),
        ];
        if let Some(token) = page_token.as_deref() {
            query.push(("pageToken", token.to_string()));
        }
        let response = state
            .http
            .get(&url)
            .query(&query)
            .bearer_auth(access_token)
            .header("Version", GHL_API_VERSION)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| {
                ApiError::Internal(format!("GHL installed-locations failed: {error}"))
            })?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            tracing::error!(status = %status, body = %text, "GHL installed-locations failed");
            return Err(ApiError::BadRequest(format!(
                "Could not list GoHighLevel sub-accounts for this sign-in (HTTP {}).",
                status.as_u16()
            )));
        }
        let body: InstalledLocationsResponse = serde_json::from_str(&text).map_err(|error| {
            ApiError::Internal(format!("parsing GHL installed-locations: {error}"))
        })?;
        let (has_next, next_token) = match body.pagination {
            Some(pagination) => (pagination.has_next_page, pagination.next_page_token),
            None => (false, None),
        };
        all.extend(body.items);
        if !has_next || next_token.is_none() {
            break;
        }
        page_token = next_token;
    }
    Ok(all)
}

fn parse_pending_workspaces(json: &str) -> Result<Vec<WorkspaceOption>, ApiError> {
    serde_json::from_str(json)
        .map_err(|error| ApiError::Internal(format!("parsing pending workspaces: {error}")))
}

async fn create_pending_login(
    state: &AppState,
    tokens: &TokenResponse,
    company_id: &str,
    workspaces: &[WorkspaceOption],
) -> Result<String, ApiError> {
    let id = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let now = Utc::now();
    let expires_at = now + TimeDelta::seconds(PENDING_LIFETIME_SECS);
    let access_expires_at = tokens
        .expires_in
        .map(|seconds| now + TimeDelta::seconds(seconds.min(7 * 24 * 3600) as i64));
    let locations_json = serde_json::to_string(workspaces)
        .map_err(|error| ApiError::Internal(format!("encoding pending workspaces: {error}")))?;
    // Best-effort prune so abandoned chooser rows do not accumulate.
    let _ = sqlx::query("DELETE FROM oauth_pending WHERE expires_at < now()")
        .execute(&state.db)
        .await;
    sqlx::query(
        "INSERT INTO oauth_pending
            (id, company_id, access_token, access_expires_at, refresh_token, scope,
             ghl_user_id, locations_json, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(&id)
    .bind(company_id)
    .bind(&tokens.access_token)
    .bind(access_expires_at)
    .bind(
        tokens
            .refresh_token
            .as_deref()
            .filter(|value| !value.trim().is_empty()),
    )
    .bind(
        tokens
            .scope
            .as_deref()
            .filter(|value| !value.trim().is_empty()),
    )
    .bind(
        tokens
            .user_id
            .as_deref()
            .filter(|value| !value.trim().is_empty()),
    )
    .bind(&locations_json)
    .bind(expires_at)
    .execute(&state.db)
    .await?;
    Ok(id)
}

async fn load_pending_login(state: &AppState, pending_id: &str) -> Result<PendingLogin, ApiError> {
    sqlx::query_as::<_, PendingLogin>(
        "SELECT company_id, access_token, access_expires_at, refresh_token, scope,
                ghl_user_id, locations_json
           FROM oauth_pending
          WHERE id = $1 AND expires_at > now()",
    )
    .bind(pending_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| {
        ApiError::BadRequest(
            "Workspace selection expired. Start sign-in again from the login page.".into(),
        )
    })
}

fn sign_in_material_from_tokens(tokens: &TokenResponse) -> SignInMaterial {
    let is_location_token = tokens
        .location_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    let company_id = tokens
        .company_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    SignInMaterial {
        access_token: tokens.access_token.clone(),
        refresh_token: tokens.refresh_token.clone(),
        scope: tokens.scope.clone(),
        expires_in: tokens.expires_in.map(|seconds| seconds as i64),
        user_id: tokens
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        company_refresh_token: if !is_location_token && company_id.is_some() {
            tokens
                .refresh_token
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(str::to_string)
        } else {
            None
        },
        company_id,
        already_location_token: is_location_token,
    }
}

/// Finishes sign-in for one resolved sub-account: mints a Location token when
/// the OAuth exchange returned an agency-level Company token, fetches the
/// workspace/user profile best-effort, upserts tenant + user, and returns the
/// session claims. Shared by the OAuth callback and the workspace chooser.
async fn finish_sign_in(
    state: &AppState,
    material: SignInMaterial,
    location_id: &str,
) -> Result<SessionClaims, ApiError> {
    // Sub-account (Location) endpoints — Media Library, Social Planner,
    // render delivery — reject agency-level Company tokens. Mint a Location
    // token and store that (keeping the Company refresh token so a fresh
    // Location token can always be minted later). If the exchange fails,
    // keep the Company token and remember the Company identity for runtime
    // auto-upgrade.
    let mut effective_access = material.access_token.clone();
    let mut effective_refresh = material.refresh_token.clone();
    let mut effective_scope = material.scope.clone();
    let mut effective_expires_in = material.expires_in;
    if !material.already_location_token {
        if let Some(company_id) = material.company_id.as_deref() {
            match crate::ghl::exchange_location_token(
                state,
                &material.access_token,
                company_id,
                location_id,
            )
            .await
            {
                Ok(location_tokens) => {
                    tracing::info!(
                        location_id = %location_id,
                        "exchanged GoHighLevel company token for a location token"
                    );
                    effective_access = location_tokens.access_token;
                    if location_tokens
                        .refresh_token
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())
                    {
                        effective_refresh = location_tokens.refresh_token;
                    }
                    if location_tokens
                        .scope
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty())
                    {
                        effective_scope = location_tokens.scope;
                    }
                    if location_tokens.expires_in.is_some() {
                        effective_expires_in = location_tokens.expires_in;
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        location_id = %location_id,
                        error = %error,
                        "could not exchange GoHighLevel company token for a location token; keeping company token"
                    );
                }
            }
        }
    }

    // Both profile lookups are best-effort: identity/tenancy keyed by
    // location_id already works if GHL's profile API hiccups or the app
    // lacks the optional `users.readonly` scope.
    let location = fetch_location(state, &effective_access, location_id).await;
    let location_name = location
        .as_ref()
        .and_then(|location| location.name.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "GoHighLevel workspace".into());

    let ghl_user_id = material
        .user_id
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| format!("location-{location_id}"));
    let has_user_scope = effective_scope.as_deref().map_or(true, |scope| {
        scope
            .split_whitespace()
            .any(|item| item == "users.readonly")
    });
    let profile = if has_user_scope {
        fetch_user(state, &effective_access, &ghl_user_id).await
    } else {
        None
    };
    let display_name = profile
        .as_ref()
        .and_then(UserProfile::display_name)
        .unwrap_or_else(|| "GoHighLevel user".into());
    let email = profile
        .as_ref()
        .and_then(|profile| profile.email.as_deref())
        .map(str::trim)
        .filter(|email| !email.is_empty())
        .map(str::to_string);

    upsert_tenant(
        state,
        location_id,
        &location_name,
        &effective_access,
        effective_refresh.as_deref(),
        effective_scope.as_deref(),
        effective_expires_in,
        material.company_id.as_deref(),
        material.company_refresh_token.as_deref(),
    )
    .await?;
    let user_id = format!("ghl-{ghl_user_id}");
    let user = upsert_ghl_user(
        state,
        &user_id,
        location_id,
        &ghl_user_id,
        email.as_deref(),
        &display_name,
    )
    .await?;

    Ok(build_claims(&user, location_id))
}

async fn fetch_location(
    state: &AppState,
    access_token: &str,
    location_id: &str,
) -> Option<LocationInfo> {
    let url = format!(
        "{}/locations/{}",
        state.config.ghl_api_base.trim_end_matches('/'),
        location_id
    );
    let response = match state
        .http
        .get(&url)
        .bearer_auth(access_token)
        .header("Version", GHL_API_VERSION)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, "GHL location lookup failed");
            return None;
        }
    };
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        tracing::warn!(status = %status, body = %text, "GHL location lookup failed");
        return None;
    }
    match serde_json::from_str::<LocationEnvelope>(&text) {
        Ok(envelope) => envelope.location,
        Err(error) => {
            tracing::warn!(%error, "parsing GHL location response failed");
            None
        }
    }
}

async fn fetch_user(state: &AppState, access_token: &str, user_id: &str) -> Option<UserProfile> {
    let url = format!(
        "{}/users/{}",
        state.config.ghl_api_base.trim_end_matches('/'),
        user_id
    );
    let response = match state
        .http
        .get(&url)
        .bearer_auth(access_token)
        .header("Version", GHL_API_VERSION)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::debug!(%error, "GHL user lookup failed");
            return None;
        }
    };
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        // Most commonly missing the optional `users.readonly` scope.
        tracing::debug!(status = %status, body = %text, "GHL user lookup unavailable");
        return None;
    }
    match serde_json::from_str::<UserProfile>(&text) {
        Ok(profile) => Some(profile),
        Err(error) => {
            tracing::debug!(%error, "parsing GHL user response failed");
            None
        }
    }
}

/// Upserts the tenant/`location_id` with its fresh GHL tokens. The
/// previous refresh token (and agency refresh token) is kept if the
/// exchange didn't return a new one.
#[allow(clippy::too_many_arguments)]
async fn upsert_tenant(
    state: &AppState,
    location_id: &str,
    name: &str,
    access_token: &str,
    refresh_token: Option<&str>,
    scope: Option<&str>,
    expires_in: Option<i64>,
    company_id: Option<&str>,
    company_refresh_token: Option<&str>,
) -> Result<(), ApiError> {
    let expires_at = expires_in
        .map(|seconds| Utc::now() + TimeDelta::seconds(seconds.clamp(60, 7 * 24 * 3600)));
    let scope = scope.map(str::trim).filter(|scope| !scope.is_empty());
    sqlx::query(
        "INSERT INTO tenants
            (id, name, status, ghl_access_token, ghl_refresh_token, ghl_expires_at,
             ghl_scope, ghl_company_id, ghl_company_refresh_token)
         VALUES ($1, $2, 'active', $3, $4, $5, $6, $7, $8)
         ON CONFLICT (id) DO UPDATE SET
            name = EXCLUDED.name,
            status = 'active',
            ghl_access_token = EXCLUDED.ghl_access_token,
            ghl_refresh_token = COALESCE(EXCLUDED.ghl_refresh_token, tenants.ghl_refresh_token),
            ghl_expires_at = EXCLUDED.ghl_expires_at,
            ghl_scope = COALESCE(EXCLUDED.ghl_scope, tenants.ghl_scope),
            ghl_company_id = COALESCE(EXCLUDED.ghl_company_id, tenants.ghl_company_id),
            ghl_company_refresh_token = COALESCE(EXCLUDED.ghl_company_refresh_token, tenants.ghl_company_refresh_token)",
    )
    .bind(location_id)
    .bind(name)
    .bind(access_token)
    .bind(refresh_token.filter(|value| !value.trim().is_empty()))
    .bind(expires_at)
    .bind(scope)
    .bind(company_id.filter(|value| !value.trim().is_empty()))
    .bind(company_refresh_token.filter(|value| !value.trim().is_empty()))
    .execute(&state.db)
    .await?;
    Ok(())
}

/// Upserts the GHL user under their location, stamping `last_login_at`.
async fn upsert_ghl_user(
    state: &AppState,
    user_id: &str,
    tenant_id: &str,
    ghl_user_id: &str,
    email: Option<&str>,
    name: &str,
) -> Result<User, ApiError> {
    sqlx::query_as::<_, User>(
        "INSERT INTO users (id, tenant_id, ghl_user_id, email, name, last_login_at)
         VALUES ($1, $2, $3, $4, $5, now())
         ON CONFLICT (ghl_user_id) WHERE ghl_user_id IS NOT NULL
         DO UPDATE SET
            tenant_id = EXCLUDED.tenant_id,
            email = EXCLUDED.email,
            name = EXCLUDED.name,
            last_login_at = now()
         RETURNING *",
    )
    .bind(user_id)
    .bind(tenant_id)
    .bind(ghl_user_id)
    .bind(email)
    .bind(name)
    .fetch_one(&state.db)
    .await
    .map_err(Into::into)
}

fn build_claims(user: &User, tenant_id: &str) -> SessionClaims {
    let now = Utc::now();
    SessionClaims {
        sub: user.id.clone(),
        tenant: tenant_id.to_string(),
        name: user.name.clone().unwrap_or_default(),
        email: user.email.clone(),
        iat: now.timestamp(),
        exp: (now + TimeDelta::seconds(SESSION_LIFETIME_SECS)).timestamp(),
    }
}

// ---------------------------------------------------------------------------
// /auth/me response shape
// ---------------------------------------------------------------------------

/// The session the frontend shows: who and which workspace.
#[derive(Debug, Clone, Serialize)]
pub struct MeResponse {
    pub auth: &'static str,
    pub user: MeUser,
    pub tenant: MeTenant,
}

#[derive(Debug, Clone, Serialize)]
pub struct MeUser {
    pub id: String,
    pub name: String,
    pub email: Option<String>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct MeTenant {
    pub id: String,
    pub name: String,
}

impl MeResponse {
    /// `"dev"` for the built-in dev user, `"ghl"` for everyone else.
    fn for_session(session: &SessionClaims, tenant: MeTenant) -> Self {
        let auth = if session.sub == "dev-user" {
            "dev"
        } else {
            "ghl"
        };
        MeResponse {
            auth,
            user: MeUser {
                id: session.sub.clone(),
                name: session.name.clone(),
                email: session.email.clone(),
            },
            tenant,
        }
    }
}

async fn me_response(state: &AppState, session: &SessionClaims) -> Result<MeResponse, ApiError> {
    let tenant = sqlx::query_as::<_, MeTenant>("SELECT id, name FROM tenants WHERE id = $1")
        .bind(&session.tenant)
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::Unauthorized)?;
    Ok(MeResponse::for_session(session, tenant))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_dev_login_detection_checks_host_and_forwarding_headers() {
        let uri = "/health".parse::<Uri>().unwrap();
        let with_host = |host: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            headers
        };
        for host in [
            "localhost",
            "localhost:8080",
            "LOCALHOST:8080",
            "127.0.0.1:8080",
            "[::1]:8080",
            "app.localhost:5173",
        ] {
            assert!(is_loopback_request(&with_host(host), &uri), "{host}");
        }
        for host in [
            "scoreline.example.com",
            "10.0.0.5:8080",
            "localhost.evil.com",
            "127.0.0.2:8080",
        ] {
            assert!(!is_loopback_request(&with_host(host), &uri), "{host}");
        }
        // A request without a Host header or absolute URI is not local.
        assert!(!is_loopback_request(&HeaderMap::new(), &uri));
        // Forwarded requests are never local, even with Host: localhost.
        for name in ["x-forwarded-for", "forwarded", "cf-connecting-ip", "cf-ray"] {
            let mut headers = with_host("localhost:8080");
            headers.insert(name, "203.0.113.5".parse().unwrap());
            assert!(!is_loopback_request(&headers, &uri), "{name}");
        }
        // Absolute-form URI authority counts when the Host header is absent.
        let local = "http://localhost:8080/health".parse::<Uri>().unwrap();
        assert!(is_loopback_request(&HeaderMap::new(), &local));
        let public = "https://scoreline.example.com/health"
            .parse::<Uri>()
            .unwrap();
        assert!(!is_loopback_request(&HeaderMap::new(), &public));
    }

    fn claims() -> SessionClaims {
        let now = Utc::now();
        SessionClaims {
            sub: "ghl-42".into(),
            tenant: "loc_abc".into(),
            name: "Tester".into(),
            email: Some("t@example.com".into()),
            iat: now.timestamp(),
            exp: (now + TimeDelta::seconds(60)).timestamp(),
        }
    }

    #[test]
    fn session_round_trips_through_jwt() {
        let secret = "0123456789abcdef0123456789abcdef";
        let token = issue_session(secret, &claims()).expect("sign");
        let got = verify_session(secret, &token).expect("verify");
        assert_eq!(got.sub, "ghl-42");
        assert_eq!(got.tenant, "loc_abc");
        assert_eq!(got.name, "Tester");

        let tampered = format!("{}x", &token[..token.len() - 2]);
        assert!(verify_session(secret, &tampered).is_err());
    }

    #[test]
    fn wrong_secret_or_expired_is_rejected() {
        let secret = "0123456789abcdef0123456789abcdef";
        let token = issue_session(secret, &claims()).expect("sign");
        assert!(verify_session("fedcba9876543210fedcba9876543210", &token).is_err());

        let mut expired = claims();
        // jsonwebtoken's default leeway is 60s — expire well beyond it.
        expired.exp = expired.iat - 121;
        let token = issue_session(secret, &expired).expect("sign");
        assert!(verify_session(secret, &token).is_err());
    }

    #[test]
    fn cookie_round_trips() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "other=1; scoreline_session=abc.def.ghi; x=y"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            read_cookie(&headers, SESSION_COOKIE).as_deref(),
            Some("abc.def.ghi")
        );
        assert_eq!(read_cookie(&headers, "nope"), None);
    }

    #[test]
    fn tenant_id_resolves() {
        let session = AuthContext::Session {
            user_id: "u".into(),
            tenant_id: "loc_1".into(),
            name: "n".into(),
            email: None,
        };
        assert_eq!(session.tenant_id(), "loc_1");
        assert_eq!(AuthContext::ApiKey.tenant_id(), LOCAL_TENANT);
    }

    #[test]
    fn cookies_append_so_session_and_state_clear_coexist() {
        let mut response: Response = "ok".into_response();
        attach_cookie(&mut response, SESSION_COOKIE, "jwt-token", 60, false);
        attach_cookie(&mut response, OAUTH_STATE_COOKIE, "", 0, false);
        let values: Vec<&str> = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect();
        assert_eq!(values.len(), 2, "both Set-Cookie headers must survive");
        assert!(values
            .iter()
            .any(|value| value.starts_with("scoreline_session=jwt-token;")));
        assert!(values
            .iter()
            .any(|value| value.starts_with("scoreline_oauth_state=;")));
    }

    #[test]
    fn account_authorize_url_uses_v1_chooser_login_wrapper_without_reconnect() {
        use base64::Engine as _;
        let url = build_account_authorize_url(
            "https://marketplace.gohighlevel.com/",
            "client-123",
            "http://localhost:8080/api/auth/callback/scoreline",
            "locations.readonly medias.readonly",
            "state-xyz",
            Some("version-42"),
        )
        .expect("url");
        let parsed = Url::parse(&url).expect("wrapped url");
        assert_eq!(parsed.host_str(), Some("marketplace.gohighlevel.com"));
        assert_eq!(parsed.path(), "/oauth/login");
        let params: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        let encoded = params.get("mktph").expect("mktph");
        let chooser = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .expect("base64"),
        )
        .expect("utf8");
        let chooser = Url::parse(&chooser).expect("chooser url");
        assert_eq!(chooser.path(), "/oauth/chooselocation");
        let chooser_params: std::collections::HashMap<_, _> =
            chooser.query_pairs().into_owned().collect();
        assert_eq!(
            chooser_params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            chooser_params.get("client_id").map(String::as_str),
            Some("client-123")
        );
        assert_eq!(
            chooser_params.get("redirect_uri").map(String::as_str),
            Some("http://localhost:8080/api/auth/callback/scoreline")
        );
        assert_eq!(
            chooser_params.get("scope").map(String::as_str),
            Some("locations.readonly medias.readonly")
        );
        assert_eq!(
            chooser_params.get("state").map(String::as_str),
            Some("state-xyz")
        );
        assert_eq!(
            chooser_params
                .get("loginWindowOpenMode")
                .map(String::as_str),
            Some("self")
        );
        assert_eq!(chooser_params.get("reconnect"), None);
        assert_eq!(
            chooser_params.get("version_id").map(String::as_str),
            Some("version-42")
        );
    }

    #[test]
    fn authorize_url_carries_required_oauth_params() {
        let url = build_authorize_url(
            "https://marketplace.gohighlevel.com/",
            "client-123",
            "http://localhost:8080/api/auth/callback/scoreline",
            "locations.readonly",
            "state-xyz",
            None,
        )
        .expect("url");
        assert_eq!(url.host_str(), Some("marketplace.gohighlevel.com"));
        assert!(url.path().ends_with("/v2/oauth/chooselocation"));
        let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("client-123")
        );
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some("http://localhost:8080/api/auth/callback/scoreline")
        );
        assert_eq!(
            params.get("scope").map(String::as_str),
            Some("locations.readonly")
        );
        assert_eq!(params.get("state").map(String::as_str), Some("state-xyz"));
        assert_eq!(
            params.get("loginWindowOpenMode").map(String::as_str),
            Some("self")
        );
        assert_eq!(params.get("reconnect").map(String::as_str), Some("true"));
        assert_eq!(params.get("version_id"), None);

        let pinned = build_authorize_url(
            "https://marketplace.gohighlevel.com",
            "client-123",
            "http://localhost:8080/api/auth/callback/scoreline",
            "locations.readonly",
            "state-xyz",
            Some("version-42"),
        )
        .expect("url");
        let pinned_params: std::collections::HashMap<_, _> =
            pinned.query_pairs().into_owned().collect();
        assert_eq!(
            pinned_params.get("version_id").map(String::as_str),
            Some("version-42")
        );
    }

    #[test]
    fn ghl_error_body_yields_short_detail() {
        let body = r#"{"error":"invalid_grant","error_description":"Invalid authorization code"}"#;
        assert_eq!(
            extract_ghl_error(body).as_deref(),
            Some("Invalid authorization code")
        );
        assert_eq!(extract_ghl_error("not json"), None);
        assert_eq!(extract_ghl_error("{}"), None);
    }

    #[test]
    fn token_response_parses_location_fields() {
        let tokens: TokenResponse = serde_json::from_str(
            r#"{
                "access_token":"at","refresh_token":"rt","expires_in":86399,
                "scope":"locations.readonly oauth.readonly","userType":"Location",
                "locationId":"loc_123","companyId":"co_1","userId":"user_9"
            }"#,
        )
        .expect("parse");
        assert_eq!(tokens.location_id.as_deref(), Some("loc_123"));
        assert_eq!(tokens.user_id.as_deref(), Some("user_9"));
        assert_eq!(tokens.user_type.as_deref(), Some("Location"));
    }

    #[test]
    fn token_response_parses_company_bulk_fields() {
        let tokens: TokenResponse = serde_json::from_str(
            r#"{
                "access_token":"at","userType":"Company","companyId":"co_1",
                "approvedLocations":["loc_a"],"isBulkInstallation":true,
                "approveAllLocations":false,"installToFutureLocations":false
            }"#,
        )
        .expect("parse");
        assert_eq!(tokens.location_id, None);
        assert_eq!(tokens.company_id.as_deref(), Some("co_1"));
        assert_eq!(tokens.approved_locations, vec!["loc_a".to_string()]);
        assert!(tokens.is_bulk_installation);
        assert!(!tokens.approve_all_locations);
    }

    #[test]
    fn installed_workspaces_keeps_usable_choices_and_does_not_guess() {
        let locations: Vec<InstalledLocation> = serde_json::from_str(
            r#"[
                {"_id":"loc_old","name":"Split Rounder","isInstalled":true,"installedAt":"2026-01-01T00:00:00.000Z"},
                {"_id":"loc_new","name":"Tonioli Studio & Choir","isInstalled":true,"installedAt":"2026-12-21T15:00:00.000Z"},
                {"_id":"loc_newer","name":"Tonioli Music","isInstalled":true,"installedAt":"2026-12-21T15:00:00.001Z"},
                {"_id":"loc_removed","name":"Removed","isInstalled":false,"installedAt":"2026-12-22T00:00:00.000Z"},
                {"_id":"loc_nodate","isInstalled":true},
                {"_id":"loc_old","name":"Duplicate","isInstalled":true,"installedAt":"2026-01-02T00:00:00.000Z"}
            ]"#,
        )
        .expect("parse");
        let choices = installed_workspaces(locations, &[]);
        assert_eq!(
            choices.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
            vec!["loc_newer", "loc_new", "loc_old", "loc_nodate"]
        );
        assert_eq!(choices[0].name, "Tonioli Music");
        assert!(choices[3].name.contains("loc_nodate"));

        // approvedLocations narrows the chooser to the locations the user
        // picked during GHL's install/reconnect flow.
        let locations: Vec<InstalledLocation> = serde_json::from_str(
            r#"[
                {"_id":"loc_a","name":"A","isInstalled":true,"installedAt":"2026-01-01T00:00:00.000Z"},
                {"_id":"loc_b","name":"B","isInstalled":true,"installedAt":"2026-02-01T00:00:00.000Z"}
            ]"#,
        )
        .expect("parse");
        let choices = installed_workspaces(locations.clone(), &["loc_a".to_string()]);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].id, "loc_a");
        assert!(installed_workspaces(locations, &["loc_missing".to_string()]).is_empty());
    }

    #[test]
    fn callback_params_accept_location_id_alias() {
        let params: CallbackParams =
            serde_json::from_str(r#"{"code":"c","state":"s","locationId":"loc_1"}"#).expect("parse");
        assert_eq!(params.location.as_deref(), Some("loc_1"));
    }

    #[test]
    fn sign_in_material_keeps_company_refresh_only_for_company_tokens() {
        let company: TokenResponse = serde_json::from_str(
            r#"{
                "access_token":"at","refresh_token":"rt","expires_in":86399,
                "scope":"locations.readonly oauth.readonly","userType":"Company",
                "companyId":"co_1","userId":"user_9"
            }"#,
        )
        .expect("parse");
        let material = sign_in_material_from_tokens(&company);
        assert!(!material.already_location_token);
        assert_eq!(material.company_id.as_deref(), Some("co_1"));
        assert_eq!(material.company_refresh_token.as_deref(), Some("rt"));
        assert_eq!(material.user_id.as_deref(), Some("user_9"));

        let location: TokenResponse = serde_json::from_str(
            r#"{
                "access_token":"at","refresh_token":"rt","expires_in":86399,
                "scope":"locations.readonly oauth.readonly","userType":"Location",
                "locationId":"loc_1","companyId":"co_1","userId":"user_9"
            }"#,
        )
        .expect("parse");
        let material = sign_in_material_from_tokens(&location);
        assert!(material.already_location_token);
        assert_eq!(material.company_refresh_token, None);
    }

    #[test]
    fn user_profile_prefers_full_name_then_parts() {
        let full = UserProfile {
            name: Some("Ada Lovelace".into()),
            first_name: Some("Ada".into()),
            last_name: Some("Lovelace".into()),
            email: Some("ada@example.com".into()),
        };
        assert_eq!(full.display_name().as_deref(), Some("Ada Lovelace"));

        let parts = UserProfile {
            name: None,
            first_name: Some("Ada".into()),
            last_name: Some("Lovelace".into()),
            email: None,
        };
        assert_eq!(parts.display_name().as_deref(), Some("Ada Lovelace"));

        let empty = UserProfile {
            name: Some("  ".into()),
            first_name: None,
            last_name: None,
            email: None,
        };
        assert_eq!(empty.display_name(), None);
    }

    #[test]
    fn mcp_tokens_have_prefix_hash_and_preview() {
        let token = generate_mcp_token();
        assert!(token.starts_with(MCP_TOKEN_PREFIX));
        assert_eq!(token.len(), MCP_TOKEN_PREFIX.len() + 64);
        assert_ne!(token, generate_mcp_token());
        let hash = hash_mcp_token(&token);
        assert_eq!(hash.len(), 64);
        assert_eq!(hash, hash_mcp_token(&token));
        assert_ne!(hash, hash_mcp_token("slmcp_something_else"));
        let preview = mcp_token_preview(&token);
        assert!(preview.starts_with(MCP_TOKEN_PREFIX));
        assert!(preview.ends_with('…'));
        assert!(!preview.contains(&token[MCP_TOKEN_PREFIX.len() + 8..]));
    }

    #[test]
    fn output_share_tokens_carry_render_scope_and_expire() {
        let secret = "test-secret-for-output-share-0123456789";
        let token = issue_output_share(secret, "tenant-1", "proj-1", "render-1", 300).unwrap();
        let claims = verify_output_share(secret, &token).unwrap();
        assert_eq!(claims.typ, "render_output");
        assert_eq!(claims.tenant, "tenant-1");
        assert_eq!(claims.project, "proj-1");
        assert_eq!(claims.render, "render-1");
        assert!(claims.exp > claims.iat);
        assert!(verify_output_share("wrong-secret", &token).is_err());
        // Session JWTs are not accepted as output share tokens.
        let session = issue_session(
            secret,
            &SessionClaims {
                sub: "u1".into(),
                tenant: "tenant-1".into(),
                name: "Ada".into(),
                email: None,
                iat: Utc::now().timestamp(),
                exp: Utc::now().timestamp() + 300,
            },
        )
        .unwrap();
        assert!(verify_output_share(secret, &session).is_err());
    }
}
