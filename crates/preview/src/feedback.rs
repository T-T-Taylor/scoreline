//! Preview-side feedback: freeze playback, capture the exact frame and
//! alignment state, and file a structured report.
//!
//! Reports are always written to a local bundle (JSON + Markdown +
//! PNG). When `SCORELINE_FEEDBACK_URL` is set the same JSON is posted to
//! the hosted API, which stores the identical bundle server-side — the
//! desktop preview and the planned hosted preview share one shape.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use scoreline_core::{pitch_name, AlignedTimeline, RenderConfig};
use scoreline_feedback::{
    ActiveNote, AppInfo, FeedbackError, FeedbackKind, FeedbackReport, FileInfo, LocalReportStore,
    PlaybackSnapshot, Screenshot, SourceInfo, StoredReport,
};
use scoreline_pdf_input::TranscribedScore;
use scoreline_sheet::{MeasureBox, PLAYHEAD_FRACTION};
use serde_json::{json, Map, Value};

use crate::controls::ControlsState;
use crate::player::Preview;

/// Where reports go and, optionally, where they are uploaded.
#[derive(Debug, Clone)]
pub struct FeedbackSettings {
    pub store: LocalReportStore,
    /// Hosted endpoint, e.g. `https://app.example.com/api/feedback`.
    pub endpoint: Option<String>,
    /// Optional shared API key for the hosted endpoint, sent as a
    /// bearer token (the web app uses its session cookie instead; a
    /// native preview is given the server's API key for the local
    /// tenant).
    pub token: Option<String>,
    pub timeout: Duration,
}

impl Default for FeedbackSettings {
    fn default() -> Self {
        Self {
            store: LocalReportStore::from_env(),
            endpoint: std::env::var("SCORELINE_FEEDBACK_URL")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            token: std::env::var("SCORELINE_FEEDBACK_TOKEN")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            timeout: Duration::from_secs(20),
        }
    }
}

impl FeedbackSettings {
    pub fn from_env() -> Self {
        Self::default()
    }

    pub fn has_remote(&self) -> bool {
        self.endpoint.is_some()
    }
}

/// What the preview was showing — kept alongside the live playback
/// switch so a report can be assembled without borrowing the player's
/// sheet layer after it has moved to the player thread.
#[derive(Debug, Clone)]
pub struct SessionContext {
    pub score_path: Option<PathBuf>,
    pub recording_path: PathBuf,
    pub config: RenderConfig,
    pub timeline: AlignedTimeline,
    pub score: Option<Arc<TranscribedScore>>,
    /// The score's measure spans, copied so measure lookup works even
    /// when the full score (and its page images) is not retained.
    pub measures: Vec<scoreline_core::MeasureSpan>,
    pub measure_boxes: Vec<MeasureBox>,
}

impl SessionContext {
    /// Captures the immutable session facts from a preview before the
    /// player takes ownership of the sheet layer.
    pub fn from_preview(preview: &Preview) -> Self {
        let measure_boxes = preview
            .sheet
            .as_ref()
            .map(|sheet| sheet.measure_boxes().to_vec())
            .unwrap_or_default();
        Self {
            score_path: preview.score_path.clone(),
            recording_path: preview.video_path.clone(),
            config: preview.config.clone(),
            timeline: preview.timeline.clone(),
            measures: preview
                .score
                .as_ref()
                .map(|score| score.measures.clone())
                .unwrap_or_default(),
            score: preview.score.clone(),
            measure_boxes,
        }
    }
}

/// The last submission's remote half, so the panel can say whether the
/// hosted copy made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteOutcome {
    NotConfigured,
    Sent(u16),
    Failed(String),
}

