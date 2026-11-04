//! The window front-end: the preview's frames shown live, from the
//! calling thread.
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
//! winit/wgpu glue: the display handle comes from the event loop
//! (`owned_display_handle`) — winit's `Window` only supplies a window
//! handle — so the *instance* is built with the display handle and the
//! surface is created in the window-handle-only [`wgpu::SurfaceTarget`]
//! shape.

use std::sync::Arc;
use std::sync::mpsc::{self, SendError, TryRecvError};
use std::thread::JoinHandle;
use std::time::Duration;

use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::window::{Window, WindowId};

use crate::player::Preview;
use crate::PreviewError;

const FRAME_CHANNELS: usize = 4;
/// Frames allowed in flight from the player to the window: two covers
/// a scheduler hiccup behind a present; ~16 MiB at 1080p.
const CHANNEL_DEPTH: usize = 2;
/// How long the window idles between redraw checks when no frame is
/// queued — a no-op sleep, not a CPU spin.
const IDLE_POLL: Duration = Duration::from_millis(2);
/// Inside [`PreviewError::Present`]'s text: the player kept painting
/// after the window went away (the user closed it mid-viewing).
/// Orderly, when the window itself also reports finished.
const WINDOW_CLOSED: &str = "WINDOW_CLOSED";
/// Inside [`PreviewError::Present`]'s text: the player finished and its
/// sender dropped — the window has shown every frame. Orderly.
const END_OF_PREVIEW: &str = "END_OF_PREVIEW";

/// One finished, composited frame in transit.
struct PresentedFrame {
    rgba: Vec<u8>,
    size: (u32, u32),
    #[allow(dead_code)] // surfaced in an on-frame overlay later
    time: f64,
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
        self.sender
            .send(PresentedFrame {
                rgba: rgba.to_vec(),
                size,
                time,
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
/// The returned verdict: an error from whichever side failed first.
/// Closing the window mid-playback is a clean exit, not an error.
pub fn play(preview: Preview) -> Result<(), PreviewError> {
    // The window is sized to the video's pixels so frame uploads are
    // one-to-one; the player's decoder yields exactly this size — the
    // mismatch check in `present_one` is just a safety net.
    let size = video_size(&preview.video_path)?;
    let event_loop = EventLoop::new()
        .map_err(|error| PreviewError::Present(format!("can't open a display: {error}")))?;

    let (frame_sender, frame_receiver) = mpsc::sync_channel::<PresentedFrame>(CHANNEL_DEPTH);
    let player = std::thread::Builder::new()
        .name("scoreline-preview-player".into())
        .spawn(move || {
            let mut presenter = FrameSender {
                sender: frame_sender,
            };
            crate::player::run(&preview, &mut presenter)
        })
        .map_err(|error| PreviewError::Present(format!("can't start player thread: {error}")))?;

    let mut app = WindowApp {
        state: None,
        size,
        receiver: frame_receiver,
        verdict: None,
        closed: false,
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
        Err(panic) => {
            Err(PreviewError::Present(format!(
                "the preview player panicked: {panic:?}"
            )))
        }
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
        let state = match WindowState::new(event_loop, self.size) {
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
        match event {
            WindowEvent::CloseRequested => self.finish(event_loop, Ok(())),
            WindowEvent::RedrawRequested => {
                if self.closed {
                    return;
                }
                match state.present_one(&self.receiver) {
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

struct WindowState {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    queue: wgpu::Queue,
    size: (u32, u32),
    /// Frames arrive as straight RGBA8; when the swapchain runs BGRA,
    /// channels are flipped in the frame copy before upload (see
    /// [`swap_to_bgra`]).
    frame_need_swap: bool,
}

impl WindowState {
    fn new(event_loop: &ActiveEventLoop, size: (u32, u32)) -> Result<Self, PreviewError> {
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
            .create_surface(wgpu::SurfaceTarget::from_window_without_display(Arc::clone(
                &window,
            )))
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
        // format and flip channels per frame.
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

        Ok(Self {
            window,
            surface,
            queue,
            size,
            frame_need_swap: swap_format != wgpu::TextureFormat::Rgba8Unorm,
        })
    }

    /// Presents one frame from the channel; the orderly end-of-preview
    /// marker goes out as [`END_OF_PREVIEW`]'s text.
    fn present_one(
        &mut self,
        receiver: &mpsc::Receiver<PresentedFrame>,
    ) -> Result<(), PreviewError> {
        let frame = match receiver.try_recv() {
            Ok(frame) => frame,
            Err(TryRecvError::Empty) => {
                // Not late — the player paces frames; poll again shortly.
                std::thread::sleep(IDLE_POLL);
                return Ok(());
            }
            Err(TryRecvError::Disconnected) => {
                return Err(PreviewError::Present(END_OF_PREVIEW.into()));
            }
        };

        if frame.size != self.size {
            return Err(PreviewError::Present(format!(
                "frame {}x{} doesn't fit the {}x{} surface",
                frame.size.0, frame.size.1, self.size.0, self.size.1
            )));
        }
        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            other => {
                // Occluded/minimized frames skip; a fixed-size window
                // shouldn't hit the remaining states, so surface them.
                return Err(PreviewError::Present(format!("swapchain: {other:?}")));
            }
        };
        let mut rgba = frame.rgba;
        if self.frame_need_swap {
            swap_to_bgra(&mut rgba);
        }
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &rgba,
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
        self.queue.present(texture);
        Ok(())
    }
}

/// Painted frames are straight RGBA8 (`paint_rgba`'s target); when the
/// swapchain runs BGRA, flip the channels before upload.
pub fn swap_to_bgra(pixels: &mut [u8]) {
    for pixel in pixels.chunks_exact_mut(FRAME_CHANNELS) {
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
}
