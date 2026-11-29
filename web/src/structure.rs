//! The document as a graph: which objects there are, what each one says, and
//! which object points at which.
//!
//! This is the second page of the viewer (and the thing the old
//! `inspect-prim` was trying to be): a page of ink is one end of the document,
//! and this is the other — the dictionaries that produced it. The two are
//! joined by the attributes the SVG backend writes on every element it emits
//! (`data-src` = the stream holding the operator, `data-op` = the operator's
//! index, `data-res` = the font or image the operator used), so a click on a
//! filled path can name the operator that painted it, and a row here can name
//! the ink it caused.
//!
//! The walk starts at the trailer and follows references breadth-first, so
//! what is listed is what the document actually reaches: an object nothing
//! points at is not part of the document's structure, it is waste in a file.
//! Content streams are listed but never parsed — their bytes are not needed to
//! name them, and a viewer must not read a whole document to draw its map.
//!
//! Output is JSON, built by hand like [`crate::outline`]'s (this crate has no
//! serde, and the shape is small):
//!
//! ```text
//! { "root": "1.0",
//!   "trailer": [{"k": "/Root", "v": "1 0 R", "r": "1.0"}, …],
//!   "pages":   [{"n": 1, "id": "3.0"}, …],
//!   "objects": [{"id": "3.0", "n": 3, "g": 0, "kind": "dict",
//!                "label": "Page",
//!                "entries": [{"k": "/Contents", "v": "12 0 R", "r": "12.0"}],
//!                "in": ["2.0"]}, …],
//!   "capped": false }
//! ```
//!
//! Object ids are `"<num>.<gen>"` — the same text `data-src` carries, so the
//! page and the map speak one language without either looking anything up.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use pdf_render::pdf::object::{PlainRef, Resolve};
use pdf_render::pdf::primitive::{Dictionary, PdfString, Primitive};

/// Objects beyond this are not a structure a reader will scroll through. A
/// 600-page scan is a few thousand; a file that reaches this is one whose map
/// is a wall, and the walk stops saying so (`"capped": true`).
const MAX_OBJECTS: usize = 4000;

/// Entries shown per object. Enough for a page (`/Resources` alone can hold
/// thirty fonts) and small enough that one dictionary cannot own the panel.
const MAX_ENTRIES: usize = 120;

/// How deep inline dictionaries and arrays are followed. `/Resources` →
/// `/Font` → a font dict is three; a font descriptor below that is four. Cut
/// further and the entry says so rather than lying by omission.
const MAX_DEPTH: usize = 4;

/// A scalar longer than this is cut: an entry is a row in a list, not a
/// paragraph, and an `/ID` or a metadata string can be kilobytes.
const MAX_VALUE: usize = 120;

/// One row of an object's body.
struct Entry {
    key: String,
    value: String,
    /// The object this entry points at, when it is a reference.
    target: Option<PlainRef>,
}

struct Node {
    r: PlainRef,
    kind: &'static str,
    label: String,
    entries: Vec<Entry>,
    /// Objects that point at this one, filled in after the walk.
    incoming: Vec<PlainRef>,
}

