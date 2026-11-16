//! Dump every text glyph on a PDF page with its font, unicode and ink
//! bounds — the born-digital fast path: notation fonts (Maestro, Sonata,
//! Bravura, Opus) place each notehead at a known point, so a vector PDF
//! does not need raster head detection at all.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example probe_glyphs -- \
//!     score.pdf [--page N] [--font Maestro]
//! ```

use pdfium_render::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: probe_glyphs <pdf> [--page N] [--font S]")?;
    let rest: Vec<String> = args.collect();
    let mut page_index = 0usize;
    let mut font_filter: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--page" => {
                page_index = rest[i + 1].parse::<usize>()? - 1;
                i += 2;
            }
            "--font" => {
                font_filter = Some(rest[i + 1].clone());
                i += 2;
            }
            other => return Err(format!("unknown arg: {other}").into()),
        }
    }

    let lib = std::env::var("SCORELINE_PDFIUM_LIB")
        .unwrap_or_else(|_| format!("{}/testdata/lib/libpdfium.so", env!("CARGO_MANIFEST_DIR")));
    let pdfium = Pdfium::new(Pdfium::bind_to_library(&lib)?);
    let document = pdfium.load_pdf_from_file(&path, None)?;
    let page = document.pages().get(page_index as u16)?;
    let text = page.text()?;

    println!("# glyphs: unicode font size origin_x origin_y tight x0,y0,x1,y1");
    let mut rows = Vec::new();
    for ch in text.chars().iter() {
        let name = ch.font_name();
        if let Some(filter) = &font_filter {
            if !name.contains(filter) {
                continue;
            }
        }
        let (ox, oy) = ch.origin().map(|(x, y)| (x.value, y.value))?;
        let b = ch.tight_bounds()?;
        let (x0, y0, x1, y1) = (
            b.left().value,
            b.top().value,
            b.right().value,
            b.bottom().value,
        );
        let c = ch.unicode_char().unwrap_or('\u{fffd}');
        rows.push((
            c as u32,
            name,
            ch.scaled_font_size().value,
            ox,
            oy,
            x0,
            y0,
            x1,
            y1,
        ));
    }
    rows.sort_by(|a, b| a.6.partial_cmp(&b.6).unwrap_or(std::cmp::Ordering::Equal));
    for (u, name, size, ox, oy, x0, y0, x1, y1) in rows {
        let ch = char::from_u32(u).unwrap_or('?');
        println!(
            "U+{u:04X} {:?} {name:28} {size:5.2} {ox:8.2} {oy:8.2}  {x0:8.2},{y0:8.2},{x1:8.2},{y1:8.2}",
            ch
        );
    }
    Ok(())
}
