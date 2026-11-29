//! A recorder, not a renderer: which operators painted inside a rectangle.
//!
//! Clicking a page in the GPU viewer asks a question the fast path cannot
//! answer — a vello scene is one opaque blob of ink — so the page is run a
//! second time into this backend, which draws nothing. Every paint is asked
//! one thing: does its box touch the region the reader pointed at? If it
//! does, the operator that caused it is kept, together with the operators
//! that set up the state it used: the path (`m`, `l`, `c`, `re`), the colours,
//! the line width, the `cm`s, the clip, the `Tf`/`Tm` of a glyph.
//!
//! The cost is one extra pass over the page, on demand. Nothing here runs
//! while a page is being turned.

use std::collections::HashMap;
use std::sync::Arc;

use pathfinder_content::fill::FillRule;
use pathfinder_content::outline::Outline;
use pathfinder_geometry::rect::RectF;
use pathfinder_geometry::transform2d::Transform2F;
use pathfinder_geometry::vector::Vector2F;

use pdf_render::pdf::content::{Color, Op};
use pdf_render::pdf::error::PdfError;
use pdf_render::pdf::font::Font as PdfFont;
use pdf_render::pdf::object::{
    ImageXObject, MaybeRef, PlainRef, Ref, Resolve, Resources, XObject,
};
use pdf_render::pdf::primitive::{Name, PdfString};
use pdf_render::svg_backend::OutlineBuilder;
use pdf_render::{Backend, BlendMode, Cache, DrawMode, FontEntry, FontRc, TextSpan};

/// How many operators one selection may list. A click on a big photograph
/// usually names one; a drag across a whole page names hundreds, and the list
/// is for reading, so it is bounded rather than unbounded.
const MAX_ENTRIES: usize = 1200;
/// How many `cm`s of the state in force are worth showing.
const MAX_CM: usize = 8;

#[derive(Clone)]
struct Mark {
    src: Option<PlainRef>,
    op: usize,
    text: String,
    role: &'static str,
}

struct Entry {
    src: Option<PlainRef>,
    op: usize,
    text: String,
    role: &'static str,
    /// The device-space box this operator painted in, when it painted one.
    ink: Option<RectF>,
}

pub struct HitBackend<'a> {
    cache: &'a mut Cache<OutlineBuilder>,
    /// The area of interest, in device pixels — the space the scene is drawn
    /// in.
    region: RectF,
    src: Option<PlainRef>,
    src_stack: Vec<Option<PlainRef>>,
    /// The operator being executed, when it is one worth naming.
    cur: Option<Mark>,
    /// Path construction operators since the last paint.
    path: Vec<Mark>,
    /// Provenance of the graphics state in force, one mark per field.
    state: Vec<Mark>,
    /// `q` pushes, `Q` pops.
    saved: Vec<Vec<Mark>>,
    /// Clip path id -> its box in device space.
    clips: Vec<RectF>,
    entries: Vec<Entry>,
    index: HashMap<(u64, u64, usize), usize>,
    /// The union of every box that was hit.
    ink: Option<RectF>,
    truncated: bool,
}

impl<'a> HitBackend<'a> {
    pub fn new(cache: &'a mut Cache<OutlineBuilder>, region: RectF) -> Self {
        HitBackend {
            cache,
            region,
            src: None,
            src_stack: Vec::new(),
            cur: None,
            path: Vec::new(),
            state: Vec::new(),
            saved: Vec::new(),
            clips: Vec::new(),
            entries: Vec::new(),
            index: HashMap::new(),
            ink: None,
            truncated: false,
        }
    }

