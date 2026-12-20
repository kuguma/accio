//! USN ジャーナルのイベントを索引へ適用する。
//!
//! CLOSE ビットの立ったレコードだけを処理する（理由ビットはクローズまで累積するため、
//! 1 回のクローズで作成・リネーム・データ変更をまとめて反映できる）。
//! サイズ・日付は FSCTL_GET_NTFS_FILE_RECORD で該当 MFT レコードだけを読む（ファイルは開かない →
//! クラウドプレースホルダーのハイドレーションを誘発しない）。

use crate::volume::{VolumeIndex, ATTR_DIRECTORY, NONE};
use accio_ntfs::usn::reason;
use accio_ntfs::{MftEntry, RecordSource, UsnEvent};
use parking_lot::RwLock;

const RECNO_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// 索引ジャーナルの 1 件（Everything 1.5 の Index Journal 相当）。
#[derive(Debug, Clone)]
pub struct Change {
    /// 1 FOLDER_CREATE 2 FOLDER_DELETE 3 FOLDER_RENAME 4 FOLDER_MOVE 5 FOLDER_MODIFY 6 FILE_CREATE 7 FILE_DELETE 8 FILE_RENAME 9 FILE_MOVE 10 FILE_MODIFY
    pub kind: u8,
    /// 変更前の親パスと名前
    pub old_path: String,
    pub old_name: String,
    /// リネーム/移動後の親パスと名前
    pub new_path: String,
    pub new_name: String,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub atime: i64,
    pub attrs: u32,
}

pub const CH_FOLDER_CREATE: u8 = 1;
pub const CH_FOLDER_DELETE: u8 = 2;
pub const CH_FOLDER_RENAME: u8 = 3;
pub const CH_FOLDER_MOVE: u8 = 4;
pub const CH_FOLDER_MODIFY: u8 = 5;
pub const CH_FILE_CREATE: u8 = 6;
pub const CH_FILE_DELETE: u8 = 7;
pub const CH_FILE_RENAME: u8 = 8;
pub const CH_FILE_MOVE: u8 = 9;
pub const CH_FILE_MODIFY: u8 = 10;

