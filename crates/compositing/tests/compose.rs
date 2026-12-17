//! End-to-end compose tests: synthetic clip round-trip + the real
//! performance video.
//!
//! GPU-dependent paths skip gracefully on machines without a wgpu adapter
//! (`Render(NoAdapter)`), and the Winter tests skip when the gitignored
//! fixture is absent — the same conventions as `crates/render` and
//! `crates/video-io`.

use std::path::{Path, PathBuf};

use scoreline_compositing::{ComposeParams, CompositingError, compose_video};
use scoreline_core::{AlignedNoteEvent, AlignedTimeline, Color, Theme};
use scoreline_render::RenderError;
use scoreline_video_io::{
    VideoDecoder, VideoEncoder, VideoEncoderOptions, VideoFrame,
    probe::{self},
};

const WINTER_TESTDATA: &str = "testdata/Winter 1.mp4";

/// Anchors the gitignored fixture at the workspace root — cargo runs
/// test binaries with the *package* dir as CWD, so a plain relative path
/// would silently skip forever.
fn winter_path() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("manifest dir sits two levels under the workspace root");
    let winter = root.join(WINTER_TESTDATA);
    if winter.exists() {
        Some(winter)
    } else {
        eprintln!(
            "skipping: {} not present (gitignored test fixture)",
            winter.display()
        );
        None
    }
}

/// Authored straight-alpha color as the bytes a lossless pipeline would
/// store (the renderer maps sRGB floats 1:1 onto bytes).
fn bytes_of(color: Color) -> [u8; 4] {
    [
        (color.r * 255.0).round() as u8,
        (color.g * 255.0).round() as u8,
        (color.b * 255.0).round() as u8,
        (color.a * 255.0).round() as u8,
    ]
}

/// Asserts one decoded pixel is within `tol` per channel of `expected`.
fn assert_pixel_close(
    frame: &VideoFrame,
    x: u32,
    y: u32,
    expected: [u8; 4],
    tol: i32,
    what: &str,
) {
    let stride = frame.width as usize * 4;
    let offset = y as usize * stride + x as usize * 4;
    let got = &frame.pixels[offset..offset + 4];
    for (channel, (&g, &w)) in got.iter().zip(expected.iter()).enumerate() {
        assert!(
            (i32::from(g) - i32::from(w)).abs() <= tol,
            "{what}: channel {channel} at ({x},{y}) = {got:?}, want ~{expected:?}"
        );
    }
}

fn note(pitch: u8, start: f64, end: f64, track: u16) -> AlignedNoteEvent {
    AlignedNoteEvent {
        pitch,
        audio_start: start,
        audio_end: end,
        score_start: start,
        score_end: end,
        velocity: 100,
        track,
        confidence: 1.0,
    }
}

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("scoreline-compose-{}-{name}.mp4", std::process::id()))
}

/// A tiny synthetic source clip: 192×108, 10 fps, 8 frames (0.0–0.7 s) of
/// a flat dark blue video, no audio track at all.
///
/// Geometry notes baked into the assertions below (Falling style, default
/// theme/config, full-canvas region): strike line at y = 0.85 × 108 =
/// 91.8; 27 px per second; pitch width 192/88 ≈ 2.18 px so pitches
/// 60–67 paint columns 86–101 contiguously — chroma-safe 2×2 blocks for
/// H.264's 4:2:0 subsampling.
fn build_synthetic_clip(path: &Path) {
    let options = VideoEncoderOptions {
        preset: Some("veryfast".to_string()),
        crf: Some(20),
        fps: Some(10.0),
        ..VideoEncoderOptions::default()
    };
    let mut encoder = VideoEncoder::create(path, (192, 108), options).expect("create clip");
    for index in 0..8u64 {
        let mut rgba = vec![0u8; 192 * 108 * 4];
        for pixel in rgba.as_chunks_mut::<4>().0 {
            *pixel = [20, 50, 90, 255];
        }
        encoder.write_frame(&rgba, index as f64 / 10.0).expect("clip frame");
    }
    encoder.finish().expect("clip finish");
}

