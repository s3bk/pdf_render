//! `pdf_render` in the browser.
//!
//! A page is fetched by range, not downloaded: the host asks this module what
//! a page needs, fetches exactly that, hands it back, and asks again. That is
//! one round trip per pass, and two passes are the normal cost of a page —
//! one, if the sender also hands out the per-page table of ranges it computed
//! when it published the file (see `render/examples/net_sim.rs` for what a
//! table is worth).
//!
//! The ABI is deliberately plain: exported `extern "C"` functions over
//! `WebAssembly.Memory`, with **no imports at all**. That leaves the host
//! nothing to audit but the export list — `WebAssembly.Module.imports(mod)`
//! is empty — and the module cannot reach the network, the DOM or `eval`
//! even if it wanted to. Everything that touches the outside world (fetch,
//! <img>, the font bundle) is JavaScript.
//!
//! ```text
//! doc = pdf_doc_new(file_len)
//! while (needs = pdf_page_needs(doc, page)) is not empty:
//!     await fetch each range with a Range header, in parallel
//!     pdf_supply(doc, offset, bytes, len) for each
//! svg = pdf_page_svg(doc, page)      // one self-contained SVG document
//! ```

use std::ops::Range;

use pdf_render::pdf::backend::{Backend as PdfBackend, IndexRange};
use pdf_render::pdf::error::Result as PdfResult;
use pdf_render::pdf::file::{File, NoCache, NoLog};
use pdf_render::pdf::object::ParseOptions;
use pdf_render::rangecache::{coalesce, LazyReader, RangeCache};
use pdf_render::svg_backend::{OutlineBuilder, SvgBackend};
use pdf_render::{render_page, Backend as _, Cache, MemDir, StandardCache, Transform2F};
#[cfg(feature = "webgpu")]
use pdf_render::vello_backend::{OutlineBuilder as SceneBuilder, VelloBackend};

mod abi;
pub mod outline;
mod structure;
mod svg;
#[cfg(all(feature = "webgpu", target_arch = "wasm32"))]
mod gpu;
#[cfg(all(feature = "webgpu", target_arch = "wasm32"))]
mod wasm;

#[cfg(test)]
mod tests;

/// Not a page number: opening the document is all this asks for.
pub const OPEN_ONLY: u32 = u32::MAX;

/// Not a page number: the table of contents, as
/// [`Doc::take_outline`] hands it out.
pub const OUTLINE_ONLY: u32 = u32::MAX - 1;

/// Not a page number: the document's structure — every object the document
/// reaches, and which object points at which — as [`Doc::take_structure`]
/// hands it out.
pub const STRUCTURE_ONLY: u32 = u32::MAX - 2;

/// How far a missing range is widened on both sides, in bytes. Small enough
/// that a guess costs little on a slow link, large enough to swallow the rest
/// of the object that caused it and its neighbours.
const FETCH_SLACK: usize = 16 * 1024;

/// The parse limits a viewer uses. `ParseOptions::strict` is a parser facing
/// hostile input, and two of its bounds are sized for that, not for a page:
/// `object_size_limit` counts *decoded* bytes, so a 906×530 JPEG (1.4 MB of
/// pixels) is over the 1 MiB line, and `max_img_dim` 1024 refuses anything
/// wider than a thumbnail. Both failures are silent — a picture that cannot be
/// decoded is a picture the backend skips — so a page keeps its text and loses
/// its figures (nasa.pdf page 58: figures 3-10 and 3-11, the first over both
/// limits, the second over the width).
///
/// The bounds stay: a viewer must still not let a document decode unbounded
/// data. 64 MiB of pixels and 8192 px on a side is a poster, not a bomb.
pub fn viewer_options() -> ParseOptions {
    ParseOptions {
        object_size_limit: 64 * 1024 * 1024,
        max_img_dim: 8192,
        ..ParseOptions::strict()
    }
}

/// What the host should do next.
pub enum Ready {
    /// Fetch these, supply them, ask again. Sorted, merged, disjoint.
    Need(Vec<Range<usize>>),
    /// The page is in `Doc::ready`; take it with [`Doc::take_svg`].
    Page,
    /// `OPEN_ONLY` succeeded: the document has this many pages.
    Opened(u32),
    /// The outline is in `Doc::ready_outline`; take it with [`Doc::take_outline`].
    Outline,
    /// The object graph is in `Doc::structure`;
    /// take it with [`Doc::take_structure`].
    Structure,
    /// Nothing is missing and it still does not render: [`Doc::error`].
    Failed,
}

/// A `pdf::Backend` over the borrowed reader.
///
/// `Backend` cannot be implemented for `&B` (that collides with the blanket
/// impl for `Deref<Target = [u8]>`), so the borrow gets a type of its own.
struct Borrowed<'a, 'b>(&'a LazyReader<'b>);

