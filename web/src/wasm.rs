//! The GPU module's surface to JavaScript.
//!
//! The audited module exports a C ABI and imports nothing (see `abi.rs`);
//! this one is the opposite by design — it is a `wasm-bindgen` module loaded
//! with an `import` by a page that has already decided the browser can do
//! WebGPU. The steps are the same, though, and the JavaScript in `gpu.js`
//! maps them onto the C ABI's names so `doc.js` does not have to know which
//! module it is driving:
//!
//! ```text
//! mem_alloc / mem_free            ← pdf_buf_alloc, pdf_buf_free
//! supply / fonts                  ← pdf_supply, pdf_fonts
//! needs(page, scale)              ← pdf_page_needs  (scale: the GPU's own)
//! num_pages / error / outline     ← pdf_num_pages, pdf_error, pdf_outline
//! structure, held                 ← pdf_structure, pdf_held
//! attach(device) / draw(page)     ← pdf_page_svg, but onto a canvas
//! ```
//!
//! The device is `GpuDevice.new()` — an `async` on its own, before a document
//! exists — and every method on `Viewer` is synchronous, so a redraw cannot
//! find the document borrowed.

use std::cell::RefCell;
use std::rc::Rc;

use wasm_bindgen::prelude::*;
use web_sys::HtmlCanvasElement;

use crate::gpu::Gpu;
use crate::{Doc, Ready};

/// Whether the page's query string carries `flag` (`?gputest`, `?noclip`).
pub fn query_has(flag: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .map(|s| s.contains(flag))
        .unwrap_or(false)
}

/// The value of `key` in the page's query string (`?clips=outer`), if any.
pub fn query_param(key: &str) -> Option<String> {
    let search = web_sys::window()?.location().search().ok()?;
    let search = search.strip_prefix('?').unwrap_or(&search);
    for pair in search.split('&') {
        let (k, v) = match pair.split_once('=') {
            Some(kv) => kv,
            None => (pair, ""),
        };
        if k == key {
            return Some(v.replace('+', " "));
        }
    }
    None
}

/// A clip mode by the name the page's query string uses
/// (`?clips=bbox`, `set_clips("huge")`).
fn mode_from(name: &str) -> pdf_render::vello_backend::ClipMode {
    use pdf_render::vello_backend::ClipMode;
    match name.trim() {
        "none" | "off" | "0" => ClipMode::None,
        "outer" | "page" => ClipMode::Outer,
        "inner" | "last" => ClipMode::Inner,
        "bbox" | "rect" => ClipMode::Bbox,
        "huge" => ClipMode::Huge,
        _ => ClipMode::All,
    }
}

/// `?gputest`: switch how clip chains are pushed, between draws, and say what
/// it was set to. The next pass rebuilds the scene, so one page can be drawn
/// every way in one load — which is the only way it can be done here, where
/// there is no WebGPU to try it on.
#[wasm_bindgen]
pub fn set_clips(name: &str) -> String {
    let mode = mode_from(name);
    pdf_render::vello_backend::set_clip_mode(mode);
    format!("clips={}", pdf_render::vello_backend::clip_mode_name(mode))
}

/// `?gputest`: draw only the first `n` draws of the next pass (0 = all), so a
/// page that is blank with clips and painted without can be bisected in one
/// load: the smallest prefix that loses the ink names the draw that broke it.
#[wasm_bindgen]
pub fn set_max_draws(n: f64) {
    pdf_render::vello_backend::set_max_draws(n.max(0.0) as u64);
}

/// A buffer of `len` bytes in this module's memory, for the host to fill.
///
/// Same contract as `pdf_buf_alloc`: hand it back with [`mem_free`] and the
/// same length, always.
#[wasm_bindgen]
pub fn mem_alloc(len: u32) -> *mut u8 {
    let bytes = vec![0u8; len as usize].into_boxed_slice();
    Box::into_raw(bytes) as *mut u8
}

#[wasm_bindgen]
pub fn mem_free(ptr: *mut u8, len: u32) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
            ptr,
            len as usize,
        )));
    }
}

/// One document, the bytes of it that have arrived, and — once the page has
/// handed one over — the GPU that draws it.
///
/// A pass's `Ready` as the flat range table [`Viewer::needs`] hands out:
/// `[start, len, …]`, or `null` when the pass has nothing left to fetch.
fn pass_table(ready: Ready, doc: &Doc) -> Result<Option<Vec<u32>>, JsError> {
    match ready {
        Ready::Need(ranges) => {
            let mut flat = Vec::with_capacity(ranges.len() * 2);
            for r in ranges {
                flat.push(r.start as u32);
                flat.push(r.len() as u32);
            }
            Ok(Some(flat))
        }
        Ready::Failed => Err(JsError::new(
            &doc.error().unwrap_or("the pass could not run").to_string(),
        )),
        Ready::Page | Ready::Opened(_) | Ready::Outline | Ready::Structure | Ready::Hit
        | Ready::Ops => Ok(None),
    }
}

