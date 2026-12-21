# scoreline-service

The web backend: an axum HTTP API (`api`) and a render worker (`worker`)
sharing one Postgres data model. Both run the same pipeline the
`scoreline` CLI drives (via `scoreline-export::run_job`).

**Phase 2 status:** browsers sign in with their GoHighLevel account (GHL
Marketplace OAuth) or the env-gated dev login; sessions are httpOnly JWT
cookies; every row is scoped to a tenant (a GHL `location_id`); the API
serves the built Svelte app when `SCORELINE_STATIC_DIR` is set. The Phase-1
`X-Api-Key` remains as a fallback authenticator for tooling, mapping to the
`local` tenant. GHL login uses the marketplace chooselocation flow, exchanges
the code for a Location token, and reads workspace/user names from the
`/locations/{id}` and `/users/{id}` APIs (best-effort). Quick preview renders
(480p draft of a short window) are part of the render queue. Still ahead:
presigned uploads/S3 and a true live stream.

## Running locally

```console
# Postgres — or point SCORELINE_DATABASE_URL at any PG 14+.
$ docker run -d --name scoreline-pg \
    -e POSTGRES_USER=scoreline -e POSTGRES_PASSWORD=scoreline \
    -e POSTGRES_DB=scoreline -p 5432:5432 postgres:16

# Terminal 1 — API (dev auth on)
$ SCORELINE_API_KEY=dev SCORELINE_AUTH_DEV=true \
  cargo run -p scoreline-service --bin api

# Terminal 2 — worker (with the pipeline's runtime deps on the path:
# libpdfium.so, oemer venv, FFmpeg — see the repo README)
$ SCORELINE_PDFIUM_LIB=$PWD/testdata/lib/libpdfium.so \
  PATH=$HOME/.venvs/omr/bin:$PATH \
  cargo run -p scoreline-service --bin worker
```

For the web UI, run the Svelte dev server from `frontend/` — Vite proxies
`/api` to the API on `localhost:8080`, so the session cookie flows
same-origin:

```console
$ (cd frontend && npm run dev)   # http://localhost:5173 — dev log in
```

Build release for anything that touches a real render — the DTW and
sheet-band loops are many times slower in a debug build:
`cargo build --release -p scoreline-service`.

## Environment

| Variable | Default | |
|---|---|---|
| `SCORELINE_DATABASE_URL` | `postgres://scoreline:scoreline@localhost:5432/scoreline` | |
| `SCORELINE_DATA_DIR` | `service-data` | shared asset/OMR-cache/output volume |
| `SCORELINE_API_KEY` | `dev-secret-change-me` | fallback `X-Api-Key` → `local` tenant |
| `SCORELINE_HTTP_ADDR` | `0.0.0.0:8080` | API bind address |
| `SCORELINE_SESSION_SECRET` | dev default | signs session JWTs; ≥ 32 bytes in prod |
| `SCORELINE_COOKIE_SECURE` | `false` | add `Secure` to cookies (set behind TLS) |
| `SCORELINE_AUTH_DEV` | `false` | expose `POST /api/auth/dev` on loopback requests only — off in prod |
| `SCORELINE_STATIC_DIR` | — | if set, API serves the built frontend `dist/` |
| `SCORELINE_DB_MAX_CONNECTIONS` | `10` | Postgres pool size per process |
| `SCORELINE_PREVIEW_CONCURRENCY` | `2` | live-preview bundle builds the API runs at once (others queue) |
| `SCORELINE_WORKER_CONCURRENCY` | `1` | renders each worker process runs in parallel |
| `SCORELINE_RENDER_LEASE_SECS` | `120` | re-queue a render whose worker stopped heartbeating after this |
| `SCORELINE_APP_URL` | `http://localhost:5173` | where the browser lands post-login |
| `GHL_CLIENT_ID` / `GHL_CLIENT_SECRET` | — | marketplace app — set to enable GHL login |
| `GHL_REDIRECT_URI` | `http://localhost:5173/api/auth/callback/scoreline` | |
| `GHL_AUTHORIZE_URL` | `https://marketplace.gohighlevel.com` | chooselocation base (use `marketplace.leadconnectorhq.com` for white-label) |
| `GHL_TOKEN_URL` | `https://services.leadconnectorhq.com/oauth/token` | |
| `GHL_API_BASE` | `https://services.leadconnectorhq.com` | `GET /locations/{id}` and `GET /users/{id}` |
| `GHL_SCOPE` | `locations.readonly oauth.readonly` | must be enabled on the app's live version; add `users.readonly` for real user names/emails |
| `GHL_VERSION_ID` | — | optional `version_id` pin for the authorize URL (from the portal Install Link) |
| `SCORELINE_PDFIUM_LIB` | — | path to `libpdfium.so` (pipeline) |

Health reports the auth posture:
`{"ok":true,"phase":2,"auth":{"dev":true,"ghl":false}}`.

## API

Two authenticators, both resolving to a tenant:

- **Session cookie** — `scoreline_session` (httpOnly, SameSite=Lax, 30-day
  JWT). Issued by dev login or the GHL callback.
