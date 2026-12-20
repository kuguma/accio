//! Stress the live maintenance path against a copy, without opening a volume.
//! Usage: churn <input.accio> <new output directory> <cycles>
use accio_index::{store, VolumeIndex};
use anyhow::{ensure, Result};
use std::path::PathBuf;

fn check(v: &VolumeIndex, live: usize) -> Result<()> {
    ensure!(v.len() == live && v.live_count() == live && v.overflow.is_empty());
    ensure!(v.order_covers == live && v.order_name.len() == live);
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(args.next().expect("source file"));
    let dst = PathBuf::from(args.next().expect("new directory"));
    let cycles: usize = args.next().expect("cycles").parse()?;
    std::fs::create_dir(&dst)?;
    let checkpoint = dst.join("work.accio");
    let mut v = store::load(&path)?;
    let live = v.live_count();
    check(&v, live)?;
    let recno = v.by_recno.len().max(16) as u64;
    let mut writes = 0;
    for cycle in 1..=cycles {
        // Constant live set with repeated record-number reuse. Drive the
        // production trigger, rather than compacting after an arbitrary count.
        while !v.needs_packing() {
            let id = v.push_raw("ABC.tmp", 0, 0, 0, 0, 0, recno);
            v.rename(id, "temporary-longer-name.tmp");
            v.rename(id, "x");
            v.mark_deleted(id);
            writes += 1;
        }
        let mut next = v.packed();
        next.order_name = next.compute_name_order();
        next.order_covers = next.len();
        next.freeze();
        next.cool();
        v = next;
        check(&v, live)?;
        store::save(&v, &checkpoint)?;
        println!("{cycle}: writes={writes} rows={live} heap={} disk={}", v.heap_bytes(), checkpoint.metadata()?.len());
        // Include both long-running updates and occasional restarts.
        if cycle % 8 == 0 {
            v = store::load(&checkpoint)?;
            check(&v, live)?;
        }
    }
    Ok(())
}