    /// Keep `m`, or widen the box of the entry that is already there.
    fn add(&mut self, m: Mark, ink: Option<RectF>) {
        let key = (
            m.src.map_or(u64::MAX, |r| r.id),
            m.src.map_or(0, |r| r.gen),
            m.op,
        );
        if let Some(&i) = self.index.get(&key) {
            if let Some(b) = ink {
                let e = &mut self.entries[i];
                e.ink = Some(match e.ink {
                    Some(u) => u.union_rect(b),
                    None => b,
                });
            }
            return;
        }
        if self.entries.len() >= MAX_ENTRIES {
            self.truncated = true;
            return;
        }
        self.index.insert(key, self.entries.len());
        self.entries.push(Entry {
            src: m.src,
            op: m.op,
            text: m.text,
            role: m.role,
            ink,
        });
    }

    fn push_state(&mut self, m: Mark) {
        if m.role == "cm" {
            let cms = self.state.iter().filter(|s| s.role == "cm").count();
            if cms >= MAX_CM {
                if let Some(i) = self.state.iter().position(|s| s.role == "cm") {
                    self.state.remove(i);
                }
            }
        } else {
            self.state.retain(|s| s.role != m.role);
        }
        self.state.push(m);
        if self.state.len() > 32 {
            self.state.remove(0);
        }
    }

    /// One paint happened at `b`: if the reader asked about that place, keep
    /// the operator and the state it used.
    fn note(&mut self, b: RectF, role: &'static str, clip: Option<usize>) {
        let Some(cur) = self.cur.clone() else { return };
        self.note_as(b, Mark { role, ..cur }, clip);
    }

    /// `note`, for a paint whose provenance the caller knows better than `cur`
    /// does — a text run arrives after its glyphs have been drawn.
    fn note_as(&mut self, b: RectF, paint: Mark, clip: Option<usize>) {
        if !(b.min_x().is_finite()
            && b.max_x().is_finite()
            && b.min_y().is_finite()
            && b.max_y().is_finite()
            && b.min_x() <= b.max_x()
            && b.min_y() <= b.max_y())
        {
            return;
        }
        let mut b = b;
        if let Some(id) = clip {
            let Some(r) = self.clips.get(id).copied() else {
                return;
            };
            match b.intersection(r) {
                Some(x) => b = x,
                None => return,
            }
        }
        if b.intersection(self.region).is_none() {
            return;
        }
        // A hair of slack: an edge shared by two shapes must not depend on
        // which side of the pixel the pointer landed.
        let b = RectF::from_points(
            Vector2F::new(b.min_x() - 0.5, b.min_y() - 0.5),
            Vector2F::new(b.max_x() + 0.5, b.max_y() + 0.5),
        );
        self.ink = Some(match self.ink {
            Some(u) => u.union_rect(b),
            None => b,
        });
        // Everything under the operator that is still in force, and the path
        // it paints: the `m`s and `re`s are how a reader gets from "that
        // rectangle" to the four numbers in the stream.
        let related: Vec<Mark> = self
            .state
            .iter()
            .chain(self.path.iter())
            .cloned()
            .collect();
        self.add(paint, Some(b));
        for m in related {
            self.add(m, None);
        }
    }

    /// The answer, as JSON. Ops are grouped by content stream and numbered in
    /// stream order — the order a reader will find them in the file.
    pub fn json(&self, page: u32) -> String {
        let mut order: Vec<usize> = (0..self.entries.len()).collect();
        order.sort_by(|&a, &b| {
            let (a, b) = (&self.entries[a], &self.entries[b]);
            let ka = (a.src.is_some(), a.src.map_or(0, |r| r.id), a.src.map_or(0, |r| r.gen), a.op);
            let kb = (b.src.is_some(), b.src.map_or(0, |r| r.id), b.src.map_or(0, |r| r.gen), b.op);
            ka.cmp(&kb)
        });
        let mut out = String::with_capacity(256 + order.len() * 120);
        out.push_str("{\"page\":");
        out.push_str(&page.to_string());
        out.push_str(",\"rect\":");
        push_rect(&mut out, self.region);
        out.push_str(",\"box\":");
        match self.ink {
            Some(b) => push_rect(&mut out, b),
            None => out.push_str("null"),
        }
        out.push_str(",\"count\":");
        out.push_str(&order.len().to_string());
        out.push_str(",\"truncated\":");
        out.push_str(if self.truncated { "true" } else { "false" });
        out.push_str(",\"ops\":[");
        for (n, &i) in order.iter().enumerate() {
            let e = &self.entries[i];
            if n > 0 {
                out.push(',');
            }
            out.push_str("{\"n\":");
            out.push_str(&(n + 1).to_string());
            out.push_str(",\"src\":");
            match e.src {
                Some(r) => {
                    out.push('"');
                    out.push_str(&format!("{} {}", r.id, r.gen));
                    out.push('"');
                }
                None => out.push_str("null"),
            }
            out.push_str(",\"op\":");
            out.push_str(&e.op.to_string());
            out.push_str(",\"role\":\"");
            out.push_str(e.role);
            out.push_str("\",\"text\":\"");
            esc(&mut out, &e.text);
            out.push_str("\",\"ink\":");
            match e.ink {
                Some(b) => push_rect(&mut out, b),
                None => out.push_str("null"),
            }
            out.push('}');
        }
        out.push_str("]}");
        out
    }
}

