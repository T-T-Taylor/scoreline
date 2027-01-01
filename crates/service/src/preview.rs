//! Live-preview bundles: the aligned timeline plus everything a browser
//! needs to draw the overlay in real time while the recording plays.
//!
//! The server does the expensive shared work once per (score, recording)
//! pair — OMR (already cached by content), chroma extraction, DTW
//! alignment, and sheet-strip layout — and stores a JSON bundle plus two
//! theme-neutral alpha masks ("ink" and "staff lines"), cut into horizontal
//! tiles so a full-book strip hundreds of thousands of pixels wide never
//! has to be decoded as one giant browser image. The browser then
//! recolors, scrolls, highlights, and composites against the `<video>`
//! clock at 60 fps, and the final export applies the same settings on
//! the server.
//!
//! Bundle files are keyed by an FNV-1a hash of the two source assets
//! (ids + storage keys + sizes) and cached under `previews/<key>/` in
//! object storage. Theme/band/style/window are deliberately *not* in the
//! key: changing them never rebuilds the bundle.

use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context};
use base64::Engine as _;
use image::{DynamicImage, ImageFormat, RgbaImage};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use scoreline_audio_features::extract_chroma_file;
use scoreline_export::prepare_alignment_with_options;
use scoreline_pdf_input::{
    default_omr_backend, transcribe_score_variants_with_progress, PageProgress, TranscribeOptions,
};
use scoreline_sheet::{SheetLayer, StripOptions, DEFAULT_BAND, PLAYHEAD_FRACTION};

/// Bumped whenever the bundle's JSON shape changes incompatibly.
/// Bundle schema revision: bumped whenever the bundle's fields change
/// meaning (new QA fields, geometry semantics) so cached bundles from
/// an older build are rebuilt instead of served.
pub const BUNDLE_VERSION: u32 = 75;

/// Width in strip pixels of each preview mask tile PNG. Long full-book
/// strips can be 300k+ pixels wide; slicing them into 4096 px tiles keeps
/// every browser image inside GPU texture limits and lets the editor fetch
/// only the tiles around the playhead.
pub const MASK_TILE_WIDTH: u32 = 4096;

/// One aligned note in audio time — everything the falling-notes layout
/// needs and the sheet view's timing checks use.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewNote {
    pub pitch: u8,
    pub audio_start: f64,
    pub audio_end: f64,
    pub score_start: f64,
    pub score_end: f64,
    pub track: u16,
}

/// One highlightable notehead on the sheet strip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewHighlight {
    pub audio_start: f64,
    pub audio_end: f64,
    /// Notehead center on the strip, strip pixels.
    pub x: f32,
    pub y: f32,
    pub half_w: f32,
    pub half_h: f32,
    pub track: u16,
    /// Which mint produced the light's ink (`HeadInk`, `SnappedInk`,
    /// `ChordInk`, `ProvenInk`, `Ghost`) — triage for lights that sit
    /// on the wrong ink.
    pub origin: String,
    /// Bounding box `[min_x, min_y, width, height]` of the exact ink pixels.
    #[serde(default)]
    pub bbox: [i32; 4],
    /// Base64 bitset of the exact ink pixels inside `bbox` (row-major,
    /// LSB-first within each byte). Replaces the raw `pixels` list that
    /// made a full-book bundle 46 MB of JSON.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mask: String,
    /// Legacy exact ink pixel list (schema 61 and earlier). Empty on new
    /// bundles; still deserialized so old cached bundles remain readable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pixels: Vec<[i32; 2]>,
}

/// Sheet-scroll geometry and mask URLs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SheetPreview {
    pub strip_width: u32,
    pub strip_height: u32,
    /// Width in strip pixels of each mask tile PNG. `ink_mask_url` and
    /// `line_mask_url` are the base URLs; append `tile=<n>` for the
    /// horizontal slice `[n * mask_tile_width, (n + 1) * mask_tile_width)`.
    pub mask_tile_width: u32,
    /// Base URL for the alpha-mask PNG tiles of all non-staff-line ink
    /// (`alpha = ink coverage`).
    pub ink_mask_url: String,
    /// Base URL for the alpha-mask PNG tiles of staff-line rows
    /// (`alpha = ink coverage`).
    pub line_mask_url: String,
    /// Audio time → strip x knots for the scroll map (`[time, x]`).
    pub scroll_knots: Vec<[f64; 2]>,
    pub highlights: Vec<PreviewHighlight>,
    pub playhead_fraction: f32,
    pub default_band: [f32; 4],
    /// The build's lighting audit: does every proven-ink note light at
    /// its onset? Absent on bundles built before this existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa: Option<scoreline_sheet::qa::QaReport>,
}