/// The device is made before the document is (`GpuDevice.new()`, an `async`
/// that no method here sits inside) and handed over by [`Viewer::attach`]. That
/// asymmetry is the point: nothing on `Viewer` is `async`, so no call can leave
/// the document borrowed across a promise, and a zoom that redraws while
/// another page is being drawn is simply the next call.
#[wasm_bindgen]
pub struct Viewer {
    doc: Doc,
    gpu: Option<Rc<RefCell<Option<Gpu>>>>,
}

/// The device pages are drawn on, shared by reference with every `Viewer` that
/// attaches to it: one GPU context for the whole page, not one per document.
#[wasm_bindgen]
pub struct GpuDevice {
    gpu: Rc<RefCell<Option<Gpu>>>,
}

#[wasm_bindgen]
impl GpuDevice {
    /// Ask the browser for a WebGPU device. Throws with the reason — no
    /// adapter, no device, a driver vello cannot use — which is what the page
    /// prints before it keeps the SVG renderer.
    pub async fn new() -> Result<GpuDevice, JsError> {
        let gpu = Gpu::new().await.map_err(|e| JsError::new(&e))?;
        Ok(GpuDevice {
            gpu: Rc::new(RefCell::new(Some(gpu))),
        })
    }

    /// Whether the device is still there: `false` only after the module has
    /// been told to let it go.
    pub fn ok(&self) -> bool {
        self.gpu.borrow().is_some()
    }

    /// What the device is and what the canvases took, for the console.
    pub fn info(&self) -> String {
        match self.gpu.borrow().as_ref() {
            Some(gpu) => gpu.info(),
            None => "the GPU device was released".to_string(),
        }
    }

    /// What the texture vello last drew into holds, sampled at nine points of
    /// the page: `612x792 [0,0:#ffffffff …]`, as a promise, or `undefined`
    /// before the first draw. Not `async` — see [`crate::gpu::probe_read`]:
    /// the device must not be borrowed while the browser reads the buffer back.
    pub fn probe(&self) -> Option<js_sys::Promise> {
        let gpu = self.gpu.borrow();
        gpu.as_ref()?.probe()
    }

    /// A magenta frame on `canvas`, which need not be a page's: the surface
    /// and the present with nothing else in the way.
    pub fn demo(&mut self, canvas: HtmlCanvasElement, w: u32, h: u32) -> Result<(), JsError> {
        let gpu = self.gpu.clone();
        let mut borrowed = gpu.borrow_mut();
        let Some(inner) = borrowed.as_mut() else {
            return Err(JsError::new("the GPU device was released"));
        };
        inner
            .demo(crate::gpu::DEMO_PAGE, &canvas, w, h)
            .map_err(|e| JsError::new(&e))
    }
}

#[wasm_bindgen]
impl Viewer {
    #[wasm_bindgen(constructor)]
    pub fn new(file_len: u32) -> Viewer {
        // `?noclip`: build the scene without the producers' clip stacks. They
        // are the only part of it this side writes itself, so a page that
        // paints with clips off and is blank with them on has been clipped
        // away, not lost. `?clips=outer|inner|bbox|huge` keeps one link of
        // each chain, or hands it over as a rectangle, which says *which* link
        // does it and whether the numbers or the geometry are at fault.
        if crate::wasm::query_has("noclip") {
            pdf_render::vello_backend::set_clip_mode(pdf_render::vello_backend::ClipMode::None);
        } else if let Some(mode) = query_param("clips") {
            pdf_render::vello_backend::set_clip_mode(mode_from(&mode));
        }
        Viewer {
            doc: Doc::new(file_len),
            gpu: None,
        }
    }

    /// Draw this document's pages on `device`, which the host keeps alive for
    /// as long as it wants them drawn.
    pub fn attach(&mut self, device: &GpuDevice) {
        self.gpu = Some(device.gpu.clone());
    }

    /// The module's linear memory, for the range tables and the bytes that go
    /// in and out of it. A fresh `Uint8Array(memory.buffer, …)` per use: any
    /// allocation may have grown it.
    pub fn memory(&self) -> JsValue {
        wasm_bindgen::memory()
    }

    /// Bytes that arrived for `offset`, `len` bytes at `ptr`.
    pub fn supply(&mut self, offset: u32, ptr: *const u8, len: u32) {
        if ptr.is_null() {
            return;
        }
        let data = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        self.doc.supply(offset, data);
    }