fn change_of(v: &VolumeIndex, i: u32, kind_file: u8, kind_dir: u8) -> Change {
    let is_dir = v.is_dir(i);
    Change {
        kind: if is_dir { kind_dir } else { kind_file },
        old_path: v.parent_path(i),
        old_name: v.name(i).to_string(),
        new_path: String::new(),
        new_name: String::new(),
        size: if is_dir { u64::MAX } else { v.size[i as usize] },
        mtime: v.mtime(i),
        ctime: v.ctime(i),
        atime: v.atime(i),
        attrs: v.attrs[i as usize],
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ApplyStats {
    pub created: u32,
    pub deleted: u32,
    pub renamed: u32,
    pub updated: u32,
    pub ignored: u32,
    /// MFT レコードの再読み取りに失敗した回数（サイズ・日付が欠ける）
    pub record_miss: u32,
}

fn name_eq_ci(v: &VolumeIndex, i: u32, name: &str) -> bool {
    // The search key folds accents; filesystem identity must not.
    let original = v.name(i);
    original.eq_ignore_ascii_case(name) || (!original.is_ascii() && original.to_lowercase() == name.to_lowercase())
}

/// MFT 世代が変わったら旧世代の全リンクを退役させる。遅れて届いた
/// CLOSE で古い世代に戻さないよう、現在の MFT または巡回する連番で確認する。
fn retire_previous(v: &mut VolumeIndex, frn: u64, verified: bool, mut deleted: impl FnMut(&VolumeIndex, u32)) -> bool {
    let recno = frn & RECNO_MASK;
    let Some(first) = v.entry_by_recno(recno) else { return true };
    if v.frn(first) == frn { return true; }
    let seq = (frn >> 48) as u16;
    if first == 0 || (!verified && seq.wrapping_sub(v.seq[first as usize]) >= 0x8000) {
        return false;
    }
    for id in v.entries_by_recno(recno) {
        deleted(v, id);
        v.adjust_ancestors(id, -(v.size[id as usize] as i64));
        v.mark_deleted(id);
    }
    true
}

/// `frn` の親ディレクトリエントリを得る。索引になければ MFT から辿って作る（深さ上限あり）。
fn ensure_dir(v: &mut VolumeIndex, j: &dyn RecordSource, frn: u64, depth: u32) -> Option<u32> {
    if frn & RECNO_MASK == 5 {
        return Some(0);
    }
    if let Some(id) = v.entry_by_recno(frn & RECNO_MASK) {
        if v.frn(id) == frn && v.is_dir(id) {
            return Some(id);
        }
    }
    if depth > 64 {
        return None;
    }
    let rec = j.read_file_record(frn)?;
    if !rec.is_dir || !retire_previous(v, frn, true, |_, _| {}) {
        return None;
    }
    let n = rec.names.first()?;
    let pfrn = n.parent | ((n.parent_seq as u64) << 48);
    let parent = ensure_dir(v, j, pfrn, depth + 1)?;
    let id = v.push_raw(&n.name, parent, rec.attrs | ATTR_DIRECTORY, 0, rec.mtime, rec.ctime, frn);
    v.set_atime(id, rec.atime);
    Some(id)
}

fn update_metadata(v: &mut VolumeIndex, id: u32, rec: &MftEntry) -> bool {
    let i = id as usize;
    let size = if rec.is_dir { v.size[i] } else { rec.size.unwrap_or(v.size[i]) };
    let attrs = rec.attrs | (v.attrs[i] & ATTR_DIRECTORY);
    let delta = size as i64 - v.size[i] as i64;
    if delta == 0 && v.attrs[i] == attrs && v.mtime_s[i] == crate::volume::filetime_to_secs(rec.mtime) {
        return false;
    }
    v.adjust_ancestors(id, delta);
    v.size[i] = size;
    v.attrs[i] = attrs;
    v.set_mtime(id, rec.mtime);
    true
}

// A HARD_LINK_CHANGE may name a surviving link, not the link that changed.
// Only a complete NTFS base record is authoritative. ReFS exposes a single
// path (synthetic FRNs have sequence zero); NTFS extensions can hold names.
fn complete_links(rec: &MftEntry, frn: u64) -> bool {
    rec.seq != 0 && rec.seq == (frn >> 48) as u16 && rec.record == frn & RECNO_MASK
        && !rec.is_dir && rec.base_record == 0 && !rec.has_attr_list && !rec.names.is_empty()
}

fn linked(v: &VolumeIndex, id: u32, rec: &MftEntry) -> bool {
    let parent = v.parent[id as usize];
    parent != NONE && rec.names.iter().any(|n| {
        v.frn(parent) == n.parent | ((n.parent_seq as u64) << 48) && v.name(id) == n.name
    })
}

fn sync_links(v: &mut VolumeIndex, j: &dyn RecordSource, frn: u64, rec: &MftEntry,
              st: &mut ApplyStats, sink: &mut dyn FnMut(Change)) {
    let mut remove = |v: &VolumeIndex, id: u32| {
        sink(change_of(v, id, CH_FILE_DELETE, CH_FOLDER_DELETE));
        st.deleted += 1;
    };
    if !retire_previous(v, frn, true, &mut remove) { return; }
    let recno = frn & RECNO_MASK;
    for id in v.entries_by_recno(recno) {
        if !linked(v, id, rec) {
            remove(v, id);
            v.adjust_ancestors(id, -(v.size[id as usize] as i64));
            v.mark_deleted(id);
        }
    }
    for n in &rec.names {
        let parent_frn = n.parent | ((n.parent_seq as u64) << 48);
        let Some(parent) = ensure_dir(v, j, parent_frn, 0) else { continue };
        let existing = v.entries_by_recno(recno).into_iter().find(|&id| {
            v.parent[id as usize] == parent && v.name(id) == n.name
        });
        if let Some(id) = existing {
            if update_metadata(v, id, rec) {
                sink(change_of(v, id, CH_FILE_MODIFY, CH_FOLDER_MODIFY));
                st.updated += 1;
            }
        } else {
            let size = rec.size.unwrap_or(0);
            let id = v.push_raw(&n.name, parent, rec.attrs, size, rec.mtime, rec.ctime, frn);
            v.set_atime(id, rec.atime);
            v.adjust_ancestors(id, size as i64);
            sink(change_of(v, id, CH_FILE_CREATE, CH_FOLDER_CREATE));
            st.created += 1;
        }
    }
}

/// 同一 FRN・同名のエントリを探す。先頭エントリが別名（ハードリンク）なら全走査する。
fn find_entry(v: &VolumeIndex, frn: u64, parent: u64, name: &str, allow_move: bool) -> Option<u32> {
    let first = v.entry_by_recno(frn & RECNO_MASK)?;
    if v.frn(first) != frn {
        return None;
    }
    let same_parent = |id: u32| {
        let p = v.parent[id as usize];
        p != NONE && v.frn(p) & RECNO_MASK == parent & RECNO_MASK
    };
    if v.name(first) == name && same_parent(first) {
        return Some(first);
    }
    let ids = v.entries_by_recno(frn & RECNO_MASK);
    let matching = |&i: &u32| v.frn(i) == frn && name_eq_ci(v, i, name);
    ids.iter().copied().find(|&id| same_parent(id) && v.name(id) == name)
        .or_else(|| ids.iter().copied().filter(matching).find(|&id| same_parent(id)))
        .or_else(|| if allow_move { ids.into_iter().find(matching) } else { None })
}

pub fn apply(vol: &RwLock<VolumeIndex>, j: &dyn RecordSource, events: &[UsnEvent]) -> ApplyStats {
    apply_with_journal(vol, j, events, &mut |_| {})
}

/// `apply` に加えて、反映した変更を `sink` へ流す（索引ジャーナル用）。
pub fn apply_with_journal(vol: &RwLock<VolumeIndex>, j: &dyn RecordSource, events: &[UsnEvent], sink: &mut dyn FnMut(Change)) -> ApplyStats {
    let mut st = ApplyStats::default();
    if events.is_empty() {
        return st;
    }
    let mut v = vol.write();
    for e in events {
        if e.reason & reason::CLOSE == 0 {
            st.ignored += 1;
            continue;
        }
        let r = e.reason;
        if r & reason::HARD_LINK_CHANGE != 0 {
            if let Some(rec) = j.read_file_record(e.frn).filter(|rec| complete_links(rec, e.frn)) {
                sync_links(&mut v, j, e.frn, &rec, &mut st, sink);
                continue;
            }
        }
        if r & reason::FILE_DELETE != 0 {
            // 削除: 名前一致のエントリを消す。見つからなければ無視。
            let target = find_entry(&v, e.frn, e.parent_frn, &e.name, false).or_else(|| {
                // リネーム→削除が畳まれた場合でも、別のリンクを推測で消さない。
                let ids = v.entries_by_recno(e.frn & RECNO_MASK);
                (ids.len() == 1 && v.frn(ids[0]) == e.frn).then(|| ids[0])
            });
            if let Some(i) = target {
                sink(change_of(&v, i, CH_FILE_DELETE, CH_FOLDER_DELETE));
                let sz = v.size[i as usize] as i64;
                v.adjust_ancestors(i, -sz);
                v.mark_deleted(i);
                st.deleted += 1;
            } else {
                st.ignored += 1;
            }
            continue;
        }

        let multiple = v.multi.get(&(e.frn as u32)).is_some_and(|ids| !ids.is_empty());
        let allow_move = !multiple && r & (reason::HARD_LINK_CHANGE | reason::FILE_CREATE) == 0;
        let mut existing = find_entry(&v, e.frn, e.parent_frn, &e.name, allow_move);
        if existing.is_none() && r & (reason::RENAME_NEW_NAME | reason::HARD_LINK_CHANGE) == reason::RENAME_NEW_NAME {
            existing = v.entry_by_recno(e.frn & RECNO_MASK).filter(|&i| v.frn(i) == e.frn);
            if existing.is_some() && multiple {
                // When one link is renamed, identify the missing name. A
                // later change may already have superseded this USN record.
                if let Some(rec) = j.read_file_record(e.frn).filter(|rec| complete_links(rec, e.frn)) {
                    if !rec.names.iter().any(|n| n.name == e.name && n.parent | ((n.parent_seq as u64) << 48) == e.parent_frn) {
                        st.ignored += 1;
                        continue;
                    }
                    existing = v.entries_by_recno(e.frn & RECNO_MASK).into_iter().find(|&id| !linked(&v, id, &rec));
                }
            }
        }

        if let Some(i) = existing {
            // 既存エントリ: 親の移動 / データ・属性更新
            let parent = match ensure_dir(&mut v, j, e.parent_frn, 0) {
                Some(p) => p,
                None => {
                    st.ignored += 1;
                    continue;
                }
            };
            let moved = v.parent[i as usize] != parent;
            let renamed = r & reason::RENAME_NEW_NAME != 0 && v.name(i) != e.name;
            if moved || renamed {
                let mut c = change_of(&v, i, if moved { CH_FILE_MOVE } else { CH_FILE_RENAME }, if moved { CH_FOLDER_MOVE } else { CH_FOLDER_RENAME });
                if renamed { v.rename(i, &e.name); }
                if moved {
                    let size = v.size[i as usize] as i64;
                    v.adjust_ancestors(i, -size);
                    v.parent[i as usize] = parent;
                    if v.is_dir(i) { v.dir_epoch += 1; }
                    v.adjust_ancestors(i, size);
                }
                c.new_path = v.parent_path(i);
                c.new_name = v.name(i).to_string();
                sink(c);
                st.renamed += 1;
            }
            if r & (reason::DATA_OVERWRITE | reason::DATA_EXTEND | reason::DATA_TRUNCATION | reason::BASIC_INFO_CHANGE) != 0 {
                if let Some(rec) = j.read_file_record(e.frn) {
                    update_metadata(&mut v, i, &rec);
                } else {
                    st.record_miss += 1;
                }
                sink(change_of(&v, i, CH_FILE_MODIFY, CH_FOLDER_MODIFY));
                st.updated += 1;
            }
            continue;
        }

        // 新規（作成、またはハードリンクの新しい名前）
        if e.parent_frn & RECNO_MASK == 11 && e.name.starts_with('$') {
            st.ignored += 1;
            continue;
        }
        let parent = match ensure_dir(&mut v, j, e.parent_frn, 0) {
            Some(p) => p,
            None => {
                st.ignored += 1;
                continue;
            }
        };
        let rec = j.read_file_record(e.frn);
        if rec.is_none() {
            st.record_miss += 1;
        }
        let (attrs, size, mtime, ctime, atime) = match &rec {
            Some(rec) => (rec.attrs, rec.size.unwrap_or(0), rec.mtime, rec.ctime, rec.atime),
            None => (e.attrs, 0, 0, 0, 0),
        };
        if rec.is_none() && e.attrs == 0 {
            st.ignored += 1;
            continue;
        }
        if !retire_previous(&mut v, e.frn, rec.is_some(), |v, id| {
            sink(change_of(v, id, CH_FILE_DELETE, CH_FOLDER_DELETE));
            st.deleted += 1;
        }) {
            st.ignored += 1;
            continue;
        }
        let is_dir = attrs & ATTR_DIRECTORY != 0 || e.attrs & ATTR_DIRECTORY != 0;
        let attrs = if is_dir { attrs | ATTR_DIRECTORY } else { attrs };
        let id = v.push_raw(&e.name, parent, attrs, if is_dir { 0 } else { size }, mtime, ctime, e.frn);
        v.set_atime(id, atime);
        if !is_dir {
            v.adjust_ancestors(id, size as i64);
        }
        sink(change_of(&v, id, CH_FILE_CREATE, CH_FOLDER_CREATE));
        st.created += 1;
    }
    st
}
