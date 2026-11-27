//! Structured feedback shared by every Scoreline surface.
//!
//! The preview window and the hosted web app both let a reviewer stop
//! playback and flag what they saw. The same report shape is written
//! locally (a JSON file plus a human-readable Markdown summary and a
//! screenshot) and posted to the hosted API, so a report made in either
//! place carries the information needed to reproduce it:
//!
//! * what the reviewer saw and where (title, description, contact);
//! * which score/recording/render and playback instant it happened at;
//! * the aligned notes sounding at that instant and their measures;
//! * the render/look settings and any surface-specific diagnostics;
//! * an optional PNG of the frozen frame.
//!
//! The crate is deliberately free of GUI, HTTP and filesystem-layout
//! assumptions: [`LocalReportStore`] is the desktop default, while the
//! hosted service stores the same [`FeedbackReport`] through its own
//! object storage and database. Both paths render the same Markdown.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The report schema version. Bump when a field's meaning changes in a
/// way older readers can't infer from its absence.
pub const SCHEMA_VERSION: u32 = 1;

/// What the reviewer is filing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackKind {
    /// Something in the produced video/preview is wrong.
    Issue,
    /// A request for a feature that doesn't exist yet. Serialized as
    /// `feature` (the hosted API and web client use that spelling).
    #[serde(rename = "feature")]
    FeatureRequest,
}

impl FeedbackKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::FeatureRequest => "feature",
        }
    }

    /// Directory/file prefix used by the local store.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::FeatureRequest => "feature-request",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Issue => "Issue report",
            Self::FeatureRequest => "Feature request",
        }
    }
}

impl fmt::Display for FeedbackKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.title())
    }
}

/// One file that was part of the session, described without assuming
/// the reviewer's filesystem is visible to whoever reads the report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileInfo {
    /// Original filename as the user knows it.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

impl FileInfo {
    pub fn from_path(path: &Path) -> Self {
        Self {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            path: Some(path.display().to_string()),
            size_bytes: fs::metadata(path).ok().map(|meta| meta.len()),
        }
    }

    /// Hosted callers know the original name and size from the asset
    /// row; they never see a server path.
    pub fn from_name_size(name: impl Into<String>, size_bytes: Option<u64>) -> Self {
        Self {
            name: name.into(),
            path: None,
            size_bytes,
        }
    }
}

/// Build identity of the surface that filed the report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    /// A short surface label: `preview`, `web`, `cli`.
    pub surface: String,
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
}

impl AppInfo {
    /// The running binary's identity. `surface` names the GUI/entry
    /// point so the hosted API can tell a desktop preview from the web
    /// app without guessing from the file paths.
    pub fn current(surface: impl Into<String>) -> Self {
        Self {
            name: "Scoreline".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            surface: surface.into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            build: option_env!("SCORELINE_BUILD").map(str::to_owned),
        }
    }
}

/// Where the report came from and what it was looking at.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SourceInfo {
    /// Project / render identifiers, when the surface has them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<FileInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<FileInfo>,
    /// Render settings / status as the web app knew them. The desktop
    /// preview leaves this empty and fills `diagnostics` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render: Option<Value>,
}

/// One printed note that was sounding at the frozen instant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveNote {
    pub pitch: u8,
    pub pitch_name: String,
    pub audio_start: f64,
    pub audio_end: f64,
    pub score_start: f64,
    pub score_end: f64,
    pub confidence: f32,
    pub velocity: u8,
    pub track: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure_index: Option<usize>,
}

/// The playback instant the reviewer stopped at.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlaybackSnapshot {
    /// Audio/video time in seconds.
    pub time: f64,
    /// Total recording duration, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    /// The score-time instant the alignment maps this playback time to,
    /// when the surface can derive it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_time: Option<f64>,
    /// Zero-based global measure index in the transcribed score.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure_index: Option<usize>,
    /// Human label for that measure (e.g. `m79`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure_label: Option<String>,
    /// The paper's strip coordinate at this instant (preview only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paper_x: Option<f32>,
    /// Fixed playhead position as a fraction of the band width.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playhead_fraction: Option<f32>,
    /// Whether playback was paused when the report was captured.
    pub paused: bool,
    /// The notes sounding at `time`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_notes: Vec<ActiveNote>,
    /// The live look panel's settings, as a JSON object.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub controls: Map<String, Value>,
}

