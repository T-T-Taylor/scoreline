//! The window front-end: the preview's frames shown live, from the
//! calling thread, with the egui look panel drawn over them.
//!
//! Window/surface state must stay where the event loop lives, and
//! winit's Linux event loop can't cross threads — so this module pins
//! everything display-side to the caller's thread: [`play`] blocks
//! there while the window runs; the decode→layout→paint loop ships
//! finished RGBA frames over a bounded mpsc from its own thread.
//! Pacing stays on the player side (the playback
//! [`crate::clock::Clock`]); the window keeps its own redraw cadence.
//!
//! Frames upload as plain CPU bytes (`queue.write_texture`) — the
//! renderer's offscreen pipeline is a separate device, and carrying
//! pixels between the two is a memcpy. At video resolutions that's
//! well under budget. The bounded channel holds a couple of frames in
//! flight so a slow presenter back-pressures instead of ballooning
//! memory. The window is fixed at the video's pixel size (resizes
//! would need rescaling, which v1 avoids).
//!
//! The look panel is the one GPU-side piece: egui runs on the same
//! device and surface as the frame uploads — egui-winit feeds it the
//! window events, and after each frame upload its primitives render
//! onto the same surface texture (`egui_wgpu::Renderer`, the
//! view-level piece; the higher-level `Painter` would want to own the
//! surface). Between player frames a surface texture doesn't survive
//! the present, so when the panel has something to show the last frame
//! re-uploads under the fresh UI; otherwise the window idles until the
//! player ships the next one. `H` toggles the panel.
//!
//! winit/wgpu glue: the display handle comes from the event loop
//! (`owned_display_handle`) — winit's `Window` only supplies a window
//! handle — so the *instance* is built with the display handle and the
//! surface is created in the window-handle-only [`wgpu::SurfaceTarget`]
//! shape.