impl Backend for HitBackend<'_> {
    type Encoder = OutlineBuilder;
    type ClipPathId = usize;
    type Image = ();

    fn create_clip_path(&mut self, path: Outline, _fill_rule: FillRule, parent: Option<usize>) -> usize {
        let mut r = path.bounds();
        if let Some(p) = parent.and_then(|p| self.clips.get(p).copied()) {
            r = r.intersection(p).unwrap_or(RectF::from_points(
                Vector2F::new(0.0, 0.0),
                Vector2F::new(0.0, 0.0),
            ));
        }
        self.clips.push(r);
        self.clips.len() - 1
    }

    fn draw(&mut self, outline: &Outline, mode: &DrawMode, _fill_rule: FillRule, transform: Transform2F, clip: Option<usize>) {
        let mut b = rect_of(transform, outline.bounds());
        let role = match (mode.fill().is_some(), mode.stroke().is_some()) {
            (true, true) => "fill+stroke",
            (false, true) => "stroke",
            _ => "fill",
        };
        if let Some((_, style)) = mode.stroke() {
            // The width is in user space, so it grows with the CTM; a box
            // that ignores the stroke of a hairline path is a click that
            // finds nothing.
            let w = style.style.line_width * scale_of(transform) * 0.5 + 0.5;
            b = RectF::from_points(
                Vector2F::new(b.min_x() - w, b.min_y() - w),
                Vector2F::new(b.max_x() + w, b.max_y() + w),
            );
        }
        self.note(b, role, clip);
        // The paint consumed the path.
        self.path.clear();
    }

    fn set_view_box(&mut self, _r: RectF) {}

    fn draw_image(&mut self, _xref: Ref<XObject>, _im: &ImageXObject, _resources: &Resources, transform: Transform2F, _mode: BlendMode, clip: Option<usize>, _resolve: &impl Resolve) {
        self.note(unit_square(transform), "image", clip);
        self.path.clear();
    }

    fn draw_inline_image(&mut self, _im: &Arc<ImageXObject>, _resources: &Resources, transform: Transform2F, _mode: BlendMode, clip: Option<usize>, _resolve: &impl Resolve) {
        self.note(unit_square(transform), "inline image", clip);
        self.path.clear();
    }

    fn draw_glyph(&mut self, font: &FontRc<Self::Encoder>, glyph: &pdf_render::Glyph<Self::Encoder>, _mode: &DrawMode, transform: Transform2F, clip: Option<usize>) {
        use font::Shape;
        match glyph.shape {
            Shape::Empty => {}
            Shape::Simple(ref outline) => {
                // A glyph is drawn by a text operator, so it is named as one:
                // the row for a letter is the `Tj` that put it there.
                self.note(rect_of(transform, outline.bounds()), "text", clip);
            }
            Shape::Compound(ref parts) => {
                use font::Font;
                for &(id, tr) in parts.iter() {
                    if let Some(pdf_render::Glyph { shape: Shape::Simple(ref outline), .. }) = font.glyph(id) {
                        self.note(rect_of(transform * tr, outline.bounds()), "text", clip);
                    }
                }
            }
        }
    }

    fn get_font(&mut self, font_ref: &MaybeRef<PdfFont>, resolve: &impl Resolve) -> Result<Option<Arc<FontEntry<OutlineBuilder>>>, PdfError> {
        self.cache.get_font(font_ref, resolve)
    }

    fn add_text(&mut self, span: TextSpan<OutlineBuilder>, clip: Option<usize>) {
        // The run as its operator drew it: `rect` is the text-space box of the
        // advances, one em tall, and `transform` puts it on the page. That is
        // the box a reader means by "that line", and it is worth keeping even
        // where no glyph outline can be measured — invisible text (`3 Tr`),
        // or a font whose outlines did not load.
        let b = rect_of(span.transform, span.rect);
        let mark = match self.cur.clone() {
            Some(cur) if cur.op == span.op_nr => Mark { role: "text", ..cur },
            _ => Mark {
                src: self.src,
                op: span.op_nr,
                text: span_operand(&span.text),
                role: "text",
            },
        };
        self.note_as(b, mark, clip);
    }

    fn set_source(&mut self, obj: Option<PlainRef>) {
        self.src = obj;
        self.cur = None;
    }

    fn push_source(&mut self, obj: Option<PlainRef>) {
        self.src_stack.push(self.src);
        self.src = obj;
        self.cur = None;
    }

    fn pop_source(&mut self) {
        self.src = self.src_stack.pop().unwrap_or(None);
        self.cur = None;
    }

    fn inspect_op(&mut self, op_nr: usize, op: &Op) {
        let role = match op {
            Op::MoveTo { .. } | Op::LineTo { .. } | Op::CurveTo { .. } | Op::Rect { .. } | Op::Close => "path",
            Op::EndPath => "endpath",
            Op::Stroke | Op::Fill { .. } | Op::FillAndStroke { .. } => "paint",
            Op::Shade { .. } => "shade",
            Op::Clip { .. } => "clip",
            Op::Save => "save",
            Op::Restore => "restore",
            Op::Transform { .. } => "cm",
            Op::LineWidth { .. } => "w",
            Op::Dash { .. } => "d",
            Op::LineJoin { .. } => "j",
            Op::LineCap { .. } => "J",
            Op::MiterLimit { .. } => "M",
            Op::Flatness { .. } => "i",
            Op::GraphicsState { .. } => "gs",
            Op::StrokeColor { .. } => "stroke-colour",
            Op::FillColor { .. } => "fill-colour",
            Op::FillColorSpace { .. } => "fill-space",
            Op::StrokeColorSpace { .. } => "stroke-space",
            Op::RenderingIntent { .. } => "ri",
            Op::TextFont { .. } => "font",
            Op::TextRenderMode { .. } => "Tr",
            Op::SetTextMatrix { .. } => "Tm",
            Op::MoveTextPosition { .. } => "Td",
            Op::TextNewline => "T*",
            Op::CharSpacing { .. } => "Tc",
            Op::WordSpacing { .. } => "Tw",
            Op::TextScaling { .. } => "Tz",
            Op::Leading { .. } => "TL",
            Op::TextRise { .. } => "Ts",
            // The operator that draws the glyphs: the run itself, not the
            // state it uses. Its paint is recorded when the glyphs are drawn
            // or the span arrives, so only `cur` is set here.
            Op::TextDraw { .. } | Op::TextDrawAdjusted { .. } => "text",
            _ => {
                self.cur = None;
                return;
            }
        };
        let mark = Mark {
            src: self.src,
            op: op_nr,
            text: op_text(op),
            role,
        };
        match role {
            "save" => {
                self.saved.push(self.state.clone());
                let m = mark.clone();
                self.push_state(m);
            }
            "restore" => {
                self.state = self.saved.pop().unwrap_or_default();
            }
            "endpath" => self.path.clear(),
            "path" => {
                if self.path.len() < 512 {
                    self.path.push(mark.clone());
                }
            }
            "paint" | "shade" | "text" => {}
            _ => self.push_state(mark.clone()),
        }
        self.cur = Some(mark);
    }
}

