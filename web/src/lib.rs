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
use pdf_render::pdf::object::{ParseOptions, Resolve};
use pathfinder_geometry::rect::RectF;
use pathfinder_geometry::vector::Vector2F;
use pdf_render::rangecache::{coalesce, LazyReader, RangeCache};
use pdf_render::svg_backend::OutlineBuilder;
#[cfg(feature = "cpu")]
use pdf_render::svg_backend::SvgBackend;
use pdf_render::{render_page, Cache, MemDir, StandardCache, Transform2F};
// The trait is in scope for `render_page` on the SVG path; the scene passes
// do not name it.
#[cfg(feature = "cpu")]
use pdf_render::Backend as _;
#[cfg(feature = "webgpu")]
use pdf_render::vello_backend::{OutlineBuilder as SceneBuilder, VelloBackend};

#[cfg(feature = "cpu")]
mod abi;
pub mod outline;
mod structure;
#[cfg(feature = "cpu")]
mod svg;
/// Which operators painted in a rectangle: the click-to-content-stream pass.
mod hit;
#[cfg(all(feature = "webgpu", target_arch = "wasm32"))]
mod gpu;
#[cfg(all(feature = "webgpu", target_arch = "wasm32"))]
mod wasm;

#[cfg(all(test, feature = "cpu"))]
mod tests;

/// Not a page number: opening the document is all this asks for.
pub const OPEN_ONLY: u32 = u32::MAX;

/// Not a page number: the table of contents, as
/// [`Doc::take_outline`] hands it out.
pub const OUTLINE_ONLY: u32 = u32::MAX - 1;

/// Not a page number: the document's structure — every object the document
/// reaches, and which object points at which — as [`Doc::take_structure`]
/// hands it out. Reads every page's branch of the page tree.
pub const STRUCTURE_ONLY: u32 = u32::MAX - 2;

/// How many pages a focused structure pass can name. The pass numbers from
/// [`STRUCTURE_ONLY`] down are `STRUCTURE_ONLY - 1 - n` for page `n`, so the
/// focus rides in the pass number and every layer that already carries a
/// `u32` — the wasm-bindgen surface included — can ask for it without a new
/// argument.
pub const STRUCTURE_FOCUS_MAX: u32 = 1 << 24;

/// The structure pass focused on page `n` (0-based): the branch of the page
/// tree down to that page, and that page's contents and resources.
pub const fn structure_at(n: u32) -> u32 {
    STRUCTURE_ONLY - 1 - n
}

/// Whether `page` asks for the structure, focused or not.
pub fn is_structure(page: u32) -> bool {
    page <= STRUCTURE_ONLY && page > STRUCTURE_ONLY - 1 - STRUCTURE_FOCUS_MAX
}

/// The page a focused structure pass is focused on; `None` for
/// [`STRUCTURE_ONLY`] itself (no focus) or for a pass that is not one.
pub fn structure_focus(page: u32) -> Option<u32> {
    if page < STRUCTURE_ONLY && is_structure(page) {
        Some(STRUCTURE_ONLY - 1 - page)
    } else {
        None
    }
}

/// How far a missing range is widened on both sides, in bytes. Small enough
/// that a guess costs little on a slow link, large enough to swallow the rest
/// of the object that caused it and its neighbours.
const FETCH_SLACK: usize = 16 * 1024;

/// Up to this size, a structure pass asks for the rest of the file in one go:
/// the object graph reaches nearly every object, and reading it piecemeal costs
/// a request and a restart of the walk per round. Above it, the old way.
const WHOLE_FILE_MAX: usize = 96 << 20;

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

/// Milliseconds on the page's monotonic clock. `std::time::Instant` panics on
/// wasm, and these are the lines that say where a slow page went, so they have
/// to work exactly there; off wasm (a test run) the clock is always 0 ms.
fn now_ms() -> f64 {
    #[cfg(all(feature = "webgpu", target_arch = "wasm32"))]
    {
        web_sys::window()
            .and_then(|w| w.performance())
            .map(|p| p.now())
            .unwrap_or(0.0)
    }
    #[cfg(not(all(feature = "webgpu", target_arch = "wasm32")))]
    {
        0.0
    }
}

