// The web API client, replacing the Tauri bridge (`export.ts` used
// `invoke`/`listen`). Types mirror the backend's serde shapes
// (crates/service + scoreline-export) — keep them in sync.

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/** One render's typed phase event, exactly as scoreline-export emits it. */
export type ProgressBody =
  | string
  | {
      Transcribed?: { notes: number; score_seconds: number };
      Extracted?: { sample_rate: number; seconds: number; frames: number; hop_ms: number };
      Aligned?: { confidence: number };
      ComposeStarted?: { sheet: boolean };
      Composed?: { frames: number; seconds: number; size: [number, number] };
      GhlDelivery?: { stage: string; error?: string };
      [key: string]: unknown;
    };

export interface Project {
  id: string;
  tenant_id: string;
  name: string;
  created_at: string;
}

export interface Asset {
  id: string;
  tenant_id: string;
  project_id: string;
  kind: "score" | "recording" | "background";
  storage_key: string;
  original_name: string;
  size_bytes: number;
  created_at: string;
}

export type RenderStatus =
  | "queued"
  | "running"
  | "cancelling"
  | "completed"
  | "failed"
  | "cancelled";

export type GhlDeliveryStatus =
  | "none"
  | "pending"
  | "queued"
  | "uploading"
  | "scheduling"
  | "completed"
  | "failed";

export type GhlMediaStatus = "none" | "pending" | "uploading" | "uploaded" | "failed";

export type GhlSocialStatus = "none" | "pending" | "scheduling" | "scheduled" | "failed";

export interface Render {
  id: string;
  tenant_id: string;
  project_id: string;
  score_asset_id: string;
  recording_asset_id: string;
  style: string;
  theme_json: string | null;
  band_json: string | null;
  start_sec: number | null;
  end_sec: number | null;
  opacity: number | null;
  output_width: number | null;
  output_height: number | null;
  crop_json: string | null;
  crop_keyframes_json: string | null;
  background_asset_id: string | null;
  falling_style: string;
  timeout_sec: number | null;
  timeout_text: string | null;
  timeout_text_scale: number;
  timeout_text_style: string;
  timeout_text_color: string;
  timeout_text_x: number;
  timeout_text_y: number;
  preview: boolean;
  ghl_upload_media: boolean;
  ghl_social_account_ids_json: string | null;
  ghl_social_caption: string | null;
  ghl_social_schedule_at: string | null;
  ghl_social_post_type: string;
  ghl_user_id: string | null;
  ghl_delivery_status: GhlDeliveryStatus;
  ghl_delivery_error: string | null;
  ghl_media_status: GhlMediaStatus;
  ghl_media_file_id: string | null;
  ghl_media_url: string | null;
  ghl_media_error: string | null;
  ghl_social_status: GhlSocialStatus;
  ghl_social_post_id: string | null;
  ghl_social_error: string | null;
  ghl_delivery_updated_at: string | null;
  status: RenderStatus;
  progress_json: string | null;
  error: string | null;
  result_key: string | null;
  created_at: string;
  updated_at: string;
}

