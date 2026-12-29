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
(480p draft of a short window) are part of the render queue. Large
recordings upload in resumable chunks (so they pass proxy body caps), and
the stack runs under user-level systemd units. Still ahead: S3/MinIO
storage with presigned uploads (the `Storage` trait is ready for it).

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
| `SCORELINE_VIDEO_ENCODER` | `auto` | `auto` (try `h264_nvenc`, fall back to libx264), `libx264`, or `h264_nvenc` |
| `SCORELINE_ENCODE_THREADS` | derived | libx264 thread cap per encode; when worker concurrency > 1 and unset: `cores / concurrency` (clamped 2–8); `0` = encoder default |
| `SCORELINE_MAX_ACTIVE_RENDERS_PER_TENANT` | `20` | non-terminal renders (`queued`+`running`+`cancelling`) a tenant may hold at once |
| `SCORELINE_MAX_ACTIVE_UPLOADS` | `8` | unfinished chunked-upload sessions per tenant |
| `SCORELINE_MUTATION_RATE_PER_MINUTE` | `120` | per-tenant budget for project/upload/render/feedback creation; `0` disables |
| `SCORELINE_UPLOAD_RETENTION_HOURS` | `24` | age at which abandoned uploads/temp files/stale OMR scratch dirs are cleaned |
| `SCORELINE_OUTPUT_RETENTION_DAYS` | `0` | delete completed render outputs older than N days (`0` keeps forever) |
| `SCORELINE_PREVIEW_RETENTION_DAYS` | `0` | delete preview cache dirs untouched for N days (`0` keeps forever) |
| `SCORELINE_APP_URL` | `http://localhost:5173` | public base URL used for post-login redirects, MCP example links, and the feedback worker's post-deploy health check |
| `GHL_CLIENT_ID` / `GHL_CLIENT_SECRET` | — | marketplace app — set to enable GHL login |
| `GHL_REDIRECT_URI` | `http://localhost:5173/api/auth/callback/scoreline` | |
| `GHL_AUTHORIZE_URL` | `https://marketplace.gohighlevel.com` | chooselocation base (use `marketplace.leadconnectorhq.com` for white-label) |
| `GHL_TOKEN_URL` | `https://services.leadconnectorhq.com/oauth/token` | |
| `GHL_API_BASE` | `https://services.leadconnectorhq.com` | `GET /locations/{id}` and `GET /users/{id}` |
| `GHL_SCOPE` | `locations.readonly oauth.readonly medias.readonly medias.write socialplanner/account.readonly socialplanner/post.write` | must be enabled on the app's live version; add `users.readonly` for real user names/emails; `medias.readonly` enables the GHL Media Library import picker and the last three scopes enable GHL Media Library / Social Planner export delivery (reconnect once after adding them) |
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
GET   /api/auth/login                       → { url } (GHL account OAuth URL; ?flow=agency uses the agency reconnect/workspace chooser, ?scope=export adds delivery scopes; sets CSRF state cookie)
GET   /api/auth/callback/scoreline          ← code+state+location → session cookie (or workspace chooser), redirect to app
GET   /api/auth/workspace                   → { workspaces } (pending multi-sub-account sign-in only)
POST  /api/auth/workspace                   { location_id } → session cookie + me (completes the chooser)
POST  /api/auth/dev                         (SCORELINE_AUTH_DEV=true, loopback only) → session cookie
POST  /api/auth/logout                      → clears session cookie
GET   /api/auth/me                          → { auth, user, tenant } — 401 when logged out
POST  /api/projects                         { name } → project
GET   /api/projects                         → [project]
DELETE /api/projects/{p}                    → 204, deletes project rows, stored assets/outputs, upload scratch and preview cache
POST  /api/projects/{p}/assets              multipart (file[, kind]) → asset (legacy/small files)
GET   /api/projects/{p}/assets              → [asset]
GET   /api/assets/{id}/file                 → bytes (inline; ?download=1 saves; supports Range)
POST  /api/projects/{p}/uploads             { file_name, kind?, size } → 201 upload session
GET   /api/projects/{p}/uploads/{u}         → session { uploaded, chunk_size, completed, asset_id }
PUT   /api/projects/{p}/uploads/{u}/chunk?offset=N  raw bytes → append a chunk (≤ 32 MiB; 409 on offset mismatch)
POST  /api/projects/{p}/uploads/{u}/complete → asset (idempotent; 409 while incomplete)
DELETE /api/projects/{p}/uploads/{u}        → 204, drops the session and scratch file
POST  /api/projects/{p}/renders             { score_asset_id, recording_asset_id,
                                              style: "sheet"|"falling",
                                              falling_style?: "classic"|"neon"|"minimal"|"rousseau",
                                              theme?, band?, start_sec?, end_sec?,
                                              opacity?, background_asset_id?,
                                              ghl?: { upload_media, social_post?: {
                                                account_ids, caption, schedule_at,
                                                post_type?: "post"|"reel" } },
                                              timeout_sec?, timeout_text?,
                                              timeout_text_scale?, timeout_text_style?,
                                              timeout_text_color?,
                                              output_width?, output_height?, crop?,
                                              preview? } → render