    /// The standard fonts, as the bundle `fonts_blob` writes. 0 on success,
    /// -1 if the bundle is damaged — [`Viewer::error`] then says why.
    pub fn fonts(&mut self, ptr: *const u8, len: u32) -> i32 {
        if ptr.is_null() {
            return -1;
        }
        let data = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        match self.doc.set_fonts(data) {
            Ok(()) => 0,
            Err(e) => {
                self.doc.fail(e);
                -1
            }
        }
    }

    /// One pass over `page`: the ranges to fetch, flat as
    /// `[start, len, start, len, …]`, or `null` when it wants nothing more.
    ///
    /// `scale` is device pixels per page unit for the pass that draws a page;
    /// the outline and the structure are read at any scale. A pass that fails
    /// throws, and [`Viewer::error`] says why — the C ABI returns `0xFFFF_FFFF`
    /// in an out-parameter for the same thing.
    pub fn needs(&mut self, page: u32, scale: f32) -> Result<Option<Vec<u32>>, JsError> {
        // The outline and the structure are read, not drawn, and they are the
        // same pass for either renderer: take the SVG path's, which builds
        // neither a scene nor a cache it will not use.
        let ready = if crate::is_structure(page) {
            self.doc.prepare(page)
        } else {
            self.doc.prepare_scene(page, scale)
        };
        match ready {
            Ready::Need(ranges) => {
                let mut flat = Vec::with_capacity(ranges.len() * 2);
                for r in ranges {
                    flat.push(r.start as u32);
                    flat.push(r.len() as u32);
                }
                Ok(Some(flat))
            }
            // Never reached from here: the hit and the stream passes have their
            // own entry points in `abi.rs`, which ask this question themselves.
            Ready::Page | Ready::Opened(_) | Ready::Outline | Ready::Structure | Ready::Hit
            | Ready::Ops => Ok(None),
            Ready::Failed => Err(JsError::new(
                &self.doc.error().unwrap_or("the document could not be rendered").to_string(),
            )),
        }
    }

    /// The hit pass, on a click: re-run `page` and find the operators that
    /// painted inside `rect` — `x0 y0 x1 y1` in **device pixels**, the space
    /// [`Viewer::draw`] draws the page in at `scale`.
    ///
    /// The protocol is [`Viewer::needs`]': a range table to fetch and the call
    /// again, or `null` when the pass is over and [`Viewer::hit`] has the
    /// answer. Nothing is rasterised: the pass walks the page and asks each
    /// paint whether its box touches the rectangle.
    pub fn hit_needs(
        &mut self,
        page: u32,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        scale: f32,
    ) -> Result<Option<Vec<u32>>, JsError> {
        let ready = self.doc.prepare_hit(page, (x0, y0, x1, y1), scale);
        pass_table(ready, &self.doc)
    }

    /// What [`Viewer::hit_needs`] found, as JSON, or `undefined` if that pass
    /// has not run since the last one.
    pub fn hit(&mut self, page: u32) -> Option<String> {
        self.doc.take_hit(page)
    }

    /// `page`'s own content stream as numbered operators, exactly like
    /// [`Viewer::needs`] but with nothing drawn: the pass a reader waits for
    /// when the hit list says "op 4121".
    pub fn ops_needs(&mut self, page: u32) -> Result<Option<Vec<u32>>, JsError> {
        let ready = self.doc.prepare_ops(page);
        pass_table(ready, &self.doc)
    }

    /// The operator listing [`Viewer::ops_needs`] just built, as JSON, or
    /// `undefined` if it has not run.
    pub fn ops(&mut self, page: u32) -> Option<String> {
        self.doc.take_ops(page)
    }

    /// One stream object, decoded, as text, so an object in the structure pane
    /// can be read and not only named. `id` and `gen` are its own numbers;
    /// the result is capped at 256 KiB and a binary stream comes out as lossy
    /// text, readable enough to recognise it by.
    pub fn stream(&mut self, id: u32, gen: u32) -> Result<String, JsError> {
        self.doc
            .stream(id as u64, gen as u64)
            .map_err(|e| JsError::new(&e))
    }

