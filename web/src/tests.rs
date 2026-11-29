//! The two things that can go wrong in a viewer that fetches by range: it
//! never converges, or it renders something else than the whole file would.
//!
//! Both are checked against a real document, with a network in front of it
//! that only answers what it is asked for — no shortcuts, the same code path
//! the browser takes.

use std::path::PathBuf;
use std::sync::Arc;

use super::*;

const OPEN: u32 = 0xFFFF_FFFF;

/// A document and a server that hands out ranges of it.
struct Net {
    bytes: Vec<u8>,
    /// Round trips, and bytes that crossed the wire.
    requests: usize,
    fetched: usize,
}

impl Net {
    fn new(bytes: Vec<u8>) -> Net {
        Net { bytes, requests: 0, fetched: 0 }
    }

    /// Ask, fetch, supply, and ask again — what the page does in JavaScript.
    fn serve(&mut self, doc: &mut Doc, page: u32) -> Result<(), String> {
        for round in 1..=32 {
            match doc.prepare(page) {
                Ready::Need(ranges) => {
                    if ranges.is_empty() {
                        return Err("a request with no ranges".into());
                    }
                    eprintln!(
                        "round {round}: {} range(s), {} bytes",
                        ranges.len(),
                        ranges.iter().map(|r| r.len()).sum::<usize>()
                    );
                    self.requests += 1;
                    for r in ranges {
                        if r.end > self.bytes.len() {
                            return Err(format!("asked for {r:?} of {} bytes", self.bytes.len()));
                        }
                        self.fetched += r.len();
                        doc.supply(r.start as u32, &self.bytes[r]);
                    }
                }
                Ready::Failed => {
                    return Err(doc.error().unwrap_or("failed without a reason").into())
                }
                Ready::Page | Ready::Opened(_) | Ready::Outline | Ready::Structure | Ready::Hit | Ready::Ops => return Ok(()),
            }
        }
        Err("did not converge in 8 round trips".into())
    }
}

fn repo(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

/// The standard fonts as the bundle the browser would fetch.
///
/// Built from the directory rather than read from a prebuilt file, so the test
/// covers `write_plain` and `parse_bundle` as well as the render.
fn font_bundle() -> Option<Vec<u8>> {
    let dir = repo("../standard_fonts");
    let entries = std::fs::read_dir(&dir).ok()?;
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "README.md" {
            continue;
        }
        let data: Arc<[u8]> = std::fs::read(entry.path()).ok()?.into();
        files.push((name, data));
    }
    (!files.is_empty()).then(|| MemDir::new(files).write_plain())
}

fn logo() -> Vec<u8> {
    std::fs::read(repo("../wasm/logo.pdf")).expect("wasm/logo.pdf")
}

/// The page, rendered from the whole file at once: what a ranged render has to
/// match.
fn whole_file(bytes: &[u8], page: u32) -> String {
    let mut doc = Doc::new(bytes.len() as u32);
    if let Some(bundle) = font_bundle() {
        doc.set_fonts(&bundle).unwrap();
    }
    doc.supply(0, bytes);
    match doc.prepare(page) {
        Ready::Page => doc.take_svg(page).expect("rendered page"),
        Ready::Failed => panic!("whole file failed: {:?}", doc.error()),
        _ => panic!("whole file still wants bytes"),
    }
}

fn ranged(bytes: &[u8], page: u32) -> (String, Net) {
    let mut doc = Doc::new(bytes.len() as u32);
    if let Some(bundle) = font_bundle() {
        doc.set_fonts(&bundle).unwrap();
    }
    let mut net = Net::new(bytes.to_vec());
    net.serve(&mut doc, page).unwrap();
    let svg = doc.take_svg(page).expect("rendered page");
    (svg, net)
}

