use std::sync::Arc;

use font::{pathfinder_impl::PathBuilder, Encoder, Glyph};
use pathfinder_color::{ColorF, ColorU};
use pathfinder_content::{
    fill::FillRule,
    outline::{ContourIterFlags, Outline},
    pattern::{Image, Pattern},
    segment::{Segment, SegmentKind},
};
use pathfinder_geometry::{rect::RectF, transform2d::Transform2F, vector::Vector2F};
use vello::{
    Scene, kurbo::{Affine, BezPath, Cap, Shape, Stroke}, peniko::{BlendMode, Blob, BrushRef, Color, Fill, ImageBrush, ImageData, Mix, color::AlphaColor}
};

use crate::peniko_paint::{paint_transform, to_peniko_gradient};
use crate::{Backend, Cache, DrawMode, FillMode, cache::ImageResult, font::FontRc, load_image};

pub struct VelloBackend<'a> {
    scene: Scene,
    clip_paths: Vec<(BezPath, FillRule, Option<usize>)>,
    cache: &'a mut Cache<OutlineBuilder>,
    /// How many clip layers are currently open on the scene, outermost first.
    /// The ids are what lets `set_clip_path` keep a chain that is already open
    /// open, instead of pushing it again for every draw.
    open_chain: Vec<usize>,
    /// The rectangle `render_page` sized the page to, in the scene's own
    /// pixels. Whoever rasterises the scene needs it: a vello scene carries no
    /// size of its own, and the page is drawn at the origin.
    view_box: RectF,
    /// What was put into the scene, in scene pixels: the box every drawn
    /// shape covers, the box every clip covers, how many of each, and how many
    /// draws carry no paint at all. A scene that rasterises blank is one of
    /// "nothing was drawn", "it was drawn elsewhere", "it was drawn
    /// invisibly" or "it was clipped away", and this says which without a
    /// line of logging per draw call.
    stats: SceneStats,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SceneStats {
    pub draws: u64,
    pub invisible: u64,
    pub images: u64,
    pub ink: Option<(Vector2F, Vector2F)>,
    pub clips: u64,
    pub clip_ink: Option<(Vector2F, Vector2F)>,
    /// The deepest clip chain any draw asked for, in links.
    pub clip_depth: u64,
    /// Clip paths with no area: pushed, they suppress everything after them.
    pub empty_clips: u64,
    /// The first clip pushed — the page's own rectangle, as the scene sees it.
    pub clip_first: Option<(Vector2F, Vector2F)>,
}

impl SceneStats {
    fn note(slot: &mut Option<(Vector2F, Vector2F)>, r: RectF) {
        let (lo, hi) = (r.origin(), r.lower_right());
        if !(lo.x().is_finite()
            && lo.y().is_finite()
            && hi.x().is_finite()
            && hi.y().is_finite())
        {
            return;
        }
        match slot {
            Some((a, b)) => {
                *a = Vector2F::new(a.x().min(lo.x()), a.y().min(lo.y()));
                *b = Vector2F::new(b.x().max(hi.x()), b.y().max(hi.y()));
            }
            None => *slot = Some((lo, hi)),
        }
    }
    fn box_str(b: &Option<(Vector2F, Vector2F)>) -> String {
        match b {
            Some((lo, hi)) => format!(
                "x {:.1}..{:.1} y {:.1}..{:.1}",
                lo.x(),
                hi.x(),
                lo.y(),
                hi.y()
            ),
            None => "nowhere".into(),
        }
    }
    pub fn report(&self) -> String {
        format!(
            "{} draw(s) ({} with no paint, {} image), ink {}, {} clip(s) depth {} ({} empty), clips {}, outer {}",
            self.draws,
            self.invisible,
            self.images,
            Self::box_str(&self.ink),
            self.clips,
            self.clip_depth,
            self.empty_clips,
            Self::box_str(&self.clip_ink),
            Self::box_str(&self.clip_first),
        )
    }
}