impl PdfBackend for Borrowed<'_, '_> {
    fn read<T: IndexRange>(&self, range: T) -> PdfResult<&[u8]> {
        self.0.read(range)
    }
    fn len(&self) -> usize {
        self.0.len()
    }
    fn is_incomplete(&self, range: Range<usize>) -> bool {
        self.0.is_incomplete(range)
    }
}

/// What one pass produced.
///
/// Not `Debug`: a vello scene is a list of encoded ops and has none.
enum Passed {
    Opened(u32),
    Page(String),
    Outline(String),
    Structure(String),
    /// A page as a vello scene, with its size in device pixels.
    #[cfg(feature = "webgpu")]
    Scene(vello::Scene, u32, u32),
}

/// One document, and the bytes of it that have arrived.
pub struct Doc {
    cache: RangeCache,
    render: Cache<OutlineBuilder>,
    /// The same document, drawn into vello scenes instead of SVG. A second
    /// cache because the two backends keep different per-page state (decoded
    /// fonts, images); the document is parsed twice, once per renderer, and
    /// only one of them is ever used by a given host.
    #[cfg(feature = "webgpu")]
    scene_render: Cache<SceneBuilder>,
    ready: Option<(u32, String)>,
    /// The scene `prepare_scene` just built, and its pixel size.
    #[cfg(feature = "webgpu")]
    ready_scene: Option<(u32, vello::Scene, u32, u32)>,
    opened: Option<u32>,
    outline: Option<String>,
    structure: Option<String>,
    error: Option<String>,
    /// The last list handed out. A pass that asks for the same bytes twice has
    /// not lost anything to the network, so it must not loop.
    last_need: Vec<Range<usize>>,
    /// The font bundle, kept so a second renderer can be handed the same fonts.
    #[cfg(feature = "webgpu")]
    fonts: Option<Vec<u8>>,
    /// Whether `scene_render` has been given the bundle yet.
    #[cfg(feature = "webgpu")]
    scene_fonts: bool,
    /// What the last scene pass put into its scene: ink box, clip box and
    /// counts, as `VelloBackend::stats` words it. Taken by the host, so a
    /// blank page can be located without a log line per draw call.
    #[cfg(feature = "webgpu")]
    scene_stats: Option<String>,
}

impl Doc {
    /// `file_len` is the whole size of the document, known before anything is
    /// fetched (from a `HEAD`, or a `Content-Length` on the first response).
    /// Every range is checked against it, so a truncated or wrong length shows
    /// up as a missing range, not as a parse error halfway in.
    pub fn new(file_len: u32) -> Doc {
        Doc {
            cache: RangeCache::new(file_len as usize),
            render: Cache::new(OutlineBuilder {}),
            #[cfg(feature = "webgpu")]
            scene_render: Cache::new(SceneBuilder {}),
            ready: None,
            #[cfg(feature = "webgpu")]
            ready_scene: None,
            opened: None,
            outline: None,
            structure: None,
            error: None,
            last_need: Vec::new(),
            #[cfg(feature = "webgpu")]
            fonts: None,
            #[cfg(feature = "webgpu")]
            scene_fonts: false,
            #[cfg(feature = "webgpu")]
            scene_stats: None,
        }
    }

    /// What the last scene pass put into its scene, once: `Some` only after a
    /// pass that built one.
    #[cfg(feature = "webgpu")]
    pub fn take_scene_stats(&mut self) -> Option<String> {
        self.scene_stats.take()
    }

    /// Store bytes that arrived for `offset`.
    ///
    /// Overlap is fine: the cache keeps the union, so a host that widens a
    /// request (or answers a range with the whole file) costs nothing.
    pub fn supply(&mut self, offset: u32, data: &[u8]) {
        if offset as usize >= self.cache.len() {
            return;
        }
        let room = self.cache.len() - offset as usize;
        self.cache.insert(offset as usize, data[..data.len().min(room)].to_vec());
    }

    /// Hand in the standard fonts: the bundle `fonts_blob` writes.
    ///
    /// Not optional and not lazy — the browser fetches the whole set before
    /// the first page, so which fonts a document uses cannot be observed from
    /// the outside.
    pub fn set_fonts(&mut self, bundle: &[u8]) -> Result<(), String> {
        let dir = MemDir::parse_bundle(bundle).map_err(|e| e.to_string())?;
        self.render.set_standard(StandardCache::with_dir(dir));
        #[cfg(feature = "webgpu")]
        {
            // Kept, not applied: a host uses one renderer or the other, so the
            // bundle is parsed for the scene renderer only when a scene is
            // actually asked for — and only then does it cost its memory twice.
            self.fonts = Some(bundle.to_vec());
        }
        Ok(())
    }

    pub fn num_pages(&self) -> u32 {
        self.opened.unwrap_or(0)
    }