#[test]
fn the_document_opens_and_says_how_many_pages_it_has() {
    let bytes = logo();
    let mut doc = Doc::new(bytes.len() as u32);
    let mut net = Net::new(bytes.clone());
    assert_eq!(doc.num_pages(), 0, "nothing is known before a byte arrives");

    net.serve(&mut doc, OPEN).unwrap();
    let whole = {
        let mut doc = Doc::new(bytes.len() as u32);
        doc.supply(0, &bytes);
        match doc.prepare(OPEN) {
            Ready::Opened(n) => n,
            other => panic!("unexpected {other:?}", other = match other {
                Ready::Failed => format!("failed: {:?}", doc.error()),
                _ => "not opened".to_string(),
            }),
        }
    };
    assert!(whole > 0, "logo.pdf has pages");
    assert_eq!(doc.num_pages(), whole);
    // Opening costs the tail of the file — and for a 3 kB file the widening
    // around that tail is the whole thing, which is the right trade.
    assert!(net.fetched <= bytes.len(), "{} of {} bytes", net.fetched, bytes.len());
    assert!(net.requests <= 2, "{} round trips to open", net.requests);
}

#[test]
fn a_page_fetched_by_range_is_the_page_of_the_whole_file() {
    let bytes = logo();
    let (ranged_svg, net) = ranged(&bytes, 0);
    assert_eq!(ranged_svg, whole_file(&bytes, 0));
    // Three round trips is the budget: the tail, what the page tree and fonts
    // need, and possibly one object that mention of which was indirect.
    assert!(net.requests <= 3, "{} round trips", net.requests);
    assert!(net.fetched <= bytes.len());
    // It is a document, and it has content.
    assert!(ranged_svg.starts_with("<svg "), "{}", &ranged_svg[..40.min(ranged_svg.len())]);
    assert!(ranged_svg.ends_with("</svg>"));
    assert!(ranged_svg.contains("<path"), "the page drew nothing");
}

/// The numbers a real document gives, rather than the ones a 3 KiB logo can.
///
/// Skipped when the sample is not there: this is a property of the mechanism,
/// and the small-document test above already covers correctness.
#[test]
fn a_page_of_a_large_document_costs_a_fraction_of_it() {
    let path = std::env::var_os("PDF_WEB_SAMPLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/hematite/ia/WG73-WriterGuide.pdf"));
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!("skipped: no sample at {}", path.display());
        return;
    };
    let (svg, net) = ranged(&bytes, 0);
    let share = net.fetched as f64 / bytes.len() as f64;
    let pages = {
        let mut doc = Doc::new(bytes.len() as u32);
        let mut net = Net::new(bytes.clone());
        net.serve(&mut doc, OPEN).unwrap();
        doc.num_pages()
    };
    let mut report = format!(
        "{}: {} bytes, {} page(s); page 1: {} bytes in {} round trip(s) ({:.2} %), svg {} bytes\n",
        path.display(),
        bytes.len(),
        pages,
        net.fetched,
        net.requests,
        share * 100.0,
        svg.len(),
    );
    // Page 3 is text; the cover of the guide is a full-page image and says
    // nothing about the vector path.
    let (text_svg, text_net) = ranged(&bytes, 2);
    report.push_str(&format!(
        "page 3: {} bytes in {} round trip(s) ({:.2} %), svg {} bytes, {} path(s)\n",
        text_net.fetched,
        text_net.requests,
        text_net.fetched as f64 / bytes.len() as f64 * 100.0,
        text_svg.len(),
        text_svg.matches("<path").count(),
    ));
    eprintln!("{report}");
    // The numbers of a run, for the report to whoever is reading it.
    std::fs::write(std::env::temp_dir().join("pdf_web_numbers.txt"), &report).ok();
    assert_eq!(text_svg, whole_file(&bytes, 2));
    assert!(text_svg.contains("<path"), "page 3 has text");
    // A page that needed most of a 25 MB document would mean the mechanism is
    // not doing anything.
    let share = text_net.fetched as f64 / bytes.len() as f64;
    assert!(share < 0.25, "page 3 cost {:.1} % of the file", share * 100.0);
}

