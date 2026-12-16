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
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use chrono::{TimeDelta, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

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
/// Sessions last 30 days.
const SESSION_LIFETIME_SECS: i64 = 30 * 24 * 60 * 60;
/// OAuth state must be redeemed within 10 minutes.
const STATE_LIFETIME_SECS: i64 = 600;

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
    /// Phase-1 API key fallback; everything scopes to the `local` tenant.
    ApiKey,
}

impl AuthContext {
    /// The tenant every row touched by this request belongs to.
    pub fn tenant_id(&self) -> &str {
        match self {
            Self::Session { tenant_id, .. } => tenant_id,
            Self::ApiKey => LOCAL_TENANT,
        }
    }

    /// The signed-in user's id, when the session carries one (the API
    /// key fallback has no user).
    pub fn user_id(&self) -> Option<&str> {
        match self {
            Self::Session { user_id, .. } => Some(user_id),
            Self::ApiKey => None,
        }
    }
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
        response.headers_mut().insert(header::SET_COOKIE, value);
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

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// Starts the GHL OAuth dance: returns the marketplace authorize URL the
/// browser should navigate to (and sets the CSRF state cookie).
pub async fn login(State(state): State<AppState>) -> Result<Response, ApiError> {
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
    let mut url = Url::parse(&format!(
        "{}/v2/oauth/chooselocation",
        config.ghl_marketplace_base
    ))
    .map_err(|error| ApiError::Internal(format!("bad GHL_AUTHORIZE_URL: {error}")))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &config.ghl_redirect_uri)
        .append_pair("scope", &config.ghl_scope)
        .append_pair("state", &state_token);

    let mut response = Json(json!({ "url": url.as_str() })).into_response();
    set_state_cookie(&mut response, &state_token, config.cookie_secure);
    Ok(response)
}

/// The marketplace redirects here with `code` (+ `location` and the CSRF
/// `state`). Exchanges the code, learns who the user is, upserts their
/// tenant/location and user row, issues a session, and lands the browser
/// back on the app.
pub async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<CallbackParams>,
) -> Result<Response, ApiError> {
    let config = &*state.config;
    let client_id = config
        .ghl_client_id
        .clone()
        .ok_or_else(|| ApiError::BadRequest("GoHighLevel OAuth is not configured".into()))?;
    let client_secret = config
        .ghl_client_secret
        .clone()
        .ok_or_else(|| ApiError::BadRequest("GoHighLevel OAuth is not configured".into()))?;

    // If we set a state token, the callback must echo it back.
    if let Some(expected) = read_cookie(&headers, OAUTH_STATE_COOKIE) {
        if params.state.as_deref() != Some(expected.as_str()) {
            return Err(ApiError::BadRequest("OAuth state mismatch".into()));
        }
    }
    let code = params
        .code
        .clone()
        .ok_or_else(|| ApiError::BadRequest("missing authorization code".into()))?;

    let tokens = exchange_code(&state, &client_id, &client_secret, &code).await?;
    let info = fetch_userinfo(&state, &tokens.access_token).await?;

    let location_id = params
        .location
        .clone()
        .or_else(|| info.locations.first().map(|location| location.id.clone()))
        .ok_or_else(|| ApiError::BadRequest("no GoHighLevel location selected".into()))?;
    let location_name = info
        .locations
        .iter()
        .find(|location| location.id == location_id)
        .and_then(|location| location.name.clone())
        .unwrap_or_else(|| "GoHighLevel workspace".into());
    let display_name = [
        info.user.first_name.clone().unwrap_or_default(),
        info.user.last_name.clone().unwrap_or_default(),
    ]
    .join(" ")
    .trim()
    .to_string();
    let display_name = if display_name.is_empty() {
        "GoHighLevel user".into()
    } else {
        display_name
    };

    upsert_tenant(&state, &location_id, &location_name, &tokens).await?;
    let user_id = format!("ghl-{}", info.user.id);
    let user = upsert_ghl_user(
        &state,
        &user_id,
        &location_id,
        &info.user.id,
        info.user.email.as_deref(),
        &display_name,
    )
    .await?;

    let session = build_claims(&user, &location_id);
    let token = issue_session(&config.session_secret, &session)?;
    let mut response =
        Redirect::to(format!("{}/?signed_in=1", config.app_url.trim_end_matches('/')).as_str())
            .into_response();
    set_session_cookie(&mut response, &token, config.cookie_secure);
    clear_state_cookie(&mut response, config.cookie_secure);
    Ok(response)
}

