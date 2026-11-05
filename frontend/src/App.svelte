<script lang="ts">
  import {
    cancelExport,
    onExportEvent,
    startExport,
    type ExportEvent,
    type Progress,
  } from "./lib/export";

  // The export form's inputs. Paths for now — a native file dialog
  // comes with the dialog plugin.
  let score = $state("");
  let recording = $state("");
  let output = $state("annotated.mp4");
  let busy = $state(false);

  // The queue's story so far, newest last: one line per event.
  let log = $state<string[]>([]);
  let jobId = $state<number | null>(null);

  function describe(progress: Progress): string {
    if ("TranscribeStarted" in progress) return "transcribing sheet music…";
    if ("Transcribed" in progress)
      return `score: ${progress.Transcribed.notes} notes, ${progress.Transcribed.score_seconds.toFixed(1)}s`;
    if ("ExtractStarted" in progress) return "extracting audio features…";
    if ("Extracted" in progress)
      return `audio: ${progress.Extracted.sample_rate} Hz, ${progress.Extracted.seconds.toFixed(1)}s`;
    if ("AlignStarted" in progress) return "aligning score to recording…";
    if ("Aligned" in progress)
      return `aligned — confidence ${progress.Aligned.confidence.toFixed(2)}`;
    if ("ComposeStarted" in progress)
      return progress.ComposeStarted.sheet
        ? "composing (sheet-scroll band)…"
        : "composing (falling notes)…";
    return `wrote ${progress.Composed.frames} frames, ${progress.Composed.seconds.toFixed(1)}s @ ${progress.Composed.size[0]}×${progress.Composed.size[1]}`;
  }

  onExportEvent((event: ExportEvent) => {
    if ("Started" in event) {
      jobId = event.Started;
      log = [...log, `▶ job ${event.Started} started`];
    } else if ("Progress" in event) {
      log = [...log, `  ${describe(event.Progress[1])}`];
    } else {
      const [id, outcome] = event.Finished;
      const done = "Completed" in outcome
        ? "✓ completed"
        : "Cancelled" in outcome
          ? "✗ cancelled"
          : `✗ failed: ${outcome.Failed}`;
      log = [...log, `${done} (job ${id})`];
      if (id === jobId) busy = false;
    }
  });

  async function submit() {
    if (busy || !score || !recording || !output) return;
    busy = true;
    log = [...log, `— export ${score} + ${recording} → ${output}`];
    try {
      jobId = await startExport(score, recording, output);
    } catch (error) {
      log = [...log, `✗ could not start: ${error}`];
      busy = false;
    }
  }

  async function cancel() {
    if (jobId === null) return;
    await cancelExport(jobId);
  }
</script>

<main>
  <h1>Scoreline</h1>
  <p class="tagline">Sheet-scroll overlays for real recordings.</p>

  <form onsubmit={(event) => { event.preventDefault(); submit(); }}>
    <label>
      <span>Score PDF</span>
      <input placeholder="/path/to/score.pdf" bind:value={score} />
    </label>
    <label>
      <span>Recording</span>
      <input placeholder="/path/to/performance.mp4" bind:value={recording} />
    </label>
    <label>
      <span>Output</span>
      <input bind:value={output} />
    </label>
    <div class="row">
      <button type="submit" disabled={busy || !score || !recording || !output}>
        {busy ? "working…" : "Export"}
      </button>
      <button type="button" disabled={!busy} onclick={cancel}>Cancel</button>
    </div>
  </form>

  <pre class="log">{log.length ? log.join("\n") : "no exports yet"}</pre>
</main>

<style>
  main {
    width: min(640px, 90vw);
    background: var(--paper);
    padding: 2rem 2.5rem;
    border-radius: 12px;
    box-shadow: 0 12px 40px rgb(0 0 0 / 45%);
  }
  h1 {
    font-size: 1.8rem;
    letter-spacing: 0.02em;
  }
  .tagline {
    margin: 0.25rem 0 1.25rem;
    color: #6b6257;
  }
  form {
    display: grid;
    gap: 0.75rem;
  }
  label {
    display: grid;
    gap: 0.2rem;
    font-size: 0.85rem;
    color: #4a443b;
  }
  input {
    font: inherit;
    padding: 0.45rem 0.7rem;
    border: 1px solid #c9c2b4;
    border-radius: 8px;
    background: white;
  }
  input:focus {
    outline: 2px solid var(--accent-mint);
    outline-offset: -1px;
  }
  .row {
    display: flex;
    gap: 0.6rem;
    margin-top: 0.25rem;
  }
  button {
    font: inherit;
    padding: 0.45rem 1.2rem;
    border: 1px solid #c9c2b4;
    border-radius: 8px;
    background: white;
    cursor: pointer;
  }
  button:hover:not(:disabled) {
    border-color: var(--accent-mint);
  }
  button:disabled {
    opacity: 0.45;
    cursor: default;
  }
  .log {
    margin-top: 1.25rem;
    padding: 0.8rem 1rem;
    max-height: 220px;
    overflow-y: auto;
    font-size: 0.8rem;
    line-height: 1.5;
    background: var(--stage);
    color: #c8d5cc;
    border-radius: 8px;
    white-space: pre-wrap;
  }
</style>
