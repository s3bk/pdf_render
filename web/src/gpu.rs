//! A page on a `<canvas>`: vello draws it, WebGPU presents it.
//!
//! `pdf_render::vello_backend` builds one `vello::Scene` per page — the same
//! paths, glyphs and images the SVG backend emits, as an encoded scene. This
//! module owns the other half: a `wgpu` device on the browser's WebGPU
//! backend, a `vello::Renderer` over it, and the one thing vello 0.11 leaves
//! out on wasm — the copy from its own texture to a canvas.
//!
//! Why a copy at all: vello renders into an `Rgba8Unorm` storage texture, and
//! a canvas's swap-chain texture cannot have `STORAGE_BINDING`. So the page
//! lands in a texture of ours and a three-vertex pass reads it back out, one
//! texel for one texel, no sampler and no colour management: vello writes
//! sRGB-encoded bytes and the surface format is chosen without the `srgb`
//! suffix, so the bytes are already what the display wants.
//!
//! One device, several canvases: the viewer keeps the pages either side of the
//! reader mounted, each in its own element, so every page gets a *surface* of
//! its own on the one device — a device per page would be five GPU contexts
//! for one document. The texture vello draws into is the opposite: one, reused,
//! because it is needed only for the length of a `draw`.

use std::collections::HashMap;

use wasm_bindgen::prelude::*;
use web_sys::HtmlCanvasElement;

/// The copy from vello's texture to a canvas.
///
/// `textureLoad` at the framebuffer position is exact: no filtering, no
/// half-texel to get wrong. Row 0 of vello's texture is the top of the page
/// and row 0 of a framebuffer is the top of the canvas, so nothing is flipped.
const BLIT: &str = r#"
@group(0) @binding(0) var src: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    var corner = array<vec2<f32>, 3>(vec2(-1.0, -3.0), vec2(-1.0, 1.0), vec2(3.0, 1.0));
    return vec4<f32>(corner[i], 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    return textureLoad(src, vec2<i32>(at.xy), 0);
}
"#;

/// Where the last page's draw time went, in milliseconds on the browser's own
/// clock (`performance.now()`), so a host can print it beside its own numbers.
#[derive(Default, Clone, Copy)]
pub struct Timing {
    /// vello's `render_to_texture`: encoding, atlas uploads, the render pass.
    pub render: f64,
    /// Everything after it: the frame, the blit, the submit and the present.
    pub blit: f64,
}

/// `performance.now()`, in milliseconds. `std::time::Instant` has no clock on
/// `wasm32-unknown-unknown` and panics when asked for one.
pub fn now_ms() -> f64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map(|p| p.now())
        .unwrap_or(0.0)
}

/// The device, the renderer, and one surface per page canvas.
pub struct Gpu {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: vello::Renderer,
    /// The blit's pipeline, for the surface format it was built for. A second
    /// canvas with another format rebuilds it; the shader is kept for that.
    shader: wgpu::ShaderModule,
    blit_layout: wgpu::PipelineLayout,
    blit: Option<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
    /// The texture binding the blit reads, and its pipeline layout.
    bind_layout: wgpu::BindGroupLayout,
    /// Where vello draws. Rebuilt when a page of another size comes along,
    /// kept across pages of the same size.
    target: Option<Target>,
    /// Page number → the canvas showing it.
    slots: HashMap<u32, Slot>,
    /// How long the last page spent being rendered and being put on its
    /// canvas. The host logs it; nothing in here decides anything from it.
    pub timing: Timing,
}

struct Target {
    w: u32,
    h: u32,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind: wgpu::BindGroup,
}

struct Slot {
    /// The canvas this surface was made for. A page that lines up a new
    /// element (a re-render, a re-layout) needs a new surface: a wgpu surface
    /// belongs to the canvas it was created from, for good.
    canvas: JsValue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
}

