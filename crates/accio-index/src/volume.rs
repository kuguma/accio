//! 1 ボリューム分の索引本体。

use crate::column::{Column, Names, Offsets, ROWS};
use std::sync::atomic::{AtomicU64, Ordering};

pub type EntryId = u32;

/// A row number is meaningful only within one published layout.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Layout(pub u64);

impl Default for Layout {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}
pub const NONE: u32 = u32::MAX;

/// `flags` のビット。下位 16bit はそのまま FILE_ATTRIBUTE_* を保持しない（`attrs` が別にある）。
pub const FLAG_DELETED: u16 = 0x1;
/// 名前が `overflow` にある（`orig_off` が overflow の添字。`name_off` は旧スロットのまま単調性を保つ）
pub const FLAG_OVERFLOW: u16 = 0x2;

pub const ATTR_DIRECTORY: u32 = 0x10;
pub const ATTR_REPARSE_POINT: u32 = 0x400;
pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;

#[derive(Debug, Clone, Default)]
pub struct VolumeMeta {
    pub guid_path: String,
    pub display_root: String,
    pub serial: u32,
    pub journal_id: u64,
    pub next_usn: i64,
    /// MFT レコード数（`by_recno` の長さ）
    pub mft_records: u64,
}

#[derive(Default)]
pub struct VolumeIndex {
    pub meta: VolumeMeta,
    pub layout: Layout,
    // ---- 検索ホット列（起動時にまず読み込む）----
    /// 小文字化名の連続バッファ。エントリ順に追記される。
    pub arena: Names,
    pub name_off: Offsets,
    pub name_len: Column<u16>,
    pub parent: Column<EntryId>,
    pub flags: Column<u16>,
    pub attrs: Column<u32>,
    // ---- コールド列 ----
    /// 原綴り名（小文字化で変化した名前のみ）。`orig_off == NONE` なら arena と同一。
    pub orig_off: Column<u32>,
    pub orig_len: Column<u16>,
    pub orig_arena: Names,
    pub size: Column<u64>,
    /// 更新/作成日時（UTC、1970 起点の秒。FILETIME は `mtime()` / `ctime()` で得る）
    pub mtime_s: Column<u32>,
    pub ctime_s: Column<u32>,
    /// 最終アクセス日時（同上）
    pub atime_s: Column<u32>,
    /// MFT レコード番号（下位 32bit）とシーケンス番号。FRN は `frn()` で得る
    pub recno: Column<u32>,
    pub seq: Column<u16>,
    /// MFT レコード番号 → 先頭エントリ
    pub by_recno: Column<EntryId>,
    /// One pending spelling per renamed row (row, lower, original).
    pub overflow: Vec<(EntryId, String, String)>,
    pub live: usize,
    /// 名前順（小文字化名、同名はエントリ順）の順列。先頭 `order_covers` 件のエントリだけを含む。
    /// 空なら未計算。追記されたエントリ（`order_covers` 以降）は検索側で別途ソートして合流させる。
    pub order_name: Vec<EntryId>,
    pub order_covers: usize,
    /// 同じ MFT レコード番号を持つエントリが複数ある（ハードリンク）場合の、先頭以外のエントリ
    pub multi: std::collections::HashMap<u32, Vec<EntryId>>,
    /// false の間は `parent` 列が MFT レコード番号の仮置きであり、パス再構成はできない。
    pub resolved: bool,
    /// フォルダの構造（追加/改名/移動/削除）が変わるたびに増える。パス順の順位キャッシュの鍵。
    pub dir_epoch: u64,
    /// ReFS: 合成レコード番号 → ファイル ID（lo, hi の u64 列）。NTFS では空。
    pub refs_ids: Vec<u64>,
}

pub struct ResolvedName<'a> {
    pub lower: &'a [u8],
    pub orig: &'a [u8],
}

const UNIX_EPOCH_FT: i64 = 116_444_736_000_000_000;

/// FILETIME（100ns, 1601 起点）→ 1970 起点の秒（u32、範囲外は端に丸める）
#[inline]
pub fn filetime_to_secs(ft: i64) -> u32 {
    let s = (ft - UNIX_EPOCH_FT).div_euclid(10_000_000);
    s.clamp(0, u32::MAX as i64) as u32
}

