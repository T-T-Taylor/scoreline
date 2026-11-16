//! Dumps the alignment artifacts as files so diagnostics can analyze
//! them instantly instead of re-running the minutes-long DTW per
//! question: the aligned timeline as JSON and every aligned note with
//! its spot (when it has one) as CSV.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example dump_layer -- \
//!     score.pdf recording.mp4 [--cache DIR] [--out PREFIX]
//! ```

use std::collections::HashMap;
use std::path::PathBuf;

use scoreline_alignment::align;
use scoreline_pdf_input::{audiveris_command, transcribe_score, OmrBackend, TranscribeOptions};
use scoreline_sheet::SheetLayer;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage = "usage: dump_layer <score.pdf> <recording.(mp4|mp3|…)> \
                 [--cache DIR] [--out PREFIX]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let recording = args.next().ok_or(usage)?;

    let mut cache: Option<PathBuf> = None;
    let mut out = PathBuf::from("/tmp/opencode/layer");
    let mut omr = OmrBackend::Oemer;
    let rest = args.collect::<Vec<_>>();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(
                    rest.get(index + 1).ok_or("--cache needs a value")?,
                ));
                index += 1;
            }
            "--out" => {
                out = PathBuf::from(rest.get(index + 1).ok_or("--out needs a value")?);
                index += 1;
            }
            "--omr" => {
                omr = match rest.get(index + 1).map(String::as_str) {
                    Some("oemer") => OmrBackend::Oemer,
                    Some("audiveris") => OmrBackend::Audiveris(audiveris_command()),
                    other => {
                        return Err(format!("--omr wants oemer or audiveris, got {other:?}").into())
                    }
                };
                index += 1;
            }
            other => return Err(format!("unknown flag: {other}").into()),
        }
        index += 1;
    }

    let options = TranscribeOptions {
        cache_dir: cache,
        omr,
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    println!("extracting chroma…");
    let chroma = scoreline_audio_features::extract_chroma_file(&recording)?;
    println!("aligning… (the DTW takes a few minutes)");
    let (notes, strip) =
        scoreline_sheet::notes_with_printed_durations(&score, score.staves_per_system)?;
    let aligned = align(&notes, &chroma, Default::default())?;
    let layer = SheetLayer::build_with_strip(&score, &aligned.timeline, strip)?;

    serde_json::to_writer_pretty(
        std::fs::File::create(out.with_extension("timeline.json"))?,
        &aligned.timeline,
    )?;

    // Replicate the layer's note→spot identity map so each CSV row can
    // carry the note's score facts alongside its spot's strip facts.
    let mut spot_index: HashMap<(u64, u8, u16), usize> = HashMap::new();
    for (index, note) in score.notes.iter().enumerate() {
        spot_index.insert((note.start_time.to_bits(), note.pitch, note.track), index);
    }
    let strip = layer.strip();
    let mut rows = String::from(
        "score_start,score_end,audio_start,audio_end,pitch,track,confidence,\
         x,y,half_w,half_h,origin\n",
    );
    let mut matched = 0_usize;
    for note in &aligned.timeline.notes {
        let key = (note.score_start.to_bits(), note.pitch, note.track);
        let spot = spot_index
            .get(&key)
            .and_then(|&index| strip.notes.get(index))
            .and_then(|spot| spot.as_ref());
        match spot {
            Some(spot) if !spot.pixels.is_empty() => {
                matched += 1;
                rows.push_str(&format!(
                    "{:.3},{:.3},{:.3},{:.3},{},{},{:.3},{:.1},{:.1},{:.1},{:.1},{:?}\n",
                    note.score_start,
                    note.score_end,
                    note.audio_start,
                    note.audio_end,
                    note.pitch,
                    note.track,
                    note.confidence,
                    spot.x,
                    spot.y,
                    spot.half_w,
                    spot.half_h,
                    spot.origin,
                ));
            }
            _ => {
                rows.push_str(&format!(
                    "{:.3},{:.3},{:.3},{:.3},{},{},{:.3},,,,,\n",
                    note.score_start,
                    note.score_end,
                    note.audio_start,
                    note.audio_end,
                    note.pitch,
                    note.track,
                    note.confidence,
                ));
            }
        }
    }
    std::fs::write(out.with_extension("notes.csv"), rows)?;

    let mut measures = String::from("measure,band,x0,x1,score_start,score_end\n");
    for box_ in &strip.measures {
        measures.push_str(&format!(
            "{},{},{:.1},{:.1},{:.3},{:.3}\n",
            box_.measure, box_.band, box_.x0, box_.x1, box_.score_start, box_.score_end,
        ));
    }
    std::fs::write(out.with_extension("measures.csv"), measures)?;

    // The *lighting* windows — `audio_start` is the recording onset
    // (or a stranded note's column reading instant), plus every ghost
    // head adopted from the strip. Order of rows is the order the
    // drawing pass evaluates them.
    let mut highlight_rows = String::from("audio_start,audio_end,x,y,track,origin\n");
    for highlight in layer.highlights() {
        highlight_rows.push_str(&format!(
            "{:.3},{:.3},{:.1},{:.1},{},{:?}\n",
            highlight.audio_start,
            highlight.audio_end,
            highlight.spot.x,
            highlight.spot.y,
            highlight.spot.track,
            highlight.spot.origin,
        ));
    }
    std::fs::write(out.with_extension("highlights.csv"), highlight_rows)?;

    let glyph_count: usize = score.pages.iter().map(|page| page.glyphs.len()).sum();
    println!(
        "{} notes ({} with lit spots), {} highlights ({} adopted), {} measure boxes, {} vector glyphs → {}.*",
        aligned.timeline.notes.len(),
        matched,
        layer.highlights().len(),
        layer.highlights().len() - matched,
        strip.measures.len(),
        glyph_count,
        out.display(),
    );
    Ok(())
}