GET   /api/projects/{p}/renders             → [render]
GET   /api/projects/{p}/renders/{r}         → render (status, progress_json, error, result_key,
                                              GHL delivery request/status fields)
POST  /api/projects/{p}/renders/{r}/cancel  → render (status: cancelling)
POST  /api/projects/{p}/renders/{r}/ghl-delivery/retry
                                              { schedule_at? } → render (re-queues failed GHL delivery;
                                              reuses uploaded Media Library video)
GET   /api/projects/{p}/renders/{r}/events  → SSE: event "progress" (Progress JSON),
                                              event "status" (final render), then close
GET   /api/projects/{p}/renders/{r}/output  → annotated MP4 (when completed; inline for <video>,
                                              supports Range; ?download=1 saves)
GET   /api/ghl/social-accounts              → { connected, login_available, accounts: [
                                              { id, name, platform, kind, is_expired } ],
                                              error, reconnect_required }

POST  /api/feedback                         { FeedbackReport } → feedback row
GET   /api/feedback?project_id=&kind=       → [feedback row]
GET   /api/feedback/{id}                    → { row, report }
POST  /api/feedback/{id}/status             { status: open|reviewed|planned|declined|fixed|failed }
GET   /api/feedback/{id}/report             → report.json
GET   /api/feedback/{id}/markdown           → report.md
GET   /api/feedback/{id}/screenshot         → screenshot.png (when attached)

GET   /api/mcp/tokens                       → [MCP token] (prefix/creator/last used; never the secret)
POST  /api/mcp/tokens                       { name } → { token, ...record } (secret shown once)
DELETE /api/mcp/tokens/{id}                 → 204, revokes the token immediately
POST  /mcp                                  → MCP Streamable HTTP endpoint (JSON-RPC 2.0)
GET   /api/share/render-output?token=…      → signed temporary playback/download link for one MP4
```

## MCP server (team chat bots)

Team members can drive Scoreline from an MCP-capable chat bot. The API
serves a stateless **MCP Streamable HTTP** endpoint at `POST /mcp`
(`initialize`, `ping`, `tools/list`, `tools/call`; JSON responses, or a
single SSE event when a client only accepts `text/event-stream`).

**Authentication.** Sign in to the web app and click **Connect AI** in the
top bar (Projects dashboard or workspace). Create a named token there and
copy it immediately — only its SHA-256 hash is stored. Each token is
scoped to that user's tenant and remembers the creating user so GHL
Social Planner posts keep their author. Send it as
`Authorization: Bearer slmcp_…` (or `X-Api-Key`); clients that can only
configure a URL may use `https://…/mcp?token=slmcp_…`. Tokens can be
listed and revoked from the same dialog; revocation takes effect on the
next request.