    /// Run one pass over the document.
    ///
    /// A pass is deliberately not retried here: the bytes are somewhere else,
    /// and only the host can go and get them. So this says what to fetch and
    /// is called again after the fetch, until it stops asking.
    pub fn prepare(&mut self, page: u32) -> Ready {
        let out = self.pass(page);
        self.dispatch(page, out)
    }

    /// The same pass, for the GPU module: the page comes out as a vello scene
    /// drawn at `scale` device pixels per page unit (`1.0` is 1 px per 1/72"),
    /// with the size it has to be rasterised at.
    ///
    /// The bytes it needs are fetched exactly like the SVG path's: the host
    /// asks, fetches, supplies, asks again.
    #[cfg(feature = "webgpu")]
    pub fn prepare_scene(&mut self, page: u32, scale: f32) -> Ready {
        let out = self.pass_scene(page, scale);
        self.dispatch(page, out)
    }

    /// The scene `prepare_scene` just built, if it is for `page`: the scene and
    /// its pixel size.
    #[cfg(feature = "webgpu")]
    pub fn take_scene(&mut self, page: u32) -> Option<(vello::Scene, u32, u32)> {
        match self.ready_scene.take() {
            Some((p, scene, w, h)) if p == page => Some((scene, w, h)),
            _ => None,
        }
    }

    /// What one pass produced, once the host has said it holds every byte the
    /// pass asked for. Shared by the SVG and the GPU path: the fetching
    /// protocol is the same, only the output differs.
    fn dispatch(
        &mut self,
        page: u32,
        (out, misses): (Result<Passed, String>, Vec<Range<usize>>),
    ) -> Ready {
        self.ready = None;
        self.outline = None;
        self.structure = None;
        #[cfg(feature = "webgpu")]
        {
            self.ready_scene = None;
        }
        let missing = self.cache.missing(&misses);

        if !missing.is_empty() {
            // Each miss is widened before it is handed out. One object per
            // round trip is what a page costs otherwise: a pass stops where it
            // cannot read — a page tree node, a content stream, a font — and
            // the next object is only learned from the next pass. The bytes
            // next to a missing object are usually needed too, so a wider
            // window buys several rounds for a few KiB.
            let len = self.cache.len();
            let missing = coalesce(
                missing
                    .into_iter()
                    .map(|r| r.start.saturating_sub(FETCH_SLACK)..(r.end + FETCH_SLACK).min(len))
                    .collect(),
                0,
            );
            let missing = self.cache.missing(&missing);
            if missing.is_empty() {
                self.error = Some("a range was widened into bytes already held".into());
                return Ready::Failed;
            }
            if missing == self.last_need {
                self.error = Some(format!(
                    "the document asked for the same {} range(s) twice",
                    missing.len()
                ));
                return Ready::Failed;
            }
            self.last_need = missing.clone();
            return Ready::Need(missing);
        }

        match out {
            Ok(Passed::Opened(n)) => {
                self.opened = Some(n);
                self.error = None;
                Ready::Opened(n)
            }
            Ok(Passed::Page(svg)) => {
                self.ready = Some((page, svg));
                self.error = None;
                Ready::Page
            }
            Ok(Passed::Outline(json)) => {
                self.outline = Some(json);
                self.error = None;
                Ready::Outline
            }
            Ok(Passed::Structure(json)) => {
                self.structure = Some(json);
                self.error = None;
                Ready::Structure
            }
            #[cfg(feature = "webgpu")]
            Ok(Passed::Scene(scene, w, h)) => {
                self.ready_scene = Some((page, scene, w, h));
                self.error = None;
                Ready::Page
            }
            Err(e) => {
                self.error = Some(e);
                Ready::Failed
            }
        }
    }

    /// The page `prepare` just rendered, if it is for `page`.
    pub fn take_svg(&mut self, page: u32) -> Option<String> {
        match self.ready.take() {
            Some((p, svg)) if p == page => Some(svg),
            _ => None,
        }
    }

    /// The outline `prepare(OUTLINE_ONLY)` just built, if any.
    pub fn take_outline(&mut self) -> Option<String> {
        self.outline.take()
    }

