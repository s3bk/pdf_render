/**
 * Notes drawn on a page.
 *
 * A reader marking up a document has no text layer to select from here — the
 * glyphs are paths — so a note is placed the way it is on paper: a box drawn
 * round the passage, and what the reader says about it. The box is kept as
 * fractions of the page, never in pixels: the same note must land on the same
 * words at any zoom, on any screen, and in the reply that quotes it.
 *
 * The notes of a document are kept in this browser (`localStorage`), keyed by
 * the document's address, so they are still there when the page is opened
 * again — a note is a reader's own remark, not something the server knows.
 *
 * Handing them back is the point of the whole thing. The viewer usually sits
 * in a frame: in Tulip, behind a PDF in the conversation. When it does, the
 * notes are posted to the page around it (`tulip-pdf-annotations`), which is
 * what puts them in the composer as a quote to answer. Opened on its own, the
 * viewer has nobody to tell, so it copies them instead.
 *
 * This file is Tulip's. `static/pdf` is a copy of `pdf_render/web/www`, where
 * the viewer is developed: when that copy is refreshed, this file comes with
 * it, and the three lines that import and start it in `index.html` are put
 * back. Nothing else in the viewer depends on it.
 */

/** Where a document's notes live, and what shape they are in. The version is
 *  in the key so that a change to the shape is a new shelf, not a crash on
 *  somebody's old notes. */
const STORAGE = 'pdf-annotations:v1:';

/** The smallest box worth keeping, as a fraction of the page: below this the
 *  drag was a click, and a click gets a box of its own (see `release`). */
const MIN = 0.012;

const uid = () =>
    `n${Date.now().toString(36)}${Math.random().toString(36).slice(2, 7)}`;

const esc = (text) =>
    String(text).replace(
        /[&<>"']/g,
        (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])
    );

const pct = (v) => `${Math.round(v * 100)}%`;
const round = (v) => Math.round(v * 10000) / 10000;

/** Start annotating in this viewer.
 *
 *  `hooks` is what the viewer knows and this file does not: the column of
 *  pages, the dock to put a button in, the readout to say something in, the
 *  name and address of the document, and how to turn a page. Returns the two
 *  things the viewer calls back: `reload` when another document is opened. */