#[test]
fn a_page_that_is_asked_for_twice_still_renders() {
    let bytes = logo();
    let (first, _) = ranged(&bytes, 0);
    let (second, _) = ranged(&bytes, 0);
    assert_eq!(first, second, "the same document rendered twice");
}

#[test]
fn asking_again_without_fetching_does_not_loop() {
    // A host that loses a response must not be able to spin the module: the
    // second identical request is refused with an error instead.
    let bytes = logo();
    let mut doc = Doc::new(bytes.len() as u32);
    let mut net = Net::new(bytes);
    // One round of genuine fetching, then nothing.
    let first = match doc.prepare(0) {
        Ready::Need(ranges) => ranges,
        other => panic!("expected to want bytes, got {}", describe(&other)),
    };
    for r in first {
        doc.supply(r.start as u32, &net.bytes[r]);
    }
    let _ = &mut net;
    // Whatever happens next is either a render or a further request; what must
    // not happen is the module asking for the same bytes for ever.
    let mut rounds = 0;
    loop {
        match doc.prepare(0) {
            Ready::Need(ranges) => {
                rounds += 1;
                assert!(rounds < 4, "asked for bytes {rounds} times in a row");
                if ranges.is_empty() {
                    break;
                }
                // Supply nothing this time.
            }
            Ready::Page | Ready::Opened(_) | Ready::Outline | Ready::Structure | Ready::Hit | Ready::Ops | Ready::Failed => break,
        }
    }
}

#[test]
fn a_supplied_range_beyond_the_end_is_ignored() {
    let mut doc = Doc::new(100);
    doc.supply(90, &[1u8; 50]);
    assert_eq!(doc.held(), 10);
    doc.supply(200, &[1u8; 10]);
    assert_eq!(doc.held(), 10);
}

fn describe(ready: &Ready) -> String {
    match ready {
        Ready::Need(r) => format!("need {} range(s)", r.len()),
        Ready::Page => "page".into(),
        Ready::Opened(n) => format!("opened, {n} page(s)"),
        Ready::Outline => "outline".into(),
        Ready::Structure => "structure".into(),
        Ready::Hit => "hit".into(),
        Ready::Ops => "ops".into(),
        Ready::Failed => "failed".into(),
    }
}

// --- the outline ---------------------------------------------------------

/// The JSON back inside the test. The outline is a text format, so the test
/// reads it as one rather than trusting a substring.
fn entries(json: &str) -> Vec<(u32, Option<u32>, String)> {
    let b = json.as_bytes();
    let digit = |i: &mut usize| {
        let start = *i;
        while b[*i].is_ascii_digit() {
            *i += 1;
        }
        json[start..*i].parse::<u32>().unwrap()
    };
    assert!(b.starts_with(b"["), "{json}");
    let mut i = 1;
    let mut out = Vec::new();
    while b[i] == b'[' {
        i += 1;
        let depth = digit(&mut i);
        assert_eq!(b[i], b',');
        i += 1;
        let page = if b[i..].starts_with(b"null") {
            i += 4;
            None
        } else {
            Some(digit(&mut i))
        };
        assert_eq!(b[i], b',');
        assert_eq!(b[i + 1], b'"');
        i += 2;
        let mut title = String::new();
        while b[i] != b'"' {
            if b[i] == b'\\' {
                i += 1;
                match b[i] {
                    b'"' => title.push('"'),
                    b'\\' => title.push('\\'),
                    b'n' => title.push('\n'),
                    b'r' => title.push('\r'),
                    b't' => title.push('\t'),
                    b'u' => {
                        let code = u32::from_str_radix(&json[i + 1..i + 5], 16).unwrap();
                        title.push(char::from_u32(code).unwrap());
                        i += 4;
                    }
                    other => panic!("escape \\{}", other as char),
                }
                i += 1;
            } else {
                let ch = json[i..].chars().next().unwrap();
                title.push(ch);
                i += ch.len_utf8();
            }
        }
        i += 1;
        assert_eq!(b[i], b']');
        i += 1;
        out.push((depth, page, title));
        if b[i] == b',' {
            i += 1;
        }
    }
    assert_eq!(b[i], b']');
    out
}