/// Note-level alignment diagnostics checked before a bundle is built.
/// Raw DTW confidence alone can pass a wrong-piece or excerpt-only
/// alignment on same-key music; these ask whether individual notes
/// actually sound where placed, whether printed onsets land on recorded
/// attacks, and whether each note's pitch class is prominent there.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewAlignmentQa {
    pub confidence: f64,
    pub mean_note_confidence: f64,
    pub median_note_confidence: f64,
    pub weak_note_fraction: f64,
    pub onset_alignment_rate: Option<f64>,
    pub pitch_top3_rate: Option<f64>,
    pub score_span_seconds: f64,
    pub audio_span_seconds: f64,
}

/// Where the recording's performance sits on the printed score when it
/// covers only a contiguous excerpt (schema 42+; bundles are version 46+).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewExcerptInfo {
    pub score_start: f64,
    pub score_end: f64,
    pub notes: usize,
}

/// The complete preview bundle returned by the API and cached on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewBundle {
    pub version: u32,
    pub audio_duration: f64,
    pub sample_rate: u32,
    pub confidence: f64,
    /// First instant that belongs to the recorded performance (after any
    /// spoken introduction). The editor hides the sheet/visualization
    /// until this time and starts the fade-out countdown here.
    pub music_start: f64,
    /// Last instant of the performance before a detected non-music outro
    /// (equals `audio_duration` when there is no spoken/active outro).
    pub music_end: f64,
    pub notes: Vec<PreviewNote>,
    pub sheet: SheetPreview,
    /// Alignment reliability metrics verified at build time. Absent on
    /// bundles built before this existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alignment_qa: Option<PreviewAlignmentQa>,
    /// Present when the recording performs only a contiguous excerpt of
    /// the printed score; the notes/strip cover just that excerpt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<PreviewExcerptInfo>,
}

/// Everything one bundle build produced.
pub struct BuiltPreview {
    pub bundle: PreviewBundle,
    /// PNG alpha-mask tiles for non-line ink, left to right.
    pub ink_tiles: Vec<Vec<u8>>,
    /// PNG alpha-mask tiles for staff-line rows, left to right.
    pub line_tiles: Vec<Vec<u8>>,
}

/// Which stage of a bundle build is running — the UI renders one line
/// of stage text plus a bar from `page`/`pages`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewStage {
    /// OMR is transcribing the score's pages.
    Transcribing,
    /// Chroma extraction, DTW and strip layout are running.
    Aligning,
}

/// Live progress of a bundle build, published by the API for the
/// browser's progress bar while the minutes-long OMR runs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PreviewProgress {
    pub stage: PreviewStage,
    /// 1-based page OMR is working on (equals `pages` while aligning).
    pub page: usize,
    /// Total score pages.
    pub pages: usize,
    /// Seconds of OMR work completed so far.
    pub omr_seconds: f64,
    /// Rough seconds to a finished bundle — `None` until the first
    /// page's OMR has finished, when there's a per-page average to
    /// extrapolate from.
    pub eta_seconds: Option<f64>,
}

/// Rough wall time for chroma extraction + DTW + strip/masks after the
/// last page transcribes. OMR dominates by orders of magnitude, so the
/// constant barely moves the estimate — it mostly keeps the bar from
/// parking at 100% while alignment runs.
const ALIGN_STAGE_SECONDS: f64 = 12.0;

/// Accumulates [`PageProgress`] events into [`PreviewProgress`]
/// snapshots: the ETA is average seconds per finished page × pages
/// left, plus the alignment-tail allowance.
struct ProgressTracker<'a> {
    sink: &'a mut dyn FnMut(PreviewProgress),
    pages: usize,
    pages_done: usize,
    /// Pages whose OMR actually ran (cache hits finish instantly and
    /// would drag the average toward zero).
    real_pages_done: usize,
    omr_seconds: f64,
}

impl<'a> ProgressTracker<'a> {
    fn new(sink: &'a mut dyn FnMut(PreviewProgress)) -> Self {
        Self {
            sink,
            pages: 0,
            pages_done: 0,
            real_pages_done: 0,
            omr_seconds: 0.0,
        }
    }

    fn emit(&mut self, progress: PreviewProgress) {
        (self.sink)(progress);
    }

    fn snapshot(&self, stage: PreviewStage, page: usize) -> PreviewProgress {
        let remaining = self.pages.saturating_sub(self.pages_done);
        let eta_seconds = if self.real_pages_done > 0 {
            Some(
                self.omr_seconds / self.real_pages_done as f64 * remaining as f64
                    + ALIGN_STAGE_SECONDS,
            )
        } else {
            None
        };
        PreviewProgress {
            stage,
            page,
            pages: self.pages,
            omr_seconds: self.omr_seconds,
            eta_seconds,
        }
    }

    fn on_page(&mut self, update: PageProgress) {
        match update {
            PageProgress::Started { page, pages } => {
                self.pages = pages;
                self.emit(self.snapshot(PreviewStage::Transcribing, page + 1));
            }
            PageProgress::Finished {
                page,
                pages,
                seconds,
            } => {
                self.pages = pages;
                self.pages_done += 1;
                self.omr_seconds += seconds;
                if seconds > 0.0 {
                    self.real_pages_done += 1;
                }
                self.emit(self.snapshot(PreviewStage::Transcribing, page + 1));
            }
        }
    }
}

