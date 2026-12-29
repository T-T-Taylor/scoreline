//! End-to-end compose tests: synthetic clip round-trip + the real
//! performance video.
//!
//! GPU-dependent paths skip gracefully on machines without a wgpu adapter
//! (`Render(NoAdapter)`), and the Winter tests skip when the gitignored
//! fixture is absent — the same conventions as `crates/render` and
//! `crates/video-io`.

use std::path::{Path, PathBuf};

use scoreline_compositing::{ComposeParams, CompositingError, compose_video};
use scoreline_core::{
    AlignedNoteEvent, AlignedTimeline, Color, CropKeyframe, FallingStyle, HighlightEffect, Rect,
    RenderConfig, Theme,
};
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
    build_synthetic_clip_frames(path, 8);
}

/// Same flat blue clip at 10 fps, for as many frames as requested.
fn build_synthetic_clip_frames(path: &Path, frames: u64) {
    let options = VideoEncoderOptions {
        preset: Some("veryfast".to_string()),
        crf: Some(20),
        fps: Some(10.0),
        ..VideoEncoderOptions::default()
    };
    let mut encoder = VideoEncoder::create(path, (192, 108), options).expect("create clip");
    for index in 0..frames {
        let mut rgba = vec![0u8; 192 * 108 * 4];
        for pixel in rgba.as_chunks_mut::<4>().0 {
            *pixel = [20, 50, 90, 255];
        }
        encoder.write_frame(&rgba, index as f64 / 10.0).expect("clip frame");
    }
    encoder.finish().expect("clip finish");
}

fn pixel_at(frame: &VideoFrame, x: u32, y: u32) -> [u8; 4] {
    let offset = y as usize * frame.width as usize * 4 + x as usize * 4;
    frame.pixels[offset..offset + 4].try_into().expect("rgba pixel")
}