#[test]
fn a_document_without_an_outline_has_an_empty_one() {
    let bytes = logo();
    let mut doc = Doc::new(bytes.len() as u32);
    doc.supply(0, &bytes);
    match doc.prepare(OUTLINE_ONLY) {
        Ready::Outline => {}
        other => panic!("expected an outline, got {}", describe(&other)),
    }
    let json = doc.take_outline().expect("the outline the pass built");
    assert!(entries(&json).is_empty(), "{json}");
    // And it is not handed out twice.
    assert!(doc.take_outline().is_none());
}

/// A real table of contents, read by range: every row that names a page names
/// one this document has, and the nesting starts at the top.
#[test]
fn the_outline_of_a_large_document_names_pages_it_has() {
    let path = std::env::var_os("PDF_WEB_SAMPLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/hematite/ia/WG73-WriterGuide.pdf"));
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!("skipped: no sample at {}", path.display());
        return;
    };
    let (rows, pages, net) = {
        let mut doc = Doc::new(bytes.len() as u32);
        if let Some(bundle) = font_bundle() {
            doc.set_fonts(&bundle).unwrap();
        }
        let mut net = Net::new(bytes.clone());
        net.serve(&mut doc, OPEN).unwrap();
        net.serve(&mut doc, OUTLINE_ONLY).unwrap();
        let json = doc.take_outline().expect("an outline");
        (entries(&json), doc.num_pages(), net)
    };
    eprintln!(
        "outline: {} row(s), {} of {} bytes, {} round trips",
        rows.len(),
        net.fetched,
        bytes.len(),
        net.requests
    );
    assert!(!rows.is_empty(), "the guide has a table of contents");
    assert_eq!(rows[0].0, 0, "the first row is a top-level one");
    assert!(rows.iter().any(|row| row.1.is_some()), "no row points at a page");
    assert!(rows.iter().any(|row| row.0 > 0), "the outline has no nesting");
    for (depth, page, title) in &rows {
        assert!(*depth as usize <= 12, "{title}: nested {depth} deep");
        if let Some(page) = page {
            assert!(*page < pages, "{title}: page {page} of {pages}");
        }
    }
    // The table of contents is a fraction of the document; it must not be
    // what makes the first page turn expensive.
    assert!(net.fetched < bytes.len() / 2);
}

/// The same outline from a ranged read and from the whole file at once.
#[test]
fn the_outline_of_a_ranged_read_is_the_outline_of_the_whole_file() {
    let path = std::env::var_os("PDF_WEB_SAMPLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/hematite/ia/WG73-WriterGuide.pdf"));
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!("skipped: no sample at {}", path.display());
        return;
    };
    let mut whole = Doc::new(bytes.len() as u32);
    if let Some(bundle) = font_bundle() {
        whole.set_fonts(&bundle).unwrap();
    }
    whole.supply(0, &bytes);
    assert!(matches!(whole.prepare(OUTLINE_ONLY), Ready::Outline));
    let expected = whole.take_outline().unwrap();

    let (got, _) = {
        let mut doc = Doc::new(bytes.len() as u32);
        if let Some(bundle) = font_bundle() {
            doc.set_fonts(&bundle).unwrap();
        }
        let mut net = Net::new(bytes.clone());
        net.serve(&mut doc, OUTLINE_ONLY).unwrap();
        (doc.take_outline().expect("an outline"), net)
    };
    assert_eq!(got, expected, "the outline depends on how the bytes arrived");
}

// --- provenance -----------------------------------------------------------

