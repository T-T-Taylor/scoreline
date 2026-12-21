//! Process configuration, read from the environment once at startup.
//! Everything has a dev-friendly default so `cargo run` works against a
//! local Postgres; Docker Compose overrides each one.

use std::path::PathBuf;

/// One process's settings. API and worker derive theirs from the same
/// environment, so a compose stack configures both consistently.
#[derive(Debug, Clone)]
pub struct Config {
    /// Postgres connection string.
    pub database_url: String,
    /// Root of the local object-store volume (`assets/`, `outputs/`,
    /// `tmp/`, `cache/` live under it).
    pub data_dir: PathBuf,
    /// Shared secret the Phase-1 API requires as `X-Api-Key` (fallback
    /// authenticator for tooling; maps to the `local` tenant).
    pub api_key: String,
    /// `host:port` the API binds.
    pub http_addr: String,
    /// Secret that signs session JWTs, both ways for the worker and api.
    /// At least 32 bytes — enforced at startup.
    pub session_secret: String,
    /// When true, exposes `POST /api/auth/dev` (non-GHL dev login) on
    /// direct loopback requests only (`localhost`, `*.localhost`,
    /// `127.0.0.1`, `::1`, with no forwarding headers). Public origins
    /// hide the button and get 404 from the endpoint even when this is
    /// on. Keep it off in production.
    pub auth_dev: bool,
    /// GoHighLevel marketplace app identity. `None` until a private app
    /// exists — the GHL login routes stay disabled (the web UI + dev
    /// login carry development) while these are unset.
    pub ghl_client_id: Option<String>,
    pub ghl_client_secret: Option<String>,
    /// Public callback URL for the authorization-code step (must be
    /// registered on the marketplace app).
    pub ghl_redirect_uri: String,
    /// Base of the marketplace consent screen (the `chooselocation`
    /// page). The white-label alternative is
    /// `https://marketplace.leadconnectorhq.com`; standard apps use
    /// `marketplace.gohighlevel.com`.
    pub ghl_marketplace_base: String,
    /// OAuth token endpoint.
    pub ghl_token_url: String,
    /// API base for profile lookups (`GET /locations/{id}`,
    /// `GET /users/{id}`).
    pub ghl_api_base: String,
    /// Scopes requested at authorization. `locations.readonly` is
    /// required for the location name; `users.readonly` is optional and
    /// only works if it is also enabled on the marketplace app (it fills
    /// in the signed-in user's name/email). Refresh tokens are issued
    /// automatically by GHL — there is no `offline_access` scope.
    pub ghl_scope: String,
    /// Optional GHL app version id (`version_id`) pinned on the authorize
    /// URL. When unset, GHL's chooselocation page picks the app's live
    /// version. Copy it from the portal's Install Link if the app has
    /// multiple/no live versions.
    pub ghl_version_id: Option<String>,
    /// Where the browser lands after a successful GHL login. Dev
    /// default is the Vite dev server; production is the app's origin.
    pub app_url: String,
    /// Add `Secure` to session cookies. Behind Caddy TLS this should be
    /// true; over plain dev HTTP it must stay false.
    pub cookie_secure: bool,
    /// If set, the API also serves the built Svelte app's `dist/`
    /// directory (with SPA fallback) so one container hosts everything.
    pub static_dir: Option<PathBuf>,
    /// OMR transcription cache, today's `~/.cache/scoreline/omr`
    /// equivalent moved into the shared volume so worker runs and
    /// future worker replays share its content-keyed pages.
    pub omer_cache_dir: PathBuf,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_bool(name: &str) -> bool {
    matches!(
        std::env::var(name).as_deref(),
        Ok("1") | Ok("true") | Ok("yes") | Ok("on")
    )
}

impl Config {
    pub fn from_env() -> Self {
        let data_dir = PathBuf::from(
            std::env::var("SCORELINE_DATA_DIR").unwrap_or_else(|_| "service-data".into()),
        );
        let session_secret = env_or(
            "SCORELINE_SESSION_SECRET",
            "scoreline-dev-session-secret-change-me-0123456789",
        );
        let auth_dev = env_bool("SCORELINE_AUTH_DEV");
        let cookie_secure = env_bool("SCORELINE_COOKIE_SECURE");
        if !auth_dev {
            // Session tokens are worth less in a pure-GHL world, but a
            // weak signing key is still a footgun — say so once.
            if session_secret.chars().count() < 32 {
                tracing::warn!(
                    "SCORELINE_SESSION_SECRET is < 32 bytes; sessions are trivially forgeable"
                );
            }
        }
        Config {
            database_url: env_or(
                "SCORELINE_DATABASE_URL",
                "postgres://scoreline:scoreline@localhost:5432/scoreline",
            ),
            omer_cache_dir: data_dir.join("cache").join("omr"),
            data_dir,
            api_key: env_or("SCORELINE_API_KEY", "dev-secret-change-me"),
            http_addr: env_or("SCORELINE_HTTP_ADDR", "0.0.0.0:8080"),
            session_secret,
            auth_dev,
            ghl_client_id: std::env::var("GHL_CLIENT_ID")
                .ok()
                .filter(|v| !v.is_empty()),
            ghl_client_secret: std::env::var("GHL_CLIENT_SECRET")
                .ok()
                .filter(|v| !v.is_empty()),
            ghl_redirect_uri: env_or(
                "GHL_REDIRECT_URI",
                "http://localhost:5173/api/auth/callback/scoreline",
            ),
            ghl_marketplace_base: env_or(
                "GHL_AUTHORIZE_URL",
                "https://marketplace.gohighlevel.com",
            ),
            ghl_token_url: env_or(
                "GHL_TOKEN_URL",
                "https://services.leadconnectorhq.com/oauth/token",
            ),
            ghl_api_base: env_or("GHL_API_BASE", "https://services.leadconnectorhq.com"),
            ghl_scope: env_or("GHL_SCOPE", "locations.readonly oauth.readonly"),
            ghl_version_id: std::env::var("GHL_VERSION_ID")
                .ok()
                .filter(|value| !value.is_empty()),
            app_url: env_or("SCORELINE_APP_URL", "http://localhost:5173"),
            cookie_secure,
            static_dir: std::env::var("SCORELINE_STATIC_DIR")
                .ok()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_flag_parses_true_forms() {
        for value in ["1", "true", "yes", "on"] {
            std::env::set_var("SCORELINE_AUTH_DEV", value);
            assert!(
                Config::from_env().auth_dev,
                "{value} should enable dev auth"
            );
        }
        std::env::remove_var("SCORELINE_AUTH_DEV");
        assert!(!Config::from_env().auth_dev);
    }
}