fn frame_near(frames: &[VideoFrame], target: f64) -> &VideoFrame {
    frames
        .iter()
        .min_by(|a, b| {
            (a.time - target)
                .abs()
                .partial_cmp(&(b.time - target).abs())
                .expect("times are finite")
        })
        .expect("at least one frame")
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
    let lit_black = bytes_of(mint_color.lerp(Color::WHITE, 0.08));
    let ivory = [242, 242, 235, 255];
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
        ComposeParams {
            config: RenderConfig {
                opacity: 1.0,
                theme: Theme {
                    edge_fade: 0.0,
                    ..Theme::default()
                },
                ..RenderConfig::default()
            },
            ..ComposeParams::default()
        },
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
    // the line (spans y 78.3–91.8), the grid strike line (rows ~90–92)
    // elsewhere, and the keyboard below it: the sounding chord's C#4
    // black key lights up while the untouched A0 white key stays ivory.
    // Check pixels sit a couple of pixels inside each quad so H.264's
    // deblocking smear at quad edges can't flip the result.
    let sounding = &frames[5];
    assert!((sounding.time - 0.5).abs() < 1e-6);
    assert_pixel_close(sounding, 5, 5, [20, 50, 90, 255], 12, "corner stays video");
    assert_pixel_close(sounding, 30, 91, grid, 12, "strike line");
    assert_pixel_close(sounding, 88, 85, glow, 12, "sounding chord body");
    assert_pixel_close(sounding, 88, 94, lit_black, 12, "sounding C#4 key");
    assert_pixel_close(sounding, 2, 104, ivory, 12, "untouched A0 white key");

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
fn light_up_effects_render_through_the_compositor() {
    let clip = temp_path("effects-clip");
    build_synthetic_clip(&clip);
    let timeline = AlignedTimeline::new(
        (60..=67).map(|pitch| note(pitch, 0.3, 1.0, 0)).collect(),
        10.0,
        44_100,
        vec![],
    );
    let theme = Theme::default();
    let mint = bytes_of(theme.track_color(0));

    for effect in [
        HighlightEffect::Fire,
        HighlightEffect::Sparkle,
        HighlightEffect::Rainbow,
    ] {
        let composed = temp_path(&format!("effects-{}", effect.as_str()));
        let config = RenderConfig {
            opacity: 1.0,
            theme: Theme {
                highlight_effect: effect,
                edge_fade: 0.0,
                ..Theme::default()
            },
            ..RenderConfig::default()
        };
        let params = ComposeParams {
            config,
            ..ComposeParams::default()
        };
        let stats = match compose_or_skip(&clip, &composed, &timeline, params) {
            Ok(stats) => stats,
            Err(CompositingError::Render(RenderError::NoAdapter(_))) => {
                let _ = std::fs::remove_file(&clip);
                return;
            }
            Err(error) => panic!("{effect:?} compose failed: {error}"),
        };
        assert!(stats.frames_written >= 7, "{effect:?}");

        let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
        let mut frames = Vec::new();
        for frame in decoder.by_ref() {
            frames.push(frame.expect("composed frame"));
        }
        // Before the onset the chord still falls in its plain track color.
        let future = frame_near(&frames, 0.1);
        assert_pixel_close(future, 88, 76, mint, 14, "future note stays mint");
        // While sounding, the body and pressed key take the effect color.
        let sounding = frame_near(&frames, 0.5);
        let [r, g, b, _] = pixel_at(sounding, 88, 85);
        match effect {
            HighlightEffect::Fire => {
                assert!(
                    r > 150 && i32::from(r) > i32::from(b) + 50,
                    "fire body warm orange/gold, got {:?}",
                    [r, g, b]
                );
                let [kr, kg, kb, _] = pixel_at(sounding, 88, 94);
                assert!(
                    i32::from(kr) > i32::from(kb) + 40,
                    "fire key warm, got {:?}",
                    [kr, kg, kb]
                );
            }
            HighlightEffect::Sparkle => {
                assert!(
                    r > 180 && g > 170,
                    "sparkle body brightens toward warm white, got {:?}",
                    [r, g, b]
                );
            }
            HighlightEffect::Rainbow => {
                let diff = (i32::from(r) - i32::from(mint[0])).abs()
                    + (i32::from(g) - i32::from(mint[1])).abs()
                    + (i32::from(b) - i32::from(mint[2])).abs();
                assert!(diff > 45, "rainbow replaces mint, got {:?}", [r, g, b]);
            }
            HighlightEffect::Glow => unreachable!(),
        }
        drop(decoder);
        let _ = std::fs::remove_file(&composed);
    }
    let _ = std::fs::remove_file(&clip);
}

#[test]
fn rousseau_style_keeps_video_visible_and_adds_glow_through_the_compositor() {
    let clip = temp_path("rousseau-clip");
    let composed = temp_path("rousseau-composed");
    build_synthetic_clip(&clip);
    let timeline = AlignedTimeline::new(
        (60..=67).map(|pitch| note(pitch, 0.3, 1.0, 0)).collect(),
        10.0,
        44_100,
        vec![],
    );
    let config = RenderConfig {
        falling_style: FallingStyle::Rousseau,
        opacity: 0.7,
        ..RenderConfig::default()
    };
    let stats = match compose_or_skip(
        &clip,
        &composed,
        &timeline,
        ComposeParams { config, ..ComposeParams::default() },
    ) {
        Ok(stats) => stats,
        Err(CompositingError::Render(RenderError::NoAdapter(_))) => {
            let _ = std::fs::remove_file(&clip);
            return;
        }
        Err(error) => panic!("rousseau compose failed: {error}"),
    };
    assert!(stats.frames_written >= 7);

    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let mut frames = Vec::new();
    for frame in decoder.by_ref() {
        frames.push(frame.expect("composed frame"));
    }

    // Rousseau has no opaque backdrop: the synthetic blue source video
    // stays visible behind the notes and in the footer below the keys.
    let future = frame_near(&frames, 0.1);
    assert_pixel_close(future, 5, 5, [20, 50, 90, 255], 14, "video visible on stage");
    assert_pixel_close(future, 5, 102, [20, 50, 90, 255], 14, "video visible in footer");
    // The unlit keybed is the dim cool console — not classic ivory.
    let key_row = pixel_at(future, 5, 80);
    assert!(
        key_row[0] > 70 && key_row[0] < 150 && key_row[2] >= key_row[0],
        "unlit Rousseau key is dim lavender: {key_row:?}"
    );

    // While the chord sounds, lit keys and the white-hot bloom put bright
    // near-white pixels above the strike line and across the keybed, while
    // the stage corner still shows the source video.
    let sounding = frame_near(&frames, 0.5);
    assert_pixel_close(sounding, 2, 2, [20, 50, 90, 255], 16, "stage corner stays video");
    let bright = sounding
        .pixels
        .chunks_exact(4)
        .filter(|p| p[0] > 170 && p[1] > 170 && p[2] > 170)
        .count();
    assert!(bright >= 40, "Rousseau glow should paint bright pixels, got {bright}");

    drop(decoder);
    let _ = std::fs::remove_file(&composed);
    let _ = std::fs::remove_file(&clip);
}

fn temp_asset(name: &str, extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "scoreline-compose-{}-{name}.{extension}",
        std::process::id()
    ))
}