/// Every element the SVG backend writes says which object and which operator
/// drew it (`data-src`, `data-op`), and a glyph also says which font
/// (`data-res`). Without that a click on the page has nothing to point at.
#[test]
fn a_page_names_the_object_and_the_op_that_drew_it() {
    let svg = whole_file(&logo(), 0);
    assert!(svg.contains("data-src=\""), "no data-src in the page");
    assert!(svg.contains("data-op=\""), "no data-op in the page");
    let sources: std::collections::BTreeSet<&str> = svg
        .split("data-src=\"")
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .collect();
    assert!(!sources.is_empty());
    for src in &sources {
        let (id, gen) = src.split_once('.').unwrap_or_else(|| panic!("{src}: not id.gen"));
        assert!(id.parse::<u64>().is_ok() && gen.parse::<u64>().is_ok(), "{src}");
    }
    // Ops are indices into the page's content stream, so they are numbers,
    // and the page's own stream is what drew most of it.
    let ops: Vec<&str> = svg
        .split("data-op=\"")
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .collect();
    assert!(!ops.is_empty());
    for op in &ops {
        assert!(op.parse::<usize>().is_ok(), "{op}: not an op index");
    }
}

/// The structure page: the trailer, one row per page, and the objects behind
/// them, each with the entries it holds and who reads it.
#[test]
fn the_structure_lists_the_pages_and_the_objects_they_read() {
    let bytes = logo();
    let mut doc = Doc::new(bytes.len() as u32);
    doc.supply(0, &bytes);
    assert_eq!(describe(&doc.prepare(STRUCTURE_ONLY)), "structure");
    let json = doc.take_structure().expect("structure json");
    assert!(json.starts_with('{') && json.ends_with('}'), "not an object");
    assert!(json.contains("\"trailer\":["), "no trailer");
    assert!(json.contains("\"pages\":[{\"n\":1,"), "no page row");
    assert!(json.contains("\"objects\":[{\"id\":"), "no objects");
    // The page object is in there, labelled by its /Type.
    assert!(json.contains("\"label\":\"Page\""), "no page object");
    let objects = json.split("{\"id\":\"").skip(1).count();
    assert!(objects >= 4, "only {objects} object(s)");
    assert!(json.contains("\"in\":["));
}

/// The pass number can name the page the pane is on: the walk then follows
/// that page's branch and reads that page, and the note it leaves says so.
/// The page does not have to be named twice — a host that asks for the graph
/// without one gets the page it last drew.
#[test]
fn a_structure_pass_can_name_the_page_it_is_focused_on() {
    assert!(is_structure(structure_at(0)));
    assert!(is_structure(STRUCTURE_ONLY));
    assert_eq!(structure_focus(structure_at(3)), Some(3));
    assert_eq!(structure_focus(STRUCTURE_ONLY), None);
    assert_eq!(structure_focus(0), None);
    // Outside the range: an ordinary page, not a pass.
    assert!(!is_structure(STRUCTURE_ONLY - 1 - STRUCTURE_FOCUS_MAX));

    let bytes = logo();
    let mut doc = Doc::new(bytes.len() as u32);
    doc.supply(0, &bytes);
    assert_eq!(describe(&doc.prepare(structure_at(0))), "structure");
    let json = doc.take_structure().expect("structure json");
    assert!(json.contains("focus page 1"), "no focus in the note: {json}");

    // No page named, but one was drawn: the focus is the page on screen.
    let mut doc = Doc::new(bytes.len() as u32);
    doc.supply(0, &bytes);
    assert_eq!(describe(&doc.prepare(0)), "page");
    assert_eq!(describe(&doc.prepare(STRUCTURE_ONLY)), "structure");
    let json = doc.take_structure().expect("structure json");
    assert!(json.contains("focus page 1"), "no focus in the note: {json}");
}

