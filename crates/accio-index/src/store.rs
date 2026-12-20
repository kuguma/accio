//! v5: independently checksummed page frames plus flat lookup tables.
//! The frame size and the order of the columns are part of the format.
//! v4 is imported once; it is never overwritten by a read-only client.

use crate::column::Column;
use crate::volume::{VolumeIndex, VolumeMeta, FLAG_DELETED, FLAG_OVERFLOW, NONE};
use anyhow::{ensure, Context, Result};
use bytemuck::Pod;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAGIC: &[u8; 4] = b"ACIO";
const VERSION: u32 = 5;

#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sec {
    Arena = 1,
    NameOff,
    NameLen,
    Parent,
    Flags,
    Attrs,
    OrigOff,
    OrigLen,
    OrigArena,
    Size,
    Mtime,
    Ctime,
    Recno,
    ByRecno,
    Seq,
    Atime,
    RefsIds,
}

struct Writer(BufWriter<File>);

impl Writer {
    fn string(&mut self, s: &str) -> Result<()> {
        self.0.write_all(&(s.len() as u32).to_le_bytes())?;
        self.0.write_all(s.as_bytes())?;
        Ok(())
    }

    fn flat<T: Pod>(&mut self, data: &[T]) -> Result<()> {
        let bytes = bytemuck::cast_slice(data);
        self.0.write_all(&(bytes.len() as u64).to_le_bytes())?;
        let pos = self.0.stream_position()?;
        self.0.write_all(&0u64.to_le_bytes())?;
        let mut enc = zstd::stream::Encoder::new(&mut self.0, 1)?;
        enc.include_checksum(true)?;
        enc.write_all(bytes)?;
        enc.finish()?;
        let end = self.0.stream_position()?;
        self.0.seek(SeekFrom::Start(pos))?;
        self.0.write_all(&(end - pos - 8).to_le_bytes())?;
        self.0.seek(SeekFrom::Start(end))?;
        Ok(())
    }
}

/// The volume worker is the sole writer. A shared guard permits concurrent
/// searches and keeps all columns at exactly the same journal position.
pub fn save(v: &VolumeIndex, path: &Path) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let result = write(v, &tmp).and_then(|()| Ok(std::fs::rename(&tmp, path)?));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write(v: &VolumeIndex, path: &Path) -> Result<()> {
    let mut w = Writer(BufWriter::with_capacity(256 << 10, File::create(path)?));
    w.0.write_all(MAGIC)?;
    w.0.write_all(&VERSION.to_le_bytes())?;
    w.string(&v.meta.guid_path)?;
    w.string(&v.meta.display_root)?;
    w.0.write_all(&v.meta.serial.to_le_bytes())?;
    w.0.write_all(&v.meta.journal_id.to_le_bytes())?;
    w.0.write_all(&v.meta.next_usn.to_le_bytes())?;
    w.0.write_all(&v.meta.mft_records.to_le_bytes())?;
    w.0.write_all(&(v.live as u64).to_le_bytes())?;
    w.0.write_all(&(v.len() as u64).to_le_bytes())?;
    w.0.write_all(&(crate::column::ROWS as u32).to_le_bytes())?;
    v.arena.column().write_to(&mut w.0)?;
    v.orig_arena.column().write_to(&mut w.0)?;
    v.name_len.write_to(&mut w.0)?;
    v.parent.write_to(&mut w.0)?;
    v.flags.write_to(&mut w.0)?;
    v.attrs.write_to(&mut w.0)?;
    v.orig_off.write_to(&mut w.0)?;
    v.orig_len.write_to(&mut w.0)?;
    v.size.write_to(&mut w.0)?;
    v.mtime_s.write_to(&mut w.0)?;
    v.ctime_s.write_to(&mut w.0)?;
    v.atime_s.write_to(&mut w.0)?;
    v.recno.write_to(&mut w.0)?;
    v.seq.write_to(&mut w.0)?;
    w.0.write_all(&(v.by_recno.len() as u64).to_le_bytes())?;
    v.by_recno.write_to(&mut w.0)?;
    w.flat(&v.refs_ids)?;
    w.flat(&v.order_name)?;
    let links: Vec<[u32; 2]> = v.multi.iter().flat_map(|(&rec, ids)| ids.iter().map(move |&id| [rec, id])).collect();
    w.flat(&links)?;
    w.0.write_all(&(v.overflow.len() as u64).to_le_bytes())?;
    for (id, _, orig) in &v.overflow {
        w.0.write_all(&id.to_le_bytes())?;
        w.string(orig)?;
    }
    w.0.flush()?;
    Ok(())
}

