//! Columns are split at identical row boundaries. Numeric pages are fixed
//! width; both spelling arenas keep a whole name in the same page as its row.
//! The volume read lock pins decoded slices. Only a writer can evict them.

use anyhow::{ensure, Result};
use bytemuck::Pod;
use std::io::{Read, Write};
use rayon::prelude::*;
use std::cell::RefCell;
use std::ops::{Index, IndexMut};
use std::sync::OnceLock;

pub const ROWS: usize = 4096;

thread_local! {
    static ENCODER: RefCell<zstd::bulk::Compressor<'static>> =
        RefCell::new(zstd::bulk::Compressor::new(1).expect("zstd encoder"));
    static DECODER: RefCell<zstd::bulk::Decompressor<'static>> =
        RefCell::new(zstd::bulk::Decompressor::new().expect("zstd decoder"));
}

#[derive(Default, Debug)]
struct Page<T> {
    base: usize,
    len: usize,
    raw: OnceLock<Vec<T>>,
    encoded: OnceLock<Box<[u8]>>,
}

impl<T: Pod + Default> Page<T> {
    fn new(base: usize, data: Vec<T>) -> Self {
        Self { base, len: data.len(), raw: data.into(), encoded: OnceLock::new() }
    }

    #[inline]
    fn read(&self) -> &[T] {
        self.raw.get_or_init(|| {
            let mut v = vec![T::default(); self.len];
            // Disk frames pass a checksum and size check before publication.
            DECODER.with_borrow_mut(|d| {
                let n = d.decompress_to_buffer(self.encoded.get().unwrap(), bytemuck::cast_slice_mut(&mut v))
                    .expect("in-memory index page");
                assert_eq!(n, std::mem::size_of_val(v.as_slice()));
            });
            v
        })
    }

    #[inline]
    fn write(&mut self) -> &mut Vec<T> {
        if self.raw.get().is_none() {
            self.read();
        }
        self.encoded.take();
        self.raw.get_mut().unwrap()
    }

    fn frame(&self) -> &[u8] {
        self.encoded.get_or_init(|| {
            ENCODER.with_borrow_mut(|c| c.compress(bytemuck::cast_slice(self.read()))
                .expect("index page compression").into_boxed_slice())
        })
    }
}

#[derive(Default, Debug)]
pub struct Column<T> {
    pages: Vec<Page<T>>,
    len: usize,
}

impl<T: Pod + Default + Send + Sync> Column<T> {
    pub fn len(&self) -> usize { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }

    #[inline]
    pub fn push(&mut self, value: T) {
        if self.len.is_multiple_of(ROWS) {
            self.pages.push(Page::new(self.len, Vec::with_capacity(ROWS)));
        }
        let page = self.pages.last_mut().unwrap();
        page.write().push(value);
        page.len += 1;
        self.len += 1;
    }

    pub fn filled(n: usize, value: T) -> Self {
        let mut out = Self::default();
        out.grow(n, value);
        out
    }

    pub fn grow(&mut self, n: usize, value: T) {
        while self.len < n {
            if self.len.is_multiple_of(ROWS) {
                self.pages.push(Page::new(self.len, Vec::with_capacity(ROWS)));
            }
            let page = self.pages.last_mut().unwrap();
            let take = (n - self.len).min(ROWS - page.len);
            let len = page.len + take;
            page.write().resize(len, value);
            page.len = len;
            self.len += take;
        }
    }

    pub fn get_mut(&mut self, at: usize) -> Option<&mut T> {
        (at < self.len).then(|| &mut self[at])
    }

    pub fn get(&self, at: usize) -> Option<&T> {
        (at < self.len).then(|| &self[at])
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.pages.iter().flat_map(|p| p.read())
    }

    pub(crate) fn write_to(&self, w: &mut impl Write) -> Result<()> {
        for page in &self.pages {
            let bytes = page.frame();
            w.write_all(&(bytes.len() as u32).to_le_bytes())?;
            w.write_all(&crc32fast::hash(bytes).to_le_bytes())?;
            w.write_all(bytes)?;
        }
        Ok(())
    }