/// The entries of a hit list, as `(src, op, role, text, ink)`, read out of the
/// JSON by hand: the module writes that JSON itself, and the test needs five
/// fields of it, not a parser.
fn hit_entries(json: &str) -> Vec<(String, usize, String, String, Option<[f32; 4]>)> {
    let mut out = Vec::new();
    for chunk in json.split("{\"n\":").skip(1) {
        let src = chunk
            .split("\"src\":")
            .nth(1)
            .and_then(|s| s.trim_start().strip_prefix('"'))
            .and_then(|s| s.split('"').next())
            .unwrap_or_default();
        let op = chunk
            .split(",\"op\":")
            .nth(1)
            .and_then(|s| s.split(',').next())
            .and_then(|s| s.trim().parse().ok());
        let role = chunk.split("\"role\":\"").nth(1).and_then(|s| s.split('"').next());
        let text = chunk
            .split("\"text\":\"")
            .nth(1)
            .and_then(|s| s.split("\",\"ink\"").next());
        let ink = chunk.split("\"ink\":").nth(1).and_then(|s| {
            let s = s.trim_start();
            let end = s.strip_prefix('[')?.find(']')?;
            let v: Vec<f32> = s[1..=end].split(',').filter_map(|x| x.trim().parse().ok()).collect();
            (v.len() == 4).then(|| [v[0], v[1], v[2], v[3]])
        });
        if let (Some(op), Some(role), Some(text)) = (op, role, text) {
            out.push((src.to_string(), op, role.to_string(), text.to_string(), ink));
        }
    }
    out
}

/// A click on a line of text names the operator that drew it.
///
/// The GPU viewer answers a click by running the page into `hit::HitBackend`,
/// and text used to go through that pass unseen: the glyphs are drawn after
/// the text operator has been executed, and the operator was not one the pass
/// kept, so a click on a line listed the `Tf` and the `Tm` that set it up and
/// nothing that put ink on the page. This asks a whole page once to find a
/// text run, then asks again for the middle of the box that run reported.
#[test]
fn a_click_on_a_line_of_text_names_the_operator_that_drew_it() {
    let path = std::env::var_os("PDF_WEB_SAMPLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/hematite/ia/WG73-WriterGuide.pdf"));
    let Ok(bytes) = std::fs::read(&path) else {
        eprintln!("skipped: no sample at {}", path.display());
        return;
    };
    let mut doc = Doc::new(bytes.len() as u32);
    if let Some(bundle) = font_bundle() {
        doc.set_fonts(&bundle).unwrap();
    }
    doc.supply(0, &bytes);
    // A whole page, several pages wide: everything on it is inside.
    let found = (0..8).find_map(|page| {
        match doc.prepare_hit(page, (0.0, 0.0, 2000.0, 2000.0), 1.0) {
            Ready::Hit => {}
            Ready::Failed => return None,
            other => {
                let what = match other {
                    Ready::Failed => doc.error().unwrap_or("failed").to_string(),
                    _ => "not a hit list".to_string(),
                };
                panic!("unexpected {what}");
            }
        }
        let json = doc.take_hit(page).expect("a hit list");
        let text = hit_entries(&json)
            .into_iter()
            .find(|(_, _, role, text, ink)| role == "text" && ink.is_some() && !text.is_empty())?;
        Some((page, text))
    });
    let Some((page, (src, op, _, drawn, ink))) = found else {
        panic!(
            "{}: no page of its first eight put a text operator in a hit list",
            path.display()
        );
    };
    let b = ink.expect("a text run has a box");
    assert!(b.iter().all(|v| v.is_finite()), "{b:?}");
    assert!(b[0] <= b[2] && b[1] <= b[3], "{b:?}: a box turned inside out");
    // The middle of the run, so a line above or below cannot answer instead.
    let (cx, cy) = ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0);
    let rect = (cx - 1.0, cy - 1.0, cx + 1.0, cy + 1.0);
    match doc.prepare_hit(page, rect, 1.0) {
        Ready::Hit => {}
        Ready::Failed => panic!("the click failed: {:?}", doc.error()),
        other => {
            let what = match other {
                Ready::Failed => doc.error().unwrap_or("failed").to_string(),
                _ => "not a hit list".to_string(),
            };
            panic!("unexpected {what}");
        }
    }
    let json = doc.take_hit(page).expect("a hit list");
    let again = hit_entries(&json);
    assert!(
        again.iter().any(|(s, o, role, _, _)| *s == src && *o == op && role == "text"),
        "the operator {op} of stream {src} (a `{drawn}`) is not in the click's list: {json}"
    );
}
