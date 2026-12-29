//! wgpu painter: instanced quads, offscreen rendering, pixel readback.
//!
//! The renderer knows nothing about music: it paints [`NoteQuad`]s onto a
//! cleared RGBA canvas. All timing/geometry decisions happen in [`layout`].
//!
//! Frame contract: returned pixels are **premultiplied RGBA8** (color
//! channels scaled by alpha at draw time), tight-packed, top row first.
//! `Rgba8Unorm` (no sRGB conversion) so authored colors map 1:1 onto bytes.

use std::future::Future;
use std::path::Path;
use std::sync::mpsc;

use scoreline_core::Color;

use crate::layout::NoteQuad;

/// Texture format the pipeline is compiled for. Authored colors are sRGB
/// floats; this format writes them through unchanged.
const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Alignment every copy row must satisfy.
const ROW_ALIGNMENT: u32 = 256;

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("no usable GPU adapter found: {0}")]
    NoAdapter(#[from] wgpu::RequestAdapterError),

    #[error("failed to create GPU device: {0}")]
    RequestDevice(#[from] wgpu::RequestDeviceError),

    #[error("failed to map pixel buffer after rendering: {0}")]
    Map(#[from] wgpu::BufferAsyncError),

    #[error("failed to map pixel buffer memory range: {0}")]
    MapRange(#[from] wgpu::MapRangeError),

    #[error("GPU poll failed: {0}")]
    Poll(#[from] wgpu::PollError),

    #[error("internal: mapping callback channel dropped: {0}")]
    Channel(String),

    #[error("invalid frame size {width}×{height}")]
    InvalidSize {
        width: u32,
        height: u32,
    },
}

/// A rendered frame: premultiplied RGBA8, tightly packed, top row first.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Frame {
    /// Row length in bytes (RGBA).
    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }

    /// Refers to the RGBA bytes of pixel (x, y).
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        let offset = (y as usize * self.stride()) + x as usize * 4;
        self.pixels.get(offset..offset + 4).map(|b| b.try_into().expect("4 bytes"))
    }

    /// Writes a P6 binary PPM (RGB; alpha dropped) for quick visual
    /// inspection without extra dependencies.
    pub fn write_ppm(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let mut ppm = String::with_capacity(16);
        ppm.push_str(&format!("P6\n{} {}\n255\n", self.width, self.height));
        let mut out = ppm.into_bytes();
        for chunk in self.pixels.as_chunks::<4>().0 {
            // Premultiplied → straight, over black ≈ drop alpha; keep the
            // stored color channels (opaque frames are unaffected).
            out.extend_from_slice(&chunk[..3]);
        }
        std::fs::write(path, out)
    }
}

/// Blocking executor for wgpu's promise-based init futures. A minimalist
/// `block_on`: spin a condvar wait until the future resolves. wgpu futures
/// are poll-only (no timers), so this is sound.
fn block_on<T: Send + 'static>(future: impl Future<Output = T> + Send) -> T {
    use std::task::{Context, Poll, Waker};

    // wgpu's init futures are poll-only (no timers), so a no-op waker on
    // the calling thread is a sound driver: everything happens inside
    // `poll`, at most a few hundred µs of adapter enumeration.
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

/// The quad painter. Cheap to create once; [`Renderer::paint_rgba`] per
/// frame is the per-frame cost.
pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    canvas_buffer: wgpu::Buffer,
    canvas_group: wgpu::BindGroup,
}

