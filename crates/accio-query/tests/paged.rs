use accio_index::{Index, VolumeIndex, VolumeMeta};
use accio_query::{search_incremental, Request};
use parking_lot::RwLock;
use std::sync::Arc;

#[test]
fn sorted_patches_page_boundaries_and_outstanding_results() {
    let mut vols = Vec::new();
    for drive in ["A:", "B:"] {
        let mut g = VolumeIndex::new(VolumeMeta { display_root: drive.into(), ..Default::default() });
        for i in 1..110_000 {
            let name = if i == 4095 { "old.bin".to_string() } else { format!("item-{i:06}") };
            g.push_raw(&name, 0, 0, 0, 0, 0, i);
        }
        g.order_name = g.compute_name_order();
        g.order_covers = g.len();
        g.freeze();
        g.cool();
        g.mark_deleted(1);
        g.rename(4095, "item-zzzz");
        g.rename(4096, "item-aaaa");
        g.push_raw("item-bbbb", 0, 0, 0, 0, 0, 110_000);
        vols.push(Arc::new(RwLock::new(g)));
    }
    let index = Index::new(vols);
    let run = |query: &str| search_incremental(&index.snapshot(), &Request { query: query.into(), ..Default::default() }, &|| false).unwrap();
    assert_eq!(run("old.bin").total, 0);
    assert_eq!(run("item-004096").total, 0);
    let result = run("item-");
    assert_eq!(result.total, 2 * 109_999);
    let old = result.volumes[0].clone();
    let new = Arc::new(RwLock::new(old.read().packed()));
    index.replace(&old, new);
    let guards: Vec<_> = result.volumes.iter().map(|v| v.read()).collect();
    let name = |i: usize| {
        let h = result.hits[i];
        guards[h.vol as usize].name(h.id)
    };
    assert_eq!(name(0), "item-000002");
    assert_eq!(name(result.total - 1), "item-zzzz");
    assert!((1..result.total).all(|i| name(i - 1) <= name(i)));
}
