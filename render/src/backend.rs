use pathfinder_geometry::{
    transform2d::Transform2F,
    rect::RectF,
};
use pathfinder_content::{
    fill::FillRule,
    stroke::{StrokeStyle},
    outline::Outline,
};

use pdf::{content::{Op, Point, ViewRect}, object::{ImageXObject, MaybeRef, PlainRef, Ref, Resolve, Resources, XObject}};
use pdf::error::PdfError;
use font::{Encoder, Glyph};
use crate::{ImageData, font::FontRc};

use super::{FontEntry, TextSpan, Fill};
use pdf::font::Font as PdfFont;
use std::sync::Arc;

#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub enum BlendMode {
    Overlay,
    Darken
}

pub trait Backend {
    type Encoder: Encoder + Clone + 'static;
    type ClipPathId: Copy;
    type Image;

    fn create_clip_path(&mut self, path: Outline, fill_rule: FillRule, parent: Option<Self::ClipPathId>) -> Self::ClipPathId;
    fn draw(&mut self, outline: &Outline, mode: &DrawMode, fill_rule: FillRule, transform: Transform2F, clip: Option<Self::ClipPathId>);
    fn set_view_box(&mut self, r: RectF);
    fn draw_image(&mut self, xref: Ref<XObject>, im: &ImageXObject, resources: &Resources, transform: Transform2F, mode: BlendMode, clip: Option<Self::ClipPathId>, resolve: &impl Resolve);

    /// A stencil (`/ImageMask`): the image's samples say *where* to paint, and
    /// `fill` says with what. Backends that can paint an alpha mask in a colour
    /// override this; the rest fall back to drawing it as a grey image, which
    /// is what every backend did before this existed.
    fn draw_stencil(
        &mut self,
        xref: Ref<XObject>,
        im: &ImageXObject,
        resources: &Resources,
        transform: Transform2F,
        mode: BlendMode,
        fill: &FillMode,
        clip: Option<Self::ClipPathId>,
        resolve: &impl Resolve,
    ) {
        let _ = fill;
        self.draw_image(xref, im, resources, transform, mode, clip, resolve);
    }
    fn draw_inline_image(&mut self, im: &Arc<ImageXObject>, resources: &Resources, transform: Transform2F, mode: BlendMode, clip: Option<Self::ClipPathId>, resolve: &impl Resolve);
    fn draw_glyph(&mut self, font: &FontRc<Self::Encoder>, glyph: &Glyph<Self::Encoder>, mode: &DrawMode, transform: Transform2F, clip: Option<Self::ClipPathId>);
    fn get_font(&mut self, font_ref: &MaybeRef<PdfFont>, resolve: &impl Resolve) -> Result<Option<Arc<FontEntry<Self::Encoder>>>, PdfError>;
    fn add_text(&mut self, span: TextSpan<Self::Encoder>, clip: Option<Self::ClipPathId>);

    /// The following functions are for debugging PDF files and not relevant for rendering them.
    fn bug_text_no_font(&mut self, data: &[u8]) {}
    fn bug_text_invisible(&mut self, text: &str) {}
    fn bug_postscript(&mut self, data: &[u8]) {}

    /// Where the drawing that follows comes from, for backends that keep
    /// provenance: the object whose content stream is being executed — the
    /// page, or a form XObject inside it. (`None` at the top of a page whose
    /// page object the caller did not name.)
    ///
    /// The op index is not passed here: [`Backend::inspect_op`] already tells
    /// the backend which op of the current stream it is on, and the pair
    /// (source, op) is what a viewer needs to point at the bytes.
    fn set_source(&mut self, obj: Option<PlainRef>) {}

    /// Entering a form XObject's content stream; [`Backend::pop_source`]
    /// returns to the stream that ran `Do`.
    fn push_source(&mut self, obj: Option<PlainRef>) {
        self.set_source(obj);
    }
    fn pop_source(&mut self) {
        self.set_source(None);
    }

    /// The font selected by the last `Tf`. Glyphs are drawn at `Tj`, long
    /// after the `Tf` that chose the font, so a backend that wants to say
    /// which font a glyph came from cannot learn it in `get_font`.
    fn set_current_font(&mut self, font: Option<PlainRef>) {}

    fn inspect_op(&mut self, op_nr: usize, op: &Op) {}
}
#[derive(Clone, Debug)]

pub struct FillMode {
    pub color: Fill,
    pub alpha: f32,
    pub mode: BlendMode,
}

#[derive(Debug)]
pub enum DrawMode {
    Fill { fill: FillMode },
    Stroke { stroke: FillMode, stroke_mode: Stroke },
    FillStroke { fill: FillMode, stroke: FillMode, stroke_mode: Stroke },
}
impl DrawMode {
    pub fn fill(&self) -> Option<&FillMode> {
        match self {
            DrawMode::Fill { fill } | DrawMode::FillStroke { fill, .. } => Some(fill),
            _ => None
        }
    }
    pub fn stroke(&self) -> Option<(&FillMode, &Stroke)> {
        match self {
            DrawMode::FillStroke { stroke, stroke_mode, .. } | DrawMode::Stroke { stroke, stroke_mode } => Some((stroke, stroke_mode)),
            _ => None
        }
    }
}


#[derive(Clone, Debug)]
pub struct Stroke {
    pub dash_pattern: Option<(Vec<f32>, f32)>,
    pub style: StrokeStyle,
}