impl Renderer {
    /// Picks the first usable adapter (Vulkan/Metal/DX/GL, falling back to
    /// software renderers like lavapipe when no GPU is present) and builds
    /// the instanced-quad pipeline.
    pub fn new() -> Result<Self, RenderError> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        Self::with_instance(instance)
    }

    /// Same, on a caller-provided instance (lets tests/examples pin e.g.
    /// the software backend with `InstanceFlags` env vars).
    pub fn with_instance(instance: wgpu::Instance) -> Result<Self, RenderError> {
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            // Exports are batch work: pick the discrete GPU when one is
            // present instead of a low-power integrated adapter.
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))?;

        let device_desc = wgpu::DeviceDescriptor {
            label: Some("scoreline-render-device"),
            ..Default::default()
        };
        let (device, queue) = block_on(adapter.request_device(&device_desc))?;

        let canvas_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("canvas-size"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(8),
                },
                count: None,
            }],
        });
        let canvas_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("canvas-size-uniform"),
            size: 8,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let canvas_group =
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("canvas-size-group"),
                layout: &canvas_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: canvas_buffer.as_entire_binding(),
                }],
            });

        let pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("quad-layout"),
                bind_group_layouts: &[Some(&canvas_layout)],
                immediate_size: 0,
            });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("instanced-quad"),
            source: wgpu::ShaderSource::Wgsl(WGSL.into()),
        });

        let vertex_layout = wgpu::VertexBufferLayout {
            // Rect(4) + color(4) + look(4) as f32s.
            array_stride: std::mem::size_of::<[f32; 12]>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x4,
                    offset: 0,
                    shader_location: 0,
                },
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x4,
                    offset: 16,
                    shader_location: 1,
                },
                wgpu::VertexAttribute {
                    format: wgpu::VertexFormat::Float32x4,
                    offset: 32,
                    shader_location: 2,
                },
            ],
        };

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("instanced-quad-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                // v30 takes per-slot Options; slot 0 is our instance layout.
                buffers: &[Some(vertex_layout)],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: TARGET_FORMAT,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        Ok(Self {
            device,
            queue,
            pipeline,
            canvas_buffer,
            canvas_group,
        })
    }

    /// Paints quads into a fresh offscreen texture and reads the pixels
    /// back (blocking until the GPU finishes). The clear color is
    /// straight-alpha; stored pixels are premultiplied as documented on
    /// [`Frame`].
    pub fn paint_rgba(
        &self,
        clear: Color,
        quads: &[NoteQuad],
        (width, height): (u32, u32),
    ) -> Result<Frame, RenderError> {
        let texture = self.paint(clear, quads, (width, height))?;

        // Copy out with 256-byte rows, then strip padding.
        let bytes_per_row = (width * 4).next_multiple_of(ROW_ALIGNMENT);
        let buffer_size =
            u64::from(bytes_per_row) * u64::from(height - 1) + u64::from(width * 4);
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frame-readback"),
            size: buffer_size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut encoder =
            self.device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("frame-readback"),
                });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(std::iter::once(encoder.finish()));

        let (sender, receiver) = mpsc::channel();
        readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        // Block until the copy landed: the map callback only fires inside
        // `poll`, so poll first, then collect via the channel.
        self.device.poll(wgpu::PollType::wait_indefinitely())?;
        let mapped_result = match receiver.recv() {
            Ok(result) => result,
            Err(_) => {
                return Err(RenderError::Channel(
                    "map callback channel dropped before delivery".to_string(),
                ));
            }
        };
        mapped_result.map_err(RenderError::Map)?;

        let fut_pixels = {
            let mapped = readback
                .get_mapped_range(..)
                .map_err(RenderError::MapRange)?;
            let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
            for row in 0..height {
                let start = row as usize * bytes_per_row as usize;
                pixels.extend_from_slice(&mapped[start..start + width as usize * 4]);
            }
            pixels
        };
        readback.unmap();

        Ok(Frame {
            width,
            height,
            pixels: fut_pixels,
        })
    }

    /// Paints quads into a texture without reading back. Returned texture
    /// keeps `RENDER_ATTACHMENT | COPY_SRC` so callers can copy it to
    /// buffers/surfaces themselves.
    fn paint(
        &self,
        clear: Color,
        quads: &[NoteQuad],
        (width, height): (u32, u32),
    ) -> Result<wgpu::Texture, RenderError> {
        if width == 0 || height == 0 {
            return Err(RenderError::InvalidSize { width, height });
        }

        // Instances as interleaved f32s: x, y, w, h, r, g, b, a, corner,
        // feather, shape code, gradient. Straight alpha per crate contract;
        // the fragment shader premultiplies and applies the quad's look.
        let mut instances = Vec::with_capacity(quads.len() * 48);
        for quad in quads {
            let shape = match quad.look.shape {
                crate::layout::QuadShape::Rect => 0.0,
                crate::layout::QuadShape::Rounded => 1.0,
                crate::layout::QuadShape::Glow => 2.0,
            };
            for v in [
                quad.x,
                quad.y,
                quad.width,
                quad.height,
                quad.color.r,
                quad.color.g,
                quad.color.b,
                quad.color.a,
                quad.look.corner,
                quad.look.feather,
                shape,
                quad.look.gradient,
            ] {
                instances.extend_from_slice(&v.to_ne_bytes());
            }
        }

        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("scoreline-frame"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        // Canvas uniform (frame size in px).
        let canvas = [width as f32, height as f32];
        let mut canvas_bytes = [0u8; 8];
        canvas_bytes[..4].copy_from_slice(&canvas[0].to_ne_bytes());
        canvas_bytes[4..].copy_from_slice(&canvas[1].to_ne_bytes());
        self.queue.write_buffer(&self.canvas_buffer, 0, &canvas_bytes);

        let mut encoder =
            self.device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("scoreline-paint"),
                });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("scoreline-paint-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // Clear color premultiplied too (alpha-1 themes are
                        // unaffected; low-alpha themes stay compositable).
                        load: wgpu::LoadOp::Clear(premultiply(clear)),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.canvas_group, &[]);
            if !quads.is_empty() {
                use wgpu::util::DeviceExt;
                let instances_buffer =
                    self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("note-instances"),
                        contents: &instances,
                        usage: wgpu::BufferUsages::VERTEX,
                    });
                pass.set_vertex_buffer(0, instances_buffer.slice(..));
                pass.draw(0..6, 0..quads.len() as u32);
            }
        }
        self.queue.submit(std::iter::once(encoder.finish()));
        Ok(texture)
    }
}

