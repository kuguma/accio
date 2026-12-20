use accio_index::column::ROWS;
use accio_index::volume::ATTR_DIRECTORY;
use accio_index::{store, VolumeIndex, VolumeMeta, NONE};
use accio_ntfs::refs::{IdMap, ROOT_RECNO};

fn volume() -> VolumeIndex {
    let mut v = VolumeIndex::new(VolumeMeta {
        display_root: "T:".into(), next_usn: 42, ..Default::default()
    });
    v.by_recno = accio_index::column::Column::filled(ROWS * 3, NONE);
    v.by_recno[5] = 0;
    v
}

#[test]
fn repeated_churn_tracks_live_rows_not_total_writes() {
    let mut v = volume();
    let mut bytes = Vec::new();
    let path = std::env::temp_dir().join(format!("accio-churn-{}.accio", std::process::id()));
    for cycle in 0..32 {
        for i in 0..ROWS {
            let id = v.push_raw("temp", 0, 0, 5, 0, 0, (i + 32) as u64);
            v.rename(id, "longer interim name");
            v.rename(id, "X");
            v.mark_deleted(id);
        }
        assert_eq!(v.overflow.len(), ROWS);
        assert!(v.needs_packing());
        v.compact();
        assert_eq!(v.len(), 1);
        assert_eq!(v.meta.next_usn, 42);
        assert!(v.overflow.is_empty());
        assert!(v.multi.is_empty());
        assert!(!v.needs_packing());
        v.freeze();
        v.cool();
        store::save(&v, &path).unwrap();
        bytes.push((v.heap_bytes(), path.metadata().unwrap().len()));
        if cycle % 4 == 0 {
            v = store::load(&path).unwrap();
        }
    }
    assert!(bytes.windows(2).all(|a| a[0] == a[1]), "{bytes:?}");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn pages_survive_reload_dirty_eviction_and_row_relocation() {
    let mut v = volume();
    for i in 1..ROWS - 1 {
        v.push_raw("plain", 0, 0, 0, 0, 0, (i + 100) as u64);
    }
    let dir = v.push_raw("Dir", 0, ATTR_DIRECTORY, 0, 0, 0, 12);
    let a = v.push_raw("Résumé", dir, 0, 500, 0, 0, 20);
    assert_eq!(a as usize, ROWS);
    let b = v.push_raw("別名", dir, 0, 500, 0, 0, 20);
    v.order_name = v.compute_name_order();
    v.order_covers = v.len();
    v.freeze();
    v.cool();
    let cold = v.heap_bytes();
    assert_eq!(v.full_path(a), r"T:\Dir\Résumé");
    assert_eq!(v.lower_name(a), b"resume");
    assert!(v.heap_bytes() > cold);
    v.cool();
    assert_eq!(v.heap_bytes(), cold);
    v.mark_deleted(1);
    v.rename(a, "long replacement");
    v.rename(a, "New");
    v.size[b as usize] = 987;
    v.cool();
    assert_eq!(v.name(a), "New");
    assert_eq!(v.size[b as usize], 987);
    let path = std::env::temp_dir().join(format!("accio-pages-{}.accio", std::process::id()));
    store::save(&v, &path).unwrap();
    let mut v = store::load(&path).unwrap();
    assert_eq!(v.entries_by_recno(20), [a, b]);
    assert_eq!(v.full_path(a), r"T:\Dir\New");
    assert_eq!(v.size[b as usize], 987);
    assert_eq!(v.order_covers, v.len());
    v.mark_deleted(a);
    let dense = v.packed();
    assert_ne!(dense.layout, v.layout);
    assert_eq!(dense.entries_by_recno(20), [b - 2]);
    assert_eq!(dense.full_path(b - 2), r"T:\Dir\別名");
    assert_eq!(v.full_path(b), r"T:\Dir\別名");
    let mut data = std::fs::read(&path).unwrap();
    data[95] ^= 1;
    std::fs::write(&path, data).unwrap();
    assert!(store::load(&path).is_err());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn refs_reclaims_stale_ids_and_preserves_links() {
    let mut ids = IdMap::default();
    ids.set_root(987);
    let mut v = volume();
    for i in 1..500 {
        ids.recno_of(i);
    }
    let file = 1u128 << 99;
    let rec = ids.recno_of(file);
    v.push_raw("one", 0, 0, 0, 0, 0, rec);
    v.push_raw("two", 0, 0, 0, 0, 0, rec);
    v.refs_ids = ids.to_saved();
    v.compact();
    let new = IdMap::from_saved(&v.refs_ids);
    assert!(new.len() < ids.len());
    assert_eq!(new.id_of(ROOT_RECNO), Some(987));
    assert_eq!(new.id_of(v.recno[1] as u64), Some(file));
    assert_eq!(v.entries_by_recno(v.recno[1] as u64), [1, 2]);
}
