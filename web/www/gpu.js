// The GPU renderer, on the page's own thread.
//
// The SVG module runs in a worker and hands the page a string (`worker.js`);
// this one cannot, or rather should not: a canvas is drawn on by whoever owns
// it, and carrying an OffscreenCanvas per page across a `postMessage` to save
// an SVG string would cost more than it saves. So when WebGPU is there the
// document lives here, and the worker is what the fallback uses.
//
// What it renders is the same `pdf_render`, over the same `doc.js`: the module
// is a wasm-bindgen one — a class, typed arrays in and out, imports for the
// DOM it draws on — so `bridge()` gives it the shape `doc.js` drives (the C
// ABI's `pdf_*` functions over the module's memory) and nothing in `doc.js`
// has to know which module it is talking to.

// The wasm-bindgen module's exports, bound by `start` from the glue script
// that rides with the wasm it was generated from. Loaded there, not imported
// at the top: the glue is fetched under the same build name as the module, and
// glue from an older build does not export what this file uses.
let init, Viewer, GpuDevice, mem_alloc, mem_free, set_clips, set_max_draws;
import { adopt, Doc, HttpSource, parseTable } from './doc.js?v=78';
import { Sealed } from './seal.js';

/** A document that is already in memory: every byte of a file the reader
 *  dropped on the page. `Doc` asks its source for ranges, so the two fields
 *  and one method are all a source is. */
class BytesSource {
    constructor(bytes) {
        this.bytes = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
        this.length = this.bytes.length;
    }

    /** Bytes `[start, start + len)`. No wire, so nothing can come back short. */
    async read(start, len) {
        return this.bytes.subarray(start, Math.min(start + len, this.length));
    }
}

/** The module's linear memory; one per module instance, and it never moves —
 *  it only grows, so a view is made per use, never kept. */
let memory = null;
/** The one device every document of this page draws on. */
let device = null;
/** Device pixels per page unit for the pass in flight. */
let scale = 1;
/** Why the last pass failed, when the module threw instead of reporting. */
let failure = null;
/** `?gputest=1`: log what the device and the drawn texture are, and put a
 *  magenta frame on a canvas of its own. For a page that comes out black. */
let GPUTEST = false;

const encoder = new TextEncoder();

/** The largest texture a WebGPU device is guaranteed to hold (the floor of
 *  `maxTextureDimension2D`): a canvas past this does not draw at all. */
const MAX_SIDE = 8192;

/** Whether this browser can try at all: `navigator.gpu` present and an
 *  adapter to be had. A false here costs one promise, not a fallback. */
export async function usable() {
    if (!navigator.gpu) return false;
    try {
        return !!(await navigator.gpu.requestAdapter());
    } catch {
        return false;
    }
}

/** Load the module, get the device, and give `doc.js` its adapter. Throws when
 *  either step fails — the caller then keeps the worker. */
export async function start(wasmUrl, build) {
    const glue = await import(`./pdf_gpu.js?v=${build ?? ""}`);
    init = glue.default;
    Viewer = glue.Viewer;
    GpuDevice = glue.GpuDevice;
    mem_alloc = glue.mem_alloc;
    mem_free = glue.mem_free;
    set_clips = glue.set_clips;
    set_max_draws = glue.set_max_draws;
    await init({ module_or_path: wasmUrl });
    // The device first, and on its own: making it is the only step that has to
    // wait, and doing it here keeps every `Viewer` call synchronous, so a zoom
    // redrawing a page can never find the document borrowed.
    device = await GpuDevice.new();
    // The module has one linear memory for every document; a throwaway Viewer
    // is the cheapest way to the handle, and it has to exist after `init`.
    const probe = new Viewer(0);
    memory = probe.memory();
    probe.free();
    adopt(bridge());
    // What the device turned out to be, always: one line, and the first thing
    // to look at when a page is not what was expected.
    GPUTEST = new URLSearchParams(location.search).has("gputest");
    console.log(`gpu: ${device.info()}`);
    // Which module this page actually got: the one question a cached entry
    // document makes impossible to answer from the lines that follow alone.
    console.log(`gpu build: ${build ?? "unversioned"} (diag ${GPUTEST ? "on" : "off"})`);
    if (GPUTEST) demoCanvas();
    return true;
}