/// Draw with the producers' clip stacks ignored (`?noclip` on the web page).
/// The clips are the one part of the scene that is ours rather than
/// `render_page`'s, so this is what says whether they are what empties the
/// page.
/// Which links of a clip chain are pushed (`?clips=all|outer|inner|none`).
///
/// The chain is the one part of the scene this side writes rather than
/// `render_page`, so a page that paints with no clips and is blank with them
/// is pinned to a *link* by bisecting the chain: `outer` pushes only the page
/// rectangle, `inner` only the last `W n` of the stack.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClipMode {
    /// Every link, outermost first: what a page needs.
    All,
    /// The outermost link only — the page's own rectangle.
    Outer,
    /// The innermost link only.
    Inner,
    /// None of them (`?noclip`).
    None,
    /// Every link, but as its bounding *rectangle* rather than the decoded
    /// path (`?clips=bbox`). Paints while `All` is blank means the geometry
    /// handed to vello is the problem; blank too means the numbers are.
    Bbox,
    /// One enormous rectangle (`?clips=huge`): says whether a clip *layer* at
    /// all can be composited, whatever it is clipped by.
    Huge,
}

static CLIP_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn set_clip_layers(on: bool) {
    set_clip_mode(if on { ClipMode::All } else { ClipMode::None });
}

pub fn set_clip_mode(mode: ClipMode) {
    use std::sync::atomic::Ordering;
    CLIP_MODE.store(
        match mode {
            ClipMode::All => 0,
            ClipMode::Outer => 1,
            ClipMode::Inner => 2,
            ClipMode::None => 3,
            ClipMode::Bbox => 4,
            ClipMode::Huge => 5,
        },
        Ordering::Relaxed,
    );
}

pub fn clip_mode_name(mode: ClipMode) -> &'static str {
    match mode {
        ClipMode::All => "all",
        ClipMode::Outer => "outer",
        ClipMode::Inner => "inner",
        ClipMode::None => "none",
        ClipMode::Bbox => "bbox",
        ClipMode::Huge => "huge",
    }
}

/// The box `r` covers after `t`, corners transformed and re-squared: the
/// scene draws in transformed coordinates, and this is where a shape lands.
fn transform_box(t: Transform2F, r: RectF) -> RectF {
    let (mut lo, mut hi) = (
        Vector2F::new(f32::INFINITY, f32::INFINITY),
        Vector2F::new(f32::NEG_INFINITY, f32::NEG_INFINITY),
    );
    for c in [
        r.origin(),
        r.upper_right(),
        r.lower_right(),
        r.lower_left(),
    ] {
        let q = t * c;
        lo = Vector2F::new(lo.x().min(q.x()), lo.y().min(q.y()));
        hi = Vector2F::new(hi.x().max(q.x()), hi.y().max(q.y()));
    }
    RectF::from_points(lo, hi)
}

/// Record at most this many draws (0 = all of them): `?gputest` bisects a page
/// that way. A page that paints with the first `n` draws and is blank with
/// `n + k` has its fault inside those `k` draws, whatever the mode.
static MAX_DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn set_max_draws(n: u64) {
    MAX_DRAWS.store(n, std::sync::atomic::Ordering::Relaxed);
}

fn max_draws() -> u64 {
    MAX_DRAWS.load(std::sync::atomic::Ordering::Relaxed)
}

fn clip_mode() -> ClipMode {
    match CLIP_MODE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => ClipMode::Outer,
        2 => ClipMode::Inner,
        3 => ClipMode::None,
        4 => ClipMode::Bbox,
        5 => ClipMode::Huge,
        _ => ClipMode::All,
    }
}

impl<'a> VelloBackend<'a> {
    pub fn new(cache: &'a mut Cache<OutlineBuilder>) -> Self {
        VelloBackend {
            scene: Scene::new(),
            clip_paths: vec![],
            cache,
            open_chain: Vec::new(),
            view_box: RectF::default(),
            stats: SceneStats::default(),
        }
    }
    /// What went into the scene, as one line.
    pub fn stats(&self) -> String {
        format!("clips={} {}", clip_mode_name(clip_mode()), self.stats.report())
    }
    /// The page's rectangle in scene pixels, as `render_page` set it.
    pub fn view_box(&self) -> RectF {
        self.view_box
    }
    /// A clip path and its ancestors, outermost first.
    fn clip_chain(&self, clip: Option<usize>) -> Vec<usize> {
        let mut chain = Vec::new();
        let mut cur = clip;
        while let Some(id) = cur {
            let Some((_, _, parent)) = self.clip_paths.get(id) else {
                break;
            };
            chain.push(id);
            cur = *parent;
        }
        chain.reverse();
        chain
    }