#[test]
fn background_image_replaces_the_recording_picture() {
    let clip = temp_path("bg-image-clip");
    let composed = temp_path("bg-image-composed");
    let background = temp_asset("bg-image", "png");
    build_synthetic_clip(&clip);
    // 64×64 magenta still — cover-fitted to the 192×108 source frame.
    let image = image::RgbaImage::from_pixel(64, 64, image::Rgba([200, 40, 180, 255]));
    image.save(&background).expect("write background png");

    let timeline = AlignedTimeline::new(vec![], 1.0, 44_100, vec![]);
    let params = ComposeParams {
        background: Some(background.clone()),
        ..ComposeParams::default()
    };
    let stats = match compose_or_skip(&clip, &composed, &timeline, params) {
        Ok(stats) => stats,
        Err(CompositingError::Render(RenderError::NoAdapter(_))) => {
            let _ = std::fs::remove_file(&clip);
            let _ = std::fs::remove_file(&background);
            return;
        }
        Err(error) => panic!("compose failed: {error}"),
    };
    assert!(stats.frames_written >= 7);

    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let frame = decoder.next().expect("frame").expect("decoded frame");
    // The corner shows the replacement image, not the source clip's blue.
    assert_pixel_close(&frame, 5, 5, [200, 40, 180, 255], 14, "background image");
    // The visualization still paints over it: the classic strike line
    // and the ivory keybed below it.
    let theme = Theme::default();
    assert_pixel_close(
        &frame,
        30,
        91,
        bytes_of(theme.grid_color),
        14,
        "strike line over background",
    );
    assert_pixel_close(&frame, 86, 104, [242, 242, 235, 255], 16, "keyboard over background");
    drop(decoder);
    let _ = std::fs::remove_file(&clip);
    let _ = std::fs::remove_file(&composed);
    let _ = std::fs::remove_file(&background);
}

