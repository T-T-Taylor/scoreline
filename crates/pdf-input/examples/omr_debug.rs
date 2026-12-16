//! OMR debug harness: run the transcription pipeline over a score PDF
//! directly, with deskew on/off, to isolate oemer failures like
//! `max() arg is an empty sequence` without going through the API.
//! Streams per-page progress to stderr as it runs.
//!
//! Usage: cargo run --release -p scoreline-pdf-input --example omr_debug \
//!            -- <score.pdf> [deskew] [cache_dir]
//! (second arg present = deskew on; third arg = optional OMR cache dir)
use scoreline_pdf_input::{
    default_omr_backend, transcribe_score_with_progress, PageProgress, TranscribeOptions,
};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let pdf = PathBuf::from(&args[1]);
    let deskew = args.get(2).map(|a| a == "deskew").unwrap_or(false);
    let cache_dir = args.get(3).map(PathBuf::from);

    let options = TranscribeOptions {
        deskew,
        cache_dir: cache_dir.clone(),
        omr: default_omr_backend(),
        ..Default::default()
    };
    eprintln!(
        "transcribing {:?} (deskew={}, backend={}, cache={:?})",
        pdf.file_name().unwrap_or_default(),
        deskew,
        match options.omr {
            scoreline_pdf_input::OmrBackend::Oemer => "oemer".to_string(),
            scoreline_pdf_input::OmrBackend::Audiveris(ref program) => {
                format!("audiveris ({})", program.display())
            }
        },
        cache_dir
    );
    let result = transcribe_score_with_progress(&pdf, &options, &mut |update| match update {
        PageProgress::Started { page, pages } => {
            eprintln!("page {}/{}: OMR started", page + 1, pages)
        }
        PageProgress::Finished {
            page,
            pages,
            seconds,
        } => {
            if seconds == 0.0 {
                eprintln!("page {}/{}: skipped or cached", page + 1, pages);
            } else {
                eprintln!("page {}/{}: OMR finished in {:.1}s", page + 1, pages, seconds);
            }
        }
    });
    match result {
        Ok(score) => println!("OK: {} notes transcribed", score.notes.len()),
        Err(error) => {
            eprintln!("FAILED: {error:#}");
            std::process::exit(1);
        }
    }
}