use std::sync::mpsc::{self, SendError, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use egui_wgpu::{Renderer, RendererOptions, ScreenDescriptor};
use scoreline_core::{Color, StyleType};
use scoreline_feedback::{FeedbackKind, Screenshot};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::controls::Controls;
use crate::feedback::{screenshot_from_rgba, FeedbackSession, FeedbackSettings, SessionContext};
use crate::playback::Playback;
use crate::player::Preview;
use crate::PreviewError;

const FRAME_CHANNELS: usize = 4;
/// Frames allowed in flight from the player to the window: two covers
/// a scheduler hiccup behind a present; ~16 MiB at 1080p.
const CHANNEL_DEPTH: usize = 2;
/// How long the window idles between redraw checks when no frame is
/// queued and the panel has nothing to show — a no-op sleep, not a
/// CPU spin.
const IDLE_POLL: Duration = Duration::from_millis(2);
/// Inside [`PreviewError::Present`]'s text: the player kept painting
/// after the window went away (the user closed it mid-viewing).
/// Orderly, when the window itself also reports finished.
const WINDOW_CLOSED: &str = "WINDOW_CLOSED";
/// Inside [`PreviewError::Present`]'s text: the player finished and its
/// sender dropped — the window has shown every frame. Orderly.
const END_OF_PREVIEW: &str = "END_OF_PREVIEW";
/// Toggles the look panel. Picked up before the panel sees the event,
/// and skipped when a widget consumed the keystroke (a color field's
/// text entry owns the keyboard then).
const PANEL_TOGGLE_KEY: KeyCode = KeyCode::KeyH;

/// One finished, composited frame in transit. The RGBA bytes are
/// straight alpha in the video's native channel order — the window
/// flips them for BGRA swapchains, then keeps the upload-ready copy
/// for panel redraws.
struct PresentedFrame {
    rgba: Vec<u8>,
    size: (u32, u32),
    time: f64,
    /// The paper's strip coordinate at this frame, when the style has
    /// one. Feedback reports record it with the frozen frame.
    paper_x: Option<f32>,
}

/// The player-side end of the window: implements
/// [`crate::player::Presenter`] by sending frames across the channel.
/// Dropping it (the preview loop finishing) closes the channel; the
/// window drains what's queued and exits.
struct FrameSender {
    sender: mpsc::SyncSender<PresentedFrame>,
}

impl crate::player::Presenter for FrameSender {
    fn present(&mut self, rgba: &[u8], size: (u32, u32), time: f64) -> Result<(), PreviewError> {
        self.present_with_paper(rgba, size, time, None)
    }

    fn present_with_paper(
        &mut self,
        rgba: &[u8],
        size: (u32, u32),
        time: f64,
        paper_x: Option<f32>,
    ) -> Result<(), PreviewError> {
        self.sender
            .send(PresentedFrame {
                rgba: rgba.to_vec(),
                size,
                time,
                paper_x,
            })
            .map_err(|SendError(_)| {
                PreviewError::Present(format!("{WINDOW_CLOSED}: nobody is showing frames"))
            })
    }
}

/// Runs the whole preview (window + player) and blocks the current
/// thread until the window closes or the recording ends. The user
/// interface belongs to the calling thread; the player gets its own.
///
/// The look panel is installed here — seeded from the preview's config
/// — so both sides share one set of knobs.
///
/// The returned verdict: an error from whichever side failed first.
/// Closing the window mid-playback is a clean exit, not an error.
pub fn play(preview: Preview) -> Result<(), PreviewError> {
    // The window is sized to the video's pixels so frame uploads are
    // one-to-one; the player's decoder yields exactly this size — the
    // mismatch check in `redraw` is just a safety net.
    let size = video_size(&preview.video_path)?;
    let event_loop = EventLoop::new()
        .map_err(|error| PreviewError::Present(format!("can't open a display: {error}")))?;

    // The look panel's knobs, shared with the player thread below.
    // Panel visibility starts with the style whose look it edits.
    let controls = Controls::from_config(&preview.config, preview.uniform_measures);
    let show_panel = preview.config.style == StyleType::Horizontal;
    let playback = preview.playback.clone();
    let feedback = FeedbackUi::new(FeedbackSession::new(
        FeedbackSettings::from_env(),
        SessionContext::from_preview(&preview),
    ));
    let mut preview = preview;
    preview.controls = Some(controls.clone());

    let (frame_sender, frame_receiver) = mpsc::sync_channel::<PresentedFrame>(CHANNEL_DEPTH);
    let player = std::thread::Builder::new()
        .name("scoreline-preview-player".into())
        .spawn(move || {
            let mut presenter = FrameSender {
                sender: frame_sender,
            };
            crate::player::run(preview, &mut presenter)
        })
        .map_err(|error| PreviewError::Present(format!("can't start player thread: {error}")))?;

    let mut app = WindowApp {
        state: None,
        size,
        receiver: frame_receiver,
        verdict: None,
        closed: false,
        controls,
        show_panel,
        playback,
        feedback: Some(feedback),
    };
    // run_app owns control until the window closes; whatever happened
    // inside is already in `app.verdict` (surface failures included).
    let _ = event_loop.run_app(&mut app);
    let window_result = app
        .verdict
        .ok_or_else(|| PreviewError::Present("the window ran without settling a verdict".into()))?;

    // The player's own error carries real failures even when the
    // window only saw an orderly channel close.
    let player_result = join_player(player);
    match (player_result, window_result) {
        (Err(PreviewError::Present(reason)), Ok(())) if reason.contains(WINDOW_CLOSED) => {
            // The user closed the window mid-playback. Clean.
            Ok(())
        }
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn video_size(path: &std::path::Path) -> Result<(u32, u32), PreviewError> {
    let info = scoreline_video_io::probe::probe(path)
        .map_err(|error| PreviewError::Video(error.to_string()))?;
    let video = info
        .video()
        .ok_or_else(|| PreviewError::Video(format!("'{}' has no video stream", path.display())))?;
    Ok((video.width, video.height))
}

fn join_player(player: JoinHandle<Result<(), PreviewError>>) -> Result<(), PreviewError> {
    match player.join() {
        Ok(result) => result,
        Err(panic) => Err(PreviewError::Present(format!(
            "the preview player panicked: {panic:?}"
        ))),
    }
}

/// The calling thread's brain; surface state exists after `resumed`.
struct WindowApp {
    state: Option<WindowState>,
    size: (u32, u32),
    receiver: mpsc::Receiver<PresentedFrame>,
    verdict: Option<Result<(), PreviewError>>,
    /// Set once a verdict is recorded, so cleanup paths can't record twice.
    closed: bool,
    controls: Controls,
    show_panel: bool,
    playback: Playback,
    /// Taken by `resumed` when the window state is built.
    feedback: Option<FeedbackUi>,
}

impl WindowApp {
    /// Settles the run: one verdict, then the loop shuts down.
    fn finish(&mut self, event_loop: &ActiveEventLoop, verdict: Result<(), PreviewError>) {
        if !self.closed {
            self.verdict = Some(verdict);
            self.closed = true;
        }
        event_loop.exit();
    }
}

impl ApplicationHandler for WindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let Some(feedback) = self.feedback.take() else {
            self.finish(
                event_loop,
                Err(PreviewError::Present(
                    "the window resumed after its feedback state was already installed".into(),
                )),
            );
            return;
        };
        let state = match WindowState::new(
            event_loop,
            self.size,
            &self.controls,
            self.show_panel,
            feedback,
            self.playback.clone(),
        ) {
            Ok(state) => state,
            Err(error) => {
                self.finish(event_loop, Err(error));
                return;
            }
        };
        state.window.request_redraw();
        self.state = Some(state);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(state) = self.state.as_mut() else {
            return;
        };
        if id != state.window.id() {
            return;
        }

        // The panel sees every event first; a repaint answer means it
        // changed under this event (hover, focus, drag) and wants a
        // present of the last frame with fresh UI.
        let response = state.egui_winit.on_window_event(&state.window, &event);
        state.ui_dirty |= response.repaint;

        match event {
            WindowEvent::CloseRequested => self.finish(event_loop, Ok(())),
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed && !response.consumed {
                    match event.physical_key {
                        PhysicalKey::Code(PANEL_TOGGLE_KEY) => {
                            state.show_panel = !state.show_panel;
                            state.ui_dirty = true;
                        }
                        // Space pauses/resumes; while a feedback form is
                        // open its text fields own the keyboard.
                        PhysicalKey::Code(KeyCode::Space)
                            if !state.feedback.as_ref().is_some_and(FeedbackUi::is_open) =>
                        {
                            state.playback.toggle();
                            state.ui_dirty = true;
                        }
                        PhysicalKey::Code(KeyCode::KeyI)
                            if !state.feedback.as_ref().is_some_and(FeedbackUi::is_open) =>
                        {
                            state.open_feedback(FeedbackKind::Issue);
                        }
                        PhysicalKey::Code(KeyCode::KeyR)
                            if !state.feedback.as_ref().is_some_and(FeedbackUi::is_open) =>
                        {
                            state.open_feedback(FeedbackKind::FeatureRequest);
                        }
                        _ => {}
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                if self.closed {
                    return;
                }
                match state.redraw(&self.receiver) {
                    Ok(()) => state.window.request_redraw(),
                    Err(PreviewError::Present(reason)) if reason.contains(END_OF_PREVIEW) => {
                        self.finish(event_loop, Ok(()))
                    }
                    Err(error) => self.finish(event_loop, Err(error)),
                }
            }
            _ => {}
        }
    }
}

/// What the look panel asked for this frame. The action is applied
/// after the egui pass, when the panel's borrow of the window state is
/// over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelAction {
    None,
    TogglePause,
    FlagIssue,
    FeatureRequest,
}

/// The feedback form's state. Opening one pauses the preview and
/// freezes the frame, so the report's timestamp and screenshot describe
/// the same instant even if the reviewer types for a while.
struct FeedbackForm {
    kind: FeedbackKind,
    title: String,
    description: String,
    contact: String,
    attach_screenshot: bool,
    screenshot: Option<Screenshot>,
    /// The instant and paper column frozen when the form opened, kept
    /// separate from the live frame so a frame already in flight can't
    /// change the report under the reviewer.
    time: f64,
    paper_x: Option<f32>,
    /// Whether playback was running when the form opened; saving or
    /// cancelling resumes only if the reviewer hadn't paused manually.
    resume_after: bool,
}

/// The preview's feedback UI: the form, the last submission status,
/// and the report builder/store shared with the hosted API shape.
struct FeedbackUi {
    session: FeedbackSession,
    form: Option<FeedbackForm>,
    status: Option<String>,
}

impl FeedbackUi {
    fn new(session: FeedbackSession) -> Self {
        Self {
            session,
            form: None,
            status: None,
        }
    }

    fn status_text(&self) -> Option<&str> {
        self.status.as_deref()
    }

    fn is_open(&self) -> bool {
        self.form.is_some()
    }

    /// Opens the form at the frozen frame. The screenshot is encoded
    /// now, while `frame` is the exact frame the reviewer saw.
    fn open(
        &mut self,
        kind: FeedbackKind,
        playback: &Playback,
        time: f64,
        frame: Option<&PresentedFrame>,
        need_swap: bool,
    ) {
        let resume_after = !playback.is_paused();
        playback.pause();
        let paper_x = frame.and_then(|frame| frame.paper_x);
        let screenshot = frame.and_then(|frame| {
            let mut rgba = frame.rgba.clone();
            if need_swap {
                // `last_frame` is upload-ready (BGRA on BGRA
                // swapchains); the report needs straight RGBA.
                swap_to_bgra(&mut rgba);
            }
            match screenshot_from_rgba(&rgba, frame.size.0, frame.size.1) {
                Ok(shot) => Some(shot),
                Err(reason) => {
                    self.status = Some(format!("could not capture the frame: {reason}"));
                    None
                }
            }
        });
        self.form = Some(FeedbackForm {
            kind,
            title: String::new(),
            description: String::new(),
            contact: String::new(),
            attach_screenshot: screenshot.is_some(),
            screenshot,
            time,
            paper_x,
            resume_after,
        });
        if self
            .status
            .as_deref()
            .is_some_and(|status| status.starts_with("could not"))
        {
            // Keep the capture error visible; otherwise clear the last
            // submission's status for the fresh form.
        } else {
            self.status = None;
        }
        let _ = time;
    }

    fn cancel(&mut self, playback: &Playback) {
        if let Some(form) = self.form.take() {
            if form.resume_after {
                playback.resume();
            }
        }
    }

    /// Draws the modal form. Submission happens here; the caller owns
    /// the frozen frame's time/paper coordinate and look settings.
    #[allow(clippy::too_many_arguments)]
    fn draw_dialog(
        &mut self,
        ctx: &egui::Context,
        controls: &Controls,
        playback: &Playback,
    ) {
        let Some(form) = &mut self.form else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        egui::Window::new(form.kind.title())
            .collapsible(false)
            .resizable(true)
            .default_width(480.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "Playback is frozen at {:.3} s. The report captures this frame, \
                         the notes sounding here and the look settings.",
                        form.time
                    ))
                    .weak(),
                );
                ui.add_space(4.0);
                ui.label("Summary");
                ui.add(
                    egui::TextEdit::singleline(&mut form.title)
                        .hint_text("e.g. the final chord lights half a second late")
                        .desired_width(f32::INFINITY),
                );
                ui.label(match form.kind {
                    FeedbackKind::Issue => "What did you see?",
                    FeedbackKind::FeatureRequest => "What would you like?",
                });
                ui.add(
                    egui::TextEdit::multiline(&mut form.description)
                        .hint_text(match form.kind {
                            FeedbackKind::Issue => "What is wrong, and where?",
                            FeedbackKind::FeatureRequest => "What would make this better?",
                        })
                        .desired_rows(6)
                        .desired_width(f32::INFINITY),
                );
                ui.label("Contact (optional)");
                ui.add(
                    egui::TextEdit::singleline(&mut form.contact)
                        .hint_text("email or handle, if you want a reply")
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                if form.screenshot.is_some() {
                    ui.checkbox(
                        &mut form.attach_screenshot,
                        "Attach the frozen frame (screenshot.png)",
                    );
                } else {
                    ui.label(egui::RichText::new("No frame captured for this report.").weak());
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Save report").clicked() {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if cancel {
            self.cancel(playback);
            return;
        }
        if !save {
            return;
        }
        let Some(form) = self.form.take() else {
            return;
        };
        let controls = controls.snapshot();
        let report = self.session.capture(
            form.kind,
            &form.title,
            &form.description,
            &form.contact,
            form.time,
            true,
            form.paper_x,
            &controls,
            form.attach_screenshot.then_some(form.screenshot).flatten(),
        );
        match self.session.submit(&report) {
            Ok(submission) => {
                self.status = Some(format!(
                    "{} — {} — {}",
                    form.kind.title(),
                    submission.remote.describe(),
                    submission.stored.markdown.display()
                ));
            }
            Err(error) => {
                self.status = Some(format!("could not save the report: {error}"));
            }
        }
        if form.resume_after {
            playback.resume();
        }
    }
}