/// Runs `compose_video` but turns a missing GPU adapter into a clean skip.
fn compose_or_skip(
    source: &Path,
    output: &Path,
    timeline: &AlignedTimeline,
    params: ComposeParams,
) -> Result<scoreline_compositing::ComposeStats, CompositingError> {
    match compose_video(source, output, timeline, params) {
        Err(CompositingError::Render(RenderError::NoAdapter(reason))) => {
            eprintln!("skipping: no GPU adapter ({reason})");
            Err(CompositingError::Render(RenderError::NoAdapter(reason)))
        }
        other => other,
    }
}

#[test]
fn synthetic_clip_composes_notes_over_video_without_audio() {
    let theme = Theme::default();
    let mint_color = theme.track_color(0);
    let mint = bytes_of(mint_color);
    let white = bytes_of(theme.active_color);
    let grid = bytes_of(theme.grid_color);

    let clip = temp_path("clip");
    let composed = temp_path("composed");
    build_synthetic_clip(&clip);

    // One chord (pitches 60–67, track 0 → mint) struck at 0.3 s, held to
    // 1.0 s — sounding at t = 0.5, falling at every frame.
    let timeline = AlignedTimeline::new(
        (60..=67).map(|pitch| note(pitch, 0.3, 1.0, 0)).collect(),
        10.0,
        44_100,
        vec![],
    );

    let stats = match compose_or_skip(
        &clip,
        &composed,
        &timeline,
        ComposeParams::default(),
    ) {
        Ok(stats) => stats,
        Err(CompositingError::Render(RenderError::NoAdapter(_))) => return,
        Err(error) => panic!("compose failed: {error}"),
    };

    assert_eq!(stats.size, (192, 108));
    // NOTE on counts: this machine's distro libav (FFmpeg 9.0.2, libavcodec
    // 63) never emits the final frame of an H.264 stream when decoding —
    // verified with stock libav C APIs on files produced by two independent
    // encoders (ours and a reference C muxer), across thread and low-delay
    // decoder configs. The file itself holds every sample; other players
    // show them all. So the 8-sample source decodes to 7 frames here, while
    // other libav builds decode all 8. The ranges accept both; the loss is
    // trailing, so the index-based pixel checks below are stable either way.
    assert!(
        (7..=8).contains(&stats.frames_written),
        "every decodable source frame composed, got {}",
        stats.frames_written
    );
    assert!(
        (0.55..=0.75).contains(&stats.seconds),
        "span {:?}",
        stats.seconds
    );

    // The output re-opens cleanly — same layout, still silent (the source
    // had no audio, and silent passthrough must not invent one).
    let info = probe::probe(&composed).expect("probe composed");
    let video = info.video().expect("video stream");
    assert_eq!((video.width, video.height), (192, 108));
    // Nominal 10 fps; the muxer derives the stream's average frame rate
    // from sample count over duration, which shifts slightly under the
    // trailing-frame quirk noted above — hence the wide band.
    assert!(
        (8.0..=12.5).contains(&video.fps),
        "fps carried over, got {}",
        video.fps
    );
    assert!(info.audio().is_none(), "silent source must stay silent");

    // Re-decode and check the pixels landed where Falling geometry says.
    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let mut frames = Vec::new();
    for frame in decoder.by_ref() {
        frames.push(frame.expect("composed frame"));
    }
    // The composed file holds every frame compose_video wrote; re-decoding
    // loses at most the trailing one (see the decoder note above).
    assert!(
        (frames.len() as u64) <= stats.frames_written
            && (frames.len() as u64) + 1 >= stats.frames_written,
        "re-decoded {} of {} composed frames",
        frames.len(),
        stats.frames_written
    );

    // Sounding bodies glow 0.35 toward the active color (see layout.rs).
    let glow = bytes_of(Color {
        r: 0.65 * mint_color.r + 0.35 * theme.active_color.r,
        g: 0.65 * mint_color.g + 0.35 * theme.active_color.g,
        b: 0.65 * mint_color.b + 0.35 * theme.active_color.b,
        a: 1.0,
    });

    // t = 0.5 → frame 5: the chord is sounding — glowing mint body above
    // the line (spans y 78.3–91.8), white tip below it (91.8–97.2), the
    // grid strike line (rows ~90–92) elsewhere, corner untouched. Check
    // rows sit a couple of pixels inside each quad so H.264's deblocking
    // smear at quad edges can't flip the result.
    let sounding = &frames[5];
    assert!((sounding.time - 0.5).abs() < 1e-6);
    assert_pixel_close(sounding, 5, 5, [20, 50, 90, 255], 12, "corner stays video");
    assert_pixel_close(sounding, 30, 91, grid, 12, "strike line");
    assert_pixel_close(sounding, 88, 85, glow, 12, "sounding chord body");
    assert_pixel_close(sounding, 88, 94, white, 12, "sounding tip");

    // t = 0.1 → frame 1: the chord is still future — plain (unglowing)
    // mint body spanning y 67.5–86.4; row 76 is mid-quad.
    let falling = &frames[1];
    assert!((falling.time - 0.1).abs() < 1e-6);
    assert_pixel_close(falling, 88, 76, mint, 12, "future chord body");

    drop(decoder);
    let _ = std::fs::remove_file(&clip);
    let _ = std::fs::remove_file(&composed);
}