export function annotations(hooks) {
    const pages = hooks.pages;
    const say = hooks.say || (() => {});
    const name = hooks.name || (() => 'document');
    const url = hooks.url || (() => '');
    const pageCount = hooks.pageCount || (() => 0);
    const goTo = hooks.goTo || (() => {});

    style();

    /** The notes of the document open, in the order they were made. */
    let list = [];
    /** Where in `localStorage` they live. */
    let key = '';
    /** Drawing is on: a drag on a page draws a box. */
    let mode = false;
    /** The box being drawn: `{ el, rect, x0, y0, x, y, box, draft }`. */
    let drag = null;
    /** The note the editor is on; `null` while a new box is being described. */
    let editing = null;
    /** The box a new note is about, until it is saved. */
    let draft = null;

    let ui = null;

    // ── the shelf ─────────────────────────────────────────────────────────
    //
    // Two documents can share a name, and one document can be reached by two
    // addresses (`?page=3`). The notes belong to the file, so the key is the
    // address without its query and fragment — a page number in it would give
    // every jump a fresh, empty set of notes.

    function documentKey() {
        const href = url();
        if (href) {
            try {
                const u = new URL(href, location.href);
                return u.pathname;
            } catch {
                return href;
            }
        }
        return `local:${name()}`;
    }

    function ok(note) {
        return (
            note &&
            typeof note === 'object' &&
            Number(note.page) >= 1 &&
            [note.x, note.y, note.w, note.h].every((v) => Number.isFinite(Number(v)))
        );
    }

    function load() {
        key = STORAGE + documentKey();
        let found = [];
        try {
            const raw = localStorage.getItem(key);
            const parsed = raw ? JSON.parse(raw) : [];
            if (Array.isArray(parsed)) found = parsed.filter(ok);
        } catch (e) {
            console.warn(`annotations: ${e && e.message ? e.message : e}`);
        }
        list = found.map((note) => ({
            id: note.id || uid(),
            page: Number(note.page),
            x: Number(note.x),
            y: Number(note.y),
            w: Number(note.w),
            h: Number(note.h),
            note: typeof note.note === 'string' ? note.note : '',
            at: note.at || '',
        }));
    }

    function save() {
        try {
            if (list.length) localStorage.setItem(key, JSON.stringify(list));
            else localStorage.removeItem(key);
        } catch (e) {
            // A full shelf must not lose the note that was just written: say so
            // rather than let the reader believe it was kept.
            say(`could not keep the notes: ${e && e.message ? e.message : e}`);
        }
    }

    // ── the layers ────────────────────────────────────────────────────────
    //
    // Every page in the DOM gets a layer over it: the marks are drawn there,
    // and while drawing is on it is the layer that takes the pointer, so a
    // drag draws a box instead of selecting a page that has no text.
    //
    // A page is rebuilt by the viewer whenever it is rendered or re-rendered
    // (`el.replaceChildren`), which takes the layer with it — hence the
    // observer below, which puts it back on whatever page is in the DOM.

    function layerFor(el) {
        let layer = el.querySelector(':scope > .ann-layer');
        if (!layer) {
            layer = document.createElement('div');
            layer.className = 'ann-layer';
            const marks = document.createElement('div');
            marks.className = 'ann-marks';
            layer.appendChild(marks);
            layer.addEventListener('pointerdown', begin);
            el.appendChild(layer);
        }
        layer.classList.toggle('on', mode);
        return layer;
    }

    function paintLayer(el) {
        const layer = layerFor(el);
        const page = Number(el.dataset.page);
        const box = layer.querySelector('.ann-marks');
        if (!box) return;
        const html = list.filter((note) => note.page === page).map(mark).join('');
        // Written only when it changed: the observer below sees every write,
        // and rewriting the same marks would be an endless conversation
        // between it and this function.
        if (box.dataset.html !== html) {
            box.innerHTML = html;
            box.dataset.html = html;
        }
    }

    function draw() {
        for (const el of pages.querySelectorAll('.page')) paintLayer(el);
    }

    function pageEl(page) {
        return pages.querySelector(`.page[data-page="${page}"]`);
    }

    /** A mark, in the page's own fractions. The number is its place in the
     *  document, which is how the notes are handed over and how a note is
     *  named in the reply. */
    function mark(note) {
        const n = list.indexOf(note) + 1;
        const about = (note.note || 'note').slice(0, 240);
        return (
            `<div class="ann-mark" data-id="${esc(note.id)}" title="${esc(about)}"` +
            ` style="left:${(note.x * 100).toFixed(3)}%;top:${(note.y * 100).toFixed(3)}%;` +
            `width:${(note.w * 100).toFixed(3)}%;height:${(note.h * 100).toFixed(3)}%">` +
            `<span>${n}</span></div>`
        );
    }

    // ── drawing ───────────────────────────────────────────────────────────

    const fraction = (v, start, size) =>
        Math.min(1, Math.max(0, (v - start) / (size || 1)));

    function begin(e) {
        const target = e.target instanceof Element ? e.target : null;
        const onMark = target && target.closest('.ann-mark');
        if (onMark) {
            e.preventDefault();
            e.stopPropagation();
            open(onMark.dataset.id);
            return;
        }
        if (!mode || e.button !== 0) return;
        const page = target && target.closest('.page');
        if (!page) return;
        e.preventDefault();
        e.stopPropagation();
        const rect = page.getBoundingClientRect();
        if (!rect.width || !rect.height) return;
        drag = {
            el: page,
            rect,
            x0: fraction(e.clientX, rect.left, rect.width),
            y0: fraction(e.clientY, rect.top, rect.height),
            x: 0,
            y: 0,
            box: null,
            draft: null,
        };
        drag.x = drag.x0;
        drag.y = drag.y0;
        window.addEventListener('pointermove', stretch);
        window.addEventListener('pointerup', release);
        window.addEventListener('pointercancel', release);
    }

    function stretch(e) {
        if (!drag) return;
        drag.x = fraction(e.clientX, drag.rect.left, drag.rect.width);
        drag.y = fraction(e.clientY, drag.rect.top, drag.rect.height);
        const x = Math.min(drag.x0, drag.x);
        const y = Math.min(drag.y0, drag.y);
        drag.box = { x, y, w: Math.abs(drag.x - drag.x0), h: Math.abs(drag.y - drag.y0) };
        const layer = layerFor(drag.el);
        if (!drag.draft) {
            drag.draft = document.createElement('div');
            drag.draft.className = 'ann-box';
            layer.appendChild(drag.draft);
        }
        Object.assign(drag.draft.style, {
            left: `${x * 100}%`,
            top: `${y * 100}%`,
            width: `${drag.box.w * 100}%`,
            height: `${drag.box.h * 100}%`,
        });
    }

    function release(e) {
        window.removeEventListener('pointermove', stretch);
        window.removeEventListener('pointerup', release);
        window.removeEventListener('pointercancel', release);
        const d = drag;
        drag = null;
        if (!d) return;
        if (d.draft) d.draft.remove();
        if (e && e.type === 'pointercancel') return;

        // A click is a place, not a box: it gets a band across the page at
        // the height of the line that was clicked, wide enough to see and to
        // hit next time. A drag keeps the box it drew.
        let box = d.box;
        if (!box || box.w < MIN || box.h < MIN) {
            const w = box && box.w >= MIN ? box.w : 0.34;
            const x = Math.min(d.x0, 1 - w);
            box = { x, y: Math.max(0, d.y0 - 0.008), w, h: 0.026 };
        }
        open(null, { page: Number(d.el.dataset.page), ...box });
    }

    // ── the editor ────────────────────────────────────────────────────────

    function open(id, box) {
        const u = chrome();
        editing = id ? list.find((note) => note.id === id) || null : null;
        draft = editing ? null : box;
        if (!editing && !draft) return;

        u.editor.hidden = false;
        u.head.textContent = `Page ${editing ? editing.page : draft.page}`;
        u.text.value = editing ? editing.note : '';
        u.remove.hidden = !editing;

        // Beside the box, under it where there is room: the passage stays in
        // sight while the note is written. Kept inside the window, because a
        // box at the bottom of the page has nothing under it.
        const note = editing || draft;
        const el = pageEl(note.page);
        const r = el ? el.getBoundingClientRect() : null;
        let left = r ? r.left + note.x * r.width : window.innerWidth / 2 - u.editor.offsetWidth / 2;
        let top = r ? r.top + (note.y + note.h) * r.height + 8 : 120;
        left = Math.min(Math.max(8, left), Math.max(8, window.innerWidth - u.editor.offsetWidth - 8));
        top = Math.min(Math.max(60, top), Math.max(60, window.innerHeight - u.editor.offsetHeight - 8));
        u.editor.style.left = `${left}px`;
        u.editor.style.top = `${top}px`;
        u.text.focus();
    }

    function close() {
        editing = null;
        draft = null;
        if (ui) ui.editor.hidden = true;
    }

    function commit() {
        const u = chrome();
        const text = u.text.value.trim();
        // An empty note says nothing: a box with no remark is a smudge on
        // somebody's page, and one more thing in the reply to explain.
        if (!text) {
            drop(editing);
            close();
            return;
        }
        if (editing) {
            editing.note = text;
            editing.at = new Date().toISOString();
        } else if (draft) {
            list.push({
                id: uid(),
                page: draft.page,
                x: round(draft.x),
                y: round(draft.y),
                w: round(draft.w),
                h: round(draft.h),
                note: text,
                at: new Date().toISOString(),
            });
        }
        save();
        close();
        draw();
        paint();
        say(`${list.length} note(s)`);
    }

    function drop(note) {
        if (!note) return;
        list = list.filter((n) => n !== note);
        save();
        if (editing === note) close();
        draw();
        paint();
        say(list.length ? `${list.length} note(s)` : 'no notes');
    }

    // ── the panel ─────────────────────────────────────────────────────────

    function paint() {
        const u = chrome();
        u.button.dataset.count = list.length ? String(list.length) : '';
        u.button.setAttribute('aria-pressed', mode ? 'true' : 'false');
        u.count.textContent = list.length ? ` ${list.length}` : '';
        u.hint.hidden = list.length > 0;
        u.list.replaceChildren(...list.map(row));
        u.hand.disabled = !list.length;
        u.copy.disabled = !list.length;
    }

    function row(note, i) {
        const el = document.createElement('div');
        el.className = 'ann-row';
        el.tabIndex = 0;
        el.setAttribute('role', 'button');
        el.title = 'show it on the page';

        const head = document.createElement('span');
        head.className = 'ann-row-head';
        head.textContent = `${i + 1} · page ${note.page}`;

        const text = document.createElement('span');
        text.className = 'ann-row-text';
        text.textContent = note.note || '(no note)';

        const remove = document.createElement('button');
        remove.type = 'button';
        remove.className = 'ann-x';
        remove.title = 'delete this note';
        remove.setAttribute('aria-label', `delete note ${i + 1}`);
        remove.textContent = '×';
        remove.addEventListener('click', (e) => {
            e.stopPropagation();
            drop(note);
        });

        el.append(head, text, remove);
        const go = () => {
            goTo(note.page);
            open(note.id);
        };
        el.addEventListener('click', go);
        el.addEventListener('keydown', (e) => {
            if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                go();
            }
        });
        return el;
    }

    // ── handing them over ─────────────────────────────────────────────────
    //
    // What leaves the viewer is the boxes as fractions of their page and the
    // words about them — nothing that depends on this screen. The page around
    // it turns that into a quote; on its own, it is text for a clipboard.

    function plain(note, i) {
        const size = `${Math.max(1, Math.round(note.w * 100))}%×${Math.max(1, Math.round(note.h * 100))}%`;
        return `${i + 1}. ${name()} p.${note.page} at ${pct(note.x)},${pct(note.y)} (${size}): ${note.note || '(no note)'}`;
    }

    function payload() {
        return {
            type: 'tulip-pdf-annotations',
            version: 1,
            document: { name: name(), url: url(), pages: pageCount() },
            annotations: list.map((note) => ({
                page: note.page,
                x: round(note.x),
                y: round(note.y),
                w: round(note.w),
                h: round(note.h),
                note: note.note || '',
            })),
            text: list.map(plain).join('\n'),
        };
    }

    async function handOver() {
        if (!list.length) {
            say('no notes to hand over');
            return;
        }
        const data = payload();
        if (window.parent !== window) {
            // The frame's own origin: the app that showed the page is this
            // page's server, and nothing else is told where the file is.
            window.parent.postMessage(data, location.origin);
            say(`handed ${list.length} note(s) over`);
            return;
        }
        try {
            await navigator.clipboard.writeText(data.text);
            say(`copied ${list.length} note(s)`);
        } catch (e) {
            // No clipboard permission (or no clipboard): a page of its own has
            // nobody to post to, so the notes are shown and can be taken by
            // hand. `prompt` is the one box every browser still lets a page
            // open without a dialog of its own.
            const text = window.prompt('These notes:', data.text);
            if (text !== null) say(`copied ${list.length} note(s)`);
        }
    }

    // ── the chrome ────────────────────────────────────────────────────────
    //
    // The button goes in the dock beside the zoom, the panel over the page on
    // the right, the editor wherever the box is. All three are made here and
    // not in `index.html`: this is the part of the viewer that is Tulip's, and
    // the fewer lines it needs there the better it survives being copied.

    function chrome() {
        if (ui) return ui;

        const button = document.createElement('button');
        button.type = 'button';
        button.id = 'annotate';
        button.title = 'notes on the page (draw a box, write about it)';
        button.setAttribute('aria-label', 'annotate the page');
        button.setAttribute('aria-pressed', 'false');
        button.innerHTML =
            '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" ' +
            'stroke-linecap="round" stroke-linejoin="round"><path d="M4 20h4l10-10a2.8 2.8 0 0 0-4-4L4 16z"/>' +
            '<path d="M13.5 6.5l4 4"/></svg>';
        button.addEventListener('click', () => {
            mode = !mode;
            for (const el of pages.querySelectorAll('.page')) layerFor(el);
            panel.hidden = !mode;
            paint();
            say(
                mode
                    ? 'notes: drag a box round the passage, then write about it'
                    : list.length
                        ? `${list.length} note(s) kept`
                        : 'notes off'
            );
        });

        const sep = document.createElement('span');
        sep.className = 'sep';
        const dock = hooks.dock;
        if (dock) dock.append(sep, button);

        // ── the panel ──

        const panel = document.createElement('aside');
        panel.id = 'ann-panel';
        panel.hidden = true;
        panel.setAttribute('aria-label', 'notes on this document');
        panel.innerHTML =
            '<div class="ann-head"><span>Notes<span class="ann-count" id="ann-count"></span></span>' +
            '<button type="button" class="ann-x" id="ann-shut" title="close" aria-label="close the notes">×</button></div>' +
            '<p class="ann-hint" id="ann-hint">Drag a box round a passage on the page, then say what about it. ' +
            'A click marks the line it landed on.</p>' +
            '<div class="ann-list" id="ann-list"></div>' +
            '<div class="ann-foot">' +
            '<button type="button" class="ann-btn primary" id="ann-hand" disabled>Hand to agent</button>' +
            '<button type="button" class="ann-btn" id="ann-copy" disabled>Copy</button>' +
            '</div>';
        document.body.appendChild(panel);

        const editor = document.createElement('div');
        editor.id = 'ann-editor';
        editor.hidden = true;
        editor.innerHTML =
            '<div class="ann-ed-head">Note on <b id="ann-ed-page"></b></div>' +
            '<textarea id="ann-ed-text" rows="3" placeholder="What about this passage?"></textarea>' +
            '<div class="ann-ed-row">' +
            '<button type="button" class="ann-btn primary" id="ann-ed-save">Save</button>' +
            '<button type="button" class="ann-btn" id="ann-ed-delete">Delete</button>' +
            '<span class="ann-grow"></span>' +
            '<button type="button" class="ann-btn" id="ann-ed-cancel">Cancel</button>' +
            '</div>';
        document.body.appendChild(editor);

        ui = {
            button,
            panel,
            editor,
            head: editor.querySelector('#ann-ed-page'),
            text: editor.querySelector('#ann-ed-text'),
            remove: editor.querySelector('#ann-ed-delete'),
            count: panel.querySelector('#ann-count'),
            hint: panel.querySelector('#ann-hint'),
            list: panel.querySelector('#ann-list'),
            hand: panel.querySelector('#ann-hand'),
            copy: panel.querySelector('#ann-copy'),
        };

        // The head is a `<b>` with the page number in it, and the editor's
        // label reads "Note on <b>…</b>": the number is the only thing here
        // that is not a word, so it is the only thing set apart.
        ui.text.addEventListener('keydown', (e) => {
            if (e.key === 'Escape') {
                e.preventDefault();
                close();
            } else if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) {
                e.preventDefault();
                commit();
            }
        });
        editor.querySelector('#ann-ed-save').addEventListener('click', commit);
        editor.querySelector('#ann-ed-cancel').addEventListener('click', close);
        ui.remove.addEventListener('click', () => {
            const note = editing;
            close();
            drop(note);
        });
        panel.querySelector('#ann-shut').addEventListener('click', () => {
            mode = false;
            panel.hidden = true;
            for (const el of pages.querySelectorAll('.page')) layerFor(el);
            paint();
        });
        ui.hand.addEventListener('click', handOver);
        ui.copy.addEventListener('click', async () => {
            if (!list.length) return;
            try {
                await navigator.clipboard.writeText(list.map(plain).join('\n'));
                say(`copied ${list.length} note(s)`);
            } catch (e) {
                window.prompt('These notes:', list.map(plain).join('\n'));
            }
        });

        return ui;
    }

    /** Another document: its notes, and none of the last one's boxes. */
    function reload() {
        close();
        drag = null;
        mode = false;
        const panel = chrome().panel;
        panel.hidden = true;
        for (const el of pages.querySelectorAll('.page')) {
            const layer = el.querySelector(':scope > .ann-layer');
            if (layer) layer.remove();
        }
        load();
        draw();
        paint();
    }

    // A page that is mounted, re-rendered or dropped: the layer follows it.
    // `paintLayer` writes only when what it would write has changed, so this
    // settles after one pass over the pages.
    const observer = new MutationObserver(() => {
        for (const el of pages.querySelectorAll('.page')) paintLayer(el);
    });
    observer.observe(pages, { childList: true, subtree: true });

    chrome();
    load();
    draw();
    paint();

    return { reload };
}