/// Deterministic cache key for one (score, recording) asset pair. Uses
/// the asset ids plus storage keys and sizes so replacing either file is
/// a different bundle. FNV-1a is enough here: the key only names cache
/// files inside a tenant-scoped, validated store.
pub fn preview_cache_key(
    score_id: &str,
    score_storage_key: &str,
    score_size: i64,
    recording_id: &str,
    recording_storage_key: &str,
    recording_size: i64,
) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut absorb = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    absorb(b"scoreline-preview-bundle-v1");
    for part in [
        score_id,
        score_storage_key,
        recording_id,
        recording_storage_key,
    ] {
        absorb(part.as_bytes());
        absorb(&[0]);
    }
    absorb(&score_size.to_le_bytes());
    absorb(&recording_size.to_le_bytes());
    format!("{hash:016x}")
}

/// Coordinates live-preview bundle builds inside the API process: at
/// most one build per (score, recording) cache key (single-flight, so
/// duplicate opens share the work) and at most `max_concurrent` builds
/// running at once (the rest wait, keeping OMR/DTW from exhausting CPU
/// and RAM when several people open previews at once).
pub struct PreviewCoordinator {
    slots: Arc<Semaphore>,
    in_flight: Mutex<HashSet<String>>,
}

impl PreviewCoordinator {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(max_concurrent.max(1))),
            in_flight: Mutex::new(HashSet::new()),
        }
    }

    /// Registers a build for `cache_key`, or returns `None` when one is
    /// already in flight.
    pub fn claim(self: &Arc<Self>, cache_key: &str) -> Option<PreviewClaim> {
        let mut in_flight = self.in_flight.lock().expect("preview in-flight lock");
        if !in_flight.insert(cache_key.to_string()) {
            return None;
        }
        Some(PreviewClaim {
            coordinator: Arc::clone(self),
            cache_key: cache_key.to_string(),
        })
    }

    /// Whether a build for `cache_key` is queued or running.
    pub fn is_in_flight(&self, cache_key: &str) -> bool {
        self.in_flight
            .lock()
            .expect("preview in-flight lock")
            .contains(cache_key)
    }

    /// Waits for one of the bounded build slots.
    pub async fn acquire_slot(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .expect("preview semaphore is never closed")
    }
}

/// Held by a queued/running preview build; dropping it clears the
/// single-flight entry.
pub struct PreviewClaim {
    coordinator: Arc<PreviewCoordinator>,
    cache_key: String,
}

impl Drop for PreviewClaim {
    fn drop(&mut self) {
        if let Ok(mut in_flight) = self.coordinator.in_flight.lock() {
            in_flight.remove(&self.cache_key);
        }
    }
}

/// How long a preview build lease lives without a heartbeat. The build
/// refreshes it every 10 s; a crashed API's lease expires within this
/// window and another replica (or a restarted process) can take over.
pub const PREVIEW_LEASE_SECS: u64 = 45;

/// Claims the cross-process build lease for `cache_key`. Returns `true`
/// when this process inserted a fresh lease or took over an expired one,
/// `false` when another live API replica is already building the pair.
pub async fn try_acquire_lease(
    db: &sqlx::PgPool,
    cache_key: &str,
    owner: &str,
) -> anyhow::Result<bool> {
    let claimed: Option<String> = sqlx::query_scalar(
        "INSERT INTO preview_leases (cache_key, owner, expires_at)
         VALUES ($1, $2, now() + make_interval(secs => $3))
         ON CONFLICT (cache_key) DO UPDATE
           SET owner = EXCLUDED.owner,
               expires_at = EXCLUDED.expires_at,
               created_at = now()
         WHERE preview_leases.expires_at < now()
         RETURNING cache_key",
    )
    .bind(cache_key)
    .bind(owner)
    .bind(PREVIEW_LEASE_SECS as f64)
    .fetch_optional(db)
    .await?;
    Ok(claimed.is_some())
}

/// Extends a lease this process still owns (no-op if lost).
pub async fn refresh_lease(db: &sqlx::PgPool, cache_key: &str, owner: &str) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE preview_leases
            SET expires_at = now() + make_interval(secs => $3)
          WHERE cache_key = $1 AND owner = $2",
    )
    .bind(cache_key)
    .bind(owner)
    .bind(PREVIEW_LEASE_SECS as f64)
    .execute(db)
    .await?;
    Ok(())
}

/// Releases a lease this process owns (best-effort on finish/failure).
pub async fn release_lease(db: &sqlx::PgPool, cache_key: &str, owner: &str) {
    let _ = sqlx::query("DELETE FROM preview_leases WHERE cache_key = $1 AND owner = $2")
        .bind(cache_key)
        .bind(owner)
        .execute(db)
        .await;
}