/** `?gputest=1`: a magenta frame in the corner of the page, drawn by the same
 *  device through the same surface path a page takes — no vello, no blit. */
function demoCanvas() {
    const canvas = document.createElement("canvas");
    canvas.title = "gpu selftest: magenta means the surface and the present work";
    canvas.style.cssText =
        "position:fixed;top:8px;right:8px;width:120px;height:40px;z-index:99;border:1px solid #e0346b";
    document.body.append(canvas);
    try {
        device.demo(canvas, 120, 40);
        console.log("gpu demo: presented a magenta frame");
    } catch (e) {
        console.log(`gpu demo failed: ${e.message || e}`);
    }
}

/** `?gputest=1`: four plain-rectangle scenes with 0/1/3 clip layers, then
 *  the first page drawn each way of pushing clip chains, reading the canvas
 *  back after each. There is no WebGPU here to try this on, so one load has
 *  to answer all of it. The rectangles say whether a clip *layer* paints at
 *  all on this device (`gpu cliptest N`); the page says whether the chain
 *  this renderer pushes is the problem: `all` is the page as shipped,
 *  `inner` pushes only the innermost link, and `none` is the control that is
 *  known to paint. */
async function diagClips(viewer, canvas) {
    // Every result also goes into one line at the end, and into the tab
    // title: these batches arrive out of order and sometimes with lines
    // missing, and an answer split over nine lines that may not all arrive
    // is not an answer.
    const report = [];
    const say = (s) => {
        report.push(s);
        console.log(`gpu diag ${report.length}: ${s}`);
    };
    const ink = async () => {
        const p = device.probe();
        if (!p) return "no page texture";
        try {
            const heard = await p;
            const m = /ink (\d+)\/(\d+) \(([\d.]+)%\)/.exec(heard);
            return m ? `${m[3]}%` : heard;
        } catch (e) {
            return `probe failed ${e && e.message ? e.message : e}`;
        }
    };
    say("start");
    // First: the same three plain rectangles, drawn with 0, 1 and 3 clip
    // layers. A blank here is a vello clip layer this device cannot paint,
    // with no page content involved at all; rectangles here and blank there
    // means the layers are fine and the clip chain is not.
    for (const v of [0, 1, 2, 3]) {
        try {
            viewer.rect_test_clip(0, canvas, canvas.width, canvas.height, v);
            say(`cliptest ${v}: ${await ink()}`);
        } catch (e) {
            say(`cliptest ${v}: failed ${e && e.message ? e.message : e}`);
        }
    }
    for (const mode of ["all", "inner", "none"]) {
        try {
            set_clips(mode);
            const size = viewer.draw(0, canvas, scale);
            say(`${mode}: ${size ? size.join("x") : "no page"} ${await ink()}`);
        } catch (e) {
            say(`${mode}: failed ${e && e.message ? e.message : e}`);
        }
    }
    // Then: the page, cut into prefixes of its draw list, clips on. Ink that
    // disappears at some prefix names the draw that costs it — which is the
    // one fact no guess about vello's clip pipeline has yet given us.
    set_clips("all");
    for (const n of [1, 16, 256, 1024, 4096, 16384, 65536]) {
        try {
            set_max_draws(n);
            const size = viewer.draw(0, canvas, scale);
            say(`sweep ${n}: ${size ? size.join("x") : "no page"} ${await ink()}`);
        } catch (e) {
            say(`sweep ${n}: failed ${e && e.message ? e.message : e}`);
        }
    }
    set_max_draws(0);
    // Leave the page as it shipped, drawn the way it will be from now on.
    set_clips("all");
    try {
        viewer.draw(0, canvas, scale);
    } catch (e) {
        // The lines above said why; nothing to add.
    }
    const text = report.join(" ; ");
    console.log(`gpu diag report: ${text}`);
    document.title = `gpu ${text}`;
}