fn number<const N: usize>(r: &mut impl Read) -> Result<[u8; N]> {
    let mut buf = [0; N];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn string(r: &mut impl Read) -> Result<String> {
    let n = u32::from_le_bytes(number(r)?) as u64;
    let mut s = String::new();
    ensure!(r.take(n).read_to_string(&mut s)? as u64 == n, "short index string");
    Ok(s)
}

fn values<T: Pod + Default>(data: &[u8]) -> Result<Vec<T>> {
    ensure!(data.len().is_multiple_of(size_of::<T>()), "misaligned column");
    let mut v = vec![T::default(); data.len() / size_of::<T>()];
    bytemuck::cast_slice_mut(&mut v).copy_from_slice(data);
    Ok(v)
}

fn column<T: Pod + Default + Send + Sync>(data: &[u8]) -> Result<Column<T>> {
    ensure!(data.len().is_multiple_of(size_of::<T>()), "misaligned column");
    Ok(Column::from_bytes(data))
}

pub fn is_legacy(path: &Path) -> bool {
    let mut header = [0; 8];
    File::open(path).and_then(|mut f| f.read_exact(&mut header)).is_ok()
        && &header[..4] == MAGIC && header[4..] == 4u32.to_le_bytes()
}

pub fn load(path: &Path) -> Result<VolumeIndex> {
    let mut r = BufReader::with_capacity(256 << 10, File::open(path)?);
    ensure!(&number::<4>(&mut r)? == MAGIC, "不正な索引ファイル");
    let version = u32::from_le_bytes(number(&mut r)?);
    ensure!(matches!(version, 4 | VERSION), "索引ファイルのバージョン不一致");
    let meta = VolumeMeta {
        guid_path: string(&mut r)?,
        display_root: string(&mut r)?,
        serial: u32::from_le_bytes(number(&mut r)?),
        journal_id: u64::from_le_bytes(number(&mut r)?),
        next_usn: i64::from_le_bytes(number(&mut r)?),
        mft_records: u64::from_le_bytes(number(&mut r)?),
    };
    let live = u64::from_le_bytes(number(&mut r)?) as usize;
    if version == VERSION {
        return load_pages(r, meta, live);
    }
    load_legacy(r, meta, live)
}

fn flat<T: Pod + Default>(r: &mut impl Read) -> Result<Vec<T>> {
    let raw = u64::from_le_bytes(number(r)?) as usize;
    let compressed = u64::from_le_bytes(number(r)?);
    ensure!(raw.is_multiple_of(size_of::<T>()), "index table width");
    let mut out = vec![T::default(); raw / size_of::<T>()];
    let mut decoder = zstd::stream::Decoder::new(r.take(compressed))?;
    decoder.read_exact(bytemuck::cast_slice_mut(&mut out))?;
    ensure!(decoder.read(&mut [0])? == 0, "index table length");
    Ok(out)
}

fn load_pages(mut r: impl Read, meta: VolumeMeta, live: usize) -> Result<VolumeIndex> {
    use crate::column::{Names, ROWS};
    let n = u64::from_le_bytes(number(&mut r)?) as usize;
    ensure!(n >= live && live > 0 && n < NONE as usize, "index rows");
    ensure!(u32::from_le_bytes(number(&mut r)?) as usize == ROWS, "index page width");
    let mut v = VolumeIndex {
        meta, live, resolved: true,
        arena: Names(Column::load(&mut r, n, true)?),
        orig_arena: Names(Column::load(&mut r, n, true)?),
        name_len: Column::load(&mut r, n, false)?,
        parent: Column::load(&mut r, n, false)?,
        flags: Column::load(&mut r, n, false)?,
        attrs: Column::load(&mut r, n, false)?,
        orig_off: Column::load(&mut r, n, false)?,
        orig_len: Column::load(&mut r, n, false)?,
        size: Column::load(&mut r, n, false)?,
        mtime_s: Column::load(&mut r, n, false)?,
        ctime_s: Column::load(&mut r, n, false)?,
        atime_s: Column::load(&mut r, n, false)?,
        recno: Column::load(&mut r, n, false)?,
        seq: Column::load(&mut r, n, false)?,
        name_off: crate::column::Offsets::cold(n),
        by_recno: {
            let records = u64::from_le_bytes(number(&mut r)?) as usize;
            Column::load(&mut r, records, false)?
        },
        refs_ids: flat(&mut r)?,
        order_name: flat(&mut r)?,
        ..Default::default()
    };
    v.order_covers = v.order_name.len();
    ensure!(v.order_covers <= n, "index lookup lengths");
    ensure!(v.by_recno.iter().all(|&id| id == NONE || (id as usize) < n), "index record lookup");
    ensure!(v.order_name.iter().all(|&id| (id as usize) < v.order_covers), "index name order");
    for [rec, id] in flat::<[u32; 2]>(&mut r)? {
        ensure!((id as usize) < n && (rec as usize) < v.by_recno.len(), "index link");
        v.multi.entry(rec).or_default().push(id);
    }
    let patches = u64::from_le_bytes(number(&mut r)?) as usize;
    ensure!(patches <= n, "index patch count");
    for i in 0..patches {
        let id = u32::from_le_bytes(number(&mut r)?);
        ensure!((id as usize) < n && v.flags[id as usize] & FLAG_OVERFLOW != 0
            && v.orig_off[id as usize] == i as u32, "index patch");
        let name = string(&mut r)?;
        v.overflow.push((id, crate::volume::lowercase(&name), name));
    }
    ensure!(!v.is_deleted(0) && v.flags.iter().filter(|&&f| f & FLAG_DELETED == 0).count() == live, "index live count");
    v.cool();
    Ok(v)
}

/// v4 appended new generations to the same record's hard-link list.
/// Journal rows are in insertion order. Take the last generation (including
/// deletions), never the highest sequence: the NTFS counter can wrap.
/// Preserve distinct names and parents within a generation.
fn repair_legacy_links(v: &mut VolumeIndex) -> bool {
    if v.by_recno.is_empty() { return false; }
    let before = v.live;
    let mut newest = vec![NONE; v.by_recno.len()];
    let mut extra = std::collections::HashMap::<u32, Vec<u32>>::new();
    for i in (1..v.len()).rev() {
        let rec = v.recno[i];
        let Some(last) = newest.get_mut(rec as usize) else { continue };
        if *last == NONE { *last = i as u32; }
        if v.is_deleted(i as u32) { continue; }
        if v.seq[i] != v.seq[*last as usize] {
            v.flags[i] |= FLAG_DELETED;
            v.live -= 1;
        } else if v.is_deleted(*last) {
            *last = i as u32;
        } else if *last != i as u32 {
            extra.entry(rec).or_default().push(i as u32);
        }
    }
    // Two copies of the same directory can have children with different
    // parent row IDs. Recheck links after redirecting those parents. Every
    // non-final pass retires at least one directory.
    let mut redirect = std::collections::HashMap::new();
    let mut retained = Vec::<u32>::new();
    loop {
        for (&rec, links) in &mut extra {
            retained.clear();
            retained.push(newest[rec as usize]);
            links.retain(|&id| {
                let i = id as usize;
                let target = retained.iter().copied().find(|&other| {
                    v.parent[other as usize] == v.parent[i] && v.name(other) == v.name(id)
                });
                if let Some(target) = target {
                    if v.is_dir(id) { redirect.insert(id, target); }
                    v.flags[i] |= FLAG_DELETED;
                    v.live -= 1;
                    false
                } else {
                    retained.push(id);
                    true
                }
            });
        }
        if redirect.is_empty() { break; }
        extra.retain(|_, links| !links.is_empty());
        for i in 1..v.len() {
            if let Some(&target) = redirect.get(&v.parent[i]) { v.parent[i] = target; }
        }
        redirect.clear();
    }
    drop((newest, extra));
    // Removing an obsolete directory must not turn its descendants into
    // orphaned search hits or attach them to a later occupant of the slot.
    // Resolve ancestry once, including children preceding their parents.
    if before != v.live {
        let mut keep = vec![None; v.len()];
        keep[0] = Some(true);
        let mut chain = Vec::new();
        for i in 1..v.len() {
            let mut k = i;
            while keep[k].is_none() {
                keep[k] = Some(false);
                chain.push(k);
                if v.is_deleted(k as u32) { break; }
                let p = v.parent[k];
                if p == NONE { keep[k] = Some(true); break; }
                if p as usize >= v.len() { break; }
                k = p as usize;
            }
            for j in chain.drain(..) {
                keep[j] = keep[k];
                if keep[j] == Some(false) && !v.is_deleted(j as u32) {
                    v.flags[j] |= FLAG_DELETED;
                    v.live -= 1;
                }
            }
        }
    }
    log::info!("{}: v4 旧世代・重複 {} 件を除去", v.meta.display_root, before - v.live);
    before != v.live
}

fn load_legacy(mut r: impl Read, meta: VolumeMeta, live: usize) -> Result<VolumeIndex> {
    let count = u32::from_le_bytes(number(&mut r)?);
    let mut v = VolumeIndex { meta, live, resolved: true, ..Default::default() };
    let (mut lower, mut original) = (Vec::new(), Vec::new());
    let mut offsets: Vec<u32> = Vec::new();
    for _ in 0..count {
        let id = u32::from_le_bytes(number(&mut r)?);
        let raw = u64::from_le_bytes(number(&mut r)?) as usize;
        let compressed = u64::from_le_bytes(number(&mut r)?);
        let mut data = Vec::new();
        zstd::stream::copy_decode((&mut r).take(compressed), &mut data)?;
        ensure!(data.len() == raw, "index section length");
        match id {
            x if x == Sec::Arena as u32 => lower = data,
            x if x == Sec::OrigArena as u32 => original = data,
            x if x == Sec::NameOff as u32 => offsets = values(&data)?,
            x if x == Sec::NameLen as u32 => v.name_len = column(&data)?,
            x if x == Sec::Parent as u32 => v.parent = column(&data)?,
            x if x == Sec::Flags as u32 => v.flags = column(&data)?,
            x if x == Sec::Attrs as u32 => v.attrs = column(&data)?,
            x if x == Sec::OrigOff as u32 => v.orig_off = column(&data)?,
            x if x == Sec::OrigLen as u32 => v.orig_len = column(&data)?,
            x if x == Sec::Size as u32 => v.size = column(&data)?,
            x if x == Sec::Mtime as u32 => v.mtime_s = column(&data)?,
            x if x == Sec::Ctime as u32 => v.ctime_s = column(&data)?,
            x if x == Sec::Recno as u32 => v.recno = column(&data)?,
            x if x == Sec::ByRecno as u32 => v.by_recno = column(&data)?,
            x if x == Sec::Seq as u32 => v.seq = column(&data)?,
            x if x == Sec::Atime as u32 => v.atime_s = column(&data)?,
            x if x == Sec::RefsIds as u32 => v.refs_ids = values(&data)?,
            _ => {}
        }
    }
    let n = v.len();
    let lengths = [
        offsets.len(), v.name_len.len(), v.flags.len(), v.attrs.len(),
        v.orig_off.len(), v.orig_len.len(), v.size.len(), v.mtime_s.len(),
        v.ctime_s.len(), v.atime_s.len(), v.recno.len(), v.seq.len(),
    ];
    ensure!(n > 0 && lengths.iter().all(|&len| len == n), "索引ファイルのカラム長不一致");
    ensure!(!v.is_deleted(0) && v.flags.iter().filter(|&&f| f & FLAG_DELETED == 0).count() == live, "index live count");
    // Rebuild the arenas in row order: renames can leave gaps and old
    // original spellings need not be in entry order.
    let name = |offset: u32, len: u16| offset as usize..offset as usize + len as usize;
    for (i, offset) in offsets.into_iter().enumerate() {
        ensure!(v.flags[i] & FLAG_OVERFLOW == 0, "unsaved name");
        let a = lower.get(name(offset, v.name_len[i])).context("name offset")?;
        let b = if v.orig_off[i] == NONE { &[][..] } else {
            original.get(name(v.orig_off[i], v.orig_len[i])).context("original offset")?
        };
        if !v.is_deleted(i as u32) {
            std::str::from_utf8(a)?;
            std::str::from_utf8(b)?;
        }
        v.name_off.push(i, v.arena.append(i, a));
        let off = v.orig_arena.append(i, b);
        if v.orig_off[i] != NONE { v.orig_off[i] = off; }
    }
    drop((lower, original));
    let repaired = repair_legacy_links(&mut v);
    if n != v.live {
        v.compact();
        if repaired { v.recompute_dir_sizes(); }
    } else if !v.refs_ids.is_empty() {
        v.pack_refs();
    } else {
        v.rebuild_multi();
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::volume::ATTR_DIRECTORY;

    #[test]
    fn legacy_import_preserves_links_and_resolves_duplicate_folders() {
        let mut v = VolumeIndex::new(VolumeMeta::default());
        v.by_recno = Column::filled(128, NONE);
        v.by_recno[5] = 0;
        let dir = v.push_raw("dir", 0, ATTR_DIRECTORY, 0, 0, 0, 20);
        let copy = v.push_raw("dir", 0, ATTR_DIRECTORY, 0, 0, 0, 20);
        v.push_raw("file", dir, 0, 0, 0, 0, 21);
        v.push_raw("file", copy, 0, 0, 0, 0, 21);
        v.push_raw("other", dir, 0, 0, 0, 0, 21);
        v.push_raw("file", 0, 0, 0, 0, 0, 21);
        let gone = v.push_raw("old", 0, ATTR_DIRECTORY, 0, 0, 0, 22 | (65535 << 48));
        v.push_raw("orphan", gone, 0, 0, 0, 0, 23);
        v.push_raw("new", 0, 0, 0, 0, 0, 22 | (1 << 48));
        assert!(repair_legacy_links(&mut v));
        v.compact();
        assert_eq!(v.len(), 6);
        assert_eq!(v.entries_by_recno(21), [2, 3, 4]);
        assert_eq!(v.parent[2], 1);
        assert_eq!(v.parent[3], 1);
        assert_eq!(v.parent[4], 0);
        assert_eq!(v.name(5), "new");
        assert!(!repair_legacy_links(&mut v));
    }
}