/// Whether any API replica holds a live build lease for `cache_key`.
pub async fn lease_active(db: &sqlx::PgPool, cache_key: &str) -> anyhow::Result<bool> {
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM preview_leases WHERE cache_key = $1 AND expires_at > now()
         )",
    )
    .bind(cache_key)
    .fetch_one(db)
    .await?;
    Ok(active)
}

/// Sidecar stored next to `bundle.json` so cache hits can verify the
/// bundle's schema version without reading and parsing the whole
/// (tens-of-MB) JSON document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleMeta {
    pub version: u32,
}

/// Runs the shared pipeline once and produces the bundle plus its two
/// PNG masks. Blocking; callers run it on a blocking thread. OMR page
/// progress streams out through `progress` — see [`PreviewProgress`]
/// and the API's `preview-progress` endpoint.
pub fn build_preview_bundle(
    score_path: &Path,
    recording_path: &Path,
    omer_cache_dir: &Path,
    ink_mask_url: String,
    line_mask_url: String,
    allow_unreliable_alignment: bool,
    progress: &mut dyn FnMut(PreviewProgress),
) -> anyhow::Result<BuiltPreview> {
    if let Some(parent) = omer_cache_dir.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating OMR cache parent {}", parent.display()))?;
    }
    // Auto-select the strongest OMR engine available: Audiveris when
    // its launcher is on PATH / `AUDIVERIS_BIN`, oemer otherwise — the
    // same policy the CLI uses.
    let options = TranscribeOptions {
        cache_dir: Some(omer_cache_dir.to_path_buf()),
        omr: default_omr_backend(),
        ..TranscribeOptions::default()
    };
    let mut tracker = ProgressTracker::new(progress);
    let variants = transcribe_score_variants_with_progress(score_path, &options, &mut |update| {
        tracker.on_page(update)
    })
    .context("transcribing the score")?;
    tracker.emit(PreviewProgress {
        stage: PreviewStage::Aligning,
        page: tracker.pages,
        pages: tracker.pages,
        omr_seconds: tracker.omr_seconds,
        eta_seconds: Some(ALIGN_STAGE_SECONDS),
    });
    let strip_options = StripOptions {
        uniform_measures: true,
    };
    if variants.expanded.notes.is_empty() && variants.straight.is_none() {
        bail!("the score transcribed to no notes — is this really sheet music?");
    }
    let chroma = extract_chroma_file(recording_path).context("extracting audio features")?;
    let prepared = prepare_alignment_with_options(
        variants,
        &chroma,
        &strip_options,
        allow_unreliable_alignment,
    )
    .map_err(anyhow::Error::from)
    .context("aligning score to recording")?;
    let score = prepared.score;
    let strip = prepared.strip;
    let aligned = prepared.aligned;
    let excerpt = prepared.excerpt;
    if let Some(excerpt) = excerpt {
        tracing::info!(
            score_start = excerpt.score_start,
            score_end = excerpt.score_end,
            notes = excerpt.notes,
            "recording performs a score excerpt ({:.2}s–{:.2}s, {} notes); notes and strip cropped to it",
            excerpt.score_start,
            excerpt.score_end,
            excerpt.notes
        );
    }
    let confidence = aligned.overall_confidence();
    let quality = aligned.quality(&chroma);
    tracing::info!("alignment QA: {}", quality.summary());
    let layer = SheetLayer::build_with_strip(&score, &aligned.timeline, strip)
        .context("building the sheet layer")?;

    let sheet = layer.strip();
    let (ink_tiles, line_tiles) = build_masks(sheet)?;

    let mut scroll_knots: Vec<[f64; 2]> = layer
        .scroll_knots()
        .iter()
        .map(|knot| [knot.time, f64::from(knot.x)])
        .collect();
    // World-readable as plain arrays; keep sorted by time for the
    // browser's binary search.
    scroll_knots.sort_by(|a, b| a[0].partial_cmp(&b[0]).unwrap_or(std::cmp::Ordering::Equal));
    // A full-book performance yields ~60 knots/s (4+ MB of JSON) even
    // though the curve is nearly linear between notes. Drop knots that
    // stay within a quarter strip pixel of the chord between kept ones.
    scroll_knots = simplify_scroll_knots(&scroll_knots, SCROLL_KNOT_TOLERANCE_PX);

    let highlights = layer
        .highlights()
        .iter()
        .map(|highlight| {
            let (bbox, mask) = encode_highlight_pixels(&highlight.spot.pixels);
            PreviewHighlight {
                audio_start: highlight.audio_start,
                audio_end: highlight.audio_end,
                x: highlight.spot.x,
                y: highlight.spot.y,
                half_w: highlight.spot.half_w,
                half_h: highlight.spot.half_h,
                track: highlight.spot.track,
                origin: highlight.spot.origin.origin_name().to_string(),
                bbox,
                mask,
                pixels: Vec::new(),
            }
        })
        .collect();

    let preview_notes = aligned
        .timeline
        .notes
        .iter()
        .map(|note| PreviewNote {
            pitch: note.pitch,
            audio_start: note.audio_start,
            audio_end: note.audio_end,
            score_start: note.score_start,
            score_end: note.score_end,
            track: note.track,
        })
        .collect();

    let bundle = PreviewBundle {
        version: BUNDLE_VERSION,
        audio_duration: aligned.timeline.audio_duration,
        sample_rate: aligned.timeline.sample_rate,
        confidence,
        music_start: aligned.timeline.music_start,
        music_end: aligned.timeline.music_end,
        notes: preview_notes,
        sheet: SheetPreview {
            strip_width: sheet.width,
            strip_height: sheet.height,
            mask_tile_width: MASK_TILE_WIDTH,
            ink_mask_url,
            line_mask_url,
            scroll_knots,
            highlights,
            playhead_fraction: PLAYHEAD_FRACTION,
            default_band: [
                DEFAULT_BAND.x,
                DEFAULT_BAND.y,
                DEFAULT_BAND.width,
                DEFAULT_BAND.height,
            ],
            qa: Some(layer.qa().clone()),
        },
        alignment_qa: Some(PreviewAlignmentQa {
            confidence: quality.confidence,
            mean_note_confidence: quality.mean_note_confidence,
            median_note_confidence: quality.median_note_confidence,
            weak_note_fraction: quality.weak_note_fraction,
            onset_alignment_rate: quality.onset_alignment_rate,
            pitch_top3_rate: quality.pitch_top3_rate,
            score_span_seconds: quality.score_span_seconds,
            audio_span_seconds: quality.audio_span_seconds,
        }),
        excerpt: excerpt.map(|excerpt| PreviewExcerptInfo {
            score_start: excerpt.score_start,
            score_end: excerpt.score_end,
            notes: excerpt.notes,
        }),
    };
    // The build audits itself: a bundle whose notes do not light says
    // so here, in the build log, before any user ever plays it.
    let qa = layer.qa();
    tracing::info!(
        proven = qa.proven_notes,
        lit = qa.lit_notes,
        repaired = qa.repaired_notes,
        dark = qa.dark_notes.len(),
        coverage = format!("{:.4}", qa.coverage),
        "highlight QA: {} / {} proven-ink notes light at their onset; {} repaired, {} dark",
        qa.lit_notes,
        qa.proven_notes,
        qa.repaired_notes,
        qa.dark_notes.len()
    );
    for dark in qa.dark_notes.iter().take(12) {
        tracing::warn!(
            pitch = dark.pitch,
            audio_time = dark.audio_time,
            score_time = dark.score_time,
            x = dark.x,
            y = dark.y,
            origin = %dark.origin,
            "highlight QA: dark note at onset"
        );
    }
    for attack in qa.unlit_attacks.iter().take(12) {
        tracing::warn!(
            audio_time = attack.audio_time,
            "highlight QA: the recording strikes at {}s but no light comes on \
             near it — the onset was dropped or the light pins to the wrong \
             instant",
            attack.audio_time
        );
    }
    if !qa.shared_heads.is_empty() {
        tracing::warn!(
            count = qa.shared_head_notes,
            "highlight QA: {} distinct notes share a printed notehead — \
             one head is double-lit while another note's own head stays dark \
             or is ghosted",
            qa.shared_head_notes
        );
        for shared in qa.shared_heads.iter().take(8) {
            tracing::warn!(
                first_pitch = shared.first.pitch,
                first_audio = shared.first.audio_time,
                second_pitch = shared.second.pitch,
                second_audio = shared.second.audio_time,
                x = shared.second.x,
                y = shared.second.y,
                "highlight QA: shared head at ({:.1}, {:.1}) between pitch {} at {:.3}s and pitch {} at {:.3}s",
                shared.second.x,
                shared.second.y,
                shared.first.pitch,
                shared.first.audio_time,
                shared.second.pitch,
                shared.second.audio_time
            );
        }
    }
    if qa.overlit_notes > 0 {
        tracing::warn!(
            count = qa.overlit_notes,
            "highlight QA: {} notes stay lit past their own sounding window — \
             the previous chord lingers over the next note",
            qa.overlit_notes
        );
        for sample in qa.overlit_samples.iter().take(8) {
            tracing::warn!(
                pitch = sample.pitch,
                audio_time = sample.audio_time,
                note_end = sample.note_end,
                light_end = sample.light_end,
                "highlight QA: over-lit note at {:.3}s ends {:.3}s but light runs to {:.3}s",
                sample.audio_time,
                sample.note_end,
                sample.light_end
            );
        }
    }
    if qa.inkless_notes > 0 {
        tracing::warn!(
            count = qa.inkless_notes,
            "highlight QA: {} aligned notes carry no proven ink at all — \
             their noteheads were never located, so the coverage audit \
             cannot see them",
            qa.inkless_notes
        );
        for sample in qa.inkless_samples.iter().take(8) {
            tracing::warn!(
                pitch = sample.pitch,
                audio_time = sample.audio_time,
                "highlight QA: inkless note at onset"
            );
        }
    }
    for sliced in qa.sliced_bands.iter().take(24) {
        tracing::warn!(
            band = sliced.band,
            page = sliced.page + 1,
            system = sliced.system,
            "strip QA: band {} (page {}, system {}) cuts through a glyph — ink continues \
             left of its crop on the page, so the band starts mid-glyph and the first \
             note there may print clipped",
            sliced.band,
            sliced.page + 1,
            sliced.system
        );
    }
    if !qa.unaccompanied_audio.is_empty() {
        tracing::warn!(
            count = qa.unaccompanied_audio.len(),
            "highlight QA: {} recording stretches with no light on and none coming on near \
             them — the transcription lacks that material, so the sheet runs through it \
             showing nothing (or the next section early)",
            qa.unaccompanied_audio.len()
        );
        for stretch in qa.unaccompanied_audio.iter().take(8) {
            tracing::warn!(
                start = stretch.start,
                end = stretch.end,
                attacks = stretch.attacks,
                "highlight QA: unaccompanied recording stretch {}-{}s ({} strikes)",
                stretch.start,
                stretch.end,
                stretch.attacks
            );
        }
    }
    if !qa.squished_measures.is_empty() {
        tracing::warn!(
            count = qa.squished_measures.len(),
            "strip QA: {} measures print their noteheads a step smaller than the book's \
             own — the reader sees a squished measure among full-size neighbours",
            qa.squished_measures.len()
        );
        for measure in qa.squished_measures.iter().take(8) {
            tracing::warn!(
                score_start = measure.score_start,
                head_width = measure.head_width,
                book_width = measure.book_width,
                "strip QA: measure at score {} prints heads {}px wide against the book's {}px",
                measure.score_start,
                measure.head_width,
                measure.book_width
            );
        }
    }
    Ok(BuiltPreview {
        bundle,
        ink_tiles,
        line_tiles,
    })
}

