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
    w.flat(&v.name_off)?;
    w.flat(&v.by_recno)?;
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
        name_off: flat(&mut r)?,
        by_recno: flat(&mut r)?,
        refs_ids: flat(&mut r)?,
        order_name: flat(&mut r)?,
        ..Default::default()
    };
    v.order_covers = v.order_name.len();
    ensure!(v.name_off.len() == n && v.order_covers <= n, "index lookup lengths");
    ensure!(v.order_name.iter().all(|&id| (id as usize) < v.order_covers), "index name order");
    ensure!(v.by_recno.iter().all(|&id| id == NONE || (id as usize) < n), "index record lookup");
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

fn load_legacy(mut r: impl Read, meta: VolumeMeta, live: usize) -> Result<VolumeIndex> {
    let count = u32::from_le_bytes(number(&mut r)?);
    let mut v = VolumeIndex { meta, live, resolved: true, ..Default::default() };
    let (mut lower, mut original) = (Vec::new(), Vec::new());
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
            x if x == Sec::NameOff as u32 => v.name_off = values(&data)?,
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
            x if x == Sec::ByRecno as u32 => v.by_recno = values(&data)?,
            x if x == Sec::Seq as u32 => v.seq = column(&data)?,
            x if x == Sec::Atime as u32 => v.atime_s = column(&data)?,
            x if x == Sec::RefsIds as u32 => v.refs_ids = values(&data)?,
            _ => {}
        }
    }
    let n = v.len();
    let lengths = [
        v.name_off.len(), v.name_len.len(), v.flags.len(), v.attrs.len(),
        v.orig_off.len(), v.orig_len.len(), v.size.len(), v.mtime_s.len(),
        v.ctime_s.len(), v.atime_s.len(), v.recno.len(), v.seq.len(),
    ];
    ensure!(n > 0 && lengths.iter().all(|&len| len == n), "索引ファイルのカラム長不一致");
    ensure!(!v.is_deleted(0) && v.flags.iter().filter(|&&f| f & FLAG_DELETED == 0).count() == live, "index live count");
    // Rebuild the arenas in row order: renames can leave gaps and old
    // original spellings need not be in entry order.
    let name = |offset: u32, len: u16| offset as usize..offset as usize + len as usize;
    for i in 0..n {
        ensure!(v.flags[i] & FLAG_OVERFLOW == 0, "unsaved name");
        let a = lower.get(name(v.name_off[i], v.name_len[i])).context("name offset")?;
        let b = if v.orig_off[i] == NONE { &[][..] } else {
            original.get(name(v.orig_off[i], v.orig_len[i])).context("original offset")?
        };
        if !v.is_deleted(i as u32) {
            std::str::from_utf8(a)?;
            std::str::from_utf8(b)?;
        }
        v.name_off[i] = v.arena.append(i, a);
        let off = v.orig_arena.append(i, b);
        if v.orig_off[i] != NONE { v.orig_off[i] = off; }
    }
    drop((lower, original));
    if n != live {
        v.compact();
    } else if !v.refs_ids.is_empty() {
        v.pack_refs();
    } else {
        v.rebuild_multi();
    }
    Ok(v)
}