/** One `u32`, live. */
const word = (ptr) => new Uint32Array(memory.buffer, ptr, 1);

/** Hand a string out as `[ptr, len]` in the module's memory, the way the C ABI
 *  hands out its JSON: the caller frees it with `pdf_buf_free`. */
function outText(text, outLen) {
    if (text == null || text.length === 0) {
        word(outLen)[0] = 0;
        return 0;
    }
    const bytes = encoder.encode(text);
    const ptr = mem_alloc(bytes.length);
    new Uint8Array(memory.buffer, ptr, bytes.length).set(bytes);
    word(outLen)[0] = bytes.length;
    return ptr;
}

/** A pass's range table into the module's memory, flat as `[start, len, …]`.
 *  A pass with nothing left to fetch is a null pointer and a count of 0, the
 *  same shape `doc.js` reads from the C ABI. */
function tableOut(table, outCount) {
    if (!table || table.length === 0) {
        word(outCount)[0] = 0;
        return 0;
    }
    const ptr = mem_alloc(table.length * 4);
    new Uint32Array(memory.buffer, ptr, table.length).set(table);
    word(outCount)[0] = table.length / 2;
    return ptr;
}

/** The C ABI's surface, over the wasm-bindgen one. */
function bridge() {
    return {
        get memory() {
            return memory;
        },
        // The module behind this surface is the wasm-bindgen one, whose
        // `viewer_needs` treats a pass number below `STRUCTURE_ONLY` as an
        // ordinary page. So the shim says ABI 1 and the structure pane falls
        // back to the whole document; it goes to 2 with the module that knows
        // focused structure passes.
        pdf_abi: () => 1,

        pdf_buf_alloc: (len) => mem_alloc(len),
        pdf_buf_free: (ptr, len) => mem_free(ptr, len),
        pdf_doc_new: (len) => {
            const viewer = new Viewer(len);
            viewer.attach(device);
            return viewer;
        },
        pdf_doc_free: (viewer) => viewer.free(),
        pdf_supply: (viewer, offset, ptr, len) => viewer.supply(offset, ptr, len),
        pdf_fonts: (viewer, ptr, len) => viewer.fonts(ptr, len),

        /** The zoom the next pass draws at; the SVG module has no such thing. */
        pdf_page_scale: (_viewer, z) => {
            scale = z;
        },

        /** One pass: a range table (`[start, len, …]`, `count` pairs) or
         *  nothing. A failure is `0xFFFF_FFFF` in the out-parameter, like the
         *  C ABI, because that is the shape `doc.js` reads. */
        pdf_page_needs: (viewer, page, outCount) => {
            let table;
            try {
                // `None` comes back as `undefined` from wasm-bindgen, not null.
                table = viewer.needs(page, scale) || null;
            } catch (e) {
                failure = e && e.message ? String(e.message) : String(e);
                word(outCount)[0] = 0xffffffff;
                return 0;
            }
            if (!table || table.length === 0) {
                word(outCount)[0] = 0;
                return 0;
            }
            const ptr = mem_alloc(table.length * 4);
            new Uint32Array(memory.buffer, ptr, table.length).set(table);
            word(outCount)[0] = table.length / 2;
            return ptr;
        },
        /** The hit pass, on a click: which operators painted inside a
         *  rectangle of device pixels. Same handshake as `pdf_page_needs` —
         *  fetch the table, call again, then read `pdf_hit`. */
        pdf_hit_needs: (viewer, page, x0, y0, x1, y1, scale, outCount) => {
            let table;
            try {
                table = viewer.hit_needs(page, x0, y0, x1, y1, scale) || null;
            } catch (e) {
                failure = e && e.message ? String(e.message) : String(e);
                word(outCount)[0] = 0xffffffff;
                return 0;
            }
            return tableOut(table, outCount);
        },
        pdf_hit: (viewer, page, outLen) => outText(viewer.hit(page), outLen),

        /** The page's own content stream as numbered operators: the pass that
         *  says what "op 4121" is. */
        pdf_ops_needs: (viewer, page, outCount) => {
            let table;
            try {
                table = viewer.ops_needs(page) || null;
            } catch (e) {
                failure = e && e.message ? String(e.message) : String(e);
                word(outCount)[0] = 0xffffffff;
                return 0;
            }
            return tableOut(table, outCount);
        },
        pdf_ops: (viewer, page, outLen) => outText(viewer.ops(page), outLen),

        /** One stream object, decoded, as text — capped at 256 KiB. */
        pdf_stream: (viewer, id, gen, outLen) => {
            let text;
            try {
                text = viewer.stream(id, gen);
            } catch (e) {
                failure = e && e.message ? String(e.message) : String(e);
                word(outLen)[0] = 0;
                return 0;
            }
            return outText(text, outLen);
        },

        pdf_ranges_free: (ptr, count) => {
            if (ptr && count !== 0xffffffff) mem_free(ptr, count * 8);
        },

        /** The page onto a canvas: `[width, height]` in device pixels, or null
         *  when the page could not be built. Synchronous — see `start`. */
        pdf_page_draw: (viewer, page, canvas) => {
            const size = viewer.draw(page, canvas, scale);
            if (GPUTEST && size) {
                // What the device and the canvas turned out to be, once there
                // is a target and a configured surface to describe.
                console.log(`gpu after page ${page + 1}: ${device.info()}`);
                // Three plain rectangles through vello at the same size, then
                // read the page again. If they land, vello paints on this
                // device and the fault is in the scene the renderer built; if
                // they do not, vello paints nothing here at all. First page
                // only, so the canvases further down keep the page they drew.
                const rect = () => {
                    if (page !== 0) return;
                    try {
                        viewer.rect_test(page, canvas, size[0], size[1]);
                        console.log(`gpu rect test: three rectangles drawn on page 1`);
                        const q = device.probe();
                        if (q) {
                            q.then((rect) => console.log(`gpu probe rect: ${rect}`))
                             .catch((e) => console.log(`gpu rect probe failed: ${e && e.message ? e.message : e}`));
                        } else {
                            console.log("gpu rect probe: no page texture to read");
                        }
                    } catch (e) {
                        console.log(`gpu rect test failed: ${e && e.message ? e.message : e}`);
                    }
                };
                const p = device.probe();
                if (!p) {
                    console.log("gpu probe: no page texture to read");
                    rect();
                    return size;
                }
                p.then((heard) => {
                    console.log(`gpu probe page ${page + 1}: ${heard}`);
                    rect();
                    // Right after the readback settles, not on a timer: a
                    // reload, a zoom, or a page that never goes idle must not
                    // be able to keep the answer out of the log.
                    if (page === 0) setTimeout(() => diagClips(viewer, canvas), 0);
                }).catch((e) => {
                    console.log(`gpu probe failed: ${e && e.message ? e.message : e}`);
                    rect();
                    if (page === 0) setTimeout(() => diagClips(viewer, canvas), 0);
                });
            }
            return size;
        },
        pdf_page_release: (viewer, page) => viewer.release(page),

        pdf_num_pages: (viewer) => viewer.num_pages(),
        pdf_held: (viewer) => viewer.held(),
        pdf_outline: (viewer, outLen) => outText(viewer.outline(), outLen),
        pdf_structure: (viewer, outLen) => outText(viewer.structure(), outLen),
        pdf_error: (viewer, outLen) => {
            const why = viewer.error() || failure;
            failure = null;
            return outText(why, outLen);
        },
    };
}