impl RemoteOutcome {
    pub fn describe(&self) -> String {
        match self {
            Self::NotConfigured => "saved locally (no hosted endpoint configured)".into(),
            Self::Sent(status) => format!("saved locally and uploaded (HTTP {status})"),
            Self::Failed(reason) => format!("saved locally; upload failed: {reason}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Submission {
    pub stored: StoredReport,
    pub remote: RemoteOutcome,
}

/// One preview session's feedback machinery. The window owns one and
/// calls [`FeedbackSession::capture`] when the reviewer submits a form.
#[derive(Debug, Clone)]
pub struct FeedbackSession {
    pub settings: FeedbackSettings,
    pub context: SessionContext,
}

impl FeedbackSession {
    pub fn new(settings: FeedbackSettings, context: SessionContext) -> Self {
        Self { settings, context }
    }

    /// Builds a report from the frozen frame. `screenshot` is straight
    /// RGBA8 plus its dimensions.
    #[allow(clippy::too_many_arguments)]
    pub fn capture(
        &self,
        kind: FeedbackKind,
        title: &str,
        description: &str,
        contact: &str,
        time: f64,
        paused: bool,
        paper_x: Option<f32>,
        controls: &ControlsState,
        screenshot: Option<Screenshot>,
    ) -> FeedbackReport {
        let fallback = format!(
            "{} at {:.2} s",
            match kind {
                FeedbackKind::Issue => "Issue",
                FeedbackKind::FeatureRequest => "Feature request",
            },
            time
        );
        let title = if title.trim().is_empty() {
            fallback
        } else {
            title.trim().to_string()
        };
        let mut report = FeedbackReport::new(kind, "preview", title, description.trim());
        report.contact = (!contact.trim().is_empty()).then(|| contact.trim().to_string());

        report.source = SourceInfo {
            score: self.context.score_path.as_deref().map(FileInfo::from_path),
            recording: Some(FileInfo::from_path(&self.context.recording_path)),
            ..SourceInfo::default()
        };

        let score_time = self.score_time_at(time);
        let active = self.active_notes(time);
        let measure_index = score_time
            .and_then(|score_time| self.measure_at_score(score_time))
            .or_else(|| active.iter().find_map(|note| note.measure_index));

        report.playback = Some(PlaybackSnapshot {
            time,
            duration: Some(self.context.timeline.audio_duration),
            score_time,
            measure_index,
            measure_label: measure_index.map(|index| format!("m{}", index + 1)),
            paper_x,
            playhead_fraction: Some(PLAYHEAD_FRACTION),
            paused,
            active_notes: active,
            controls: controls_json(controls),
        });

        if let Some(score) = &self.context.score {
            report.set_diagnostic(
                "score",
                json!({
                    "notes": score.notes.len(),
                    "measures": score.measures.len(),
                    "pages": score.pages.len(),
                    "staves_per_system": score.staves_per_system,
                }),
            );
        }
        let timeline = &self.context.timeline;
        let mean_confidence = if timeline.notes.is_empty() {
            0.0
        } else {
            timeline
                .notes
                .iter()
                .map(|note| f64::from(note.confidence))
                .sum::<f64>()
                / timeline.notes.len() as f64
        };
        report.set_diagnostic(
            "alignment",
            json!({
                "notes": timeline.notes.len(),
                "audio_duration": timeline.audio_duration,
                "sample_rate": timeline.sample_rate,
                "mean_confidence": mean_confidence,
                "score_map_frames": timeline.score_to_audio.len(),
                "audio_attacks": timeline.audio_attack_times.len(),
            }),
        );
        report.set_diagnostic(
            "render_config",
            serde_json::to_value(&self.context.config).unwrap_or(Value::Null),
        );
        if let Some(index) = measure_index {
            let nearby: Vec<Value> = self
                .context
                .measure_boxes
                .iter()
                .filter(|box_| box_.measure.abs_diff(index as u32) <= 2)
                .map(|box_| {
                    json!({
                        "measure": box_.measure,
                        "x0": box_.x0,
                        "x1": box_.x1,
                        "score_start": box_.score_start,
                        "score_end": box_.score_end,
                        "band": box_.band,
                    })
                })
                .collect();
            if !nearby.is_empty() {
                report.set_diagnostic("measure_boxes", Value::Array(nearby));
            }
        }
        report.set_diagnostic(
            "preview",
            json!({
                "sheet": self.context.config.style == scoreline_core::StyleType::Horizontal,
                "measure_boxes": self.context.measure_boxes.len(),
            }),
        );

        if let Some(shot) = screenshot {
            report.screenshot = Some(shot);
        }

        report
    }

    /// Writes the local bundle and, when configured, posts the same
    /// JSON to the hosted endpoint. A failed upload never loses the
    /// local copy — the caller gets both halves back.
    pub fn submit(&self, report: &FeedbackReport) -> Result<Submission, FeedbackError> {
        let stored = self.settings.store.write(report)?;
        let remote = match &self.settings.endpoint {
            None => RemoteOutcome::NotConfigured,
            Some(endpoint) => {
                let client = reqwest::blocking::Client::builder()
                    .timeout(self.settings.timeout)
                    .build()
                    .map_err(|error| FeedbackError::Transport(error.to_string()))?;
                let mut request = client.post(endpoint).json(report);
                if let Some(token) = &self.settings.token {
                    request = request.bearer_auth(token);
                }
                match request.send() {
                    Ok(response) if response.status().is_success() => {
                        RemoteOutcome::Sent(response.status().as_u16())
                    }
                    Ok(response) => RemoteOutcome::Failed(format!(
                        "HTTP {} from {endpoint}",
                        response.status().as_u16()
                    )),
                    Err(error) => RemoteOutcome::Failed(error.to_string()),
                }
            }
        };
        Ok(Submission { stored, remote })
    }

    /// Score time whose mapped audio time is closest to `time`, from
    /// the alignment's own score→audio map.
    fn score_time_at(&self, time: f64) -> Option<f64> {
        let map = &self.context.timeline.score_to_audio;
        let hop = self.context.timeline.score_hop_time;
        if map.is_empty() || hop <= 0.0 {
            return None;
        }
        let upper = map.partition_point(|audio| *audio <= time);
        let index = if upper == 0 {
            0
        } else if upper >= map.len() {
            map.len() - 1
        } else if (map[upper] - time).abs() < (time - map[upper - 1]).abs() {
            upper
        } else {
            upper - 1
        };
        Some(index as f64 * hop)
    }

    fn measure_at_score(&self, score_time: f64) -> Option<usize> {
        self.context
            .measures
            .iter()
            .rposition(|measure| measure.start_time <= score_time + 1e-6)
    }

    fn active_notes(&self, time: f64) -> Vec<ActiveNote> {
        self.context
            .timeline
            .active_at(time)
            .into_iter()
            .map(|note| {
                let measure_index = self.measure_at_score(note.score_start);
                ActiveNote {
                    pitch: note.pitch,
                    pitch_name: pitch_name(note.pitch),
                    audio_start: note.audio_start,
                    audio_end: note.audio_end,
                    score_start: note.score_start,
                    score_end: note.score_end,
                    confidence: note.confidence,
                    velocity: note.velocity,
                    track: note.track,
                    measure_index,
                }
            })
            .collect()
    }
}

/// The live look panel as JSON. Kept here rather than deriving
/// `Serialize` on the UI state so the preview crate's controls stay a
/// plain runtime type.
fn controls_json(state: &ControlsState) -> Map<String, Value> {
    let colors: Vec<String> = state
        .note_colors
        .iter()
        .map(|color| color.to_hex())
        .collect();
    let mut map = Map::new();
    map.insert("note_colors".into(), json!(colors));
    map.insert("ink_color".into(), json!(state.ink_color.to_hex()));
    map.insert(
        "line_color".into(),
        match state.line_color {
            Some(color) => json!(color.to_hex()),
            None => Value::Null,
        },
    );
    map.insert("paper_color".into(), json!(state.paper_color.to_hex()));
    map.insert("paper_opacity".into(), json!(state.paper_opacity));
    map.insert("edge_fade".into(), json!(state.edge_fade));
    map.insert("smoke".into(), json!(state.smoke));
    map.insert("band_y".into(), json!(state.band_y));
    map.insert("band_height".into(), json!(state.band_height));
    map.insert("band_opacity".into(), json!(state.band_opacity));
    map.insert("uniform_measures".into(), json!(state.uniform_measures));
    map
}

/// Encodes a straight-RGBA frame as a PNG attachment. Public so the
/// window can freeze the screenshot at the moment the reviewer stops,
/// rather than re-encoding later.
pub fn screenshot_from_rgba(rgba: &[u8], width: u32, height: u32) -> Result<Screenshot, String> {
    encode_png(rgba, width, height).map(|png| Screenshot::png(width, height, &png))
}

fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    use image::ImageEncoder as _;
    let expected = width as usize * height as usize * 4;
    if rgba.len() != expected {
        return Err(format!(
            "frame is {} bytes, expected {expected} for {width}×{height} RGBA",
            rgba.len()
        ));
    }
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|error| error.to_string())?;
    Ok(png)
}

/// `AppInfo` for the preview surface — exposed for the panel's status
/// text and tests.
pub fn preview_app_info() -> AppInfo {
    AppInfo::current("preview")
}

#[cfg(test)]
mod tests {
    use super::*;
    use scoreline_core::{AlignedNoteEvent, Color, StyleType};