struct WindowState {
    window: Arc<Window>,
    device: wgpu::Device,
    surface: wgpu::Surface<'static>,
    queue: wgpu::Queue,
    size: (u32, u32),
    /// Frames arrive as straight RGBA8; when the swapchain runs BGRA,
    /// channels are flipped in the frame copy before upload (see
    /// [`swap_to_bgra`]). [`WindowState::last_frame`] holds post-flip
    /// bytes.
    frame_need_swap: bool,
    /// The newest composited frame, upload-ready. Surface textures
    /// don't survive a present, so panel-only redraws re-upload it.
    last_frame: Option<PresentedFrame>,
    /// Set by window events the panel reacts to; forces presenting the
    /// last frame even before the player ships a new one. Cleared
    /// after a present.
    ui_dirty: bool,
    /// Panel visibility; `H` toggles, starts on for sheet runs.
    show_panel: bool,
    egui_ctx: egui::Context,
    egui_winit: egui_winit::State,
    egui_renderer: Renderer,
    controls: Controls,
    feedback: Option<FeedbackUi>,
    playback: Playback,
}

impl WindowState {
    fn new(
        event_loop: &ActiveEventLoop,
        size: (u32, u32),
        controls: &Controls,
        show_panel: bool,
        feedback: FeedbackUi,
        playback: Playback,
    ) -> Result<Self, PreviewError> {
        let attributes = Window::default_attributes()
            .with_title("scoreline preview")
            .with_inner_size(winit::dpi::PhysicalSize::new(size.0, size.1))
            .with_resizable(false);
        let window = event_loop
            .create_window(attributes)
            .map_err(|error| PreviewError::Present(format!("can't create window: {error}")))?;
        let window = Arc::new(window);

        // winit's Window supplies only a window handle; the display
        // handle lives on the event loop, so the instance takes it and
        // the surface is created window-handle-only.
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle(
            Box::new(event_loop.owned_display_handle()),
        ));
        let surface = instance
            .create_surface(wgpu::SurfaceTarget::from_window_without_display(
                Arc::clone(&window),
            ))
            .map_err(|error| PreviewError::Present(format!("can't create surface: {error}")))?;
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .map_err(|_| PreviewError::NoAdapter)?;
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .map_err(|error| PreviewError::Present(format!("can't open GPU device: {error}")))?;

