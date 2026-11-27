//! Decode/encode round-trip against the real performance video.
//!
//! `testdata/Winter 1.mp4` is the artist recording the sheet-music PDF
//! matches (gitignored, so tests skip gracefully when it is absent — like
//! the GPU tests skip without an adapter). Decoder mechanics that don't
//! need fixture data live in the modules' unit tests.

use std::path::{Path, PathBuf};

use scoreline_video_io::probe::probe;
use scoreline_video_io::{MediaType, VideoDecoder, VideoEncoder, VideoEncoderOptions};

/// The gitignored fixture sits at the workspace root. Cargo runs test
/// binaries with the *package* dir as CWD, so a plain relative path would
/// never resolve and the tests would silently skip forever.
fn winter_path() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("manifest dir sits two levels under the workspace root");
    let winter = root.join("testdata/Winter 1.mp4");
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

#[test]
fn probe_reports_video_audio_and_duration() {
    let Some(winter) = winter_path() else {
        return;
    };
    let info = probe(winter).expect("probe");

    assert!(info.duration > 203.0 && info.duration < 206.0, "{info:?}");
    let video = info.video().expect("video stream");
    assert_eq!(video.media_type, MediaType::Video);
    assert_eq!(video.width, 1920, "Winter 1 is 1080p wide");
    assert_eq!(video.height, 1080);
    assert!(video.fps > 20.0 && video.fps < 65.0, "fps {:?}", video.fps);
    assert!(info.audio().is_some(), "the performance carries sound");
}

#[test]
fn decode_yields_monotonic_nonempty_rgba_frames() {
    let Some(winter) = winter_path() else {
        return;
    };
    let mut decoder = VideoDecoder::open(winter).expect("open");
    let (width, height) = decoder.dimensions();
    assert_eq!((width, height), (1920, 1080));

    let mut frames = Vec::new();
    for frame in decoder.by_ref() {
        let frame = frame.expect("decode");
        assert_eq!(frame.pixels.len(), (width * height * 4) as usize);
        frames.push(frame);
        if frames.len() >= 8 {
            break;
        }
    }
    assert_eq!(frames.len(), 8);

    for (index, frame) in frames.iter().enumerate() {
        assert_eq!(frame.index, index as u64, "natural numbering");
        assert!((frame.width, frame.height) == (width, height));
        if index > 0 {
            assert!(
                frame.time > frames[index - 1].time,
                "times must increase: {} after {}",
                frame.time,
                frames[index - 1].time
            );
        }
    }
    // The performance is not a black screen: some decoded pixels must be
    // meaningfully bright somewhere in the first second.
    let bright = frames.iter().any(|frame| {
        frame
            .pixels
            .as_chunks::<3>()
            .0
            .iter()
            .any(|rgb| rgb[0] > 60)
    });
    assert!(bright, "all decoded pixels were quiet — decode suspect");
}

#[test]
fn scaled_decode_fits_the_requested_box() {
    let Some(winter) = winter_path() else {
        return;
    };
    let mut decoder = VideoDecoder::open_scaled(winter, (854, 480)).expect("open scaled");
    let (width, height) = decoder.dimensions();
    assert_eq!((width, height), (854, 480), "1080p fits 854×480 exactly");

    let frame = decoder
        .next()
        .expect("a frame")
        .expect("decode scaled frame");
    assert_eq!((frame.width, frame.height), (width, height));
    assert_eq!(frame.pixels.len(), (width * height * 4) as usize);
    let bright = frame
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[0] > 60);
    assert!(
        bright,
        "scaled pixels are all quiet — scaler target suspect"
    );
}

#[test]
fn seek_resumes_near_requested_time_monotonically() {
    let Some(winter) = winter_path() else {
        return;
    };
    let mut decoder = VideoDecoder::open(winter).expect("open");
    decoder.seek_to(30.0).expect("seek");

    let mut frames = Vec::new();
    for frame in decoder.by_ref() {
        frames.push(frame.expect("decode after seek"));
        if frames.len() >= 5 {
            break;
        }
    }
    assert!(!frames.is_empty(), "no frames after seek");
    for frame in &frames {
        assert!(
            frame.time >= 30.0 - 2e-3,
            "seek filter must drop pre-time frames: {}",
            frame.time
        );
        assert!(frame.time < 40.0, "implausible jump to {}", frame.time);
    }
    for (index, frame) in frames.iter().enumerate() {
        assert_eq!(frame.index, index as u64, "numbering restarts on seek");
    }
}

#[test]
fn encode_clip_with_audio_passthrough_roundtrips() {
    let Some(winter) = winter_path() else {
        return;
    };
    let out_path = std::env::temp_dir().join(format!(
        "scoreline-video-roundtrip-{}.mp4",
        std::process::id()
    ));

    // This is exactly Step 7's composite loop: RGBA frames + their source
    // timestamps into the encoder, with the original audio flowing
    // through untouched. Written here at tiny scale.
    let encoded = {
        let mut decoder = VideoDecoder::open(&winter).expect("open");
        let (width, height) = decoder.dimensions();

        let options = VideoEncoderOptions {
            // Fast + low quality: the tests are not about bitrate beauty.
            preset: Some("veryfast".to_string()),
            crf: Some(30),
            ..VideoEncoderOptions::default()
        };
        let mut encoder =
            VideoEncoder::create(&out_path, (width, height), options).expect("create encoder");
        encoder.pass_audio_through(winter).expect("register audio");

        let mut written = 0u64;
        for frame in decoder.by_ref() {
            let frame = frame.expect("decode while composing");
            encoder
                .write_frame(&frame.pixels, frame.time)
                .expect("encode");
            written += 1;
            if written >= 60 {
                break;
            }
        }
        encoder.finish().expect("write trailer");
        assert_eq!(encoder.frames_written(), written);
        eprintln!("encoded {written} frames into {}", out_path.display());
        encoder
    }; // `encoded` drops here — file closed before we re-open it
    drop(encoded);

    // The output re-opens cleanly: same dimensions, an audio stream, and
    // video at least as long as the frames we fed in.
    let info = probe(&out_path).expect("probe output");
    let video = info.video().expect("video stream in output");
    assert_eq!((video.width, video.height), (1920, 1080));
    assert!(info.audio().is_some(), "audio must be passed through");
    let video_seconds = video.seconds.expect("mp4 reports stream duration");
    assert!(
        video_seconds >= 60.0 / 40.0,
        "video stream only {video_seconds}s for 60 frames"
    );
    eprintln!(
        "output: {} s, audio s = {:?}",
        info.duration,
        info.audio().map(|a| a.seconds)
    );

    let mut re_decoder = VideoDecoder::open(&out_path).expect("re-open output");
    let first = re_decoder.next().expect("decoded frame").expect("frame");
    assert_eq!(first.index, 0);
    assert_eq!((first.width, first.height), (1920, 1080));
    // Encoded content again — not a black frame.
    assert!(
        first
            .pixels
            .as_chunks::<3>()
            .0
            .iter()
            .any(|rgb| rgb[0] > 40),
        "re-decoded output looks empty"
    );

    drop(re_decoder);
    let _ = std::fs::remove_file(&out_path);
}