/// The document's structure as JSON.
///
/// `pages` is the page tree's leaves in order, `None` where a leaf would not
/// parse — the same numbering `File::get_page` and the viewer's `?page=` use.
///
/// `focus` is the page the reader is on. With one, the walk follows the
/// catalog down to that page and stops: the page tree is listed, but only the
/// branch the reader is on is followed, and only the focused page's
/// `/Contents`, `/Resources` and fonts are read. Without one (no page open
/// yet, or a caller reading the map for its own sake), every page is followed
/// — which on a 968-page book means resolving several thousand objects, and
/// is why the viewer always names a page.
pub fn json(
    r: &impl Resolve,
    trailer: &TrailerView,
    pages: &[Option<PlainRef>],
    focus: Option<PlainRef>,
) -> String {
    // The branch to the focused page: it, and every `/Parent` above it. The
    // page tree has to be listed either way; this is what decides which of
    // its children are *read*.
    let mut path: HashSet<PlainRef> = HashSet::new();
    if let Some(leaf) = focus {
        let mut at = Some(leaf);
        while let Some(node) = at {
            if path.len() > 64 || !path.insert(node) {
                break;
            }
            at = parent(r, node);
        }
    }

    let mut walk = Walk {
        r,
        nodes: Vec::new(),
        index: HashMap::new(),
        queue: VecDeque::new(),
        capped: false,
        focus,
        path,
    };

    // The trailer is not an object, so it is listed as one row set: what the
    // document says about itself before any object is reached.
    let mut trailer_rows: Vec<Entry> = Vec::new();
    if let Some(root) = trailer.root {
        walk.enqueue(root);
        trailer_rows.push(Entry { key: "/Root".into(), value: format!("{} {} R", root.id, root.gen), target: Some(root) });
    }
    if let Some(encrypt) = trailer.encrypt {
        walk.enqueue(encrypt);
        trailer_rows.push(Entry { key: "/Encrypt".into(), value: format!("{} {} R", encrypt.id, encrypt.gen), target: Some(encrypt) });
    }
    if let Some(size) = trailer.size {
        trailer_rows.push(Entry { key: "/Size".into(), value: size.to_string(), target: None });
    }
    // The root is listed first (it is the first thing queued), so the map
    // starts at the catalog rather than at whatever object number is smallest.
    // Every page is a row either way; with a focus, only that one page (and
    // the branch of the tree above it) is read.
    for page in pages.iter().flatten() {
        if focus.map_or(true, |f| *page == f) {
            walk.enqueue(*page);
        }
    }
    while let Some(next) = walk.queue.pop_front() {
        walk.visit(next);
    }

    // Backlinks: who points here. One pass over every edge, once.
    let mut incoming: HashMap<PlainRef, Vec<PlainRef>> = HashMap::new();
    for node in &walk.nodes {
        for entry in &node.entries {
            if let Some(target) = entry.target {
                if target != node.r {
                    incoming.entry(target).or_default().push(node.r);
                }
            }
        }
    }
    for node in &mut walk.nodes {
        if let Some(from) = incoming.remove(&node.r) {
            node.incoming = from;
        }
    }

    let mut out = String::with_capacity(4096 + walk.nodes.len() * 512);
    out.push('{');
    out.push_str("\"root\":");
    match trailer.root {
        Some(root) => quote(&mut out, &id(root)),
        None => out.push_str("null"),
    }

    out.push_str(",\"trailer\":");
    rows(&mut out, &trailer_rows);

    out.push_str(",\"pages\":[");
    for (i, page) in pages.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{{\"n\":{},", i + 1);
        match page {
            Some(p) => {
                out.push_str("\"id\":");
                quote(&mut out, &id(*p));
            }
            None => out.push_str("\"id\":null"),
        }
        out.push('}');
    }
    out.push(']');

    out.push_str(",\"objects\":[");
    for (i, node) in walk.nodes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{{\"id\":");
        quote(&mut out, &id(node.r));
        let _ = write!(out, ",\"n\":{},\"g\":{},\"kind\":", node.r.id, node.r.gen);
        quote(&mut out, node.kind);
        out.push_str(",\"label\":");
        quote(&mut out, &node.label);
        out.push_str(",\"entries\":");
        rows(&mut out, &node.entries);
        out.push_str(",\"in\":[");
        for (j, from) in node.incoming.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            quote(&mut out, &id(*from));
        }
        out.push_str("]}");
    }
    out.push(']');

    let _ = write!(out, ",\"capped\":{}}}", walk.capped);
    out
}

/// What the trailer says, without the file it came from: the structure view
/// needs four fields, and the walk should not depend on `File`'s generics.
pub struct TrailerView {
    pub size: Option<i32>,
    pub root: Option<PlainRef>,
    pub encrypt: Option<PlainRef>,
}

impl TrailerView {
    /// The typed trailer of `file`, as the few refs the walk needs.
    pub fn of<B, OC, SC, L>(file: &pdf_render::pdf::file::File<B, OC, SC, L>) -> TrailerView
    where
        B: pdf_render::pdf::backend::Backend,
    {
        TrailerView {
            size: Some(file.trailer.size),
            root: Some(file.trailer.root.get_ref().get_inner()),
            encrypt: file.trailer.encrypt_dict.as_ref().map(|e| e.get_ref().get_inner()),
        }
    }
}

struct Walk<'a, R> {
    r: &'a R,
    nodes: Vec<Node>,
    index: HashMap<PlainRef, usize>,
    queue: VecDeque<PlainRef>,
    capped: bool,
    /// The page the reader is on, if any: the only page leaf whose contents
    /// are read.
    focus: Option<PlainRef>,
    /// The focused page and the page-tree nodes above it — the branch of the
    /// tree the walk follows instead of all of it.
    path: HashSet<PlainRef>,
}