/// `transform * rect`, as the box of the four transformed corners: a page
/// turned by 90° has a box in device space, not a box that ignores the turn.
fn rect_of(t: Transform2F, r: RectF) -> RectF {
    let p = |x: f32, y: f32| t * Vector2F::new(x, y);
    let (a, b, c, d) = (
        p(r.min_x(), r.min_y()),
        p(r.max_x(), r.min_y()),
        p(r.max_x(), r.max_y()),
        p(r.min_x(), r.max_y()),
    );
    RectF::from_points(
        Vector2F::new(
            a.x().min(b.x()).min(c.x()).min(d.x()),
            a.y().min(b.y()).min(c.y()).min(d.y()),
        ),
        Vector2F::new(
            a.x().max(b.x()).max(c.x()).max(d.x()),
            a.y().max(b.y()).max(c.y()).max(d.y()),
        ),
    )
}

fn unit_square(t: Transform2F) -> RectF {
    rect_of(t, RectF::from_points(Vector2F::new(0.0, 0.0), Vector2F::new(1.0, 1.0)))
}

/// The largest scale factor `t` applies in any direction.
fn scale_of(t: Transform2F) -> f32 {
    let x = (t.m11() * t.m11() + t.m21() * t.m21()).sqrt();
    let y = (t.m12() * t.m12() + t.m22() * t.m22()).sqrt();
    x.max(y).max(1e-6)
}