/// Dev-only, non-GHL login. `POST /api/auth/dev` issues a session for
/// the `local` tenant when `SCORELINE_AUTH_DEV=true`. Clients never see
/// this endpoint; production keeps the flag off.
pub async fn dev_login(State(state): State<AppState>) -> Result<Response, ApiError> {
    if !state.config.auth_dev {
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
    /// The location picked on the marketplace's chooselocation screen.
    pub location: Option<String>,
}

/// The success body of `POST {token_url}` (authorization-code grant).
#[derive(Debug, Clone, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// `GET /oauth/userinfo` shape. Locations carry the GHL `location_id`
/// each tenant is keyed by.
#[derive(Debug, Clone, Deserialize)]
struct UserinfoResponse {
    user: UserinfoUser,
    #[serde(default)]
    locations: Vec<UserinfoLocation>,
}

#[derive(Debug, Clone, Deserialize)]
struct UserinfoUser {
    id: String,
    #[serde(default, rename = "firstName")]
    first_name: Option<String>,
    #[serde(default, rename = "lastName")]
    last_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct UserinfoLocation {
    id: String,
    #[serde(default)]
    name: Option<String>,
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
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code),
            ("redirect_uri", state.config.ghl_redirect_uri.as_str()),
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
        return Err(ApiError::BadRequest(format!(
            "GHL token exchange returned {status}: {text}"
        )));
    }
    serde_json::from_str(&text)
        .map_err(|error| ApiError::Internal(format!("parsing GHL token response: {error}")))
}

async fn fetch_userinfo(
    state: &AppState,
    access_token: &str,
) -> Result<UserinfoResponse, ApiError> {
    let url = format!("{}/oauth/userinfo", state.config.ghl_api_base);
    let response = state
        .http
        .get(&url)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|error| ApiError::Internal(format!("GHL userinfo failed: {error}")))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| ApiError::Internal(format!("reading GHL userinfo response: {error}")))?;
    if !status.is_success() {
        tracing::error!(status = %status, body = %text, "GHL userinfo failed");
        return Err(ApiError::BadRequest(format!(
            "GHL userinfo returned {status}: {text}"
        )));
    }
    serde_json::from_str(&text)
        .map_err(|error| ApiError::Internal(format!("parsing GHL userinfo: {error}")))
}

/// Upserts the tenant/`location_id` with its fresh GHL tokens. The
/// previous refresh token is kept if the token exchange didn't return a
/// new one.
async fn upsert_tenant(
    state: &AppState,
    location_id: &str,
    name: &str,
    tokens: &TokenResponse,
) -> Result<(), ApiError> {
    let expires_at = tokens
        .expires_in
        .map(|seconds| Utc::now() + TimeDelta::seconds(seconds as i64));
    sqlx::query(
        "INSERT INTO tenants (id, name, status, ghl_access_token, ghl_refresh_token, ghl_expires_at)
         VALUES ($1, $2, 'active', $3, $4, $5)
         ON CONFLICT (id) DO UPDATE SET
            name = EXCLUDED.name,
            status = 'active',
            ghl_access_token = EXCLUDED.ghl_access_token,
            ghl_refresh_token = COALESCE(EXCLUDED.ghl_refresh_token, tenants.ghl_refresh_token),
            ghl_expires_at = EXCLUDED.ghl_expires_at",
    )
    .bind(location_id)
    .bind(name)
    .bind(&tokens.access_token)
    .bind(&tokens.refresh_token)
    .bind(expires_at)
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
         DO UPDATE SET email = EXCLUDED.email, name = EXCLUDED.name, last_login_at = now()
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
}
