<script lang="ts">
  // Scoreline web app — login (GHL OAuth / dev), dashboard, project
  // workspace with uploads, render form, live progress (SSE), download.
  //
  // Replaces the Tauri GUI's `invoke`/`listen` bridge with the API
  // client in `./lib/api` (fetch + EventSource).

  import { onMount } from "svelte";
  import {
    cancelRender,
    createFeedback,
    createProject,
    createRender,
    describeProgress,
    describeRender,
    devLogin,
    feedbackMarkdownUrl,
    feedbackScreenshotUrl,
    formatBytes,
    ghlLoginUrl,
    isTerminal,
    listAssets,
    listFeedback,
    listProjects,
    listRenders,
    logout,
    me,
    openRenderStream,
    outputUrl,
    updateFeedbackStatus,
    uploadAsset,
    type Asset,
    type FeedbackKind,
    type FeedbackReport,
    type FeedbackRow,
    type FeedbackScreenshot,
    type FeedbackStatus,
    type Me,
    type Project,
    type Render,
  } from "./lib/api";

  type View = "login" | "dashboard" | "project";

  let session = $state<Me | null>(null);
  let view = $state<View>("login");
  let booting = $state(true);
  let message = $state("");

  // Dashboard
  let projects = $state<Project[]>([]);
  let newProjectName = $state("");

  // Project workspace
  let project = $state<Project | null>(null);
  let assets = $state<Asset[]>([]);
  let renders = $state<Render[]>([]);
  let scoreFile = $state<File | null>(null);
  let recordingFile = $state<File | null>(null);
  let scoreAssetId = $state("");
  let recordingAssetId = $state("");
  let style = $state<"sheet" | "falling">("sheet");
  let startSec = $state("");
  let endSec = $state("");
  let bandX = $state("");
  let bandY = $state("");
  let bandW = $state("");
  let bandH = $state("");
  let opacity = $state("");
  let busy = $state(false);
  let liveRenderId = $state<string | null>(null);
  let liveEvents = $state<{ at: string; text: string }[]>([]);
  let previewBusy = $state(false);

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
  let feedbackRows = $state<FeedbackRow[]>([]);
  let feedbackForm = $state<FeedbackFormState | null>(null);
  let feedbackBusy = $state(false);
  let feedbackNote = $state("");

  let stream: EventSource | null = null;

  const scores = $derived(assets.filter((a) => a.kind === "score"));
  const recordings = $derived(assets.filter((a) => a.kind === "recording"));

  onMount(() => {
    void boot();
    return () => stream?.close();
  });

  async function boot() {
    session = await me();
    booting = false;
    if (session) await openDashboard();
  }

  async function openDashboard() {
    view = "dashboard";
    project = null;
    closeStream();
    try {
      projects = await listProjects();
    } catch (error) {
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
    stream?.close();
    stream = null;
    closeStream();
    try {
      await logout();
    } finally {
      session = null;
      view = "login";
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

  async function openProject(target: Project) {
    project = target;
    view = "project";
    assets = [];
    renders = [];
    message = "";
    closeStream();
    try {
      const [assetRows, renderRows, feedbackList] = await Promise.all([
        listAssets(target.id),
        listRenders(target.id),
        listFeedback(target.id),
      ]);
      assets = assetRows;
      renders = renderRows;
      feedbackRows = feedbackList;
      const score = scores[0];
      const recording = recordings[0];
      if (score) scoreAssetId = score.id;
      if (recording) recordingAssetId = recording.id;
      const active = renders.find((r) => !isTerminal(r.status));
      if (active) watchRender(target.id, active.id);
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    }
  }

  async function doUpload(kind: "score" | "recording") {
    const file = kind === "score" ? scoreFile : recordingFile;
    if (!file || !project) return;
    message = "";
    busy = true;
    try {
      const asset = await uploadAsset(project.id, file, kind);
      assets = [asset, ...assets];
      if (kind === "score") {
        scoreAssetId = scoreAssetId || asset.id;
        scoreFile = null;
      } else {
        recordingAssetId = recordingAssetId || asset.id;
        recordingFile = null;
      }
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    } finally {
      busy = false;
    }
  }

  function parseOpt(text: string): number | undefined {
    if (!text.trim()) return undefined;
    const value = Number(text);
    return Number.isFinite(value) ? value : undefined;
  }

  async function submitRender(preview = false) {
    if (!project) return;
    if (!scoreAssetId || !recordingAssetId) {
      message = "Pick a score and a recording first.";
      return;
    }
    message = "";
    if (preview) previewBusy = true;
    else busy = true;
    const start = parseOpt(startSec);
    const end = parseOpt(endSec);
    const band =
      bandX.trim() !== "" || bandY.trim() !== "" || bandW.trim() !== "" || bandH.trim() !== ""
        ? {
            x: Number(bandX) || 0,
            y: Number(bandY) || 0,
            width: Number(bandW) || 0,
            height: Number(bandH) || 0,
          }
        : undefined;
    try {
      const render = await createRender(project.id, {
        score_asset_id: scoreAssetId,
        recording_asset_id: recordingAssetId,
        style,
        ...(start !== undefined && end !== undefined ? { start_sec: start, end_sec: end } : {}),
        ...(band ? { band } : {}),
        ...(opacity.trim() !== "" ? { opacity: Number(opacity) } : {}),
        ...(preview ? { preview: true } : {}),
      });
      renders = [render, ...renders];
      watchRender(project.id, render.id);
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    } finally {
      busy = false;
      previewBusy = false;
    }
  }

  async function doCancel(renderId: string) {
    if (!project) return;
    message = "";
    try {
      const updated = await cancelRender(project.id, renderId);
      renders = renders.map((r) => (r.id === updated.id ? updated : r));
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    }
  }

  function watchRender(projectId: string, renderId: string) {
    closeStream();
    liveRenderId = renderId;
    liveEvents = [];
    stream = openRenderStream(
      projectId,
      renderId,
      (msg) => {
        liveEvents = [
          ...liveEvents.slice(-80),
          {
            at: new Date().toLocaleTimeString(),
            text: describeProgress(msg.payload),
          },
        ];
      },
      (render) => {
        renders = renders.map((r) => (r.id === render.id ? render : r));
        closeStream();
      },
    );
    stream.onerror = () => closeStream();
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
      const row = await createFeedback(report);
      feedbackRows = [row, ...feedbackRows];
      feedbackNote = "Report filed — saved with its screenshot and diagnostics.";
      const resume = form.resumeAfter;
      feedbackForm = null;
      if (resume && render) renderVideo(render.id)?.play().catch(() => {});
    } catch (error) {
      feedbackNote = error instanceof Error ? error.message : String(error);
    } finally {
      feedbackBusy = false;
    }
  }

  async function setFeedbackStatus(row: FeedbackRow, status: FeedbackStatus) {
    try {
      const updated = await updateFeedbackStatus(row.id, status);
      feedbackRows = feedbackRows.map((item) => (item.id === updated.id ? updated : item));
    } catch (error) {
      message = error instanceof Error ? error.message : String(error);
    }
  }

  function closeStream() {
    if (stream) {
      stream.close();
      stream = null;
    }
    liveRenderId = null;
  }
</script>

{#if booting}
  <div class="boot">Loading…</div>
{:else if view === "login"}
  <main class="login">
    <section class="card login-card">
      <h1>Scoreline</h1>
      <p class="tagline">From sheet to video, synced to the recording.</p>
      {#if message}<p class="error">{message}</p>{/if}
      <button class="primary" onclick={signInGhl}>Continue with GoHighLevel</button>
      <button class="ghost" onclick={signInDev} disabled={busy}>Dev log in</button>
      <p class="hint">
        Sign in with your GoHighLevel account. The dev log in is a local
        shortcut for building until the marketplace app exists.
      </p>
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
              <li>
                <button class="project" onclick={() => void openProject(p)}>
                  <span class="project-name">{p.name}</span>
                  <span class="muted">{new Date(p.created_at).toLocaleDateString()}</span>
                </button>
              </li>
            {/each}
          </ul>
        {/if}
      </section>
    </main>
  </div>
{:else if project}
  <div class="shell">
    <header class="topbar">
      <button class="ghost small" onclick={() => void openDashboard()}>← Projects</button>
      <strong>{project.name}</strong>
      {#if session}
        <span class="who">
          {session.user.name} · {session.tenant.name}
          {#if session.auth === "dev"}<em class="dev-badge">dev</em>{/if}
        </span>
      {/if}
      <button class="ghost small" onclick={openFeatureRequest}>Request a feature</button>
      <button class="ghost small" onclick={signOut}>Sign out</button>
    </header>

    <main class="content">
      {#if message}<p class="error">{message}</p>{/if}

      <section class="card">
        <h2>Assets</h2>
        <div class="grid-2">
          <div class="upload-box">
            <h3>Score <span class="muted">PDF</span></h3>
            <input
              type="file"
              accept=".pdf,application/pdf"
              onchange={(e: Event) => {
                scoreFile = (e.target as HTMLInputElement).files?.[0] ?? null;
              }}
            />
            <button
              class="primary small"
              onclick={() => void doUpload("score")}
              disabled={!scoreFile || busy}
            >
              Upload score
            </button>
          </div>
          <div class="upload-box">
            <h3>Recording <span class="muted">audio/video</span></h3>
            <input
              type="file"
              accept="video/*,audio/*,.mp4,.mov,.mkv,.webm,.mp3,.wav,.m4a,.flac,.ogg"
              onchange={(e: Event) => {
                recordingFile = (e.target as HTMLInputElement).files?.[0] ?? null;
              }}
            />
            <button
              class="primary small"
              onclick={() => void doUpload("recording")}
              disabled={!recordingFile || busy}
            >
              Upload recording
            </button>
          </div>
        </div>
        {#if assets.length > 0}
          <table class="assets">
            <thead>
              <tr>
                <th>File</th>
                <th>Kind</th>
                <th>Size</th>
                <th></th>
              </tr>
            </thead>
            <tbody>
              {#each assets as a (a.id)}
                <tr>
                  <td>{a.original_name}</td>
                  <td><span class="badge {a.kind}">{a.kind}</span></td>
                  <td>{formatBytes(a.size_bytes)}</td>
                  <td><a href={`/api/assets/${a.id}/file`} target="_blank">view</a></td>
                </tr>
              {/each}
            </tbody>
          </table>
        {/if}
      </section>

      <section class="card">
        <h2>New render</h2>
        {#if scores.length === 0 || recordings.length === 0}
          <p class="hint">Upload a score PDF and a recording to render.</p>
        {:else}
          <div class="render-form">
            <label>
              Score
              <select bind:value={scoreAssetId}>
                {#each scores as s (s.id)}
                  <option value={s.id}>{s.original_name}</option>
                {/each}
              </select>
            </label>
            <label>
              Recording
              <select bind:value={recordingAssetId}>
                {#each recordings as r (r.id)}
                  <option value={r.id}>{r.original_name}</option>
                {/each}
              </select>
            </label>
            <div class="radio-row">
              <span>Style</span>
              <label><input type="radio" value="sheet" bind:group={style} /> sheet</label>
              <label><input type="radio" value="falling" bind:group={style} /> falling</label>
            </div>
            <div class="grid-4">
              <label>Start (s)<input type="number" step="0.1" placeholder="0" bind:value={startSec} /></label>
              <label>End (s)<input type="number" step="0.1" placeholder="" bind:value={endSec} /></label>
              <label>Opacity<input type="number" step="0.05" min="0" max="1" placeholder="1" bind:value={opacity} /></label>
            </div>
            <details>
              <summary>Band geometry (optional)</summary>
              <div class="grid-4">
                <label>x<input type="number" step="0.01" placeholder="0" bind:value={bandX} /></label>
                <label>y<input type="number" step="0.01" placeholder="0" bind:value={bandY} /></label>
                <label>width<input type="number" step="0.01" placeholder="1" bind:value={bandW} /></label>
                <label>height<input type="number" step="0.01" placeholder="0.45" bind:value={bandH} /></label>
              </div>
            </details>
            <div class="row">
              <button class="primary" onclick={() => submitRender(false)} disabled={busy || previewBusy}>
                {busy ? "Working…" : "Start render"}
              </button>
              <button
                class="ghost"
                onclick={() => submitRender(true)}
                disabled={busy || previewBusy}
                title="A fast 480p draft of the chosen window (first 15 s when no window is set)"
              >
                {previewBusy ? "Previewing…" : "Quick preview"}
              </button>
            </div>
          </div>
        {/if}
      </section>

      <section class="card">
        <h2>Renders</h2>
        {#if renders.length === 0}
          <p class="hint">Nothing rendered yet.</p>
        {:else}
          <ul class="render-list">
            {#each renders as r (r.id)}
              <li>
                <div class="render-row">
                  <span class="badge {r.status}">{r.status}</span>
                  {#if r.preview}<span class="badge preview">preview</span>{/if}
                  <span class="render-desc">{describeRender(r)}</span>
                  <span class="muted">{new Date(r.created_at).toLocaleString()}</span>
                  <span class="actions">
                    {#if r.status === "queued" || r.status === "running" || r.status === "cancelling"}
                      <button class="ghost small" onclick={() => void doCancel(r.id)}>cancel</button>
                    {/if}
                    {#if r.status === "completed"}
                      <button class="ghost small" onclick={() => openIssue(r)}>
                        flag issue
                      </button>
                      <a class="primary small" href={outputUrl(project.id, r.id)}>download</a>
                    {/if}
                  </span>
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
                {#if liveRenderId === r.id && liveEvents.length > 0}
                  <ul class="live">
                    {#each liveEvents as e, i (i)}
                      <li><span class="muted">{e.at}</span> {e.text}</li>
                    {/each}
                  </ul>
                {/if}
              </li>
            {/each}
          </ul>
        {/if}
      </section>

      <section class="card">
        <h2>Feedback</h2>
        <p class="hint">
          Issues freeze the preview and capture its frame, playback time, render
          settings and diagnostics. Feature requests use the same report shape,
          so both land in the review queue together.
        </p>
        {#if feedbackRows.length === 0}
          <p class="hint">Nothing filed for this project yet.</p>
        {:else}
          <ul class="feedback-list">
            {#each feedbackRows as f (f.id)}
              <li class="feedback-item">
                <div class="feedback-head">
                  <span class="badge {f.kind}">{f.kind === "issue" ? "issue" : "feature"}</span>
                  <strong>{f.title}</strong>
                  <span class="muted">{new Date(f.created_at).toLocaleString()}</span>
                  <select
                    value={f.status}
                    onchange={(e: Event) =>
                      void setFeedbackStatus(f, (e.target as HTMLSelectElement).value as FeedbackStatus)}
                  >
                    <option value="open">open</option>
                    <option value="reviewed">reviewed</option>
                    <option value="planned">planned</option>
                    <option value="declined">declined</option>
                  </select>
                </div>
                <p class="feedback-body">{f.description}</p>
                <div class="feedback-links">
                  <a href={feedbackMarkdownUrl(f.id)} target="_blank">report.md</a>
                  {#if f.screenshot_key}
                    <a href={feedbackScreenshotUrl(f.id)} target="_blank">screenshot</a>
                  {/if}
                  {#if f.render_id}<span class="muted">render {f.render_id.slice(0, 8)}</span>{/if}
                </div>
              </li>
            {/each}
          </ul>
        {/if}
      </section>
    </main>
  </div>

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
{/if}