    fn pop_clips(&mut self) {
        for _ in 0..self.open_chain.len() {
            self.scene.pop_layer();
        }
        self.open_chain.clear();
    }

    /// Cut everything drawn from here on to `clip_path` and its ancestors.
    ///
    /// Every link of the chain has to be pushed: a producer that ends a clip
    /// stack with the sheet rect would otherwise let the innermost link — the
    /// sheet — win, and paint a shading across the whole page.
    ///
    /// The layers stay open between draws, and only the difference from what is
    /// already open is pushed: a page asks for the same clip thousands of times
    /// in a row, and re-pushing the whole chain per draw is what made vello's
    /// encoded scene too big to rasterise (page 0 of leica.pdf: 27 838 draws ×
    /// 4 links = 60 382 clip layers, and the frame came back with the texture
    /// untouched; the same page with one link per draw painted).
    fn set_clip_path(&mut self, clip_path: Option<usize>) {
        let mode = clip_mode();
        let chain = if mode == ClipMode::None {
            Vec::new()
        } else {
            self.clip_chain(clip_path)
        };
        let Some(&outer) = chain.first() else {
            self.pop_clips();
            return;
        };
        self.stats.clip_depth = self.stats.clip_depth.max(chain.len() as u64);
        let links: Vec<usize> = match mode {
            ClipMode::All | ClipMode::Bbox => chain.clone(),
            ClipMode::Huge | ClipMode::Outer => vec![outer],
            ClipMode::Inner => vec![*chain.last().expect("not empty")],
            ClipMode::None => return,
        };
        // What is open and what is wanted, longest common prefix kept.
        let mut common = 0;
        while common < self.open_chain.len()
            && common < links.len()
            && self.open_chain[common] == links[common]
        {
            common += 1;
        }
        for _ in common..self.open_chain.len() {
            self.scene.pop_layer();
        }
        self.open_chain.truncate(common);
        for &id in &links[common..] {
            let (path, fill_rule, _) = &self.clip_paths[id];
            let style = match fill_rule {
                FillRule::EvenOdd => Fill::EvenOdd,
                FillRule::Winding => Fill::NonZero,
            };
            let bb = path.bounding_box();
            // `from_points`, not `new`: `RectF::new` takes a *size*, and a
            // clip whose lower-right is at a negative coordinate would count
            // as empty — which is a lie the logs have told before.
            let r = RectF::from_points(
                Vector2F::new(bb.x0 as f32, bb.y0 as f32),
                Vector2F::new(bb.x1 as f32, bb.y1 as f32),
            );
            if !(r.width() > 0.0 && r.height() > 0.0) {
                // An empty clip suppresses everything after it (vello encodes
                // an empty shape), so it is worth naming separately.
                self.stats.empty_clips += 1;
            }
            if self.stats.clip_first.is_none() {
                SceneStats::note(&mut self.stats.clip_first, r);
            }
            SceneStats::note(&mut self.stats.clip_ink, r);
            self.stats.clips += 1;
            match mode {
                // The same numbers, handed over as a plain rectangle: if the
                // page paints this way, the paths are at fault; if not, the
                // numbers are.
                ClipMode::Bbox => {
                    let rect = vello::kurbo::Rect::new(bb.x0, bb.y0, bb.x1, bb.y1);
                    self.scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &rect);
                }
                // A layer with nothing meaningful clipped: only the layer.
                ClipMode::Huge => {
                    let rect = vello::kurbo::Rect::new(-1.0e7, -1.0e7, 1.0e7, 1.0e7);
                    self.scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &rect);
                }
                _ => self.scene.push_clip_layer(style, Affine::IDENTITY, path),
            }
            self.open_chain.push(id);
        }
    }
    pub fn finish(mut self) -> Scene {
        self.pop_clips();
        self.scene
    }

    /// DEBUG (`?maxdraws` bisect): when this draw is the last one the prefix
    /// asked for, say what it is. A page that paints up to `n` draws and comes
    /// back navy — not white — at `n + 1` has one draw that costs the whole
    /// frame, and this names it.
    fn say_killer(&self, what: &str, transform: Transform2F, clip: Option<usize>, ink: RectF) {
        let n = max_draws();
        if n == 0 || self.stats.draws != n {
            return;
        }
        let t = &transform;
        let finite = [
            t.m11(), t.m12(), t.m13(),
            t.m21(), t.m22(), t.m23(),
        ]
        .iter()
        .all(|v| v.is_finite());
        let mut s = format!(
            "gpu killer draw {n} is a {what}: ink x {:.2}..{:.2} y {:.2}..{:.2}, ctm [{:.4} {:.4} {:.4} {:.4} {:.3} {:.3}] finite {finite}",
            ink.origin().x(), ink.lower_right().x(),
            ink.origin().y(), ink.lower_right().y(),
            t.m11(), t.m12(), t.m21(), t.m22(), t.m13(), t.m23(),
        );
        for id in self.clip_chain(clip) {
            let Some((path, rule, _)) = self.clip_paths.get(id) else { continue };
            let bb = path.bounding_box();
            let (mut els, mut bad, mut huge) = (0u32, 0u32, 0u32);
            let mut check = |p: vello::kurbo::Point| {
                if !(p.x.is_finite() && p.y.is_finite()) {
                    bad += 1;
                } else if p.x.abs() > 1.0e5 || p.y.abs() > 1.0e5 {
                    huge += 1;
                }
            };
            for el in path.elements() {
                use vello::kurbo::PathEl;
                els += 1;
                match *el {
                    PathEl::MoveTo(p) | PathEl::LineTo(p) => check(p),
                    PathEl::QuadTo(a, b) => {
                        check(a);
                        check(b);
                    }
                    PathEl::CurveTo(a, b, c) => {
                        check(a);
                        check(b);
                        check(c);
                    }
                    PathEl::ClosePath => {}
                }
            }
            s.push_str(&format!(
                " | clip {id} {rule:?}: x {:.2}..{:.2} y {:.2}..{:.2}, {els} el(s), {bad} non-finite, {huge} huge (bb {:.1} {:.1} {:.1} {:.1} {})",
                bb.x0, bb.x1, bb.y0, bb.y1,
                bb.x0, bb.y0, bb.x1, bb.y1,
                bb.is_finite(),
            ));
        }
        log::warn!("{s}");
    }

    /// Whether this draw is past the prefix the host asked for (`?maxdraws`):
    /// nothing of it is recorded, clips included.
    fn past_limit(&self) -> bool {
        let n = max_draws();
        n != 0 && self.stats.draws >= n
    }

    fn do_draw_image(&mut self, brush: &ImageBrush, transform: Transform2F, clip: Option<<VelloBackend<'_> as Backend>::ClipPathId>) {
        if self.past_limit() {
            return;
        }
        self.set_clip_path(clip);

        self.stats.draws += 1;
        self.stats.images += 1;
        SceneStats::note(
            &mut self.stats.ink,
            transform_box(
                transform,
                RectF::new(Vector2F::new(0.0, 0.0), Vector2F::new(1.0, 1.0)),
            ),
        );
        self.say_killer(
            "image",
            transform,
            clip,
            transform_box(
                transform,
                RectF::new(Vector2F::new(0.0, 0.0), Vector2F::new(1.0, 1.0)),
            ),
        );

        let im_tr = transform
            * Transform2F::from_scale(Vector2F::new(1.0 / (brush.image.width as f32), -1.0 / (brush.image.height as f32)))
            * Transform2F::from_translation(Vector2F::new(0.0, -(brush.image.height as f32)));

        {
            // DEBUG: where the image's pixel rectangle lands, and what the
            // scene was told to map it with — a quad of the wrong size or in
            // the wrong place is invisible on the page whatever vello does.
            let t = &im_tr;
            let box_ = transform_box(
                im_tr,
                RectF::new(
                    Vector2F::new(0.0, 0.0),
                    Vector2F::new(brush.image.width as f32, brush.image.height as f32),
                ),
            );
            let mut chain = String::new();
            for id in self.clip_chain(clip) {
                if let Some((path, rule, _)) = self.clip_paths.get(id) {
                    let bb = path.bounding_box();
                    chain.push_str(&format!(
                        " | clip {id} {rule:?} {:.2}x{:.2} at {:.2},{:.2} {} el(s)",
                        bb.x1 - bb.x0, bb.y1 - bb.y0, bb.x0, bb.y0, path.elements().len()
                    ));
                }
            }
            {
                // What the brush actually carries: a geometry that is right and
                // a buffer that is empty or fully transparent both paint nothing.
                let d: &[u8] = brush.image.data.as_ref();
                let px = (brush.image.width as usize) * (brush.image.height as usize);
                let mut nonzero = 0usize;
                let mut alpha_zero = 0usize;
                for i in 0..px.min(d.len() / 4) {
                    let p = &d[i * 4..i * 4 + 4];
                    if p[0] != 0 || p[1] != 0 || p[2] != 0 {
                        nonzero += 1;
                    }
                    if p[3] == 0 {
                        alpha_zero += 1;
                    }
                }
                println!(
                    "gpu image data: {} byte(s) for {} px ({} expected), {nonzero} non-black, {alpha_zero} a=0, first {:?}",
                    d.len(), px, px * 4, &d[..d.len().min(8)]
                );
            }
            println!(
                "gpu image {}x{} {}: px box x {:.2}..{:.2} y {:.2}..{:.2}, matrix [{:.6} {:.6} {:.6} {:.6} {:.3} {:.3}] view {}x{} clip {clip:?}{chain}",
                brush.image.width, brush.image.height,
                match brush.image.alpha_type {
                    vello::peniko::ImageAlphaType::Alpha => "alpha",
                    vello::peniko::ImageAlphaType::AlphaPremultiplied => "premul",
                },
                box_.origin().x(), box_.upper_right().x(),
                box_.origin().y(), box_.lower_left().y(),
                t.m11(), t.m12(), t.m21(), t.m22(), t.m13(), t.m23(),
                self.view_box.width(), self.view_box.height(),
            );
        }
        self.scene
            .draw_image(brush, transform_to_affine(im_tr));
    }
}