/// 1970 起点の秒 → FILETIME
#[inline]
pub fn secs_to_filetime(s: u32) -> i64 {
    s as i64 * 10_000_000 + UNIX_EPOCH_FT
}

impl VolumeIndex {
    pub fn new(meta: VolumeMeta) -> Self {
        let mut v = Self { meta, resolved: true, ..Default::default() };
        let root = v.meta.display_root.clone();
        v.push_raw(&root, NONE, ATTR_DIRECTORY, 0, 0, 0, 5 | (5u64 << 48));
        v
    }

    pub fn len(&self) -> usize {
        self.parent.len()
    }
    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }
    pub fn live_count(&self) -> usize {
        self.live
    }

    #[inline]
    pub fn is_deleted(&self, i: EntryId) -> bool {
        self.flags[i as usize] & FLAG_DELETED != 0
    }
    #[inline]
    pub fn is_dir(&self, i: EntryId) -> bool {
        self.attrs[i as usize] & ATTR_DIRECTORY != 0
    }
    /// 更新日時（FILETIME）
    #[inline]
    pub fn mtime(&self, i: EntryId) -> i64 {
        secs_to_filetime(self.mtime_s[i as usize])
    }
    /// 作成日時（FILETIME）
    #[inline]
    pub fn ctime(&self, i: EntryId) -> i64 {
        secs_to_filetime(self.ctime_s[i as usize])
    }
    #[inline]
    pub fn atime(&self, i: EntryId) -> i64 {
        secs_to_filetime(self.atime_s[i as usize])
    }
    #[inline]
    pub fn set_atime(&mut self, i: EntryId, ft: i64) {
        self.atime_s[i as usize] = filetime_to_secs(ft);
    }
    /// MFT 参照番号（recno | seq<<48）
    #[inline]
    pub fn frn(&self, i: EntryId) -> u64 {
        self.recno[i as usize] as u64 | ((self.seq[i as usize] as u64) << 48)
    }
    #[inline]
    pub fn set_mtime(&mut self, i: EntryId, ft: i64) {
        self.mtime_s[i as usize] = filetime_to_secs(ft);
    }

    /// 小文字化済み名（検索用）。
    pub fn lower_name(&self, i: EntryId) -> &[u8] {
        let i = i as usize;
        if self.flags[i] & FLAG_OVERFLOW != 0 {
            self.overflow[self.orig_off[i] as usize].1.as_bytes()
        } else {
            self.base_name(i as u32)
        }
    }

    #[inline]
    pub fn offsets(&self, row: usize) -> &[u32] {
        self.name_off.block(row, &self.arena, &self.name_len)
    }

    /// The base permutation never changes on a rename: exclude patched
    /// rows at query time and merge their new names with appended rows.
    pub fn base_name(&self, i: EntryId) -> &[u8] {
        let i = i as usize;
        self.arena.slice(i, self.offsets(i)[i % ROWS], self.name_len[i])
    }

    /// 表示用の原綴り名。
    pub fn name(&self, i: EntryId) -> &str {
        let iu = i as usize;
        if self.flags[iu] & FLAG_OVERFLOW != 0 {
            return &self.overflow[self.orig_off[iu] as usize].2;
        }
        let b = if self.orig_off[iu] == NONE {
            self.lower_name(i)
        } else {
            self.orig_arena.slice(iu, self.orig_off[iu], self.orig_len[iu])
        };
        std::str::from_utf8(b).expect("validated index name")
    }

    /// 親ディレクトリのフルパス（末尾 `\` なし）。ルート直下なら `C:`。親未解決なら `?`。
    pub fn parent_path(&self, i: EntryId) -> String {
        if !self.resolved {
            return "…".to_string();
        }
        let mut parts: Vec<&str> = Vec::with_capacity(16);
        let mut p = self.parent[i as usize];
        let mut guard = 0;
        while p != NONE && guard < 512 {
            parts.push(self.name(p));
            p = self.parent[p as usize];
            guard += 1;
        }
        if parts.is_empty() {
            return if i == 0 { String::new() } else { "?".to_string() };
        }
        parts.reverse();
        parts.join("\\")
    }

    pub fn full_path(&self, i: EntryId) -> String {
        if i == 0 {
            return format!("{}\\", self.name(0));
        }
        let pp = self.parent_path(i);
        format!("{}\\{}", pp, self.name(i))
    }

    pub fn depth(&self, i: EntryId) -> u32 {
        if !self.resolved {
            return 0;
        }
        let mut d = 0;
        let mut p = self.parent[i as usize];
        while p != NONE {
            d += 1;
            p = self.parent[p as usize];
        }
        d
    }

    /// 名前の拡張子（小文字、ドットなし）。ディレクトリや拡張子なしは空。
    pub fn ext(&self, i: EntryId) -> &[u8] {
        if self.is_dir(i) {
            return &[];
        }
        let n = self.lower_name(i);
        match n.iter().rposition(|&c| c == b'.') {
            Some(p) if p > 0 => &n[p + 1..],
            _ => &[],
        }
    }

    /// 主アリーナ末尾へエントリを追記する。戻り値は EntryId。
    #[allow(clippy::too_many_arguments)]
    pub fn push_raw(&mut self, name: &str, parent: EntryId, attrs: u32, size: u64, mtime: i64, ctime: i64, frn: u64) -> EntryId {
        let id = self.parent.len() as EntryId;
        if attrs & ATTR_DIRECTORY != 0 {
            self.dir_epoch += 1;
        }
        let lower = lowercase(name);
        self.push_name(lower.as_bytes(), name.as_bytes());
        self.parent.push(parent);
        self.flags.push(0);
        self.attrs.push(attrs);
        self.size.push(size);
        self.mtime_s.push(filetime_to_secs(mtime));
        self.ctime_s.push(filetime_to_secs(ctime));
        self.atime_s.push(0);
        self.recno.push((frn & 0xFFFF_FFFF) as u32);
        self.seq.push((frn >> 48) as u16);
        self.live += 1;
        let recno = (frn & 0x0000_FFFF_FFFF_FFFF) as usize;
        // MFT が成長して by_recno の範囲を超えたら伸ばす（USN 追従で新しいレコード番号が来る）
        if recno >= self.by_recno.len() && !self.by_recno.is_empty() && recno < self.by_recno.len() + (1 << 24) {
            self.by_recno.grow(recno + 1024, NONE);
        }
        if recno < self.by_recno.len() {
            if self.by_recno[recno] == NONE {
                self.by_recno[recno] = id;
            } else {
                self.multi.entry(recno as u32).or_default().push(id);
            }
        }
        id
    }

    pub(crate) fn push_name(&mut self, lower: &[u8], orig: &[u8]) {
        let i = self.name_len.len();
        self.name_off.push(i, self.arena.append(i, lower));
        self.name_len.push(lower.len() as u16);
        let distinct = lower != orig;
        let off = self.orig_arena.append(i, if distinct { orig } else { &[] });
        self.orig_off.push(if distinct { off } else { NONE });
        self.orig_len.push(if distinct { orig.len() as u16 } else { 0 });
    }

    /// Leave the packed name pages untouched. Repeated renames replace one
    /// pending spelling, including case changes and shorter names.
    pub fn rename(&mut self, i: EntryId, new_name: &str) {
        let i = i as usize;
        if self.attrs[i] & ATTR_DIRECTORY != 0 {
            self.dir_epoch += 1;
        }
        let pair = (i as u32, lowercase(new_name), new_name.to_string());
        if self.flags[i] & FLAG_OVERFLOW != 0 {
            self.overflow[self.orig_off[i] as usize] = pair;
        } else {
            self.flags[i] |= FLAG_OVERFLOW;
            self.orig_off[i] = self.overflow.len() as u32;
            self.overflow.push(pair);
        }
    }

    pub fn mark_deleted(&mut self, i: EntryId) {
        let iu = i as usize;
        if self.flags[iu] & FLAG_DELETED != 0 {
            return;
        }
        self.flags[iu] |= FLAG_DELETED;
        if self.attrs[iu] & ATTR_DIRECTORY != 0 {
            self.dir_epoch += 1;
        }
        self.live -= 1;
        let recno = self.recno[iu] as usize;
        if recno < self.by_recno.len() && self.by_recno[recno] == i {
            // 先頭を消したら別名（ハードリンク）を昇格させる
            let next = self.multi.get_mut(&(recno as u32)).and_then(|v| if v.is_empty() { None } else { Some(v.remove(0)) });
            self.by_recno[recno] = next.unwrap_or(NONE);
        } else if let Some(v) = self.multi.get_mut(&(recno as u32)) {
            v.retain(|&e| e != i);
        }
    }

    /// 同じレコード番号を持つ全エントリ（先頭を含む）。
    pub fn entries_by_recno(&self, recno: u64) -> Vec<EntryId> {
        let mut out = Vec::new();
        if let Some(first) = self.entry_by_recno(recno) {
            out.push(first);
            if let Some(rest) = self.multi.get(&(recno as u32)) {
                out.extend(rest.iter().copied());
            }
        }
        out
    }

    /// by_recno から multi を作り直す（読み込み直後に呼ぶ）。
    pub fn rebuild_multi(&mut self) {
        self.multi.clear();
        if self.by_recno.is_empty() {
            return;
        }
        for i in 0..self.len() {
            if self.flags[i] & FLAG_DELETED != 0 {
                continue;
            }
            let r = self.recno[i] as usize;
            if r < self.by_recno.len() && self.by_recno[r] != i as EntryId && self.by_recno[r] != NONE {
                self.multi.entry(r as u32).or_default().push(i as EntryId);
            }
        }
    }

    /// レコード番号からエントリを引く（先頭のみ）。
    pub fn entry_by_recno(&self, recno: u64) -> Option<EntryId> {
        let r = recno as usize;
        if r < self.by_recno.len() && self.by_recno[r] != NONE {
            Some(self.by_recno[r])
        } else {
            None
        }
    }

    /// 主アリーナ上の位置 `pos` から `hit_len` バイトが 1 つの生きた名前に収まるならそのエントリ。
    /// `name_off` は主アリーナについて単調増加（追記のみ）なので二分探索できる。
    #[inline]
    pub fn entry_at_arena_pos(&self, pos: u32, hit_len: u32) -> Option<EntryId> {
        let row = self.arena.row_block_at(pos as usize)?;
        let offsets = self.offsets(row);
        let i = offsets.partition_point(|&o| o <= pos).checked_sub(1)?;
        let k = row + i;
        if self.flags[k] & (FLAG_DELETED | FLAG_OVERFLOW) != 0 {
            return None;
        }
        let end = offsets[i] + self.name_len[k] as u32;
        if pos + hit_len <= end {
            Some(k as EntryId)
        } else {
            None
        }
    }

    /// 配下サイズの再集計（ディレクトリの size を配下ファイル合計に置き換える）。
    pub fn recompute_dir_sizes(&mut self) {
        for i in 0..self.len() {
            if self.attrs[i] & ATTR_DIRECTORY != 0 {
                self.size[i] = 0;
            }
        }
        for i in 0..self.len() {
            if self.flags[i] & FLAG_DELETED != 0 || self.attrs[i] & ATTR_DIRECTORY != 0 {
                continue;
            }
            let s = self.size[i];
            if s == 0 {
                continue;
            }
            let mut p = self.parent[i];
            while p != NONE {
                self.size[p as usize] += s;
                p = self.parent[p as usize];
            }
        }
    }

    /// `i` の先祖に `delta` を加減する（USN 差分適用用）。
    pub fn adjust_ancestors(&mut self, i: EntryId, delta: i64) {
        if delta == 0 {
            return;
        }
        let mut p = self.parent[i as usize];
        while p != NONE {
            let s = self.size[p as usize] as i64 + delta;
            self.size[p as usize] = s.max(0) as u64;
            p = self.parent[p as usize];
        }
    }

    /// Reclaim in proportion to live data, not elapsed time or a file limit.
    /// A small index may accumulate one page before it is rewritten.
    pub fn needs_packing(&self) -> bool {
        self.len().saturating_sub(self.live) + self.overflow.len()
            >= (self.live / 16).max(crate::column::ROWS)
    }

    /// ReFS record numbers are synthetic. Reassign only live IDs, preserving
    /// the root and all aliases of each file, before replacing the adapter.
    pub fn pack_refs(&mut self) {
        use accio_ntfs::refs::{IdMap, ROOT_RECNO};
        if self.refs_ids.is_empty() { return; }
        let old = IdMap::from_saved(&self.refs_ids);
        let mut ids = IdMap::default();
        if let Some(root) = old.id_of(ROOT_RECNO) { ids.set_root(root); }
        for i in 1..self.len() {
            if let Some(id) = old.id_of(self.recno[i] as u64) {
                self.recno[i] = ids.recno_of(id) as u32;
            }
        }
        self.refs_ids = ids.to_saved();
        self.meta.mft_records = ids.len() as u64 + 1024;
        self.by_recno = Column::filled(self.meta.mft_records as usize, NONE);
        for i in 0..self.len() {
            if let Some(slot) = self.by_recno.get_mut(self.recno[i] as usize) {
                if *slot == NONE { *slot = i as u32; }
            }
        }
        self.rebuild_multi();
    }

    /// A fresh layout is published as a new SharedVolume. No ID in an
    /// outstanding result can then refer to a different file.
    pub fn packed(&self) -> Self {
        let mut remap = vec![NONE; self.len()];
        let mut next = 0;
        for (slot, &flags) in remap.iter_mut().zip(self.flags.iter()) {
            if flags & FLAG_DELETED == 0 {
                *slot = next;
                next += 1;
            }
        }
        let mut out = Self {
            meta: self.meta.clone(),
            resolved: self.resolved,
            by_recno: Column::filled(self.by_recno.len(), NONE),
            refs_ids: self.refs_ids.clone(),
            ..Default::default()
        };
        for (i, &id) in remap.iter().enumerate() {
            if id == NONE { continue; }
            let parent = remap.get(self.parent[i] as usize).copied().unwrap_or(NONE);
            out.push_name(self.lower_name(i as u32), self.name(i as u32).as_bytes());
            out.parent.push(parent);
            out.flags.push(0);
            out.attrs.push(self.attrs[i]);
            out.size.push(self.size[i]);
            out.mtime_s.push(self.mtime_s[i]);
            out.ctime_s.push(self.ctime_s[i]);
            out.atime_s.push(self.atime_s[i]);
            out.recno.push(self.recno[i]);
            out.seq.push(self.seq[i]);
            if let Some(slot) = out.by_recno.get_mut(self.recno[i] as usize) {
                if *slot == NONE {
                    *slot = id;
                } else {
                    out.multi.entry(self.recno[i]).or_default().push(id);
                }
            }
        }
        out.live = next as usize;
        out.pack_refs();
        out
    }

    pub fn compact(&mut self) {
        *self = self.packed();
    }

    /// Encode under a shared lock; readers can still use the decoded pages.
    pub fn freeze(&self) {
        self.arena.column().freeze();
        self.orig_arena.column().freeze();
        self.name_len.freeze();
        self.orig_off.freeze();
        self.orig_len.freeze();
        self.parent.freeze();
        self.flags.freeze();
        self.attrs.freeze();
        self.size.freeze();
        self.mtime_s.freeze();
        self.ctime_s.freeze();
        self.atime_s.freeze();
        self.recno.freeze();
        self.seq.freeze();
        self.by_recno.freeze();
    }

    /// Dirty pages without an encoded copy stay resident until the next freeze.
    pub fn cool(&mut self) {
        self.arena.cool();
        self.orig_arena.cool();
        self.name_len.cool();
        self.orig_off.cool();
        self.orig_len.cool();
        self.parent.cool();
        self.flags.cool();
        self.attrs.cool();
        self.size.cool();
        self.mtime_s.cool();
        self.ctime_s.cool();
        self.atime_s.cool();
        self.recno.cool();
        self.seq.cool();
        self.by_recno.cool();
        self.name_off.cool();
    }

    /// 名前順の順列を計算する（並列ソート）。読み取りロック下で呼べるよう &self で計算して返す。
    pub fn compute_name_order(&self) -> Vec<EntryId> {
        use rayon::prelude::*;
        let mut v: Vec<EntryId> = (0..self.len() as EntryId).collect();
        v.par_sort_unstable_by(|&a, &b| self.base_name(a).cmp(self.base_name(b)).then(a.cmp(&b)));
        v
    }

    pub fn heap_bytes(&self) -> usize {
        self.arena.column().heap_bytes() + self.orig_arena.column().heap_bytes()
            + self.name_len.heap_bytes() + self.parent.heap_bytes() + self.flags.heap_bytes()
            + self.attrs.heap_bytes() + self.orig_off.heap_bytes() + self.orig_len.heap_bytes()
            + self.size.heap_bytes() + self.mtime_s.heap_bytes() + self.ctime_s.heap_bytes()
            + self.atime_s.heap_bytes() + self.recno.heap_bytes() + self.seq.heap_bytes()
            + self.name_off.heap_bytes() + self.by_recno.heap_bytes() + self.order_name.capacity() * 4
            + self.refs_ids.capacity() * 8
            + self.overflow.capacity() * size_of::<(EntryId, String, String)>()
            + self.overflow.iter().map(|(_, a, b)| a.capacity() + b.capacity()).sum::<usize>()
            + self.multi.capacity() * size_of::<(u32, Vec<EntryId>)>()
            + self.multi.values().map(|ids| ids.capacity() * 4).sum::<usize>()
    }
}