/// A frozen frame, embedded so the report is self-contained.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Screenshot {
    pub mime: String,
    pub width: u32,
    pub height: u32,
    /// Standard base64 (no data-URL prefix).
    pub data_base64: String,
}

impl Screenshot {
    /// Wraps already-encoded PNG bytes as an attachment. The caller
    /// encodes so the feedback crate stays independent of an image
    /// codec (the preview and web app both supply PNG).
    pub fn png(width: u32, height: u32, png_bytes: &[u8]) -> Self {
        Self {
            mime: "image/png".into(),
            width,
            height,
            data_base64: base64::engine::general_purpose::STANDARD.encode(png_bytes),
        }
    }

    pub fn decode(&self) -> Result<Vec<u8>, FeedbackError> {
        base64::engine::general_purpose::STANDARD
            .decode(self.data_base64.as_bytes())
            .map_err(|error| FeedbackError::Screenshot(format!("invalid base64: {error}")))
    }
}

/// One complete report. Everything optional is omitted from the JSON
/// when absent, so an older or minimal surface produces a clean file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeedbackReport {
    pub schema: u32,
    pub id: String,
    pub kind: FeedbackKind,
    pub created_at: String,
    pub title: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<String>,
    pub app: AppInfo,
    pub source: SourceInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback: Option<PlaybackSnapshot>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub diagnostics: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<Screenshot>,
}

impl FeedbackReport {
    /// A new report with a collision-resistant id and the current UTC
    /// time. `surface` labels the entry point (`preview`, `web`, …).
    pub fn new(
        kind: FeedbackKind,
        surface: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        let now = Utc::now();
        let stamp = now.timestamp_millis();
        let unique = std::process::id();
        Self {
            schema: SCHEMA_VERSION,
            id: format!("{stamp:x}-{unique:x}"),
            kind,
            created_at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
            title: title.into(),
            description: description.into(),
            contact: None,
            app: AppInfo::current(surface),
            source: SourceInfo::default(),
            playback: None,
            diagnostics: Map::new(),
            screenshot: None,
        }
    }

    /// Adds a diagnostic value under `key`; `None` removes it.
    pub fn set_diagnostic(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        self.diagnostics.insert(key.into(), value.into());
    }

    /// A filesystem-safe stem for this report.
    pub fn file_stem(&self) -> String {
        let stamp = self
            .created_at
            .chars()
            .filter(|ch| ch.is_ascii_digit())
            .collect::<String>();
        let stamp = if stamp.len() >= 14 {
            format!("{}-{}", &stamp[..8], &stamp[8..14])
        } else {
            stamp
        };
        format!("{stamp}-{}-{}", self.kind.slug(), slug(&self.title))
    }

    /// The human-readable report, written next to the JSON. Kept
    /// deliberately plain: it is meant to be pasted into an issue or
    /// read in a terminal.
    pub fn to_markdown(&self) -> String {
        render_markdown(self)
    }
}

/// Where a report was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredReport {
    pub json: PathBuf,
    pub markdown: PathBuf,
    pub screenshot: Option<PathBuf>,
}

/// A directory-backed report store — the desktop/CLI default. The
/// hosted service uses the same report shape but writes through its
/// object storage instead.
#[derive(Debug, Clone)]
pub struct LocalReportStore {
    root: PathBuf,
}