pub fn outline_to_bez(outline: &Outline) -> BezPath {
    use vello::kurbo::Point;
    fn point(v: Vector2F) -> Point {
        Point::new(v.x() as f64, v.y() as f64)
    }

    let mut bez = BezPath::new();
    for contour in outline.contours() {
        if let Some(p) = contour.first_position() {
            bez.move_to(point(p));
        }
        for elem in contour.iter(ContourIterFlags::empty()) {
            match elem.kind {
                SegmentKind::None => {}
                SegmentKind::Line => {
                    bez.line_to(point(elem.baseline.to()));
                }
                SegmentKind::Quadratic => {
                    bez.quad_to(point(elem.ctrl.from()), point(elem.baseline.to()));
                }
                SegmentKind::Cubic => {
                    bez.curve_to(
                        point(elem.ctrl.from()),
                        point(elem.ctrl.to()),
                        point(elem.baseline.to()),
                    );
                }
            }
        }
        if contour.is_closed() {
            bez.close_path();
        }
    }

    bez
}

fn convert_fill(fill: &FillMode) -> BrushRef<'static> {
    match &fill.color {
        // A gradient brush would need the shape's transform as the brush
        // transform, which `draw` does not pass here yet; the average colour
        // keeps the page's shape readable until it does.
        crate::Fill::Gradient(g) => {
            let (r, g, b) = g.average_color();
            let ColorU { r, g, b, a } = ColorF::new(r, g, b, fill.alpha).to_u8();
            BrushRef::Solid(AlphaColor::from_rgba8(r, g, b, a))
        }
        crate::Fill::Solid(r, g, b) => {
            let ColorU { r, g, b, a } = ColorF::new(*r, *g, *b, fill.alpha).to_u8();
            BrushRef::Solid(AlphaColor::from_rgba8(r, g, b, a))
        }
        _ => BrushRef::Solid(AlphaColor::from_rgba8(255, 0, 0, 127))
    }
}
fn convert_stroke(stroke: &crate::backend::Stroke) -> vello::kurbo::Stroke {
    let (dash_pattern, dash_offset) = stroke.dash_pattern.clone().unwrap_or_default();
    let end_cap = match stroke.style.line_cap {
        pathfinder_content::stroke::LineCap::Butt => Cap::Butt,
        pathfinder_content::stroke::LineCap::Square => Cap::Square,
        pathfinder_content::stroke::LineCap::Round => Cap::Round,
    };
    let join = match stroke.style.line_join {
        pathfinder_content::stroke::LineJoin::Bevel => vello::kurbo::Join::Bevel,
        pathfinder_content::stroke::LineJoin::Miter(_) => vello::kurbo::Join::Miter,
        pathfinder_content::stroke::LineJoin::Round => vello::kurbo::Join::Round,
    };
    vello::kurbo::Stroke {
        width: stroke.style.line_width as f64,
        dash_offset: dash_offset as f64,
        dash_pattern: dash_pattern.into_iter().map(|f| f as f64).collect(),
        end_cap,
        join,
        miter_limit: 1.0,
        start_cap: end_cap,
    }
}