        let capabilities = surface.get_capabilities(&adapter);
        // Frames arrive as RGBA8 bytes, so a matching RGBA8 swapchain
        // uploads with no work; otherwise keep the device's preferred
        // format and flip channels per frame. The egui renderer gets
        // the same format — it draws natively on the GPU.
        let swap_format = capabilities
            .formats
            .iter()
            .copied()
            .find(|format| *format == wgpu::TextureFormat::Rgba8Unorm)
            .unwrap_or_else(|| {
                capabilities
                    .formats
                    .first()
                    .copied()
                    .unwrap_or(wgpu::TextureFormat::Bgra8Unorm)
            });
        // Sized exactly to the video: the surface is fixed (the window
        // isn't resizable), so presentation never rescales.
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST,
            format: swap_format,
            width: size.0,
            height: size.1,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: capabilities.alpha_modes[0],
            color_space: wgpu::SurfaceColorSpace::Auto,
            view_formats: vec![],
        };
        surface.configure(&device, &surface_config);

        let egui_ctx = egui::Context::default();
        let egui_winit = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            None, // pixels per point: follow the window's scale factor
            None, // theme: follow the system
            None, // max texture side: the device's own limits
        );
        let egui_renderer = Renderer::new(&device, swap_format, RendererOptions::default());

        Ok(Self {
            window,
            device,
            surface,
            queue,
            size,
            frame_need_swap: swap_format != wgpu::TextureFormat::Rgba8Unorm,
            last_frame: None,
            ui_dirty: false,
            show_panel,
            egui_ctx,
            egui_winit,
            egui_renderer,
            controls: controls.clone(),
            feedback: Some(feedback),
            playback,
        })
    }

    /// Presents one turn: pull a queued player frame if there is one,
    /// upload it, draw the panel over it, present. With no new frame
    /// and an idle panel this sleeps instead — the orderly
    /// end-of-preview marker goes out as [`END_OF_PREVIEW`]'s text.
    fn redraw(&mut self, receiver: &mpsc::Receiver<PresentedFrame>) -> Result<(), PreviewError> {
        match receiver.try_recv() {
            Ok(frame) => {
                if frame.size != self.size {
                    return Err(PreviewError::Present(format!(
                        "frame {}x{} doesn't fit the {}x{} surface",
                        frame.size.0, frame.size.1, self.size.0, self.size.1
                    )));
                }
                // A frame already in flight when the reviewer paused must
                // not replace the frozen picture: the report's time,
                // column and screenshot all describe the pause instant.
                if !(self.playback.is_paused() && self.last_frame.is_some()) {
                    let mut rgba = frame.rgba;
                    if self.frame_need_swap {
                        swap_to_bgra(&mut rgba);
                    }
                    self.last_frame = Some(PresentedFrame {
                        rgba,
                        size: frame.size,
                        time: frame.time,
                        paper_x: frame.paper_x,
                    });
                }
            }
            Err(TryRecvError::Empty) => {
                if !self.ui_dirty {
                    // Not late — the player paces frames; poll again
                    // shortly. An event-marked dirty flag skips this:
                    // the panel re-presents the last frame at once.
                    std::thread::sleep(IDLE_POLL);
                    return Ok(());
                }
            }
            Err(TryRecvError::Disconnected) => {
                return Err(PreviewError::Present(END_OF_PREVIEW.into()));
            }
        }
        let Some(frame) = &self.last_frame else {
            // No frame has ever arrived; the player is still decoding.
            std::thread::sleep(IDLE_POLL);
            return Ok(());
        };

        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            // A minimized (occluded) or contended surface skips the
            // frame — the next redraw tries again.
            wgpu::CurrentSurfaceTexture::Occluded | wgpu::CurrentSurfaceTexture::Timeout => {
                return Ok(());
            }
            other => {
                // A fixed-size window shouldn't hit the remaining
                // states, so surface them.
                return Err(PreviewError::Present(format!("swapchain: {other:?}")));
            }
        };
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(self.size.0 * FRAME_CHANNELS as u32),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: self.size.0,
                height: self.size.1,
                depth_or_array_layers: 1,
            },
        );
        self.draw_ui(&texture);
        self.queue.present(texture);
        self.ui_dirty = false;
        Ok(())
    }

    /// Opens the feedback form at the currently frozen frame. Called
    /// from the panel button and the I/R shortcuts.
    fn open_feedback(&mut self, kind: FeedbackKind) {
        let time = self.last_frame.as_ref().map_or(0.0, |frame| frame.time);
        if let Some(feedback) = self.feedback.as_mut() {
            feedback.open(
                kind,
                &self.playback,
                time,
                self.last_frame.as_ref(),
                self.frame_need_swap,
            );
        }
        self.ui_dirty = true;
    }

    /// Runs the egui panel and paints it onto `texture`'s view — after
    /// the video frame went in, before the present.
    fn draw_ui(&mut self, texture: &wgpu::SurfaceTexture) {
        let raw_input = self.egui_winit.take_egui_input(&self.window);
        let controls = self.controls.clone();
        let show_panel = self.show_panel;
        let playback = self.playback.clone();
        let frame_time = self.last_frame.as_ref().map_or(0.0, |frame| frame.time);
        let mut feedback = self
            .feedback
            .take()
            .expect("the window state owns its feedback session");
        let feedback_status = feedback.status_text().map(str::to_owned);
        // While a report form is open the look panel is hidden: its
        // widgets (and the pause button) would otherwise change the
        // frozen frame's settings or restart playback underneath the
        // report being written.
        let form_open = feedback.is_open();
        let mut action = PanelAction::None;
        let output = self.egui_ctx.run_ui(raw_input, |ui| {
            if show_panel && !form_open {
                action = controls_panel(
                    ui,
                    &controls,
                    frame_time,
                    &playback,
                    feedback_status.as_deref(),
                );
            }
            feedback.draw_dialog(ui.ctx(), &controls, &playback);
        });
        self.feedback = Some(feedback);
        match action {
            PanelAction::None => {}
            PanelAction::TogglePause => {
                self.playback.toggle();
                self.ui_dirty = true;
            }
            PanelAction::FlagIssue => self.open_feedback(FeedbackKind::Issue),
            PanelAction::FeatureRequest => self.open_feedback(FeedbackKind::FeatureRequest),
        }
        self.egui_winit
            .handle_platform_output(&self.window, output.platform_output);
        for (id, deltas) in &output.textures_delta.set {
            for delta in deltas {
                self.egui_renderer
                    .update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        let paint_jobs = self
            .egui_ctx
            .tessellate(output.shapes, output.pixels_per_point);

        let view = texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("preview-ui"),
            });
        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("preview-egui"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    // Load: the uploaded frame stays; the panel draws
                    // over it.
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let screen = ScreenDescriptor {
                size_in_pixels: [self.size.0, self.size.1],
                pixels_per_point: output.pixels_per_point,
            };
            self.egui_renderer
                .render(&mut pass.forget_lifetime(), &paint_jobs, &screen);
        }
        self.queue.submit([encoder.finish()]);
        for id in &output.textures_delta.free {
            self.egui_renderer.free_texture(id);
        }
    }
}