impl Gpu {
    /// A device to draw pages on, made before there is a page to draw.
    ///
    /// Deliberately canvas-free: a surface belongs to the one canvas it was
    /// made from, and the page hands that over only when it asks for a draw.
    /// Making the device without asking it to present anywhere is also what
    /// keeps this out of a `draw` — an `await` inside one would hold the
    /// document borrowed, and a zoom landing in the middle of it would find
    /// the module busy.
    ///
    /// Every step can fail for reasons the caller cannot fix — no adapter, no
    /// device — so each is reported as the string the page shows before it
    /// falls back to SVG.
    pub async fn new() -> Result<Gpu, String> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        // Only the browser's own WebGPU: this module exists to use it, and a
        // WebGL fallback would be a third renderer nobody asked for.
        desc.backends = wgpu::Backends::BROWSER_WEBGPU;
        let instance = wgpu::Instance::new(desc);

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                // No surface to be compatible with yet: any adapter this page
                // can reach can present to a canvas created later.
                compatible_surface: None,
                force_fallback_adapter: false,
                // The adapter this page can actually reach, at the limits it
                // reports: bucketing them would hide a device behind a lower
                // set than vello needs on the pages that can render.
                apply_limit_buckets: false,
            })
            .await
            .map_err(|e| format!("no GPU adapter: {e}"))?;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("pdf_web"),
                required_features: wgpu::Features::empty(),
                // What the adapter offers, not what this code wishes it
                // offered: the same module runs on a phone and a desktop.
                required_limits: adapter.limits(),
                memory_hints: wgpu::MemoryHints::default(),
                trace: wgpu::Trace::Off,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
            })
            .await
            .map_err(|e| format!("no GPU device: {e}"))?;
        // Neither of these throws — a device that is gone cannot — so both are
        // one line in the console. A page that is black with nothing said is
        // exactly what these two cover: a refused command, or a lost device.
        device.on_uncaptured_error(std::sync::Arc::new(|e| {
            web_sys::console::error_1(&JsValue::from_str(&format!("gpu: {e}")));
        }));
        device.set_device_lost_callback(|reason, message| {
            web_sys::console::error_1(&JsValue::from_str(&format!(
                "gpu lost: {reason:?}: {message}"
            )));
        });
        let renderer = vello::Renderer::new(
            &device,
            vello::RendererOptions {
                use_cpu: false,
                antialiasing_support: vello::AaSupport::area_only(),
                num_init_threads: None,
                pipeline_cache: None,
            },
        )
        .map_err(|e| format!("vello cannot use this device: {e}"))?;
        // vello says what it cannot do through `log` and through nothing else:
        // a page it declines to paint is silent in the console otherwise.
        // `?gputest` only — an ordinary page should not spend the traffic.
        if gpu_test() {
            hear_vello();
        }

        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("page blit"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("page blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT.into()),
        });
        let blit_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("page blit"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });

        Ok(Gpu {
            instance,
            adapter,
            device,
            queue,
            renderer,
            shader,
            blit_layout,
            blit: None,
            bind_layout,
            target: None,
            slots: HashMap::new(),
            timing: Timing::default(),
        })
    }

    /// Rasterise `scene` at `w`×`h` device pixels and put it on `page`'s
    /// canvas.
    pub fn draw(
        &mut self,
        page: u32,
        canvas: &HtmlCanvasElement,
        scene: &vello::Scene,
        w: u32,
        h: u32,
    ) -> Result<(), String> {
        // What wgpu refuses is reported asynchronously and, unasked, goes
        // nowhere useful: a page that stays black. Everything the draw does is
        // inside one scope, and whatever it caught is said out loud.
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let out = self.draw_page(page, canvas, scene, w, h);
        let refused = scope.pop();
        wasm_bindgen_futures::spawn_local(async move {
            if let Some(e) = refused.await {
                web_sys::console::error_1(&JsValue::from_str(&format!("gpu draw refused: {e}")));
            }
        });
        out
    }

    /// `?gputest=1`: one vello scene of three plain rectangles, drawn into
    /// the page texture exactly as a page is. If this leaves the page blank
    /// too, vello is not painting on this device at all; if the rectangles
    /// land, the fault is in the scene the renderer built.
    pub fn rect_test(
        &mut self,
        page: u32,
        canvas: &HtmlCanvasElement,
        w: u32,
        h: u32,
    ) -> Result<(), String> {
        let (fw, fh) = (w as f64, h as f64);
        let mut scene = vello::Scene::new();
        for (i, (color, x0, x1)) in [
            (vello::peniko::color::AlphaColor::from_rgba8(220, 40, 60, 255), 0.05, 0.45),
            (vello::peniko::color::AlphaColor::from_rgba8(40, 120, 220, 255), 0.30, 0.70),
            (vello::peniko::color::AlphaColor::from_rgba8(30, 170, 80, 255), 0.55, 0.95),
        ]
        .into_iter()
        .enumerate()
        {
            let y0 = fh * (0.15 + i as f64 * 0.25);
            scene.fill(
                vello::peniko::Fill::NonZero,
                vello::kurbo::Affine::IDENTITY,
                color,
                None,
                &vello::kurbo::Rect::new(fw * x0, y0, fw * x1, y0 + fh * 0.25),
            );
        }
        self.draw_page(page, canvas, &scene, w, h)
    }

    /// `?gputest=1`: the same three rectangles, with clip layers — the one
    /// part of a page's scene a page of plain fills does not use.
    ///
    /// * 0 — no layer (the plain test above, again).
    /// * 1 — one layer around all three, clipped by the page rectangle.
    /// * 2 — a layer per rectangle, clipped by that rectangle grown by 8px.
    /// * 3 — one layer around all three, clipped by a world-sized rectangle
    ///   (±1e7): blank too means a clip layer cannot be composited on this
    ///   device, whatever it is clipped by.
    ///
    /// Nothing else in the scene can explain a blank page: plain paths, plain
    /// fills, no page content.
    pub fn rect_test_clip(
        &mut self,
        page: u32,
        canvas: &HtmlCanvasElement,
        w: u32,
        h: u32,
        variant: u32,
    ) -> Result<(), String> {
        let (fw, fh) = (w as f64, h as f64);
        // Three bands, red / blue / green, the same as `rect_test`'s.
        let bands: Vec<(vello::kurbo::Rect, (u8, u8, u8))> = (0..3u32)
            .map(|i| {
                let y0 = fh * (0.15 + i as f64 * 0.25);
                let (x0, x1, c) = match i {
                    0 => (0.05, 0.45, (220, 40, 60)),
                    1 => (0.30, 0.70, (40, 120, 220)),
                    _ => (0.55, 0.95, (30, 170, 80)),
                };
                (
                    vello::kurbo::Rect::new(fw * x0, y0, fw * x1, y0 + fh * 0.25),
                    c,
                )
            })
            .collect();
        let page_rect = vello::kurbo::Rect::new(0.0, 0.0, fw, fh);
        let world = vello::kurbo::Rect::new(-1.0e7, -1.0e7, 1.0e7, 1.0e7);
        let mut scene = vello::Scene::new();
        let outer = match variant {
            1 => Some(&page_rect),
            3 => Some(&world),
            _ => None,
        };
        if let Some(clip) = outer {
            scene.push_clip_layer(vello::peniko::Fill::NonZero, vello::kurbo::Affine::IDENTITY, clip);
        }
        for (r, (cr, cg, cb)) in &bands {
            if variant == 2 {
                let grown = vello::kurbo::Rect::new(r.x0 - 8.0, r.y0 - 8.0, r.x1 + 8.0, r.y1 + 8.0);
                scene.push_clip_layer(
                    vello::peniko::Fill::NonZero,
                    vello::kurbo::Affine::IDENTITY,
                    &grown,
                );
            }
            scene.fill(
                vello::peniko::Fill::NonZero,
                vello::kurbo::Affine::IDENTITY,
                vello::peniko::color::AlphaColor::from_rgba8(*cr, *cg, *cb, 255),
                None,
                r,
            );
            if variant == 2 {
                scene.pop_layer();
            }
        }
        if outer.is_some() {
            scene.pop_layer();
        }
        web_sys::console::log_1(&JsValue::from_str(&format!(
            "gpu cliptest {variant}: {} layer(s) pushed",
            match variant {
                1 | 3 => 1,
                2 => 3,
                _ => 0,
            }
        )));
        self.draw_page(page, canvas, &scene, w, h)
    }

    fn draw_page(
        &mut self,
        page: u32,
        canvas: &HtmlCanvasElement,
        scene: &vello::Scene,
        w: u32,
        h: u32,
    ) -> Result<(), String> {
        let (w, h) = (w.max(1), h.max(1));        // The browser's swap chain follows the canvas's own size, not the
        // surface configuration below: set it before anything is configured.
        if canvas.width() != w || canvas.height() != h {
            canvas.set_width(w);
            canvas.set_height(h);
        }
        // What the scene carries, before vello is asked to paint it: a page
        // that comes out blank is one of two things, and this says which.
        let enc = scene.encoding();
        web_sys::console::log_1(&JsValue::from_str(&format!(
            "gpu scene: {} path(s), {} segment(s), {} draw tag(s), {} clip(s) ({} open) at {w}x{h}",
            enc.n_paths,
            enc.n_path_segments,
            enc.draw_tags.len(),
            enc.n_clips,
            enc.n_open_clips,
        )));
        let format = self.slot(page, canvas, w, h)?;
        if self.blit.as_ref().map(|(f, _)| *f) != Some(format) {
            self.blit = Some((format, self.build_blit(format)));
        }
        self.target(w, h);

        // `?gputest` only: a colour no page can produce, under the page. The
        // probe reads this texture, so a page that comes back white says vello
        // cleared the texture and drew nothing, and a page that comes back
        // navy says vello never touched it at all — two different faults that
        // a white reading cannot tell apart.
        if gpu_test() {
            let target = self.target.as_ref().expect("just made");
            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("marker"),
                });
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("marker"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.0,
                            g: 0.0,
                            b: 0.5,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            self.queue.submit(Some(encoder.finish()));
        }

        // vello keeps the image atlas across renders and only re-uploads an
        // image when its cache entry is marked dirty. The atlas itself is
        // freed (and remade at 1×1) by any render whose scene has no resource
        // patches at all — a page of plain filled paths, `rect_test`, the demo
        // — and the cache does not notice: the image is still "resident", so
        // nothing is ever uploaded into the new texture and a page that had a
        // picture comes back without one. `leica.pdf` page 1 lost its photo
        // exactly this way, on the draw after the rect test. Marking every
        // image in this scene dirty before the render puts the upload back.
        for patch in &scene.encoding().resources.patches {
            if let vello::low_level::vello_encoding::Patch::Image { image, .. } = patch {
                self.renderer.mark_override_image_dirty(image);
            }
        }

        let draw_started = now_ms();
        self.renderer
            .render_to_texture(
                &self.device,
                &self.queue,
                scene,
                &self.target.as_ref().expect("just made").view,
                &vello::RenderParams {
                    // A page is white paper: the scene paints ink over it and
                    // nothing is left transparent.
                    base_color: vello::peniko::Color::WHITE,
                    width: w,
                    height: h,
                    antialiasing_method: vello::AaConfig::Area,
                },
            )
            .map_err(|e| format!("the page could not be drawn: {e}"))?;
        self.timing.render = now_ms() - draw_started;

        let blit_started = now_ms();
        let target = self.target.as_ref().expect("just made");
        let slot = self.slots.get(&page).expect("just made");
        let frame = match slot.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            // The canvas changed shape between the configure and now: put it
            // back, and let the next draw land. (The page is already drawn;
            // nothing is lost but this frame.)
            wgpu::CurrentSurfaceTexture::Outdated => {
                slot.surface.configure(&self.device, &slot.config);
                self.timing.blit = now_ms() - blit_started;
                return Ok(());
            }
            other => return Err(format!("no frame to draw on: {other:?}")),
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("page blit"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("page blit"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.blit.as_ref().expect("just built").1);
            pass.set_bind_group(0, &target.bind, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(frame);
        self.timing.blit = now_ms() - blit_started;
        Ok(())
    }

    /// Forget the surface of `page`: its canvas is no longer in the document.
    pub fn release(&mut self, page: u32) {
        self.slots.remove(&page);
    }

    fn build_blit(&self, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
        self.device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("page blit"),
                layout: Some(&self.blit_layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
    }

    /// Make sure `page` has a surface on `canvas`, sized `w`×`h`, and say what
    /// format it takes.
    fn slot(
        &mut self,
        page: u32,
        canvas: &HtmlCanvasElement,
        w: u32,
        h: u32,
    ) -> Result<wgpu::TextureFormat, String> {
        let handle = JsValue::from(canvas.clone());
        let same = self
            .slots
            .get(&page)
            .map(|s| s.canvas == handle)
            .unwrap_or(false);
        if !same {
            self.add_slot(page, canvas)?;
        }
        let slot = self.slots.get_mut(&page).expect("just made");
        if (slot.config.width, slot.config.height) != (w, h) {
            slot.config.width = w;
            slot.config.height = h;
            slot.surface.configure(&self.device, &slot.config);
        }
        Ok(slot.config.format)
    }

    fn add_slot(&mut self, page: u32, canvas: &HtmlCanvasElement) -> Result<wgpu::TextureFormat, String> {
        let surface = self
            .instance
            .create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
            .map_err(|e| format!("no canvas to draw on: {e}"))?;
        let caps = surface.get_capabilities(&self.adapter);
        // vello writes sRGB-encoded bytes; a surface format with the `srgb`
        // suffix would encode them a second time and the page would come out
        // washed out. Prefer a plain one.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or_else(|| caps.formats[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            // Auto is sRGB with standard tone mapping on the browser backend,
            // which is what the bytes vello writes already are.
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: 1,
            height: 1,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Opaque),
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&self.device, &config);
        self.slots.insert(
            page,
            Slot {
                canvas: JsValue::from(canvas.clone()),
                surface,
                config,
            },
        );
        Ok(format)
    }

    /// Make sure the texture vello draws into is `w`×`h`.
    fn target(&mut self, w: u32, h: u32) {
        if self.target.as_ref().map(|t| (t.w, t.h)) == Some((w, h)) {
            return;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("page"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // vello's output format, whatever the canvas's surface takes.
            format: wgpu::TextureFormat::Rgba8Unorm,
            // COPY_SRC is for `probe()` only: it reads the texture back to say
            // whether a black page is a page that was never drawn or a copy
            // that never landed.
            // RENDER_ATTACHMENT is for the clear below.
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        // Paper, once, from here: a page is white before there is any ink on
        // it, and saying so is this module's job — vello is asked to paint the
        // page, not to be the reason it is not black. It also makes a page that
        // still comes out black unambiguous: the texture was cleared, so what
        // went wrong is the copy onto the canvas, not the drawing.
        let mut clear = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("page paper"),
            });
        drop(clear.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("page paper"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        }));
        self.queue.submit(Some(clear.finish()));
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("page blit"),
            layout: &self.bind_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        });
        self.target = Some(Target {
            w,
            h,
            texture,
            view,
            bind,
        });
    }
}