/// Maximum x error, in strip pixels, allowed when simplifying the
/// preview's scroll curve. At a typical 578 px strip shown ~100 px tall
/// this is well under a tenth of a screen pixel.
const SCROLL_KNOT_TOLERANCE_PX: f64 = 0.25;

/// Encode exact ink pixels as `[min_x, min_y, width, height]` plus a
/// base64 row-major bitset (LSB first). The bitset is ~100x smaller than
/// the raw coordinate list for a notehead (≈80 bytes vs ≈5 KB).
fn encode_highlight_pixels(pixels: &[(i32, i32)]) -> ([i32; 4], String) {
    if pixels.is_empty() {
        return ([0, 0, 0, 0], String::new());
    }
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for &(x, y) in pixels {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let width = (max_x - min_x + 1) as usize;
    let height = (max_y - min_y + 1) as usize;
    let mut bits = vec![0u8; (width * height).div_ceil(8)];
    for &(x, y) in pixels {
        let index = (y - min_y) as usize * width + (x - min_x) as usize;
        bits[index >> 3] |= 1 << (index & 7);
    }
    (
        [min_x, min_y, width as i32, height as i32],
        base64::engine::general_purpose::STANDARD.encode(bits),
    )
}

/// Drop interior knots whose x stays within `tolerance` px of the chord
/// between the nearest kept knots before and after them. Endpoints are
/// always preserved. Uses an explicit stack so a full-book knot list
/// cannot overflow the call stack.
fn simplify_scroll_knots(knots: &[[f64; 2]], tolerance: f64) -> Vec<[f64; 2]> {
    let n = knots.len();
    if n <= 2 || !(tolerance > 0.0) {
        return knots.to_vec();
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut stack = vec![(0usize, n - 1usize)];
    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        let (t0, x0) = (knots[start][0], knots[start][1]);
        let (t1, x1) = (knots[end][0], knots[end][1]);
        let span = t1 - t0;
        let mut worst = -1.0_f64;
        let mut worst_at = 0usize;
        for (offset, knot) in knots[start + 1..end].iter().enumerate() {
            let predicted = if span <= 0.0 {
                x1
            } else {
                x0 + (x1 - x0) * ((knot[0] - t0) / span)
            };
            let error = (knot[1] - predicted).abs();
            if error > worst {
                worst = error;
                worst_at = start + 1 + offset;
            }
        }
        if worst > tolerance {
            keep[worst_at] = true;
            stack.push((start, worst_at));
            stack.push((worst_at, end));
        }
    }
    knots
        .iter()
        .zip(keep)
        .filter_map(|(knot, keep)| keep.then_some(*knot))
        .collect()
}

/// Splits the strip's ink coverage into two alpha masks: staff-line rows
/// (same ±1 px row band as `SheetLayer`) and everything else. Both keep
/// the antialiased coverage as alpha so the browser can tint them with
/// theme colors. The masks are emitted as horizontal tiles so a full-book
/// strip never becomes one multi-hundred-megapixel PNG.
fn build_masks(
    sheet: &scoreline_sheet::SheetStrip,
) -> anyhow::Result<(Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    let mut line_rows = vec![false; sheet.height as usize];
    for rows in &sheet.staff_rows {
        for &row in rows {
            let centre = row.round() as i64;
            for delta in -1..=1 {
                let row = centre + delta;
                if row >= 0 && (row as usize) < line_rows.len() {
                    line_rows[row as usize] = true;
                }
            }
        }
    }
    build_mask_tiles(
        &sheet.rgba,
        sheet.width,
        sheet.height,
        &line_rows,
        MASK_TILE_WIDTH,
    )
}

fn build_mask_tiles(
    rgba: &[u8],
    width: u32,
    height: u32,
    line_rows: &[bool],
    tile_width: u32,
) -> anyhow::Result<(Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    if width == 0 || height == 0 {
        bail!("sheet strip is empty ({width}x{height})");
    }
    let tile_width = tile_width.max(1);
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| anyhow!("strip dimensions overflow"))?;
    if rgba.len() != expected {
        bail!(
            "strip buffer has {} bytes, expected {expected} for {width}x{height}",
            rgba.len()
        );
    }
    let mut ink_tiles = Vec::new();
    let mut line_tiles = Vec::new();
    let mut x0 = 0u32;
    while x0 < width {
        let x1 = (x0 + tile_width).min(width);
        let tile_w = x1 - x0;
        let tile_pixels = (tile_w as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| anyhow!("strip tile dimensions overflow"))?;
        let mut ink = vec![0u8; tile_pixels * 4];
        let mut lines = vec![0u8; tile_pixels * 4];
        for y in 0..height as usize {
            let is_line = line_rows.get(y).copied().unwrap_or(false);
            let row_base = y * width as usize;
            for x in x0..x1 {
                let source = (row_base + x as usize) * 4;
                let coverage = 1.0
                    - f32::from(rgba[source].min(rgba[source + 1]).min(rgba[source + 2])) / 255.0;
                let alpha = (coverage.clamp(0.0, 1.0) * 255.0).round() as u8;
                if alpha == 0 {
                    continue;
                }
                let local = ((x - x0) as usize + y * tile_w as usize) * 4;
                let target = if is_line { &mut lines } else { &mut ink };
                target[local + 3] = alpha;
            }
        }
        ink_tiles.push(encode_mask_png(tile_w, height, ink)?);
        line_tiles.push(encode_mask_png(tile_w, height, lines)?);
        x0 = x1;
    }
    Ok((ink_tiles, line_tiles))
}