    /// The object graph `prepare(STRUCTURE_ONLY)` just built, if any.
    pub fn take_structure(&mut self) -> Option<String> {
        self.structure.take()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Record a failure that happened outside a pass, e.g. a damaged bundle.
    pub fn fail(&mut self, e: String) {
        self.error = Some(e);
    }

    /// Bytes of the document held in memory.
    pub fn held(&self) -> usize {
        self.cache.held()
    }

    fn pass(&mut self, page: u32) -> (Result<Passed, String>, Vec<Range<usize>>) {
        // Both fields are borrowed at once, and they are different fields:
        // the reader sees the bytes, the cache sees the fonts.
        let Doc { cache, render, .. } = self;
        let (reader, log) = LazyReader::new(cache);
        let out = (|| {
            let file = File::load_data(
                Borrowed(&reader),
                b"",
                viewer_options(),
                NoCache,
                NoCache,
                NoLog,
            )
            .map_err(|e| e.to_string())?;
            if page == OPEN_ONLY {
                return Ok(Passed::Opened(file.num_pages()));
            }
            if page == OUTLINE_ONLY {
                let json = outline::json(&outline::entries(&file.resolver(), file.get_root()));
                return Ok(Passed::Outline(json));
            }
            if page == STRUCTURE_ONLY {
                let catalog = file.get_root();
                let resolver = file.resolver();
                let pages = outline::pages(&resolver, &catalog);
                let json = structure::json(&resolver, &structure::TrailerView::of(&file), &pages);
                return Ok(Passed::Structure(json));
            }
            let page_obj = file.get_page(page).map_err(|e| e.to_string())?;
            let resolver = file.resolver();
            // A page's `id`s are scoped to the page (`p34_`): a viewer may have
            // several pages inline at once, and `id`s are document-global.
            let scope = format!("p{page}_");
            let mut backend = SvgBackend::new(render);
            backend.set_id_scope(&scope);
            // Provenance: ink drawn by the page's own content stream is
            // attributed to the page object, at the op index that drew it.
            backend.set_source(Some(page_obj.get_ref()));
            render_page(&mut backend, &resolver, &page_obj, Transform2F::default())
                .map_err(|e| e.to_string())?;
            let failures = backend.image_failures().to_vec();
            let page = backend.finish();
            let svg = svg::combine(page, &scope);
            if failures.is_empty() {
                return Ok(Passed::Page(svg));
            }
            // A figure that cannot be decoded is left out rather than drawn
            // wrong, and a viewer that says nothing leaves the reader looking at
            // a gap with no explanation. The note is invisible, costs 40 bytes,
            // and is what a test can look for.
            let note = format!(
                "<!-- {} image(s) could not be decoded: {} -->",
                failures.len(),
                failures.join(" | ")
            );
            Ok(Passed::Page(svg.replacen("</svg>", &format!("{note}</svg>"), 1)))
        })();
        drop(reader);
        (out, log.take())
    }

    /// One pass that draws the page into a vello scene instead of SVG.
    ///
    /// `scale` is device pixels per page unit — the viewer's zoom, with `1.0`
    /// at 1 px per 1/72" — so the scene is built at its final size and needs
    /// no scaling at raster time.
    #[cfg(feature = "webgpu")]
    fn pass_scene(
        &mut self,
        page: u32,
        scale: f32,
    ) -> (Result<Passed, String>, Vec<Range<usize>>) {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale.clamp(0.01, 64.0)
        } else {
            1.0
        };
        // A document without fonts still renders; it just loses its text. But
        // a bundle that was handed in must reach this renderer before the first
        // page, or the page would be drawn text-less for good.
        if !self.scene_fonts {
            if let Some(bundle) = self.fonts.take() {
                match MemDir::parse_bundle(&bundle) {
                    Ok(dir) => self
                        .scene_render
                        .set_standard(StandardCache::with_dir(dir)),
                    Err(e) => return (Err(e.to_string()), Vec::new()),
                }
            }
            self.scene_fonts = true;
        }
        let Doc {
            cache,
            scene_render,
            scene_stats,
            ..
        } = self;
        let (reader, log) = LazyReader::new(cache);
        let out = (|| {
            let file = File::load_data(
                Borrowed(&reader),
                b"",
                viewer_options(),
                NoCache,
                NoCache,
                NoLog,
            )
            .map_err(|e| e.to_string())?;
            if page == OPEN_ONLY {
                return Ok(Passed::Opened(file.num_pages()));
            }
            if page == OUTLINE_ONLY || page == STRUCTURE_ONLY {
                return Err("that pass draws no page".into());
            }
            let page_obj = file.get_page(page).map_err(|e| e.to_string())?;
            let resolver = file.resolver();
            let mut backend = VelloBackend::new(scene_render);
            // A pure scale: the page is drawn at the origin, so the scene's
            // view box (below) is exactly the pixel rectangle to rasterise.
            let zoom = Transform2F::row_major(scale, 0.0, 0.0, 0.0, scale, 0.0);
            render_page(&mut backend, &resolver, &page_obj, zoom).map_err(|e| e.to_string())?;
            let view_box = backend.view_box();
            *scene_stats = Some(format!("page {page} at {scale}x: {}", backend.stats()));
            let (w, h) = (view_box.width(), view_box.height());
            Ok(Passed::Scene(
                backend.finish(),
                (w.ceil() as u32).max(1),
                (h.ceil() as u32).max(1),
            ))
        })();
        drop(reader);
        (out, log.take())
    }
}