// --- diagnostics ---------------------------------------------------------
//
// A page can come out black for two reasons that look identical from outside:
// vello wrote nothing into the texture, or the copy onto the canvas never
// landed. `probe()` separates them — it reads the texture vello drew into —
// and `demo()` tests the surface and the present on their own, with no vello
// and no blit in the way. Neither runs in an ordinary page.

/// The page key `demo()` uses: no page has it, and nothing releases it.
pub const DEMO_PAGE: u32 = u32::MAX - 1;

/// Whether this page asked for the GPU diagnostics (`?gputest`).
fn gpu_test() -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .map(|s| s.contains("gputest"))
        .unwrap_or(false)
}

/// Route `log` to the console, once: vello's own account of what it declined
/// to paint ("Trying to paint too large image", an upload it dropped) is a
/// `log` record and reaches nobody otherwise.
///
/// Warnings and errors only. The `pdf` and `pdf_render` crates trace every
/// operator they interpret at debug level, and turning that on filled the
/// console with a line per draw call; what is wanted from `log` here is
/// vello's complaints, not a transcript.
fn hear_vello() {
    static LOGGER: ConsoleLog = ConsoleLog;
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if log::set_logger(&LOGGER).is_ok() {
            log::set_max_level(log::LevelFilter::Warn);
        }
    });
}