export interface CropKeyframe {
  /** Recording source time in seconds (not clip-relative). */
  time: number;
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface RenderInput {
  score_asset_id: string;
  recording_asset_id: string;
  style?: "sheet" | "falling";
  falling_style?: "classic" | "neon" | "minimal" | "rousseau";
  theme?: unknown;
  start_sec?: number;
  end_sec?: number;
  band?: { x: number; y: number; width: number; height: number };
  opacity?: number;
  /** Delivery frame dimensions in pixels; both go together. */
  output_width?: number;
  output_height?: number;
  /** Normalized crop rectangle of the source video (0..1). Used as the
   * static frame, or the fallback when `crop_keyframes` is empty. */
  crop?: { x: number; y: number; width: number; height: number };
  /** Moving crop-frame keyframes, sorted by ascending recording time.
   * Non-empty keyframes take precedence over `crop`. */
  crop_keyframes?: CropKeyframe[];
  /** Optional background asset replacing the recording's video picture. */
  background_asset_id?: string;
  /** Optional GoHighLevel delivery: upload to the GHL Media Library
   * and/or schedule a GHL Social Planner post. Full exports only. */
  ghl?: GhlDeliveryInput;
  /** Seconds from the start of the rendered video after which the
   * visualization fades out and `timeout_text` appears. Omit to disable. */
  timeout_sec?: number;
  /** Custom promo text shown after the timeout (newlines separate paragraphs). */
  timeout_text?: string;
  /** Size multiplier for the promo text (0.25–4.0, default 1.0). */
  timeout_text_scale?: number;
  /** Promo text style: bold (default), regular, italic, or bold-italic. */
  timeout_text_style?: "bold" | "regular" | "italic" | "bold-italic";
  /** Promo text color as `#RRGGBB` (default `#FFFFFF`). */
  timeout_text_color?: string;
  /** Normalized horizontal centre of the promo card (`0..1`, default 0.5). */
  timeout_text_x?: number;
  /** Normalized vertical centre of the promo card (`0..1`, default 0.5). */
  timeout_text_y?: number;
  /** Quick low-res draft for look-checking; the server defaults a
   * windowless preview to the first 15 s. */
  preview?: boolean;
  /** Explicit override: export with a best-effort alignment even when
   * the note-level reliability guard fails. */
  allow_unreliable_alignment?: boolean;
}

export interface GhlSocialPostInput {
  account_ids: string[];
  caption: string;
  /** RFC 3339 timestamp at least 1 minute in the future. */
  schedule_at: string;
  post_type: "post" | "reel";
}

export interface GhlDeliveryInput {
  upload_media: boolean;
  social_post?: GhlSocialPostInput;
}

export interface GhlSocialAccount {
  id: string;
  name: string;
  platform: string;
  kind: string;
  is_expired: boolean;
}

export interface GhlAccountsResponse {
  connected: boolean;
  login_available: boolean;
  accounts: GhlSocialAccount[];
  error: string | null;
  reconnect_required: boolean;
}

export interface GhlMediaFile {
  id: string;
  name: string;
  url: string;
  size_bytes: number | null;
  content_type: string | null;
  updated_at: string | null;
}

export interface GhlMediaResponse {
  connected: boolean;
  login_available: boolean;
  files: GhlMediaFile[];
  error: string | null;
  reconnect_required: boolean;
}

export function listGhlMedia(query = "", limit = 50): Promise<GhlMediaResponse> {
  const params = new URLSearchParams({ limit: String(limit) });
  if (query.trim()) params.set("query", query.trim());
  return request<GhlMediaResponse>(`/api/ghl/media?${params.toString()}`);
}

export function importGhlMedia(
  projectId: string,
  kind: "score" | "recording" | "background",
  file: Pick<GhlMediaFile, "name" | "url">,
): Promise<Asset> {
  return request<Asset>(`/api/projects/${projectId}/ghl-media/import`, {
    method: "POST",
    headers: JSON_HEADERS,
    body: JSON.stringify({ kind, name: file.name, url: file.url }),
  });
}

// ---------------------------------------------------------------------------
// Feedback (mirrors crates/feedback)
// ---------------------------------------------------------------------------

export type FeedbackKind = "issue" | "feature";
export type FeedbackStatus = "open" | "reviewed" | "planned" | "declined" | "fixed" | "failed";

export interface FeedbackFileInfo {
  name: string;
  path?: string;
  size_bytes?: number;
}

export interface FeedbackActiveNote {
  pitch: number;
  pitch_name: string;
  audio_start: number;
  audio_end: number;
  score_start: number;
  score_end: number;
  confidence: number;
  velocity: number;
  track: number;
  measure_index?: number;
}

export interface FeedbackPlayback {
  time: number;
  duration?: number;
  score_time?: number;
  measure_index?: number;
  measure_label?: string;
  paper_x?: number;
  playhead_fraction?: number;
  paused: boolean;
  active_notes?: FeedbackActiveNote[];
  controls?: Record<string, unknown>;
}

export interface FeedbackScreenshot {
  mime: string;
  width: number;
  height: number;
  data_base64: string;
}

/** One complete report, exactly as the desktop preview writes it. */
export interface FeedbackReport {
  schema: number;
  id: string;
  kind: FeedbackKind;
  created_at: string;
  title: string;
  description: string;
  contact?: string;
  app: {
    name: string;
    version: string;
    surface: string;
    os: string;
    arch: string;
    build?: string;
  };
  source: {
    project_id?: string;
    project_name?: string;
    render_id?: string;
    score?: FeedbackFileInfo;
    recording?: FeedbackFileInfo;
    render?: unknown;
  };
  playback?: FeedbackPlayback;
  diagnostics?: Record<string, unknown>;
  screenshot?: FeedbackScreenshot;
}

export interface FeedbackRow {
  id: string;
  tenant_id: string;
  user_id: string | null;
  project_id: string | null;
  render_id: string | null;
  kind: FeedbackKind;
  title: string;
  description: string;
  status: FeedbackStatus;
  report_key: string;
  markdown_key: string;
  screenshot_key: string | null;
  created_at: string;
}

export interface Me {
  auth: "ghl" | "dev";
  user: { id: string; name: string; email: string | null };
  tenant: { id: string; name: string };
}

/** One `progress` SSE message: `{"id":N,"payload":<ProgressBody>}`. */
export interface SseProgressMessage {
  id: number;
  payload: string | Record<string, unknown>;
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const res = await fetch(path, init);
  if (!res.ok) {
    let message = `HTTP ${res.status}`;
    try {
      const body = await res.json();
      if (typeof body?.error === "string") message = body.error;
    } catch {
      /* non-JSON error body */
    }
    throw new Error(message);
  }
  return (await res.json()) as T;
}

const JSON_HEADERS = { "Content-Type": "application/json" };

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

/** Current session, or null when logged out / the API is unreachable. */
export async function me(): Promise<Me | null> {
  try {
    return await request<Me>("/api/auth/me");
  } catch {
    return null;
  }
}

/** Public auth posture reported by `/health`: which login buttons work. */
export interface AuthConfig {
  dev: boolean;
  ghl: boolean;
}

/** `/health` response: auth posture plus the served web build's
 * fingerprint, used to prompt open tabs to refresh after a deploy. */
export interface HealthStatus extends AuthConfig {
  webVersion: string | null;
}

/** Reads the server's auth posture and web build version. Defaults to
 * GHL only if the health check is transiently unreachable, so the dev
 * login never flashes on a public origin; `webVersion` stays null on
 * failure so a missed poll is never mistaken for a new deploy. */
export async function fetchHealth(): Promise<HealthStatus> {
  try {
    const body = await request<{
      auth?: Partial<AuthConfig>;
      web?: { version?: string | null };
    }>("/health", { cache: "no-store" });
    return {
      dev: body.auth?.dev === true,
      ghl: body.auth?.ghl === true,
      webVersion: typeof body.web?.version === "string" ? body.web.version : null,
    };
  } catch {
    return { dev: false, ghl: true, webVersion: null };
  }
}

/** The GHL Marketplace authorize URL to navigate the browser to.
 * The default is the account-user flow (works for location/team-member
 * logins). `mode: "agency"` selects GHL's agency reconnect/workspace
 * chooser. `mode: "export"` additionally requests the Media Library +
 * Social Planner scopes (used by the Export panel's reconnect button). */
export async function ghlLoginUrl(mode?: "export" | "agency"): Promise<string> {
  const params = new URLSearchParams();
  if (mode === "export") params.set("scope", "export");
  if (mode === "agency") params.set("flow", "agency");
  const query = params.size > 0 ? `?${params.toString()}` : "";
  const body = await request<{ url: string }>(`/api/auth/login${query}`);
  return body.url;
}

/** Non-GHL dev login (needs SCORELINE_AUTH_DEV=true and a loopback host). */
export async function devLogin(): Promise<void> {
  await request("/api/auth/dev", { method: "POST" });
}

/** One GoHighLevel sub-account offered while a pending sign-in has
 * access to more than one installed workspace. */
export interface GhlWorkspace {
  id: string;
  name: string;
}

/** Lists the installed workspaces for the browser's pending sign-in. */
export async function pendingWorkspaces(): Promise<GhlWorkspace[]> {
  const body = await request<{ workspaces: GhlWorkspace[] }>("/api/auth/workspace");
  return body.workspaces;
}

/** Completes the pending sign-in under the chosen GoHighLevel workspace. */
export async function chooseWorkspace(locationId: string): Promise<Me> {
  return await request<Me>("/api/auth/workspace", {
    method: "POST",
    headers: JSON_HEADERS,
    body: JSON.stringify({ location_id: locationId }),
  });
}

export async function logout(): Promise<void> {
  await request("/api/auth/logout", { method: "POST" });
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

export function listProjects(): Promise<Project[]> {
  return request<Project[]>("/api/projects");
}

export function createProject(name: string): Promise<Project> {
  return request<Project>("/api/projects", {
    method: "POST",
    headers: JSON_HEADERS,
    body: JSON.stringify({ name }),
  });
}

/** Deletes a project with its assets, renders, uploads and previews. */
export async function deleteProject(projectId: string): Promise<void> {
  const res = await fetch(`/api/projects/${encodeURIComponent(projectId)}`, {
    method: "DELETE",
  });
  if (!res.ok) {
    let message = `HTTP ${res.status}`;
    try {
      const body = await res.json();
      if (typeof body?.error === "string") message = body.error;
    } catch {
      /* non-JSON error body */
    }
    throw new Error(message);
  }
}

// ---------------------------------------------------------------------------
// Assets
// ---------------------------------------------------------------------------

export function listAssets(projectId: string): Promise<Asset[]> {
  return request<Asset[]>(`/api/projects/${projectId}/assets`);
}

interface UploadSession {
  id: string;
  file_name: string;
  kind: string;
  size_bytes: number;
  uploaded: number;
  chunk_size: number;
  completed: boolean;
  asset_id: string | null;
}

export type UploadProgress = (uploaded: number, total: number) => void;

const FALLBACK_CHUNK_BYTES = 4 * 1024 * 1024;

async function errorFromResponse(res: Response): Promise<Error & { status?: number }> {
  let message = `HTTP ${res.status}`;
  try {
    const body = await res.json();
    if (typeof body?.error === "string") message = body.error;
  } catch {
    /* non-JSON error body */
  }
  return Object.assign(new Error(message), { status: res.status });
}

/** Resumable chunked upload. Each PUT is ~4 MiB so it stays far below
 * Cloudflare's 100 MB request-body cap (and its proxy timeout) even for
 * 180 MB recordings; a failed chunk reconciles with the server's byte
 * count and continues from there instead of restarting the whole file. */
export async function uploadAsset(
  projectId: string,
  file: File,
  kind: "score" | "recording" | "background",
  onProgress?: UploadProgress,
): Promise<Asset> {
  const session = await request<UploadSession>(`/api/projects/${projectId}/uploads`, {
    method: "POST",
    headers: JSON_HEADERS,
    body: JSON.stringify({ file_name: file.name, kind, size: file.size }),
  });
  const chunkSize = session.chunk_size > 0 ? session.chunk_size : FALLBACK_CHUNK_BYTES;
  let offset = session.uploaded;
  onProgress?.(offset, file.size);
  let failures = 0;
  while (offset < file.size) {
    const end = Math.min(offset + chunkSize, file.size);
    try {
      const res = await fetch(
        `/api/projects/${projectId}/uploads/${encodeURIComponent(session.id)}/chunk?offset=${offset}`,
        { method: "PUT", body: file.slice(offset, end) },
      );
      if (!res.ok) throw await errorFromResponse(res);
      const body = (await res.json()) as UploadSession;
      if (body.uploaded <= offset) throw new Error("upload made no progress");
      offset = body.uploaded;
      failures = 0;
      onProgress?.(offset, file.size);
    } catch (error) {
      failures += 1;
      if (failures > 5) {
        // Abandon this session; a later attempt starts cleanly.
        try {
          await fetch(`/api/projects/${projectId}/uploads/${encodeURIComponent(session.id)}`, {
            method: "DELETE",
          });
        } catch {
          /* best-effort cleanup; housekeeping removes abandoned sessions */
        }
        throw error;
      }
      await new Promise((resolve) => setTimeout(resolve, Math.min(1000 * failures, 4000)));
      // Reconcile: the failed PUT may have landed before the response was
      // lost, or the offset may have been resynced by the server.
      try {
        const status = await request<UploadSession>(
          `/api/projects/${projectId}/uploads/${encodeURIComponent(session.id)}`,
        );
        if (status.uploaded >= offset) {
          offset = status.uploaded;
          onProgress?.(offset, file.size);
        }
      } catch {
        /* transient status failure: retry the chunk from the same offset */
      }
    }
  }
  let lastError: unknown;
  for (let attempt = 0; attempt < 4; attempt++) {
    try {
      return await request<Asset>(
        `/api/projects/${projectId}/uploads/${encodeURIComponent(session.id)}/complete`,
        { method: "POST" },
      );
    } catch (error) {
      lastError = error;
      await new Promise((resolve) => setTimeout(resolve, 1000 * (attempt + 1)));
    }
  }
  throw lastError;
}

export function assetFileUrl(assetId: string, download = false): string {
  return `/api/assets/${assetId}/file${download ? "?download=1" : ""}`;
}

// ---------------------------------------------------------------------------
// Live preview bundles
// ---------------------------------------------------------------------------

export interface PreviewNote {
  pitch: number;
  audio_start: number;
  audio_end: number;
  score_start: number;
  score_end: number;
  track: number;
}

export interface PreviewHighlight {
  audio_start: number;
  audio_end: number;
  /** Notehead centre on the strip, strip pixels. */
  x: number;
  y: number;
  half_w: number;
  half_h: number;
  track: number;
  /** Bounding box `[min_x, min_y, width, height]` of the exact ink pixels
   * (schema 62+). */
  bbox?: [number, number, number, number];
  /** Base64 row-major LSB-first bitset of the exact ink pixels inside
   * `bbox` (schema 62+). */
  mask?: string;
  /** Legacy exact ink pixel list (schema <= 61). New bundles omit it. */
  pixels?: [number, number][];
}

export interface SheetPreview {
  strip_width: number;
  strip_height: number;
  /** Width in strip pixels of each mask tile (`tile=<n>` query). */
  mask_tile_width: number;
  ink_mask_url: string;
  line_mask_url: string;
  scroll_knots: [number, number][];
  highlights: PreviewHighlight[];
  playhead_fraction: number;
  default_band: [number, number, number, number];
}

/** Where the recording's performance sits on the printed score when it
 * covers only a contiguous excerpt; notes/strip cover just that excerpt. */
export interface PreviewExcerpt {
  score_start: number;
  score_end: number;
  notes: number;
}

export interface PreviewBundle {
  version: number;
  audio_duration: number;
  sample_rate: number;
  confidence: number;
  /** First instant that belongs to the recorded performance (after any
   * spoken introduction). The editor hides the visualization until here
   * and starts the teaser countdown here. */
  music_start: number;
  /** Last instant of the performance before a detected non-music outro
   * (`audio_duration` when there is none). */
  music_end: number;
  notes: PreviewNote[];
  sheet: SheetPreview;
  excerpt?: PreviewExcerpt | null;
}

/** Live progress of a preview-bundle build. */
export interface PreviewProgress {
  stage: "transcribing" | "aligning";
  /** 1-based page OMR is working on. */
  page: number;
  pages: number;
  /** Seconds of OMR work completed so far. */
  omr_seconds: number;
  /** Rough seconds remaining, or null before the first page's OMR
   * finishes (no per-page average to extrapolate from yet). */
  eta_seconds: number | null;
}

/** Result of starting or polling a preview bundle: either the ready
 * bundle (cached or freshly built) or a "building" snapshot with the
 * latest server-side progress (null before the first page reports). */
export type PreviewBundleStatus =
  | { state: "ready"; bundle: PreviewBundle }
  | { state: "building"; progress: PreviewProgress | null };

// Cloudflare/proxy gateway errors mean the request never reached the API
// (or the tunnel dropped mid-response); retrying those is safe. An API
// 500 is a real build/validation failure and is surfaced immediately.
const TRANSIENT_PREVIEW_HTTP = new Set([502, 503, 504, 520, 521, 522, 523, 524, 525, 530]);

function previewHttpError(status: number, message: string): Error {
  const error = new Error(message) as Error & { transient?: boolean };
  error.transient = TRANSIENT_PREVIEW_HTTP.has(status);
  return error;
}

/** True for network drops, tunnel blips and truncated proxy responses —
 *  errors the editor may retry automatically instead of dead-ending on
 *  "Failed to fetch". */
export function isTransientPreviewError(error: unknown): boolean {
  if (!(error instanceof Error)) return false;
  if ((error as Error & { transient?: boolean }).transient) return true;
  return error instanceof TypeError && /fetch|network|load failed|connection/i.test(error.message);
}

async function readPreviewBundleResponse(res: Response): Promise<PreviewBundleStatus> {
  if (res.status === 202) {
    const body = (await res.json().catch(() => ({}))) as {
      progress?: PreviewProgress | null;
    };
    return { state: "building", progress: body.progress ?? null };
  }
  if (!res.ok) {
    let message = `HTTP ${res.status}`;
    try {
      const body = await res.json();
      if (typeof body?.error === "string") message = body.error;
    } catch {
      /* non-JSON error body */
    }
    throw previewHttpError(res.status, message);
  }
  try {
    return { state: "ready", bundle: (await res.json()) as PreviewBundle };
  } catch (error) {
    // A tunnel drop mid-body can leave res.json() with a generic
    // SyntaxError/TypeError rather than a failed fetch; both are worth
    // another attempt.
    if (error instanceof SyntaxError) {
      const interrupted = new Error(
        `Preview download was interrupted (${error.message})`,
      ) as Error & { transient?: boolean };
      interrupted.transient = true;
      throw interrupted;
    }
    throw error;
  }
}

/** Starts a preview-bundle build or joins the one already running.
 * Cold builds take minutes (OMR), so they run in the background: this
 * resolves to "building" immediately (or "ready" on a cache hit); poll
 * `pollPreviewBundle` until it resolves to "ready" or throws. */
export async function startPreviewBundle(
  projectId: string,
  scoreAssetId: string,
  recordingAssetId: string,
  force = false,
): Promise<PreviewBundleStatus> {
  const res = await fetch(`/api/projects/${projectId}/preview-bundle`, {
    method: "POST",
    headers: JSON_HEADERS,
    body: JSON.stringify({
      score_asset_id: scoreAssetId,
      recording_asset_id: recordingAssetId,
      ...(force ? { force: true } : {}),
    }),
  });
  return readPreviewBundleResponse(res);
}

/** Polls a preview-bundle build: 202 carries progress, 200 returns the
 * ready bundle, and a failed build throws with the server's message. */
export async function pollPreviewBundle(
  projectId: string,
  scoreAssetId: string,
  recordingAssetId: string,
  force = false,
): Promise<PreviewBundleStatus> {
  const query = `score_asset_id=${encodeURIComponent(scoreAssetId)}&recording_asset_id=${encodeURIComponent(recordingAssetId)}${force ? "&force=true" : ""}`;
  const res = await fetch(`/api/projects/${projectId}/preview-bundle?${query}`, {
    cache: "no-store",
  });
  return readPreviewBundleResponse(res);
}

/** The loaded bundle's build identity (the server's `bundle.json`
 * mtime). A long-lived tab must notice when a rebuild replaced the
 * bundle out from under it — stale ink and stale highlights are how a
 * rebuild reaches everything except the user's open page. */
export async function previewVersion(
  projectId: string,
  scoreAssetId: string,
  recordingAssetId: string,
  force = false,
): Promise<string | null> {
  const query = `score_asset_id=${encodeURIComponent(scoreAssetId)}&recording_asset_id=${encodeURIComponent(recordingAssetId)}${force ? "&force=true" : ""}`;
  try {
    const body = await request<{ revision: string }>(
      `/api/projects/${projectId}/preview-version?${query}`,
    );
    return body.revision || null;
  } catch {
    return null;
  }
}

// ---------------------------------------------------------------------------
// Renders
// ---------------------------------------------------------------------------

export function createRender(projectId: string, input: RenderInput): Promise<Render> {
  return request<Render>(`/api/projects/${projectId}/renders`, {
    method: "POST",
    headers: JSON_HEADERS,
    body: JSON.stringify(input),
  });
}

export function listRenders(projectId: string): Promise<Render[]> {
  return request<Render[]>(`/api/projects/${projectId}/renders`);
}

export function getRender(projectId: string, renderId: string): Promise<Render> {
  return request<Render>(`/api/projects/${projectId}/renders/${renderId}`);
}

export function cancelRender(projectId: string, renderId: string): Promise<Render> {
  return request<Render>(`/api/projects/${projectId}/renders/${renderId}/cancel`, {
    method: "POST",
  });
}

export function outputUrl(projectId: string, renderId: string, download = false): string {
  return `/api/projects/${projectId}/renders/${renderId}/output${download ? "?download=1" : ""}`;
}

/** Lists the tenant's connected GHL Social Planner accounts and whether
 * the GHL export delivery is usable. Connection problems come back in
 * the response body (never as a rejected request). */
export function getGhlSocialAccounts(): Promise<GhlAccountsResponse> {
  return request<GhlAccountsResponse>("/api/ghl/social-accounts");
}

/** Re-queues GoHighLevel delivery for a completed export. A failed social
 * post can be rescheduled with a replacement `schedule_at`; an already
 * uploaded Media Library video is reused. */
export function retryGhlDelivery(
  projectId: string,
  renderId: string,
  input: { schedule_at?: string } = {},
): Promise<Render> {
  return request<Render>(
    `/api/projects/${projectId}/renders/${renderId}/ghl-delivery/retry`,
    {
      method: "POST",
      headers: JSON_HEADERS,
      body: JSON.stringify(input),
    },
  );
}

/** True while a retried GoHighLevel delivery is waiting/running. */
export function isGhlDeliveryActive(status: GhlDeliveryStatus): boolean {
  return (
    status === "queued" ||
    status === "pending" ||
    status === "uploading" ||
    status === "scheduling"
  );
}

// ---------------------------------------------------------------------------
// Feedback
// ---------------------------------------------------------------------------

export function createFeedback(report: FeedbackReport): Promise<FeedbackRow> {
  return request<FeedbackRow>("/api/feedback", {
    method: "POST",
    headers: JSON_HEADERS,
    body: JSON.stringify(report),
  });
}

export function listFeedback(projectId?: string): Promise<FeedbackRow[]> {
  const query = projectId ? `?project_id=${encodeURIComponent(projectId)}` : "";
  return request<FeedbackRow[]>(`/api/feedback${query}`);
}

export function updateFeedbackStatus(
  feedbackId: string,
  status: FeedbackStatus,
): Promise<FeedbackRow> {
  return request<FeedbackRow>(`/api/feedback/${feedbackId}/status`, {
    method: "POST",
    headers: JSON_HEADERS,
    body: JSON.stringify({ status }),
  });
}

export function feedbackMarkdownUrl(feedbackId: string): string {
  return `/api/feedback/${feedbackId}/markdown`;
}

export function feedbackScreenshotUrl(feedbackId: string): string {
  return `/api/feedback/${feedbackId}/screenshot`;
}

// ---------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------

/** Subscribes to a render's typed progress stream; returns the source
 * so callers can close it. Auto-closes when the terminal `status`
 * event arrives. Pass `after` (the highest event id already seen) to
 * resume without replaying earlier progress after a reconnect. */
export function openRenderStream(
  projectId: string,
  renderId: string,
  after: number,
  onProgress: (message: SseProgressMessage) => void,
  onStatus: (render: Render) => void,
): EventSource {
  const query = after > 0 ? `?after=${after}` : "";
  const source = new EventSource(
    `/api/projects/${projectId}/renders/${renderId}/events${query}`,
  );
  source.addEventListener("progress", (event) => {
    try {
      const message = JSON.parse((event as MessageEvent).data) as SseProgressMessage;
      onProgress(message);
    } catch {
      /* malformed frame — skip */
    }
  });
  source.addEventListener("status", (event) => {
    try {
      const render = JSON.parse((event as MessageEvent).data) as Render;
      onStatus(render);
    } finally {
      source.close();
    }
  });
  return source;
}

// ---------------------------------------------------------------------------
// Presentation helpers
// ---------------------------------------------------------------------------

export function isTerminal(status: RenderStatus): boolean {
  return status === "completed" || status === "failed" || status === "cancelled";
}

/** Renders a live or stored progress payload as a short human line. */
export function describeProgress(payload: string | Record<string, unknown>): string {
  if (typeof payload === "string") {
    switch (payload) {
      case "TranscribeStarted":
        return "transcribing sheet music…";
      case "ExtractStarted":
        return "extracting audio features…";
      case "AlignStarted":
        return "aligning score to recording…";
      default:
        return payload;
    }
  }
  if (payload.Transcribed) {
    const t = payload.Transcribed as { notes: number; score_seconds: number };
    return `score: ${t.notes} notes, ${t.score_seconds.toFixed(1)}s`;
  }
  if (payload.Extracted) {
    const e = payload.Extracted as { sample_rate: number; seconds: number; frames: number; hop_ms: number };
    return `audio: ${e.sample_rate} Hz, ${e.seconds.toFixed(1)}s, ${e.frames} frames`;
  }
  if (payload.Aligned) {
    const a = payload.Aligned as { confidence: number };
    return `aligned (confidence ${a.confidence.toFixed(3)})`;
  }
  if (payload.ComposeStarted) {
    return "composing…";
  }
  if (payload.Composed) {
    const c = payload.Composed as { frames: number; seconds: number; size: [number, number] };
    return `composed: ${c.seconds.toFixed(1)}s, ${c.size[0]}×${c.size[1]}`;
  }
  if (payload.GhlDelivery) {
    const g = payload.GhlDelivery as { stage: string; error?: string };
    switch (g.stage) {
      case "uploading_media":
        return "uploading video to GoHighLevel Media Library…";
      case "media_uploaded":
        return "uploaded to GoHighLevel Media Library";
      case "scheduling_post":
        return "scheduling GoHighLevel social post…";
      case "post_scheduled":
        return "GoHighLevel social post scheduled";
      case "completed":
        return "GoHighLevel delivery complete";
      case "failed":
        return `GoHighLevel delivery failed${g.error ? `: ${g.error}` : ""}`;
      default:
        return g.stage.replaceAll("_", " ");
    }
  }
  return JSON.stringify(payload);
}

/** Best single-line summary of a render's current state. */
export function describeRender(render: Render): string {
  if (render.progress_json && render.status !== "queued" && render.status !== "cancelling") {
    try {
      return describeProgress(JSON.parse(render.progress_json));
    } catch {
      /* fall through to status text */
    }
  }
  switch (render.status) {
    case "queued":
      return "queued";
    case "running":
      return "rendering…";
    case "cancelling":
      return "cancelling…";
    case "completed":
      return "completed";
    case "failed":
      return `failed: ${render.error ?? "unknown error"}`;
    case "cancelled":
      return "cancelled";
  }
}

/** Human-readable byte count (e.g. `12.4 MB`). */
export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB"];
  let value = bytes;
  let unit = "B";
  for (const candidate of units) {
    value /= 1024;
    unit = candidate;
    if (value < 1024) break;
  }
  return `${value.toFixed(value < 10 ? 1 : 0)} ${unit}`;
}
// ---------------------------------------------------------------------------
// MCP access (team chat bots)
// ---------------------------------------------------------------------------

export interface McpToken {
  id: string;
  name: string;
  token_prefix: string;
  created_at: string;
  last_used_at: string | null;
  created_by: string | null;
}

export interface McpTokenCreated extends McpToken {
  /** Plaintext token; only returned once at creation time. */
  token: string;
}

export function listMcpTokens(): Promise<McpToken[]> {
  return request<McpToken[]>("/api/mcp/tokens");
}

export function createMcpToken(name: string): Promise<McpTokenCreated> {
  return request<McpTokenCreated>("/api/mcp/tokens", {
    method: "POST",
    headers: JSON_HEADERS,
    body: JSON.stringify({ name }),
  });
}

export async function revokeMcpToken(tokenId: string): Promise<void> {
  const res = await fetch(`/api/mcp/tokens/${encodeURIComponent(tokenId)}`, {
    method: "DELETE",
  });
  if (!res.ok) {
    let message = `HTTP ${res.status}`;
    try {
      const body = await res.json();
      if (typeof body?.error === "string") message = body.error;
    } catch {
      /* non-JSON error body */
    }
    throw new Error(message);
  }
}