impl LocalReportStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `SCORELINE_FEEDBACK_DIR`, else the per-user data directory:
    /// `$XDG_DATA_HOME/scoreline/feedback` (Linux), `~/Library/...`
    /// (macOS), `%APPDATA%\scoreline\feedback` (Windows).
    pub fn from_env() -> Self {
        if let Some(dir) = std::env::var_os("SCORELINE_FEEDBACK_DIR") {
            return Self::new(dir);
        }
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("."));
        Self::new(base.join("scoreline").join("feedback"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Writes `report.json`, `report.md` and (when present) a decoded
    /// `screenshot.png` under one directory named for the report.
    pub fn write(&self, report: &FeedbackReport) -> Result<StoredReport, FeedbackError> {
        let dir = self.root.join(report.file_stem());
        fs::create_dir_all(&dir).map_err(|error| FeedbackError::Io {
            path: dir.clone(),
            source: error,
        })?;

        let json = dir.join("report.json");
        let pretty = serde_json::to_vec_pretty(report)
            .map_err(|error| FeedbackError::Serialize(error.to_string()))?;
        fs::write(&json, pretty).map_err(|error| FeedbackError::Io {
            path: json.clone(),
            source: error,
        })?;

        let markdown = dir.join("report.md");
        fs::write(&markdown, report.to_markdown()).map_err(|error| FeedbackError::Io {
            path: markdown.clone(),
            source: error,
        })?;

        let screenshot = match &report.screenshot {
            Some(shot) => {
                let path = dir.join("screenshot.png");
                fs::write(&path, shot.decode()?).map_err(|error| FeedbackError::Io {
                    path: path.clone(),
                    source: error,
                })?;
                Some(path)
            }
            None => None,
        };

        Ok(StoredReport {
            json,
            markdown,
            screenshot,
        })
    }
}

/// Everything the local store or a caller's HTTP layer can fail with.
#[derive(Debug)]
pub enum FeedbackError {
    Io { path: PathBuf, source: io::Error },
    Serialize(String),
    Screenshot(String),
    Transport(String),
}

impl fmt::Display for FeedbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Serialize(reason) => write!(f, "serializing the report: {reason}"),
            Self::Screenshot(reason) => write!(f, "screenshot: {reason}"),
            Self::Transport(reason) => write!(f, "sending the report: {reason}"),
        }
    }
}

impl std::error::Error for FeedbackError {}