struct ConsoleLog;

impl log::Log for ConsoleLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }
    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!("{}: {}", record.target(), record.args());
        match record.level() {
            log::Level::Error => web_sys::console::error_1(&JsValue::from_str(&line)),
            log::Level::Warn => web_sys::console::warn_1(&JsValue::from_str(&line)),
            log::Level::Info => web_sys::console::info_1(&JsValue::from_str(&line)),
            _ => {}
        }
    }
    fn flush(&self) {}
}

impl Gpu {
    /// What this device is and what the canvases took, in one line for the
    /// console.
    pub fn info(&self) -> String {
        let info = self.adapter.get_info();
        let mut slots: Vec<String> = self
            .slots
            .iter()
            .map(|(page, s)| format!("{page}:{:?}/{:?}", s.config.format, s.config.alpha_mode))
            .collect();
        slots.sort();
        format!(
            "{} ({} {:?}) target {:?} slots [{}]",
            info.name,
            info.backend,
            info.device_type,
            self.target.as_ref().map(|t| (t.w, t.h)),
            slots.join(" ")
        )
    }

    /// A magenta frame on `canvas`: the surface, the present, and nothing
    /// else. If this lands and a page does not, the fault is in what is drawn,
    /// not in what is drawn on.
    pub fn demo(
        &mut self,
        page: u32,
        canvas: &HtmlCanvasElement,
        w: u32,
        h: u32,
    ) -> Result<(), String> {
        let (w, h) = (w.max(1), h.max(1));
        if canvas.width() != w || canvas.height() != h {
            canvas.set_width(w);
            canvas.set_height(h);
        }
        self.slot(page, canvas, w, h)?;
        let slot = self.slots.get(&page).expect("just made");
        let frame = match slot.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Outdated => {
                slot.surface.configure(&self.device, &slot.config);
                return Ok(());
            }
            other => return Err(format!("no frame to draw on: {other:?}")),
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("demo"),
            });
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("demo"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 1.0,
                        g: 0.0,
                        b: 1.0,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(frame);
        Ok(())
    }

    /// Copy the whole page vello last drew into a buffer and say, when the
    /// browser has it, how much of it is not paper and where the darkest ink
    /// is: `413x584 ink 120431/241192 (49.9%) darkest #101010 at 210,300`.
    /// `None` before the first draw: there is no page yet.
    ///
    /// A fresh buffer every time, never reused: a `map_async` already in
    /// flight cannot be cancelled, and unmapping under it made every second
    /// reading fail with "the page could not be read back". Only `?gputest`
    /// asks, so the few leaked buffers cost nothing.
    pub fn probe(&self) -> Option<js_sys::Promise> {
        let target = self.target.as_ref()?;
        let (w, h) = (target.w.max(1), target.h.max(1));
        // A copy row must be a multiple of 256 bytes.
        let row = (w * 4).div_ceil(256) * 256;
        let buffer: &'static wgpu::Buffer =
            Box::leak(Box::new(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("probe"),
                size: (row * h) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })));
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("probe"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));
        Some(probe_read(buffer.slice(..), w, h, row))
    }
}