fn push_rect(out: &mut String, r: RectF) {
    out.push('[');
    for (i, v) in [r.min_x(), r.min_y(), r.max_x(), r.max_y()].iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if v.is_finite() {
            out.push_str(&format!("{v:.2}"));
        } else {
            out.push_str("null");
        }
    }
    out.push(']');
}

fn esc(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
}

/// One operator, written the way it appears in the content stream: operands
/// first, then the operator — `0 0 100 50 re`, `1 0 0 1 20 30 cm`.
pub fn op_text(op: &Op) -> String {
    match op {
        Op::BeginMarkedContent { tag, properties } => match properties {
            Some(p) => format!("{} {p} BDC", name(tag)),
            None => format!("{} BMC", name(tag)),
        },
        Op::EndMarkedContent => "EMC".into(),
        Op::MarkedContentPoint { tag, properties } => match properties {
            Some(p) => format!("{} {p} DP", name(tag)),
            None => format!("{} MP", name(tag)),
        },
        Op::Close => "h".into(),
        Op::MoveTo { p } => format!("{p} m"),
        Op::LineTo { p } => format!("{p} l"),
        Op::CurveTo { c1, c2, p } => format!("{c1} {c2} {p} c"),
        Op::Rect { rect } => format!("{rect} re"),
        Op::EndPath => "n".into(),
        Op::Stroke => "S".into(),
        Op::FillAndStroke { winding } => match winding {
            pdf_render::pdf::content::Winding::EvenOdd => "B*".into(),
            pdf_render::pdf::content::Winding::NonZero => "B".into(),
        },
        Op::Fill { winding } => match winding {
            pdf_render::pdf::content::Winding::EvenOdd => "f*".into(),
            pdf_render::pdf::content::Winding::NonZero => "f".into(),
        },
        Op::Shade { name: n } => format!("{} sh", name(n)),
        Op::Clip { winding } => match winding {
            pdf_render::pdf::content::Winding::EvenOdd => "W*".into(),
            pdf_render::pdf::content::Winding::NonZero => "W".into(),
        },
        Op::Save => "q".into(),
        Op::Restore => "Q".into(),
        Op::Transform { matrix } => format!("{matrix} cm"),
        Op::LineWidth { width } => format!("{width} w"),
        Op::Dash { pattern, phase } => {
            let pat: Vec<String> = pattern.iter().map(|v| v.to_string()).collect();
            format!("[{}] {phase} d", pat.join(" "))
        }
        Op::LineJoin { join } => format!("{} j", *join as i32),
        Op::LineCap { cap } => format!("{} J", *cap as i32),
        Op::MiterLimit { limit } => format!("{limit} M"),
        Op::Flatness { tolerance } => format!("{tolerance} i"),
        Op::GraphicsState { name: n } => format!("{} gs", name(n)),
        Op::StrokeColor { color } => colour(color, "G", "RG", "K", "SCN"),
        Op::FillColor { color } => colour(color, "g", "rg", "k", "scn"),
        Op::FillColorSpace { name: n } => format!("{} cs", name(n)),
        Op::StrokeColorSpace { name: n } => format!("{} CS", name(n)),
        Op::RenderingIntent { intent } => format!("{intent:?} ri"),
        Op::BeginText => "BT".into(),
        Op::EndText => "ET".into(),
        Op::CharSpacing { char_space } => format!("{char_space} Tc"),
        Op::WordSpacing { word_space } => format!("{word_space} Tw"),
        Op::TextScaling { horiz_scale } => format!("{horiz_scale} Tz"),
        Op::Leading { leading } => format!("{leading} TL"),
        Op::TextFont { name: n, size } => format!("{} {size} Tf", name(n)),
        Op::TextRenderMode { mode } => format!("{mode:?} Tr"),
        Op::TextRise { rise } => format!("{rise} Ts"),
        Op::MoveTextPosition { translation } => format!("{translation} Td"),
        Op::SetTextMatrix { matrix } => format!("{matrix} Tm"),
        Op::TextNewline => "T*".into(),
        Op::TextDraw { text } => format!("{} Tj", string(text)),
        Op::TextDrawAdjusted { array } => {
            let parts: Vec<String> = array.iter().map(|a| a.to_string()).collect();
            format!("[{}] TJ", parts.join(" "))
        }
        Op::GlyphWidth { wx, wy } => format!("{wx} {wy} d0"),
        Op::GlyphWidthAndBBox { wx, wy, bbox } => format!("{wx} {wy} {bbox} d1"),
        Op::XObject { name: n } => format!("{} Do", name(n)),
        Op::InlineImage { .. } => "BI … ID … EI".into(),
    }
}

