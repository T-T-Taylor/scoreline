//! Renders the first pages of a score PDF to PNGs for eyeballing what
//! OMR actually receives (cover pages, scans, staff density).
//!
//! Usage: cargo run --release -p scoreline-pdf-input --example page_dump \
//!            -- <score.pdf> [dpi] [max_pages]
//! Each printed page line also shows the staff gate's verdict — the
//! same check that decides whether the page skips OMR.
use scoreline_pdf_input::{pdf::render_pages, staffs::page_has_staves};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let pdf = PathBuf::from(&args[1]);
    let dpi: u32 = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(100);
    let max_pages: usize = args.get(3).and_then(|a| a.parse().ok()).unwrap_or(2);

    let scratch = PathBuf::from("/tmp/opencode/page-dump");
    std::fs::create_dir_all(&scratch).unwrap();
    let pages = render_pages(&pdf, dpi, &scratch).unwrap();
    println!("{} pages total", pages.len());
    for (index, path) in pages.iter().enumerate().take(max_pages) {
        let verdict = if page_has_staves(path) { "music" } else { "no staves — skips OMR" };
        println!("page {}: {} ({})", index + 1, path.display(), verdict);
    }
}
