//! Transcribes a sheet-music PDF and prints its notes, like `print_notes`
//! does for MIDI files.
//!
//! Requires the pdfium library (`SCORELINE_PDFIUM_LIB` or on the loader
//! path) and the `oemer` command (`pip install oemer`); both fail with a
//! precise message when missing. The first oemer run downloads its model
//! checkpoints, and inference takes minutes per page.
//!
//! ```console
//! $ cargo run -p scoreline-pdf-input --example print_score -- \
//!     path/to/score.pdf
//! 'score.pdf': 3 page(s) → 412 notes over 198.42s
//!  start(s)   end(s)   len   vel   pitch   track
//!     0.000    0.500  0.500   100   C4      0
//!     ...
//! ```

use scoreline_pdf_input::{TranscribeOptions, pdf_to_notes};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pdf_path = std::env::args()
        .nth(1)
        .ok_or("usage: print_score <score.pdf> [dpi]")?;
    let dpi = std::env::args()
        .nth(2)
        .and_then(|dpi| dpi.parse::<u32>().ok())
        .unwrap_or(300);

    let notes = pdf_to_notes(&pdf_path, &TranscribeOptions { dpi, ..TranscribeOptions::default() })?;
    let span = notes
        .iter()
        .map(|note| note.end_time)
        .fold(0.0_f64, f64::max);
    println!(
        "'{pdf_path}': {} notes over {span:.2}s",
        notes.len()
    );
    println!(" start(s)   end(s)   len   vel   pitch   track");
    for note in notes.iter().take(40) {
        println!(
            "  {:>7.3}  {:>7.3}  {:>5.3}  {:>3}   {:<4}    {}",
            note.start_time,
            note.end_time,
            note.duration(),
            note.velocity,
            scoreline_core::pitch_name(note.pitch),
            note.track
        );
    }
    if notes.len() > 40 {
        println!("  … and {} more", notes.len() - 40);
    }

    Ok(())
}