#[derive(Default)]
pub struct OutlineBuilder {}

impl Encoder for OutlineBuilder {
    type Pen<'a> = PathBuilder;

    type GlyphRef = Outline;

    fn encode_shape<'f, O, E>(
        &mut self,
        mut f: impl for<'a> FnMut(&'a mut Self::Pen<'a>) -> Result<O, E> + 'f,
    ) -> Result<(O, Self::GlyphRef), E> {
        let mut builder = PathBuilder::new();
        let o = f(&mut builder)?;
        Ok((o, builder.finish()))
    }
}

impl Clone for OutlineBuilder {
    fn clone(&self) -> Self {
        OutlineBuilder {}
    }
}

impl<'a> Backend for VelloBackend<'a> {
    type Encoder = OutlineBuilder;
    type ClipPathId = usize;
    type Image = ImageBrush;

    fn create_clip_path(
        &mut self,
        path: Outline,
        fill_rule: FillRule,
        parent: Option<Self::ClipPathId>,
    ) -> Self::ClipPathId {
        let id = self.clip_paths.len();
        self.clip_paths
            .push((outline_to_bez(&path), fill_rule, parent));
        id
    }
    fn draw(
        &mut self,
        outline: &pathfinder_content::outline::Outline,
        mode: &crate::DrawMode,
        fill_rule: pathfinder_content::fill::FillRule,
        transform: pathfinder_geometry::transform2d::Transform2F,
        clip: Option<Self::ClipPathId>,
    ) {
        if self.past_limit() {
            return;
        }
        self.set_clip_path(clip);

        // What this call puts on the page, in scene pixels (see `stats`).
        self.stats.draws += 1;
        if mode.fill().map(|f| f.alpha) .or_else(|| mode.stroke().map(|(p, _)| p.alpha)).unwrap_or(0.0) <= 0.0 {
            self.stats.invisible += 1;
        }
        SceneStats::note(
            &mut self.stats.ink,
            transform_box(transform, outline.bounds()),
        );
        self.say_killer("path", transform, clip, transform_box(transform, outline.bounds()));

        let transform = transform_to_affine(transform);
        if let Some(fill) = mode.fill() {
            let style = match fill_rule {
                FillRule::EvenOdd => Fill::EvenOdd,
                FillRule::Winding => Fill::NonZero,
            };
            // A gradient is a peniko brush in shading space, placed by the
            // shading's own matrix; vello composes that under the CTM, so the
            // shape is drawn with `transform` as for any other paint.
            let shape = outline_to_bez(outline);
            match &fill.color {
                crate::Fill::Gradient(g) => {
                    let gradient = to_peniko_gradient(g, fill.alpha);
                    self.scene.fill(style, transform, BrushRef::Gradient(&gradient),
                                    paint_transform(fill), &shape);
                }
                _ => self.scene.fill(style, transform, convert_fill(fill), None, &shape),
            }
        }
        if let Some((paint, stroke_style)) = mode.stroke() {
            let style = match fill_rule {
                FillRule::EvenOdd => Fill::EvenOdd,
                FillRule::Winding => Fill::NonZero,
            };
            let stroke = convert_stroke(stroke_style);
            let shape = outline_to_bez(outline);
            match &paint.color {
                crate::Fill::Gradient(g) => {
                    let gradient = to_peniko_gradient(g, paint.alpha);
                    self.scene.stroke(&stroke, transform, BrushRef::Gradient(&gradient),
                                      paint_transform(paint), &shape);
                }
                _ => self.scene.stroke(&stroke, transform, convert_fill(paint), None, &shape),
            }
        }
    }
    fn add_text(&mut self, span: crate::TextSpan<OutlineBuilder>, clip: Option<Self::ClipPathId>) {}