/// Unicode 小文字化。ASCII 高速経路あり。
/// 照合用の正規化: 小文字化し、ラテン文字のダイアクリティカルマーク（é→e, ß→ss, œ→oe …）と
/// 結合文字（U+0300–U+036F）を除く。Everything の「Match Diacritics」オフと同じ扱い。
/// かな（濁点など）には触れない。
pub fn lowercase(s: &str) -> String {
    if s.bytes().all(|b| !b.is_ascii_uppercase() && b < 0x80) {
        return s.to_string();
    }
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        for l in c.to_lowercase() {
            fold_into(l, &mut out);
        }
    }
    out
}

/// 小文字化のみ（ダイアクリティカルマークを区別する照合用）。
pub fn lowercase_nofold(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    s.to_lowercase()
}

/// 小文字 1 文字を折り畳んで `out` に追加する。
pub fn fold_into(c: char, out: &mut String) {
    match fold_char(c) {
        Some(r) => out.push_str(r),
        None => out.push(c),
    }
}

/// ラテン文字の折り畳み表（小文字のみ）。`None` はそのまま、`Some("")` は除去。
pub fn fold_char(c: char) -> Option<&'static str> {
    let u = c as u32;
    if u < 0xC0 {
        return None;
    }
    if (0x300..=0x36F).contains(&u) {
        return Some("");
    }
    Some(match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'ǎ' | 'ǟ' | 'ǡ' | 'ǻ' | 'ȁ' | 'ȃ' | 'ȧ' => "a",
        'æ' | 'ǣ' | 'ǽ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'ȅ' | 'ȇ' | 'ȩ' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' | 'ǧ' | 'ǵ' => "g",
        'ĥ' | 'ħ' | 'ȟ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'ǐ' | 'ȉ' | 'ȋ' => "i",
        'ĳ' => "ij",
        'ĵ' | 'ǰ' => "j",
        'ķ' | 'ĸ' | 'ǩ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŉ' | 'ŋ' | 'ǹ' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ǒ' | 'ǫ' | 'ǭ' | 'ǿ' | 'ȍ' | 'ȏ' | 'ȫ' | 'ȭ' | 'ȯ' | 'ȱ' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' | 'ȑ' | 'ȓ' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' | 'ſ' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
        'þ' => "th",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ǔ' | 'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' | 'ȕ' | 'ȗ' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' | 'ƶ' => "z",
        _ => return None,
    })
}

#[cfg(test)]
mod fold_tests {
    use super::*;
    #[test]
    fn folds_latin_and_combining() {
        assert_eq!(lowercase("Café"), "cafe");
        assert_eq!(lowercase("STRASSE Straße"), "strasse strasse");
        assert_eq!(lowercase("Œuvre"), "oeuvre");
        // NFD: e + U+0301
        assert_eq!(lowercase("cafe\u{301}"), "cafe");
        // かなの濁点はそのまま
        assert_eq!(lowercase("ガギグ"), "ガギグ");
        assert_eq!(lowercase_nofold("Café"), "café");
    }
}