/// Read a [`Gpu::probe`] copy back and say what it found: `612x792 ink
/// 2031/484704 (0.4%) darkest #1a1a1a at 96,410 grid [ffffff …]`.
///
/// A `Promise`, not a Rust `async fn`, on purpose: an exported `async` method
/// keeps its receiver borrowed until it resolves, so a second draw starting
/// while a read-back was still in the browser was refused with "recursive use
/// of an object". Here nothing of Rust's is borrowed while the page waits: the
/// copy is submitted before this returns, and the promise carries the answer.
pub fn probe_read(
    read: wgpu::BufferSlice<'static>,
    w: u32,
    h: u32,
    row: u32,
) -> js_sys::Promise {
    js_sys::Promise::new(&mut move |resolve, reject| {
        // `Promise::new` hands the resolver to an `FnMut`, which cannot give it
        // away; a clone can be given to the map callback.
        let resolve = resolve.clone();
        let reject = reject.clone();
        read.map_async(wgpu::MapMode::Read, move |result| {
            if result.is_err() {
                let _ = reject.call1(&JsValue::UNDEFINED, &JsValue::from_str("the page could not be read back"));
                return;
            }
            let Ok(guard) = read.get_mapped_range() else {
                let _ = reject.call1(&JsValue::UNDEFINED, &JsValue::from_str("the page could not be read back"));
                return;
            };
            let data = guard.to_vec();
            drop(guard);
            let _ = resolve.call1(&JsValue::UNDEFINED, &JsValue::from_str(&samples(&data, w, h, row)));
        });
    })
}

