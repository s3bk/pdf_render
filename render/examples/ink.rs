//! Ink fraction of a page, by the same rule the browser's GPU probe uses:
//! a pixel is ink when `min(r,g,b) < 250` (`web/src/gpu.rs`, `samples`).
//!
//! usage: cargo run --features vello_cpu --example ink -- <file.pdf> <page> <width-px>

use pdf::file::FileOptions;
use pdf_render::render_page;
use pdf_render::vello_cpu_backend::{OutlineBuilder, VelloCpuBackend};
use pdf_render::Cache;
use pathfinder_geometry::transform2d::Transform2F;
use pathfinder_geometry::vector::vec2f;

fn main() {
    env_logger::init();
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: ink <file.pdf> <page> <width-px>");
        return;
    }
    let path = &args[1];
    let page_nr: usize = args[2].parse().expect("page must be a number");
    let want_w: f32 = args[3].parse().expect("width must be a number");

    let mut opts = pdf::object::ParseOptions::strict();
    opts.object_size_limit = 64 * 1024 * 1024;
    opts.max_img_dim = 8192;
    let file = FileOptions::cached()
        .parse_options(opts)
        .open(path)
        .expect("cannot open the file");
    let resolver = file.resolver();
    if std::env::var_os("STANDARD_FONTS").is_none() {
        std::env::set_var("STANDARD_FONTS", "/home/hematite/task-clones/pdf_render/standard_fonts");
    }
    let mut cache = Cache::<OutlineBuilder>::new(OutlineBuilder::default());
    let page = file
        .get_page(page_nr as u32 - 1)
        .expect("page index out of range");
    let bounds = pdf_render::page_bounds(&page);
    let scale = want_w / bounds.width();
    let width = (bounds.width() * scale).ceil() as u16;
    let height = (bounds.height() * scale).ceil() as u16;

    let mut backend = VelloCpuBackend::new(&mut cache, width, height);
    backend.fill_background(1.0, 1.0, 1.0);
    render_page(
        &mut backend,
        &resolver,
        &page,
        Transform2F::from_scale(vec2f(scale, scale)),
    )
    .unwrap_or_else(|e| panic!("page {} failed: {:?}", page_nr, e));

    let pixmap = backend.finish();
    let (w, h) = (width as u64, height as u64);
    let data = pixmap.data();
    let mut inked = 0u64;
    let mut darkest = (765u32, [0u8; 3], 0u32, 0u32);
    for y in 0..h {
        for x in 0..w {
            let at = (y * w + x) as usize;
            let Some(px) = data.get(at) else { continue };
            let (r, g, b) = (px.r as u32, px.g as u32, px.b as u32);
            if r.min(g).min(b) < 250 {
                inked += 1;
            }
            let sum = r + g + b;
            if sum < darkest.0 {
                darkest = (sum, [px.r, px.g, px.b], x as u32, y as u32);
            }
        }
    }
    // Optional 4th argument `x0,y0,x1,y1`: how much of the ink is inside that
    // box and how much outside it — with the page's photo box it says whether
    // a blank picture is the whole of the difference.
    if let Some(boxarg) = args.get(4) {
        let v: Vec<i64> = boxarg.split(',').filter_map(|s| s.trim().parse().ok()).collect();
        if v.len() == 4 {
            let (x0, y0, x1, y1) = (v[0], v[1], v[2], v[3]);
            let (mut inb, mut out) = (0u64, 0u64);
            for y in 0..h as i64 {
                for x in 0..w as i64 {
                    let Some(px) = data.get((y as u64 * w + x as u64) as usize) else { continue };
                    if (px.r as u32).min(px.g as u32).min(px.b as u32) < 250 {
                        if x >= x0 && x < x1 && y >= y0 && y < y1 {
                            inb += 1;
                        } else {
                            out += 1;
                        }
                    }
                }
            }
            println!("box {x0},{y0}..{x1},{y1}: ink inside {inb}, outside {out}");
        }
    }
    let total = w * h;
    println!(
        "page {page_nr}: {w}x{h} ink {inked}/{total} ({:.1}%) darkest #{:02x}{:02x}{:02x} at {},{}",
        inked as f64 * 100.0 / total as f64,
        darkest.1[0],
        darkest.1[1],
        darkest.1[2],
        darkest.2,
        darkest.3
    );
}
