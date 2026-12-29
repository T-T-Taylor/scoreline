<script lang="ts">
  // Scoreline web app — login (GHL OAuth / dev), dashboard, project
  // workspace with uploads, live-preview editor, live progress (SSE), download.
  //
  // Replaces the Tauri GUI's `invoke`/`listen` bridge with the API
  // client in `./lib/api` (fetch + EventSource).

  import { onMount, untrack } from "svelte";
  import {
    assetFileUrl,
    cancelRender,
    chooseWorkspace,
    createFeedback,
    createMcpToken,
    createProject,
    deleteProject,
    describeProgress,
    describeRender,
    devLogin,
    fetchHealth,
    formatBytes,
    getRender,
    ghlLoginUrl,
    importGhlMedia,
    isGhlDeliveryActive,
    listGhlMedia,
    isTerminal,
    listAssets,
    listFeedback,
    listMcpTokens,
    listProjects,
    listRenders,
    logout,
    me,
    openRenderStream,
    outputUrl,
    pendingWorkspaces,
    retryGhlDelivery,
    revokeMcpToken,
    uploadAsset,
    type Asset,
    type FeedbackKind,
    type FeedbackReport,
    type FeedbackRow,
    type FeedbackScreenshot,
    type FeedbackStatus,
    type GhlMediaFile,
    type GhlWorkspace,
    type McpToken,
    type McpTokenCreated,
    type Me,
    type Project,
    type Render,
  } from "./lib/api";
  import Editor from "./lib/Editor.svelte";
  import { clearProjectClipSelections } from "./lib/clipStorage";
  import { clearProjectEditorSettings } from "./lib/editorStorage";
  import { clearProjectPlaybackPositions } from "./lib/playbackStorage";

  type View = "login" | "choose" | "dashboard" | "project";

  let session = $state<Me | null>(null);
  let view = $state<View>("login");
  let booting = $state(true);
  let message = $state("");
  let authConfig = $state({ dev: false, ghl: true });
  let pendingWorkspaceList = $state<GhlWorkspace[]>([]);
  let pendingWorkspaceBusy = $state<string | null>(null);
  let pendingWorkspaceError = $state("");

  // New-version detection: capture the fingerprint of the build this
  // page was loaded with, then poll `/health` (and re-check when the tab
  // regains focus) so a frontend deploy surfaces a refresh prompt
  // instead of silently leaving people on stale code.
  const VERSION_POLL_MS = 30_000;
  let bootWebVersion = $state<string | null>(null);
  let latestWebVersion = $state<string | null>(null);
  let dismissedWebVersion = $state<string | null>(null);
  let versionPollTimer: number | undefined;
  let versionCheckInFlight = false;
  let lastVersionCheckAt = 0;
  const updateReady = $derived(
    bootWebVersion !== null &&
      latestWebVersion !== null &&
      latestWebVersion !== bootWebVersion &&
      latestWebVersion !== dismissedWebVersion,
  );

  // Dashboard
  let projects = $state<Project[]>([]);
  let newProjectName = $state("");
  let deletingProjectId = $state<string | null>(null);

  // Project workspace
  let project = $state<Project | null>(null);
  let assets = $state<Asset[]>([]);
  let renders = $state<Render[]>([]);
  let scoreFile = $state<File | null>(null);
  let recordingFile = $state<File | null>(null);
  let backgroundFile = $state<File | null>(null);
  let scoreAssetId = $state("");
  let recordingAssetId = $state("");
  let busy = $state(false);
  let uploadProgress = $state<{ name: string; percent: number } | null>(null);
  // GoHighLevel Media Library picker (import score / recording / background).
  type GhlMediaKind = "score" | "recording" | "background";
  let ghlMediaOpen = $state(false);
  let ghlMediaKind = $state<GhlMediaKind | null>(null);
  let ghlMediaQuery = $state("");
  let ghlMediaFiles = $state<GhlMediaFile[]>([]);
  let ghlMediaLoading = $state(false);
  let ghlMediaConnected = $state(false);
  let ghlMediaError = $state("");
  let ghlMediaReconnect = $state(false);
  let ghlMediaLoginAvailable = $state(false);
  let ghlMediaBusy = $state<string | null>(null);
  let liveEventsByRender = $state<Record<string, { at: string; text: string }[]>>({});
  let scoreInput = $state<HTMLInputElement | null>(null);
  let recordingInput = $state<HTMLInputElement | null>(null);
  let backgroundInput = $state<HTMLInputElement | null>(null);
  let rendersOpen = $state(false);
  let rendersMenuEl = $state<HTMLDivElement | null>(null);
  let feedbackOpen = $state(false);
  let feedbackMenuEl = $state<HTMLDivElement | null>(null);
  let sentFeedback = $state<FeedbackRow[]>([]);
  let sentFeedbackLoading = $state(false);
  let sentFeedbackError = $state("");
  // Reports that flipped to "fixed" while this tab was open. Polling
  // runs even when the Feedback dropdown is closed so those fixes
  // surface a refresh prompt instead of silently waiting for a reload.
  let fixedFeedbackQueue = $state<{ id: string; title: string }[]>([]);
  let knownFeedbackStatuses: Map<string, FeedbackStatus> | null = null;
  const dismissedFixedFeedbackIds = new Set<string>();
  const fixedFeedbackNotice = $derived(
    fixedFeedbackQueue.length > 0 ? fixedFeedbackQueue[0] : null,
  );
  const showUpdateToast = $derived(updateReady || fixedFeedbackNotice !== null);
  let ghlRetryBusy = $state<string | null>(null);
  interface GhlRetryFormState {
    render: Render;
    scheduleAt: string;
    note: string;
    busy: boolean;
  }
  let ghlRetryForm = $state<GhlRetryFormState | null>(null);
  /** Polling timers for GoHighLevel delivery retries on completed renders
   * (their SSE stream already closed when the video finished). */
  const deliveryPolls = new Map<string, number | null>();

  // MCP access modal: team members mint/revoke bearer tokens for their
  // chat bots; the plaintext token is shown once right after creation.
  let mcpOpen = $state(false);
  let mcpEndpoint = $state("");
  let mcpTokens = $state<McpToken[]>([]);
  let mcpLoading = $state(false);
  let mcpError = $state("");
  let mcpName = $state("");
  let mcpBusy = $state(false);
  let mcpRevoking = $state<string | null>(null);
  let mcpCreated = $state<McpTokenCreated | null>(null);
  let mcpCopyNote = $state("");

  // Feedback: the frozen-frame issue form and the project's filed
  // reports. The shape matches the desktop preview's local bundle, so
  // both surfaces land in the same review queue.
  interface FeedbackFormState {
    kind: FeedbackKind;
    title: string;
    description: string;
    contact: string;
    render: Render | null;
    time: number;
    duration: number | null;
    paused: boolean;
    resumeAfter: boolean;
    screenshot: FeedbackScreenshot | null;
  }
  let feedbackForm = $state<FeedbackFormState | null>(null);
  let feedbackBusy = $state(false);
  let feedbackNote = $state("");

  /** One live SSE watcher per active render, so queuing a second
   * export never cuts off the first one's progress or completion. */
  interface RenderWatch {
    stream: EventSource | null;
    reconnectTimer: number | undefined;
    lastEventId: number;
    stopped: boolean;
    projectId: string;
    renderId: string;
  }
  const renderWatches = new Map<string, RenderWatch>();

  const scores = $derived(assets.filter((a) => a.kind === "score"));
  const recordings = $derived(assets.filter((a) => a.kind === "recording"));
  const backgrounds = $derived(assets.filter((a) => a.kind === "background"));
  const activeRenderCount = $derived(renders.filter((r) => !isTerminal(r.status)).length);

  // Renders dropdown behaves like a menu: clicking elsewhere or pressing
  // Escape closes it.
  $effect(() => {
    if (!rendersOpen) return;
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (rendersMenuEl && target instanceof Node && !rendersMenuEl.contains(target)) {
        rendersOpen = false;
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") rendersOpen = false;
    };
    window.addEventListener("pointerdown", onPointerDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  });

  // Feedback dropdown: same menu behavior. Status polling itself lives
  // in the session effect below so a report moving to Fixed is noticed
  // even while the dropdown is closed.
  $effect(() => {
    if (!feedbackOpen) return;
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (feedbackMenuEl && target instanceof Node && !feedbackMenuEl.contains(target)) {
        feedbackOpen = false;
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") feedbackOpen = false;
    };
    window.addEventListener("pointerdown", onPointerDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  });

  // Poll the signed-in tenant's feedback even when the dropdown is
  // closed. A report transitioning to "fixed" queues a refresh prompt.
  $effect(() => {
    const current = session;
    if (!current) return;
    untrack(() => {
      knownFeedbackStatuses = null;
      fixedFeedbackQueue = [];
      dismissedFixedFeedbackIds.clear();
      void loadSentFeedback();
    });
    const timer = window.setInterval(() => void loadSentFeedback(), 15_000);
    const onVisible = () => {
      if (!document.hidden) void loadSentFeedback();
    };
    document.addEventListener("visibilitychange", onVisible);
    window.addEventListener("focus", onVisible);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisible);
      window.removeEventListener("focus", onVisible);
    };
  });

  $effect(() => {
    if (!mcpOpen) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") closeMcpModal();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  });

  onMount(() => {
    void boot();
    versionPollTimer = window.setInterval(() => void checkForNewVersion(), VERSION_POLL_MS);
    const onFocusOrVisible = () => {
      if (!document.hidden) void checkForNewVersion();
    };
    document.addEventListener("visibilitychange", onFocusOrVisible);
    window.addEventListener("focus", onFocusOrVisible);
    window.addEventListener("popstate", onPopState);
    return () => {
      closeAllStreams();
      if (versionPollTimer !== undefined) clearInterval(versionPollTimer);
      document.removeEventListener("visibilitychange", onFocusOrVisible);
      window.removeEventListener("focus", onFocusOrVisible);
      window.removeEventListener("popstate", onPopState);
    };
  });

  /** Records the server's build version. The first version seen becomes
   * this tab's baseline; later ones are compared against it. */
  function noteWebVersion(version: string | null) {
    if (!version) return;
    if (bootWebVersion === null) bootWebVersion = version;
    latestWebVersion = version;
  }

  async function checkForNewVersion() {
    if (versionCheckInFlight || document.hidden) return;
    const now = Date.now();
    // `focus` and `visibilitychange` usually fire together; collapse them.
    if (now - lastVersionCheckAt < 5_000) return;
    versionCheckInFlight = true;
    lastVersionCheckAt = now;
    try {
      noteWebVersion((await fetchHealth()).webVersion);
    } finally {
      versionCheckInFlight = false;
    }
  }

  function refreshForUpdate() {
    window.location.reload();
  }

  function dismissUpdate() {
    dismissedWebVersion = latestWebVersion;
    const notice = fixedFeedbackNotice;
    if (notice) {
      dismissedFixedFeedbackIds.add(notice.id);
      fixedFeedbackQueue = fixedFeedbackQueue.slice(1);
    }
  }

  // The current project (and the score/recording pair selected inside it)
  // lives in the query string so a page refresh, the deploy update toast,
  // or a shared link reopens the same workspace instead of bouncing back
  // to the projects list. Browser back/forward walks this history too.
  type HistoryMode = "push" | "replace" | "none";
  let navSeq = 0;

  function syncLocationUrl(
    projectId: string | null,
    scoreId: string | null,
    recordingId: string | null,
    mode: "push" | "replace",
  ) {
    const url = new URL(window.location.href);
    const assign = (key: string, value: string | null) => {
      if (value) url.searchParams.set(key, value);
      else url.searchParams.delete(key);
    };
    assign("project", projectId);
    assign("score", projectId ? scoreId : null);
    assign("recording", projectId ? recordingId : null);
    const next = `${url.pathname}${url.search}${url.hash}`;
    const current = `${window.location.pathname}${window.location.search}${window.location.hash}`;
    if (next === current) return;
    if (mode === "push") window.history.pushState(null, "", next);
    else window.history.replaceState(null, "", next);
  }

  async function boot() {
    // The GHL callback lands on `/?signed_in=1` (or `/?login_error=…`);
    // surface failures on the login card and strip the transient params.
    const params = new URLSearchParams(window.location.search);
    const loginError = params.get("login_error");
    if (loginError) message = loginError;
    const choosingWorkspace = params.has("choose_workspace");
    const requestedProjectId = params.get("project");
    const requestedScoreId = params.get("score");
    const requestedRecordingId = params.get("recording");
    if (loginError || params.has("signed_in") || choosingWorkspace) {
      params.delete("login_error");
      params.delete("signed_in");
      params.delete("choose_workspace");
      const query = params.toString();
      window.history.replaceState(
        null,
        "",
        `${window.location.pathname}${query ? `?${query}` : ""}${window.location.hash}`,
      );
    }
    const [sessionResult, health] = await Promise.all([me(), fetchHealth()]);
    authConfig = { dev: health.dev, ghl: health.ghl };
    noteWebVersion(health.webVersion);
    if (choosingWorkspace) {
      try {
        pendingWorkspaceList = await pendingWorkspaces();
        pendingWorkspaceError = "";
        view = "choose";
        booting = false;
        return;
      } catch (error) {
        message = error instanceof Error ? error.message : String(error);
        pendingWorkspaceList = [];
      }
    }
    session = sessionResult;
    if (session) {
      if (requestedProjectId) {
        try {
          projects = await listProjects();
        } catch (error) {
          message = error instanceof Error ? error.message : String(error);
          projects = [];
        }
        const restored = projects.find((p) => p.id === requestedProjectId);
        if (restored) {
          await openProject(restored, {
            history: "replace",
            scoreId: requestedScoreId,
            recordingId: requestedRecordingId,
          });
          booting = false;
          return;
        }
      }
      await openDashboard({ history: "replace" });
    } else {
      // No session (or signed out): drop any saved project target so the
      // login URL stays clean.
      syncLocationUrl(null, null, null, "replace");
    }
    booting = false;
  }

  function onPopState() {
    void restoreFromLocation();
  }

  /** Applies the URL's project/asset selection after browser back/forward. */
  async function restoreFromLocation() {
    if (!session) return;
    const params = new URLSearchParams(window.location.search);
    const projectId = params.get("project");
    if (!projectId) {
      await openDashboard({ history: "none" });
      return;
    }
    let target = projects.find((p) => p.id === projectId) ?? null;
    if (!target) {
      try {
        projects = await listProjects();
      } catch (error) {
        message = error instanceof Error ? error.message : String(error);
        projects = [];
      }
      // Another navigation may have won while the list was loading.
      if (new URLSearchParams(window.location.search).get("project") !== projectId) return;
      target = projects.find((p) => p.id === projectId) ?? null;
    }
    if (!target) {
      await openDashboard({ history: "replace" });
      return;
    }
    await openProject(target, {
      history: "none",
      scoreId: params.get("score"),
      recordingId: params.get("recording"),
    });
  }

  function toggleRendersMenu() {
    rendersOpen = !rendersOpen;
    if (rendersOpen) feedbackOpen = false;
  }

  function toggleFeedbackMenu() {
    feedbackOpen = !feedbackOpen;
    if (feedbackOpen) {
      rendersOpen = false;
      void loadSentFeedback();
    }
  }

  function noteFeedbackStatuses(rows: FeedbackRow[]) {
    const next = new Map<string, FeedbackStatus>();
    for (const item of rows) next.set(item.id, item.status);
    const previous = knownFeedbackStatuses;
    knownFeedbackStatuses = next;
    if (!previous) return;
    for (const item of rows) {
      if (
        item.status === "fixed" &&
        previous.get(item.id) !== "fixed" &&
        !dismissedFixedFeedbackIds.has(item.id) &&
        !fixedFeedbackQueue.some((notice) => notice.id === item.id)
      ) {
        fixedFeedbackQueue = [...fixedFeedbackQueue, { id: item.id, title: item.title }];
      }
    }
  }

  async function loadSentFeedback() {
    if (sentFeedbackLoading) return;
    sentFeedbackLoading = true;
    sentFeedbackError = "";
    try {
      const rows = await listFeedback();
      sentFeedback = rows;
      noteFeedbackStatuses(rows);
    } catch (error) {
      sentFeedbackError = error instanceof Error ? error.message : String(error);
    } finally {
      sentFeedbackLoading = false;
    }
  }

  function feedbackStatusLabel(status: FeedbackStatus): string {
    switch (status) {
      case "open":
        return "Received";
      case "planned":
        return "In progress";
      case "reviewed":
        return "Needs info";
      case "fixed":
        return "Fixed";
      case "declined":
        return "Declined";
      case "failed":
        return "Failed";
    }
  }

  function feedbackStatusHint(status: FeedbackStatus): string {
    switch (status) {
      case "open":
        return "Submitted — waiting to be screened by the feedback worker.";
      case "planned":
        return "Accepted — queued or currently being worked on.";
      case "reviewed":
        return "Needs more information before this can move forward.";
      case "fixed":
        return "The fix or feature has been implemented.";
      case "declined":
        return "Reviewed and declined (duplicate, out of scope, retracted, or not reproducible).";
      case "failed":
        return "The automated fix could not complete — needs manual review or a retry.";
    }
  }

  function openMcpModal() {
    rendersOpen = false;
    feedbackOpen = false;
    mcpOpen = true;
    mcpEndpoint = `${window.location.origin}/mcp`;
    mcpError = "";
    mcpCopyNote = "";
    mcpCreated = null;
    mcpName = "";
    void loadMcpTokens();
  }

  function closeMcpModal() {
    if (mcpBusy) return;
    mcpOpen = false;
    mcpCreated = null;
    mcpCopyNote = "";
    mcpError = "";
  }

  async function loadMcpTokens() {
    if (mcpLoading) return;
    mcpLoading = true;
    mcpError = "";
    try {
      mcpTokens = await listMcpTokens();
    } catch (error) {
      mcpError = error instanceof Error ? error.message : String(error);
    } finally {
      mcpLoading = false;
    }
  }

  async function makeMcpToken() {
    const name = mcpName.trim();
    if (!name || mcpBusy) return;
    mcpBusy = true;
    mcpError = "";
    mcpCopyNote = "";
    try {
      const created = await createMcpToken(name);
      mcpCreated = created;
      const { id, token_prefix, created_at, last_used_at, created_by } = created;
      const record: McpToken = {
        id,
        name: created.name,
        token_prefix,
        created_at,
        last_used_at,
        created_by,
      };
      mcpTokens = [record, ...mcpTokens.filter((token) => token.id !== created.id)];
      mcpName = "";
    } catch (error) {
      mcpError = error instanceof Error ? error.message : String(error);
    } finally {
      mcpBusy = false;
    }
  }

  async function removeMcpToken(token: McpToken) {
    if (mcpRevoking) return;
    mcpRevoking = token.id;
    mcpError = "";
    try {
      await revokeMcpToken(token.id);
      mcpTokens = mcpTokens.filter((item) => item.id !== token.id);
      if (mcpCreated?.id === token.id) mcpCreated = null;
    } catch (error) {
      mcpError = error instanceof Error ? error.message : String(error);
    } finally {
      mcpRevoking = null;
    }
  }

  async function copyMcp(text: string, label: string) {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      mcpCopyNote = `${label} copied`;
      window.setTimeout(() => {
        if (mcpCopyNote === `${label} copied`) mcpCopyNote = "";
      }, 3000);
    } catch {
      mcpCopyNote = "Could not copy automatically — select the text and copy it.";
    }
  }

  function mcpTokenUrl(token: string): string {
    return `${mcpEndpoint}?token=${encodeURIComponent(token)}`;
  }

  function mcpConfigSnippet(token: string): string {
    return JSON.stringify(
      {
        mcpServers: {
          scoreline: {
            type: "http",
            url: mcpEndpoint,
            headers: { Authorization: `Bearer ${token}` },
          },
        },
      },
      null,
      2,
    );
  }

  async function openDashboard(options: { history?: HistoryMode } = {}) {
    const seq = ++navSeq;
    const historyMode = options.history ?? "push";
    view = "dashboard";
    rendersOpen = false;
    feedbackOpen = false;
    project = null;
    assets = [];
    renders = [];
    scoreAssetId = "";
    recordingAssetId = "";
    message = "";
    closeAllStreams();
    if (historyMode !== "none") syncLocationUrl(null, null, null, historyMode);
    try {
      const rows = await listProjects();
      if (seq !== navSeq) return;
      projects = rows;
    } catch (error) {
      if (seq !== navSeq) return;
      message = error instanceof Error ? error.message : String(error);
      projects = [];
    }
  }

  async function signInGhl() {
    message = "";
    try {
      const url = await ghlLoginUrl();
      window.location.assign(url);
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    }
  }

  async function signInGhlAgency() {
    message = "";
    try {
      const url = await ghlLoginUrl("agency");
      window.location.assign(url);
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    }
  }

  async function pickWorkspace(locationId: string) {
    pendingWorkspaceBusy = locationId;
    pendingWorkspaceError = "";
    try {
      const chosen = await chooseWorkspace(locationId);
      session = chosen;
      pendingWorkspaceList = [];
      view = "dashboard";
      await openDashboard({ history: "replace" });
    } catch (error) {
      pendingWorkspaceError = error instanceof Error ? error.message : String(error);
    } finally {
      pendingWorkspaceBusy = null;
    }
  }

  async function signInDev() {
    message = "";
    busy = true;
    try {
      await devLogin();
      await boot();
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    } finally {
      busy = false;
    }
  }

  async function signOut() {
    closeAllStreams();
    try {
      await logout();
    } finally {
      session = null;
      view = "login";
      rendersOpen = false;
      feedbackOpen = false;
      mcpOpen = false;
      mcpTokens = [];
      mcpCreated = null;
      sentFeedback = [];
      sentFeedbackError = "";
      fixedFeedbackQueue = [];
      knownFeedbackStatuses = null;
      dismissedFixedFeedbackIds.clear();
      project = null;
      assets = [];
      renders = [];
      syncLocationUrl(null, null, null, "replace");
    }
  }

  async function makeProject() {
    const name = newProjectName.trim();
    if (!name) return;
    message = "";
    busy = true;
    try {
      await createProject(name);
      newProjectName = "";
      await openDashboard();
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    } finally {
      busy = false;
    }
  }

  async function removeProject(target: Project) {
    const confirmed = window.confirm(
      `Delete project “${target.name}”? Its uploads, renders, previews and exported videos will be permanently removed.`,
    );
    if (!confirmed) return;
    message = "";
    deletingProjectId = target.id;
    try {
      await deleteProject(target.id);
      clearProjectClipSelections(target.id);
      clearProjectEditorSettings(target.id);
      clearProjectPlaybackPositions(target.id);
      projects = projects.filter((p) => p.id !== target.id);
      if (project?.id === target.id) {
        closeAllStreams();
        project = null;
        assets = [];
        renders = [];
        syncLocationUrl(null, null, null, "replace");
      }
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    } finally {
      deletingProjectId = null;
    }
  }

  async function openProject(
    target: Project,
    options: {
      history?: HistoryMode;
      scoreId?: string | null;
      recordingId?: string | null;
    } = {},
  ) {
    const seq = ++navSeq;
    const historyMode = options.history ?? "push";
    project = target;
    view = "project";
    rendersOpen = false;
    feedbackOpen = false;
    assets = [];
    renders = [];
    scoreAssetId = "";
    recordingAssetId = "";
    message = "";
    closeAllStreams();
    if (historyMode !== "none") {
      syncLocationUrl(target.id, options.scoreId ?? null, options.recordingId ?? null, historyMode);
    }
    try {
      const [assetRows, renderRows] = await Promise.all([
        listAssets(target.id),
        listRenders(target.id),
      ]);
      if (seq !== navSeq) return;
      const score =
        assetRows.find((a) => a.kind === "score" && a.id === options.scoreId) ??
        assetRows.find((a) => a.kind === "score");
      const recording =
        assetRows.find((a) => a.kind === "recording" && a.id === options.recordingId) ??
        assetRows.find((a) => a.kind === "recording");
      assets = assetRows;
      renders = renderRows;
      if (score) scoreAssetId = score.id;
      if (recording) recordingAssetId = recording.id;
      // Normalize the URL: keeps a valid restored selection, drops stale ids.
      syncLocationUrl(target.id, score?.id ?? null, recording?.id ?? null, "replace");
      // Resume every export still in flight, not just the first one.
      // Completed renders with a retried GHL delivery are polled instead
      // (their render SSE stream has already closed).
      for (const render of renders) {
        if (!isTerminal(render.status)) {
          watchRender(target.id, render.id);
        } else if (
          render.status === "completed" &&
          isGhlDeliveryActive(render.ghl_delivery_status)
        ) {
          startDeliveryPoll(target.id, render.id);
        }
      }
    } catch (error) {
      if (seq !== navSeq) return;
      message = error instanceof Error ? error.message : String(error);
    }
  }

  function selectScore(id: string) {
    scoreAssetId = id;
    syncLocationUrl(project?.id ?? null, id || null, recordingAssetId || null, "replace");
  }

  function selectRecording(id: string) {
    recordingAssetId = id;
    syncLocationUrl(project?.id ?? null, scoreAssetId || null, id || null, "replace");
  }

  async function doUpload(kind: "score" | "recording" | "background") {
    const file =
      kind === "score" ? scoreFile : kind === "background" ? backgroundFile : recordingFile;
    if (!file || !project) return;
    message = "";
    busy = true;
    uploadProgress = { name: file.name, percent: 0 };
    try {
      const asset = await uploadAsset(project.id, file, kind, (uploaded, total) => {
        const percent =
          total > 0 ? Math.min(100, Math.round((uploaded / total) * 100)) : 100;
        uploadProgress = { name: file.name, percent };
      });
      assets = [asset, ...assets];
      if (kind === "score") {
        scoreAssetId = scoreAssetId || asset.id;
        scoreFile = null;
        if (scoreInput) scoreInput.value = "";
      } else if (kind === "background") {
        backgroundFile = null;
        if (backgroundInput) backgroundInput.value = "";
      } else {
        recordingAssetId = recordingAssetId || asset.id;
        recordingFile = null;
        if (recordingInput) recordingInput.value = "";
      }
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    } finally {
      busy = false;
      uploadProgress = null;
    }
  }

  function ghlMediaExtension(name: string): string {
    const clean = name.split(/[?#]/)[0];
    const dot = clean.lastIndexOf(".");
    return dot >= 0 ? clean.slice(dot + 1).toLowerCase() : "";
  }

  function ghlMediaCompatible(file: GhlMediaFile, kind: GhlMediaKind | null): boolean {
    const ext = ghlMediaExtension(file.name);
    if (kind === "score") return ext === "pdf";
    if (kind === "background") {
      return /^(png|jpe?g|webp|gif|bmp|mp4|mov|mkv|webm|m4v)$/.test(ext);
    }
    return /^(mp4|mov|mkv|webm|m4v|mp3|wav|m4a|aac|flac|ogg|oga|opus)$/.test(ext);
  }

  async function loadGhlMedia() {
    ghlMediaLoading = true;
    ghlMediaError = "";
    try {
      const result = await listGhlMedia(ghlMediaQuery);
      ghlMediaFiles = result.files;
      ghlMediaConnected = result.connected;
      ghlMediaReconnect = result.reconnect_required;
      ghlMediaLoginAvailable = result.login_available;
      if (result.error) ghlMediaError = result.error;
    } catch (error) {
      ghlMediaError = error instanceof Error ? error.message : String(error);
    } finally {
      ghlMediaLoading = false;
    }
  }

  function openGhlMedia(kind: GhlMediaKind) {
    ghlMediaKind = kind;
    ghlMediaOpen = true;
    ghlMediaQuery = "";
    ghlMediaFiles = [];
    ghlMediaConnected = false;
    ghlMediaError = "";
    ghlMediaReconnect = false;
    ghlMediaLoginAvailable = false;
    void loadGhlMedia();
  }

  function closeGhlMedia() {
    if (ghlMediaBusy) return;
    ghlMediaOpen = false;
    ghlMediaKind = null;
    ghlMediaError = "";
  }

  async function reconnectGhlFromMedia() {
    try {
      const url = await ghlLoginUrl("export");
      window.location.assign(url);
    } catch (error) {
      ghlMediaError = error instanceof Error ? error.message : String(error);
    }
  }

  async function importSelectedGhlMedia(file: GhlMediaFile) {
    if (!project || !ghlMediaKind || ghlMediaBusy) return;
    ghlMediaBusy = file.id;
    ghlMediaError = "";
    try {
      const asset = await importGhlMedia(project.id, ghlMediaKind, file);
      assets = [asset, ...assets];
      if (ghlMediaKind === "score") {
        scoreAssetId = scoreAssetId || asset.id;
      } else if (ghlMediaKind === "recording") {
        recordingAssetId = recordingAssetId || asset.id;
      }
      ghlMediaBusy = null;
      closeGhlMedia();
    } catch (error) {
      ghlMediaError = error instanceof Error ? error.message : String(error);
      ghlMediaBusy = null;
    }
  }

  function handleRenderCreated(render: Render) {
    renders = [render, ...renders];
    if (project && !isTerminal(render.status)) {
      watchRender(project.id, render.id);
    }
  }

  async function doCancel(renderId: string) {
    if (!project) return;
    message = "";
    try {
      const updated = await cancelRender(project.id, renderId);
      renders = renders.map((r) => (r.id === updated.id ? updated : r));
      // A queued render cancels outright, so its stream will never see a
      // terminal event; stop watching it now. A running one becomes
      // `cancelling` and keeps its stream until the worker finishes.
      if (isTerminal(updated.status)) {
        stopRenderWatch(renderId);
      }
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    }
  }

  function stopRenderWatch(renderId: string) {
    const watch = renderWatches.get(renderId);
    if (!watch) return;
    watch.stopped = true;
    watch.stream?.close();
    if (watch.reconnectTimer !== undefined) {
      clearTimeout(watch.reconnectTimer);
      watch.reconnectTimer = undefined;
    }
    renderWatches.delete(renderId);
    if (renderId in liveEventsByRender) {
      const { [renderId]: _removed, ...rest } = liveEventsByRender;
      liveEventsByRender = rest;
    }
  }

  function closeAllStreams() {
    for (const watch of renderWatches.values()) {
      watch.stopped = true;
      watch.stream?.close();
      watch.stream = null;
      if (watch.reconnectTimer !== undefined) {
        clearTimeout(watch.reconnectTimer);
        watch.reconnectTimer = undefined;
      }
    }
    renderWatches.clear();
    liveEventsByRender = {};
    stopAllDeliveryPolls();
  }

  function stopDeliveryPoll(renderId: string) {
    const timer = deliveryPolls.get(renderId);
    if (timer !== null && timer !== undefined) clearTimeout(timer);
    deliveryPolls.delete(renderId);
  }

  function stopAllDeliveryPolls() {
    for (const timer of deliveryPolls.values()) {
      if (timer !== null && timer !== undefined) clearTimeout(timer);
    }
    deliveryPolls.clear();
  }

  function startDeliveryPoll(projectId: string, renderId: string) {
    if (deliveryPolls.has(renderId)) return;
    deliveryPolls.set(renderId, null);
    const poll = async () => {
      if (!deliveryPolls.has(renderId)) return;
      if (!project || project.id !== projectId) {
        stopDeliveryPoll(renderId);
        return;
      }
      try {
        const current = await getRender(projectId, renderId);
        if (!deliveryPolls.has(renderId)) return;
        renders = renders.map((r) => (r.id === current.id ? current : r));
        if (!isGhlDeliveryActive(current.ghl_delivery_status)) {
          stopDeliveryPoll(renderId);
          return;
        }
      } catch {
        /* keep polling through a transient error */
      }
      if (!deliveryPolls.has(renderId)) return;
      const timer = window.setTimeout(() => void poll(), 1500);
      deliveryPolls.set(renderId, timer);
    };
    const timer = window.setTimeout(() => void poll(), 700);
    deliveryPolls.set(renderId, timer);
  }

  function ghlDeliveryRequested(render: Render): boolean {
    return (
      render.ghl_upload_media ||
      render.ghl_social_account_ids_json !== null ||
      render.ghl_delivery_status !== "none"
    );
  }

  function ghlMediaStatusText(render: Render): string {
    switch (render.ghl_media_status) {
      case "pending":
        return "waiting";
      case "uploading":
        return "uploading…";
      case "uploaded":
        return "uploaded";
      case "failed":
        return "failed";
      case "none":
        return "not requested";
      default:
        return render.ghl_media_status;
    }
  }

  function ghlSocialStatusText(render: Render): string {
    switch (render.ghl_social_status) {
      case "pending":
        return "waiting";
      case "scheduling":
        return "scheduling…";
      case "scheduled":
        return render.ghl_social_schedule_at
          ? `scheduled for ${new Date(render.ghl_social_schedule_at).toLocaleString()}`
          : "scheduled";
      case "failed":
        return "failed";
      case "none":
        return "not requested";
      default:
        return render.ghl_social_status;
    }
  }

  function ghlNeedsRetry(render: Render): boolean {
    return render.status === "completed" && render.ghl_delivery_status === "failed";
  }

  function pad2(value: number): string {
    return String(value).padStart(2, "0");
  }

  function toLocalDateTimeInput(date: Date): string {
    return `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}T${pad2(
      date.getHours(),
    )}:${pad2(date.getMinutes())}`;
  }

  function defaultRetryScheduleInput(): string {
    const date = new Date(Date.now() + 60 * 60 * 1000);
    date.setMinutes(Math.ceil(date.getMinutes() / 5) * 5, 0, 0);
    return toLocalDateTimeInput(date);
  }

  function minRetryScheduleInput(): string {
    return toLocalDateTimeInput(new Date(Date.now() + 2 * 60 * 1000));
  }

  function requestGhlRetry(render: Render) {
    if (!project || ghlRetryBusy) return;
    if (render.ghl_social_account_ids_json !== null) {
      const scheduled = render.ghl_social_schedule_at
        ? new Date(render.ghl_social_schedule_at).getTime()
        : NaN;
      if (!Number.isFinite(scheduled) || scheduled < Date.now() + 75_000) {
        ghlRetryForm = {
          render,
          scheduleAt: defaultRetryScheduleInput(),
          note: "",
          busy: false,
        };
        return;
      }
    }
    void submitGhlRetry(render);
  }

  async function submitGhlRetry(render: Render, scheduleAt?: string) {
    if (!project || ghlRetryBusy) return;
    const activeProjectId = project.id;
    ghlRetryBusy = render.id;
    try {
      const updated = await retryGhlDelivery(
        activeProjectId,
        render.id,
        scheduleAt ? { schedule_at: scheduleAt } : {},
      );
      if (!project || project.id !== activeProjectId) return;
      renders = renders.map((r) => (r.id === updated.id ? updated : r));
      if (ghlRetryForm) ghlRetryForm = null;
      if (isGhlDeliveryActive(updated.ghl_delivery_status)) {
        startDeliveryPoll(activeProjectId, updated.id);
      }
    } catch (error) {
      const text = error instanceof Error ? error.message : String(error);
      if (ghlRetryForm) {
        ghlRetryForm = { ...ghlRetryForm, note: text, busy: false };
      } else {
        message = text;
      }
    } finally {
      ghlRetryBusy = null;
    }
  }

  function submitGhlRetryForm() {
    const form = ghlRetryForm;
    if (!form) return;
    if (!form.scheduleAt.trim()) {
      ghlRetryForm = { ...form, note: "Choose a new schedule date/time." };
      return;
    }
    const when = new Date(form.scheduleAt);
    if (!Number.isFinite(when.getTime())) {
      ghlRetryForm = { ...form, note: "The schedule date/time is not valid." };
      return;
    }
    if (when.getTime() < Date.now() + 60_000) {
      ghlRetryForm = { ...form, note: "Choose a time at least 1 minute in the future." };
      return;
    }
    ghlRetryForm = { ...form, busy: true, note: "" };
    void submitGhlRetry(form.render, when.toISOString());
  }

  function watchRender(projectId: string, renderId: string) {
    const existing = renderWatches.get(renderId);
    if (existing && !existing.stopped) return;
    if (existing) stopRenderWatch(renderId);

    const watch: RenderWatch = {
      stream: null,
      reconnectTimer: undefined,
      lastEventId: 0,
      stopped: false,
      projectId,
      renderId,
    };
    renderWatches.set(renderId, watch);

    const isCurrent = () =>
      !watch.stopped &&
      renderWatches.get(renderId) === watch &&
      project?.id === projectId;

    const connect = () => {
      if (!isCurrent()) return;
      const source = openRenderStream(
        projectId,
        renderId,
        watch.lastEventId,
        (msg) => {
          if (!isCurrent()) return;
          watch.lastEventId = Math.max(watch.lastEventId, msg.id);
          const previous = liveEventsByRender[renderId] ?? [];
          liveEventsByRender = {
            ...liveEventsByRender,
            [renderId]: [
              ...previous.slice(-79),
              {
                at: new Date().toLocaleTimeString(),
                text: describeProgress(msg.payload),
              },
            ],
          };
          const progressJson = JSON.stringify(msg.payload);
          renders = renders.map((r) =>
            r.id === renderId
              ? {
                  ...r,
                  status: r.status === "queued" ? "running" : r.status,
                  progress_json: progressJson,
                }
              : r,
          );
        },
        (render) => {
          if (!isCurrent()) return;
          renders = renders.map((r) => (r.id === render.id ? render : r));
          stopRenderWatch(renderId);
        },
      );
      watch.stream = source;
      source.onerror = () => {
        if (!isCurrent()) return;
        source.close();
        if (watch.stream === source) watch.stream = null;
        if (watch.reconnectTimer !== undefined) return;
        // EventSource's own reconnect replays from event 0 and cannot
        // carry `?after=`, so reconnect ourselves with the cursor; first
        // check whether the render finished while disconnected.
        watch.reconnectTimer = window.setTimeout(async () => {
          watch.reconnectTimer = undefined;
          if (!isCurrent()) return;
          try {
            const current = await getRender(projectId, renderId);
            if (!isCurrent()) return;
            renders = renders.map((r) => (r.id === current.id ? current : r));
            if (isTerminal(current.status)) {
              stopRenderWatch(renderId);
              return;
            }
          } catch {
            /* keep retrying the stream */
          }
          connect();
        }, 1500);
      };
    };
    connect();
  }

  // ---- feedback ------------------------------------------------------

  function captureFrame(video: HTMLVideoElement): FeedbackScreenshot | null {
    if (!video.videoWidth || !video.videoHeight) return null;
    const canvas = document.createElement("canvas");
    canvas.width = video.videoWidth;
    canvas.height = video.videoHeight;
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    try {
      ctx.drawImage(video, 0, 0);
      const data = canvas.toDataURL("image/png").split(",", 2)[1];
      return { mime: "image/png", width: canvas.width, height: canvas.height, data_base64: data };
    } catch {
      // Tainted canvas or no decoded frame yet; the report still files
      // without a screenshot.
      return null;
    }
  }

  function renderVideo(renderId: string): HTMLVideoElement | null {
    return document.getElementById(`render-video-${renderId}`) as HTMLVideoElement | null;
  }

  function openIssue(render: Render) {
    const video = renderVideo(render.id);
    const resumeAfter = video ? !video.paused : false;
    // Pause before reading the clock: the timestamp and captured frame
    // must be the same instant, not one frame apart.
    video?.pause();
    const time = video?.currentTime ?? 0;
    const duration = video && Number.isFinite(video.duration) ? video.duration : null;
    feedbackForm = {
      kind: "issue",
      title: "",
      description: "",
      contact: "",
      render,
      time,
      duration,
      paused: true,
      resumeAfter,
      screenshot: video ? captureFrame(video) : null,
    };
    feedbackNote = "";
  }

  function openFeatureRequest() {
    feedbackForm = {
      kind: "feature",
      title: "",
      description: "",
      contact: "",
      render: null,
      time: 0,
      duration: null,
      paused: true,
      resumeAfter: false,
      screenshot: null,
    };
    feedbackNote = "";
  }

  function closeFeedback() {
    const form = feedbackForm;
    feedbackForm = null;
    if (form?.resumeAfter && form.render) renderVideo(form.render.id)?.play().catch(() => {});
  }

  async function submitFeedback() {
    const form = feedbackForm;
    if (!form) return;
    if (!form.description.trim()) {
      feedbackNote = "Tell us what happened (or what you'd like) first.";
      return;
    }
    feedbackBusy = true;
    feedbackNote = "";
    const render = form.render;
    const scoreAsset = assets.find((a) => a.id === render?.score_asset_id);
    const recordingAsset = assets.find((a) => a.id === render?.recording_asset_id);
    const fallbackTitle =
      form.kind === "issue"
        ? `Issue at ${form.time.toFixed(2)} s`
        : "Feature request";
    const report: FeedbackReport = {
      schema: 1,
      id: crypto.randomUUID(),
      kind: form.kind,
      created_at: new Date().toISOString(),
      title: form.title.trim() || fallbackTitle,
      description: form.description.trim(),
      ...(form.contact.trim() ? { contact: form.contact.trim() } : {}),
      app: {
        name: "Scoreline",
        version: "web",
        surface: "web",
        os: navigator.platform || "browser",
        arch: "wasm",
      },
      source: {
        ...(project ? { project_id: project.id, project_name: project.name } : {}),
        ...(render ? { render_id: render.id } : {}),
        ...(scoreAsset
          ? { score: { name: scoreAsset.original_name, size_bytes: scoreAsset.size_bytes } }
          : {}),
        ...(recordingAsset
          ? {
              recording: {
                name: recordingAsset.original_name,
                size_bytes: recordingAsset.size_bytes,
              },
            }
          : {}),
        ...(render
          ? {
              render: {
                status: render.status,
                style: render.style,
                preview: render.preview,
                start_sec: render.start_sec,
                end_sec: render.end_sec,
                opacity: render.opacity,
                theme_json: render.theme_json,
                band_json: render.band_json,
              },
            }
          : {}),
      },
      ...(form.kind === "issue"
        ? {
            playback: {
              time: form.time,
              ...(form.duration !== null ? { duration: form.duration } : {}),
              paused: form.paused,
              controls: render
                ? { style: render.style, opacity: render.opacity, preview: render.preview }
                : {},
            },
          }
        : {}),
      diagnostics: {
        user_agent: navigator.userAgent,
        viewport: `${window.innerWidth}×${window.innerHeight}`,
        device_pixel_ratio: window.devicePixelRatio,
        page: window.location.href,
        preview_render: render?.preview ?? false,
      },
      ...(form.screenshot ? { screenshot: form.screenshot } : {}),
    };
    try {
      await createFeedback(report);
      feedbackNote = "Report filed — saved with its screenshot and diagnostics.";
      if (feedbackOpen) void loadSentFeedback();
      const resume = form.resumeAfter;
      feedbackForm = null;
      if (resume && render) renderVideo(render.id)?.play().catch(() => {});
    } catch (error) {
      feedbackNote = error instanceof Error ? error.message : String(error);
    } finally {
      feedbackBusy = false;
    }
  }

</script>

{#snippet feedbackMenu()}
  <div class="renders-menu feedback-menu" bind:this={feedbackMenuEl}>
    <button
      class="ghost small renders-toggle"
      class:open={feedbackOpen}
      aria-haspopup="true"
      aria-expanded={feedbackOpen}
      aria-label={`Feedback${sentFeedback.length > 0 ? ` (${sentFeedback.length} sent)` : ""}`}
      onclick={toggleFeedbackMenu}
    >
      <span>Feedback</span>
      {#if sentFeedback.length > 0}
        <span class="renders-count">{sentFeedback.length}</span>
      {/if}
      <span class="renders-caret" aria-hidden="true">▾</span>
    </button>
    {#if feedbackOpen}
      <section class="renders-dropdown feedback-dropdown" aria-label="Your feedback">
        <header class="renders-dropdown-head">
          <div>
            <strong>Your feedback</strong>
            <span class="muted">
              {#if sentFeedback.length > 0}
                {sentFeedback.length} sent
              {:else if sentFeedbackLoading}
                Loading…
              {:else}
                Issues and feature requests
              {/if}
            </span>
          </div>
          <button class="ghost tiny" onclick={() => (feedbackOpen = false)}>Close</button>
        </header>
        <div class="renders-dropdown-body">
          {#if sentFeedbackError}
            <p class="error">Could not load feedback: {sentFeedbackError}</p>
          {/if}
          {#if sentFeedback.length === 0}
            {#if sentFeedbackLoading}
              <p class="hint renders-empty">Loading your feedback…</p>
            {:else if !sentFeedbackError}
              <p class="hint renders-empty">
                You haven't sent any issues or feature requests yet. Use “Request a feature”
                or “flag issue” on a finished render to send one.
              </p>
            {/if}
          {:else}
            <ul class="feedback-list feedback-sent-list">
              {#each sentFeedback as item (item.id)}
                <li class="feedback-item">
                  <div class="feedback-item-meta">
                    <span class="badge {item.kind}">
                      {item.kind === "issue" ? "Issue" : "Feature"}
                    </span>
                    <span
                      class="badge feedback-status {item.status}"
                      title={feedbackStatusHint(item.status)}
                    >
                      {feedbackStatusLabel(item.status)}
                    </span>
                    <span class="muted feedback-date">
                      {new Date(item.created_at).toLocaleString()}
                    </span>
                  </div>
                  <strong class="feedback-title">{item.title}</strong>
                  <p class="feedback-body">{item.description}</p>
                </li>
              {/each}
            </ul>
          {/if}
        </div>
      </section>
    {/if}
  </div>
{/snippet}

{#if booting}
  <div class="boot">Loading…</div>
{:else if view === "choose"}
  <main class="login">
    <section class="card login-card">
      <h1>Choose workspace</h1>
      <p class="tagline">
        Your GoHighLevel login has access to more than one sub-account. Pick
        the workspace to open in Scoreline.
      </p>
      {#if pendingWorkspaceError}<p class="error">{pendingWorkspaceError}</p>{/if}
      <div class="workspace-choices">
        {#each pendingWorkspaceList as workspace (workspace.id)}
          <button
            class="ghost workspace-choice"
            onclick={() => void pickWorkspace(workspace.id)}
            disabled={pendingWorkspaceBusy !== null}
          >
            <span>{workspace.name}</span>
            {#if pendingWorkspaceBusy === workspace.id}
              <span class="hint">Opening…</span>
            {/if}
          </button>
        {/each}
      </div>
      <button
        class="ghost small"
        onclick={signInGhlAgency}
        disabled={pendingWorkspaceBusy !== null}
      >
        Start over
      </button>
    </section>
  </main>
{:else if view === "login"}
  <main class="login">
    <section class="card login-card">
      <h1>Scoreline</h1>
      <p class="tagline">From sheet to video, synced to the recording.</p>
      {#if message}<p class="error">{message}</p>{/if}
      {#if authConfig.ghl}
        <button class="primary" onclick={signInGhl}>Continue with GoHighLevel</button>
        <button class="ghost" onclick={signInGhlAgency}>Agency sign-in</button>
      {/if}
      {#if authConfig.dev}
        <button
          class={authConfig.ghl ? "ghost" : "primary"}
          onclick={signInDev}
          disabled={busy}
        >
          Dev log in
        </button>
      {/if}
      {#if !authConfig.ghl && !authConfig.dev}
        <p class="hint">Sign-in is not configured on this server yet.</p>
      {:else if authConfig.ghl && authConfig.dev}
        <p class="hint">
          Account team members: continue with GoHighLevel. Agency admins who
          manage more than one account: use Agency sign-in. Dev log in is
          enabled for local development.
        </p>
      {:else if authConfig.ghl}
        <p class="hint">
          Account team members: continue with GoHighLevel. Agency admins who
          manage more than one account: use Agency sign-in.
        </p>
      {:else}
        <p class="hint">Dev log in is enabled for local development.</p>
      {/if}
    </section>
  </main>
{:else if view === "dashboard"}
  <div class="shell">
    <header class="topbar">
      <strong>Scoreline</strong>
      {#if session}
        <span class="who">
          {session.user.name} · {session.tenant.name}
          {#if session.auth === "dev"}<em class="dev-badge">dev</em>{/if}
        </span>
      {/if}
      <button
        class="ghost small feature-btn mcp-btn"
        onclick={openMcpModal}
        title="Connect a chat bot via MCP"
        aria-label="Connect a chat bot via MCP"
      >
        <span class="feature-btn-full">Connect AI</span>
        <span class="feature-btn-short" aria-hidden="true">AI</span>
      </button>
      {@render feedbackMenu()}
      {#if session?.auth === "ghl"}
        <button
          class="ghost small"
          onclick={signInGhlAgency}
          title="Sign in to a different GoHighLevel workspace"
        >
          Switch workspace
        </button>
      {/if}
      <button class="ghost small" onclick={signOut}>Sign out</button>
    </header>

    <main class="content">
      {#if message}<p class="error">{message}</p>{/if}

      <section class="card">
        <h2>Projects</h2>
        <div class="row">
          <input
            type="text"
            placeholder="New project name"
            bind:value={newProjectName}
            onkeydown={(e: KeyboardEvent) => {
              if (e.key === "Enter" && !busy) void makeProject();
            }}
          />
          <button class="primary" onclick={makeProject} disabled={busy || !newProjectName.trim()}>
            Create
          </button>
        </div>
        {#if projects.length === 0}
          <p class="hint">No projects yet — create one to upload a score and a recording.</p>
        {:else}
          <ul class="project-list">
            {#each projects as p (p.id)}
              <li class="project-row">
                <button
                  class="project"
                  onclick={() => void openProject(p)}
                  disabled={deletingProjectId === p.id}
                >
                  <span class="project-name">{p.name}</span>
                  <span class="muted">{new Date(p.created_at).toLocaleDateString()}</span>
                </button>
                <button
                  class="ghost small danger"
                  title={`Delete ${p.name}`}
                  aria-label={`Delete project ${p.name}`}
                  disabled={deletingProjectId !== null}
                  onclick={() => void removeProject(p)}
                >
                  {deletingProjectId === p.id ? "Deleting…" : "Delete"}
                </button>
              </li>
            {/each}
          </ul>
        {/if}
      </section>
    </main>
  </div>
{:else if project}
  <div class="workspace">
    <header class="workspace-topbar">
      <div class="topbar-left">
        <button
          class="ghost small back-btn"
          onclick={() => void openDashboard()}
          title="Back to projects"
          aria-label="Back to projects"
        >
          <span class="back-btn-full">← Projects</span>
          <span class="back-btn-short" aria-hidden="true">←</span>
        </button>
        <strong class="project-title" title={project.name}>{project.name}</strong>
      </div>
      <div class="topbar-right">
        {#if session}
          <span class="who">
            {session.user.name} · {session.tenant.name}
            {#if session.auth === "dev"}<em class="dev-badge">dev</em>{/if}
          </span>
        {/if}
        <button
          class="ghost small feature-btn"
          onclick={openFeatureRequest}
          title="Request a feature"
          aria-label="Request a feature"
        >
          <span class="feature-btn-full">Request a feature</span>
          <span class="feature-btn-short" aria-hidden="true">+ Feature</span>
        </button>
        <button
          class="ghost small feature-btn mcp-btn"
          onclick={openMcpModal}
          title="Connect a chat bot via MCP"
          aria-label="Connect a chat bot via MCP"
        >
          <span class="feature-btn-full">Connect AI</span>
          <span class="feature-btn-short" aria-hidden="true">AI</span>
        </button>
        {@render feedbackMenu()}
        {#if session?.auth === "ghl"}
          <button
            class="ghost small feature-btn"
            onclick={signInGhlAgency}
            title="Sign in to a different GoHighLevel workspace"
            aria-label="Switch GoHighLevel workspace"
          >
            <span class="feature-btn-full">Switch workspace</span>
            <span class="feature-btn-short" aria-hidden="true">Switch</span>
          </button>
        {/if}
        <div class="renders-menu" bind:this={rendersMenuEl}>
          <button
            class="ghost small renders-toggle"
            class:open={rendersOpen}
            aria-haspopup="true"
            aria-expanded={rendersOpen}
            aria-label={`Renders${activeRenderCount > 0 ? ` (${activeRenderCount} active)` : ""}`}
            onclick={toggleRendersMenu}
          >
            {#if activeRenderCount > 0}
              <span class="renders-pulse" aria-hidden="true"></span>
            {/if}
            <span>Renders</span>
            {#if activeRenderCount > 0}
              <span class="renders-count active">{activeRenderCount}</span>
            {:else if renders.length > 0}
              <span class="renders-count">{renders.length}</span>
            {/if}
            <span class="renders-caret" aria-hidden="true">▾</span>
          </button>
          {#if rendersOpen}
            <section class="renders-dropdown" aria-label="Renders">
              <header class="renders-dropdown-head">
                <div>
                  <strong>Renders</strong>
                  <span class="muted">
                    {#if activeRenderCount > 0}
                      {activeRenderCount} active · {renders.length} total
                    {:else}
                      {renders.length} total
                    {/if}
                  </span>
                </div>
                <button class="ghost tiny" onclick={() => (rendersOpen = false)}>Close</button>
              </header>
              <div class="renders-dropdown-body">
                {#if renders.length === 0}
                  <p class="hint renders-empty">
                    Nothing rendered yet. Open the Export panel on the left to make a quick
                    draft or export the video.
                  </p>
                {:else}
                  <ul class="render-list">
                    {#each renders as r (r.id)}
                      <li class="render-card">
                        <div class="render-card-top">
                          <span class="badge {r.status}">{r.status}</span>
                          {#if r.preview}<span class="badge preview">preview</span>{/if}
                          <span class="muted render-date">
                            {new Date(r.created_at).toLocaleString()}
                          </span>
                        </div>
                        <div class="render-desc">{describeRender(r)}</div>
                        {#if ghlDeliveryRequested(r)}
                          <div class="ghl-delivery-summary">
                            {#if r.ghl_upload_media || r.ghl_social_account_ids_json !== null}
                              <div class="ghl-line {r.ghl_media_status}">
                                <span class="ghl-dot" aria-hidden="true"></span>
                                <span class="ghl-label">Media Library</span>
                                <span class="ghl-value">{ghlMediaStatusText(r)}</span>
                                {#if r.ghl_media_status === "uploaded" && r.ghl_media_url}
                                  <a href={r.ghl_media_url} target="_blank" rel="noreferrer">open</a>
                                {/if}
                              </div>
                              {#if r.ghl_media_status === "failed" && r.ghl_media_error}
                                <p class="ghl-line-error">{r.ghl_media_error}</p>
                              {/if}
                            {/if}
                            {#if r.ghl_social_account_ids_json !== null}
                              <div class="ghl-line {r.ghl_social_status}">
                                <span class="ghl-dot" aria-hidden="true"></span>
                                <span class="ghl-label">Social post</span>
                                <span class="ghl-value">{ghlSocialStatusText(r)}</span>
                              </div>
                              {#if r.ghl_social_status === "failed" && r.ghl_social_error}
                                <p class="ghl-line-error">{r.ghl_social_error}</p>
                              {/if}
                              {#if r.ghl_social_status === "scheduled" && r.ghl_social_post_id}
                                <p class="ghl-meta">Post ID {r.ghl_social_post_id}</p>
                              {/if}
                            {/if}
                            {#if r.ghl_delivery_status === "failed" && r.ghl_delivery_error && r.ghl_media_status !== "failed" && r.ghl_social_status !== "failed"}
                              <p class="ghl-line-error">{r.ghl_delivery_error}</p>
                            {/if}
                            {#if ghlNeedsRetry(r)}
                              <button
                                class="ghost tiny ghl-retry-button"
                                onclick={() => requestGhlRetry(r)}
                                disabled={ghlRetryBusy === r.id}
                              >
                                {ghlRetryBusy === r.id ? "Retrying…" : "Retry GHL delivery"}
                              </button>
                            {/if}
                          </div>
                        {/if}
                        <div class="render-actions">
                          {#if r.status === "queued" || r.status === "running" || r.status === "cancelling"}
                            <button class="ghost small" onclick={() => void doCancel(r.id)}>
                              cancel
                            </button>
                          {/if}
                          {#if r.status === "completed"}
                            <button class="ghost small" onclick={() => openIssue(r)}>
                              flag issue
                            </button>
                            <a
                              class="primary small"
                              href={outputUrl(project.id, r.id, true)}
                              download
                            >
                              download
                            </a>
                          {/if}
                        </div>
                        {#if r.status === "completed"}
                          <!-- svelte-ignore a11y_media_has_caption -->
                          <video
                            id={`render-video-${r.id}`}
                            class="render-video"
                            src={outputUrl(project.id, r.id)}
                            controls
                            preload="metadata"
                          ></video>
                        {/if}
                        {#if liveEventsByRender[r.id]?.length}
                          <ul class="live">
                            {#each liveEventsByRender[r.id] ?? [] as e, i (i)}
                              <li><span class="muted">{e.at}</span> {e.text}</li>
                            {/each}
                          </ul>
                        {/if}
                      </li>
                    {/each}
                  </ul>
                {/if}
              </div>
            </section>
          {/if}
        </div>
        <button class="ghost small" onclick={signOut}>Sign out</button>
      </div>
    </header>

    {#if message}<p class="error workspace-alert">{message}</p>{/if}

    <Editor
      projectId={project.id}
      {backgrounds}
      {scoreAssetId}
      {recordingAssetId}
      onRenderCreated={handleRenderCreated}
      {assetsPanel}
    />
  </div>

  {#snippet assetsPanel()}
    <div class="panel-section">
      <div class="field-label"><span>Active assets</span></div>
      <label class="inline-field compact">
        <span>Score</span>
        <select
          value={scoreAssetId}
          onchange={(event: Event) =>
            selectScore((event.currentTarget as HTMLSelectElement).value)}
        >
          {#if scores.length === 0}<option value="">No scores yet</option>{/if}
          {#each scores as score (score.id)}
            <option value={score.id}>{score.original_name}</option>
          {/each}
        </select>
      </label>
      <label class="inline-field compact">
        <span>Recording</span>
        <select
          value={recordingAssetId}
          onchange={(event: Event) =>
            selectRecording((event.currentTarget as HTMLSelectElement).value)}
        >
          {#if recordings.length === 0}<option value="">No recordings yet</option>{/if}
          {#each recordings as recording (recording.id)}
            <option value={recording.id}>{recording.original_name}</option>
          {/each}
        </select>
      </label>
      <p class="hint">Pick which score and recording drive the live preview.</p>
    </div>

    <div class="panel-section">
      <div class="field-label">
        <span>Upload</span>
        <span class="muted">add to this project</span>
      </div>
      <div class="upload-box">
        <div class="upload-head">
          <strong>Score</strong>
          <span class="muted">PDF</span>
        </div>
        <input
          type="file"
          accept=".pdf,application/pdf"
          bind:this={scoreInput}
          onchange={(e: Event) => {
            scoreFile = (e.target as HTMLInputElement).files?.[0] ?? null;
          }}
        />
        <div class="upload-actions">
          <button
            class="primary small"
            onclick={() => void doUpload("score")}
            disabled={!scoreFile || busy}
          >
            Upload score
          </button>
          <button class="ghost small" onclick={() => openGhlMedia("score")} disabled={busy}>
            From GHL Media
          </button>
        </div>
      </div>
      <div class="upload-box">
        <div class="upload-head">
          <strong>Recording</strong>
          <span class="muted">audio/video</span>
        </div>
        <input
          type="file"
          accept="video/*,audio/*,.mp4,.mov,.mkv,.webm,.mp3,.wav,.m4a,.flac,.ogg"
          bind:this={recordingInput}
          onchange={(e: Event) => {
            recordingFile = (e.target as HTMLInputElement).files?.[0] ?? null;
          }}
        />
        <div class="upload-actions">
          <button
            class="primary small"
            onclick={() => void doUpload("recording")}
            disabled={!recordingFile || busy}
          >
            Upload recording
          </button>
          <button class="ghost small" onclick={() => openGhlMedia("recording")} disabled={busy}>
            From GHL Media
          </button>
        </div>
      </div>
      <div class="upload-box">
        <div class="upload-head">
          <strong>Background</strong>
          <span class="muted">image/video, optional</span>
        </div>
        <input
          type="file"
          accept="image/*,video/*,.png,.jpg,.jpeg,.webp,.gif,.bmp,.mp4,.mov,.mkv,.webm,.m4v"
          bind:this={backgroundInput}
          onchange={(e: Event) => {
            backgroundFile = (e.target as HTMLInputElement).files?.[0] ?? null;
          }}
        />
        <div class="upload-actions">
          <button
            class="primary small"
            onclick={() => void doUpload("background")}
            disabled={!backgroundFile || busy}
          >
            Upload background
          </button>
          <button class="ghost small" onclick={() => openGhlMedia("background")} disabled={busy}>
            From GHL Media
          </button>
        </div>
      </div>
      {#if uploadProgress}
        <p class="hint upload-progress" role="status">
          Uploading {uploadProgress.name}… {uploadProgress.percent}%
        </p>
      {/if}
    </div>

    <div class="panel-section">
      <div class="field-label">
        <span>Project files</span>
        <span>{assets.length}</span>
      </div>
      {#if assets.length === 0}
        <p class="hint">No uploads yet.</p>
      {:else}
        <ul class="asset-list">
          {#each assets as a (a.id)}
            <li class="asset-item">
              <span class="badge {a.kind}">{a.kind}</span>
              <span class="asset-name" title={a.original_name}>{a.original_name}</span>
              <span class="asset-meta">
                {formatBytes(a.size_bytes)} ·
                <a href={assetFileUrl(a.id)} target="_blank" rel="noreferrer">view</a>
              </span>
            </li>
          {/each}
        </ul>
      {/if}
    </div>
  {/snippet}

  {#if feedbackForm}
    <div class="modal-backdrop">
      <section class="modal" role="dialog" aria-modal="true">
        <h2>{feedbackForm.kind === "issue" ? "Flag an issue" : "Request a feature"}</h2>
        {#if feedbackForm.kind === "issue"}
          <p class="hint">
            Playback is frozen at {feedbackForm.time.toFixed(3)} s
            {#if feedbackForm.duration !== null}
              of {feedbackForm.duration.toFixed(3)} s
            {/if}
            {#if feedbackForm.render}
              · {feedbackForm.render.preview ? "preview" : "render"}
              {feedbackForm.render.id.slice(0, 8)}
            {/if}
          </p>
        {:else}
          <p class="hint">
            Tell us what would make Scoreline better. The request is stored with
            the project and your browser diagnostics.
          </p>
        {/if}
        {#if feedbackForm.screenshot}
          <img
            class="feedback-shot"
            src={`data:${feedbackForm.screenshot.mime};base64,${feedbackForm.screenshot.data_base64}`}
            alt="The frozen frame attached to this report"
          />
        {/if}
        <label>
          Summary
          <input
            type="text"
            placeholder={feedbackForm.kind === "issue"
              ? "e.g. the final chord lights half a second late"
              : "e.g. save look presets per project"}
            bind:value={feedbackForm.title}
          />
        </label>
        <label>
          {feedbackForm.kind === "issue" ? "What did you see?" : "What would you like?"}
          <textarea
            rows="6"
            placeholder="What is wrong (or what would you like), and where?"
            bind:value={feedbackForm.description}
          ></textarea>
        </label>
        <label>
          Contact (optional)
          <input type="text" placeholder="email or handle, if you want a reply" bind:value={feedbackForm.contact} />
        </label>
        {#if feedbackNote}<p class="error">{feedbackNote}</p>{/if}
        <div class="row">
          <button class="primary" onclick={submitFeedback} disabled={feedbackBusy}>
            {feedbackBusy ? "Saving…" : "Save report"}
          </button>
          <button class="ghost" onclick={closeFeedback} disabled={feedbackBusy}>Cancel</button>
        </div>
      </section>
    </div>
  {/if}

  {#if ghlRetryForm}
    <div class="modal-backdrop">
      <div
        class="modal"
        role="dialog"
        aria-modal="true"
        aria-label="Retry GoHighLevel delivery"
      >
        <h2>Retry GoHighLevel delivery</h2>
        <p class="hint">
          The originally scheduled time has passed. Pick a new time for the GoHighLevel
          social post; the exported video is reused without re-rendering.
        </p>
        {#if ghlRetryForm.note}<p class="error">{ghlRetryForm.note}</p>{/if}
        <label>
          New schedule time (local)
          <input
            type="datetime-local"
            min={minRetryScheduleInput()}
            step="60"
            value={ghlRetryForm.scheduleAt}
            oninput={(event: Event) => {
              if (ghlRetryForm) {
                ghlRetryForm = {
                  ...ghlRetryForm,
                  scheduleAt: (event.currentTarget as HTMLInputElement).value,
                };
              }
            }}
          />
        </label>
        <div class="row">
          <button
            class="primary"
            onclick={submitGhlRetryForm}
            disabled={ghlRetryForm.busy}
          >
            {ghlRetryForm.busy ? "Retrying…" : "Retry delivery"}
          </button>
          <button
            class="ghost"
            onclick={() => (ghlRetryForm = null)}
            disabled={ghlRetryForm.busy}
          >
            Cancel
          </button>
        </div>
      </div>
    </div>
  {/if}
{/if}

{#if mcpOpen}
  <div class="modal-backdrop">
    <div
      class="modal mcp-modal"
      role="dialog"
      aria-modal="true"
      aria-label="Connect a chat bot via MCP"
    >
      <header class="mcp-head">
        <div>
          <h2>Connect a chat bot</h2>
          <p class="hint">
            Team members can control Scoreline from their chat bot with the Model
            Context Protocol — browse projects, queue full exports, check renders,
            share finished videos and trigger GoHighLevel delivery.
          </p>
        </div>
        <button class="ghost tiny" onclick={closeMcpModal} disabled={mcpBusy}>Close</button>
      </header>

      <div class="mcp-endpoint-box">
        <div class="mcp-endpoint-row">
          <div class="mcp-endpoint-text">
            <span class="muted">MCP endpoint (Streamable HTTP)</span>
            <code>{mcpEndpoint}</code>
          </div>
          <button class="ghost small" onclick={() => void copyMcp(mcpEndpoint, "Endpoint")}>
            Copy
          </button>
        </div>
        <p class="hint">
          Authenticate with <code>Authorization: Bearer &lt;token&gt;</code>. Chat bots
          that only accept a URL can use <code>{mcpEndpoint}?token=&lt;token&gt;</code>
          instead — the token is then part of the URL, so treat it as a secret.
        </p>
        {#if mcpCopyNote}
          <p class="hint mcp-copy-note" role="status">{mcpCopyNote}</p>
        {/if}
      </div>

      {#if mcpCreated}
        {@const created = mcpCreated}
        <div class="mcp-created">
          <div class="mcp-created-head">
            <strong>Token “{created.name}” created</strong>
          </div>
          <p class="hint">Copy it now — it won't be shown again.</p>
          <div class="mcp-secret-row">
            <code class="mcp-secret">{created.token}</code>
            <button
              class="primary small"
              onclick={() => void copyMcp(created.token, "Token")}
            >
              Copy token
            </button>
          </div>
          <div class="row mcp-created-actions">
            <button
              class="ghost small"
              onclick={() => void copyMcp(mcpTokenUrl(created.token), "URL with token")}
            >
              Copy URL + token
            </button>
            <button
              class="ghost small"
              onclick={() =>
                void copyMcp(mcpConfigSnippet(created.token), "Client config")}
            >
              Copy client config
            </button>
          </div>
          <label class="mcp-snippet-label">
            Client config (bearer header)
            <textarea class="mcp-snippet" rows="7" readonly
              >{mcpConfigSnippet(created.token)}</textarea>
          </label>
        </div>
      {/if}

      <div class="mcp-section">
        <div class="field-label">
          <span>Access tokens</span>
          <span class="muted">{mcpTokens.length} active</span>
        </div>
        <form
          class="mcp-create-row"
          onsubmit={(event: SubmitEvent) => {
            event.preventDefault();
            void makeMcpToken();
          }}
        >
          <input
            type="text"
            placeholder="Token name (e.g. Team ChatGPT)"
            aria-label="New token name"
            maxlength="80"
            bind:value={mcpName}
          />
          <button
            class="primary small"
            type="submit"
            disabled={mcpBusy || !mcpName.trim()}
          >
            {mcpBusy ? "Creating…" : "Create token"}
          </button>
        </form>
        {#if mcpError}<p class="error">{mcpError}</p>{/if}
        {#if mcpLoading && mcpTokens.length === 0}
          <p class="hint">Loading tokens…</p>
        {:else if mcpTokens.length === 0}
          <p class="hint">
            No tokens yet. Create one per team member or chat bot so access can be
            revoked individually.
          </p>
        {:else}
          <ul class="mcp-token-list">
            {#each mcpTokens as token (token.id)}
              <li class="mcp-token-row">
                <div class="mcp-token-info">
                  <strong>{token.name}</strong>
                  <span class="muted">
                    <code>{token.token_prefix}</code> · created
                    {new Date(token.created_at).toLocaleDateString()}
                    {#if token.created_by}· by {token.created_by}{/if}
                    · {token.last_used_at
                      ? `last used ${new Date(token.last_used_at).toLocaleString()}`
                      : "never used"}
                  </span>
                </div>
                <button
                  class="ghost tiny danger"
                  onclick={() => void removeMcpToken(token)}
                  disabled={mcpRevoking !== null}
                >
                  {mcpRevoking === token.id ? "Revoking…" : "Revoke"}
                </button>
              </li>
            {/each}
          </ul>
        {/if}
      </div>

      <details class="mcp-help">
        <summary>What can the bot do?</summary>
        <ul>
          <li>List projects and assets, create projects, and open workspace links.</li>
          <li>Queue full-quality exports with clip range, crop, style, teaser and GHL options.</li>
          <li>Check render progress, cancel renders, and create temporary output links.</li>
          <li>Upload to the GHL Media Library, schedule Social Planner posts, and retry failed delivery.</li>
        </ul>
        <p class="hint">
          Tokens grant this workspace's Scoreline access. Revoke one here at any time
          to disconnect that chat bot immediately.
        </p>
      </details>
    </div>
  </div>
{/if}

{#if ghlMediaOpen && ghlMediaKind}
  <div class="modal-backdrop">
    <div
      class="modal ghl-media-modal"
      role="dialog"
      aria-modal="true"
      aria-label="Choose a file from GoHighLevel Media Library"
    >
      <header class="ghl-media-head">
        <div>
          <h2>GoHighLevel Media Library</h2>
          <p class="hint">
            Pick a {ghlMediaKind === "score" ? "PDF score" : ghlMediaKind === "recording" ? "recording (video or audio)" : "background image or video"} already uploaded to this workspace's GHL Media Library.
          </p>
        </div>
        <button class="ghost tiny" onclick={closeGhlMedia} disabled={!!ghlMediaBusy}>Close</button>
      </header>
      <form
        class="ghl-media-search"
        onsubmit={(event: SubmitEvent) => {
          event.preventDefault();
          void loadGhlMedia();
        }}
      >
        <input
          type="search"
          placeholder="Search Media Library…"
          bind:value={ghlMediaQuery}
        />
        <button class="ghost small" type="submit" disabled={ghlMediaLoading}>
          {ghlMediaLoading ? "Searching…" : "Search"}
        </button>
      </form>
      {#if ghlMediaError}
        <p class="error">{ghlMediaError}</p>
        {#if ghlMediaReconnect && ghlMediaLoginAvailable}
          <button class="ghost small" onclick={() => void reconnectGhlFromMedia()}>
            Reconnect GoHighLevel
          </button>
        {/if}
      {/if}
      {#if ghlMediaBusy}
        <p class="hint" role="status">Importing selected file…</p>
      {/if}
      {#if !ghlMediaConnected && !ghlMediaError}
        <p class="hint">Connect GoHighLevel to choose files from this workspace's Media Library.</p>
        {#if ghlMediaLoginAvailable}
          <button class="primary small" onclick={() => void reconnectGhlFromMedia()}>
            Connect GoHighLevel
          </button>
        {/if}
      {:else if ghlMediaLoading && ghlMediaFiles.length === 0}
        <p class="hint">Loading Media Library files…</p>
      {:else if ghlMediaFiles.length === 0 && !ghlMediaError}
        <p class="hint">No files found in the GoHighLevel Media Library.</p>
      {:else if ghlMediaFiles.length > 0}
        <ul class="ghl-media-list">
          {#each ghlMediaFiles as file (file.id)}
            {@const compatible = ghlMediaCompatible(file, ghlMediaKind)}
            <li class="ghl-media-item" class:disabled={!compatible}>
              <span class="ghl-media-name" title={file.name}>{file.name}</span>
              <span class="ghl-media-meta">
                {#if file.size_bytes}{formatBytes(file.size_bytes)} ·{/if}
                {ghlMediaExtension(file.name) || "file"}
              </span>
              <button
                class="primary tiny"
                disabled={!compatible || !!ghlMediaBusy}
                onclick={() => void importSelectedGhlMedia(file)}
                title={compatible
                  ? "Import this file into the project"
                  : "This file type cannot be used for this upload slot"}
              >
                {ghlMediaBusy === file.id ? "Importing…" : "Use file"}
              </button>
            </li>
          {/each}
        </ul>
      {/if}
    </div>
  </div>
{/if}

{#if showUpdateToast}
  <aside class="update-toast" role="status" aria-live="polite">
    <div class="update-copy">
      {#if fixedFeedbackNotice}
        <strong>Issue fixed</strong>
        <span>
          “{fixedFeedbackNotice.title}” was marked fixed. Refresh to load the update.
          {#if fixedFeedbackQueue.length > 1}
            (+{fixedFeedbackQueue.length - 1} more)
          {/if}
          {#if updateReady}
            Scoreline also has a newer version.
          {/if}
        </span>
      {:else}
        <strong>New version available</strong>
        <span>Scoreline was updated. Refresh to load the latest changes.</span>
      {/if}
    </div>
    <div class="update-actions">
      <button class="primary small" onclick={refreshForUpdate}>Refresh now</button>
      <button class="ghost small" onclick={dismissUpdate}>Later</button>
    </div>
  </aside>
{/if}