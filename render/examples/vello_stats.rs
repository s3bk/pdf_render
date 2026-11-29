//! Print the vello backend's scene stats, per page, including the image count.
//!
//! usage: cargo run --example vello_stats -- <file.pdf> [first-page] [max-pages]

use pdf::file::FileOptions;
use pdf_render::render_page;
use pdf_render::vello_backend::{OutlineBuilder, VelloBackend};
use pdf_render::Cache;

fn main() {
    env_logger::init();
    let path = std::env::args().nth(1).expect("usage: vello_stats <file.pdf> [first] [count]");
    let first: usize = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(1);
    let count: usize = std::env::args().nth(3).and_then(|s| s.parse().ok()).unwrap_or(1);

    let opts = {
        let mut o = pdf::object::ParseOptions::strict();
        o.object_size_limit = 64 * 1024 * 1024;
        o.max_img_dim = 8192;
        o
    };
    let file = FileOptions::cached().parse_options(opts).open(&path).expect("cannot open the file");
    let resolver = file.resolver();
    if std::env::var_os("STANDARD_FONTS").is_none() {
        std::env::set_var("STANDARD_FONTS", "/home/hematite/task-clones/pdf_render/standard_fonts");
    }
    let mut cache = Cache::<OutlineBuilder>::new(OutlineBuilder::default());

    for (i, page) in file.pages().enumerate() {
        if i + 1 < first {
            continue;
        }
        if i + 1 >= first + count {
            break;
        }
        let page = page.expect("cannot read page");
        let mut backend = VelloBackend::new(&mut cache);
        render_page(&mut backend, &resolver, &page, Default::default())
            .unwrap_or_else(|e| panic!("page {} failed: {:?}", i + 1, e));
        println!("page {}: {}", i + 1, backend.stats());
        let scene = backend.finish();
        let enc = scene.encoding();
        println!(
            "         tags: {} path, {} draw, {} transform",
            enc.path_tags.len(),
            enc.draw_tags.len(),
            enc.transforms.len(),
        );
    }
}