/** The stylesheet, once, so a copy of the viewer needs one file and not two. */
function style() {
    if (document.getElementById('annotations-style')) return;
    const sheet = document.createElement('style');
    sheet.id = 'annotations-style';
    sheet.textContent = `
.ann-layer { position: absolute; inset: 0; pointer-events: none; }
.ann-layer.on { pointer-events: auto; cursor: crosshair; }
.ann-layer.on .ann-mark { cursor: pointer; }
.ann-marks { position: absolute; inset: 0; pointer-events: none; }
.ann-mark {
    position: absolute; pointer-events: auto; box-sizing: border-box;
    border: 1.5px solid #d99a1c; border-radius: 3px;
    background: rgba(217, 154, 28, .14);
}
.ann-mark:hover { background: rgba(217, 154, 28, .26); }
.ann-mark span {
    position: absolute; top: -8px; left: -1.5px;
    min-width: 15px; height: 15px; padding: 0 3px; box-sizing: border-box;
    border-radius: 8px; background: #d99a1c; color: #fff;
    font: 600 9.5px/15px ui-sans-serif, system-ui, sans-serif; text-align: center;
    line-height: 15px;
}
.ann-box {
    position: absolute; box-sizing: border-box; pointer-events: none;
    border: 1.5px dashed var(--accent); border-radius: 3px;
    background: color-mix(in srgb, var(--accent) 12%, transparent);
}

#annotate[data-count]:not([data-count=""]) { position: relative; }
#annotate[data-count]:not([data-count=""])::after {
    content: attr(data-count); position: absolute; top: 1px; right: 1px;
    min-width: 13px; height: 13px; padding: 0 2px; box-sizing: border-box;
    border-radius: 7px; background: #d99a1c; color: #fff;
    font: 600 9px/13px ui-sans-serif, system-ui, sans-serif; text-align: center;
}

#ann-panel {
    position: fixed; right: 14px; top: 64px; z-index: 6;
    width: 268px; max-height: calc(100vh - 168px);
    display: flex; flex-direction: column; gap: .375rem;
    padding: .5rem; box-sizing: border-box;
    border: 1px solid var(--line); border-radius: 12px;
    background: var(--bar); color: var(--ink); box-shadow: var(--shadow);
    backdrop-filter: blur(16px) saturate(1.6); -webkit-backdrop-filter: blur(16px) saturate(1.6);
    font-size: 12.5px;
}
#ann-panel[hidden] { display: none; }
.ann-head { display: flex; align-items: center; gap: .5rem; padding: 0 .125rem .125rem .25rem; font-weight: 600; }
.ann-count { color: var(--faint); font-weight: 500; }
.ann-head .ann-x { margin-left: auto; }
.ann-hint { margin: 0; padding: 0 .25rem .25rem; color: var(--muted); font-size: 11.5px; line-height: 1.35; }
.ann-hint[hidden] { display: none; }
.ann-list { flex: 1 1 auto; min-height: 0; overflow: auto; display: flex; flex-direction: column; gap: 2px; }
.ann-row {
    display: grid; grid-template-columns: 1fr auto; gap: 0 .25rem; align-items: start;
    padding: .3rem .35rem; border-radius: 7px; cursor: pointer;
}
.ann-row:hover { background: var(--hover); }
.ann-row:focus-visible { outline: 2px solid var(--ring); outline-offset: -1px; }
.ann-row-head { grid-column: 1; font-size: 11px; color: var(--faint); font-variant-numeric: tabular-nums; }
.ann-row-text {
    grid-column: 1; color: var(--ink);
    overflow: hidden; display: -webkit-box; -webkit-line-clamp: 3; -webkit-box-orient: vertical;
}
.ann-row .ann-x { grid-column: 2; grid-row: 1 / span 2; }
.ann-x {
    width: 20px; height: 20px; padding: 0; border: 0; border-radius: 6px;
    background: transparent; color: var(--faint); cursor: pointer;
    font-size: 15px; line-height: 1;
}
.ann-x:hover { background: var(--hover); color: var(--ink); }
.ann-foot { display: flex; gap: .375rem; padding-top: .125rem; }
.ann-btn {
    height: 28px; padding: 0 .65rem; border: 1px solid var(--line); border-radius: 7px;
    background: var(--field); color: var(--ink); cursor: pointer; font-size: 12px; font-weight: 500;
}
.ann-btn:hover:not(:disabled) { background: var(--hover); }
.ann-btn:disabled { opacity: .45; cursor: default; }
.ann-btn.primary { background: var(--accent); border-color: transparent; color: #fff; }
.ann-btn.primary:hover:not(:disabled) { filter: brightness(1.06); background: var(--accent); }
.ann-grow { flex: 1 1 auto; }

#ann-editor {
    position: fixed; z-index: 7; width: 268px; box-sizing: border-box;
    padding: .5rem; display: flex; flex-direction: column; gap: .375rem;
    border: 1px solid var(--line); border-radius: 12px;
    background: var(--bar); color: var(--ink); box-shadow: var(--shadow);
    backdrop-filter: blur(16px) saturate(1.6); -webkit-backdrop-filter: blur(16px) saturate(1.6);
    font-size: 12.5px;
}
#ann-editor[hidden] { display: none; }
.ann-ed-head { color: var(--muted); font-size: 11.5px; }
.ann-ed-head b { color: var(--ink); font-variant-numeric: tabular-nums; }
#ann-ed-text {
    width: 100%; box-sizing: border-box; min-height: 62px; resize: vertical;
    padding: .4rem .5rem; border: 1px solid var(--line); border-radius: 8px;
    background: var(--field); color: var(--ink); font: inherit; outline: none;
}
#ann-ed-text:focus { border-color: var(--ring); box-shadow: 0 0 0 3px color-mix(in srgb, var(--ring) 22%, transparent); }
.ann-ed-row { display: flex; align-items: center; gap: .375rem; }
`;
    document.head.appendChild(sheet);
}
