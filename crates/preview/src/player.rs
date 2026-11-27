//! The preview loop: decode → lay out → paint → present, paced by the
//! playback [`Clock`].
//!
//! Audio position is the master clock: a decoded frame with timestamp
//! *t* is presented once the audio callback has delivered up to *t*
//! (or once the wall clock says so, in silent mode). The [`Presenter`]
//! trait is the seam that keeps everything upstream of it hardware-free:
//! the window implementation lives in [`crate::window`], and headless
//! tests can present into a recorder instead.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use scoreline_audio_features::DecodedAudio;
use scoreline_compositing::overlay_onto;
use scoreline_core::{AlignedTimeline, Color, RenderConfig, StyleType};
use scoreline_pdf_input::TranscribedScore;
use scoreline_render::{falling_quads, RenderError, Renderer, StyleContext};
use scoreline_sheet::{notes_with_printed_durations_with, SheetError, SheetLayer, StripOptions};
use scoreline_video_io::{VideoDecoder, VideoError};

use crate::clock::{resample_at, Clock, SampleRing};
use crate::controls::Controls;
use crate::playback::Playback;
use crate::PreviewError;

/// Destinations the composed frames are shown through — a window in
/// [`crate::window`], a snapshot recorder in tests.
pub trait Presenter {
    fn present(&mut self, rgba: &[u8], size: (u32, u32), time: f64) -> Result<(), PreviewError>;

    /// Presents a frame together with the paper's strip coordinate at
    /// that instant. The default keeps hardware-free presenters (tests,
    /// recorders) unchanged; the window overrides it so a frozen
    /// feedback report can record the exact column.
    fn present_with_paper(
        &mut self,
        rgba: &[u8],
        size: (u32, u32),
        time: f64,
        paper_x: Option<f32>,
    ) -> Result<(), PreviewError> {
        let _ = paper_x;
        self.present(rgba, size, time)
    }
}

/// The alignment's context — one preview run.
#[derive(Debug, Clone)]
pub struct Preview {
    pub video_path: PathBuf,
    /// The score PDF, when the caller knows it — recorded in feedback
    /// reports so an issue can be reproduced from the same input.
    pub score_path: Option<PathBuf>,
    pub timeline: AlignedTimeline,
    pub config: RenderConfig,
    /// The sheet-scroll layer for `StyleType::Horizontal` runs — same
    /// contract as [`scoreline_compositing::ComposeParams::sheet`]:
    /// required when the style is `Horizontal`, ignored otherwise.
    pub sheet: Option<SheetLayer>,
    /// Which [`StripOptions::uniform_measures`] the sheet layer above
    /// was built with — the panel's uniform-measures checkbox starts
    /// here, and flipping it rebuilds the layer.
    pub uniform_measures: bool,
    /// The transcribed score, kept so the panel can rebuild the strip
    /// when the uniform-measures toggle flips (a seconds-long rebuild,
    /// shared via `Arc` because a full score carries its page images).
    /// `None` freezes the layer — headless runs don't get a panel.
    pub score: Option<Arc<TranscribedScore>>,
    /// The live panel knobs. [`crate::window::play`] installs one and
    /// holds the twin; `None` keeps `config` fixed — headless runs and
    /// tests.
    pub controls: Option<Controls>,
    /// Pause/resume switch shared with the window and audio callback.
    /// Defaults to running; headless runs never flip it.
    pub playback: Playback,
}

/// How much audio the feeder keeps between the play position and the
/// write cursor, in seconds of device samples. Enough slack to survive
/// scheduler hiccups, little enough to start fast.
const FEEDER_KEEP_AHEAD_SECONDS: f64 = 0.2;
/// Seconds of audio pre-buffered before the first video frame is
/// presented, so the opening isn't played over a cold ring.
const PREBUFFER_SECONDS: f64 = 0.1;
/// Batches the feeder resamples per poll — small enough to track the
/// play position closely, large enough not to thrash the ring on
/// single-sample work.
const FEEDER_BATCH: usize = 512;
/// The silent fallback's virtual sample rate: the wall-clock ticker
/// advances this many "samples" per second, so [`Clock::now`] stays a
/// plain division in both modes.
const SILENT_TICK_RATE: f64 = 1000.0;
/// The ring is sized before the device's rate is known, so it's built
/// to hold a quarter second at a generous ceiling of real device rates
/// — oversized is merely sunk memory (~200 KiB).
const RING_CAPACITY: usize = (0.25 * 96_000.0) as usize;