#[test]
fn time_window_bounds_the_composition() {
    let clip = temp_path("window-clip");
    let composed = temp_path("window-composed");
    build_synthetic_clip(&clip);

    let timeline = AlignedTimeline::new(
        (60..=67).map(|pitch| note(pitch, 0.3, 1.0, 0)).collect(),
        10.0,
        44_100,
        vec![],
    );
    let params = ComposeParams {
        window: Some((0.25, 0.55)),
        ..ComposeParams::default()
    };

    let stats = match compose_or_skip(&clip, &composed, &timeline, params) {
        Ok(stats) => stats,
        Err(CompositingError::Render(RenderError::NoAdapter(_))) => return,
        Err(error) => panic!("compose failed: {error}"),
    };

    // Frames at 0.3, 0.4, 0.5 only — 0.0/0.1/0.2 are before the window,
    // 0.6/0.7 past it.
    assert_eq!(stats.frames_written, 3);
    assert!((stats.seconds - 0.2).abs() < 1e-6, "span {:?}", stats.seconds);

    let info = probe::probe(&composed).expect("probe windowed output");
    let video = info.video().expect("video stream");
    let seconds = video.seconds.expect("mp4 reports stream duration");
    assert!((0.2..=0.35).contains(&seconds), "windowed clip is {seconds}s");

    drop(probe::probe(&composed));
    let _ = std::fs::remove_file(&clip);
    let _ = std::fs::remove_file(&composed);
}