fn name(n: &Name) -> String {
    format!("/{}", n.as_str())
}

fn colour(c: &Color, gray: &str, rgb: &str, cmyk: &str, other: &str) -> String {
    match c {
        Color::Gray(g) => format!("{g} {gray}"),
        Color::Rgb(r) => format!("{r} {rgb}"),
        Color::Cmyk(k) => format!("{k} {cmyk}"),
        Color::Other(args) => {
            let parts: Vec<String> = args.iter().map(|p| format!("{p}")).collect();
            format!("{} {other}", parts.join(" "))
        }
    }
}

/// A string operand, written as the stream writes it: `(text)` when it is
/// printable, `<hex>` when it is not.
fn string(s: &PdfString) -> String {
    let mut out = Vec::new();
    if s.serialize(&mut out).is_err() {
        return "()".into();
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A text run's own text as a `Tj` operand — the fallback for a span whose
/// operator is not the one in hand, where the bytes in the stream are no
/// longer known and only the decoded run is.
fn span_operand(text: &str) -> String {
    let mut s = String::with_capacity(text.len() + 8);
    s.push('(');
    for c in text.chars() {
        match c {
            '(' | ')' | '\\' => {
                s.push('\\');
                s.push(c);
            }
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            '\t' => s.push_str("\\t"),
            c if (c as u32) < 0x20 => s.push_str(&format!("\\{:03o}", c as u32)),
            c => s.push(c),
        }
    }
    s.push_str(") Tj");
    s
}