- **`X-Api-Key` / `Authorization: Bearer`** — Phase-1 fallback for
  tooling and external feedback clients, scoped to the `local` tenant.

`/health` and `/api/auth/*` are public; everything else requires one of the
two. `/health` returns `{ ok, service, phase, auth: { dev, ghl }, web: { version } }`
with `Cache-Control: no-store`; `web.version` fingerprints the served
`index.html` (null when no static build is present). Open app tabs poll it and
offer a refresh prompt when the fingerprint changes after a deploy.

```
GET   /api/auth/login                       → { url } (GHL authorize URL; sets CSRF state cookie)
GET   /api/auth/callback/scoreline          ← code+state+location → session cookie, redirect to app
POST  /api/auth/dev                         (SCORELINE_AUTH_DEV=true, loopback only) → session cookie
POST  /api/auth/logout                      → clears session cookie
GET   /api/auth/me                          → { auth, user, tenant } — 401 when logged out
POST  /api/projects                         { name } → project
GET   /api/projects                         → [project]
POST  /api/projects/{p}/assets              multipart (file[, kind]) → asset
GET   /api/projects/{p}/assets              → [asset]
GET   /api/assets/{id}/file                 → bytes (inline; ?download=1 saves; supports Range)
POST  /api/projects/{p}/renders             { score_asset_id, recording_asset_id,
                                              style: "sheet"|"falling",
                                              falling_style?: "classic"|"neon"|"minimal",
                                              theme?, band?, start_sec?, end_sec?,
                                              opacity?, background_asset_id?,
                                              timeout_sec?, timeout_text?,
                                              timeout_text_scale?, timeout_text_style?,
                                              timeout_text_color?,
                                              output_width?, output_height?, crop?,
                                              preview? } → render
GET   /api/projects/{p}/renders             → [render]
GET   /api/projects/{p}/renders/{r}         → render (status, progress_json, error, result_key)
POST  /api/projects/{p}/renders/{r}/cancel  → render (status: cancelling)
GET   /api/projects/{p}/renders/{r}/events  → SSE: event "progress" (Progress JSON),
                                              event "status" (final render), then close
GET   /api/projects/{p}/renders/{r}/output  → annotated MP4 (when completed; inline for <video>,
                                              supports Range; ?download=1 saves)

POST  /api/feedback                         { FeedbackReport } → feedback row
GET   /api/feedback?project_id=&kind=       → [feedback row]
GET   /api/feedback/{id}                    → { row, report }
POST  /api/feedback/{id}/status             { status: open|reviewed|planned|declined }
GET   /api/feedback/{id}/report             → report.json
GET   /api/feedback/{id}/markdown           → report.md
GET   /api/feedback/{id}/screenshot         → screenshot.png (when attached)
```

Feedback rows are tenant-scoped and live in `feedback`, with the full
bundle under `feedback/<id>/` on the shared volume. External clients
post the same `FeedbackReport` JSON with a bearer API key; the web app
posts from the browser session. `preview: true` asks for a 480p
`ultrafast` draft — the worker still runs the same OMR and alignment, so
progress events are indistinguishable.

Asset `kind` is `score`, `recording`, or `background`; when omitted it is
inferred from the extension (PDF → score, common image formats →
background, everything else → recording). Background assets accept images
(PNG/JPEG/WebP/GIF/BMP) or videos (MP4/MOV/MKV/WebM/M4V) and replace the
recording's video picture in both preview and export while the recording
still drives timing and audio. `timeout_sec` (0–86400, optional) fades the
visualization out after that many seconds of the rendered output and shows
`timeout_text` (≤2000 characters) in its place while the recording keeps
playing; both columns are nullable and unset preserves the old behavior.
The promo text is customizable with `timeout_text_scale` (0.25–4.0,
default 1.0), `timeout_text_style` (`bold` default, `regular`, `italic`,
or `bold-italic`) and `timeout_text_color` (`#RRGGBB`, default `#FFFFFF`);
their columns have matching NOT NULL defaults so existing renders keep
the original white bold look.

`theme.highlight_effect` selects how sounding notes, pressed keys, and
highlighted sheet noteheads light up: `glow` (default — the selected
track/active colors), `fire` (flickering embers, flames and rising
sparks), `sparkle` (twinkling warm-white sparks), or `rainbow` (cycling
hues with a white-hot core). The editor exposes it as **Light-up effect**
and sends it inside the render's theme JSON; the worker validates the
typed `Theme`, and themes saved before the field existed parse as `glow`.
The effect helpers live in `scoreline-core` and are mirrored by the
browser preview, so preview and export animate identically.

Every project/asset/render query is scoped by the authenticated tenant —
foreign rows read as 404, never as a leak. Uploads stream to a temp file
under the shared volume and are moved into place (no whole-file buffering);
served media supports single-range requests so `<video>` seeking works.

### GHL OAuth flow