#[test]
fn background_video_replaces_and_loops_behind_notes() {
    let clip = temp_path("bg-video-clip");
    let composed = temp_path("bg-video-composed");
    let background = temp_path("bg-video-source");
    build_synthetic_clip(&clip);
    // Short 3-frame green background clip (0.3 s at 10 fps); the 0.7 s
    // source forces the background to loop.
    let options = VideoEncoderOptions {
        preset: Some("veryfast".to_string()),
        crf: Some(20),
        fps: Some(10.0),
        ..VideoEncoderOptions::default()
    };
    let mut encoder = VideoEncoder::create(&background, (192, 108), options).expect("create bg clip");
    for index in 0..3u64 {
        let mut rgba = vec![0u8; 192 * 108 * 4];
        for pixel in rgba.as_chunks_mut::<4>().0 {
            *pixel = [20, 200, 80, 255];
        }
        encoder.write_frame(&rgba, index as f64 / 10.0).expect("bg frame");
    }
    encoder.finish().expect("bg finish");

    let timeline = AlignedTimeline::new(vec![], 1.0, 44_100, vec![]);
    let params = ComposeParams {
        background: Some(background.clone()),
        ..ComposeParams::default()
    };
    let stats = match compose_or_skip(&clip, &composed, &timeline, params) {
        Ok(stats) => stats,
        Err(CompositingError::Render(RenderError::NoAdapter(_))) => {
            let _ = std::fs::remove_file(&clip);
            let _ = std::fs::remove_file(&background);
            return;
        }
        Err(error) => panic!("compose failed: {error}"),
    };
    assert!(stats.frames_written >= 7);

    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let mut checked = 0;
    for frame in decoder.by_ref() {
        let frame = frame.expect("composed frame");
        assert_pixel_close(
            &frame,
            5,
            5,
            [20, 200, 80, 255],
            16,
            "background video frame",
        );
        checked += 1;
    }
    assert!(checked >= 6, "decoded only {checked} background frames");
    drop(decoder);
    let _ = std::fs::remove_file(&clip);
    let _ = std::fs::remove_file(&composed);
    let _ = std::fs::remove_file(&background);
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
    let mint_color = theme.track_color(0);
    let mint = bytes_of(mint_color);
    let glow = bytes_of(Color {
        r: 0.65 * mint_color.r + 0.35 * theme.active_color.r,
        g: 0.65 * mint_color.g + 0.35 * theme.active_color.g,
        b: 0.65 * mint_color.b + 0.35 * theme.active_color.b,
        a: 1.0,
    });
    let ivory = [242, 242, 235, 255];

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
        config: RenderConfig {
            opacity: 1.0,
            theme: Theme {
                edge_fade: 0.0,
                ..Theme::default()
            },
            ..RenderConfig::default()
        },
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

    // Output timestamps are rebased to the clip: output t maps to source
    // now = t + 0.5. Strike line / keyboard top sits at y = 918; white
    // key C4 (index 23 of 52, width 1920/52 ≈ 36.9 px) spans x ≈ 849–886
    // and C5 (index 30) spans x ≈ 1108–1145; y = 1050 is below the black
    // keys, so it samples the white key surface itself.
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
        if (0.55..=0.9).contains(&frame.time) {
            // Source now 1.05–1.4 s: C4 (pitch 60, track 0) sounds —
            // its classic white key is mint and its glowing body hangs
            // above the strike line.
            assert_pixel_close(&frame, 868, 1050, mint, 12, "sounding C4 key");
            assert_pixel_close(&frame, 868, 900, glow, 12, "sounding C4 body");
            checked += 1;
        }
        if (1.1..=1.3).contains(&frame.time) {
            // Source now 1.6–1.8 s: C4 released (ivory again) while C5
            // (pitch 72) sounds, lighting its mint key and note body.
            assert_pixel_close(&frame, 868, 1050, ivory, 12, "released C4 key");
            assert_pixel_close(&frame, 1126, 1050, mint, 12, "sounding C5 key");
            assert_pixel_close(&frame, 1126, 910, glow, 12, "sounding C5 body");
            checked += 1;
        }
    }
    assert!(checked > 0, "no frames landed in the check window");

    drop(decoder);
    let _ = std::fs::remove_file(&composed);
}

// ---- Sheet-scroll mode: pure CPU, no GPU adapter anywhere in the path ----

use scoreline_core::{MeasureSpan, NoteEvent, SheetNoteMeta, StyleType};
use scoreline_pdf_input::{PageImage, PageTranscription, TranscribedScore};
use scoreline_sheet::SheetLayer;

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
        orphan_tie_stop: false,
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
        position: Rect::new(0.0, 0.0, 1.0, 0.5),
        opacity: 1.0,
        theme: Theme {
            edge_fade: 0.0,
            ..Theme::default()
        },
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

#[test]
fn sheet_mode_uses_background_and_show_line_toggle() {
    let clip = temp_path("clip-sheet-bg");
    let composed = temp_path("composed-sheet-bg");
    let background = temp_asset("bg-sheet", "png");
    build_synthetic_clip(&clip);
    // 32×32 green still, cover-fitted to the 192×108 frame.
    let image = image::RgbaImage::from_pixel(32, 32, image::Rgba([40, 180, 60, 255]));
    image.save(&background).expect("write background png");

    let score = tiny_score();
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
        position: Rect::new(0.0, 0.0, 1.0, 0.5),
        opacity: 1.0,
        theme: Theme {
            show_line: false,
            edge_fade: 0.0,
            ..Theme::default()
        },
        ..RenderConfig::default()
    };

    let params = ComposeParams {
        config,
        sheet: Some(layer),
        background: Some(background.clone()),
        ..ComposeParams::default()
    };
    let stats = compose_video(&clip, &composed, &timeline, params)
        .expect("sheet mode with a background image draws on the CPU");
    assert!(stats.frames_written >= 7);

    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let mut checked = 0;
    for frame in decoder.by_ref() {
        let frame = frame.expect("composed frame");
        if frame.time > 0.05 {
            break;
        }
        // Band paper stays white; below the band the replacement image
        // shows instead of the source clip's blue.
        assert_pixel_close(&frame, 10, 8, [255, 255, 255, 255], 30, "band paper");
        assert_pixel_close(&frame, 10, 96, [40, 180, 60, 255], 24, "background below band");
        // At the playhead column (one third across) the band bottom is
        // plain paper when show_line is off.
        assert_pixel_close(&frame, 64, 44, [255, 255, 255, 255], 24, "no playhead line");
        checked += 1;
    }
    assert!(checked > 0, "no early frame to check");
    drop(decoder);
    let _ = std::fs::remove_file(&composed);
    let _ = std::fs::remove_file(&clip);
    let _ = std::fs::remove_file(&background);
}