/// The look panel: highlight/ink/paper/line colors, paper opacity,
/// fades and smoke, band placement, the uniform-measures toggle.
/// Widgets edit a local [`ControlsState`]; anything changed commits
/// through [`Controls::edit`], and the player picks it up on its next
/// frame (uniform measures takes a strip rebuild, a second or two).
fn controls_panel(
    ui: &mut egui::Ui,
    controls: &Controls,
    frame_time: f64,
    playback: &Playback,
    feedback_status: Option<&str>,
) -> PanelAction {
    let mut action = PanelAction::None;
    egui::Panel::left("look")
        .resizable(false)
        .show(ui, |ui| {
            ui.add_space(6.0);
            ui.heading("scoreline");
            ui.label(egui::RichText::new(format!("t = {frame_time:.2} s")).weak());
            ui.separator();

            let mut state = controls.snapshot();
            let mut changed = false;

            egui::Grid::new("look-grid")
                .num_columns(2)
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    // Highlight colors: one swatch per track, cycles
                    // when tracks outnumber them.
                    ui.label("highlights");
                    ui.horizontal(|ui| {
                        for index in 0..state.note_colors.len() {
                            let mut swatch = state.note_colors[index];
                            if color_row(ui, &mut swatch) {
                                state.note_colors[index] = swatch;
                                changed = true;
                            }
                            if state.note_colors.len() > 1
                                && ui
                                    .small_button("−")
                                    .on_hover_text("remove this highlight color")
                                    .clicked()
                            {
                                state.note_colors.remove(index);
                                changed = true;
                            }
                        }
                        if ui
                            .small_button("+")
                            .on_hover_text("another highlight color (another hand/track)")
                            .clicked()
                        {
                            let last = state.note_colors.last().copied().unwrap_or(Color::rgb(
                                0.25, 0.82, 0.65,
                            ));
                            state.note_colors.push(last);
                            changed = true;
                        }
                    });
                    ui.end_row();

                    ui.label("ink");
                    if color_row(ui, &mut state.ink_color) {
                        changed = true;
                    }
                    ui.end_row();

                    // Staff lines follow the ink unless overridden.
                    ui.label("staff lines");
                    ui.horizontal(|ui| {
                        let mut override_line = state.line_color.is_some();
                        if ui.checkbox(&mut override_line, "").changed() {
                            state.line_color =
                                if override_line { Some(state.ink_color) } else { None };
                            changed = true;
                        }
                        if let Some(line) = state.line_color.as_mut() {
                            if color_row(ui, line) {
                                changed = true;
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("paper");
                    if color_row(ui, &mut state.paper_color) {
                        changed = true;
                    }
                    ui.end_row();

                    changed |= slider_row(
                        ui,
                        "paper opacity",
                        &mut state.paper_opacity,
                        0.0..=1.0,
                    );
                    changed |= slider_row(
                        ui,
                        "band opacity",
                        &mut state.band_opacity,
                        0.0..=1.0,
                    );
                    changed |= slider_row(ui, "edge fade", &mut state.edge_fade, 0.0..=0.45);
                    changed |= slider_row(ui, "smoke", &mut state.smoke, 0.0..=1.0);
                    changed |= slider_row(ui, "band top", &mut state.band_y, 0.0..=1.0);
                    changed |= slider_row(
                        ui,
                        "band height",
                        &mut state.band_height,
                        0.05..=1.0,
                    );

                    ui.label("uniform measures");
                    if ui
                        .checkbox(&mut state.uniform_measures, "")
                        .on_hover_text("re-lay measures to widths proportional to their duration (rebuilds the strip)")
                        .changed()
                    {
                        changed = true;
                    }
                    ui.end_row();
                });

            if changed {
                controls.edit(|live| *live = state);
            }

            ui.separator();
            let pause_label = if playback.is_paused() {
                "▶ resume"
            } else {
                "⏸ pause"
            };
            if ui
                .add_sized([180.0, 26.0], egui::Button::new(pause_label))
                .clicked()
            {
                action = PanelAction::TogglePause;
            }
            if ui
                .add_sized([180.0, 26.0], egui::Button::new("stop & flag issue"))
                .on_hover_text("freeze the preview here and file a report (I)")
                .clicked()
            {
                action = PanelAction::FlagIssue;
            }
            if ui
                .add_sized([180.0, 26.0], egui::Button::new("request a feature"))
                .on_hover_text("tell us what would make this better (R)")
                .clicked()
            {
                action = PanelAction::FeatureRequest;
            }
            if let Some(status) = feedback_status {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(status).weak().small());
            }
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("space pause · I issue · R request · H panel")
                    .weak()
                    .small(),
            );
        });
    action
}

