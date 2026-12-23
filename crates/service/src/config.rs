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
    /// in the signed-in user's name/email). The `medias.write` and
    /// `socialplanner/*` scopes enable Media Library uploads and
    /// scheduled Social Planner posts on finished exports. Refresh tokens
    /// are issued automatically by GHL — there is no `offline_access`
    /// scope.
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
    /// Postgres pool size per process (API and worker each open their
    /// own pool). Default 10; raise with higher request concurrency
    /// while staying under Postgres's `max_connections`.
    pub db_max_connections: u32,
    /// How many live-preview bundle builds the API runs at once.
    /// Further builds queue in-process (single-flight per score/recording
    /// pair, so duplicate opens never duplicate work). OMR is
    /// CPU/memory-heavy, so keep this well below the core count.
    pub preview_concurrency: usize,
    /// How many renders one worker process runs in parallel. Each job
    /// runs the mostly single-threaded OMR/alignment/compose pipeline
    /// (libx264 itself uses many threads), so 2–4 jobs per 16 cores
    /// keeps the machine busy without waiting behind one long render.
    pub worker_concurrency: usize,
    /// A running render's lease: the worker heartbeats `claimed_at`
    /// while alive, and another worker re-queues it once the claim is
    /// older than this. Lets render workers scale out and recover
    /// crashed peers without stealing live jobs.
    pub render_lease_secs: u64,
    /// How many non-terminal renders one tenant may have queued/running
    /// at once. Stops one workspace from filling the global render queue.
    pub max_active_renders_per_tenant: usize,
    /// How many unfinished chunked-upload sessions one tenant may keep
    /// open at once (abandoned sessions expire after
    /// `upload_retention_hours`).
    pub max_active_uploads_per_tenant: usize,
    /// Per-tenant budget for mutating API actions (project/upload/render/
    /// feedback creation) in one minute; 0 disables the limiter. Chunk
    /// PUTs are not rate-limited (they are bounded by the upload quota).
    pub mutation_rate_per_minute: u32,
    /// Abandoned uploads, crashed-render temp files, stale OMR scratch
    /// dirs and stale preview progress/error markers older than this are
    /// cleaned up hourly.
    pub upload_retention_hours: u64,
    /// Delete completed render outputs older than this many days; 0
    /// keeps them forever (default).
    pub output_retention_days: u64,
    /// Delete cached preview bundles (and masks) untouched for this many
    /// days; 0 keeps them forever (default).
    pub preview_retention_days: u64,
    /// Video encoder choice: `auto` (h264_nvenc when it opens, otherwise
    /// libx264), `libx264`, or `h264_nvenc`.
    pub video_encoder: String,
    /// Thread cap for a single encode (libx264); `None` lets the encoder
    /// pick. Defaults to `cores / worker_concurrency` when concurrency > 1
    /// so concurrent x264 encodes don't oversubscribe the CPU.
    pub encode_threads: Option<u32>,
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