    fn set_view_box(&mut self, r: pathfinder_geometry::rect::RectF) {
        self.view_box = r;
    }

    fn draw_image(
        &mut self,
        xref: pdf::object::Ref<pdf::object::XObject>,
        im: &pdf::object::ImageXObject,
        resources: &pdf::object::Resources,
        transform: pathfinder_geometry::transform2d::Transform2F,
        mode: crate::BlendMode,
        clip: Option<Self::ClipPathId>,
        resolve: &impl pdf::object::Resolve,
    ) {
        let ImageResult(r) = self.cache
            .get_image(xref, im, resources, resolve, mode);

        if let Ok(image) = &*r {
            self.do_draw_image(&image, transform, clip);
        } else if let Err(e) = &*r {
            eprintln!("IMAGE FAIL obj={:?} {:?}x{:?}: {e:?}", xref, im.width, im.height);
        }
    }

    fn draw_stencil(
        &mut self,
        xref: pdf::object::Ref<pdf::object::XObject>,
        im: &pdf::object::ImageXObject,
        resources: &pdf::object::Resources,
        transform: pathfinder_geometry::transform2d::Transform2F,
        mode: crate::BlendMode,
        fill: &FillMode,
        clip: Option<Self::ClipPathId>,
        resolve: &impl pdf::object::Resolve,
    ) {
        let ink = match crate::image::stencil_ink(fill) {
            Some(ink) => ink,
            None => return self.draw_image(xref, im, resources, transform, mode, clip, resolve),
        };
        let ImageResult(r) = self.cache.get_stencil(xref, im, resolve, ink);
        if let Ok(image) = &*r {
            self.do_draw_image(&image, transform, clip);
        }
    }