/// A labeled color-edit grid row's widget; true when edited.
fn color_row(ui: &mut egui::Ui, color: &mut Color) -> bool {
    let mut swatch = color32_of(color);
    let changed = ui.color_edit_button_srgba(&mut swatch).changed();
    if changed {
        *color = color_of32(swatch);
    }
    changed
}

/// A labeled slider grid row; true when the drag changed the value.
fn slider_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
) -> bool {
    ui.label(label);
    let changed = ui.add(egui::Slider::new(value, range)).changed();
    ui.end_row();
    changed
}

/// Core straight-alpha sRGB floats → egui's gamma-space color.
fn color32_of(color: &Color) -> egui::Color32 {
    let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    egui::Color32::from_rgba_unmultiplied(
        channel(color.r),
        channel(color.g),
        channel(color.b),
        channel(color.a),
    )
}

/// egui's gamma-space color → core straight-alpha sRGB floats.
fn color_of32(swatch: egui::Color32) -> Color {
    Color::new(
        f32::from(swatch.r()) / 255.0,
        f32::from(swatch.g()) / 255.0,
        f32::from(swatch.b()) / 255.0,
        f32::from(swatch.a()) / 255.0,
    )
}

/// Painted frames are straight RGBA8 (`paint_rgba`'s target); when the
/// swapchain runs BGRA, flip the channels before upload.
pub fn swap_to_bgra(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<FRAME_CHANNELS>().0 {
        pixel.swap(0, 2);
    }
}

/// Blocking executor for wgpu's promise-based init futures (same shape
/// as the render engine's helper: no-op waker + yields — sound for
/// adapter/device requests, which are poll-only).
fn block_on<T: Send + 'static>(future: impl std::future::Future<Output = T> + Send) -> T {
    use std::task::{Context, Poll, Waker};

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut pinned = Box::pin(future);
    loop {
        if let Poll::Ready(value) = pinned.as_mut().poll(&mut cx) {
            return value;
        }
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_flips_red_and_blue_only() {
        let mut pixels = vec![10_u8, 20, 30, 255, 40, 50, 60, 255];
        swap_to_bgra(&mut pixels);
        assert_eq!(pixels, vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }

    #[test]
    fn color_conversions_round_trip() {
        let color = Color::new(0.25, 0.82, 0.65, 1.0);
        let swatch = color32_of(&color);
        assert_eq!(swatch.r(), 64);
        assert_eq!(swatch.g(), 209);
        assert_eq!(swatch.b(), 166);
        let back = color_of32(swatch);
        assert!((back.r - color.r).abs() < 0.005);
        assert!((back.g - color.g).abs() < 0.005);
        assert!((back.b - color.b).abs() < 0.005);
        assert_eq!(back.a, 1.0);
    }
}