```json
{
  "mcpServers": {
    "scoreline": {
      "type": "http",
      "url": "https://scoreline.example.com/mcp",
      "headers": { "Authorization": "Bearer slmcp_…" }
    }
  }
}
```

**Tools.** `list_projects`, `get_project`, `create_project`,
`list_renders`, `get_render`, `create_export`, `cancel_render`,
`retry_ghl_delivery`, `get_render_output_link`,
`get_ghl_social_accounts`. `create_export` accepts the same options as
`POST /api/projects/{p}/renders` (clip window, style, theme/band, crop and
keyframes, output size, teaser promo, GHL delivery) but always creates a
full-quality export (`preview` is rejected, quick drafts stay web-only).
It validates and rate-limits through the same shared `ops` layer as the
HTTP API. `get_render` exposes progress, errors and GHL delivery stages;
finished exports get a temporary signed output link (24 h by default,
up to 30 days). All tools are tenant-scoped by the bearer token.

Example:

```console
$ curl -sS https://scoreline.example.com/mcp \
    -H "Authorization: Bearer $SCORELINE_MCP_TOKEN" \
    -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

Feedback rows are tenant-scoped and live in `feedback`, with the full
bundle under `feedback/<id>/` on the shared volume. External clients
post the same `FeedbackReport` JSON with a bearer API key; the web app
posts from the browser session. The local `scoreline-feedback-agent`
systemd unit watches that shared volume, screens new reports, moves
accepted items to `planned`, completed fixes to `fixed`, rejected items
to `declined`, and items needing clarification to `reviewed` (see
`scripts/feedback_agent.py`). `preview: true` asks for a 480p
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

`falling_style` accepts `classic` (default), `neon`, `minimal`, or
`rousseau`. The `rousseau` style is a concert overlay modeled on
Rousseau's piano visualizations: a transparent stage that keeps the
recording (or chosen background layer) visible behind the notes and in
the clear footer below the keys, a tall glossy keybed, rounded falling
bars, and a colored bloom with curling smoke and drifting sparks where
notes meet the keys. With the default `glow` effect, bars, pressed keys,
bloom, smoke and sparks use the selected track colors — or the right/left
hand colors when `falling_hand_colors` is on — with white-hot cores;
`fire`, `sparkle`, and `rainbow` recolor the glow. Like the other falling
variants it is stored as a string on the render row, so no database
migration is needed.

Every project/asset/render query is scoped by the authenticated tenant —
foreign rows read as 404, never as a leak. Uploads stream to a temp file
under the shared volume and are moved into place (no whole-file buffering);
served media supports single-range requests so `<video>` seeking works.

### GHL OAuth flow

1. There are two GHL entry points. The default (account) flow is for
   location-scoped users: the backend builds
   `{GHL_AUTHORIZE_URL}/oauth/chooselocation` **without**
   `reconnect=true` and wraps it in `/oauth/login?mktph=<base64>` so GHL
   signs the user in first. Its scope omits agency-only permissions
   (`oauth.readonly`, `oauth.write`). GHL's v2 `reconnect=true` screen is
   agency-only in practice: location users land on a sub-account picker
   that fails with “Failed to load locations”, before Scoreline sees a
   callback. `?flow=agency` instead redirects to
   `{GHL_AUTHORIZE_URL}/v2/oauth/chooselocation` with the full scope and
   `reconnect=true` for agency admins; the login page's **Agency
   sign-in** button and **Switch workspace** use this flow. Both URLs
   carry `response_type=code`, `client_id`, redirect URI, scope, a random
   `state` (also set as the CSRF state cookie), and
   `loginWindowOpenMode=self`. The marketplace app must allow
   sub-accounts to install it (**Who can install: Both Agency &
   Sub-account**) for the account flow to succeed.
2. The marketplace shows the chooselocation screen; on consent it
   redirects to `GHL_REDIRECT_URI?code=…&state=…` (sometimes also
   `location=…`). A location-scoped account login returns a Location
   token directly.
3. The callback requires the `state` cookie to exist and match, exchanges
   `code` at `GHL_TOKEN_URL` (form-encoded, `authorization_code` grant,
   `user_type=Location`), and takes the `locationId`/`userId` from the
   token response. Agency/bulk installs return a Company token instead of
   a Location token: the callback then resolves the sub-account from the
   callback's `location`/`locationId`, a single `approvedLocations`
   entry, or `GET /oauth/installed-locations` (needs `oauth.readonly`;
   `restrictToUserLocations=true`, all pages). When that leaves more than
   one installed workspace, it does **not** guess: the Company token is
   held in `oauth_pending` behind an httpOnly `scoreline_oauth_pending`
   cookie (10-minute TTL), any old session cookie is cleared, and the
   browser is sent to `/?choose_workspace=1` to pick named workspaces via
   `GET/POST /api/auth/workspace`. Choosing one mints the Location token
   and issues the session; only a single candidate signs in directly.
   The account flow omits `oauth.readonly`, so a Company token that
   arrives there fails with a readable “use Agency sign-in” message
   instead of calling the installed-locations API.
4. **Company → Location token exchange.** Sub-account APIs (Media
   Library uploads, Social Planner posts) reject agency-level Company
   tokens. When the install returned a Company token, the callback calls
   `POST {GHL_API_BASE}/oauth/location-token` (`Version: v3`,
   `Authorization: Bearer <company token>`, form `companyId` +
   `locationId`, needs `oauth.write`) and stores the returned Location
   token and its refresh token on the tenant, keeping the Company refresh
   token + company id (`tenants.ghl_company_id`,
   `tenants.ghl_company_refresh_token`) as a fallback for minting another
   Location token later. Existing tenants still holding a Company token
   are upgraded transparently on their next GHL API call
   (`ghl::tenant_access_token`): it reads the token's `authClass` claim,
   mints a Location token, and falls back to refreshing the Company token
   and minting again if needed. If the exchange fails at login the
   Company token is kept so sign-in still works and the runtime retries
   later.
5. Workspace and user names are fetched best-effort from
   `GET {GHL_API_BASE}/locations/{locationId}` (needs
   `locations.readonly`) and `GET {GHL_API_BASE}/users/{userId}` (needs
   the optional `users.readonly` scope, `Version: v3`). Failures fall
   back to "GoHighLevel workspace" / "GoHighLevel user".
6. The location upserts a tenant row carrying the fresh tokens; the GHL
   user (`ghl-<userId>`) upserts under it; a 30-day session cookie is
   issued and the browser redirects to `SCORELINE_APP_URL/?signed_in=1`
   (or `/?choose_workspace=1` for the workspace chooser above). The web
   app's header also offers **Switch workspace** for GHL sessions, which
   restarts the agency flow and returns to the chooser when several
   sub-accounts are installed.
7. Any failure (cancelled consent, state mismatch, token exchange error)
   redirects back to `SCORELINE_APP_URL/?login_error=…`; the login page
   shows the message and strips the query param.

### Chunked uploads

Recordings are routinely 130–180 MB, which is over Cloudflare's 100 MB
proxy request-body cap (and long single-request uploads also risk its
100 s timeout). The web client therefore uploads in resumable chunks via
`/api/projects/{p}/uploads`:

1. `POST .../uploads { file_name, kind?, size }` validates the
   file name/kind/size (same rules as multipart, 4 GiB max), enforces the
   per-tenant active-upload quota, creates a scratch file under
   `SCORELINE_DATA_DIR/tmp/uploads/<upload-id>.upload`, and returns
   `chunk_size` (4 MiB). `uploaded` starts at 0.
2. `PUT .../uploads/{u}/chunk?offset=N` appends raw bytes at `N`. `N`
   must equal the session's current `uploaded` byte count, otherwise the
   server answers `409` with the actual offset; `GET .../uploads/{u}`
   reports `uploaded` so a retried client resumes from what the server
   actually has instead of starting over. Each chunk is capped at 32 MiB
   (4 MiB × 8) and may not exceed the declared `size`; oversized chunks
   are rejected while streaming and the scratch file is truncated back
   to the last committed offset.
3. `POST .../uploads/{u}/complete` verifies all bytes arrived, moves the
   scratch file into `assets/`, inserts the `assets` row, and returns
   `201` with the asset. Calling complete again returns the same asset
   (idempotent retry after a lost response).
4. `DELETE .../uploads/{u}` cancels an in-progress session and removes
   its scratch file. Sessions idle for `SCORELINE_UPLOAD_RETENTION_HOURS`
   are removed by the hourly housekeeping task (along with orphaned
   scratch files).

The legacy multipart `POST .../assets` endpoint remains for small files
and tooling. The browser always uses the chunked path and reports upload
progress in the project workspace.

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
remain available. Mask PNGs are cut into horizontal tiles of
`sheet.mask_tile_width` (4096) strip pixels; fetch
`GET /preview-bundle/masks/{ink|line}?score_asset_id=…&recording_asset_id=…&tile=<n>`
for the n-th slice (the bundle's `ink_mask_url` / `line_mask_url` are the
base URLs). Tiling keeps full-book strips (hundreds of thousands of pixels
wide) inside browser image/canvas limits and lets the editor load only the
tiles around the playhead. Bundle schema 62 also stores each highlight's
exact ink pixels as a `bbox` plus base64 bitset `mask` instead of a raw
`pixels` coordinate list, and simplifies `scroll_knots` to a 0.25 px error
bound, cutting a full-book bundle from ~52 MB to a few MB of JSON. The
preview-version revision includes the bundle format version, so a
`BUNDLE_VERSION` bump still reads as stale to an already-open tab and
triggers a rebuild instead of leaving it on the old bundle.

Before a bundle is built (in preview and in render/export jobs), the
alignment must pass the note-level reliability guard in
`scoreline_alignment::AlignmentQuality`: overall confidence, median per-note
confidence, the share of distinct printed onsets landing within 60 ms of a
detected recording attack, and the share of notes whose pitch class is among
the recording's three strongest chroma bins at their aligned time. A wrong
piece that does not match anywhere fails with a 500 whose error names the
metrics (e.g. `could not reliably align the score to the recording
(confidence 0.53, median note confidence 0.30, …) — …`).

When the whole-score alignment fails but the recording performs a contiguous
excerpt of the score (an ad clip, a demo of the last page, etc.), or when a
globally passing whole-score alignment still leaves the opening measure
unsupported (a false start followed by a pause and a resume partway through
the score), `find_score_excerpt` nominates the matching score span over the
same coarse chroma/attack costs and the slice is aligned on its own; the
search may recover a missed opening onset inside the same measure, padded
boundary notes are trimmed by note-level evidence, and the usual reliability
guard must still pass. The opening-fallback path only adopts the excerpt when
it improves the combined reliability score over the whole-score alignment.
System-start header cuts use the vector glyph table to land in the white gap
after the clefs/key/time — before any first-note accidental or lyric text —
and a courtesy meter at the end of the previous system suppresses the repeated
meter at the next system's start. Passing excerpt previews carry notes/highlights/masks only for
that excerpt, a strip cropped to the excerpt's measures (restoring the
original printed clef/key/time header in front of an excerpt that opens away
from the score's first measure), a `score_time_offset`
in the timeline, and `excerpt: { score_start, score_end, notes }` in the
bundle (schema version 42+; current bundle version 62). A recording that
matches neither the whole score nor any excerpt is rejected exactly as
before; passing full bundles keep their old shape with `excerpt` absent.

Build ownership is also coordinated across API replicas through the
`preview_leases` table: a build inserts a lease for its cache key (owner =
`<pid>-<uuid>`, 45 s TTL, refreshed every 10 s while running). A second
API process seeing that lease answers `202 building` and polls the shared
`progress.json` instead of starting duplicate OMR/DTW work. If the API
crashes mid-build, the lease expires within 45 s and the next poll claims
it and restarts the build. A finished/failed build releases its lease (and
writes `error.json` on failure); expired rows are swept by housekeeping.

### GoHighLevel export delivery

Full exports can optionally be delivered to the tenant's GoHighLevel
workspace after the MP4 finishes encoding (quick drafts are never
delivered):

1. **Media Library** — `POST {GHL_API_BASE}/medias/upload-file` streams the
   rendered MP4 as multipart form data (`file`, `name`; `Version: v3`,
   `medias.write`). GHL caps video uploads at 500 MB. The returned
   `{ fileId, url }` is stored on the render (`ghl_media_*`).
2. **Scheduled Social Planner post** — when `ghl.social_post` is present
   (which automatically includes the Media Library upload), the worker
   calls `POST {GHL_API_BASE}/social-media-posting/{locationId}/posts` with
   `status: "scheduled"`, `scheduleDate`, the selected `accountIds`, the
   caption (`summary`) and `media: [{ url, type: "video/mp4" }]`
   (`socialplanner/post.write`). GHL requires a schedule time at least one
   minute ahead; if the original time passes while rendering, the worker
   records a clear failure and the Renders panel offers a retry that asks
   for a new time.
3. **Social account picker** — `GET /api/ghl/social-accounts` refreshes the
   tenant token when needed, lists `GET /social-media-posting/{locationId}/accounts`
   (`socialplanner/account.readonly`) and returns reconnect guidance when
   the stored token lacks the scopes.

The worker performs delivery after storing the MP4 and before marking the
render `completed`, so the SSE stream's final status event already carries
the outcome; delivery progress lines (`GhlDelivery`) appear in the live
log. A delivery failure never fails or discards the render: the video stays
completed and `ghl_delivery_status = failed` with per-stage errors is shown
in the Renders dropdown. `POST .../ghl-delivery/retry` re-queues the
delivery task for a completed render (workers claim `ghl_delivery_status =
queued` rows separately, heartbeat them, and requeue interrupted retries
after the lease). An already uploaded Media Library file is reused on retry.
Tenant access tokens are refreshed under a row lock when they are within
two minutes of expiry (or rejected once with a generic 401) and the new
access/refresh tokens and granted scope are saved on `tenants`. Location
tokens refresh with `user_type=Location`; if that refresh fails, the
stored Company refresh token is refreshed and a new Location token is
minted via `/oauth/location-token` (this also upgrades legacy tenants
that still have a Company token stored).

The marketplace app must have `medias.readonly`, `medias.write`,
`socialplanner/account.readonly` and `socialplanner/post.write` enabled on
its live version. Normal sign-in requests `GHL_SCOPE` (the default includes
those scopes). Tokens issued before those scopes were added do not gain them
automatically: users reconnect GoHighLevel once from the Export panel's
**Reconnect GoHighLevel** button (or the Media Library picker's reconnect
prompt), which calls `GET /api/auth/login?scope=export` so the authorize
request adds any missing scopes even if an older deployment's `GHL_SCOPE`
is still narrow. The API logs a startup warning when `GHL_SCOPE` omits any
of them.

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

**Notifications:** triggers on `renders` (`INSERT`/status/progress changes)
and `render_events` call `pg_notify('scoreline_renders', <render id>)`. The
API keeps one reconnecting `PgListener` connection and fans IDs out over a
broadcast channel; each SSE watcher waits for its render ID and then queries
events/status, with a 5 s fallback poll for missed notifications. Progress
and terminal events arrive immediately instead of on a 750 ms poll loop.

**Per-tenant limits:** creating a render takes a per-tenant row lock and
rejects with `429` when the tenant already has
`SCORELINE_MAX_ACTIVE_RENDERS_PER_TENANT` non-terminal renders; active
upload sessions are limited the same way (`SCORELINE_MAX_ACTIVE_UPLOADS`).
Project, upload-session, render and feedback creation also pass through an
in-process per-tenant sliding-window limiter
(`SCORELINE_MUTATION_RATE_PER_MINUTE`, `429` with a retry hint). With a
single API process this is the whole deployment; if you run several API
replicas, move the limiter to a shared store or enforce it at the edge.

**Video encoding:** `SCORELINE_VIDEO_ENCODER=auto` (default) tries FFmpeg's
`h264_nvenc` (GPU NVENC) for each encoder instance and silently falls back
to libx264 if NVENC cannot be opened (no GPU/driver, or all NVENC sessions
busy); `libx264` forces software, `h264_nvenc` requires the GPU encoder.
Presets and CRF map to NVENC's `p1`–`p7` and VBR/CQ settings. With
`SCORELINE_WORKER_CONCURRENCY > 1`, `SCORELINE_ENCODE_THREADS` (default
`cores / concurrency`, clamped 2–8) caps libx264 threads per job so
concurrent encodes do not oversubscribe the CPU. NVENC encodes are fed a
one-tick-per-frame time base (the reciprocal of the output frame rate)
rather than the software path's 1/1000 s base: FFmpeg's NVENC wrapper
computes its B-frame DTS delay in time-base ticks, so a millisecond base
made reordered packets fail the MP4 muxer with `pts < dts` (`Invalid
argument`). NVENC works in WSL when
`/usr/lib/wsl/lib/libnvidia-encode.so.1` is present; the falling-notes wgpu
renderer still falls back to lavapipe because WSL has no NVIDIA Vulkan ICD.

### Housekeeping, retention and supervision

The API runs a housekeeping pass at startup and hourly:

- deletes chunked-upload sessions older than `SCORELINE_UPLOAD_RETENTION_HOURS`
  and orphaned `tmp/uploads/*.upload` files not referenced by a live session;
- removes crashed-render staging files under `tmp/` and stale
  `scoreline-omr-*` scratch directories in the system temp dir older than
  the retention window;
- removes preview `error.json` markers older than one hour and stale
  `progress.json` files, dropping empty preview directories;
- deletes preview cache directories untouched for
  `SCORELINE_PREVIEW_RETENTION_DAYS` (when non-zero);
- deletes outputs whose completed render is older than
  `SCORELINE_OUTPUT_RETENTION_DAYS` (when non-zero), clearing `result_key`
  on the render row; both retention knobs default to `0` (keep forever);
- deletes expired `preview_leases` rows older than a day.

`deploy/systemd/` contains user-level units for `scoreline-api`,
`scoreline-worker`, `scoreline-tunnel` and `scoreline-feedback-agent`
(working directory `~/scoreline`, environment from `~/scoreline/.env`, plus
the OMR/pdfium paths the binaries need, and `Restart=always` with no
start-rate limit). See `deploy/README.md` for the reference host and path
assumptions before installing. Install them with:

```console
$ bash deploy/install-systemd.sh
$ systemctl --user status scoreline-api scoreline-worker scoreline-tunnel
$ journalctl --user -u scoreline-api -u scoreline-worker -u scoreline-tunnel -f
```

The units need `systemd=true` in `/etc/wsl.conf` (already configured) and
user lingering (`loginctl enable-linger $USER`, which the script tries to
enable) so they start at boot without an interactive login. The Postgres
container uses `--restart unless-stopped`; if Postgres is not ready yet when
the units start, both services keep retrying (`RestartSec=3`). Stop any
manually started `api`/`worker`/`cloudflared` processes before enabling the
units the first time, or port 8080/tunnel will conflict. The older helper
scripts under `/tmp` are superseded by `systemctl --user restart ...`.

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
api (axum) ──┬── Postgres: tenants · users · projects · assets · renders ·
             │            render_events · uploads · preview_leases
             ├── SSE: replays render_events for one render, woken by
             │        PgListener on pg_notify('scoreline_renders', …)
             └── housekeeping: hourly cleanup of stale uploads/temp/previews
worker ──────┴── claims renders (FOR UPDATE SKIP LOCKED), runs
                 scoreline-export::run_job, persists Progress events
shared volume ─ assets/ (uploads) · outputs/ · tmp/uploads (chunk sessions) ·
                previews/ (bundles + masks) · cache/omr (warm OMR cache)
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