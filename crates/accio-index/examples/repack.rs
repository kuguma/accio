//! Benchmark migration into a new, separate cache directory without opening
//! any device or modifying the source index. Run from an unelevated shell.
use accio_index::store;
use anyhow::{ensure, Result};
use std::path::PathBuf;
use std::time::Instant;

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let src = args.next().expect("input directory");
    let dst = args.next().expect("new output directory");
    std::fs::create_dir(&dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext == "accio") {
            continue;
        }
        let out = dst.join(entry.file_name());
        let t = Instant::now();
        let mut v = store::load(&path)?;
        if v.len() != v.live_count() || !v.overflow.is_empty() {
            v.compact();
        }
        let live = v.live_count();
        let meta = v.meta.clone();
        v.order_name = v.compute_name_order();
        v.order_covers = v.len();
        v.freeze();
        store::save(&v, &out)?;
        drop(v);
        let build = t.elapsed();
        let t = Instant::now();
        let loaded = store::load(&out)?;
        ensure!(loaded.len() == live && loaded.meta.next_usn == meta.next_usn && loaded.order_covers == live);
        println!("{}: {live} rows, disk {} -> {}, resident {}, build {:.2}s, load {:.3}s", meta.display_root,
            entry.metadata()?.len(), out.metadata()?.len(), loaded.heap_bytes(), build.as_secs_f64(), t.elapsed().as_secs_f64());
    }
    Ok(())
}