/** Bytes of a PDF at `url`, without reading it: HEAD, else a one-byte range. */
async function fileLength(url) {
    const head = await fetch(url, { method: 'HEAD' });
    const len = head.headers.get('content-length');
    if (head.ok && len) return Number(len);
    const probe = await fetch(url, { headers: { Range: 'bytes=0-0' } });
    const range = probe.headers.get('content-range'); // "bytes 0-0/123456"
    const total = range && range.split('/').pop();
    if (!total || total === '*') throw new Error(`${url}: the server does not say how large it is`);
    return Number(total);
}

/** The sender's per-page table, if it shipped one: `<pdf>.tbl` next to the
 *  file. No table is not an error. */
async function loadTable(url) {
    try {
        const response = await fetch(`${url}.tbl`);
        if (!response.ok) return null;
        return parseTable(await response.text());
    } catch (e) {
        console.log(`no range table: ${e.message || e}`);
        return null;
    }
}

/** A document drawn on this thread, with the same surface `Remote` has — so
 *  `index.html` chooses a renderer by choosing which object to open, and
 *  nothing above it has to branch again except where the page lands. */
export class GpuDocument {
    pages = 0;
    length = 0;
    hasTable = false;
    tableToc = [];
    /** This renderer draws onto a canvas, not into a string. */
    ink = true;
    /** Milliseconds the last page took, drawing included: the readout's
     *  "off-thread" number is this one's "on this thread". */
    workerMs = 0;
    /** The page's own size in CSS px, from the last draw: what the next one
     *  needs to keep inside one texture. */
    #css = null;
    #doc = null;

