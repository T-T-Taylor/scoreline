//! Temp audit: per-measure lightability, misplacement outliers, and
//! DTW band-edge pinning — the objective map behind "notes get
//! skipped / nonsensical halfway through".
//!
//! Three views over the same pipeline run the export does:
//! 1. Per global measure: notes lightable (proven head ink), permanently
//!    dark (prediction spots), and their real audio window.
//! 2. Misplaced notes: aligned audio far from their measure's own
//!    window (robust median/MAD), i.e. lights that come nonsense-early
//!    or nonsense-late.
//! 3. Band pinning: fraction of the warp path within a few frames of
//!    the Sakoe-Chiba band edge, per audio minute. A path hugging the
//!    edge is the classic progressive-drift signature: the identity-
//!    scaled band no longer contains the true correspondence.

use scoreline_alignment::{AlignmentOptions, align};
use scoreline_audio_features::extract_chroma_file;
use scoreline_pdf_input::{TranscribeOptions, transcribe_score};
use scoreline_sheet::SheetLayer;
use std::collections::HashMap;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let pdf = args.next().ok_or("usage: audit_probe <pdf> <audio> [--cache <dir>]")?;
    let audio_path = args.next().ok_or("missing audio path")?;
    let rest = args.collect::<Vec<_>>();
    let cache = rest
        .iter()
        .position(|arg| arg == "--cache")
        .map(|pos| rest[pos + 1].clone());
    let detail: Option<Vec<u32>> = rest
        .iter()
        .position(|arg| arg == "--detail")
        .map(|pos| {
            rest[pos + 1]
                .split(',')
                .map(|m| m.parse().expect("detail measure id"))
                .collect()
        });

    let options = TranscribeOptions {
        cache_dir: cache.map(std::path::PathBuf::from),
        ..TranscribeOptions::default()
    };
    let score = transcribe_score(&pdf, &options)?;
    let features = extract_chroma_file(&audio_path)?;
    let result = align(&score.notes, &features, AlignmentOptions::default())?;
    let layer = SheetLayer::build(&score, &result.timeline, score.staves_per_system)?;
    let strip = layer.strip();

    // Global measure id per note: page offset + page-local id (the same
    // arithmetic the strip's measure lookup does).
    let mut page_offsets: Vec<u32> = Vec::with_capacity(score.pages.len());
    let mut offset = 0_u32;
    for page in &score.pages {
        page_offsets.push(offset);
        offset += page.measures.len() as u32;
    }
    let global_measure =
        |meta: &scoreline_core::SheetNoteMeta| -> u32 { meta.measure + page_offsets[meta.page as usize] };

    println!(
        "score notes {} | timeline {} | lightable {} | unaligned {}",
        score.notes.len(),
        result.timeline.notes.len(),
        layer.highlighted_notes(),
        score.notes.len() - result.timeline.notes.len(),
    );
    println!(
        "strip: heads matched {} | snapped {} | chord completed {} | self-proved {} | inkless {} | unmatched heads {} | skipped {}",
        strip.heads_matched,
        strip.ink_snapped,
        strip.chord_completed,
        strip.self_proved,
        strip.inkless_notes,
        strip.unmatched_heads,
        strip.skipped_notes,
    );

    let aligned: HashMap<(u64, u8, u16), f64> = result
        .timeline
        .notes
        .iter()
        .map(|n| ((n.score_start.to_bits(), n.pitch, n.track), n.audio_start))
        .collect();

    // ---- detail: per-note rows for requested measures ----
    if let Some(want) = &detail {
        for m in want {
            println!("== measure {} ==", m);
            for (index, meta) in score.sheet.iter().enumerate() {
                if global_measure(meta) != *m {
                    continue;
                }
                let note = &score.notes[index];
                let audio = aligned
                    .get(&(note.start_time.to_bits(), note.pitch, note.track))
                    .map(|v| format!("{:7.3}", v))
                    .unwrap_or_else(|| "      —".into());
                let origin = match strip.notes.get(index) {
                    Some(Some(spot)) => format!("{:?}", spot.origin),
                    _ => "no-spot".into(),
                };
                println!(
                    "  pitch {:3} track {} score {:7.3} audio {}  {}",
                    note.pitch, note.track, note.start_time, audio, origin,
                );
                if let Some(Some(spot)) = strip.notes.get(index) {
                    println!(
                        "        spot x {:7.2} y {:7.2} half {:4.2}x{:4.2} pixels {:5}",
                        spot.x, spot.y, spot.half_w, spot.half_h, spot.pixels.len()
                    );
                }
            }
            for span in &score.measures {
                let lo = m.saturating_sub(2);
                if span.measure >= lo && span.measure <= m + 2 {
                    println!(
                        "    span m{} (page-local) start {:7.3} dur {:5.3}",
                        span.measure, span.start_time, span.duration,
                    );
                }
            }
        }
        return Ok(());
    }

    // ---- view 1: per-measure lightability + audio window ----
    #[derive(Default, Clone)]
    struct Measure {
        notes: usize,
        lit: usize,
        prediction: usize,
        no_spot: usize,
        starts: Vec<f64>,
    }
    const INF: f64 = f64::INFINITY;
    let mut measures: HashMap<u32, Measure> = HashMap::new();
    for (index, meta) in score.sheet.iter().enumerate() {
        let m = measures.entry(global_measure(meta)).or_insert(Measure {
            starts: Vec::new(),
            ..Default::default()
        });
        m.notes += 1;
        match strip.notes.get(index) {
            Some(Some(spot)) if !spot.pixels.is_empty() => m.lit += 1,
            Some(Some(_)) => m.prediction += 1,
            _ => m.no_spot += 1,
        }
        if let Some(&a) = aligned.get(&(
            score.notes[index].start_time.to_bits(),
            score.notes[index].pitch,
            score.notes[index].track,
        )) {
            m.starts.push(a);
        }
    }
    let mut rows: Vec<(u32, Measure)> = measures.into_iter().collect();
    rows.sort_by_key(|(m, _)| *m);
    println!("\nmeasure  notes  light  predict  no-spot  audio-window (s)");
    for (m, v) in &rows {
        let (a0, a1) = match (v.starts.first(), v.starts.last()) {
            (Some(a), Some(b)) => {
                let mut lo = *a;
                let mut hi = *b;
                for &s in &v.starts {
                    lo = lo.min(s);
                    hi = hi.max(s);
                }
                (lo, hi)
            }
            _ => (INF, INF),
        };
        println!(
            "{:7}  {:5}  {:5}  {:7}  {:7}  {}",
            m,
            v.notes,
            v.lit,
            v.prediction,
            v.no_spot,
            if a0.is_finite() {
                format!("{:6.2}..{:.2}", a0, a1)
            } else {
                "unaligned".into()
            },
        );
    }

    // ---- view 2: misplaced notes (robust per-measure window) ----
    println!("\n== misplaced notes (>2.0s from their measure's median audio start) ==");
    let mut outliers: Vec<(u32, u8, f64, f64, f64)> = Vec::new();
    for (m, v) in &rows {
        if v.starts.len() < 4 {
            continue;
        }
        let mut sorted = v.starts.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median = sorted[sorted.len() / 2];
        for &a in &v.starts {
            let dev = (a - median).abs();
            if dev > 2.0 {
                outliers.push((*m, 0, median, a, dev));
            }
        }
    }
    // attach pitches by re-walking score notes
    for (m, _, median, a, dev) in &outliers {
        println!(
            "  measure {:3}  median {:7.2}  aligned {:7.2}  dev {:5.2}s",
            m, median, a, dev
        );
    }
    println!("  total misplaced: {}", outliers.len());

    // ---- view 3: band-edge pinning along the warp path ----
    println!("\n== warp path band-edge dwell, per 20s of audio ==");
    let n = result.timeline.notes.len();
    let _ = n;
    let hop = if result.timeline.score_hop_time > 0.0 {
        result.timeline.score_hop_time
    } else {
        features.total_feature_time() / features.frame_count() as f64
    };
    let score_frames = result
        .timeline
        .score_to_audio
        .len();
    let band = 500.0_f64; // AlignmentOptions::default().band_half_width
    let path = &result.timeline.warp_path;
    // per audio frame: the score frame the path chose (last wins; path
    // is in (score_frame, audio_frame) order but monotone in both)
    let mut chosen: Vec<i64> = vec![-1; features.frames.len()];
    for &(sf, af) in path {
        if af < chosen.len() {
            chosen[af] = sf as i64;
        }
    }
    let mut buckets: HashMap<usize, (usize, usize)> = HashMap::new(); // 20s bucket -> (edge, total)
    for (af, &sf) in chosen.iter().enumerate() {
        if sf < 0 {
            continue;
        }
        let target = af as f64 * (score_frames as f64 - 1.0) / (features.frames.len() as f64 - 1.0);
        let dist = (sf as f64 - target).abs();
        let b = ((af as f64 * hop) / 20.0) as usize;
        let e = buckets.entry(b).or_default();
        e.1 += 1;
        if dist > band - 8.0 {
            e.0 += 1;
        }
    }
    let mut bs: Vec<(usize, (usize, usize))> = buckets.into_iter().collect();
    bs.sort();
    for (b, (edge, total)) in &bs {
        println!(
            "  {:4.0}s..{:6.1}  edge-dwell {:4}/{:4} ({:4.1}%)",
            b * 20,
            (b + 1) * 20,
            edge,
            total,
            100.0 * *edge as f64 / (*total).max(1) as f64
        );
    }

    Ok(())
}