/// Renders the Markdown review copy. Kept a free function so the
/// hosted service can render without constructing a local store.
pub fn render_markdown(report: &FeedbackReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {} — {}\n\n", report.kind.title(), report.title));
    out.push_str(&format!(
        "- **Filed:** {} (schema {})\n- **Report id:** `{}`\n- **Surface:** {} {} on {} {}\n",
        report.created_at,
        report.schema,
        report.id,
        report.app.name,
        report.app.version,
        report.app.os,
        report.app.arch,
    ));
    if let Some(build) = &report.app.build {
        out.push_str(&format!("- **Build:** {build}\n"));
    }
    if let Some(contact) = &report.contact {
        out.push_str(&format!("- **Contact:** {contact}\n"));
    }
    out.push('\n');

    out.push_str("## What happened\n\n");
    if report.description.trim().is_empty() {
        out.push_str("_No description supplied._\n\n");
    } else {
        out.push_str(report.description.trim());
        out.push_str("\n\n");
    }

    out.push_str("## Source\n\n");
    let source = &report.source;
    if let Some(project) = &source.project_name {
        out.push_str(&format!("- **Project:** {project}\n"));
    } else if let Some(project) = &source.project_id {
        out.push_str(&format!("- **Project id:** `{project}`\n"));
    }
    if let Some(render) = &source.render_id {
        out.push_str(&format!("- **Render id:** `{render}`\n"));
    }
    if let Some(score) = &source.score {
        out.push_str(&format!("- **Score:** {}\n", describe_file(score)));
    }
    if let Some(recording) = &source.recording {
        out.push_str(&format!("- **Recording:** {}\n", describe_file(recording)));
    }
    if let Some(render) = &source.render {
        out.push_str(&format!(
            "- **Render settings:**\n\n```json\n{}\n```\n",
            serde_json::to_string_pretty(render).unwrap_or_default()
        ));
    }
    if source.project_name.is_none()
        && source.project_id.is_none()
        && source.render_id.is_none()
        && source.score.is_none()
        && source.recording.is_none()
        && source.render.is_none()
    {
        out.push_str("_No source metadata supplied._\n");
    }
    out.push('\n');

    if let Some(playback) = &report.playback {
        out.push_str("## Playback at the stop point\n\n");
        out.push_str(&format!("- **Time:** {:.3} s", playback.time));
        if let Some(duration) = playback.duration {
            out.push_str(&format!(" of {duration:.3} s"));
        }
        out.push('\n');
        if let Some(score_time) = playback.score_time {
            out.push_str(&format!("- **Score time:** {score_time:.3} s\n"));
        }
        if let Some(label) = &playback.measure_label {
            out.push_str(&format!("- **Measure:** {label}\n"));
        }
        if let Some(index) = playback.measure_index {
            out.push_str(&format!("- **Measure index:** {index}\n"));
        }
        if let Some(x) = playback.paper_x {
            out.push_str(&format!("- **Paper strip x:** {x:.1} px\n"));
        }
        if let Some(fraction) = playback.playhead_fraction {
            out.push_str(&format!(
                "- **Playhead:** {:.0}% of the band\n",
                fraction * 100.0
            ));
        }
        out.push_str(&format!(
            "- **Paused when captured:** {}\n",
            if playback.paused { "yes" } else { "no" }
        ));
        out.push('\n');

        if !playback.active_notes.is_empty() {
            out.push_str("### Notes sounding then\n\n");
            out.push_str("| pitch | audio | score | confidence | measure |\n");
            out.push_str("|---|---|---|---|---|\n");
            for note in &playback.active_notes {
                out.push_str(&format!(
                    "| {} | {:.3}–{:.3} | {:.3}–{:.3} | {:.2} | {} |\n",
                    note.pitch_name,
                    note.audio_start,
                    note.audio_end,
                    note.score_start,
                    note.score_end,
                    note.confidence,
                    note.measure_index
                        .map(|index| format!("m{}", index + 1))
                        .unwrap_or_else(|| "—".into()),
                ));
            }
            out.push('\n');
        }

        if !playback.controls.is_empty() {
            out.push_str("### Look settings\n\n");
            out.push_str("```json\n");
            out.push_str(
                &serde_json::to_string_pretty(&Value::Object(playback.controls.clone()))
                    .unwrap_or_default(),
            );
            out.push_str("\n```\n\n");
        }
    }

    if !report.diagnostics.is_empty() {
        out.push_str("## Diagnostics\n\n");
        out.push_str("```json\n");
        out.push_str(
            &serde_json::to_string_pretty(&Value::Object(report.diagnostics.clone()))
                .unwrap_or_default(),
        );
        out.push_str("\n```\n\n");
    }

    if let Some(shot) = &report.screenshot {
        out.push_str("## Screenshot\n\n");
        out.push_str(&format!(
            "Frozen frame: {}×{} {} ({} base64 chars).\n\n",
            shot.width,
            shot.height,
            shot.mime,
            shot.data_base64.len()
        ));
        out.push_str("![screenshot](screenshot.png)\n\n");
    }

    out.push_str("---\n");
    out.push_str(&format!(
        "Generated by {} {}.\n",
        report.app.name, report.app.version
    ));
    out
}