#[test]
fn winter_composes_with_audio_passthrough() {
    let Some(winter) = winter_path() else {
        return;
    };
    let theme = Theme::default();
    let mint = bytes_of(theme.track_color(0));

    let composed = temp_path("winter");
    let timeline = AlignedTimeline::new(
        vec![
            note(60, 1.0, 1.5, 0), // the checked note: mint columns 851–872
            note(48, 0.6, 1.6, 1),
            note(55, 0.6, 1.6, 1),
            note(72, 0.8, 1.9, 2),
            note(79, 1.2, 2.0, 3),
            note(84, 1.5, 2.1, 4),
        ],
        3.0,
        44_100,
        vec![],
    );
    let params = ComposeParams {
        window: Some((0.5, 2.5)),
        ..ComposeParams::default()
    };

    let stats = match compose_or_skip(&winter, &composed, &timeline, params) {
        Ok(stats) => stats,
        Err(CompositingError::Render(RenderError::NoAdapter(_))) => return,
        Err(error) => panic!("compose failed: {error}"),
    };

    // Window ≈ 2.0 s of source frames.
    let source = probe::probe(&winter).expect("probe source");
    let source_fps = source.video().expect("video").fps;
    let expected_frames = source_fps * 2.0;
    assert!(
        (stats.frames_written as f64 - expected_frames).abs() <= 6.0,
        "{} frames, expected ~{}",
        stats.frames_written,
        expected_frames
    );
    assert!(
        (1.7..=2.1).contains(&stats.seconds),
        "composed span {:?}",
        stats.seconds
    );

    // Output carries the original audio and frame geometry.
    let info = probe::probe(&composed).expect("probe composed");
    let video = info.video().expect("video stream");
    assert_eq!((video.width, video.height), (1920, 1080));
    // The muxer derives avg_frame_rate from written frames over stream
    // duration; the window's boundary-inclusive frame count (61 frames in
    // a 2.0 s span) tilts that slightly off the source's nominal 30.
    assert!(
        (video.fps - source_fps).abs() < 1.0,
        "fps preserved, got {} vs {}",
        video.fps,
        source_fps
    );
    let audio = info.audio().expect("audio must be passed through");
    let audio_seconds = audio.seconds.unwrap_or(0.0);
    assert!(
        (1.9..=2.1).contains(&audio_seconds),
        "audio not trimmed to the 2 s window: {:?}",
        audio.seconds
    );

    // Output timestamps are rebased to the clip, so a source frame at
    // 1.6–2.0 s lands at 1.1–1.5 s. The checked note is fully played for
    // source now ≥ 1.5 s and keeps falling below the strike line
    // (y = 918) at 270 px/s; in that output window its body still covers
    // pixel (860, 1065) — solid mint in a chroma-safe 2×2 block.
    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let mut checked = 0;
    for frame in decoder.by_ref() {
        let frame = frame.expect("composed frame");
        assert_eq!((frame.width, frame.height), (1920, 1080));
        assert!(
            (-0.05..=2.05).contains(&frame.time),
            "windowed frame time {:.3}s escapes the rebased clip",
            frame.time
        );
        if (1.1..=1.5).contains(&frame.time) {
            assert_pixel_close(&frame, 860, 1065, mint, 12, "played note body");
            checked += 1;
        }
    }
    assert!(checked > 0, "no frames landed in the check window");

    drop(decoder);
    let _ = std::fs::remove_file(&composed);
}

// ---- Sheet-scroll mode: pure CPU, no GPU adapter anywhere in the path ----

use scoreline_core::{MeasureSpan, NoteEvent, Rect, RenderConfig, SheetNoteMeta, StyleType};
use scoreline_pdf_input::{PageImage, PageTranscription, TranscribedScore};
use scoreline_sheet::{DEFAULT_BAND, SheetLayer};

/// A 2-measure one-staff page, synthetic but detection-friendly —
/// the same fixture shape the sheet crate's own tests use.
fn tiny_page() -> PageImage {
    let width = 300_usize;
    let height = 60_usize;
    let mut rgba = vec![255_u8; width * height * 4];
    let fill = |x: usize, y: usize, rgba: &mut [u8]| {
        let index = (y * width + x) * 4;
        rgba[index] = 20;
        rgba[index + 1] = 20;
        rgba[index + 2] = 20;
        rgba[index + 3] = 255;
    };
    for line in 0..5 {
        for x in 0..width {
            fill(x, 10 + line * 10, &mut rgba); // lines at 10,20,30,40,50
        }
    }
    for x in [20, 160, 300 - 1] {
        for y in 10..50 {
            fill(x, y, &mut rgba);
        }
    }
    PageImage {
        width: width as u32,
        height: height as u32,
        rgba,
    }
}