    fn context() -> SessionContext {
        let notes = vec![
            AlignedNoteEvent {
                pitch: 60,
                audio_start: 1.0,
                audio_end: 2.0,
                score_start: 0.0,
                score_end: 1.0,
                velocity: 80,
                track: 0,
                confidence: 0.9,
            },
            AlignedNoteEvent {
                pitch: 64,
                audio_start: 2.0,
                audio_end: 3.0,
                score_start: 1.0,
                score_end: 2.0,
                velocity: 80,
                track: 0,
                confidence: 0.8,
            },
        ];
        let timeline = AlignedTimeline::new(notes, 4.0, 44_100, Vec::new())
            .with_score_map(vec![1.0, 2.0, 3.0], 1.0);
        SessionContext {
            score_path: Some(PathBuf::from("/tmp/score.pdf")),
            recording_path: PathBuf::from("/tmp/recording.mp4"),
            config: RenderConfig {
                style: StyleType::Horizontal,
                ..RenderConfig::default()
            },
            timeline,
            measures: vec![
                scoreline_core::MeasureSpan {
                    measure: 0,
                    start_time: 0.0,
                    duration: 1.0,
                    length_q: 4.0,
                },
                scoreline_core::MeasureSpan {
                    measure: 1,
                    start_time: 1.0,
                    duration: 1.0,
                    length_q: 4.0,
                },
            ],
            score: None,
            measure_boxes: vec![MeasureBox {
                measure: 0,
                x0: 10.0,
                x1: 100.0,
                score_start: 0.0,
                score_end: 1.0,
                band: 0,
            }],
        }
    }