/// Runs the preview against `presenter`, blocking until the video ends.
///
/// Takes the [`Preview`] by value: the sheet layer is consumed, and —
/// when `preview.controls` is live — replaced on the fly when the panel
/// flips uniform measures.
///
/// Audio comes from `video_path`'s own track (any codec [`dec`] already
/// handles), played through the output device with each channel fed the
/// same mono sample. Without an audio device the same loop runs on the
/// wall clock, silently.
///
/// [`dec`]: scoreline_audio_features::decode_file
pub fn run(preview: Preview, presenter: &mut impl Presenter) -> Result<(), PreviewError> {
    let decoded = scoreline_audio_features::decode_file(&preview.video_path)
        .map_err(|error| PreviewError::AudioDecode(error.to_string()))?;

    let ring = Arc::new(SampleRing::new(RING_CAPACITY));
    let playback = preview.playback.clone();
    let audio_out =
        match crate::audio::open(Arc::clone(&ring), decoded.sample_rate, playback.clone()) {
            Ok(out) => Some(out),
            Err(PreviewError::NoAudio(reason)) => {
                eprintln!("[preview] {reason}");
                None
            }
            Err(other) => return Err(other),
        };

    // The device's clock, or — silently — a virtual 1 kHz wall clock the
    // ticker advances in place of a device callback.
    let clock = match &audio_out {
        Some(audio) => audio.clock(),
        None => {
            let clock = Arc::new(Clock::new(SILENT_TICK_RATE));
            spawn_silent_ticker(Arc::clone(&clock), playback.clone());
            clock
        }
    };

    // The feeder owns the decoded audio; nothing downstream needs it.
    let feeder_done = match &audio_out {
        Some(_) => {
            let done = Arc::new(AtomicBool::new(false));
            spawn_feeder(
                decoded,
                Arc::clone(&ring),
                Arc::clone(&clock),
                Arc::clone(&done),
            );
            Some(done)
        }
        None => {
            drop(decoded);
            None
        }
    };

    // Pre-buffer before the very first frame so the opening doesn't
    // play over a cold ring. The feeder's own exhaustion (a short
    // recording) also unblocks — those rings never fill.
    if let (Some(done), Some(audio)) = (&feeder_done, &audio_out) {
        let target = (audio.device_rate() as f64 * PREBUFFER_SECONDS) as u64;
        while !done.load(Ordering::Relaxed) && ring.available() < target {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    // Style decides the paint path, exactly as compositing does: the
    // sheet band draws on the CPU (no adapter needed), falling paints
    // on the GPU. The renderer is created before the decoder so a
    // missing adapter fails before any decode work. The sheet layer is
    // moved out and owned here so the panel can swap in a rebuilt one
    // mid-play.
    let mut sheet = match preview.config.style {
        StyleType::Horizontal => Some(match preview.sheet {
            Some(sheet) => sheet,
            None => {
                return Err(PreviewError::Compose(
                    "style `horizontal` needs Preview::sheet — build one with SheetLayer::build"
                        .into(),
                ));
            }
        }),
        _ => None,
    };
    let renderer = if sheet.is_none() {
        Some(Renderer::new().map_err(render_error)?)
    } else {
        None
    };
    let mut decoder = VideoDecoder::open(&preview.video_path).map_err(video_error)?;
    let (width, height) = decoder.dimensions();

    // Live knobs: the generation the sheet layer was last built for,
    // and the uniform setting it was built with — both seeded before
    // the first frame. Per frame a fresh snapshot replaces the draw
    // config; a uniform-measures flip is the one expensive apply, it
    // re-lays the whole strip.
    let mut applied_generation = preview.controls.as_ref().map_or(0, Controls::generation);
    let mut applied_uniform = preview.uniform_measures;

    for decoded_frame in decoder.by_ref() {
        let frame = decoded_frame.map_err(video_error)?;
        wait_while_paused(&playback);
        wait_until(&clock, frame.time);

        let mut config = preview.config.clone();
        if let Some(state) = preview.controls.as_ref().map(Controls::snapshot) {
            if state.generation != applied_generation {
                if state.uniform_measures != applied_uniform {
                    let score = preview.score.as_ref().ok_or_else(|| {
                        PreviewError::Compose(
                            "uniform measures toggled but Preview::score is missing — can't \
                             rebuild the strip"
                                .into(),
                        )
                    })?;
                    sheet = Some(rebuild_sheet(
                        score,
                        &preview.timeline,
                        state.uniform_measures,
                    )?);
                    applied_uniform = state.uniform_measures;
                }
                applied_generation = state.generation;
            }
            if sheet.is_some() {
                config = state.render_config();
            }
        }

        let mut base = frame.pixels;
        if let Some(sheet) = &sheet {
            sheet.draw(
                &mut base,
                (width, height),
                config.position,
                frame.time,
                &config,
            );
        } else {
            let context = StyleContext {
                timeline: &preview.timeline,
                config: &config,
                canvas: (width as f32, height as f32),
                now: frame.time,
            };
            let quads = falling_quads(&context);
            let overlay = renderer
                .as_ref()
                .expect("falling style implies a renderer")
                .paint_rgba(Color::TRANSPARENT, &quads, (width, height))
                .map_err(render_error)?;
            overlay_onto(&mut base, &overlay.pixels).map_err(|error| {
                PreviewError::Compose(format!("compositing frame at {:.2}s: {error}", frame.time))
            })?;
        }
        let paper_x = sheet.as_ref().map(|sheet| sheet.scroll_x_at(frame.time));
        presenter.present_with_paper(&base, (width, height), frame.time, paper_x)?;
    }

    Ok(())
}

/// Re-lays the strip with `uniform_measures` and rebuilds the sheet
/// layer from the kept score — the panel's uniform-measures toggle.
/// The alignment stays: the timeline was computed once, and the spot
/// mapping inside the layer follows the strip's warped geometry.
fn rebuild_sheet(
    score: &TranscribedScore,
    timeline: &AlignedTimeline,
    uniform_measures: bool,
) -> Result<SheetLayer, PreviewError> {
    let options = StripOptions { uniform_measures };
    let (_, strip) = notes_with_printed_durations_with(score, score.staves_per_system, &options)
        .map_err(sheet_error)?;
    SheetLayer::build_with_strip(score, timeline, strip).map_err(sheet_error)
}

fn sheet_error(error: SheetError) -> PreviewError {
    PreviewError::Compose(format!("rebuilding the sheet band: {error}"))
}

/// Opens the device — success or the silent fallback, which is
/// `Err(NoAudio)`'s meaning in this pipeline, not a hard failure.
fn spawn_silent_ticker(clock: Arc<Clock>, playback: Playback) {
    std::thread::Builder::new()
        .name("scoreline-preview-silent-tick".into())
        .spawn(move || loop {
            // 50 ms beats → advance 50 "samples" at the 1 kHz rate.
            std::thread::sleep(Duration::from_millis(50));
            if !playback.is_paused() {
                clock.advance(50);
            }
        })
        .expect("spawning the silent ticker thread");
}

/// Blocks while the reviewer has the preview frozen. The audio clock
/// is frozen too, so this is the only place that needs to wait; the
/// window keeps redrawing the last frame meanwhile.
fn wait_while_paused(playback: &Playback) {
    while playback.is_paused() {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The ring's supply thread: keeps [`FEEDER_KEEP_AHEAD_SECONDS`] of
/// resampled media between the play position and the write cursor,
/// pushing exactly the device slots it owns — slot numbers come from
/// `ring.written()`, so producer indexing and the clock's counting can
/// never disagree.
fn spawn_feeder(
    decoded: DecodedAudio,
    ring: Arc<SampleRing>,
    clock: Arc<Clock>,
    done: Arc<AtomicBool>,
) {
    std::thread::Builder::new()
        .name("scoreline-preview-feeder".into())
        .spawn(move || {
            let media_rate = decoded.sample_rate as f64;
            let device_rate = clock.rate();
            // Every media sample, mapped onto the device grid once.
            let total_device_samples =
                ((decoded.samples.len() as f64) * device_rate / media_rate).ceil() as u64;
            let keep_ahead_samples = (device_rate * FEEDER_KEEP_AHEAD_SECONDS) as u64;

            loop {
                let next = ring.written();
                if next >= total_device_samples {
                    break;
                }
                if next >= clock.played().saturating_add(keep_ahead_samples) {
                    // Enough buffered — the callback needs to catch up.
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                let batch_end = (next + FEEDER_BATCH as u64).min(total_device_samples);
                let batch: Vec<f32> = (next..batch_end)
                    .map(|index| resample_at(&decoded.samples, media_rate, device_rate, index))
                    .collect();
                // A full ring takes what fits; un-pushed indices are
                // simply retried on the next round (recomputed from
                // `written()` — nothing is ever lost or duplicated).
                ring.push(&batch);
                std::thread::yield_now();
            }
            done.store(true, Ordering::Release);
        })
        .expect("spawning the feeder thread");
}

/// Sleeps until the clock reaches `target` — the frame-pacing beat.
/// One-millisecond sleeps give a 30 fps frame ~33× scheduling slack.
pub fn wait_until(clock: &Clock, target: f64) {
    while clock.now() < target {
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn render_error(error: RenderError) -> PreviewError {
    match error {
        RenderError::NoAdapter(_) => PreviewError::NoAdapter,
        other => PreviewError::Render(other.to_string()),
    }
}

fn video_error(error: VideoError) -> PreviewError {
    PreviewError::Video(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_until_returns_immediately_for_elapsed_time() {
        let clock = Clock::new(1000.0);
        clock.advance(2000);
        let started = std::time::Instant::now();
        wait_until(&clock, 1.0);
        assert!(
            started.elapsed().as_secs_f64() < 0.1,
            "past time must not block"
        );
    }
}