1. The app redirects the browser to
   `{GHL_AUTHORIZE_URL}/v2/oauth/chooselocation` with
   `response_type=code`, `client_id`, redirect URI, scope, a random
   `state` (also set as the CSRF state cookie),
   `loginWindowOpenMode=self` so login stays in the same tab, and
   `reconnect=true` so already-installed sub-accounts remain selectable
   (GHL's reconnect/account-picker flow).
2. The marketplace shows the chooselocation screen; on consent it
   redirects to `GHL_REDIRECT_URI?code=…&state=…` (sometimes also
   `location=…`).
3. The callback requires the `state` cookie to exist and match, exchanges
   `code` at `GHL_TOKEN_URL` (form-encoded, `authorization_code` grant,
   `user_type=Location`), and takes the `locationId`/`userId` from the
   token response. Agency/bulk installs return a Company token instead of
   a Location token: the callback then resolves the sub-account from the
   callback's `location`, a single `approvedLocations` entry, or
   `GET /oauth/installed-locations` (needs `oauth.readonly`, newest
   install first).
4. Workspace and user names are fetched best-effort from
   `GET {GHL_API_BASE}/locations/{locationId}` (needs
   `locations.readonly`) and `GET {GHL_API_BASE}/users/{userId}` (needs
   the optional `users.readonly` scope, `Version: v3`). Failures fall
   back to "GoHighLevel workspace" / "GoHighLevel user".
5. The location upserts a tenant row carrying the fresh tokens; the GHL
   user (`ghl-<userId>`) upserts under it; a 30-day session cookie is
   issued and the browser redirects to `SCORELINE_APP_URL/?signed_in=1`.
6. Any failure (cancelled consent, state mismatch, token exchange error)
   redirects back to `SCORELINE_APP_URL/?login_error=…`; the login page
   shows the message and strips the query param.

### Live preview bundles

`POST /api/projects/{p}/preview-bundle { score_asset_id, recording_asset_id }`
returns the cached bundle (200) when the pair is already built, or starts a
background build and returns 202 `{ "state": "building" }`. The build is
single-flight per pair and bounded by `SCORELINE_PREVIEW_CONCURRENCY` (extra
requests wait in-process, duplicate opens share one build), and it no longer
holds an HTTP request open for the minutes-long OMR pass. Poll
`GET /api/projects/{p}/preview-bundle?score_asset_id=…&recording_asset_id=…`:
202 carries `{ "state": "building", "progress": {…} }`, 200 streams the
finished bundle, and 500 `{ "error": "…" }` reports a failed build. The
older `GET /preview-progress`, `GET /preview-version` and mask endpoints
remain available.

### Render workers and scaling

Queued renders are claimed with `FOR UPDATE SKIP LOCKED`, so several worker
processes and/or `SCORELINE_WORKER_CONCURRENCY` jobs per process share the
queue. A running job heartbeats `renders.claimed_at` every second; if its
worker dies, `requeue_stale` (run at worker startup and every 15 s) re-queues
the render once `SCORELINE_RENDER_LEASE_SECS` has passed (a stale
`cancelling` row is finalized as `cancelled`). Progress and terminal updates
are guarded by the claiming `worker_id`, so a reclaimed render can never be
overwritten by its old worker. OMR page results are cached atomically under
`SCORELINE_DATA_DIR/cache/omr`; every transcription uses its own temporary
scratch directory.

### Dev login

`POST /api/auth/dev` (only when `SCORELINE_AUTH_DEV=true` **and** the
request is a direct loopback request — `Host` is `localhost`,
`*.localhost`, `127.0.0.1`, or `::1`, with no `X-Forwarded-For` /
`Forwarded` / `CF-Connecting-IP` / `CF-Ray` headers) upserts a `dev-user`
under the `local` tenant and issues a session, so the whole stack except
the real OAuth consent can be exercised without a marketplace app. On a
public hostname (Cloudflare tunnel, Caddy, any reverse proxy) `/health`
reports `auth.dev: false` and the endpoint returns 404, so the login page
never shows the dev button there — even if local runs keep the flag on.
Compose defaults the flag to `false`.

## How it fits together

```
api (axum) ──┬── Postgres: tenants · users · projects · assets · renders · render_events
             └── SSE: replays render_events for one render
worker ──────┴── claims renders (FOR UPDATE SKIP LOCKED), runs
                 scoreline-export::run_job, persists Progress events
shared volume ─ assets/ (uploads) · outputs/ · cache/omr (warm OMR cache)
```

- `tenants` is keyed by GHL `location_id` (`local` in dev) and carries the
  GHL tokens per workspace; `users` key by GHL user id (partial unique index
  so the NULL-id dev user coexists). Sessions ride a `SessionClaims` JWT.
- Schema bootstrap runs inside a Postgres advisory lock so API and worker can
  start concurrently without racing `CREATE INDEX IF NOT EXISTS`.
- `status` on `renders` doubles as the queue
  (queued → running → completed | failed | cancelled).
- Storage is behind `storage::Storage` — the MinIO/S3 implementation and
  presigned uploads slot in there.
- The OMR cache lives in the shared volume (`cache/omr`), content-keyed
  per score+DPI just like the CLI's `~/.cache/scoreline/omr` — a
  score transcribed once never pays the minutes-per-page oemer cost
  again.