    fn controls() -> ControlsState {
        ControlsState {
            note_colors: vec![Color::rgb(0.25, 0.82, 0.65)],
            ink_color: Color::BLACK,
            line_color: None,
            paper_color: Color::WHITE,
            paper_opacity: 1.0,
            edge_fade: 0.0,
            smoke: 0.0,
            band_y: 0.0,
            band_height: 0.45,
            band_opacity: 1.0,
            uniform_measures: true,
            generation: 0,
        }
    }

    fn session() -> FeedbackSession {
        FeedbackSession::new(
            FeedbackSettings {
                store: LocalReportStore::new(std::env::temp_dir().join("scoreline-preview-test")),
                endpoint: None,
                token: None,
                timeout: Duration::from_secs(1),
            },
            context(),
        )
    }

    #[test]
    fn capture_carries_the_frozen_instant() {
        let report = session().capture(
            FeedbackKind::Issue,
            "",
            "the chord is late",
            "tim@example.com",
            2.1,
            true,
            Some(42.0),
            &controls(),
            None,
        );
        assert_eq!(report.kind, FeedbackKind::Issue);
        assert!(report.title.contains("2.10 s"));
        assert_eq!(report.contact.as_deref(), Some("tim@example.com"));
        let playback = report.playback.as_ref().expect("playback");
        assert!((playback.time - 2.1).abs() < 1e-9);
        assert_eq!(playback.measure_label.as_deref(), Some("m2"));
        assert_eq!(playback.active_notes.len(), 1);
        assert_eq!(playback.active_notes[0].pitch_name, "E4");
        assert_eq!(playback.active_notes[0].measure_index, Some(1));
        assert_eq!(playback.paper_x, Some(42.0));
        assert_eq!(report.source.score.as_ref().unwrap().name, "score.pdf");
        assert_eq!(
            report.source.recording.as_ref().unwrap().name,
            "recording.mp4"
        );
        assert!(report.diagnostics.contains_key("alignment"));
        assert!(report.diagnostics.contains_key("render_config"));
    }

    #[test]
    fn a_bad_screenshot_is_reported_not_silently_dropped() {
        let error = screenshot_from_rgba(&[1, 2, 3], 2, 2).unwrap_err();
        assert!(error.contains("expected"));
    }

    #[test]
    fn a_screenshot_rides_along_when_supplied() {
        let shot = screenshot_from_rgba(&[0; 4], 1, 1).unwrap();
        let report = session().capture(
            FeedbackKind::Issue,
            "title",
            "description",
            "",
            1.5,
            true,
            None,
            &controls(),
            Some(shot.clone()),
        );
        assert_eq!(report.screenshot, Some(shot));
    }

    #[test]
    fn controls_json_round_trips_the_panel_values() {
        let map = controls_json(&controls());
        assert!((map["band_height"].as_f64().unwrap() - 0.45).abs() < 1e-6);
        assert_eq!(map["uniform_measures"], json!(true));
        assert_eq!(map["ink_color"], json!("#000000"));
    }
}
