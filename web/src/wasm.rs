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
//! attach(canvas) / draw(page)     ← pdf_page_svg, but onto a canvas
//! ```

use wasm_bindgen::prelude::*;
use web_sys::HtmlCanvasElement;

use crate::gpu::Gpu;
use crate::{Doc, Ready};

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

/// One document, the bytes of it that have arrived, and — once a canvas is
/// attached — the GPU that draws it.
#[wasm_bindgen]
pub struct Viewer {
    doc: Doc,
    gpu: Option<Gpu>,
}

#[wasm_bindgen]
impl Viewer {
    #[wasm_bindgen(constructor)]
    pub fn new(file_len: u32) -> Viewer {
        Viewer {
            doc: Doc::new(file_len),
            gpu: None,
        }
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
        let ready = if page >= crate::STRUCTURE_ONLY {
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
            Ready::Page | Ready::Opened(_) | Ready::Outline | Ready::Structure => Ok(None),
            Ready::Failed => Err(JsError::new(
                &self.doc.error().unwrap_or("the document could not be rendered").to_string(),
            )),
        }
    }

    /// Draw the page `needs` just prepared onto `canvas`, at the size the pass
    /// worked out. `[width, height]` in device pixels, or `null` if that page is
    /// not ready (the host asked for the wrong one).
    ///
    /// The first call creates the device; every page gets a surface of its
    /// own on it, because the viewer keeps the pages either side mounted.
    pub async fn draw(
        &mut self,
        page: u32,
        canvas: HtmlCanvasElement,
    ) -> Result<Option<Vec<u32>>, JsError> {
        let Some((scene, w, h)) = self.doc.take_scene(page) else {
            return Ok(None);
        };
        if self.gpu.is_none() {
            self.gpu = Some(Gpu::new(page, &canvas).await.map_err(|e| JsError::new(&e))?);
        }
        self.gpu
            .as_mut()
            .expect("just made")
            .draw(page, &canvas, &scene, w, h)
            .map_err(|e| JsError::new(&e))?;
        Ok(Some(vec![w, h]))
    }

    /// Forget the surface of `page`: its canvas has left the document.
    pub fn release(&mut self, page: u32) {
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.release(page);
        }
    }

    /// Whether a canvas has been drawn on yet, i.e. whether the GPU is up.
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
