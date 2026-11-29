use criterion::{black_box, criterion_group, criterion_main, Criterion};

use pdf::file::{FileOptions};
use pdf::object::*;
use std::path::Path;
use pdf_render::{Cache, render_page, SceneBackend};
use pathfinder_renderer::scene::Scene;

fn render_file(path: &Path) -> Vec<Scene> {
    let file = FileOptions::cached().open(path).unwrap();
    let resolver = file.resolver();
    
    let mut cache = Cache::new();
    file.pages().map(|page| {
        let p: &Page = &*page.unwrap();
        let mut backend = SceneBackend::new(&mut cache);
        render_page(&mut backend, &resolver, p, Default::default()).unwrap();
        backend.finish()
    }).collect()
}

/// Where the test corpus lives, looked up the way this repository documents
/// (see `testfiles/README.md`): `$PDF_TESTFILES`, the `testfiles/` submodule
/// (present after `git submodule update --init`, which a plain clone does not
/// do), a sibling checkout of `pdf-testfiles`, or a local untracked `files/`.
fn corpus(name: &str) -> Option<std::path::PathBuf> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    if let Some(dir) = std::env::var_os("PDF_TESTFILES") {
        roots.push(std::path::PathBuf::from(dir).join("files"));
    }
    roots.push(repo.join("testfiles").join("files"));
    roots.push(repo.join("../pdf-testfiles").join("files"));
    roots.push(repo.join("files"));
    roots.into_iter().map(|root| root.join(name)).find(|path| path.is_file())
}

fn bench_file(c: &mut Criterion, name: &str) {
    // A missing document is not a failure: the corpus is a separate checkout
    // and a benchmark run without it should still work.
    let Some(path) = corpus(name) else {
        eprintln!("view bench: no {name} (set PDF_TESTFILES to the pdf-testfiles checkout); skipped");
        return;
    };
    c.bench_function(name, |b| b.iter(|| render_file(&path)));
}

macro_rules! bench_files {
    (@a $($file:expr, $name:ident;)*) => (
        $(
            fn $name(c: &mut Criterion) {
                bench_file(c, $file)
            }
        )*

    );
    (@b $($file:expr, $name:ident;)*) => (
        criterion_group!(benches $(, $name)*);
    );
    ($($file:expr, $name:ident;)*) => (
        bench_files!(@a $($file, $name;)*);
        bench_files!(@b $($file, $name;)*);
    );
}

bench_files!(
    "example.pdf", example;
    "ep.pdf", ep;
    "ep2.pdf", ep2;
    "libreoffice.pdf", libreoffice;
    "pdf-sample.pdf", pdf_sample;
    "xelatex-drawboard.pdf", xelatex_drawboard;
    "xelatex.pdf", xelatex;
    "PDF32000_2008.pdf", pdf32000;
);

criterion_main!(benches);