    /// Draw the page `needs` just prepared onto `canvas`, at the size the pass
    /// worked out. `[width, height]` in device pixels, or `null` if the page
    /// could not be built (the host asked for the wrong one).
    ///
    /// Synchronous on purpose: the device already exists, and a draw holds
    /// nothing across a promise. `scale` is only needed by the second pass — if
    /// a pass for another page (the structure panel, the outline) ran between
    /// the one that built this page and this call, the page is built again
    /// here, where every byte is already held and the pass costs nothing but
    /// the drawing.
    pub fn draw(
        &mut self,
        page: u32,
        canvas: HtmlCanvasElement,
        scale: f32,
    ) -> Result<Option<Vec<u32>>, JsError> {
        let built = crate::gpu::now_ms();
        let Some((scene, w, h)) = self.scene(page, scale) else {
            return Ok(None);
        };
        let scene_ms = crate::gpu::now_ms() - built;
        let Some(device) = self.gpu.as_ref() else {
            return Err(JsError::new("no GPU device: attach one before drawing"));
        };
        let mut device = device.borrow_mut();
        let Some(gpu) = device.as_mut() else {
            return Err(JsError::new("the GPU device was released"));
        };
        let drawing = crate::gpu::now_ms();
        gpu.draw(page, &canvas, &scene, w, h)
            .map_err(|e| JsError::new(&e))?;
        let draw_ms = crate::gpu::now_ms() - drawing;
        let timing = gpu.timing;
        web_sys::console::log_1(&JsValue::from_str(&format!(
            "gpu page {}: scene {:.0} ms, render {:.0} ms, blit {:.0} ms, setup {:.0} ms, {w}x{h} device px",
            page + 1,
            scene_ms,
            timing.render,
            timing.blit,
            draw_ms - timing.render - timing.blit,
        )));
        Ok(Some(vec![w, h]))
    }

    /// The scene and pixel size of `page`, from the pass the host settled, or
    /// from one more pass when that one has been overtaken.
    fn scene(&mut self, page: u32, scale: f32) -> Option<(vello::Scene, u32, u32)> {
        let out = if let Some(taken) = self.doc.take_scene(page) {
            Some(taken)
        } else {
            match self.doc.prepare_scene(page, scale) {
                Ready::Page => self.doc.take_scene(page),
                _ => None,
            }
        };
        // One line per scene built, not per draw call: where the ink went.
        if out.is_some() && query_has("gputest") {
            if let Some(stats) = self.doc.take_scene_stats() {
                web_sys::console::log_1(&JsValue::from_str(&format!("gpu scene {stats}")));
            }
        }
        out
    }

    /// `?gputest=1`: draw three plain rectangles through vello instead of a
    /// page, at the size the page was drawn at. Says whether vello paints on
    /// this device at all.
    pub fn rect_test(
        &mut self,
        page: u32,
        canvas: HtmlCanvasElement,
        w: u32,
        h: u32,
    ) -> Result<(), JsError> {
        let Some(device) = self.gpu.as_ref() else {
            return Err(JsError::new("no GPU device: attach one before drawing"));
        };
        let mut device = device.borrow_mut();
        let Some(gpu) = device.as_mut() else {
            return Err(JsError::new("the GPU device was released"));
        };
        gpu.rect_test(page, &canvas, w, h)
            .map_err(|e| JsError::new(&e))
    }

    /// `?gputest=1`: the same rectangles, with `variant` way of pushing clip
    /// layers — see [`Gpu::rect_test_clip`].
    pub fn rect_test_clip(
        &mut self,
        page: u32,
        canvas: HtmlCanvasElement,
        w: u32,
        h: u32,
        variant: u32,
    ) -> Result<(), JsError> {
        let Some(device) = self.gpu.as_ref() else {
            return Err(JsError::new("no GPU device: attach one before drawing"));
        };
        let mut device = device.borrow_mut();
        let Some(gpu) = device.as_mut() else {
            return Err(JsError::new("the GPU device was released"));
        };
        gpu.rect_test_clip(page, &canvas, w, h, variant)
            .map_err(|e| JsError::new(&e))
    }

    /// Forget the surface of `page`: its canvas has left the document.
    pub fn release(&mut self, page: u32) {
        if let Some(device) = self.gpu.as_ref() {
            if let Some(gpu) = device.borrow_mut().as_mut() {
                gpu.release(page);
            }
        }
    }

    /// Whether a device has been attached, i.e. whether a draw can land.
    pub fn has_gpu(&self) -> bool {
        self.gpu.is_some()
    }

    pub fn num_pages(&self) -> u32 {
        self.doc.num_pages()
    }

    /// Bytes of the document held in memory, for the page's own readout.
    pub fn held(&self) -> u32 {
        self.doc.held() as u32
    }

    /// The last error, or `null` if there was none since the last successful
    /// call — the same string `pdf_error` hands out.
    pub fn error(&self) -> Option<String> {
        self.doc.error().map(|e| e.to_string())
    }

    /// The outline `needs(OUTLINE_ONLY, …)` just built: JSON,
    /// `[[depth, page or null, "title"], …]`, page 0-based.
    pub fn outline(&mut self) -> Option<String> {
        self.doc.take_outline()
    }

    /// The object graph `needs(STRUCTURE_ONLY, …)` just built: JSON.
    pub fn structure(&mut self) -> Option<String> {
        self.doc.take_structure()
    }
}