/// Straight → premultiplied alpha, as a wgpu clear color.
fn premultiply(color: Color) -> wgpu::Color {
    wgpu::Color {
        r: (color.r * color.a) as f64,
        g: (color.g * color.a) as f64,
        b: (color.b * color.a) as f64,
        a: color.a as f64,
    }
}

const WGSL: &str = r#"
@group(0) @binding(0) var<uniform> canvas_size: vec2<f32>;

struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) size: vec2<f32>,
    @location(3) look: vec4<f32>,
}

@vertex
fn vs_main(
    @builtin(vertex_index) vi: u32,
    @location(0) quad: vec4<f32>,
    @location(1) rgba: vec4<f32>,
    @location(2) look: vec4<f32>,
) -> VertexOut {
    var corners: array<vec2<f32>, 6> = array(
        vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(1.0, 1.0),
        vec2(0.0, 0.0), vec2(1.0, 1.0), vec2(0.0, 1.0),
    );
    let corner = corners[vi];
    let pixels = quad.xy + corner * quad.zw;

    var out: VertexOut;
    out.pos = vec4<f32>(
        2.0 * pixels.x / canvas_size.x - 1.0,
        1.0 - 2.0 * pixels.y / canvas_size.y,
        0.0,
        1.0,
    );
    out.color = rgba;
    out.uv = corner;
    out.size = quad.zw;
    out.look = look;
    return out;
}