fn describe_file(file: &FileInfo) -> String {
    match file.size_bytes {
        Some(size) => format!("{} ({})", file.name, human_bytes(size)),
        None => file.name.clone(),
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// A lowercase, hyphenated, filesystem-safe version of `text`.
fn slug(text: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
        if out.len() >= 60 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "report".into()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> FeedbackReport {
        let mut report = FeedbackReport::new(
            FeedbackKind::Issue,
            "preview",
            "Final chord lights late",
            "At 3:14 the last chord is still dark for half a second.",
        );
        report.contact = Some("tim@example.com".into());
        report.source = SourceInfo {
            score: Some(FileInfo::from_name_size("medley.pdf", Some(168_036))),
            recording: Some(FileInfo::from_name_size("Winter 1.mp4", Some(135_956_224))),
            render: Some(serde_json::json!({
                "style": "sheet",
                "preview": false,
                "opacity": 1.0,
            })),
            ..SourceInfo::default()
        };
        report.playback = Some(PlaybackSnapshot {
            time: 194.987,
            duration: Some(204.309),
            score_time: Some(131.5),
            measure_index: Some(84),
            measure_label: Some("m85".into()),
            paper_x: Some(29_800.0),
            playhead_fraction: Some(1.0 / 3.0),
            paused: true,
            active_notes: vec![ActiveNote {
                pitch: 65,
                pitch_name: "F4".into(),
                audio_start: 194.987,
                audio_end: 204.309,
                score_start: 131.5,
                score_end: 133.0,
                confidence: 0.91,
                velocity: 80,
                track: 0,
                measure_index: Some(84),
            }],
            controls: Map::new(),
        });
        report.set_diagnostic("notes", 590);
        report
    }

    #[test]
    fn json_round_trips_every_field() {
        let report = sample();
        let json = serde_json::to_string(&report).unwrap();
        let back: FeedbackReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, report);
    }

    #[test]
    fn markdown_carries_the_reproduction_facts() {
        let markdown = sample().to_markdown();
        assert!(markdown.contains("Final chord lights late"));
        assert!(markdown.contains("194.987"));
        assert!(markdown.contains("m85"));
        assert!(markdown.contains("F4"));
        assert!(markdown.contains("medley.pdf"));
        assert!(markdown.contains("notes"));
        assert!(markdown.contains("Render settings"));
        assert!(markdown.contains("\"style\": \"sheet\""));
    }

    #[test]
    fn kind_wire_names_match_the_hosted_api() {
        assert_eq!(serde_json::to_string(&FeedbackKind::Issue).unwrap(), "\"issue\"");
        assert_eq!(
            serde_json::to_string(&FeedbackKind::FeatureRequest).unwrap(),
            "\"feature\""
        );
        assert_eq!(FeedbackKind::FeatureRequest.as_str(), "feature");
        assert_eq!(
            serde_json::from_str::<FeedbackKind>("\"feature\"").unwrap(),
            FeedbackKind::FeatureRequest,
            "the hosted API and web client send 'feature'"
        );
    }

    #[test]
    fn file_stem_is_safe_and_readable() {
        let report = sample();
        let stem = report.file_stem();
        assert!(stem.contains("issue-final-chord-lights-late"), "{stem}");
        assert!(!stem.contains('/'));
        assert!(!stem.contains(' '));
    }

    #[test]
    fn local_store_writes_the_bundle() {
        let root = std::env::temp_dir().join(format!(
            "scoreline-feedback-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let store = LocalReportStore::new(&root);
        let mut report = sample();
        // 1×1 transparent PNG.
        report.screenshot = Some(Screenshot::png(
            1,
            1,
            &[
                0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H',
                b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
                0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78,
                0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, b'\xb4',
                0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', b'\xae', b'B', b'`', b'\x82',
            ],
        ));
        let stored = store.write(&report).unwrap();
        assert!(stored.json.is_file());
        assert!(stored.markdown.is_file());
        assert!(stored.screenshot.unwrap().is_file());
        let text = fs::read_to_string(&stored.json).unwrap();
        let back: FeedbackReport = serde_json::from_str(&text).unwrap();
        assert_eq!(back.title, report.title);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn screenshot_round_trips_base64() {
        let shot = Screenshot::png(2, 3, b"not really a png");
        assert_eq!(shot.decode().unwrap(), b"not really a png");
    }
}