impl<R: Resolve> Walk<'_, R> {
    fn enqueue(&mut self, r: PlainRef) {
        if !self.index.contains_key(&r) && !self.capped {
            self.queue.push_back(r);
        }
    }

    /// Resolve `r` and list it, queueing every object it points at.
    fn visit(&mut self, r: PlainRef) {
        if self.index.contains_key(&r) {
            return;
        }
        if self.nodes.len() >= MAX_OBJECTS {
            self.capped = true;
            return;
        }
        let node = match self.r.resolve(r) {
            Ok(prim) => self.node(r, &prim),
            Err(e) => Node {
                r,
                kind: "error",
                label: format!("unreadable: {e}"),
                entries: Vec::new(),
                incoming: Vec::new(),
            },
        };
        for entry in &node.entries {
            if let Some(target) = entry.target {
                // A focused walk reads one branch of the page tree. The rows
                // of every branch are still written, but only the one the
                // reader is on is followed.
                if self.focus.is_some()
                    && entry.key.starts_with("/Kids/")
                    && !self.path.contains(&target)
                {
                    continue;
                }
                self.enqueue(target);
            }
        }
        self.index.insert(r, self.nodes.len());
        self.nodes.push(node);
    }

    fn node(&mut self, r: PlainRef, prim: &Primitive) -> Node {
        let mut entries = Vec::new();
        let (kind, label) = match prim {
            Primitive::Stream(stream) => {
                let dict = &stream.info;
                let what = match (dict.get("Subtype"), dict.get("Type")) {
                    (Some(Primitive::Name(n)), _) => n.as_str().to_string(),
                    (_, Some(Primitive::Name(n))) => n.as_str().to_string(),
                    _ => "Stream".to_string(),
                };
                self.dict_entries(&mut entries, dict, "", 0);
                ("stream", format!("{what} stream{}", stream_size(dict)))
            }
            Primitive::Dictionary(dict) => {
                self.dict_entries(&mut entries, dict, "", 0);
                ("dict", dict_label(dict))
            }
            Primitive::Array(items) => {
                self.array_entries(&mut entries, items, "", 0);
                ("array", format!("Array of {}", items.len()))
            }
            other => {
                entries.push(Entry {
                    key: String::new(),
                    value: cut(&scalar(other)),
                    target: None,
                });
                ("value", cut(&scalar(other)))
            }
        };
        Node { r, kind, label, entries, incoming: Vec::new() }
    }

    /// The entries of `dict`, keys prefixed with `prefix` (`""` at an object's
    /// own top level, `"/Resources"` below it).
    fn dict_entries(
        &mut self,
        entries: &mut Vec<Entry>,
        dict: &Dictionary,
        prefix: &str,
        depth: usize,
    ) {
        for (key, value) in dict.iter() {
            if self.full(entries) {
                // The rest of a page tree is a list, not a read: with a focus
                // the branches below it are not followed at all.
                if self.focus.is_some() && key.as_str() == "Kids" {
                    continue;
                }
                // The list is capped; the graph is not. An edge the rows
                // cannot show is still an edge — a page's `/Resources` sits
                // last in the dictionary as often as not — so the object
                // behind it is still visited, and clicking the ink it drew
                // still finds a node.
                self.edges(value, depth);
                continue;
            }
            self.entry(entries, format!("{prefix}/{}", key.as_str()), value, depth);
        }
    }

    /// Queue every reference inside `value`, without listing any of them.
    fn edges(&mut self, value: &Primitive, depth: usize) {
        match value {
            Primitive::Reference(target) => self.enqueue(*target),
            Primitive::Dictionary(dict) if depth < MAX_DEPTH => {
                for (_, v) in dict.iter() {
                    self.edges(v, depth + 1);
                }
            }
            Primitive::Array(items) if depth < MAX_DEPTH => {
                for v in items {
                    self.edges(v, depth + 1);
                }
            }
            _ => {}
        }
    }

    /// The items of an array, keys `"/0"`, `"/1"`, … (or `"/MediaBox/0"`).
    fn array_entries(
        &mut self,
        entries: &mut Vec<Entry>,
        items: &[Primitive],
        prefix: &str,
        depth: usize,
    ) {
        for (i, value) in items.iter().enumerate() {
            if self.full(entries) {
                self.edges(value, depth);
                continue;
            }
            self.entry(entries, format!("{prefix}/{i}"), value, depth);
        }
    }

    /// True when `entries` is at its limit, after saying so in the list.
    fn full(&self, entries: &mut Vec<Entry>) -> bool {
        if entries.len() < MAX_ENTRIES {
            return false;
        }
        if entries.last().map(|e| e.key.as_str()) != Some("…") {
            entries.push(Entry {
                key: "…".into(),
                value: "more entries not shown".into(),
                target: None,
            });
        }
        true
    }

    /// One row: a reference, a container followed a few levels down, or a
    /// scalar as it prints.
    fn entry(&mut self, entries: &mut Vec<Entry>, key: String, value: &Primitive, depth: usize) {
        match value {
            Primitive::Reference(target) => {
                entries.push(Entry {
                    key,
                    value: format!("{} {} R", target.id, target.gen),
                    target: Some(*target),
                });
            }
            Primitive::Dictionary(dict) if depth < MAX_DEPTH && !dict.is_empty() => {
                if entries.len() >= MAX_ENTRIES {
                    self.full(entries);
                    self.edges(value, depth);
                    return;
                }
                entries.push(Entry { key: key.clone(), value: "<< >>".into(), target: None });
                self.dict_entries(entries, dict, &key, depth + 1);
            }
            Primitive::Array(items) if depth < MAX_DEPTH && !items.is_empty() => {
                if entries.len() >= MAX_ENTRIES {
                    self.full(entries);
                    return;
                }
                entries.push(Entry { key: key.clone(), value: format!("[{}]", items.len()), target: None });
                self.array_entries(entries, items, &key, depth + 1);
            }
            other => {
                entries.push(Entry { key, value: cut(&scalar(other)), target: None });
            }
        }
    }
}

