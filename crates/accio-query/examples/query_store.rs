//! 保存済み索引（%LOCALAPPDATA%\accio\*.accio）を読み込んで検索する。昇格不要。
//! `cargo run --release -p accio-query --example query_store -- <dir> <query> [max]`
use accio_index::Index;
use accio_query::{search, Request};
use parking_lot::RwLock;
use std::sync::Arc;
use std::time::Instant;

fn main() {
    let dir = std::env::args().nth(1).expect("dir");
    let query = std::env::args().nth(2).unwrap_or_default();
    let max: usize = std::env::args().nth(3).and_then(|s| s.parse().ok()).unwrap_or(20);
    let t = Instant::now();
    let mut vols = Vec::new();
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        if e.path().extension().map(|x| x == "accio").unwrap_or(false) {
            match accio_index::store::load(&e.path()) {
                Ok(v) => {
                    eprintln!(
                        "{}: {} entries ({:.0} MB resident index)",
                        v.meta.display_root,
                        v.live_count(),
                        v.heap_bytes() as f64 / 1e6,
                    );
                    vols.push(Arc::new(RwLock::new(v)));
                }
                Err(err) => eprintln!("{}: {err}", e.path().display()),
            }
        }
    }
    eprintln!("load: {:.2}s", t.elapsed().as_secs_f64());
    let idx = Index::new(vols);
    let vols = idx.snapshot();
    let r = search(&vols, &Request { query, ..Default::default() }, &|| false).unwrap();
    println!("{} hits ({} files, {} folders) in {:.1} ms", r.total, r.files, r.folders, r.elapsed_ms);
    for h in r.hits.iter().take(max) {
        let g = vols[h.vol as usize].read();
        println!("{:>14}  {}", g.size[h.id as usize], g.full_path(h.id));
    }
}