/// Encodes an RGBA buffer (black RGB, coverage in alpha) as a PNG.
fn encode_mask_png(width: u32, height: u32, pixels: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    let image = RgbaImage::from_raw(width, height, pixels)
        .ok_or_else(|| anyhow!("mask buffer does not match {width}x{height}"))?;
    let mut cursor = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image)
        .write_to(&mut cursor, ImageFormat::Png)
        .context("encoding mask PNG")?;
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_coordinator_allows_one_build_per_key() {
        let coordinator = Arc::new(PreviewCoordinator::new(2));
        let claim = coordinator.claim("abc").expect("first claim wins");
        assert!(coordinator.is_in_flight("abc"));
        assert!(coordinator.claim("abc").is_none(), "duplicate is rejected");
        let other = coordinator
            .claim("def")
            .expect("different key is independent");
        assert!(coordinator.is_in_flight("def"));

        drop(claim);
        assert!(!coordinator.is_in_flight("abc"));
        let reclaimed = coordinator
            .claim("abc")
            .expect("key can be rebuilt after drop");
        drop(other);
        drop(reclaimed);
        assert!(!coordinator.is_in_flight("abc"));
        assert!(!coordinator.is_in_flight("def"));
    }

    #[test]
    fn cache_key_is_stable_and_content_sensitive() {
        let key = preview_cache_key("s1", "assets/a.pdf", 10, "r1", "assets/b.mp4", 20);
        assert_eq!(
            key,
            preview_cache_key("s1", "assets/a.pdf", 10, "r1", "assets/b.mp4", 20)
        );
        assert_ne!(
            key,
            preview_cache_key("s1", "assets/a.pdf", 11, "r1", "assets/b.mp4", 20)
        );
        assert_ne!(
            key,
            preview_cache_key("s2", "assets/a.pdf", 10, "r1", "assets/b.mp4", 20)
        );
        assert_eq!(key.len(), 16);
    }

    #[test]
    fn mask_tiles_split_strip_without_losing_pixels() {
        // 10x3 strip, 4 px tiles => widths 4, 4, 2. Row 1 is a staff-line
        // row; other rows are ink. x=2 on row 1 is a staff line; x=3 on
        // row 0 is ink; x=9 on row 2 is ink in the short last tile.
        let width = 10u32;
        let height = 3u32;
        let mut rgba = vec![255u8; (width * height * 4) as usize];
        let mut black = |x: u32, y: u32| {
            let at = ((y * width + x) * 4) as usize;
            rgba[at] = 0;
            rgba[at + 1] = 0;
            rgba[at + 2] = 0;
        };
        black(3, 0);
        black(2, 1);
        black(9, 2);
        let line_rows = [false, true, false];
        let (ink, line) = build_mask_tiles(&rgba, width, height, &line_rows, 4).expect("tiles");
        assert_eq!(ink.len(), 3);
        assert_eq!(line.len(), 3);
        let decode =
            |bytes: &[u8]| -> RgbaImage { image::load_from_memory(bytes).expect("png").to_rgba8() };
        let ink0 = decode(&ink[0]);
        let ink1 = decode(&ink[1]);
        let ink2 = decode(&ink[2]);
        let line0 = decode(&line[0]);
        let line1 = decode(&line[1]);
        let line2 = decode(&line[2]);
        assert_eq!(ink0.dimensions(), (4, 3));
        assert_eq!(ink1.dimensions(), (4, 3));
        assert_eq!(ink2.dimensions(), (2, 3));
        // Ink pixel x=3 at row 0 lands in tile 0 at local x=3; it is not
        // in the line mask.
        assert_eq!(ink0.get_pixel(3, 0)[3], 255);
        assert_eq!(line0.get_pixel(3, 0)[3], 0);
        // Staff-line pixel x=2 at row 1 lands in tile 0 local x=2.
        assert_eq!(line0.get_pixel(2, 1)[3], 255);
        assert_eq!(ink0.get_pixel(2, 1)[3], 0);
        // Last tile (x 8..10) at local x=1 row 2.
        assert_eq!(ink2.get_pixel(1, 2)[3], 255);
        assert_eq!(ink2.get_pixel(0, 0)[3], 0);
        // Nothing on row 2 in tile 1 or on line mask tile 1/2 but the
        // line pixel is only in tile 0.
        assert_eq!(line1.get_pixel(0, 0)[3], 0);
        assert_eq!(line2.get_pixel(1, 2)[3], 0);
        assert_eq!(ink1.get_pixel(0, 0)[3], 0);
    }

    #[test]
    fn highlight_bitset_roundtrips_exact_pixels() {
        let pixels = [(10, 20), (11, 20), (10, 21), (12, 22)];
        let (bbox, mask) = encode_highlight_pixels(&pixels);
        assert_eq!(bbox, [10, 20, 3, 3]);
        let bits = base64::engine::general_purpose::STANDARD
            .decode(mask)
            .expect("base64");
        assert_eq!(bits.len(), 2); // 9 pixels -> 2 bytes
        let mut decoded = Vec::new();
        for (at, bit) in bits[..]
            .iter()
            .flat_map(|byte| (0..8).map(move |shift| (byte >> shift) & 1))
            .enumerate()
        {
            let index = at;
            let x = 10 + (index % 3) as i32;
            let y = 20 + (index / 3) as i32;
            if bit == 1 && index < 9 {
                decoded.push((x, y));
            }
        }
        assert_eq!(decoded, pixels);
        assert_eq!(encode_highlight_pixels(&[]), ([0, 0, 0, 0], String::new()));
    }

    #[test]
    fn scroll_knot_simplification_stays_within_tolerance() {
        let knots: Vec<[f64; 2]> = (0..2000)
            .map(|i| {
                let t = i as f64 * 0.01;
                [t, t * 100.0 + (t * 3.0).sin() * 4.0]
            })
            .collect();
        let simplified = simplify_scroll_knots(&knots, 0.25);
        assert_eq!(simplified.first(), knots.first());
        assert_eq!(simplified.last(), knots.last());
        assert!(simplified.len() < knots.len());
        // Reconstruct the curve and compare every original knot against
        // the simplified chord containing its time.
        for knot in &knots {
            let t = knot[0];
            let upper = simplified
                .partition_point(|candidate| candidate[0] < t)
                .max(1)
                .min(simplified.len() - 1);
            let left = simplified[upper - 1];
            let right = simplified[upper];
            let predicted = if right[0] <= left[0] {
                right[1]
            } else {
                left[1] + (right[1] - left[1]) * ((t - left[0]) / (right[0] - left[0]))
            };
            assert!((knot[1] - predicted).abs() <= 0.25 + 1e-9);
        }
        // Degenerate inputs are returned unchanged.
        assert_eq!(simplify_scroll_knots(&[], 0.25), Vec::<[f64; 2]>::new());
        assert_eq!(simplify_scroll_knots(&knots, 0.0), knots);
    }
}