/// Two notes, one per measure; the sheet metas mirror them.
fn tiny_score() -> TranscribedScore {
    let note = |pitch, start, track| NoteEvent {
        pitch,
        start_time: start,
        end_time: start + 1.0,
        velocity: 100,
        track,
        instrument: None,
    };
    let meta = |measure, step, octave| SheetNoteMeta {
        page: 0,
        measure,
        staff: 1,
        step,
        alter: 0,
        octave,
        bottom_line_diatonic: 30, // treble: bottom line = E4
        position_q: 0.0,
        measure_len_q: 4.0,
    };
    TranscribedScore {
        notes: vec![note(60, 0.0, 0), note(64, 4.0, 0)],
        sheet: vec![meta(0, 0, 4), meta(1, 2, 4)],
        pages: vec![PageTranscription {
            glyphs: Vec::new(),
            title: None,
            image: Some(tiny_page()),
            notes: Vec::new(),
            sheet: Vec::new(),
            measures: vec![
                MeasureSpan { measure: 0, start_time: 0.0, duration: 4.0, length_q: 4.0 },
                MeasureSpan { measure: 1, start_time: 4.0, duration: 4.0, length_q: 4.0 },
            ],
        }],
        measures: vec![
            MeasureSpan { measure: 0, start_time: 0.0, duration: 4.0, length_q: 4.0 },
            MeasureSpan { measure: 1, start_time: 4.0, duration: 4.0, length_q: 4.0 },
        ],
        staves_per_system: 1,
    }
}

#[test]
fn sheet_mode_composes_the_band_headlessly_without_a_gpu() {
    let clip = temp_path("clip-sheet");
    let composed = temp_path("composed-sheet");
    build_synthetic_clip(&clip);

    let score = tiny_score();
    // The alignment's identity triple must match the score's notes:
    // (score_start, pitch, track) — audio times are the recording's.
    let aligned_note = |pitch: u8, score_start: f64, audio_start: f64| AlignedNoteEvent {
        pitch,
        audio_start,
        audio_end: audio_start + 1.0,
        score_start,
        score_end: score_start + 1.0,
        velocity: 100,
        track: 0,
        confidence: 1.0,
    };
    let timeline = AlignedTimeline::new(
        vec![aligned_note(60, 0.0, 0.3), aligned_note(64, 4.0, 4.0)],
        10.0,
        44_100,
        vec![],
    );

    let layer = SheetLayer::build(&score, &timeline, score.staves_per_system).expect("layer");
    let config = RenderConfig {
        style: StyleType::Horizontal,
        position: DEFAULT_BAND,
        ..RenderConfig::default()
    };

    // No compose_or_skip here: this path must succeed with no adapter.
    let stats = compose_video(
        &clip,
        &composed,
        &timeline,
        ComposeParams {
            config,
            sheet: Some(layer),
            ..ComposeParams::default()
        },
    )
    .expect("sheet mode draws on the CPU — no GPU needed");

    assert_eq!(stats.size, (192, 108));
    assert!(
        (7..=8).contains(&stats.frames_written),
        "every decodable source frame composed, got {}",
        stats.frames_written
    );

    // The band (top 45% = rows 0..48) is paper-white over the blue
    // video; below it the source shows through untouched.
    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let mut checked = 0;
    for frame in decoder.by_ref() {
        let frame = frame.expect("composed frame");
        if frame.time > 0.05 {
            break; // one early frame is enough (before any note sounds)
        }
        assert_pixel_close(&frame, 10, 8, [255, 255, 255, 255], 30, "band paper");
        assert_pixel_close(&frame, 10, 96, [20, 50, 90, 255], 30, "video below the band");
        checked += 1;
    }
    assert!(checked > 0, "no early frame to check");

    drop(decoder);
    let _ = std::fs::remove_file(&composed);
    let _ = std::fs::remove_file(&clip);
}

/// Silence an unused-import warning if Rect ever falls out of the
/// assertions above — DEFAULT_BAND already is one.
const _: Option<Rect> = None;