fn sd_round_box(p: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let q = abs(p) - half_size + vec2<f32>(radius, radius);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - radius;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let shape = in.look.z;
    let base_alpha = in.color.a;

    // Hard rectangle: the original contract, byte-for-byte.
    if (shape < 0.5) {
        return vec4<f32>(in.color.rgb * base_alpha, base_alpha);
    }

    // Soft elliptical glow: full at the center, fading to the box edge.
    if (shape > 1.5) {
        let p = in.uv * 2.0 - vec2<f32>(1.0, 1.0);
        let t = clamp(1.0 - length(p), 0.0, 1.0);
        let alpha = base_alpha * t * t;
        return vec4<f32>(in.color.rgb * alpha, alpha);
    }

    // Rounded rectangle with anti-aliased edges and optional feathering.
    let px = (in.uv - vec2<f32>(0.5, 0.5)) * in.size;
    let half_size = in.size * 0.5;
    let short = min(in.size.x, in.size.y);
    let radius = clamp(in.look.x, 0.0, 0.5) * short;
    let dist = sd_round_box(px, half_size, radius);
    let aa = max(fwidth(dist), 0.0001);
    let edge = max(in.look.y, 0.0) * short * 0.5;
    var mask = 1.0 - smoothstep(edge - aa, edge + aa, dist);

    // Vertical shading: positive darkens the top, negative the bottom.
    let g = in.look.w;
    var shade = 1.0;
    if (g >= 0.0) {
        shade = mix(1.0 - g, 1.0, in.uv.y);
    } else {
        shade = mix(1.0, 1.0 + g, in.uv.y);
    }
    let alpha = base_alpha * mask;
    return vec4<f32>(in.color.rgb * shade * alpha, alpha);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{QuadKind, QuadLook, QuadShape, StyleContext, falling_quads};
    use scoreline_core::{AlignedNoteEvent, AlignedTimeline, Theme};

    /// Paints with `Renderer::new()`; reservation: tests skip when the
    /// machine offers no GPU/adapter at all (CI-safe).
    fn renderer_or_skip(name: &str) -> Option<Renderer> {
        match Renderer::new() {
            Ok(renderer) => Some(renderer),
            Err(RenderError::NoAdapter(reason)) => {
                eprintln!("skipping {name}: no GPU adapter ({reason})");
                None
            }
            Err(error) => panic!("{name}: renderer init failed: {error}"),
        }
    }

    /// Byte-level expectation of an authored straight-alpha color stored
    /// raw (Rgba8Unorm without conversion).
    fn bytes_of(color: Color) -> [u8; 4] {
        [
            (color.r * 255.0).round() as u8,
            (color.g * 255.0).round() as u8,
            (color.b * 255.0).round() as u8,
            (color.a * 255.0).round() as u8,
        ]
    }

    fn tl(notes: Vec<AlignedNoteEvent>) -> AlignedTimeline {
        AlignedTimeline::new(notes, 60.0, 44_100, vec![])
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

    #[test]
    fn gpu_clears_to_the_theme_background() {
        let Some(renderer) = renderer_or_skip("clears") else {
            return;
        };
        let background = Theme::default().background;
        let frame = renderer
            .paint_rgba(background, &[], (37, 23)) // unaligned width
            .expect("paint");

        assert_eq!((frame.width, frame.height), (37, 23));
        let expected = bytes_of(background);
        for (x, y) in [(0, 0u32), (36, 0), (0, 22), (36, 22), (18, 11)] {
            assert_eq!(
                frame.pixel(x, y),
                Some(expected),
                "({}, {}) must be background",
                x,
                y
            );
        }
    }

    #[test]
    fn gpu_draws_note_quads_as_instanced_rects() {
        let Some(renderer) = renderer_or_skip("instanced") else {
            return;
        };

        let timeline = tl(vec![note(60, 1.0, 1.5, 0)]);
        let config = scoreline_core::RenderConfig {
            opacity: 1.0,
            theme: scoreline_core::Theme {
                edge_fade: 0.0,
                ..scoreline_core::Theme::default()
            },
            ..scoreline_core::RenderConfig::default()
        };
        let canvas = (320.0_f32, 240.0_f32);
        let context = StyleContext {
            timeline: &timeline,
            config: &config,
            canvas,
            now: 0.0,
        };
        let quads = falling_quads(&context);
        assert!(
            quads.iter().any(|q| q.kind == QuadKind::NoteBody),
            "note body drawn"
        );
        assert!(
            quads.iter().any(|q| q.kind == QuadKind::KeyboardWhite),
            "keyboard drawn"
        );

        let frame = renderer
            .paint_rgba(config.theme.background, &quads, (320, 240))
            .expect("paint");

        // The strike line sits at the keyboard top (3 px tall, full width).
        let line_y = context.strike_line_y() as u32;
        assert_eq!(
            frame.pixel(10, line_y),
            Some(bytes_of(config.theme.grid_color)),
            "strike line pixel"
        );

        // Somewhere inside the note body the pixel equals the track color.
        let body = quads
            .iter()
            .find(|q| q.kind == QuadKind::NoteBody)
            .expect("note body");
        let cx = (body.x + body.width / 2.0).floor() as u32;
        let cy = (body.y + body.height / 2.0).floor() as u32;
        let expected = bytes_of(config.theme.track_color(0));
        assert_eq!(frame.pixel(cx, cy), Some(expected), "note body pixel");

        // And far away the background is untouched.
        assert_eq!(frame.pixel(5, 5), Some(bytes_of(config.theme.background)));
    }

    #[test]
    fn gpu_premultiplied_alpha_composited_over_transparent() {
        let Some(renderer) = renderer_or_skip("premult") else {
            return;
        };

        // 50%-alpha white quad on a fully transparent canvas (the overlay
        // case for Step 7 video compositing): stored pixels keep the
        // premultiplied 50% RGB and the cover 50% alpha.
        let half_white = NoteQuad::opaque(
            10.0,
            10.0,
            20.0,
            20.0,
            Color::new(1.0, 1.0, 1.0, 0.5),
            crate::layout::QuadKind::NoteBody,
        );
        let frame = renderer
            .paint_rgba(Color::TRANSPARENT, &[half_white], (64, 64))
            .expect("paint");

        let blended = frame.pixel(20, 20).expect("inside quad");
        let expected: [u8; 4] = [128, 128, 128, 128]; // 255 · 0.5 premultiplied
        assert!(
            blended.iter().zip(expected).all(|(&got, want)| (got as i32 - want as i32).abs() <= 2),
            "50% white over transparent premultiplies to {blended:?}"
        );
    }

    #[test]
    fn gpu_paints_rounded_gradient_and_soft_glow_looks() {
        let Some(renderer) = renderer_or_skip("looks") else {
            return;
        };
        let mut rounded = NoteQuad::opaque(
            10.0,
            10.0,
            40.0,
            40.0,
            Color::new(1.0, 0.0, 0.0, 1.0),
            QuadKind::NoteBody,
        );
        rounded.look = QuadLook::rounded(0.3, 0.0, 0.5);
        let glow = NoteQuad {
            x: 60.0,
            y: 10.0,
            width: 40.0,
            height: 40.0,
            color: Color::new(0.0, 1.0, 0.0, 0.8),
            kind: QuadKind::NoteGlow,
            look: QuadLook::glow(),
            ..NoteQuad::flat()
        };
        let frame = renderer
            .paint_rgba(Color::TRANSPARENT, &[rounded, glow], (120, 60))
            .expect("paint");

        // Rounded corner is cut away; center carries half the gradient shade,
        // the bottom is nearly unshaded.
        assert_eq!(frame.pixel(10, 10), Some([0, 0, 0, 0]), "rounded corner cut");
        let center = frame.pixel(30, 30).expect("center");
        assert!(
            (center[0] as i32 - 191).abs() <= 10
                && center[1] <= 2
                && center[2] <= 2
                && center[3] == 255,
            "gradient center ~191 red, got {center:?}"
        );
        let bottom = frame.pixel(30, 48).expect("bottom");
        assert!(bottom[0] >= 240, "bottom stays near full red: {bottom:?}");

        // Glow fades radially from its center to transparent at the edges.
        let glow_center = frame.pixel(79, 29).expect("glow center");
        assert!(
            glow_center[1] >= 180 && glow_center[0] <= 4 && glow_center[3] >= 180,
            "glow center is mostly green: {glow_center:?}"
        );
        let glow_edge = frame.pixel(60, 29).expect("glow edge");
        assert!(glow_edge[3] <= 16, "glow edge is nearly transparent: {glow_edge:?}");
        assert_eq!(glow.look.shape, QuadShape::Glow);
    }
}