/// What a whole page of `data` holds, as one line: how many pixels are not
/// paper, the darkest one and where it is, and the mean colour of each third
/// across and down — nine numbers that say whether anything was drawn at all
/// and where, which nine sampled points could not say.
fn samples(data: &[u8], w: u32, h: u32, row: u32) -> String {
    let total = (w as u64) * (h as u64);
    let mut inked = 0u64;
    let mut darkest = (765u32, [0u8; 3], 0u32, 0u32);
    let mut cell = [[[0u64; 3]; 3]; 3];
    let mut celln = [[0u64; 3]; 3];
    for y in 0..h {
        for x in 0..w {
            let at = (y * row + x * 4) as usize;
            let Some(px) = data.get(at..at + 4) else { continue };
            let (r, g, b) = (px[0] as u32, px[1] as u32, px[2] as u32);
            if r.min(g).min(b) < 250 {
                inked += 1;
            }
            let sum = r + g + b;
            if sum < darkest.0 {
                darkest = (sum, [px[0], px[1], px[2]], x, y);
            }
            let cx = (x * 3 / w.max(1)) as usize;
            let cy = (y * 3 / h.max(1)) as usize;
            for (c, v) in [r, g, b].into_iter().enumerate() {
                cell[cy][cx][c] += v as u64;
            }
            celln[cy][cx] += 1;
        }
    }
    let pct = if total == 0 {
        0.0
    } else {
        inked as f64 * 100.0 / total as f64
    };
    let mut out = format!(
        "{w}x{h} ink {inked}/{total} ({pct:.1}%) darkest #{:02x}{:02x}{:02x} at {},{} grid [",
        darkest.1[0], darkest.1[1], darkest.1[2], darkest.2, darkest.3
    );
    for cy in 0..3 {
        for cx in 0..3 {
            let n = celln[cy][cx].max(1);
            out.push_str(&format!(
                "#{:02x}{:02x}{:02x} ",
                (cell[cy][cx][0] / n) as u8,
                (cell[cy][cx][1] / n) as u8,
                (cell[cy][cx][2] / n) as u8
            ));
        }
    }
    out.push(']');
    out
}

