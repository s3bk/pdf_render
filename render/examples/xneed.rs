//! What a page costs on the wire: the byte ranges a cold reader has to have.
//!
//! usage: cargo run --features vello --release --example xneed -- <file.pdf>...
//!          [--pages 20] [--seed 7] [--gap 0] [--out FILE]
//!
//! For every file it picks `--pages` page numbers at random, builds the page's
//! vello scene — no GPU, no rasterisation, but every object the page needs is
//! parsed and every stream that gets decoded is read — and writes down the byte
//! ranges the backend was asked for. Ranges a few bytes apart are merged
//! (`--gap`), because a fetch of two adjacent pieces is one fetch.
//!
//! Output is one JSON object per file on one line, written to `--out` (stdout
//! if not given; the renderer chats on stdout, see `tracer.rs`, so a caller
//! that wants clean JSON wants a file):
//!
//!     {"file":"…","size":16070941,"open":[[s,len],…],
//!      "pages":[{"p":99,"ok":true,"ranges":[[s,len],…]},…]}
//!
//! `open` is what resolving the trailer and cross-reference costs before any
//! page is read — the tail every strategy pays first. `ok:false` is a page
//! this build could not render; its ranges are whatever was read until the
//! failure, which is still the honest answer to "what would the client have
//! asked for".

use std::cell::RefCell;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::ops::Range;
use std::rc::Rc;

use pdf::backend::{Backend, IndexRange};
use pdf::file::{File, NoCache, NoLog};
use pdf::object::ParseOptions;
use pdf_render::rangecache::coalesce;
use pdf_render::render_page;
use pdf_render::vello_backend::{OutlineBuilder, VelloBackend};
use pdf_render::Cache;

/// The whole file is here; every read is written down.
struct Recording<'a> {
    data: &'a [u8],
    log: Rc<RefCell<Vec<Range<usize>>>>,
}

impl Backend for Recording<'_> {
    fn read<T: IndexRange>(&self, range: T) -> pdf::error::Result<&[u8]> {
        let r = range.to_range(self.data.len())?;
        self.log.borrow_mut().push(r.clone());
        Ok(&self.data[r])
    }
    fn len(&self) -> usize {
        self.data.len()
    }
}

struct Args {
    files: Vec<String>,
    pages: usize,
    seed: u64,
    gap: usize,
    out: Option<String>,
}

fn parse_args() -> Args {
    let mut a = Args { files: Vec::new(), pages: 20, seed: 7, gap: 0, out: None };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--pages" => a.pages = it.next().and_then(|v| v.parse().ok()).unwrap_or(20),
            "--seed" => a.seed = it.next().and_then(|v| v.parse().ok()).unwrap_or(7),
            "--gap" => a.gap = it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--out" => a.out = it.next(),
            other => a.files.push(other.to_string()),
        }
    }
    a
}

/// A tiny LCG: same page sample on every platform and every run.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 11
    }
    fn below(&mut self, n: u32) -> u32 {
        if n == 0 { 0 } else { (self.next() % n as u64) as u32 }
    }
}

fn main() {
    env_logger::init();
    let args = parse_args();
    if args.files.is_empty() {
        eprintln!("usage: xneed <file.pdf>... [--pages N] [--seed N] [--gap BYTES] [--out FILE]");
        return;
    }
    if std::env::var_os("STANDARD_FONTS").is_none() {
        let local = std::path::Path::new("fonts/fonts.json").exists();
        let dir = if local { std::env::current_dir().unwrap().join("fonts") } else { std::env::temp_dir() };
        std::env::set_var("STANDARD_FONTS", dir);
    }

    for path in &args.files {
        let json = match one(path, args.pages, args.seed, args.gap) {
            Some(j) => j,
            None => format!("{{\"file\":\"{}\",\"failed\":true}}", esc(path)),
        };
        match &args.out {
            Some(f) => {
                let mut fh = OpenOptions::new().create(true).append(true).open(f).expect("cannot open --out");
                writeln!(fh, "{json}").expect("cannot write --out");
            }
            None => println!("{json}"),
        }
    }
}

fn one(path: &str, pages: usize, seed: u64, gap: usize) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    let log = Rc::new(RefCell::new(Vec::new()));
    let backend = Recording { data: &data, log: log.clone() };
    let file = File::load_data(backend, b"", ParseOptions::strict(), NoCache, NoCache, NoLog).ok()?;
    // Everything up to here is the trailer and the cross-reference: the tail a
    // client fetches before it knows what the document contains.
    let open = coalesce(std::mem::take(&mut *log.borrow_mut()), gap);

    let count = file.pages().count() as u32;
    let mut rng = Rng(seed ^ (data.len() as u64));
    let mut picked: Vec<u32> = Vec::new();
    while picked.len() < pages.min(count as usize) {
        let p = rng.below(count);
        if !picked.contains(&p) {
            picked.push(p);
        }
    }

    let mut out = String::with_capacity(4096);
    let _ = write!(out, "{{\"file\":\"{}\",\"size\":{},\"pages_count\":{},\"open\":", esc(path), data.len(), count);
    ranges_json(&mut out, &open);
    out.push_str(",\"pages\":[");
    let mut cache = Cache::<OutlineBuilder>::new(OutlineBuilder::default());
    let mut first = true;
    for p in picked {
        if !first {
            out.push(',');
        }
        first = false;
        let page = match file.get_page(p) {
            Ok(pg) => pg,
            Err(e) => {
                let _ = write!(out, "{{\"p\":{},\"ok\":false,\"error\":\"{}\",\"ranges\":[]}}", p + 1, esc(&format!("{e:?}")));
                continue;
            }
        };
        let _ = std::mem::take(&mut *log.borrow_mut());
        let result = {
            let mut b = VelloBackend::new(&mut cache);
            render_page(&mut b, &file.resolver(), &page, Default::default())
        };
        let ranges = coalesce(std::mem::take(&mut *log.borrow_mut()), gap);
        let _ = write!(out, "{{\"p\":{},\"ok\":{}", p + 1, result.is_ok());
        if let Err(e) = result {
            let _ = write!(out, ",\"error\":\"{}\"", esc(&format!("{e:?}")));
        }
        out.push_str(",\"ranges\":");
        ranges_json(&mut out, &ranges);
        out.push('}');
    }
    out.push_str("]}");
    Some(out)
}

fn ranges_json(out: &mut String, rs: &[Range<usize>]) {
    out.push('[');
    for (i, r) in rs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "[{},{}]", r.start, r.end - r.start);
    }
    out.push(']');
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}