/// Silence an unused-import warning if Rect ever falls out of the
/// assertions above — DEFAULT_BAND already is one.
const _: Option<Rect> = None;

/// Counts bright text pixels and card-darkened pixels inside `region`
/// `(x0, y0, x1, y1)` for the promo overlay assertions.
fn count_timeout_overlay_pixels(frame: &VideoFrame, region: (u32, u32, u32, u32)) -> (usize, usize) {
    let (x0, y0, x1, y1) = region;
    let mut bright = 0;
    let mut darkened = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let [r, g, b, _] = pixel_at(frame, x, y);
            if r > 185 && g > 185 && b > 185 {
                bright += 1;
            } else if r < 24 && g < 46 && b < 78 {
                darkened += 1;
            }
        }
    }
    (bright, darkened)
}

#[test]
fn falling_timeout_fades_keyboard_and_shows_promo_text() {
    let clip = temp_path("timeout-falling-clip");
    let composed = temp_path("timeout-falling-composed");
    build_synthetic_clip_frames(&clip, 28);

    let timeline = AlignedTimeline::new(vec![], 10.0, 44_100, vec![]);
    let config = RenderConfig {
        timeout_sec: Some(0.5),
        timeout_text: "More at example.com".into(),
        ..RenderConfig::default()
    };
    let params = ComposeParams {
        config,
        ..ComposeParams::default()
    };
    let stats = match compose_or_skip(&clip, &composed, &timeline, params) {
        Ok(stats) => stats,
        Err(CompositingError::Render(RenderError::NoAdapter(_))) => {
            let _ = std::fs::remove_file(&clip);
            return;
        }
        Err(error) => panic!("compose failed: {error}"),
    };
    assert!(stats.frames_written >= 23);
    assert!(stats.seconds > 2.0, "video kept playing, span {}", stats.seconds);

    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let mut frames = Vec::new();
    for frame in decoder.by_ref() {
        frames.push(frame.expect("composed frame"));
    }
    assert!(frames.len() >= 22);

    // Before the timeout: the classic keyboard is ivory over the video.
    let early = frame_near(&frames, 0.2);
    assert_pixel_close(early, 30, 104, [242, 242, 235, 255], 20, "keyboard before timeout");
    assert_pixel_close(early, 5, 5, [20, 50, 90, 255], 16, "video before timeout");

    // Halfway through the 1.5 s fade: the keyboard is blending toward
    // the video, no longer solid ivory or solid video.
    let mid = frame_near(&frames, 1.25);
    let [_, mid_green, _, _] = pixel_at(mid, 30, 104);
    assert!(
        (100..=200).contains(&mid_green),
        "keyboard half-faded at t={}, green={mid_green}",
        mid.time
    );

    // After the fade: keyboard gone (video picture shows through), the
    // recording still playing, and the promo card + white text centered.
    let late = frame_near(&frames, 2.4);
    assert!(late.time >= 2.15, "late frame timestamp {}", late.time);
    assert_pixel_close(late, 30, 104, [20, 50, 90, 255], 16, "keyboard faded out");
    assert_pixel_close(late, 5, 5, [20, 50, 90, 255], 16, "video still playing");
    let (bright, darkened) = count_timeout_overlay_pixels(late, (20, 15, 172, 95));
    assert!(bright > 20, "expected promo text pixels, got {bright}");
    assert!(darkened > 40, "expected dark card pixels, got {darkened}");
    let _ = std::fs::remove_file(&composed);
    let _ = std::fs::remove_file(&clip);
}

