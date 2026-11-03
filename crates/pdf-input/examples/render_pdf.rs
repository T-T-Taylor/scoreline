//! Renders a PDF's pages to PNGs — the exact images the OMR stage sees.
//!
//! Useful for inspecting OMR input (DPI, margins, staff size) without
//! paying for transcription, and for feeding `oemer` by hand.
//!
//! ```console
//! $ cargo run -p scoreline-pdf-input --example render_pdf -- score.pdf out-dir [--dpi 300]
//! ```

use std::path::Path;

use scoreline_pdf_input::pdf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: render_pdf <score.pdf> <out-dir> [--dpi N]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let dir = args.next().ok_or(usage)?;

    let mut dpi = 300_u32;
    let rest = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--dpi" => {
                dpi = rest
                    .get(index + 1)
                    .ok_or("--dpi needs a value")?
                    .parse()?;
                index += 1; // the flag's value — the loop adds the flag itself
            }
            other => return Err(format!("unknown flag: {other}").into()),
        }
        index += 1;
    }

    std::fs::create_dir_all(&dir)?;
    let images = pdf::render_pages(Path::new(&pdf), dpi, Path::new(&dir))?;
    for image in &images {
        println!("rendered {}", image.display());
    }
    Ok(())
}