/// The `/Parent` of `node`, when it has one: the branch from the catalog down
/// to a page is found by going up from the page, a handful of objects, where
/// walking the page tree from the root to find it costs one resolve per node.
fn parent(r: &impl Resolve, node: PlainRef) -> Option<PlainRef> {
    match r.resolve(node).ok()? {
        Primitive::Dictionary(dict) => match dict.get("Parent") {
            Some(Primitive::Reference(p)) => Some(*p),
            _ => None,
        },
        _ => None,
    }
}

fn stream_size(dict: &Dictionary) -> String {
    match dict.get("Length") {
        Some(Primitive::Integer(n)) if *n >= 0 => format!(", {} B", n),
        _ => String::new(),
    }
}

/// A one-line name for a dictionary: what a reader would call it.
fn dict_label(dict: &Dictionary) -> String {
    let name = |k: &str| match dict.get(k) {
        Some(Primitive::Name(n)) => Some(n.as_str().to_string()),
        _ => None,
    };
    let mut parts: Vec<String> = Vec::new();
    match (name("Type"), name("Subtype")) {
        (Some(t), Some(s)) if t != s => {
            parts.push(t);
            parts.push(s);
        }
        (Some(t), _) => parts.push(t),
        (None, Some(s)) => parts.push(s),
        _ => {}
    }
    if let Some(base) = name("BaseFont") {
        parts.push(base);
    } else if let Some(Primitive::String(base)) = dict.get("BaseFont") {
        parts.push(base.to_string_lossy());
    }
    if parts.is_empty() {
        "Dictionary".into()
    } else {
        parts.join(" ")
    }
}

fn scalar(p: &Primitive) -> String {
    match p {
        Primitive::Null => "null".into(),
        Primitive::Integer(i) => i.to_string(),
        Primitive::Number(n) => {
            if n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{}", *n as i64)
            } else {
                format!("{n}")
            }
        }
        Primitive::Boolean(b) => b.to_string(),
        Primitive::String(s) => string(s),
        Primitive::Name(n) => n.as_str().to_string(),
        Primitive::Reference(r) => format!("{} {} R", r.id, r.gen),
        Primitive::Array(items) => format!("[{} item(s)]", items.len()),
        Primitive::Dictionary(d) => format!("<<{} entr(y/ies)>>", d.len()),
        Primitive::Stream(_) => "stream".into(),
    }
}

fn string(s: &PdfString) -> String {
    let text = s.to_string_lossy();
    let mut out = String::with_capacity(text.len() + 2);
    out.push('(');
    for c in text.chars().take(MAX_VALUE) {
        match c {
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' | '\t' => out.push(' '),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    if text.chars().count() > MAX_VALUE {
        out.push('…');
    }
    out.push(')');
    out
}

fn cut(text: &str) -> String {
    let mut out: String = text.chars().take(MAX_VALUE).collect();
    if text.chars().count() > MAX_VALUE {
        out.push('…');
    }
    out
}

fn rows(out: &mut String, entries: &[Entry]) {
    out.push('[');
    for (i, e) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"k\":");
        quote(out, &e.key);
        out.push_str(",\"v\":");
        quote(out, &e.value);
        if let Some(target) = e.target {
            out.push_str(",\"r\":");
            quote(out, &id(target));
        }
        out.push('}');
    }
    out.push(']');
}

/// `"12.0"`: object number and generation, the form the page's `data-src`
/// uses, so the two sides can be compared as strings.
fn id(r: PlainRef) -> String {
    format!("{}.{}", r.id, r.gen)
}

/// JSON string escaping. Keys, values and names are all document bytes, so
/// control characters and quotes have to go through this.
fn quote(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}