#[test]
fn sheet_timeout_fades_band_and_shows_promo_text_headlessly() {
    let clip = temp_path("timeout-sheet-clip");
    let composed = temp_path("timeout-sheet-composed");
    build_synthetic_clip_frames(&clip, 28);

    let score = tiny_score();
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
        position: Rect::new(0.0, 0.0, 1.0, 0.5),
        opacity: 1.0,
        theme: Theme {
            edge_fade: 0.0,
            ..Theme::default()
        },
        timeout_sec: Some(0.5),
        timeout_text: "More at example.com".into(),
        ..RenderConfig::default()
    };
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
    .expect("sheet timeout draws on the CPU");
    assert!(stats.frames_written >= 23);

    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let mut frames = Vec::new();
    for frame in decoder.by_ref() {
        frames.push(frame.expect("composed frame"));
    }

    // Before timeout: white paper band on top, video below.
    let early = frame_near(&frames, 0.2);
    assert_pixel_close(early, 10, 8, [255, 255, 255, 255], 30, "band paper before timeout");
    assert_pixel_close(early, 10, 96, [20, 50, 90, 255], 20, "video below band");

    // After timeout + fade: the band has faded back to the video, the
    // recording keeps playing, and the promo card + text is shown.
    let late = frame_near(&frames, 2.4);
    assert!(late.time >= 2.15, "late frame timestamp {}", late.time);
    assert_pixel_close(late, 10, 8, [20, 50, 90, 255], 20, "band faded out");
    assert_pixel_close(late, 10, 96, [20, 50, 90, 255], 20, "video still playing");
    let (bright, darkened) = count_timeout_overlay_pixels(late, (20, 15, 172, 95));
    assert!(bright > 20, "expected promo text pixels, got {bright}");
    assert!(darkened > 40, "expected dark card pixels, got {darkened}");
    let _ = std::fs::remove_file(&composed);
    let _ = std::fs::remove_file(&clip);
}

#[test]
fn timeout_promo_text_disappears_when_the_music_ends() {
    // The recording keeps playing after the performance (a spoken outro),
    // but both the visualization and its teaser message stop with the
    // music. Only the clean recording picture remains.
    let clip = temp_path("timeout-end-clip");
    let composed = temp_path("timeout-end-composed");
    build_synthetic_clip_frames(&clip, 28);

    let score = tiny_score();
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
    let mut timeline = AlignedTimeline::new(
        vec![aligned_note(60, 0.0, 0.3), aligned_note(64, 4.0, 4.0)],
        10.0,
        44_100,
        vec![],
    );
    timeline.music_start = 0.0;
    timeline.music_end = 2.0;
    let layer = SheetLayer::build(&score, &timeline, score.staves_per_system).expect("layer");
    let config = RenderConfig {
        style: StyleType::Horizontal,
        position: Rect::new(0.0, 0.0, 1.0, 0.5),
        opacity: 1.0,
        theme: Theme {
            edge_fade: 0.0,
            ..Theme::default()
        },
        timeout_sec: Some(0.2),
        timeout_text: "More at example.com".into(),
        timeout_text_x: 0.3,
        timeout_text_y: 0.3,
        ..RenderConfig::default()
    };
    compose_video(
        &clip,
        &composed,
        &timeline,
        ComposeParams {
            config,
            sheet: Some(layer),
            ..ComposeParams::default()
        },
    )
    .expect("sheet timeout draws on the CPU");

    let mut decoder = VideoDecoder::open(&composed).expect("re-open composed");
    let mut frames = Vec::new();
    for frame in decoder.by_ref() {
        frames.push(frame.expect("composed frame"));
    }

    // Before the music ends: the promo card + text is visible at (0.3, 0.3).
    let during = frame_near(&frames, 1.9);
    assert!(during.time >= 1.65, "during frame timestamp {}", during.time);
    let (bright, darkened) = count_timeout_overlay_pixels(during, (10, 5, 150, 80));
    assert!(bright > 20, "expected promo text pixels during music, got {bright}");
    assert!(darkened > 40, "expected dark card pixels during music, got {darkened}");

    // After the music ends: no band, no promo card, no text — just video.
    let after = frame_near(&frames, 2.4);
    assert!(after.time > 2.0, "after frame timestamp {}", after.time);
    let (bright, darkened) = count_timeout_overlay_pixels(after, (0, 0, 192, 108));
    assert_eq!(bright, 0, "promo text must disappear after music ends");
    assert_eq!(darkened, 0, "promo card must disappear after music ends");
    assert_pixel_close(after, 10, 8, [20, 50, 90, 255], 16, "outro video is clean");
    assert_pixel_close(after, 57, 32, [20, 50, 90, 255], 16, "old card spot is clean");

    let _ = std::fs::remove_file(&composed);
    let _ = std::fs::remove_file(&clip);
}

