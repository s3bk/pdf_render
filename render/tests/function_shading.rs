//! A shading type 1 — a colour at every point of a rectangle, `/Function` of
//! the two coordinates — is painted where the paper is.
//!
//! §8.7.4.5.2: the colour of such a shading is not a gradient along one
//! parameter and not a mesh the file draws; it is a function of both
//! coordinates, and a document that lays a ground down with one (grafeia's
//! `[[page.ground]] gradient = "linear"` writes one, over the whole sheet) has
//! four corners of one colour and the sky in the middle. Reading only the four
//! corners of the quad under consideration calls that flat, and paints the
//! page with the one colour it is not.
//!
//! cargo test -p pdf_render --features vello_cpu --test function_shading

#![cfg(feature = "vello_cpu")]

use image::RgbaImage;
use pathfinder_geometry::transform2d::Transform2F;
use pathfinder_geometry::vector::vec2f;
use pdf::file::FileOptions;
use pdf_render::vello_cpu_backend::{OutlineBuilder, VelloCpuBackend};
use pdf_render::{page_bounds, render_page, Cache};

const MEDIA: f32 = 200.0;

/// The shading's colour function, over `domain`: `a = |2y - 1|` down the
/// rectangle, one at both ends and zero halfway, so the colour is `(a, a, 1)`
/// — paper at the edges and the sky between them. A PostScript calculator
/// function (§7.10.5) takes the two coordinates on the stack, `x` under `y`.
fn band(domain: [f32; 4]) -> String {
    let (y0, y1) = (domain[2], domain[3]);
    let one_over = format!("{:?}", 1.0 / (y1 - y0));
    format!("{{ exch pop {y0} sub {one_over} mul 2 mul 1 sub abs dup dup pop 1 }}")
}

/// A one-page PDF whose page paints `/Sh0 sh`, a function-based shading over
/// `domain`.
fn pdf(domain: [f32; 4]) -> Vec<u8> {
    let content = "/Sh0 sh";
    let band = band(domain);
    let d = format!("{} {} {} {}", domain[0], domain[1], domain[2], domain[3]);
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {MEDIA} {MEDIA}] \
             /Resources << /Shading << /Sh0 4 0 R >> >> /Contents 6 0 R >>"
        ),
        format!("<< /ShadingType 1 /ColorSpace /DeviceRGB /Domain [{d}] /Function 5 0 R >>"),
        // §7.10.1: the function's domain is the same as the shading's.
        format!(
            "<< /FunctionType 4 /Domain [{d}] /Range [0 1 0 1 0 1] /Length {} >>\n\
             stream\n{band}\nendstream",
            band.len() + 1
        ),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len() + 1),
    ];

    let mut out = String::from("%PDF-1.7\n");
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    let xref = out.len();
    out.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
    for offset in offsets {
        out.push_str(&format!("{offset:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    ));
    out.into_bytes()
}

fn render(bytes: Vec<u8>) -> RgbaImage {
    // The renderer reads the standard fonts off disk; a checkout has them in
    // `standard_fonts/` (`download_fonts.sh`), and one that does not cannot
    // render text either.
    if std::env::var_os("STANDARD_FONTS").is_none() {
        let fonts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../standard_fonts");
        std::env::set_var("STANDARD_FONTS", fonts);
    }
    let file = FileOptions::cached().load(bytes).expect("the test PDF does not load");
    let page = file.get_page(0).expect("no page 0");
    let bounds = page_bounds(&page);
    // One pixel per PDF unit at 72 dpi, which is how the page is measured.
    let scale = 72.0 / 25.4;
    let width = (bounds.width() * scale).ceil() as u16;
    let height = (bounds.height() * scale).ceil() as u16;

    let mut cache = Cache::<OutlineBuilder>::new(OutlineBuilder::default());
    let mut backend = VelloCpuBackend::new(&mut cache, width, height);
    backend.fill_background(1.0, 1.0, 1.0);
    render_page(
        &mut backend,
        &file.resolver(),
        &page,
        Transform2F::from_scale(vec2f(scale, scale)),
    )
    .expect("the page does not render");

    let png = backend.finish().into_png().expect("png");
    image::load_from_memory(&png).expect("decode").to_rgba8()
}

/// The pixel at the page's own (x, y), in PDF units from the bottom left.
fn at(image: &RgbaImage, x: f32, y: f32) -> [u8; 4] {
    let px = (x.max(0.0) as u32).min(image.width() - 1);
    let py = image.height().saturating_sub(1).saturating_sub(y.max(0.0) as u32);
    image.get_pixel(px, py).0
}

#[test]
fn a_function_shading_is_painted_where_its_corners_are_all_paper() {
    // The domain is the page: paper at the top and bottom edges, blue across
    // the middle. Four corners of one colour, and a page that is not white.
    let image = render(pdf([0.0, MEDIA, 0.0, MEDIA]));
    let middle = at(&image, MEDIA / 2.0, MEDIA / 2.0);
    assert!(
        middle[2] > 240 && middle[0] < 20 && middle[1] < 20,
        "the middle of the shading is {middle:?}, not the sky the function asks for"
    );
    for (x, y) in [(10.0, 4.0), (MEDIA - 10.0, 4.0), (10.0, MEDIA - 4.0), (MEDIA - 10.0, MEDIA - 4.0)] {
        let corner = at(&image, x, y);
        assert!(
            corner[0] > 240 && corner[1] > 240 && corner[2] > 240,
            "the edge of the shading at {x},{y} is {corner:?}, not paper"
        );
    }
    // And it is a ramp between the two, not two colours meeting in the middle.
    let quarter = at(&image, MEDIA / 2.0, MEDIA * 0.75);
    assert!(
        quarter[0] > 100 && quarter[0] < 160,
        "a quarter of the way down the shading is {quarter:?}, not half the way from sky to paper"
    );
}

#[test]
fn a_function_shading_larger_than_the_page_paints_the_page() {
    // The same shading with its domain well past the sheet on every side: a
    // ground drawn to the media box has every corner off it, and the paper in
    // front of it is still the shading's to paint.
    let image = render(pdf([-100.0, MEDIA + 100.0, -100.0, MEDIA + 100.0]));
    let middle = at(&image, MEDIA / 2.0, MEDIA / 2.0);
    assert!(
        middle[2] > 240 && middle[0] < 20 && middle[1] < 20,
        "the middle of the page is {middle:?}, not the sky the function asks for"
    );
    // The left edge of the sheet is painted too, not left as bare paper.
    let edge = at(&image, 1.0, MEDIA / 2.0);
    assert!(edge[2] > 240 && edge[0] < 40, "the left edge of the page is {edge:?}");
}
