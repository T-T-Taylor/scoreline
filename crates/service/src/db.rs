//! Postgres connection + schema bootstrap. The schema is created with
//! plain `CREATE TABLE IF NOT EXISTS` statements at startup (no
//! migration framework yet; one migration file will replace this when
//! the schema lands in review).

use sqlx::postgres::{PgPool, PgPoolOptions};

/// The single Phase-1 tenant every row hangs off, until GHL OAuth
/// (Phase 2) maps each `location_id` to its own tenant row.
pub const LOCAL_TENANT: &str = "local";

/// The statements run once per process start, in order.
const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS tenants (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL DEFAULT '',
        created_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE TABLE IF NOT EXISTS users (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
        ghl_user_id TEXT,
        email TEXT,
        name TEXT,
        last_login_at TIMESTAMPTZ,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE TABLE IF NOT EXISTS projects (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE TABLE IF NOT EXISTS assets (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        storage_key TEXT NOT NULL,
        original_name TEXT NOT NULL,
        size_bytes BIGINT NOT NULL,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    // A render is an export job instance. `status` doubles as the
    // queue: queued → running → completed | failed | cancelled, with
    // `cancelling` flagged between a running job's phase boundaries.
    "CREATE TABLE IF NOT EXISTS renders (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
        score_asset_id TEXT NOT NULL,
        recording_asset_id TEXT NOT NULL,
        style TEXT NOT NULL DEFAULT 'sheet',
        theme_json TEXT,
        band_json TEXT,
        start_sec DOUBLE PRECISION,
        end_sec DOUBLE PRECISION,
        opacity DOUBLE PRECISION,
        output_width INTEGER,
        output_height INTEGER,
        crop_json TEXT,
        crop_keyframes_json TEXT,
        background_asset_id TEXT,
        falling_style TEXT NOT NULL DEFAULT 'classic',
        timeout_sec DOUBLE PRECISION,
        timeout_text TEXT,
        timeout_text_scale DOUBLE PRECISION NOT NULL DEFAULT 1.0,
        timeout_text_style TEXT NOT NULL DEFAULT 'bold',
        timeout_text_color TEXT NOT NULL DEFAULT '#FFFFFF',
        timeout_text_x DOUBLE PRECISION NOT NULL DEFAULT 0.5,
        timeout_text_y DOUBLE PRECISION NOT NULL DEFAULT 0.5,
        preview BOOLEAN NOT NULL DEFAULT FALSE,
        allow_unreliable_alignment BOOLEAN NOT NULL DEFAULT FALSE,
        ghl_upload_media BOOLEAN NOT NULL DEFAULT FALSE,
        ghl_social_account_ids_json TEXT,
        ghl_social_caption TEXT,
        ghl_social_schedule_at TIMESTAMPTZ,
        ghl_social_post_type TEXT NOT NULL DEFAULT 'post',
        ghl_user_id TEXT,
        ghl_delivery_status TEXT NOT NULL DEFAULT 'none',
        ghl_delivery_error TEXT,
        ghl_media_status TEXT NOT NULL DEFAULT 'none',
        ghl_media_file_id TEXT,
        ghl_media_url TEXT,
        ghl_media_error TEXT,
        ghl_social_status TEXT NOT NULL DEFAULT 'none',
        ghl_social_post_id TEXT,
        ghl_social_error TEXT,
        ghl_delivery_updated_at TIMESTAMPTZ,
        status TEXT NOT NULL DEFAULT 'queued',
        progress_json TEXT,
        error TEXT,
        result_key TEXT,
        claimed_at TIMESTAMPTZ,
        worker_id TEXT,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
        updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS renders_status_idx ON renders (status, created_at)",
    // Phase 3 additions (idempotent on Phase-2 databases):
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS preview BOOLEAN NOT NULL DEFAULT FALSE",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS allow_unreliable_alignment BOOLEAN NOT NULL DEFAULT FALSE",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS output_width INTEGER",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS output_height INTEGER",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS crop_json TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS crop_keyframes_json TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS background_asset_id TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS falling_style TEXT NOT NULL DEFAULT 'classic'",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS timeout_sec DOUBLE PRECISION",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS timeout_text TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS timeout_text_scale DOUBLE PRECISION NOT NULL DEFAULT 1.0",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS timeout_text_style TEXT NOT NULL DEFAULT 'bold'",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS timeout_text_color TEXT NOT NULL DEFAULT '#FFFFFF'",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS timeout_text_x DOUBLE PRECISION NOT NULL DEFAULT 0.5",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS timeout_text_y DOUBLE PRECISION NOT NULL DEFAULT 0.5",
    // GoHighLevel delivery: requested options plus per-stage outcomes.
    // Defaults keep existing renders as plain (non-GHL) exports.
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_upload_media BOOLEAN NOT NULL DEFAULT FALSE",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_social_account_ids_json TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_social_caption TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_social_schedule_at TIMESTAMPTZ",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_social_post_type TEXT NOT NULL DEFAULT 'post'",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_user_id TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_delivery_status TEXT NOT NULL DEFAULT 'none'",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_delivery_error TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_media_status TEXT NOT NULL DEFAULT 'none'",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_media_file_id TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_media_url TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_media_error TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_social_status TEXT NOT NULL DEFAULT 'none'",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_social_post_id TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_social_error TEXT",
    "ALTER TABLE renders ADD COLUMN IF NOT EXISTS ghl_delivery_updated_at TIMESTAMPTZ",
    "CREATE TABLE IF NOT EXISTS render_events (
        id BIGSERIAL PRIMARY KEY,
        render_id TEXT NOT NULL REFERENCES renders(id) ON DELETE CASCADE,
        payload TEXT NOT NULL,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS render_events_render_idx ON render_events (render_id, id)",
    // Phase 2 additions (idempotent on databases created by Phase 1):
    // GHL OAuth token storage per tenant, and a unique key on the
    // GHL user id (partial so the NULL-id dev user can coexist).
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS ghl_access_token TEXT",
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS ghl_refresh_token TEXT",
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS ghl_expires_at TIMESTAMPTZ",
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS ghl_scope TEXT",
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS ghl_company_id TEXT",
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS ghl_company_refresh_token TEXT",
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS status TEXT NOT NULL DEFAULT 'active'",
    "CREATE UNIQUE INDEX IF NOT EXISTS users_ghl_user_id_key ON users (ghl_user_id) WHERE ghl_user_id IS NOT NULL",
    // Pending GoHighLevel sign-ins waiting for the user to choose which
    // installed sub-account (workspace) to open. A Company-level token can
    // cover several installed locations; the opaque id rides in an
    // httpOnly cookie and the row expires after a few minutes.
    "CREATE TABLE IF NOT EXISTS oauth_pending (
        id TEXT PRIMARY KEY,
        company_id TEXT NOT NULL,
        access_token TEXT NOT NULL,
        access_expires_at TIMESTAMPTZ,
        refresh_token TEXT,
        scope TEXT,
        ghl_user_id TEXT,
        locations_json TEXT NOT NULL,
        expires_at TIMESTAMPTZ NOT NULL,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS oauth_pending_expires_idx ON oauth_pending (expires_at)",
    // Structured feedback from the preview GUI / hosted web app. The
    // full report (JSON + Markdown + screenshot) lives under
    // `feedback/<id>/` in object storage; this row is the review index.
    "CREATE TABLE IF NOT EXISTS feedback (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL,
        user_id TEXT,
        project_id TEXT,
        render_id TEXT,
        kind TEXT NOT NULL,
        title TEXT NOT NULL,
        description TEXT NOT NULL,
        status TEXT NOT NULL DEFAULT 'open',
        report_key TEXT NOT NULL,
        markdown_key TEXT NOT NULL,
        screenshot_key TEXT,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS feedback_tenant_idx ON feedback (tenant_id, created_at DESC)",
    "CREATE INDEX IF NOT EXISTS feedback_kind_idx ON feedback (tenant_id, kind, created_at DESC)",
    // Dashboard/workspace listing indexes: every list query filters by
    // tenant/project and sorts newest first.
    "CREATE INDEX IF NOT EXISTS projects_tenant_idx ON projects (tenant_id, created_at DESC)",
    "CREATE INDEX IF NOT EXISTS assets_project_idx ON assets (project_id, tenant_id, created_at DESC)",
    "CREATE INDEX IF NOT EXISTS renders_project_idx ON renders (project_id, tenant_id, created_at DESC)",
    // Chunked/resumable upload sessions: the client appends byte ranges to
    // a scratch file, then finalizes into an assets row. Completed rows keep
    // their asset_id so a retried complete request is idempotent.
    "CREATE TABLE IF NOT EXISTS uploads (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        file_name TEXT NOT NULL,
        extension TEXT NOT NULL DEFAULT '',
        size_bytes BIGINT NOT NULL,
        received_bytes BIGINT NOT NULL DEFAULT 0,
        asset_id TEXT,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
        updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    "CREATE INDEX IF NOT EXISTS uploads_tenant_idx ON uploads (tenant_id, updated_at DESC)",
    "CREATE INDEX IF NOT EXISTS uploads_project_idx ON uploads (project_id, updated_at DESC)",
    // Per-user bearer tokens for external MCP clients (team chat bots).
    // Only the SHA-256 hash is stored; the plaintext token is shown once
    // when it is created and can be revoked at any time.
    "CREATE TABLE IF NOT EXISTS mcp_tokens (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
        user_id TEXT,
        name TEXT NOT NULL,
        token_hash TEXT NOT NULL UNIQUE,
        token_prefix TEXT NOT NULL,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
        last_used_at TIMESTAMPTZ,
        revoked_at TIMESTAMPTZ
    )",
    "CREATE INDEX IF NOT EXISTS mcp_tokens_tenant_idx ON mcp_tokens (tenant_id, created_at DESC)",
    // Cross-process live-preview build leases: only the holder builds a
    // pair; other API replicas report "building". Expired leases are
    // reclaimed automatically, so a crashed API never wedges a pair.
    "CREATE TABLE IF NOT EXISTS preview_leases (
        cache_key TEXT PRIMARY KEY,
        owner TEXT NOT NULL,
        expires_at TIMESTAMPTZ NOT NULL,
        created_at TIMESTAMPTZ NOT NULL DEFAULT now()
    )",
    // Render change notifications for SSE: triggers publish the render id on
    // one channel; the API's single PgListener fans out to watchers.
    "CREATE OR REPLACE FUNCTION scoreline_notify_render() RETURNS trigger AS $$
     DECLARE rid TEXT;
     BEGIN
       IF TG_TABLE_NAME = 'renders' THEN
         rid := NEW.id;
       ELSE
         rid := NEW.render_id;
       END IF;
       PERFORM pg_notify('scoreline_renders', rid);
       RETURN NEW;
     END;
     $$ LANGUAGE plpgsql",
    "CREATE OR REPLACE TRIGGER renders_notify
        AFTER INSERT OR UPDATE OF status, progress_json ON renders
        FOR EACH ROW EXECUTE FUNCTION scoreline_notify_render()",
    "CREATE OR REPLACE TRIGGER render_events_notify
        AFTER INSERT ON render_events
        FOR EACH ROW EXECUTE FUNCTION scoreline_notify_render()",
];

/// Connects and ensures the schema exists, seeding the Phase-1 tenant.
///
/// Bootstrap runs inside a transaction behind a Postgres advisory lock
/// so API and worker can start at the same time — `CREATE INDEX IF NOT
/// EXISTS` alone is still racy against a concurrently-creating peer
/// (`duplicate key ... pg_class_relname_nsp_index`).
pub async fn connect(database_url: &str, max_connections: u32) -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(max_connections.max(1))
        .connect(database_url)
        .await?;
    let mut tx = pool.begin().await?;
    // Arbitrary but fixed key for "scoreline schema bootstrap".
    sqlx::query("SELECT pg_advisory_xact_lock(837005)")
        .execute(&mut *tx)
        .await?;
    for statement in SCHEMA {
        sqlx::query(statement).execute(&mut *tx).await?;
    }
    sqlx::query("INSERT INTO tenants (id, name, status) VALUES ($1, $2, 'active') ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name")
        .bind(LOCAL_TENANT)
        .bind("Phase 1 — single shared tenant (pre-GHL OAuth)")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(pool)
}