    get bytes() {
        return this.#doc ? this.#doc.bytes : 0;
    }

    get requests() {
        return this.#doc ? this.#doc.requests : 0;
    }

    get preload() {
        return this.#doc ? this.#doc.preload : { bytes: 0, requests: 0 };
    }

    async open({ url, key, fonts }) {
        const source = key ? await Sealed.open(url, key) : new HttpSource(url, await fileLength(url));
        const doc = new Doc(source);
        this.#doc = doc;
        const fontBytes = await doc.fonts(fonts);
        const table = await loadTable(url);
        if (table) {
            doc.setTable(table);
            this.hasTable = true;
            this.tableToc = table.toc;
        }
        this.pages = await doc.open();
        this.length = source.length;
        return {
            pages: this.pages,
            length: this.length,
            fonts: fontBytes,
            hasTable: this.hasTable,
            tableToc: this.tableToc,
            tablePages: table ? table.pages.size : 0,
            bytes: doc.bytes,
            requests: doc.requests,
            preload: { ...doc.preload },
        };
    }

    /** A file this device handed over whole: no server, so no table and no
     *  ranges — the bytes are here and a read is a subarray. Same document,
     *  same renderer; a file dropped on the page must not be the one case
     *  that draws in another renderer. */
    async openLocal({ bytes, fonts }) {
        const source = new BytesSource(bytes);
        const doc = new Doc(source);
        this.#doc = doc;
        const fontBytes = await doc.fonts(fonts);
        this.pages = await doc.open();
        this.length = source.length;
        return {
            pages: this.pages,
            length: this.length,
            fonts: fontBytes,
            hasTable: false,
            tableToc: [],
            tablePages: 0,
            bytes: doc.bytes,
            requests: doc.requests,
            preload: { ...doc.preload },
        };
    }