    pub(crate) fn load(r: &mut impl Read, rows: usize, names: bool) -> Result<Self> {
        let mut out = Self::default();
        for first in (0..rows).step_by(ROWS) {
            let mut header = [0; 8];
            r.read_exact(&mut header)?;
            let n = u32::from_le_bytes(header[..4].try_into()?) as usize;
            let crc = u32::from_le_bytes(header[4..].try_into()?);
            let count = ROWS.min(rows - first);
            let max = count * if names { u16::MAX as usize } else { size_of::<T>() };
            ensure!(n <= zstd::zstd_safe::compress_bound(max), "index page size");
            let mut bytes = vec![0; n];
            r.read_exact(&mut bytes)?;
            ensure!(crc32fast::hash(&bytes) == crc, "index page checksum");
            let raw = zstd::zstd_safe::get_frame_content_size(&bytes).ok().flatten();
            let Some(raw) = raw else { anyhow::bail!("index page header") };
            ensure!(raw == max as u64 || (names && raw < max as u64), "index page length");
            let len = raw as usize / size_of::<T>();
            out.pages.push(Page { base: out.len, len, raw: OnceLock::new(), encoded: bytes.into_boxed_slice().into() });
            out.len += len;
        }
        Ok(out)
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.pages.capacity() * size_of::<Page<T>>() + self.pages.iter().map(|p| {
            p.raw.get().map_or(0, |data| data.capacity() * size_of::<T>())
                + p.encoded.get().map_or(0, |data| data.len())
        }).sum::<usize>()
    }

    pub(crate) fn freeze(&self) {
        self.pages.par_iter().for_each(|p| { p.frame(); });
    }

    pub(crate) fn cool(&mut self) {
        for p in &mut self.pages {
            if p.encoded.get().is_some() {
                p.raw.take();
            }
        }
    }

    pub(crate) fn from_bytes(raw: &[u8]) -> Self {
        let width = size_of::<T>();
        let mut out = Self::default();
        for bytes in raw.chunks(ROWS * width) {
            let mut data = vec![T::default(); bytes.len() / width];
            bytemuck::cast_slice_mut(&mut data).copy_from_slice(bytes);
            out.pages.push(Page::new(out.len, data));
            out.len += bytes.len() / width;
        }
        out
    }
}

impl<T: Pod + Default> Index<usize> for Column<T> {
    type Output = T;
    #[inline]
    fn index(&self, i: usize) -> &T {
        &self.pages[i / ROWS].read()[i % ROWS]
    }
}

impl<T: Pod + Default> IndexMut<usize> for Column<T> {
    #[inline]
    fn index_mut(&mut self, i: usize) -> &mut T {
        &mut self.pages[i / ROWS].write()[i % ROWS]
    }
}

impl<T: Pod + Default + PartialEq + Send + Sync> PartialEq for Column<T> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

/// Lowercase names are dense and in row order. Offsets are just a
/// per-page prefix sum of the lengths, not a second persistent column.
#[derive(Default)]
pub struct Offsets(Vec<OnceLock<Vec<u32>>>);

impl Offsets {
    pub(crate) fn cold(rows: usize) -> Self {
        Self((0..rows.div_ceil(ROWS)).map(|_| OnceLock::new()).collect())
    }

    pub(crate) fn push(&mut self, row: usize, offset: u32) {
        if row.is_multiple_of(ROWS) {
            self.0.push(OnceLock::new());
        }
        if let Some(v) = self.0.last_mut().unwrap().get_mut() {
            v.push(offset);
        }
    }

    pub(crate) fn block(&self, row: usize, names: &Names, len: &Column<u16>) -> &[u32] {
        let p = row / ROWS;
        self.0[p].get_or_init(|| {
            let mut off = names.0.pages[p].base as u32;
            len.pages[p].read().iter().map(|&n| {
                let start = off;
                off += n as u32;
                start
            }).collect()
        })
    }

    pub(crate) fn cool(&mut self) {
        for p in &mut self.0 { p.take(); }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.0.capacity() * size_of::<OnceLock<Vec<u32>>>()
            + self.0.iter().filter_map(|p| p.get()).map(|v| v.capacity() * 4).sum::<usize>()
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct Names(pub(crate) Column<u8>);

impl Names {
    pub fn len(&self) -> usize { self.0.len }
    pub fn is_empty(&self) -> bool { self.0.is_empty() }

    pub(crate) fn append(&mut self, row: usize, bytes: &[u8]) -> u32 {
        let offset = self.0.len;
        if row.is_multiple_of(ROWS) {
            self.0.pages.push(Page::new(offset, Vec::new()));
        }
        let page = self.0.pages.last_mut().unwrap();
        page.write().extend_from_slice(bytes);
        page.len += bytes.len();
        self.0.len += bytes.len();
        offset as u32
    }

    #[inline]
    pub fn block(&self, row: usize) -> (usize, &[u8]) {
        let p = &self.0.pages[row / ROWS];
        (p.base, p.read())
    }

    #[inline]
    pub(crate) fn row_block_at(&self, pos: usize) -> Option<usize> {
        self.0.pages.partition_point(|p| p.base <= pos).checked_sub(1).map(|p| p * ROWS)
    }

    #[inline]
    pub fn slice(&self, row: usize, off: u32, len: u16) -> &[u8] {
        let (base, data) = self.block(row);
        let start = off as usize - base;
        &data[start..start + len as usize]
    }

    pub(crate) fn column(&self) -> &Column<u8> { &self.0 }
    pub(crate) fn cool(&mut self) { self.0.cool(); }
}
