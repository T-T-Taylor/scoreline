// The bridge to src-tauri's export queue: typed wrappers around the
// commands and the `export://event` channel. Types mirror
// crates/export's serde shapes — keep them in sync.

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** Phase begins/results reported by a running job. */
export type Progress =
  | { TranscribeStarted: null }
  | { Transcribed: { notes: number; score_seconds: number } }
  | { ExtractStarted: null }
  | {
      Extracted: {
        sample_rate: number;
        seconds: number;
        frames: number;
        hop_ms: number;
      };
    }
  | { AlignStarted: null }
  | { Aligned: { confidence: number } }
  | { ComposeStarted: { sheet: boolean } }
  | { Composed: { frames: number; seconds: number; size: [number, number] } };

/** Coarse job state, as `export_status` reports it. */
export type JobStatus =
  | "Queued"
  | "Running"
  | "Completed"
  | "Failed"
  | "Cancelled";

/** How a job ended. */
export type Outcome =
  | { Completed: null }
  | { Failed: string }
  | { Cancelled: null };

/** One `export://event` payload. */
export type ExportEvent =
  | { Started: number }
  | { Progress: [number, Progress] }
  | { Finished: [number, Outcome] };

export function startExport(
  score: string,
  recording: string,
  output: string,
): Promise<number> {
  return invoke("start_export", { score, recording, output });
}

export function cancelExport(id: number): Promise<boolean> {
  return invoke("cancel_export", { id });
}

export function exportStatus(id: number): Promise<JobStatus | null> {
  return invoke("export_status", { id });
}

/** Subscribes to the queue's event stream; returns the unsubscriber. */
export function onExportEvent(
  handler: (event: ExportEvent) => void,
): Promise<UnlistenFn> {
  return listen<ExportEvent>("export://event", (event) => handler(event.payload));
}