/// One timing line on the browser console. The audited module has no imports
/// and no console, so there it is nothing at all; the GPU module is where a
/// reader can see it and where a slow page is worth asking about.
fn log_ms(line: &str) {
    #[cfg(all(feature = "webgpu", target_arch = "wasm32"))]
    web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(line));
    #[cfg(not(all(feature = "webgpu", target_arch = "wasm32")))]
    let _ = line;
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
    /// The operators that painted in the asked-for rectangle are in
    /// `Doc::hit`; take them with [`Doc::take_hit`].
    Hit,
    /// A page's content stream, as operators; take it with [`Doc::take_ops`].
    Ops,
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
    #[cfg(feature = "cpu")]
    Page(String),
    Outline(String),
    Structure(String),
    /// Which operators painted in a rectangle, as JSON.
    Hit(String),
    /// A page's content stream as numbered operators, as JSON.
    Ops(String),
    /// A page as a vello scene, with its size in device pixels.
    #[cfg(feature = "webgpu")]
    Scene(vello::Scene, u32, u32),
}

/// One document, and the bytes of it that have arrived.
pub struct Doc {
    cache: RangeCache,
    /// The path cache both renderers share: glyph outlines as pathfinder
    /// outlines, cached per font. The SVG pass and the hit pass use it; a
    /// scene pass keeps its own (`scene_render`).
    render: Cache<OutlineBuilder>,
    /// The same document, drawn into vello scenes instead of SVG. A second
    /// cache because the two backends keep different per-page state (decoded
    /// fonts, images); the document is parsed twice, once per renderer, and
    /// only one of them is ever used by a given host.
    #[cfg(feature = "webgpu")]
    scene_render: Cache<SceneBuilder>,
    #[cfg(feature = "cpu")]
    ready: Option<(u32, String)>,
    /// The scene `prepare_scene` just built, and its pixel size.
    #[cfg(feature = "webgpu")]
    ready_scene: Option<(u32, vello::Scene, u32, u32)>,
    /// The page the reader is on, as far as the structure walk is concerned:
    /// set by the last page the host drew. The structure pane follows this
    /// page's branch of the tree instead of reading every page in it.
    focus_page: Option<u32>,
    opened: Option<u32>,
    outline: Option<String>,
    structure: Option<String>,
    /// The hit list the last successful hit pass built, and its page.
    hit: Option<(u32, String)>,
    /// The operator listing the last successful ops pass built, and its page.
    ops: Option<(u32, String)>,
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
            #[cfg(feature = "cpu")]
            ready: None,
            #[cfg(feature = "webgpu")]
            ready_scene: None,
            focus_page: None,
            opened: None,
            outline: None,
            structure: None,
            hit: None,
            ops: None,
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
        // A page the host draws is the page the reader is on, and the structure
        // pane scopes its walk to it. The pseudo-passes do not move that: the
        // graph a host asks for without naming a page is the graph of the page
        // it last drew.
        if page < STRUCTURE_ONLY && !is_structure(page) {
            self.focus_page = Some(page);
        }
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
        if page < STRUCTURE_ONLY && !is_structure(page) {
            self.focus_page = Some(page);
        }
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
        #[cfg(feature = "cpu")]
        {
            self.ready = None;
        }
        self.outline = None;
        self.structure = None;
        self.hit = None;
        self.ops = None;
        #[cfg(feature = "webgpu")]
        {
            self.ready_scene = None;
        }
        let len = self.cache.len();
        let mut misses = misses;
        if is_structure(page) && len > 0 && len <= WHOLE_FILE_MAX && self.cache.held() < len {
            // The graph reaches nearly every object in the document, and a
            // round of "fetch what is missing, ask again" is a request and a
            // restart of the walk: a 968-page book spent thirty of them. The
            // pane is asked for once per page turn, so the rest of the file is
            // asked for once, and the walk runs over bytes already here.
            misses.push(0..len);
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
            #[cfg(feature = "cpu")]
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
            Ok(Passed::Hit(json)) => {
                self.hit = Some((page, json));
                self.error = None;
                Ready::Hit
            }
            Ok(Passed::Ops(json)) => {
                self.ops = Some((page, json));
                self.error = None;
                Ready::Ops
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
    #[cfg(feature = "cpu")]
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

    /// Run one pass whose only product is the list of operators that painted
    /// inside `rect`: `[x0, y0, x1, y1]` in **device pixels**, the same space
    /// `prepare_scene` draws the page in at `scale`.
    ///
    /// Nothing is rasterised and nothing is kept: the pass walks the page and
    /// asks each paint whether its box touches `rect`. It is one page render's
    /// worth of parsing, on a click, never on a page turn.
    pub fn prepare_hit(&mut self, page: u32, rect: (f32, f32, f32, f32), scale: f32) -> Ready {
        let out = self.pass_hit(page, rect, scale);
        self.dispatch(page, out)
    }

    /// The hit list `prepare_hit` just built, if it is for `page`.
    pub fn take_hit(&mut self, page: u32) -> Option<String> {
        match self.hit.take() {
            Some((p, json)) if p == page => Some(json),
            _ => None,
        }
    }

    /// The page's own content stream as numbered operators: what a reader
    /// looks at to make sense of a hit list.
    pub fn prepare_ops(&mut self, page: u32) -> Ready {
        let out = self.pass_ops(page);
        self.dispatch(page, out)
    }

    /// The operator listing `prepare_ops` just built, if it is for `page`.
    pub fn take_ops(&mut self, page: u32) -> Option<String> {
        match self.ops.take() {
            Some((p, json)) if p == page => Some(json),
            _ => None,
        }
    }

    /// One stream object, decoded, as text. `id` and `gen` are the object
    /// number and generation the structure pane shows.
    ///
    /// A viewer that can say "this glyph came from op 4121" has to be able to
    /// show op 4121, which means showing the stream it lives in. Binary
    /// streams (fonts, images) come out as lossy text: readable enough to
    /// recognise, and no attempt is made to pretend it is a document.
    pub fn stream(&mut self, id: u64, gen: u64) -> Result<String, String> {
        /// Enough of a stream to read an operator out of it, not enough to
        /// hand a page's worth of images back to a tab as a string.
        const MAX: usize = 256 * 1024;
        let Doc { cache, .. } = self;
        let (reader, _log) = LazyReader::new(cache);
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
            let resolver = file.resolver();
            let reference = pdf_render::pdf::object::PlainRef { id, gen };
            let primitive = resolver.resolve(reference).map_err(|e| e.to_string())?;
            let pdf_render::pdf::primitive::Primitive::Stream(stream) = primitive else {
                return Err(format!("object {id} {gen} is not a stream"));
            };
            let stream = pdf_render::pdf::object::Stream::<pdf_render::pdf::primitive::Dictionary>::from_stream(stream, &resolver)
                .map_err(|e| e.to_string())?;
            let data = stream.data(&resolver).map_err(|e| e.to_string())?;
            let cut = data.len().min(MAX);
            let mut text = String::from_utf8_lossy(&data[..cut]).into_owned();
            if cut < data.len() {
                text.push_str(&format!("\n… {} of {} bytes shown", cut, data.len()));
            }
            Ok(text)
        })();
        drop(reader);
        out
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
        // Only the SVG half below uses the path cache.
        #[cfg(not(feature = "cpu"))]
        let _ = render;
        let (reader, log) = LazyReader::new(cache);
        let started = now_ms();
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
            let loaded = now_ms();
            if page == OPEN_ONLY {
                return Ok(Passed::Opened(file.num_pages()));
            }
            if page == OUTLINE_ONLY {
                let json = outline::json(&outline::entries(&file.resolver(), file.get_root()));
                return Ok(Passed::Outline(json));
            }
            if is_structure(page) {
                let catalog = file.get_root();
                let resolver = file.resolver();
                let pages = outline::pages(&resolver, &catalog);
                let walked = now_ms();
                // The page the reader is on: the pass names one, or else it is
                // the page the host last drew. The walk follows that branch of
                // the tree and reads that page; the map of the other 967 pages
                // is a list of rows, and costs nothing.
                let focused = structure_focus(page).or(self.focus_page);
                let focus = focused
                    .and_then(|i| pages.get(i as usize))
                    .copied()
                    .flatten();
                let json = structure::json(&resolver, &structure::TrailerView::of(&file), &pages, focus);
                // Where the pane's first wait went: the trailer and page tree,
                // the walk over the objects it follows, then the JSON the pane
                // parses. Two places read it — the console, and the pane's own
                // readout, which cannot see the console.
                let note = format!(
                    "load {:.0} ms, pages {:.0} ms, walk {:.0} ms, {} objects, {} KiB{}",
                    loaded - started,
                    walked - loaded,
                    now_ms() - walked,
                    json.matches("\"kind\":").count(),
                    json.len() / 1024,
                    match focused {
                        Some(i) => format!(", focus page {}", i + 1),
                        None => String::new(),
                    },
                );
                log_ms(&format!("structure: {note}"));
                // `note` carries no quote or backslash to escape: it is counts,
                // units and comma-separated labels.
                let json = format!("{},\"log\":\"{note}\"}}", &json[..json.len() - 1]);
                return Ok(Passed::Structure(json));
            }
            // The SVG half of the pass. A `webgpu` build has no SVG writer and
            // no PNG encoder for a figure, so this block is not compiled at
            // all rather than reached and failed.
            #[cfg(feature = "cpu")]
            {
            let page_obj = file.get_page(page).map_err(|e| e.to_string())?;
            let resolver = file.resolver();
            let pg = page + 1;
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
            let drawn = now_ms();
            let failures = backend.image_failures().to_vec();
            let page = backend.finish();
            let svg = svg::combine(page, &scope);
            // The same breakdown as the GPU line, for the path that answers in
            // SVG: parse the objects the page reachable, walk its content
            // stream, then write the document out.
            log_ms(&format!(
                "svg page {}: load {:.0} ms, draw {:.0} ms, finish {:.0} ms, {} KiB",
                pg,
                loaded - started,
                drawn - loaded,
                now_ms() - drawn,
                svg.len() / 1024,
            ));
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
            }
            #[cfg(not(feature = "cpu"))]
            {
                let _ = (page, started, loaded);
                Err("built without the `cpu` feature: this module draws scenes".into())
            }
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
            if page == OUTLINE_ONLY || is_structure(page) {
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

    /// The hit pass: the page drawn into a recorder instead of a scene.
    ///
    /// The same transform as `pass_scene` — `scale` device pixels per page
    /// unit, the page at the origin — so a rectangle measured on the canvas is
    /// a rectangle in the same coordinates the recorder tests against.
    fn pass_hit(
        &mut self,
        page: u32,
        rect: (f32, f32, f32, f32),
        scale: f32,
    ) -> (Result<Passed, String>, Vec<Range<usize>>) {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale.clamp(0.01, 64.0)
        } else {
            1.0
        };
        let region = RectF::from_points(
            Vector2F::new(rect.0.min(rect.2), rect.1.min(rect.3)),
            Vector2F::new(rect.0.max(rect.2), rect.1.max(rect.3)),
        );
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
            if page == OPEN_ONLY || page == OUTLINE_ONLY || is_structure(page) {
                return Err("that pass records no page".into());
            }
            let page_obj = file.get_page(page).map_err(|e| e.to_string())?;
            let resolver = file.resolver();
            let mut backend = hit::HitBackend::new(render, region);
            let zoom = Transform2F::row_major(scale, 0.0, 0.0, 0.0, scale, 0.0);
            render_page(&mut backend, &resolver, &page_obj, zoom).map_err(|e| e.to_string())?;
            Ok(Passed::Hit(backend.json(page)))
        })();
        drop(reader);
        (out, log.take())
    }

    /// The page's own content stream, operator by operator, with the index
    /// the hit list uses. No backend: nothing is drawn, so it costs a parse.
    fn pass_ops(&mut self, page: u32) -> (Result<Passed, String>, Vec<Range<usize>>) {
        /// A page of the spec has a few thousand operators; a page that
        /// claims a million is not one a reader will scroll.
        const MAX_OPS: usize = 20000;
        let Doc { cache, .. } = self;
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
            if page == OPEN_ONLY || page == OUTLINE_ONLY || is_structure(page) {
                return Err("that pass lists no page".into());
            }
            let page_obj = file.get_page(page).map_err(|e| e.to_string())?;
            let resolver = file.resolver();
            let mut list = String::with_capacity(4096);
            list.push_str("{\"page\":");
            list.push_str(&page.to_string());
            list.push_str(",\"src\":\"");
            {
                let r = page_obj.get_ref();
                list.push_str(&format!("{} {}", r.id, r.gen));
            }
            list.push_str("\"");
            list.push_str(",\"ops\":[");
            let mut n = 0usize;
            let mut capped = false;
            if let Some(contents) = page_obj.contents.as_ref() {
                for (i, op) in contents.ops(&resolver).enumerate() {
                    if i >= MAX_OPS {
                        capped = true;
                        break;
                    }
                    let Ok(op) = op else {
                        // A stream that stops making sense ends here, the way
                        // it ends the page.
                        capped = true;
                        break;
                    };
                    if i > 0 {
                        list.push(',');
                    }
                    list.push('"');
                    // JSON with the operator between the quotes: the text is
                    // the content stream's own syntax.
                    for c in hit::op_text(&op).chars() {
                        match c {
                            '"' => list.push_str("\\\""),
                            '\\' => list.push_str("\\\\"),
                            '\n' => list.push_str("\\n"),
                            c if (c as u32) < 0x20 => list.push_str(&format!("\\u{:04x}", c as u32)),
                            c => list.push(c),
                        }
                    }
                    list.push('"');
                    n = i + 1;
                }
            }
            list.push_str("],\"count\":");
            list.push_str(&n.to_string());
            list.push_str(",\"truncated\":");
            list.push_str(if capped { "true" } else { "false" });
            list.push('}');
            Ok(Passed::Ops(list))
        })();
        drop(reader);
        (out, log.take())
    }
}
