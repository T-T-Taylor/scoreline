//! Probes the header-cut chain on one rendered page: detect systems,
//! print each system's first measure box, lead-in walk and header-cut
//! verdict — to see exactly which step fails on books whose measure
//! boxes start at (or after) the printed clef/key header.
//!
//! Usage: cargo run --release -p scoreline-sheet --example header_probe -- \
//!            <page.png> [staves_per_system]
use scoreline_pdf_input::PageImage;
use scoreline_sheet::detect::{detect_systems, header_cut, lead_in_end};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut reader = image::io::Reader::open(&args[1]).unwrap().with_guessed_format().unwrap();
    reader.no_limits();
    let rgba = reader.decode().unwrap().to_rgba8();
    let staves: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2);

    let rgba_view = rgba.clone();
    let page = PageImage {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    };
    let systems = detect_systems(&page, staves);
    println!("{} systems", systems.len());
    for (index, system) in systems.iter().enumerate().take(6) {
        let boxes = system.measure_boxes();
        let first = boxes.first().copied();
        let last = boxes.last().copied();
        let lead = first.map(|(l, r)| lead_in_end(&page, system, l, r));
        let cut = first.and_then(|(l, r)| header_cut(&page, system, l, r));
        println!(
            "system {index}: box_left={:?} lead_in={lead:?} header_cut={cut:?} boxes={} band_top={} band_bottom={} space={}",
            first.map(|b| b.0.round() as u32),
            boxes.len(),
            system.band_top.round(),
            system.band_bottom.round(),
            system.staves[0].space.round(),
        );
        // Save the system's header region for eyeballing.
        let crop_x = 0u32;
        let crop_w = 700u32;
        let y0 = system.band_top.round().max(0.0) as u32;
        let y1 = (system.band_bottom.round() as u32).min(rgba_view.height());
        let mut region = image::RgbaImage::new(crop_w, y1 - y0);
        for y in y0..y1 {
            for x in crop_x..crop_w {
                region.put_pixel(x, y - y0, *rgba_view.get_pixel(x, y));
            }
        }
        region.save(format!("/tmp/opencode/header-sys-{index}.png")).unwrap();
    }
}
