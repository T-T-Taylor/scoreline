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
    "ALTER TABLE tenants ADD COLUMN IF NOT EXISTS status TEXT NOT NULL DEFAULT 'active'",
    "CREATE UNIQUE INDEX IF NOT EXISTS users_ghl_user_id_key ON users (ghl_user_id) WHERE ghl_user_id IS NOT NULL",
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