/// Parses an integer env var, clamping out-of-range values and falling
/// back to `default` when unset or unparsable.
fn env_clamped<T>(name: &str, default: T, min: T, max: T) -> T
where
    T: std::str::FromStr + PartialOrd + Copy,
{
    match std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<T>().ok())
    {
        Some(value) if value < min => min,
        Some(value) if value > max => max,
        Some(value) => value,
        None => default,
    }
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
        let worker_concurrency: usize =
            env_clamped("SCORELINE_WORKER_CONCURRENCY", 1, 1, 32);
        let encode_threads = match std::env::var("SCORELINE_ENCODE_THREADS") {
            Ok(raw) => raw.trim().parse::<u32>().ok().and_then(|threads| {
                if threads == 0 {
                    None
                } else {
                    Some(threads.clamp(1, 64))
                }
            }),
            Err(_) if worker_concurrency > 1 => {
                let cores = std::thread::available_parallelism()
                    .map(|cores| cores.get())
                    .unwrap_or(4);
                Some((cores / worker_concurrency).clamp(2, 8) as u32)
            }
            Err(_) => None,
        };
        let video_encoder = match env_or("SCORELINE_VIDEO_ENCODER", "auto")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "libx264" => "libx264".to_string(),
            "h264_nvenc" | "nvenc" => "h264_nvenc".to_string(),
            _ => "auto".to_string(),
        };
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
            ghl_scope: env_or(
                "GHL_SCOPE",
                "locations.readonly oauth.readonly medias.readonly medias.write socialplanner/account.readonly socialplanner/post.write",
            ),
            ghl_version_id: std::env::var("GHL_VERSION_ID")
                .ok()
                .filter(|value| !value.is_empty()),
            app_url: env_or("SCORELINE_APP_URL", "http://localhost:5173"),
            cookie_secure,
            static_dir: std::env::var("SCORELINE_STATIC_DIR")
                .ok()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            db_max_connections: env_clamped("SCORELINE_DB_MAX_CONNECTIONS", 10, 1, 100),
            preview_concurrency: env_clamped("SCORELINE_PREVIEW_CONCURRENCY", 2, 1, 16),
            worker_concurrency,
            render_lease_secs: env_clamped("SCORELINE_RENDER_LEASE_SECS", 120, 30, 3600),
            max_active_renders_per_tenant: env_clamped(
                "SCORELINE_MAX_ACTIVE_RENDERS_PER_TENANT",
                20,
                1,
                1000,
            ),
            max_active_uploads_per_tenant: env_clamped(
                "SCORELINE_MAX_ACTIVE_UPLOADS",
                8,
                1,
                100,
            ),
            mutation_rate_per_minute: env_clamped(
                "SCORELINE_MUTATION_RATE_PER_MINUTE",
                120,
                0,
                100_000,
            ),
            upload_retention_hours: env_clamped(
                "SCORELINE_UPLOAD_RETENTION_HOURS",
                24,
                1,
                720,
            ),
            output_retention_days: env_clamped("SCORELINE_OUTPUT_RETENTION_DAYS", 0, 0, 3650),
            preview_retention_days: env_clamped(
                "SCORELINE_PREVIEW_RETENTION_DAYS",
                0,
                0,
                3650,
            ),
            video_encoder,
            encode_threads,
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

    #[test]
    fn capacity_knobs_parse_clamp_and_default() {
        let keys = [
            "SCORELINE_DB_MAX_CONNECTIONS",
            "SCORELINE_PREVIEW_CONCURRENCY",
            "SCORELINE_WORKER_CONCURRENCY",
            "SCORELINE_RENDER_LEASE_SECS",
            "SCORELINE_MAX_ACTIVE_RENDERS_PER_TENANT",
            "SCORELINE_MAX_ACTIVE_UPLOADS",
            "SCORELINE_MUTATION_RATE_PER_MINUTE",
            "SCORELINE_UPLOAD_RETENTION_HOURS",
            "SCORELINE_OUTPUT_RETENTION_DAYS",
            "SCORELINE_PREVIEW_RETENTION_DAYS",
            "SCORELINE_VIDEO_ENCODER",
            "SCORELINE_ENCODE_THREADS",
        ];
        for key in keys {
            std::env::remove_var(key);
        }
        let defaults = Config::from_env();
        assert_eq!(defaults.db_max_connections, 10);
        assert_eq!(defaults.preview_concurrency, 2);
        assert_eq!(defaults.worker_concurrency, 1);
        assert_eq!(defaults.render_lease_secs, 120);
        assert_eq!(defaults.max_active_renders_per_tenant, 20);
        assert_eq!(defaults.max_active_uploads_per_tenant, 8);
        assert_eq!(defaults.mutation_rate_per_minute, 120);
        assert_eq!(defaults.upload_retention_hours, 24);
        assert_eq!(defaults.output_retention_days, 0);
        assert_eq!(defaults.preview_retention_days, 0);
        assert_eq!(defaults.video_encoder, "auto");
        assert_eq!(defaults.encode_threads, None);

        std::env::set_var("SCORELINE_DB_MAX_CONNECTIONS", "24");
        std::env::set_var("SCORELINE_PREVIEW_CONCURRENCY", "3");
        std::env::set_var("SCORELINE_WORKER_CONCURRENCY", "4");
        std::env::set_var("SCORELINE_RENDER_LEASE_SECS", "300");
        let tuned = Config::from_env();
        assert_eq!(tuned.db_max_connections, 24);
        assert_eq!(tuned.preview_concurrency, 3);
        assert_eq!(tuned.worker_concurrency, 4);
        assert_eq!(tuned.render_lease_secs, 300);

        // Out-of-range values clamp; garbage falls back to defaults.
        std::env::set_var("SCORELINE_PREVIEW_CONCURRENCY", "0");
        std::env::set_var("SCORELINE_WORKER_CONCURRENCY", "999");
        std::env::set_var("SCORELINE_DB_MAX_CONNECTIONS", "not-a-number");
        std::env::set_var("SCORELINE_RENDER_LEASE_SECS", "5");
        let clamped = Config::from_env();
        assert_eq!(clamped.preview_concurrency, 1);
        assert_eq!(clamped.worker_concurrency, 32);
        assert_eq!(clamped.db_max_connections, 10);
        assert_eq!(clamped.render_lease_secs, 30);

        std::env::remove_var("SCORELINE_WORKER_CONCURRENCY");
        std::env::remove_var("SCORELINE_ENCODE_THREADS");
        std::env::set_var("SCORELINE_VIDEO_ENCODER", "NVENC");
        std::env::set_var("SCORELINE_OUTPUT_RETENTION_DAYS", "30");
        std::env::set_var("SCORELINE_ENCODE_THREADS", "4");
        let knobs = Config::from_env();
        assert_eq!(knobs.video_encoder, "h264_nvenc");
        assert_eq!(knobs.output_retention_days, 30);
        assert_eq!(knobs.encode_threads, Some(4));

        // Zero means automatic thread choice; 3 workers on this host derive
        // a bounded per-encode cap instead of x264's many threads each.
        std::env::set_var("SCORELINE_ENCODE_THREADS", "0");
        assert_eq!(Config::from_env().encode_threads, None);
        std::env::remove_var("SCORELINE_ENCODE_THREADS");
        std::env::set_var("SCORELINE_WORKER_CONCURRENCY", "3");
        let derived = Config::from_env().encode_threads.expect("derived thread cap");
        assert!((2..=8).contains(&derived));

        for key in keys {
            std::env::remove_var(key);
        }
    }
}