/// 192×108, 10 fps split-screen clip: left half red, right half green.
fn build_split_clip(path: &Path, frames: u64) {
    let options = VideoEncoderOptions {
        preset: Some("veryfast".to_string()),
        crf: Some(18),
        fps: Some(10.0),
        ..VideoEncoderOptions::default()
    };
    let mut encoder = VideoEncoder::create(path, (192, 108), options).expect("create split clip");
    for index in 0..frames {
        let mut rgba = vec![0u8; 192 * 108 * 4];
        for y in 0..108usize {
            for x in 0..192usize {
                let i = (y * 192 + x) * 4;
                let color = if x < 96 {
                    [220, 30, 30, 255]
                } else {
                    [30, 200, 60, 255]
                };
                rgba[i..i + 4].copy_from_slice(&color);
            }
        }
        encoder.write_frame(&rgba, index as f64 / 10.0).expect("split frame");
    }
    encoder.finish().expect("split finish");
}

#[test]
fn crop_keyframes_glide_the_output_frame_across_the_recording() {
    let clip = temp_path("crop-keyframes-clip");
    let composed = temp_path("crop-keyframes-composed");
    build_split_clip(&clip, 16);
    let timeline = AlignedTimeline::new(vec![], 2.0, 44_100, vec![]);
    let params = ComposeParams {
        output_size: Some((96, 108)),
        // The clip starts at 0.5 s on the source clock. Keyframe times
        // stay pinned to the recording's clock (0.6 s, 1.2 s), so the
        // rendered output timeline is 0.0–1.0 s and must still glide at
        // source 0.9 s (output 0.4 s). Evaluating keyframes on rebased
        // output time would leave the midpoint stuck on the left half.
        window: Some((0.5, 1.5)),
        crop: Some(Rect::new(0.0, 0.0, 0.5, 1.0)),
        crop_keyframes: vec![
            // Intentionally out of order: the compositor must sort them.
            CropKeyframe::new(1.2, Rect::new(0.5, 0.0, 0.5, 1.0)),
            CropKeyframe::new(0.6, Rect::new(0.0, 0.0, 0.5, 1.0)),
        ],
        ..ComposeParams::default()
    };
    let stats = match compose_or_skip(&clip, &composed, &timeline, params) {
        Ok(stats) => stats,
        Err(CompositingError::Render(RenderError::NoAdapter(_))) => {
            let _ = std::fs::remove_file(&clip);
            return;
        }
        Err(error) => panic!("compose failed: {error}"),
    };
    assert_eq!(stats.size, (96, 108));

    let mut decoder = VideoDecoder::open(&composed).expect("re-open keyframed composition");
    let mut frames = Vec::new();
    for frame in decoder.by_ref() {
        frames.push(frame.expect("composed frame"));
    }

    // Output 0.1 s = source 0.6 s, the first keyframe: held left (red).
    let early = frame_near(&frames, 0.1);
    assert_pixel_close(early, 48, 54, [220, 30, 30, 255], 32, "left half at first keyframe");
    // Output 0.4 s = source 0.9 s, halfway between keys (0.6, 1.2):
    // the crop spans 0.25..0.75, so the output is split red | green.
    let middle = frame_near(&frames, 0.4);
    assert!(
        (middle.time - 0.4).abs() < 1e-6,
        "mid frame output time {}",
        middle.time
    );
    assert_pixel_close(middle, 12, 54, [220, 30, 30, 255], 32, "mid keyframe left side");
    assert_pixel_close(middle, 84, 54, [30, 200, 60, 255], 32, "mid keyframe right side");
    // Output 0.7 s = source 1.2 s, the last keyframe: held right (green).
    let late = frame_near(&frames, 0.7);
    assert_pixel_close(late, 48, 54, [30, 200, 60, 255], 32, "right half at last keyframe");

    drop(decoder);
    let _ = std::fs::remove_file(&clip);
    let _ = std::fs::remove_file(&composed);
}