    /** One page drawn onto `canvas` at `z` CSS px per page unit, or — if the
     *  canvas is refused — the SVG string as usual. */
    async page(index, canvas, z) {
        const t0 = performance.now();
        // The module works in device pixels per page unit (1/72"), the page is
        // laid out in CSS pixels: 96 of them to the inch, and the device pixel
        // ratio on top so the text is as sharp as the screen — a canvas drawn
        // at CSS pixels and stretched onto a DPR-2 panel is an upscaled page.
        //
        // One texture is still one texture: past the device's largest, the draw
        // fails and the page falls back to SVG, so a big page at a deep zoom is
        // drawn at the sharpest ratio that still fits.
        const dpr = Math.min(Math.max(window.devicePixelRatio || 1, 1), 4);
        let sharp = dpr;
        if (this.#css) {
            const room = Math.min(MAX_SIDE / Math.max(this.#css[0] * z, 1), MAX_SIDE / Math.max(this.#css[1] * z, 1));
            sharp = Math.min(dpr, Math.max(room, 1));
        }
        // How many CSS pixels an inch is worth here: 96 unless the reader has
        // described the panel (see `cssPPI` in the viewer), because a page at
        // 100% is meant to be its real size on the glass.
        const inch = Math.min(Math.max(Number(globalThis.PDF_CSS_PPI) || 96, 24), 1200);
        // …and the module's scene is not in points. `render::page_bounds`
        // multiplies the media box by 25.4/72 (`SCALE`): the render space is
        // millimetres, so a `scale` of s draws an A4 sheet 210·s px wide and
        // not 595.276·s. That is a factor 72/25.4 short of the "device pixels
        // per 1/72 inch" its own doc comment promises, and it is why a GPU
        // page came out 472.5 CSS px wide for A4 — 114 px to the inch where
        // the panel is 162, a third of its real size, while the SVG path (which
        // reads the page's millimetres and converts them) was right. The
        // factor belongs in `pass_scene`; it is here because a `.wasm` cannot
        // be rebuilt from this side of the wire. `page 1: 210.0x297.0 mm` is
        // the check: the same page at the same zoom, on any panel.
        const PT_PER_MM = 72 / 25.4;
        const scale = z * (inch / 72) * sharp * PT_PER_MM;
        const out = await this.#doc.page(index, canvas, scale);
        this.workerMs = Math.round(performance.now() - t0);
        // Which page the scene line above belongs to: several pages are drawn
        // one after another on load, and the module's own line says the size
        // but not whose. `inch` is the one number a "too small" page turns on —
        // 96 means the panel was never described, 162 on a 324 ppi 4K.
        if (out && out.canvas) {
            const w = out.width / (z * sharp), h = out.height / (z * sharp);
            console.log(`gpu page ${index + 1}: ${out.width}x${out.height} device px = ` +
                `${w.toFixed(1)}x${h.toFixed(1)} css px at z ${z} (inch ${inch}, sharp ${sharp.toFixed(2)})`);
        }
        if (out && out.canvas) {
            // The module's `[width, height]` are device pixels; the column
            // needs the page's own size in CSS px, which a zoom must not change
            // and the panel's pixel ratio must not either. `doc.js` calls this
            // `{ canvas, width, height }`, and the viewer lays out from it —
            // anything else and every page keeps the provisional letter size.
            const width = out.width / (z * sharp), height = out.height / (z * sharp);
            this.#css = [width, height];
            return { canvas: out.canvas, width, height };
        }
        return out;
    }

    /** Which operators painted inside `rect` of page `index`.
     *
     *  `rect` is `[x0, y0, x1, y1]` in the laid-out page's CSS pixels and
     *  `ratio` is the canvas's device pixels per CSS pixel (`canvas.width` over
     *  its on-screen width) — the two numbers a click knows and the module does
     *  not. From them the render scale is exact, whatever the zoom and the
     *  panel: device px per page unit = ratio × CSS px per millimetre.
     *
     *  The page is rendered a second time, into a recorder; the page turn is
     *  untouched. */
    async hit(index, rect, ratio = 1) {
        if (!this.#doc || !this.#doc.hit) return null;
        const inch = Math.min(Math.max(Number(globalThis.PDF_CSS_PPI) || 96, 24), 1200);
        return this.#doc.hit(index, rect.map((v) => v * ratio), ratio * inch / 25.4);
    }

    /** Page `index`'s content stream, numbered, as `doc.js` describes it. */
    ops(index) {
        return this.#doc ? this.#doc.ops(index) : null;
    }

    /** One stream object, decoded, as text. */
    stream(id, gen) {
        return this.#doc ? this.#doc.stream(id, gen) : "";
    }

    prefetch(index) {
        return this.#doc.prefetch(index);
    }

    outline() {
        return this.#doc.outline();
    }

    structure(page) {
        // `page` is the focused pass, which only an ABI 2 module understands:
        // `doc.js` asks this one for the whole document (`bridge` says ABI 1)
        // and the argument is dropped there. Forwarded anyway, so the day the
        // GPU module is rebuilt from this tree and says 2, nothing else has to
        // change.
        return this.#doc.structure(page);
    }

    /** The canvas of `index` has left the document: let the GPU let it go. */
    release(index) {
        if (this.#doc) this.#doc.release(index);
    }

    free() {
        if (this.#doc) this.#doc.free();
        this.#doc = null;
    }
}
