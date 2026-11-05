//! Scoreline's desktop shell: a Tauri window that owns the export
//! queue and bridges it to the Svelte frontend. The commands here are
//! thin — the real pipeline lives in scoreline-export.
//!
//! Bridge surface (from the frontend, via `invoke`):
//! - `start_export(score, recording, output) -> id`
//! - `cancel_export(id) -> bool`
//! - `export_status(id) -> JobStatus`
//!
//! plus one event channel, `export://event`, carrying every queue
//! [`Event`] as JSON.

use std::sync::mpsc::Receiver;

use scoreline_export::queue::{Event, ExportQueue, JobStatus};
use scoreline_export::ExportJob;
use scoreline_pdf_input::{TranscribeOptions, default_cache_dir};
use tauri::{AppHandle, Emitter, State};

/// Submits an export to the queue and returns its id. Progress arrives
/// as `export://event`s; the id drives [`cancel_export`] and
/// [`export_status`]. The OMR cache defaults to the per-user location
/// the CLI uses, so GUI exports warm the same cache.
#[tauri::command]
fn start_export(
    score: String,
    recording: String,
    output: String,
    queue: State<'_, ExportQueue>,
) -> Result<u64, String> {
    let job = ExportJob {
        score: score.into(),
        recording: recording.into(),
        output: output.into(),
        transcribe: TranscribeOptions {
            cache_dir: default_cache_dir(),
            ..TranscribeOptions::default()
        },
        ..ExportJob::default()
    };
    Ok(queue.submit(job))
}

/// Cancels a job: queued jobs never start; running ones stop at their
/// next phase boundary. `false` for unknown or already-finished ids.
#[tauri::command]
fn cancel_export(id: u64, queue: State<'_, ExportQueue>) -> bool {
    queue.cancel(id)
}

/// A job's current coarse status, or `None` for unknown ids.
#[tauri::command]
fn export_status(id: u64, queue: State<'_, ExportQueue>) -> Option<JobStatus> {
    queue.status(id)
}

/// Pipes queue events to the webview, one thread for the queue's
/// lifetime. The channel closes when the queue drops at app exit,
/// ending the loop.
fn forward_events(events: Receiver<Event>, app: AppHandle) {
    while let Ok(event) = events.recv() {
        let _ = app.emit("export://event", event);
    }
}

fn main() {
    let (queue, events) = ExportQueue::new();
    tauri::Builder::default()
        .manage(queue)
        .setup(move |app| {
            let handle = app.handle().clone();
            std::thread::spawn(move || forward_events(events, handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            start_export,
            cancel_export,
            export_status
        ])
        .run(tauri::generate_context!())
        .expect("scoreline gui: error while running tauri app");
}
