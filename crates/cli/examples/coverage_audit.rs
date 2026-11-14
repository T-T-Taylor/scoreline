//! Coverage audit: which aligned notes actually light up, and which
//! printed heads never get a highlight at all.
//!
//! For each requested audio window this prints, in audio order:
//!   * every aligned note — score identity, audio window, whether the
//!     strip gave it proven ink (pixels) and thus a highlight;
//!   * every chord (bit-identical audio start) with how many of its
//!     members lit — a miss here is the "one chord member stays dark"
//!     complaint;
//!   * every printed head the strip detected but no note claimed
//!     (unmatched), with the approximate audio moment the playhead
//!     reaches it — these are the candidate ghosts.
//!
//! ```console
//! $ cargo run -p scoreline-cli --release --example coverage_audit -- \
//!     score.pdf recording.mp4 [--cache DIR] [--from SEC --to SEC]
//! ```

use std::collections::HashMap;
use std::path::PathBuf;

use scoreline_audio_features::extract_chroma_file;
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::{SheetLayer, SheetStrip, notes_with_printed_durations};

/// Staff space at a strip x, in px: the band holding `x`'s staves has
/// ten staff-line rows (two staves, five each); one staff spans four
/// spaces from its top line to its bottom line.
fn staff_space_for(strip: &SheetStrip, x: f32) -> f32 {
    let band = strip
        .measures
        .iter()
        .find(|b| x >= b.x0 && x < b.x1)
        .map(|b| b.band)
        .unwrap_or(0);
    strip
        .staff_rows
        .get(band)
        .or_else(|| strip.staff_rows.first())
        .filter(|rows| rows.len() >= 10)
        .map(|rows| (rows[4] - rows[0]) / 4.0)
        .unwrap_or(14.0)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let usage =
        "usage: coverage_audit <score.pdf> <recording> [--cache DIR] [--from SEC --to SEC]";
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or(usage)?;
    let recording = args.next().ok_or(usage)?;

    let mut cache: Option<PathBuf> = None;
    let mut from = 0.0_f64;
    let mut to = f64::INFINITY;
    let mut dumpstrip: Option<PathBuf> = None;
    let rest = args.collect::<Vec<_>>();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--cache" => {
                cache = Some(PathBuf::from(
                    rest.get(i + 1).ok_or("--cache needs a value")?,
                ));
                i += 1;
            }
            "--from" => {
                from = rest.get(i + 1).ok_or("--from needs a value")?.parse()?;
                i += 1;
            }
            "--to" => {
                to = rest.get(i + 1).ok_or("--to needs a value")?.parse()?;
                i += 1;
            }
            "--dumpstrip" => {
                dumpstrip = Some(PathBuf::from(
                    rest.get(i + 1).ok_or("--dumpstrip needs a path")?,
                ));
                i += 1;
            }
            other => return Err(format!("unknown arg: {other}").into()),
        }
        i += 1;
    }

    let options = TranscribeOptions {
        cache_dir: cache,
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    println!("extracting chroma…");
    let chroma = extract_chroma_file(&recording)?;
    println!("aligning… (the DTW takes a couple minutes)");
    let (notes, strip) = notes_with_printed_durations(&score, score.staves_per_system)?;
    let aligned = scoreline_alignment::align(&notes, &chroma, Default::default())?;
    let layer = SheetLayer::build_with_strip(&score, &aligned.timeline, strip)?;
    if let Some(path) = dumpstrip {
        let strip = layer.strip();
        let w = strip.width as usize;
        let h = strip.height as usize;
        let mut png = image::RgbaImage::new(w as u32, h as u32);
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 4;
                png.put_pixel(
                    x as u32,
                    y as u32,
                    image::Rgba([
                        strip.rgba[idx],
                        strip.rgba[idx + 1],
                        strip.rgba[idx + 2],
                        strip.rgba[idx + 3],
                    ]),
                );
            }
        }
        png.save(&path)?;
        println!("strip saved to {}", path.display());
    }

    // (score_start, pitch, track) → sheet row → its spot.
    let mut spot_index: HashMap<(u64, u8, u16), usize> = HashMap::new();
    for (index, note) in score.notes.iter().enumerate() {
        spot_index.insert((note.start_time.to_bits(), note.pitch, note.track), index);
    }
    let strip = layer.strip();

    // Highlights with a lookup by audio start.
    let mut hl_by_start: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, hl) in layer.highlights().iter().enumerate() {
        hl_by_start
            .entry(hl.audio_start.to_bits())
            .or_default()
            .push(index);
    }

    println!(
        "\nAUDIO {:.3}..{:.3} — {} aligned notes, {} highlights, {} printed heads\n",
        from,
        to,
        aligned.timeline.notes.len(),
        layer.highlights().len(),
        strip.heads.len(),
    );

    // Aligned notes in the window, with their lighting status.
    let mut in_window: Vec<&scoreline_core::AlignedNoteEvent> = aligned
        .timeline
        .notes
        .iter()
        .filter(|n| n.audio_start >= from && n.audio_start <= to)
        .collect();
    in_window.sort_by(|a, b| a.audio_start.partial_cmp(&b.audio_start).unwrap());

    let mut lit = 0usize;
    let mut unlit = 0usize;
    println!("aligned notes (score → audio):");
    for note in &in_window {
        let key = (note.score_start.to_bits(), note.pitch, note.track);
        let spot = spot_index
            .get(&key)
            .and_then(|&index| strip.notes.get(index))
            .and_then(|spot| spot.as_ref());
        match spot {
            Some(s) if !s.pixels.is_empty() => {
                lit += 1;
                println!(
                    "  {:.3}s  trk{} pitch {:>3}  audio {:.3}..{:.3}  LIT  {:?} x={:.1} y={:.1} px={}",
                    note.audio_start,
                    note.track,
                    note.pitch,
                    note.audio_start,
                    note.audio_end,
                    s.origin,
                    s.x,
                    s.y,
                    s.pixels.len(),
                );
            }
            _ => {
                unlit += 1;
                let sheet_index = spot_index.get(&key).copied();
                let recap = match spot {
                    None => "no spot at all".to_string(),
                    Some(s) if s.pixels.is_empty() => format!(
                        "prediction-only spot x={:.1} y={:.1} ({:?})",
                        s.x, s.y, s.origin
                    ),
                    Some(s) => format!("spot {:?} x={:.1} y={:.1} px={}", s.origin, s.x, s.y, s.pixels.len()),
                };
                // Does any ink sit near the note's predicted position?
                // A positive count means the head prints there but the
                // passes failed to gather it; zero means the strip has
                // nothing where the note is supposed to be.
                let band_span = strip
                    .staff_rows
                    .iter()
                    .find_map(|rows| rows.first().map(|top| rows[rows.len() - 1] - top))
                    .unwrap_or(80.0);
                let space = band_span / 4.0;
                let (px, py) = spot.map_or((f64::NAN, f64::NAN), |s| (f64::from(s.x), f64::from(s.y)));
                let ink_near = if px.is_finite() {
                    let mut count = 0usize;
                    let half_w = (space * 1.6).ceil() as i64;
                    let half_h = (space * 2.2).ceil() as i64;
                    for dy in -half_h..=half_h {
                        for dx in -half_w..=half_w {
                            let x = (px as i64) + dx;
                            let y = (py as i64) + dy;
                            if x < 0 || y < 0 || x >= strip.width as i64 || y >= strip.height as i64 {
                                continue;
                            }
                            let idx = ((y as u32 * strip.width + x as u32) * 4) as usize;
                            let (r, g, b) = (strip.rgba[idx], strip.rgba[idx + 1], strip.rgba[idx + 2]);
                            if r.min(g).min(b) < 200 {
                                count += 1;
                            }
                        }
                    }
                    count
                } else {
                    0
                };
                // Nearest detected head (matched or not) to the spot.
                let near = strip
                    .heads
                    .iter()
                    .map(|h| (h.cx, h.cy, h.matched))
                    .filter(|(hx, hy, _)| {
                        px.is_finite()
                            && (hx - px as f32).abs() < 90.0
                            && (hy - py as f32).abs() < 30.0
                    })
                    .min_by(|a, b| {
                        let da = (a.0 - px as f32) * (a.0 - px as f32) + (a.1 - py as f32) * (a.1 - py as f32);
                        let db = (b.0 - px as f32) * (b.0 - px as f32) + (b.1 - py as f32) * (b.1 - py as f32);
                        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                    });
                println!(
                    "  {:.3}s  trk{} pitch {:>3}  audio {:.3}..{:.3}  DARK ({recap}) ink_near={ink_near}",
                    note.audio_start,
                    note.track,
                    note.pitch,
                    note.audio_start,
                    note.audio_end,
                );
                if let Some((cx, cy, m)) = near {
                    println!(
                        "      nearest detected head at x={cx:.1} y={cy:.1} matched={m}"
                    );
                }
                // The strip's own passes re-run at the prediction: what
                // would the force gather find there, and does a
                // detection-grade head sit inside the snap window?
                if let Some(s) = spot {
                    let probe_space = sheet_index
                        .and_then(|index| strip.note_space.get(index).copied().flatten())
                        .unwrap_or_else(|| staff_space_for(strip, s.x));
                    let probe = strip.probe_gather(s.x, s.y, probe_space);
                    let shape = probe
                        .force
                        .shape
                        .map(|sh| {
                            format!(
                                "w={:.2} h={:.2} fill={:.2} cf={:.2} pass={}",
                                sh.width_sp, sh.height_sp, sh.fill, sh.centre_fill, sh.passed
                            )
                        })
                        .unwrap_or_else(|| "box/fill reject".to_string());
                    println!(
                        "      probe space={probe_space:.2} force@pred: {} px (shape: {shape})",
                        probe.force.pixels,
                    );
                    match &probe.snap {
                        Some(sn) => println!(
                            "      probe snap@pred: head at x={:.1} y={:.1} dist={:.1}px px={}",
                            sn.cx, sn.cy, sn.dist_px, sn.pixels,
                        ),
                        None => println!("      probe snap@pred: no detection-grade head in window"),
                    }
                    // The raw score metadata behind this aligned note:
                    // which measure and beat placed it on the strip.
                    if let Some(index) = sheet_index {
                        if let Some(note_meta) = score.sheet.get(index) {
                            println!(
                                "      score: page {} measure {} staff {} pos_q {:.2} len_q {:.2}",
                                note_meta.page,
                                note_meta.measure,
                                note_meta.staff,
                                note_meta.position_q,
                                note_meta.measure_len_q,
                            );
                        }
                    }
                    let (px, py) = (s.x, s.y);
                    let chord_index = sheet_index.unwrap_or(usize::MAX);
                    let score_start = score
                        .notes
                        .get(chord_index)
                        .map(|m| m.start_time)
                        .unwrap_or(-1.0);
                    // Chord-mate columns: same onset, ink-claimed spots.
                    let mut shows = Vec::new();
                    for (other, mate) in score.notes.iter().enumerate() {
                        if other == chord_index
                            || (mate.start_time - score_start).abs() > 0.001
                        {
                            continue;
                        }
                        let Some(ospot) = spot_index
                            .get(&(mate.start_time.to_bits(), mate.pitch, mate.track))
                            .and_then(|&o| strip.notes.get(o))
                            .and_then(|s| s.as_ref())
                        else {
                            continue;
                        };
                        if !ospot.pixels.is_empty() {
                            shows.push(format!(
                                "mate trk{} p{}@({:.1},{:.1})",
                                mate.track, mate.pitch, ospot.x, ospot.y
                            ));
                        }
                    }
                    if !shows.is_empty() {
                        println!("      chord mates: {}", shows.join(" "));
                        // Force at each mate's column with this note's row.
                        let mut columns: Vec<f32> = Vec::new();
                        for mate in score.notes.iter() {
                            if (mate.start_time - score_start).abs() > 0.001 {
                                continue;
                            }
                            let Some(ospot) = spot_index
                                .get(&(mate.start_time.to_bits(), mate.pitch, mate.track))
                                .and_then(|&o| strip.notes.get(o))
                                .and_then(|s| s.as_ref())
                            else {
                                continue;
                            };
                            if !ospot.pixels.is_empty()
                                && !columns
                                    .iter()
                                    .any(|&cx| (cx - ospot.x).abs() <= probe_space)
                            {
                                columns.push(ospot.x);
                            }
                        }
                        for cx in columns {
                            let mprobe = strip.probe_gather(cx, py, probe_space);
                            let mshape = mprobe
                                .force
                                .shape
                                .map(|sh| {
                                    format!(
                                        "w={:.2} h={:.2} fill={:.2} cf={:.2} pass={}",
                                        sh.width_sp,
                                        sh.height_sp,
                                        sh.fill,
                                        sh.centre_fill,
                                        sh.passed
                                    )
                                })
                                .unwrap_or_else(|| "box/fill reject".to_string());
                            println!(
                                "      probe force@mate_col {cx:.1}: {} px (shape: {mshape})",
                                mprobe.force.pixels,
                            );
                        }
                    }
                    // Every detected head within reach of the prediction:
                    // is the note's real head among them, and does force
                    // pass at its center?
                    for head in strip
                        .heads
                        .iter()
                        .filter(|h| (h.cx - px).abs() <= probe_space * 5.0 && (h.cy - py).abs() <= probe_space * 4.0)
                    {
                        let hprobe = strip.probe_gather(head.cx, head.cy, probe_space);
                        let hshape = hprobe
                            .force
                            .shape
                            .map(|sh| {
                                format!(
                                    "w={:.2} h={:.2} fill={:.2} cf={:.2} pass={}",
                                    sh.width_sp,
                                    sh.height_sp,
                                    sh.fill,
                                    sh.centre_fill,
                                    sh.passed
                                )
                            })
                            .unwrap_or_else(|| "box/fill reject".to_string());
                        println!(
                            "      head@({:.1},{:.1}) matched={} px={} force: {} px (shape: {hshape})",
                            head.cx,
                            head.cy,
                            head.matched,
                            head.pixels.len(),
                            hprobe.force.pixels,
                        );
                    }
                    // Local grid: does any force pass within ±2 spaces
                    // of the prediction? If yes, that cell is where the
                    // note's own head actually printed.
                    let mut best: Option<(usize, f32, f32, bool)> = None;
                    for dy in -20..=20_i32 {
                        for dx in -20..=20_i32 {
                            let gx = px + dx as f32 * (probe_space * 0.2);
                            let gy = py + dy as f32 * (probe_space * 0.2);
                            let gp = strip.probe_gather(gx, gy, probe_space);
                            let pass = gp.force.shape.is_some_and(|sh| sh.passed);
                            if best.is_none_or(|(n, _, _, _)| gp.force.pixels > n) {
                                best = Some((gp.force.pixels, gx, gy, pass));
                            }
                        }
                    }
                    if let Some((n, gx, gy, pass)) = best {
                        println!(
                            "      grid best: {} px at ({:.1},{:.1}) off=({:+.1},{:+.1})sp pass={}",
                            n,
                            gx,
                            gy,
                            (gx - px) / probe_space,
                            (gy - py) / probe_space,
                            pass
                        );
                    }
                }
            }
        }
    }

    // Chords: same audio start, members split lit/dark.
    let mut chords: Vec<(f64, usize, usize)> = Vec::new();
    let mut chords_of: HashMap<u64, usize> = HashMap::new();
    for note in &in_window {
        let key = note.audio_start.to_bits();
        let dark = spot_index
            .get(&(note.score_start.to_bits(), note.pitch, note.track))
            .and_then(|&index| strip.notes.get(index))
            .and_then(|spot| spot.as_ref())
            .is_none_or(|s| s.pixels.is_empty());
        match chords_of.get(&key) {
            Some(&g) => {
                chords[g].1 += 1;
                if dark {
                    chords[g].2 += 1;
                }
            }
            None => {
                chords_of.insert(key, chords.len());
                chords.push((note.audio_start, 1, usize::from(dark)));
            }
        }
    }
    println!("\nchords (members at one audio instant):");
    for (t, members, dark) in chords {
        let hl_count = hl_by_start.get(&t.to_bits()).map_or(0, Vec::len);
        println!(
            "  {t:8.3}s: {} note(s), {} highlight(s), {} member(s) never light",
            members, hl_count, dark,
        );
    }

    // Unmatched printed heads: approximate arrival from the knot curve,
    // reported only when it lands in the window.
    let knots = layer.scroll_knots();
    let mut ghosts = 0usize;
    println!("\nunmatched printed heads (approx arrival from scroll knots):");
    for head in strip.heads.iter().filter(|h| !h.matched) {
        let t = knots
            .iter()
            .enumerate()
            .find(|(_, k)| k.x >= head.cx)
            .and_then(|(i, _)| {
                if i == 0 {
                    return None;
                }
                let (a, b) = (&knots[i - 1], &knots[i]);
                let span = b.x - a.x;
                if span <= 0.0 {
                    return None;
                }
                let frac = (head.cx - a.x) / span;
                Some(a.time + (b.time - a.time) * f64::from(frac.clamp(0.0, 1.0)))
            })
            .unwrap_or_else(|| knots.last().map_or(0.0, |k| k.time));
        if t >= from && t <= to {
            ghosts += 1;
            println!(
                "  {t:7.3}s  head x={:.1} y={:.1}  (unmatched printed head)",
                head.cx, head.cy,
            );
        }
    }

    println!(
        "\nsummary: {} of {} aligned notes in window light up; {} stay dark; {} unmatched heads arrive here",
        lit,
        lit + unlit,
        unlit,
        ghosts,
    );
    Ok(())
}