    fn draw_inline_image(
        &mut self,
        im: &std::sync::Arc<pdf::object::ImageXObject>,
        resources: &pdf::object::Resources,
        transform: pathfinder_geometry::transform2d::Transform2F,
        mode: crate::BlendMode,
        clip: Option<Self::ClipPathId>,
        resolve: &impl pdf::object::Resolve,
    ) {
        if let Ok(image_data)  = load_image(im, resources, resolve, mode) {
            let width = image_data.width();
            let height = image_data.height();

            let data = Arc::new(image_data.rgba_data().to_vec());
            let image = ImageData {
                data: Blob::new(data),
                format: vello::peniko::ImageFormat::Rgba8,
                alpha_type: vello::peniko::ImageAlphaType::Alpha,
                width,
                height
            };
            let brush = ImageBrush::new(image);

            self.do_draw_image(&brush, transform, clip);
        }
    }
    fn get_font(
        &mut self,
        font_ref: &pdf::object::MaybeRef<pdf::font::Font>,
        resolve: &impl pdf::object::Resolve,
    ) -> Result<Option<std::sync::Arc<crate::FontEntry<OutlineBuilder>>>, pdf::PdfError> {
        self.cache.get_font(font_ref, resolve)
    }
    fn draw_glyph(
        &mut self,
        font: &FontRc<Self::Encoder>,
        glyph: &font::Glyph<Self::Encoder>,
        mode: &DrawMode,
        transform: pathfinder_geometry::transform2d::Transform2F,
        clip: Option<Self::ClipPathId>,
    ) {
        use font::Shape;
        match glyph.shape {
            Shape::Empty => {}
            Shape::Simple(ref outline) => {
                self.draw(outline, mode, FillRule::Winding, transform, clip)
            }
            Shape::Compound(ref parts) => {
                for &(id, tr) in parts.iter() {
                    use font::Font;
                    match font.glyph(id) {
                        Some(Glyph {
                            shape: Shape::Simple(ref outline),
                            ..
                        }) => {
                            self.draw(outline, mode, FillRule::Winding, transform * tr, clip);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn transform_to_affine(transform: Transform2F) -> Affine {
    Affine::new([
        transform.m11() as f64,
        transform.m21() as f64,
        transform.m12() as f64,
        transform.m22() as f64,
        transform.m13() as f64,
        transform.m23() as f64,
    ])
}
