// SPDX-License-Identifier: AGPL-3.0-only
//! Compact in-memory local filename index with compressed binary snapshots.
//!
//! Inspired by Voidtools Everything and `FSearch`: instead of storing repeated
//! full URIs, parent paths and an FTS5 trigram index in SQLite for millions of
//! local files, each local root (`file:///...`) is stored as two flat, sorted
//! arenas (`folders` and `files`) where every item keeps only its own name, a
//! `u32` parent folder index, size, modification time and flags. Full paths
//! and URIs are reconstructed on demand only for matching hits.
//!
//! The private snapshot combines a compressed base and transactional directory
//! segments. Legacy single-stream snapshots are readable until the next write.

mod segments;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

use crc32fast::Hasher as Crc32;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;

use super::error::{check_cancelled, SearchError};
use super::pattern::{is_wildcard, wildcard_matches, word_in_name};
use super::query::{LocalSearchPage, SearchHit};
use super::root::{HiddenItems, IndexRoot};
use super::rules::IndexRules;
use super::scan::ListedItem;
use super::text::{
    display_path, fold, is_at_or_below, is_same_folder, local_path, parent_uri, truncate_chars,
};
use crate::entry::EntryKind;
use crate::location::{file_uri, normalise};
use crate::private_storage::{private_directory, private_file, PrivateFileOptions};

/// Filename of the compressed binary snapshot inside the cache directory.
pub(super) const SNAPSHOT_FILE: &str = "search-index.oxdb";

/// Magic header for version 1 of the compact snapshot format.
const MAGIC: [u8; 8] = *b"OXDB\x01\0\0\0";

/// Sentinel `parent` index for items directly below a root.
const NO_PARENT: u32 = u32::MAX;

/// Maximum folder nesting depth followed while reconstructing a path.
const MAX_CHAIN_DEPTH: usize = 256;

/// Longest stored name, in characters (matches `scan.rs`).
const MAX_NAME_CHARS: usize = 4096;

/// How often a search checks `cancellable`, in scanned rows.
const CANCEL_CHECK_INTERVAL: usize = 4096;

/// Maximum decompressed snapshot payload accepted on load (2 GiB safety cap).
const MAX_SNAPSHOT_ENTRIES: usize = 50_000_000;

/// Bit flags packed into [`CompactRow::flags`].
const FLAG_HIDDEN: u8 = 1 << 0;
const FLAG_HAS_SIZE: u8 = 1 << 1;
/// Implicit placeholder folder created when a child arrives without its
/// parent folder having been listed; used only for path reconstruction and
/// excluded from search hits and entry counts.
const FLAG_IMPLICIT: u8 = 1 << 2;
const KIND_SHIFT: u8 = 3;
const KIND_MASK: u8 = 0b111 << KIND_SHIFT;

/// Whether `uri` is a local filesystem root handled by [`CompactStore`].
pub(super) fn is_local_root(uri: &str) -> bool {
    uri.starts_with("file:///")
}

/// File identity used to detect snapshots written by another process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileRevision {
    device: u64,
    inode: u64,
    length: u64,
    seconds: i64,
    nanos: i64,
}

impl From<&Metadata> for FileRevision {
    fn from(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            length: meta.len(),
            seconds: meta.mtime(),
            nanos: meta.mtime_nsec(),
        }
    }
}

/// One packed folder or file record inside a [`NameTable`].
#[derive(Debug, Clone, Copy)]
struct CompactRow {
    name_end: u32,
    folded_end: u32,
    parent: u32,
    flags: u8,
    size: u64,
    modified: u64,
}

impl CompactRow {
    fn is_hidden(self) -> bool {
        self.flags & FLAG_HIDDEN != 0
    }

    fn is_implicit(self) -> bool {
        self.flags & FLAG_IMPLICIT != 0
    }

    fn size_opt(self) -> Option<u64> {
        (self.flags & FLAG_HAS_SIZE != 0).then_some(self.size)
    }

    fn modified_opt(self) -> Option<u64> {
        (self.modified > 0).then_some(self.modified)
    }

    fn kind(self) -> EntryKind {
        match (self.flags & KIND_MASK) >> KIND_SHIFT {
            1 => EntryKind::Directory,
            2 => EntryKind::File,
            3 => EntryKind::Symlink,
            4 => EntryKind::Special,
            5 => EntryKind::Mountable,
            6 => EntryKind::Shortcut,
            _ => EntryKind::Unknown,
        }
    }
}

fn encode_flags(hidden: bool, has_size: bool, implicit: bool, kind: EntryKind) -> u8 {
    let kind_bits: u8 = match kind {
        EntryKind::Directory => 1,
        EntryKind::File => 2,
        EntryKind::Symlink => 3,
        EntryKind::Special => 4,
        EntryKind::Mountable => 5,
        EntryKind::Shortcut => 6,
        EntryKind::Unknown => 0,
    };
    let mut flags = (kind_bits << KIND_SHIFT) & KIND_MASK;
    if hidden {
        flags |= FLAG_HIDDEN;
    }
    if has_size {
        flags |= FLAG_HAS_SIZE;
    }
    if implicit {
        flags |= FLAG_IMPLICIT;
    }
    flags
}

/// Contiguous arena of names and folded names with fixed-size row metadata.
#[derive(Debug, Default, Clone)]
struct NameTable {
    by_parent: OnceLock<Vec<u32>>,
    names: String,
    folded: String,
    rows: Vec<CompactRow>,
}

impl NameTable {
    fn len(&self) -> usize {
        self.rows.len()
    }

    fn name(&self, index: usize) -> &str {
        let start = index
            .checked_sub(1)
            .map_or(0, |prev| self.rows[prev].name_end as usize);
        &self.names[start..self.rows[index].name_end as usize]
    }

    fn folded(&self, index: usize) -> &str {
        let start = index
            .checked_sub(1)
            .map_or(0, |prev| self.rows[prev].folded_end as usize);
        &self.folded[start..self.rows[index].folded_end as usize]
    }

    /// Only polling needs this secondary order. Keep four bytes per row,
    /// built once on the immutable table, and leave search order untouched.
    fn children(&self, parent: u32) -> impl Iterator<Item = usize> + '_ {
        let order = self.by_parent.get_or_init(|| {
            let mut ids: Vec<_> = (0..u32::try_from(self.len()).expect("bounded compact table")).collect();
            ids.sort_unstable_by_key(|&i| self.rows[i as usize].parent);
            ids
        });
        let first = order.partition_point(|&i| self.rows[i as usize].parent < parent);
        order[first..]
            .iter()
            .map(|&i| i as usize)
            .take_while(move |&i| self.rows[i].parent == parent)
    }

    fn push(
        &mut self,
        name: &str,
        parent: u32,
        flags: u8,
        size: u64,
        modified: u64,
    ) -> Result<u32, SearchError> {
        let index = u32::try_from(self.rows.len()).map_err(|_| SearchError::EntryLimit)?;
        self.names.push_str(name);
        push_folded(&mut self.folded, name);
        let name_end = u32::try_from(self.names.len()).map_err(|_| SearchError::EntryLimit)?;
        let folded_end = u32::try_from(self.folded.len()).map_err(|_| SearchError::EntryLimit)?;
        self.rows.push(CompactRow {
            name_end,
            folded_end,
            parent,
            flags,
            size,
            modified,
        });
        Ok(index)
    }

    fn visible_count(&self) -> u64 {
        self.rows.iter().filter(|row| !row.is_implicit()).count() as u64
    }
}

/// Appends the folded form of `text` into `target`, avoiding an intermediate
/// `String` allocation for the common ASCII case.
fn push_folded(target: &mut String, text: &str) {
    if text.is_ascii() {
        let start = target.len();
        target.push_str(text);
        target[start..].make_ascii_lowercase();
    } else {
        target.push_str(&fold(text));
    }
}

/// One local root stored in compact Everything-style arenas.
#[derive(Debug, Clone)]
struct CompactRoot {
    folder_order: OnceLock<Vec<usize>>,
    uri: String,
    root_path: PathBuf,
    generation: String,
    seen: u64,
    folders: NameTable,
    files: NameTable,
}

impl CompactRoot {
    fn empty(uri: &str, generation: &str, seen: u64) -> Self {
        let root_path = local_path(uri).unwrap_or_else(|| PathBuf::from("/"));
        Self {
            uri: uri.to_owned(),
            root_path,
            folder_order: OnceLock::new(),
            generation: generation.to_owned(),
            seen,
            folders: NameTable::default(),
            files: NameTable::default(),
        }
    }

    fn entry_count(&self) -> u64 {
        self.folders.visible_count() + self.files.visible_count()
    }

    /// Reconstructs the filesystem path of folder `index`.
    fn folder_path(&self, mut index: usize) -> Option<PathBuf> {
        let mut parts: Vec<&str> = Vec::new();
        for _ in 0..MAX_CHAIN_DEPTH {
            if index >= self.folders.len() {
                return None;
            }
            parts.push(self.folders.name(index));
            let parent = self.folders.rows[index].parent;
            if parent == NO_PARENT {
                let mut path = self.root_path.clone();
                for part in parts.into_iter().rev() {
                    path.push(part);
                }
                return Some(path);
            }
            index = parent as usize;
        }
        None
    }

    /// Reconstructs the canonical `file:///` URI of folder `index`.
    fn folder_uri(&self, index: usize) -> Option<String> {
        let path = self.folder_path(index)?;
        Some(file_uri(&path))
    }

    /// Reconstructs the canonical `file:///` URI of an entry with `name` in `parent`.
    fn entry_uris(&self, name: &str, parent: u32) -> Option<(String, String)> {
        if parent == NO_PARENT {
            let path = self.root_path.join(name);
            return Some((file_uri(&path), self.uri.clone()));
        }
        let parent_path = self.folder_path(parent as usize)?;
        let parent_uri = file_uri(&parent_path);
        let uri = file_uri(&parent_path.join(name));
        Some((uri, parent_uri))
    }

    /// Computes a bitmap of which folders fall inside `scope` (excluding any
    /// `nested_mounts`), plus whether the root itself is inside `scope`.
    fn scope_mask(&self, scope: &str, nested_mounts: &[String]) -> (bool, Vec<bool>) {
        let root_in_scope =
            is_at_or_below(&self.uri, scope) && !nested_mounts.iter().any(|m| is_at_or_below(&self.uri, m));
        let count = self.folders.len();
        // 0 = unknown, 1 = excluded, 2 = included
        let mut state = vec![0u8; count];
        let mut mask = vec![false; count];
        for (index, slot) in mask.iter_mut().enumerate() {
            *slot = self.eval_folder_scope(index, scope, nested_mounts, root_in_scope, &mut state);
        }
        (root_in_scope, mask)
    }

    fn eval_folder_scope(
        &self,
        index: usize,
        scope: &str,
        nested_mounts: &[String],
        root_in_scope: bool,
        state: &mut [u8],
    ) -> bool {
        if state[index] != 0 {
            return state[index] == 2;
        }
        // Guard against cycles by tentatively marking excluded.
        state[index] = 1;
        let parent = self.folders.rows[index].parent;
        let parent_allowed = if parent == NO_PARENT {
            root_in_scope
        } else {
            self.eval_folder_scope(parent as usize, scope, nested_mounts, root_in_scope, state)
        };
        let allowed = if parent_allowed {
            if nested_mounts.is_empty() {
                true
            } else if let Some(uri) = self.folder_uri(index) {
                !nested_mounts.iter().any(|m| is_at_or_below(&uri, m))
            } else {
                false
            }
        } else if let Some(uri) = self.folder_uri(index) {
            is_at_or_below(&uri, scope) && !nested_mounts.iter().any(|m| is_at_or_below(&uri, m))
        } else {
            false
        };
        state[index] = if allowed { 2 } else { 1 };
        allowed
    }

    /// A polling pass may report the same directory many times. Compare the
    /// persisted fields directly, without rebuilding or sorting the whole root.
    /// Only reconstruct URIs for direct children. An unknown parent, implicit
    /// child, or ambiguous name falls back to the normal replacement path.
    fn matches_listing(&self, folder: &str, children: &BTreeMap<String, &ListedItem>) -> bool {
        let Some(path) = local_path(folder) else {
            return false;
        };
        let parent = if is_same_folder(folder, &self.uri) {
            NO_PARENT
        } else {
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                return false;
            };
            let Some(index) = (0..self.folders.len())
                .find(|&i| self.folders.name(i) == name && self.folder_path(i).as_ref() == Some(&path))
            else {
                return false;
            };
            let Ok(id) = u32::try_from(index) else {
                return false;
            };
            id
        };
        let mut matched = 0;
        for (table, directory) in [(&self.folders, true), (&self.files, false)] {
            for index in table.children(parent) {
                let row = &table.rows[index];
                let name = table.name(index);
                let Some(item) = children.get(&file_uri(&path.join(name))) else {
                    return false;
                };
                if item.is_dir != directory
                    || item.name != name
                    || row.flags
                        != encode_flags(
                            item.is_hidden,
                            !directory && item.size.is_some(),
                            false,
                            item.kind,
                        )
                    || (!directory && row.size != item.size.unwrap_or_default())
                    || row.modified != item.modified.unwrap_or_default()
                {
                    return false;
                }
                matched += 1;
            }
        }
        matched == children.len()
    }
}

/// Mutable builder used during a scan (`StagingRoot`) and during live folder
/// updates to construct a sorted [`CompactRoot`] without storing full URIs for
/// files.
#[derive(Debug, Clone)]
struct RootBuilder {
    uri: String,
    root_path: PathBuf,
    generation: String,
    seen: u64,
    /// Maps canonical folder URI -> index in `folders`.
    folder_ids: HashMap<String, u32>,
    folders: Vec<StagedRow>,
    /// Deduplicates direct files by `(parent_idx, name)` -> index in `files`.
    file_ids: HashMap<(u32, String), usize>,
    files: Vec<StagedRow>,
}

#[derive(Debug, Clone)]
struct StagedRow {
    name: String,
    parent: u32,
    flags: u8,
    size: u64,
    modified: u64,
    deleted: bool,
}

impl RootBuilder {
    fn new(uri: &str, generation: &str, seen: u64) -> Self {
        let root_path = local_path(uri).unwrap_or_else(|| PathBuf::from("/"));
        Self {
            uri: uri.to_owned(),
            root_path,
            generation: generation.to_owned(),
            seen,
            folder_ids: HashMap::new(),
            folders: Vec::new(),
            file_ids: HashMap::new(),
            files: Vec::new(),
        }
    }

    fn from_compact(compact: &CompactRoot, generation: &str, seen: u64) -> Self {
        let mut builder = Self {
            uri: compact.uri.clone(),
            root_path: compact.root_path.clone(),
            generation: generation.to_owned(),
            seen,
            folder_ids: HashMap::with_capacity(compact.folders.len()),
            folders: Vec::with_capacity(compact.folders.len()),
            file_ids: HashMap::with_capacity(compact.files.len()),
            files: Vec::with_capacity(compact.files.len()),
        };
        for index in 0..compact.folders.len() {
            let row = compact.folders.rows[index];
            let name = compact.folders.name(index).to_owned();
            if let Some(uri) = compact.folder_uri(index) {
                if let Ok(idx) = u32::try_from(index) {
                    builder.folder_ids.insert(uri, idx);
                }
            }
            builder.folders.push(StagedRow {
                name,
                parent: row.parent,
                flags: row.flags,
                size: row.size,
                modified: row.modified,
                deleted: false,
            });
        }
        for index in 0..compact.files.len() {
            let row = compact.files.rows[index];
            let name = compact.files.name(index).to_owned();
            builder.file_ids.insert((row.parent, name.clone()), index);
            builder.files.push(StagedRow {
                name,
                parent: row.parent,
                flags: row.flags,
                size: row.size,
                modified: row.modified,
                deleted: false,
            });
        }
        builder
    }

    /// Ensures every ancestor folder between `self.uri` and `folder_uri` exists
    /// in `self.folders`, creating implicit placeholders if needed.
    fn ensure_folder(&mut self, folder_uri: &str) -> Result<u32, SearchError> {
        if is_same_folder(folder_uri, &self.uri) {
            return Ok(NO_PARENT);
        }
        if let Some(&id) = self.folder_ids.get(folder_uri) {
            return Ok(id);
        }
        let parent = parent_uri(folder_uri);
        let parent_id = if is_same_folder(&parent, folder_uri) || !is_at_or_below(&parent, &self.uri) {
            NO_PARENT
        } else {
            self.ensure_folder(&parent)?
        };
        let name = local_path(folder_uri)
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let name = truncate_chars(&name, MAX_NAME_CHARS).to_owned();
        let id = u32::try_from(self.folders.len()).map_err(|_| SearchError::EntryLimit)?;
        self.folders.push(StagedRow {
            name,
            parent: parent_id,
            flags: encode_flags(false, false, true, EntryKind::Directory),
            size: 0,
            modified: 0,
            deleted: false,
        });
        self.folder_ids.insert(folder_uri.to_owned(), id);
        Ok(id)
    }

    fn upsert_item(&mut self, uri: &str, parent: &str, item: &ListedItem) -> Result<(), SearchError> {
        let parent_id = self.ensure_folder(parent)?;
        let name = truncate_chars(&item.name, MAX_NAME_CHARS).to_owned();
        let modified = item.modified.unwrap_or_default();
        if item.is_dir {
            let flags = encode_flags(item.is_hidden, false, false, item.kind);
            if let Some(&existing) = self.folder_ids.get(uri) {
                let row = &mut self.folders[existing as usize];
                row.name = name;
                row.parent = parent_id;
                row.flags = flags;
                row.size = 0;
                row.modified = modified;
                row.deleted = false;
            } else {
                let id = u32::try_from(self.folders.len()).map_err(|_| SearchError::EntryLimit)?;
                self.folders.push(StagedRow {
                    name,
                    parent: parent_id,
                    flags,
                    size: 0,
                    modified,
                    deleted: false,
                });
                self.folder_ids.insert(uri.to_owned(), id);
            }
        } else {
            let (has_size, size) = match item.size {
                Some(s) => (true, s),
                None => (false, 0),
            };
            let flags = encode_flags(item.is_hidden, has_size, false, item.kind);
            let key = (parent_id, name.clone());
            if let Some(&existing) = self.file_ids.get(&key) {
                let row = &mut self.files[existing];
                row.flags = flags;
                row.size = size;
                row.modified = modified;
                row.deleted = false;
            } else {
                let idx = self.files.len();
                self.files.push(StagedRow {
                    name,
                    parent: parent_id,
                    flags,
                    size,
                    modified,
                    deleted: false,
                });
                self.file_ids.insert(key, idx);
            }
        }
        Ok(())
    }

    fn ingest_items(&mut self, items: &[ListedItem]) -> Result<usize, SearchError> {
        let mut count = 0usize;
        for item in items.iter().filter(|item| item.is_indexable()) {
            let uri = normalise(&item.uri)?;
            if uri == self.uri || !is_at_or_below(&uri, &self.uri) {
                continue;
            }
            let parent = parent_uri(&uri);
            self.upsert_item(&uri, &parent, item)?;
            count += 1;
        }
        self.seen = unix_now_secs();
        Ok(count)
    }

    fn visible_count(&self) -> u64 {
        let folders = self
            .folders
            .iter()
            .filter(|r| !r.deleted && (r.flags & FLAG_IMPLICIT == 0))
            .count() as u64;
        let files = self.files.iter().filter(|r| !r.deleted).count() as u64;
        folders + files
    }

    /// Replaces the direct children of `folder_uri`, pruning removed folder
    /// subtrees and returning newly added folder URIs.
    fn replace_folder(
        &mut self,
        folder_uri: &str,
        children: &BTreeMap<String, &ListedItem>,
    ) -> Result<Vec<String>, SearchError> {
        let target_parent = self.ensure_folder(folder_uri)?;
        let mut cached_folders: HashMap<String, u32> = HashMap::new();
        for (uri, &id) in &self.folder_ids {
            let row = &self.folders[id as usize];
            if !row.deleted && row.parent == target_parent && (row.flags & FLAG_IMPLICIT == 0) {
                cached_folders.insert(uri.clone(), id);
            }
        }
        // Mark removed or type-changed folders (and all their descendants) deleted.
        let mut removed_folder_ids: HashSet<u32> = HashSet::new();
        for (uri, &id) in &cached_folders {
            let still_folder = children.get(uri).is_some_and(|item| item.is_dir);
            if !still_folder {
                removed_folder_ids.insert(id);
            }
        }
        if !removed_folder_ids.is_empty() {
            // Propagate deletion to all descendants.
            loop {
                let mut added = false;
                for (idx, row) in self.folders.iter().enumerate() {
                    let Ok(id) = u32::try_from(idx) else {
                        continue;
                    };
                    if !row.deleted
                        && !removed_folder_ids.contains(&id)
                        && removed_folder_ids.contains(&row.parent)
                    {
                        removed_folder_ids.insert(id);
                        added = true;
                    }
                }
                if !added {
                    break;
                }
            }
            for &id in &removed_folder_ids {
                self.folders[id as usize].deleted = true;
            }
            self.folder_ids.retain(|_, id| !removed_folder_ids.contains(id));
            for row in &mut self.files {
                if removed_folder_ids.contains(&row.parent) {
                    row.deleted = true;
                }
            }
        }
        // Mark direct files in `folder_uri` that are no longer files deleted.
        let child_file_names: HashSet<&str> = children
            .values()
            .filter(|item| !item.is_dir)
            .map(|item| truncate_chars(&item.name, MAX_NAME_CHARS))
            .collect();
        for row in &mut self.files {
            if !row.deleted && row.parent == target_parent && !child_file_names.contains(row.name.as_str()) {
                row.deleted = true;
            }
        }
        // Upsert current children.
        let mut new_folders = Vec::new();
        for (uri, item) in children {
            if item.is_dir && !cached_folders.contains_key(uri) {
                new_folders.push(uri.clone());
            }
            self.upsert_item(uri, folder_uri, item)?;
        }
        Ok(new_folders)
    }

    /// Merges another builder's non-deleted entries into `self` without pruning.
    fn merge_from(&mut self, other: &Self) -> Result<(), SearchError> {
        let compact = other.finalize()?;
        for index in 0..compact.folders.len() {
            let row = compact.folders.rows[index];
            if row.is_implicit() {
                continue;
            }
            if let Some(uri) = compact.folder_uri(index) {
                let parent = parent_uri(&uri);
                let item = ListedItem {
                    uri: uri.clone(),
                    name: compact.folders.name(index).to_owned(),
                    kind: row.kind(),
                    is_dir: true,
                    is_hidden: row.is_hidden(),
                    is_symlink: false,
                    is_virtual: false,
                    size: None,
                    modified: row.modified_opt(),
                    type_label: String::new(),
                };
                self.upsert_item(&uri, &parent, &item)?;
            }
        }
        for index in 0..compact.files.len() {
            let row = compact.files.rows[index];
            let name = compact.files.name(index);
            if let Some((uri, parent)) = compact.entry_uris(name, row.parent) {
                let item = ListedItem {
                    uri: uri.clone(),
                    name: name.to_owned(),
                    kind: row.kind(),
                    is_dir: false,
                    is_hidden: row.is_hidden(),
                    is_symlink: false,
                    is_virtual: false,
                    size: row.size_opt(),
                    modified: row.modified_opt(),
                    type_label: String::new(),
                };
                self.upsert_item(&uri, &parent, &item)?;
            }
        }
        Ok(())
    }

    /// Produces a sorted, packed [`CompactRoot`].
    fn finalize(&self) -> Result<CompactRoot, SearchError> {
        // Keep only non-deleted folders, sorted by (folded_name, name, old_index).
        let mut folder_order: Vec<(usize, String)> = self
            .folders
            .iter()
            .enumerate()
            .filter(|(_, row)| !row.deleted)
            .map(|(idx, row)| (idx, fold(&row.name)))
            .collect();
        folder_order.sort_unstable_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| self.folders[a.0].name.cmp(&self.folders[b.0].name))
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut old_to_new = vec![NO_PARENT; self.folders.len()];
        for (new_idx, &(old_idx, _)) in folder_order.iter().enumerate() {
            old_to_new[old_idx] = u32::try_from(new_idx).map_err(|_| SearchError::EntryLimit)?;
        }

        let mut folders = NameTable::default();
        for &(old_idx, _) in &folder_order {
            let row = &self.folders[old_idx];
            let new_parent = if row.parent == NO_PARENT {
                NO_PARENT
            } else {
                old_to_new.get(row.parent as usize).copied().unwrap_or(NO_PARENT)
            };
            folders.push(&row.name, new_parent, row.flags, row.size, row.modified)?;
        }

        // Keep only non-deleted files whose parent wasn't dropped, sorted by (folded_name, name).
        let mut file_order: Vec<(usize, u32, String)> = self
            .files
            .iter()
            .enumerate()
            .filter(|(_, row)| !row.deleted)
            .filter_map(|(idx, row)| {
                let new_parent = if row.parent == NO_PARENT {
                    NO_PARENT
                } else {
                    let mapped = old_to_new.get(row.parent as usize).copied()?;
                    if mapped == NO_PARENT {
                        return None;
                    }
                    mapped
                };
                Some((idx, new_parent, fold(&row.name)))
            })
            .collect();
        file_order.sort_unstable_by(|a, b| {
            a.2.cmp(&b.2)
                .then_with(|| self.files[a.0].name.cmp(&self.files[b.0].name))
                .then_with(|| a.1.cmp(&b.1))
        });

        let mut files = NameTable::default();
        for &(old_idx, new_parent, _) in &file_order {
            let row = &self.files[old_idx];
            files.push(&row.name, new_parent, row.flags, row.size, row.modified)?;
        }

        Ok(CompactRoot {
            folder_order: OnceLock::new(),
            uri: self.uri.clone(),
            root_path: self.root_path.clone(),
            generation: self.generation.clone(),
            seen: self.seen,
            folders,
            files,
        })
    }
}

/// Shared state protected by [`CompactStore::state`].
#[derive(Debug, Default)]
struct StoreState {
    revision: Option<FileRevision>,
    roots: BTreeMap<String, Arc<CompactRoot>>,
    staging: HashMap<String, RootBuilder>,
    /// Cached finalized views of uncommitted `staging` roots so repeated
    /// queries during an initial scan do not re-sort on every keystroke.
    staged_cache: HashMap<String, Arc<CompactRoot>>,
}

/// Current Unix timestamp in whole seconds.
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

/// Thread-safe, Everything-style in-memory index for local roots, backed by a
/// compressed binary snapshot file (`search-index.oxdb`).
#[derive(Debug)]
pub(super) struct CompactStore {
    directory: PathBuf,
    path: PathBuf,
    state: RwLock<StoreState>,
    /// Serializes snapshot compression and atomic rename without holding
    /// `state`'s write lock, so searches stay instant while snapshots save.
    save_lock: Mutex<()>,
}

impl CompactStore {
    /// Creates a store handle for `directory` and loads any existing snapshot.
    pub(super) fn open(directory: &Path) -> Self {
        let path = directory.join(SNAPSHOT_FILE);
        let store = Self {
            directory: directory.to_path_buf(),
            path,
            state: RwLock::new(StoreState::default()),
            save_lock: Mutex::new(()),
        };
        store.reload_if_changed();
        store
    }

    /// Starts a fresh staging buffer for a scan of `root`.
    pub(super) fn begin_scan(&self, root: &str, generation: &str) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.staged_cache.remove(root);
        state.staging.insert(
            root.to_owned(),
            RootBuilder::new(root, generation, unix_now_secs()),
        );
    }

    /// Appends a scanned batch of `items` to the staging buffer for `root`.
    pub(super) fn store_scanned(
        &self,
        root: &str,
        generation: &str,
        items: &[ListedItem],
    ) -> Result<(usize, u64), SearchError> {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.staged_cache.remove(root);
        let builder = state
            .staging
            .entry(root.to_owned())
            .or_insert_with(|| RootBuilder::new(root, generation, unix_now_secs()));
        if builder.generation != generation {
            *builder = RootBuilder::new(root, generation, unix_now_secs());
        }
        let stored = builder.ingest_items(items)?;
        let total = builder.visible_count();
        Ok((stored, total))
    }

    /// Finalizes a scan of `root`, swapping or merging it into the live index
    /// and persisting the compressed snapshot atomically without blocking
    /// concurrent searches.
    pub(super) fn finish_scan(
        &self,
        root: &str,
        generation: &str,
        complete: bool,
    ) -> Result<u64, SearchError> {
        self.reload_if_changed();
        let (count, snapshot) = {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            state.staged_cache.remove(root);
            let staged = state
                .staging
                .remove(root)
                .filter(|builder| builder.generation == generation);
            let count = if complete {
                let compact = match staged {
                    Some(builder) => builder.finalize()?,
                    None => CompactRoot::empty(root, generation, unix_now_secs()),
                };
                let count = compact.entry_count();
                state.roots.insert(root.to_owned(), Arc::new(compact));
                count
            } else if let Some(staged) = staged {
                let merged = if let Some(existing) = state.roots.get(root) {
                    let mut builder = RootBuilder::from_compact(existing, generation, unix_now_secs());
                    builder.merge_from(&staged)?;
                    builder.finalize()?
                } else {
                    staged.finalize()?
                };
                let count = merged.entry_count();
                state.roots.insert(root.to_owned(), Arc::new(merged));
                count
            } else {
                state.roots.get(root).map_or(0, |r| r.entry_count())
            };
            (count, state.roots.clone())
        };
        self.save_snapshot(&snapshot)?;
        Ok(count)
    }

    /// A live replacement returns the new subfolders and count. An identical
    /// persisted listing needs neither a snapshot nor a SQLite revision.
    /// The caller holds the SQLite writer transaction across this operation.
    pub(super) fn replace_folder_contents(
        &self,
        root: &str,
        generation: &str,
        folder: &str,
        children: &BTreeMap<String, &ListedItem>,
    ) -> Result<Option<(Vec<String>, u64)>, SearchError> {
        self.reload_if_changed();
        let (current, revision) = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            (state.roots.get(root).cloned(), state.revision)
        };
        let seen = unix_now_secs();
        let mut builder = if let Some(existing) = current {
            if existing.generation == generation
                && revision.is_some()
                && existing.matches_listing(folder, children)
                && fs::symlink_metadata(&self.path)
                    .ok()
                    .as_ref()
                    .map(FileRevision::from)
                    == revision
            {
                return Ok(None);
            }
            RootBuilder::from_compact(&existing, generation, seen)
        } else {
            RootBuilder::new(root, generation, seen)
        };
        let new_folders = builder.replace_folder(folder, children)?;
        let updated = Arc::new(builder.finalize()?);
        let count = updated.entry_count();
        let mut snapshot = self
            .state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .roots
            .clone();
        snapshot.insert(root.to_owned(), Arc::clone(&updated));
        // A failed write must not make a retry look like an unchanged listing.
        let appended = {
            let _guard = self.save_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let same_generation = {
                let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
                state
                    .roots
                    .get(root)
                    .is_some_and(|old| old.generation == generation)
            };
            same_generation
                && revision.is_some()
                && fs::symlink_metadata(&self.path)
                    .ok()
                    .as_ref()
                    .map(FileRevision::from)
                    == revision
                && segments::append(&self.path, &updated, folder, children)?
        };
        if !appended {
            self.save_snapshot(&snapshot)?;
        }
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.staged_cache.remove(root);
        state.roots.insert(root.to_owned(), updated);
        state.revision = fs::symlink_metadata(&self.path)
            .ok()
            .as_ref()
            .map(FileRevision::from);
        Ok(Some((new_folders, count)))
    }

    /// Removes `root` from memory and updates the snapshot on disk.
    pub(super) fn remove_root(&self, root: &str) -> Result<bool, SearchError> {
        self.reload_if_changed();
        let (removed, snapshot) = {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            let had_live = state.roots.remove(root).is_some();
            let had_staged = state.staging.remove(root).is_some();
            state.staged_cache.remove(root);
            (had_live || had_staged, had_live.then(|| state.roots.clone()))
        };
        if let Some(snapshot) = snapshot {
            self.save_snapshot(&snapshot)?;
        }
        Ok(removed)
    }

    /// Removes every local root from memory and deletes `search-index.oxdb`.
    pub(super) fn clear_all(&self) -> Result<(), SearchError> {
        let _guard = self.save_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.roots.clear();
        state.staging.clear();
        state.staged_cache.clear();
        state.revision = None;
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(SearchError::Io {
                path: self.path.clone(),
                error,
            }),
        }
    }

    /// Size of `search-index.oxdb` on disk in bytes (0 if absent).
    pub(super) fn disk_size_bytes(&self) -> u64 {
        fs::symlink_metadata(&self.path).map_or(0, |meta| meta.len())
    }

    /// Whether `root` currently has a live snapshot loaded.
    pub(super) fn has_root(&self, root: &str) -> bool {
        let _ = self.reload_if_changed();
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        state.roots.contains_key(root)
    }

    /// Up to `limit` cached folder URIs of `root` sorting after `after`.
    pub(super) fn cached_folders_after(&self, root: &str, after: &str, limit: usize) -> Vec<String> {
        self.reload_if_changed();
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        let Some(compact) = state.roots.get(root) else {
            return Vec::new();
        };
        // Polling takes only a handful of folders per tick. Keep the order
        // for this immutable generation without retaining absolute paths.
        let order = compact.folder_order.get_or_init(|| {
            let mut folders: Vec<_> = (0..compact.folders.len())
                .filter(|&i| !compact.folders.rows[i].is_implicit())
                .filter_map(|i| compact.folder_uri(i).map(|uri| (uri, i)))
                .collect();
            folders.sort_unstable();
            folders.into_iter().map(|(_, i)| i).collect()
        });
        let start =
            order.partition_point(|&i| compact.folder_uri(i).is_some_and(|uri| uri.as_str() <= after));
        order[start..]
            .iter()
            .take(limit)
            .filter_map(|&i| compact.folder_uri(i))
            .collect()
    }

    /// Searches all selected local roots in memory.
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "internal search dispatch mirrors QueryPlan and scans folders then files in one pass"
    )]
    pub(super) fn search(
        &self,
        enabled_roots: &[IndexRoot],
        words: &[String],
        scope: Option<(&str, &[String])>,
        hidden_items: HiddenItems,
        page: Option<&LocalSearchPage>,
        rules: Option<&IndexRules>,
        limit: usize,
        cancellable: Option<&gio::Cancellable>,
    ) -> Result<(Vec<SearchHit>, bool), SearchError> {
        self.reload_if_changed();
        // Identify which enabled local roots participate in this query.
        let active_roots: Vec<&IndexRoot> = enabled_roots
            .iter()
            .filter(|root| {
                root.is_enabled()
                    && is_local_root(&root.uri)
                    && page.is_none_or(|p| p.roots.iter().any(|allowed| allowed == &root.uri))
            })
            .collect();
        if active_roots.is_empty() {
            return Ok((Vec::new(), false));
        }

        // Materialize cached finalized views for any active root that only has
        // an uncommitted staging buffer (e.g., mid-scan queries).
        let needs_staging_cache = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            active_roots.iter().any(|root| {
                !state.roots.contains_key(&root.uri)
                    && !state.staged_cache.contains_key(&root.uri)
                    && state.staging.contains_key(&root.uri)
            })
        };
        if needs_staging_cache {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            for root in &active_roots {
                if !state.roots.contains_key(&root.uri) && !state.staged_cache.contains_key(&root.uri) {
                    if let Some(builder) = state.staging.get(&root.uri) {
                        let finalized = builder.finalize()?;
                        state.staged_cache.insert(root.uri.clone(), Arc::new(finalized));
                    }
                }
            }
        }
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);

        let offset = page.map_or(0, |p| p.offset);
        let preview = page.is_some_and(|p| p.preview);
        let needed = offset.saturating_add(limit).saturating_add(1);
        let is_page_mode = page.is_some();
        let facets = page.map(|p| p.facets).unwrap_or_default();
        let check_facets = facets != super::facets::FacetMatcher::default();
        let may_overlap = active_roots.len() > 1
            && active_roots.iter().enumerate().any(|(i, root)| {
                active_roots[..i].iter().any(|other| {
                    is_at_or_below(&root.uri, &other.uri) || is_at_or_below(&other.uri, &root.uri)
                })
            });
        let has_path_word = words.iter().any(|w| w.contains('/') || w.contains('\\'));

        let targets: Vec<(&IndexRoot, Arc<CompactRoot>)> = active_roots
            .iter()
            .filter_map(|&root_meta| {
                let compact = state
                    .roots
                    .get(&root_meta.uri)
                    .or_else(|| state.staged_cache.get(&root_meta.uri))?;
                if let Some((scope_uri, _)) = scope {
                    if !is_at_or_below(&compact.uri, scope_uri) && !is_at_or_below(scope_uri, &compact.uri) {
                        return None;
                    }
                }
                Some((root_meta, Arc::clone(compact)))
            })
            .collect();
        drop(state);

        let per_root: Result<Vec<Vec<SearchHit>>, SearchError> = if targets.len() <= 1 {
            targets
                .iter()
                .map(|(root_meta, compact)| {
                    search_one_root(
                        root_meta,
                        compact,
                        words,
                        scope,
                        hidden_items,
                        is_page_mode,
                        facets,
                        check_facets,
                        rules,
                        has_path_word,
                        needed,
                        cancellable,
                    )
                })
                .collect()
        } else {
            std::thread::scope(|thread_scope| {
                let handles: Vec<_> = targets
                    .iter()
                    .map(|(root_meta, compact)| {
                        thread_scope.spawn(move || {
                            search_one_root(
                                root_meta,
                                compact,
                                words,
                                scope,
                                hidden_items,
                                is_page_mode,
                                facets,
                                check_facets,
                                rules,
                                has_path_word,
                                needed,
                                cancellable,
                            )
                        })
                    })
                    .collect();
                let mut results = Vec::with_capacity(handles.len());
                for handle in handles {
                    let hits = handle.join().unwrap_or_else(|_| Ok(Vec::new()))?;
                    results.push(hits);
                }
                Ok(results)
            })
        };

        let mut all_hits: Vec<SearchHit> = Vec::new();
        if may_overlap {
            let mut seen_uris: HashSet<String> = HashSet::new();
            for chunk in per_root? {
                for hit in chunk {
                    if seen_uris.insert(hit.uri.clone()) {
                        all_hits.push(hit);
                    }
                }
            }
        } else {
            for chunk in per_root? {
                all_hits.extend(chunk);
            }
        }

        if !preview {
            all_hits.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| ascii_nocase_cmp(&a.name, &b.name))
                    .then_with(|| a.uri.cmp(&b.uri))
            });
        }
        let has_more = all_hits.len() > offset.saturating_add(limit);
        let paged: Vec<SearchHit> = all_hits.into_iter().skip(offset).take(limit).collect();
        Ok((paged, has_more))
    }

    /// Reloads `search-index.oxdb` from disk if it was modified by another process.
    fn reload_if_changed(&self) {
        let meta = match fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.is_file() => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
                if state.revision.is_some() && !self.path.try_exists().unwrap_or(true) {
                    state.roots.clear();
                    state.revision = None;
                }
                return;
            }
            _ => return,
        };
        let disk_rev = FileRevision::from(&meta);
        {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            if state.revision == Some(disk_rev) {
                return;
            }
        }
        let Ok(loaded) = read_snapshot(&self.path) else {
            return;
        };
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        if state.revision != Some(disk_rev)
            && fs::symlink_metadata(&self.path)
                .as_ref()
                .map(FileRevision::from)
                .ok()
                == Some(disk_rev)
        {
            state.roots = loaded;
            state.revision = Some(disk_rev);
        }
    }

    /// Atomically writes `roots` to `search-index.oxdb` with mode `0600`
    /// without holding `self.state`'s write lock, so concurrent searches stay
    /// instant while snapshots compress and flush.
    fn save_snapshot(&self, roots: &BTreeMap<String, Arc<CompactRoot>>) -> Result<(), SearchError> {
        let _guard = self.save_lock.lock().unwrap_or_else(PoisonError::into_inner);
        private_directory(&self.directory)?;
        let tmp = tempfile::NamedTempFile::new_in(&self.directory).map_err(|error| SearchError::Io {
            path: self.directory.clone(),
            error,
        })?;
        let tmp_path = tmp.into_temp_path();
        let base = encode_snapshot(roots).map_err(|error| SearchError::Io {
            path: tmp_path.to_path_buf(),
            error,
        })?;
        segments::create(&tmp_path, &base)?;
        fs::rename(&tmp_path, &self.path).map_err(|error| SearchError::Io {
            path: self.path.clone(),
            error,
        })?;
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            state.revision = Some(FileRevision::from(&meta));
        }
        Ok(())
    }
}

/// Searches a single [`CompactRoot`] (folders then files, both pre-sorted by
/// folded name), returning at most `needed` hits.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "hot inner loop scanning one root's pre-sorted folder and file arenas"
)]
fn search_one_root(
    root_meta: &IndexRoot,
    compact: &CompactRoot,
    words: &[String],
    scope: Option<(&str, &[String])>,
    hidden_items: HiddenItems,
    is_page_mode: bool,
    facets: super::facets::FacetMatcher,
    check_facets: bool,
    rules: Option<&IndexRules>,
    has_path_word: bool,
    needed: usize,
    cancellable: Option<&gio::Cancellable>,
) -> Result<Vec<SearchHit>, SearchError> {
    let scope_mask = scope.map(|(s, nested)| compact.scope_mask(s, nested));
    let root_folded_display = if has_path_word {
        fold(&display_path(&compact.uri))
    } else {
        String::new()
    };
    let mut type_cache: HashMap<String, String> = HashMap::new();
    let mut hits: Vec<SearchHit> = Vec::new();
    let mut folder_hits = 0usize;

    // Most queries have one plain word. Classify it once per root,
    // instead of searching the pattern for separators on every row.
    let plain = match words {
        [word] if !has_path_word && !is_wildcard(word) => Some(word.as_str()),
        _ => None,
    };
    let name_matches = |name: &str, parent: u32| match plain {
        Some(word) if is_page_mode => name.contains(word),
        Some(word) => word_in_name(word, name),
        None => matches_words(words, name, parent, is_page_mode, compact, &root_folded_display),
    };
    // 1. Scan folders (already sorted by folded name).
    for idx in 0..compact.folders.len() {
        if idx % CANCEL_CHECK_INTERVAL == 0 {
            if let Some(c) = cancellable {
                check_cancelled(c)?;
            }
        }
        let row = compact.folders.rows[idx];
        if row.is_implicit() {
            continue;
        }
        if hidden_items == HiddenItems::Skip && row.is_hidden() {
            continue;
        }
        if let Some((_, ref mask)) = scope_mask {
            if !mask[idx] {
                continue;
            }
        }
        let name = compact.folders.name(idx);
        if check_facets && !facets.matches_metadata(name, true, None, row.modified_opt(), None) {
            continue;
        }
        let folded_name = compact.folders.folded(idx);
        if !name_matches(folded_name, row.parent) {
            continue;
        }
        let Some((uri, parent_uri)) = compact.entry_uris(name, row.parent) else {
            continue;
        };
        if let Some(rules) = rules {
            if !rules.allows(&uri, name, true, None) {
                continue;
            }
        }
        hits.push(build_hit(
            uri,
            parent_uri,
            name,
            true,
            row,
            compact.seen,
            root_meta,
            &mut type_cache,
        ));
        folder_hits += 1;
        if folder_hits >= needed {
            return Ok(hits);
        }
    }

    // 2. Scan files (already sorted by folded name).
    let file_budget = needed.saturating_sub(folder_hits);
    let mut file_hits = 0usize;
    // A block without the literal in the contiguous arena cannot have
    // any hits. Matches spanning adjacent names only cause extra checks.
    let mut skip_to = 0;
    for idx in 0..compact.files.len() {
        if idx % CANCEL_CHECK_INTERVAL == 0 {
            if let Some(c) = cancellable {
                check_cancelled(c)?;
            }
        }
        if idx < skip_to {
            continue;
        }
        if let Some(word) = plain {
            if idx % 64 == 0 {
                let end = (idx + 64).min(compact.files.len());
                let lo = idx
                    .checked_sub(1)
                    .map_or(0, |i| compact.files.rows[i].folded_end as usize);
                let hi = compact.files.rows[end - 1].folded_end as usize;
                if !compact.files.folded[lo..hi].contains(word) {
                    skip_to = end;
                    continue;
                }
            }
        }
        let row = compact.files.rows[idx];
        if hidden_items == HiddenItems::Skip && row.is_hidden() {
            continue;
        }
        if let Some((root_in_scope, ref mask)) = scope_mask {
            let allowed = if row.parent == NO_PARENT {
                root_in_scope
            } else {
                mask.get(row.parent as usize).copied().unwrap_or(false)
            };
            if !allowed {
                continue;
            }
        }
        let name = compact.files.name(idx);
        let size = row.size_opt();
        if check_facets && !facets.matches_metadata(name, false, size, row.modified_opt(), None) {
            continue;
        }
        let folded_name = compact.files.folded(idx);
        if !name_matches(folded_name, row.parent) {
            continue;
        }
        let Some((uri, parent_uri)) = compact.entry_uris(name, row.parent) else {
            continue;
        };
        if let Some(rules) = rules {
            if !rules.allows(&uri, name, false, size) {
                continue;
            }
        }
        hits.push(build_hit(
            uri,
            parent_uri,
            name,
            false,
            row,
            compact.seen,
            root_meta,
            &mut type_cache,
        ));
        file_hits += 1;
        if file_hits >= file_budget {
            break;
        }
    }
    Ok(hits)
}

/// Checks whether an item matches all query words.
///
/// Plain words match only the item's own name by default (matching Voidtools
/// Everything's default behavior, so a parent folder like `Descargas` does not
/// flood a search for `car`). Typing a path separator (`/` or `\`) matches
/// against the full folded path instead.
fn matches_words(
    words: &[String],
    folded_name: &str,
    parent: u32,
    is_page_mode: bool,
    compact: &CompactRoot,
    root_folded_display: &str,
) -> bool {
    for word in words {
        if is_wildcard(word) {
            if !wildcard_matches(word, folded_name) {
                return false;
            }
        } else if word.contains('/') || word.contains('\\') {
            let needle = if word.contains('\\') {
                word.replace('\\', "/")
            } else {
                word.clone()
            };
            let parent_path = if parent == NO_PARENT {
                root_folded_display.to_owned()
            } else {
                compact
                    .folder_path(parent as usize)
                    .map_or_else(String::new, |p| fold(&p.to_string_lossy()))
            };
            let full = format!("{}/{folded_name}", parent_path.trim_end_matches('/'));
            if !full.contains(&needle) {
                return false;
            }
        } else if is_page_mode {
            if !folded_name.contains(word.as_str()) {
                return false;
            }
        } else if !word_in_name(word, folded_name) {
            return false;
        }
    }
    true
}

/// Builds a [`SearchHit`] on demand for a matching compact row, caching MIME
/// descriptions by lowercase extension so returning thousands of hits stays fast.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper assembling SearchHit fields with a shared MIME cache"
)]
fn build_hit(
    uri: String,
    parent_uri: String,
    name: &str,
    is_dir: bool,
    row: CompactRow,
    seen: u64,
    root_meta: &IndexRoot,
    type_cache: &mut HashMap<String, String>,
) -> SearchHit {
    let type_label = if is_dir {
        "File folder".to_owned()
    } else if let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) {
        let key = ext.to_ascii_lowercase();
        if let Some(cached) = type_cache.get(&key) {
            cached.clone()
        } else {
            let (mime, _) = gio::content_type_guess(Some(name), None);
            let label = gio::content_type_get_description(&mime).to_string();
            type_cache.insert(key, label.clone());
            label
        }
    } else {
        let (mime, _) = gio::content_type_guess(Some(name), None);
        gio::content_type_get_description(&mime).to_string()
    };
    let path = display_path(&uri);
    SearchHit {
        uri,
        parent_uri,
        name: name.to_owned(),
        is_dir,
        size: if is_dir { None } else { row.size_opt() },
        modified: row.modified_opt(),
        type_label,
        kind: row.kind(),
        is_hidden: row.is_hidden(),
        path,
        cached_at: (seen > 0).then_some(seen),
        root_updated: root_meta.updated,
        root_status: root_meta.status,
    }
}

/// Matches SQLite's `COLLATE NOCASE` (ASCII case-insensitive comparison).
fn ascii_nocase_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    for (ca, cb) in a.bytes().zip(b.bytes()) {
        let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

// ---------------------------------------------------------------------------
// Compressed binary snapshot serialization (OXDB v1)
// ---------------------------------------------------------------------------

struct CrcWriter<W> {
    inner: W,
    crc: Crc32,
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.crc.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct CrcReader<R> {
    inner: R,
    crc: Crc32,
}

impl<R: Read> Read for CrcReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.crc.update(&buf[..n]);
        Ok(n)
    }
}

fn write_varint(out: &mut impl Write, mut value: u64) -> io::Result<()> {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.write_all(&[byte])?;
        if value == 0 {
            return Ok(());
        }
    }
}

fn read_varint(input: &mut impl Read) -> io::Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let mut byte = [0u8; 1];
        input.read_exact(&mut byte)?;
        let b = byte[0];
        if shift >= 64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "varint overflow"));
        }
        value |= u64::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn write_str(out: &mut impl Write, s: &str) -> io::Result<()> {
    write_varint(out, s.len() as u64)?;
    out.write_all(s.as_bytes())
}

fn read_str(input: &mut impl Read, max_len: usize) -> io::Result<String> {
    let len = usize::try_from(read_varint(input)?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "string too long"))?;
    if len > max_len {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "string exceeds limit"));
    }
    let mut bytes = vec![0u8; len];
    input.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf-8"))
}

fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn write_table(out: &mut impl Write, table: &NameTable) -> io::Result<()> {
    write_varint(out, table.len() as u64)?;
    let mut prev: &[u8] = &[];
    for index in 0..table.len() {
        let name = table.name(index).as_bytes();
        let prefix = common_prefix_len(prev, name);
        let suffix = &name[prefix..];
        write_varint(out, prefix as u64)?;
        write_varint(out, suffix.len() as u64)?;
        out.write_all(suffix)?;
        prev = name;

        let row = table.rows[index];
        // Map NO_PARENT (u32::MAX) -> 0, index i -> i + 1 for compact varints.
        write_varint(out, u64::from(row.parent.wrapping_add(1)))?;
        out.write_all(&[row.flags])?;
        if row.flags & FLAG_HAS_SIZE != 0 {
            write_varint(out, row.size)?;
        }
        write_varint(out, row.modified)?;
    }
    Ok(())
}

fn read_table(input: &mut impl Read, max_parent: usize) -> io::Result<NameTable> {
    let count = usize::try_from(read_varint(input)?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "count overflow"))?;
    if count > MAX_SNAPSHOT_ENTRIES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many entries"));
    }
    let mut table = NameTable {
        by_parent: OnceLock::new(),
        names: String::new(),
        folded: String::new(),
        rows: Vec::with_capacity(count.min(65_536)),
    };
    let mut name_buf: Vec<u8> = Vec::new();
    for _ in 0..count {
        let prefix = usize::try_from(read_varint(input)?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "prefix overflow"))?;
        let suffix = usize::try_from(read_varint(input)?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "suffix overflow"))?;
        if prefix > name_buf.len() || prefix.saturating_add(suffix) > MAX_NAME_CHARS * 4 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid name delta"));
        }
        name_buf.resize(prefix + suffix, 0);
        input.read_exact(&mut name_buf[prefix..])?;
        let name = std::str::from_utf8(&name_buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 name"))?;

        let raw_parent = u32::try_from(read_varint(input)?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "parent overflow"))?;
        let parent = raw_parent.wrapping_sub(1);
        if parent != NO_PARENT && parent as usize >= max_parent {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "parent out of range"));
        }
        let mut flags_buf = [0u8; 1];
        input.read_exact(&mut flags_buf)?;
        let flags = flags_buf[0];
        let size = if flags & FLAG_HAS_SIZE != 0 {
            read_varint(input)?
        } else {
            0
        };
        let modified = read_varint(input)?;
        table
            .push(name, parent, flags, size, modified)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "arena limit"))?;
    }
    Ok(table)
}

fn encode_snapshot(roots: &BTreeMap<String, Arc<CompactRoot>>) -> io::Result<Vec<u8>> {
    // Compress into memory buffer or stream; buffering compressed bytes lets us
    // write the exact CRC-32 in the fixed 16-byte header without seeking.
    let mut compressed = vec![0; 16];
    let crc = {
        let encoder = DeflateEncoder::new(&mut compressed, Compression::fast());
        let mut writer = CrcWriter {
            inner: encoder,
            crc: Crc32::new(),
        };
        write_varint(&mut writer, roots.len() as u64)?;
        for root in roots.values() {
            write_str(&mut writer, &root.uri)?;
            write_str(&mut writer, &root.generation)?;
            write_varint(&mut writer, root.seen)?;
            write_table(&mut writer, &root.folders)?;
            write_table(&mut writer, &root.files)?;
        }
        let crc = writer.crc.finalize();
        writer.inner.finish()?;
        crc
    };

    compressed[..8].copy_from_slice(&MAGIC);
    compressed[8..12].copy_from_slice(&crc.to_le_bytes());
    Ok(compressed)
}

fn read_snapshot(path: &Path) -> io::Result<BTreeMap<String, Arc<CompactRoot>>> {
    if segments::is_segmented(path)? {
        return segments::load(path);
    }
    let file = private_file(path, PrivateFileOptions::default()).map_err(io::Error::other)?;
    decode_snapshot(BufReader::with_capacity(256 * 1024, file))
}

fn decode_snapshot(mut input: impl Read) -> io::Result<BTreeMap<String, Arc<CompactRoot>>> {
    let mut header = [0u8; 16];
    input.read_exact(&mut header)?;
    if header[..8] != MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
    }
    let expected_crc = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);

    let mut reader = CrcReader {
        inner: DeflateDecoder::new(input),
        crc: Crc32::new(),
    };
    let root_count = usize::try_from(read_varint(&mut reader)?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "root count overflow"))?;
    if root_count > 4096 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many roots"));
    }
    let mut roots = BTreeMap::new();
    for _ in 0..root_count {
        let uri = read_str(&mut reader, 16_384)?;
        let generation = read_str(&mut reader, 256)?;
        let seen = read_varint(&mut reader)?;
        // Read folders first; folders may reference each other so allow up to MAX_SNAPSHOT_ENTRIES
        // during load and validate after reading.
        let folders = read_table(&mut reader, MAX_SNAPSHOT_ENTRIES)?;
        for row in &folders.rows {
            if row.parent != NO_PARENT && row.parent as usize >= folders.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "folder parent out of range",
                ));
            }
        }
        let files = read_table(&mut reader, folders.len())?;
        let root_path = local_path(&uri).unwrap_or_else(|| PathBuf::from("/"));
        roots.insert(
            uri.clone(),
            Arc::new(CompactRoot {
                folder_order: OnceLock::new(),
                uri,
                root_path,
                generation,
                seen,
                folders,
                files,
            }),
        );
    }
    // Drain any trailing bytes before verifying CRC.
    let mut trailing = [0u8; 16];
    let _ = reader.read(&mut trailing)?;
    if reader.crc.finalize() != expected_crc {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "crc mismatch"));
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::fixtures::{listed_file, listed_folder};

    #[test]
    fn round_trip_snapshot_stays_compact_and_searchable() {
        let dir = tempfile::tempdir().unwrap();
        let store = CompactStore::open(dir.path());
        let root = "file:///data";
        store.begin_scan(root, "gen1");
        let mut items = vec![listed_folder(root, "Photos")];
        for i in 0..2000 {
            items.push(listed_file(
                "file:///data/Photos",
                &format!("IMG_2026_{i:05}.jpg"),
            ));
        }
        store.store_scanned(root, "gen1", &items).unwrap();
        let count = store.finish_scan(root, "gen1", true).unwrap();
        assert_eq!(count, 2001);

        let snapshot_bytes = fs::metadata(dir.path().join(SNAPSHOT_FILE)).unwrap().len();
        // 2,001 files should compress to well under 10 bytes per file!
        assert!(
            snapshot_bytes < 20_000,
            "expected compact snapshot < 20 KB for 2001 entries, got {snapshot_bytes} bytes"
        );

        // Reload in a fresh CompactStore instance (simulating another process).
        let reopened = CompactStore::open(dir.path());
        assert!(reopened.has_root(root));
        let root_meta = IndexRoot {
            uri: root.to_owned(),
            label: "/data".to_owned(),
            caching: crate::search::Caching::Enabled,
            status: crate::search::RootStatus::Ready,
            updated: Some(100),
            scanned: count,
            error: None,
            generation: None,
            hidden_items: HiddenItems::Skip,
            update_mode: crate::search::UpdateMode::LiveLocalEvents,
            watch_count: 1,
            watch_error: None,
            last_event: None,
            entry_count: count,
            origin: crate::search::RootOrigin::User,
        };
        let (hits, truncated) = reopened
            .search(
                &[root_meta],
                &["img_2026_01999".to_owned()],
                None,
                HiddenItems::Skip,
                None,
                None,
                50,
                None,
            )
            .unwrap();
        assert!(!truncated);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "IMG_2026_01999.jpg");
        assert_eq!(hits[0].uri, "file:///data/Photos/IMG_2026_01999.jpg");
        assert_eq!(hits[0].parent_uri, "file:///data/Photos");
    }

    #[test]
    fn legacy_sqlite_local_entries_are_migrated_and_reclaimed() {
        use crate::search::fixtures::{found_names, root_state, SHARE};
        use crate::search::SearchIndex;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("search.sqlite3");
        let connection = rusqlite::Connection::open(&db_path).unwrap();
        connection
            .execute_batch(
                r"
                CREATE TABLE roots(
                    uri TEXT PRIMARY KEY, label TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1,
                    status TEXT NOT NULL DEFAULT 'Not indexed', updated REAL NOT NULL DEFAULT 0,
                    scanned INTEGER NOT NULL DEFAULT 0, error TEXT NOT NULL DEFAULT '',
                    generation TEXT NOT NULL DEFAULT '', include_hidden INTEGER NOT NULL DEFAULT 0);
                CREATE TABLE entries(
                    id INTEGER PRIMARY KEY, root TEXT NOT NULL, uri TEXT NOT NULL,
                    parent TEXT NOT NULL, name TEXT NOT NULL, search_text TEXT NOT NULL,
                    is_dir INTEGER NOT NULL, hidden INTEGER NOT NULL, size INTEGER,
                    modified REAL NOT NULL, kind TEXT NOT NULL, type TEXT NOT NULL,
                    generation TEXT NOT NULL, seen REAL NOT NULL,
                    UNIQUE(root,uri));
                CREATE INDEX entries_root_uri ON entries(root,uri);
                INSERT INTO roots(uri, label, status, updated) VALUES('file:///local', 'local', 'Ready', 1700000000);
                INSERT INTO roots(uri, label, status, updated) VALUES('smb://nas/share', 'share', 'Ready', 1700000000);
                INSERT INTO entries(root, uri, parent, name, search_text, is_dir, hidden, size, modified, kind, type, generation, seen)
                    VALUES('file:///local', 'file:///local/legacy.txt', 'file:///local', 'legacy.txt',
                           'legacy.txt /local', 0, 0, 12, 1, 'file', 'File', 'old', 1700000000);
                INSERT INTO entries(root, uri, parent, name, search_text, is_dir, hidden, size, modified, kind, type, generation, seen)
                    VALUES('smb://nas/share', 'smb://nas/share/remote.pdf', 'smb://nas/share', 'remote.pdf',
                           'remote.pdf \\nas\share', 0, 0, 12, 1, 'file', 'File', 'old', 1700000000);
                ",
            )
            .unwrap();
        drop(connection);

        let index = SearchIndex::open(dir.path()).unwrap();
        let conn = index.connect().unwrap();
        let local_rows: i64 = conn
            .query_row(
                "SELECT count(*) FROM entries WHERE root LIKE 'file:///%'",
                (),
                |row| row.get(0),
            )
            .unwrap();
        let dup_index: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='entries_root_uri'",
                (),
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(local_rows, 0, "legacy local rows should be purged from SQLite");
        assert_eq!(dup_index, 0, "duplicate entries_root_uri index should be dropped");
        assert_eq!(
            root_state(&index, "file:///local").status,
            crate::search::RootStatus::NotIndexed
        );
        assert_eq!(root_state(&index, SHARE).entry_count, 1);
        assert_eq!(found_names(&index, "remote"), ["remote.pdf"]);
    }

    #[test]
    fn polling_pages_are_sorted_and_invalidated_after_an_external_clear() {
        let dir = tempfile::tempdir().unwrap();
        let store = CompactStore::open(dir.path());
        let root = "file:///work";
        let items = ["z", "a", "b"].map(|name| listed_folder(root, name));
        store.begin_scan(root, "g");
        store.store_scanned(root, "g", &items).unwrap();
        store.finish_scan(root, "g", true).unwrap();
        let reader = CompactStore::open(dir.path());
        assert_eq!(
            reader.cached_folders_after(root, "", 2),
            [items[1].uri.clone(), items[2].uri.clone()]
        );
        assert_eq!(
            reader.cached_folders_after(root, &items[2].uri, 2),
            [items[0].uri.clone()]
        );
        store.clear_all().unwrap();
        assert!(!reader.has_root(root));
    }

    #[test]
    fn directory_segments_preserve_the_base_and_replay_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = CompactStore::open(dir.path());
        let root = "file:///work";
        let folder = listed_folder(root, "sub");
        let leaf = listed_file(&folder.uri, "old.txt");
        store.begin_scan(root, "g1");
        store.store_scanned(root, "g1", &[folder.clone(), leaf]).unwrap();
        store.finish_scan(root, "g1", true).unwrap();
        let observer = CompactStore::open(dir.path());
        let db = rusqlite::Connection::open(&store.path).unwrap();
        let base = || {
            db.query_row("SELECT payload FROM segments WHERE seq=0", [], |r| {
                r.get::<_, Vec<u8>>(0)
            })
            .unwrap()
        };
        let initial = base();
        let inode = fs::metadata(&store.path).unwrap().ino();
        store
            .replace_folder_contents(root, "g1", root, &BTreeMap::new())
            .unwrap();
        assert_eq!(observer.cached_folders_after(root, "", 2), Vec::<String>::new());
        store
            .replace_folder_contents(root, "g1", root, &BTreeMap::from([(folder.uri.clone(), &folder)]))
            .unwrap();
        let new_file = listed_file(&folder.uri, "new.txt");
        store
            .replace_folder_contents(
                root,
                "g1",
                &folder.uri,
                &BTreeMap::from([(new_file.uri.clone(), &new_file)]),
            )
            .unwrap();
        assert_eq!(inode, fs::metadata(&store.path).unwrap().ino());
        assert_eq!(initial, base());
        let roots = read_snapshot(&store.path).unwrap();
        assert_eq!(roots[root].entry_count(), 2);
        assert_eq!(roots[root].files.name(0), "new.txt");
        db.execute("UPDATE segments SET crc=crc+1 WHERE seq=2", [])
            .unwrap();
        assert!(read_snapshot(&store.path).is_err());
    }

    #[test]
    fn legacy_snapshot_migrates_on_change_and_compacts_bounded_segments() {
        let dir = tempfile::tempdir().unwrap();
        let root = "file:///work";
        let mut file = listed_file(root, "notes.txt");
        let mut builder = RootBuilder::new(root, "g", 1);
        builder.ingest_items(&[file.clone()]).unwrap();
        let old = encode_snapshot(&BTreeMap::from([(
            root.to_owned(),
            Arc::new(builder.finalize().unwrap()),
        )]))
        .unwrap();
        let path = dir.path().join(SNAPSHOT_FILE);
        fs::write(&path, &old).unwrap();
        let store = CompactStore::open(dir.path());
        assert!(store.has_root(root));
        assert_eq!(fs::read(&path).unwrap(), old);
        for size in 100..=230 {
            file.size = Some(size);
            store
                .replace_folder_contents(root, "g", root, &BTreeMap::from([(file.uri.clone(), &file)]))
                .unwrap();
        }
        let db = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM segments", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            read_snapshot(&path).unwrap()[root].files.rows[0].size_opt(),
            Some(230)
        );
    }

    #[test]
    fn unchanged_listing_keeps_snapshot_and_real_changes_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = CompactStore::open(dir.path());
        let root = "file:///work";
        let folder = "file:///work/sub";
        let mut file = listed_file(folder, "keep.txt");
        let sub = listed_folder(root, "sub");
        store.begin_scan(root, "g1");
        store
            .store_scanned(root, "g1", &[sub.clone(), file.clone()])
            .unwrap();
        store.finish_scan(root, "g1", true).unwrap();
        let revision = || FileRevision::from(&fs::metadata(&store.path).unwrap());
        let original = revision();
        for (uri, child) in [(root, &sub), (folder, &file)] {
            let children = BTreeMap::from([(child.uri.clone(), child)]);
            assert!(store
                .replace_folder_contents(root, "g1", uri, &children)
                .unwrap()
                .is_none());
            assert_eq!(revision(), original);
        }
        file.size = Some(42);
        let children = BTreeMap::from([(file.uri.clone(), &file)]);
        store
            .replace_folder_contents(root, "g1", folder, &children)
            .unwrap();
        assert_ne!(revision(), original);
        let roots = read_snapshot(&store.path).unwrap();
        assert_eq!(roots[root].files.rows[0].size_opt(), Some(42));
    }

    #[test]
    #[ignore = "opt-in timing with a synthetic local tree"]
    fn benchmark_unchanged_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = CompactStore::open(dir.path());
        let root = "file:///work";
        let folder = "file:///work/sub";
        let file = listed_file(folder, "only.txt");
        let mut items = vec![listed_folder(root, "sub"), file.clone()];
        items.extend((0..100_000).map(|i| listed_file(root, &format!("doc-{i}.txt"))));
        store.begin_scan(root, "g1");
        store.store_scanned(root, "g1", &items).unwrap();
        store.finish_scan(root, "g1", true).unwrap();
        let children = BTreeMap::from([(file.uri.clone(), &file)]);
        let start = std::time::Instant::now();
        let mut writes = 0;
        for _ in 0..10 {
            let before = fs::metadata(&store.path).unwrap().ino();
            store
                .replace_folder_contents(root, "g1", folder, &children)
                .unwrap();
            writes += usize::from(fs::metadata(&store.path).unwrap().ino() != before);
        }
        eprintln!("10 checks: {:?}, {writes} snapshot replacements", start.elapsed());
    }

    #[test]
    fn live_update_prunes_deleted_folder_and_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let store = CompactStore::open(dir.path());
        let root = "file:///work";
        store.begin_scan(root, "g1");
        store
            .store_scanned(
                root,
                "g1",
                &[
                    listed_folder(root, "alpha"),
                    listed_folder("file:///work/alpha", "nested"),
                    listed_file("file:///work/alpha/nested", "deep.txt"),
                    listed_folder(root, "beta"),
                    listed_file("file:///work/beta", "keep.txt"),
                ],
            )
            .unwrap();
        assert_eq!(store.finish_scan(root, "g1", true).unwrap(), 5);

        let beta = listed_folder(root, "beta");
        let mut children = BTreeMap::new();
        children.insert(beta.uri.clone(), &beta);
        let (new_folders, count) = store
            .replace_folder_contents(root, "g1", root, &children)
            .unwrap()
            .unwrap();
        assert!(new_folders.is_empty());
        assert_eq!(count, 2, "only beta and beta/keep.txt should remain");
    }

    #[test]
    fn local_disk_search_matches_names_by_default_and_paths_when_slash_typed() {
        use crate::search::{Caching, SearchIndex, SearchQuery};

        let dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(dir.path()).unwrap();
        let root = "file:///home/demo";
        index
            .configure(root, Caching::Enabled, "Home", HiddenItems::Skip)
            .unwrap();
        let gen = index.begin_scan(root).unwrap();
        index
            .store_scanned(
                root,
                &gen,
                &[
                    listed_folder(root, "Descargas"),
                    listed_folder("file:///home/demo/Descargas", "unrelated_folder"),
                    listed_file("file:///home/demo/Descargas", "video_notes.mp4"),
                    listed_file("file:///home/demo/Descargas", "fast_car.mp4"),
                ],
            )
            .unwrap();
        index
            .finish_scan(root, &gen, &crate::search::scan::ScanOutcome::Complete)
            .unwrap();

        let page = LocalSearchPage {
            roots: vec![root.to_owned()],
            ..LocalSearchPage::default()
        };
        let plain = index
            .search_local_disks(&SearchQuery::new("car"), &page, None)
            .unwrap();
        let names: Vec<_> = plain.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            ["Descargas", "fast_car.mp4"],
            "plain word 'car' must not pull in unrelated children of Descargas"
        );

        let with_path = index
            .search_local_disks(&SearchQuery::new("descargas/video"), &page, None)
            .unwrap();
        let path_names: Vec<_> = with_path.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(path_names, ["video_notes.mp4"]);

        let folder_plain = index
            .search(
                &SearchQuery {
                    scope: Some("file:///home/demo/Descargas".to_owned()),
                    ..SearchQuery::new("car")
                },
                None,
            )
            .unwrap();
        let folder_names: Vec<_> = folder_plain.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            folder_names,
            ["Descargas", "fast_car.mp4"],
            "folder-scoped search inside Descargas must match filenames only (excluding unrelated children)"
        );

        let folder_with_path = index
            .search(
                &SearchQuery {
                    scope: Some("file:///home/demo/Descargas".to_owned()),
                    ..SearchQuery::new("descargas/video")
                },
                None,
            )
            .unwrap();
        let folder_path_names: Vec<_> = folder_with_path.hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(folder_path_names, ["video_notes.mp4"]);
    }

    /// Evaluates real-world search accuracy and cross-disk isolation from a
    /// temporary manifest file (`OX_EVAL_MANIFEST`, TSV: `disk\tparent\tfile`).
    #[test]
    #[ignore = "opt-in real-disk evaluation using OX_EVAL_MANIFEST"]
    fn evaluate_manifest_from_this_pc_and_per_disk() {
        use std::collections::BTreeSet;
        use std::time::Instant;

        use crate::search::{Caching, FolderReader, GioFolderReader, SearchIndex, SearchQuery};

        let manifest_path = std::env::var("OX_EVAL_MANIFEST").expect("set OX_EVAL_MANIFEST");
        let content = fs::read_to_string(&manifest_path).unwrap();
        let mut samples: Vec<(String, String, String)> = Vec::new();
        let mut folders_by_disk: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for line in content.lines().filter(|l| !l.trim().is_empty()) {
            let mut parts = line.splitn(3, '\t');
            let disk = parts.next().unwrap().to_owned();
            let parent = parts.next().unwrap().to_owned();
            let file = parts.next().unwrap().to_owned();
            folders_by_disk
                .entry(disk.clone())
                .or_default()
                .insert(parent.clone());
            samples.push((disk, parent, file));
        }

        let cache_dir = tempfile::tempdir().unwrap();
        let index = SearchIndex::open(cache_dir.path()).unwrap();
        let reader = GioFolderReader;
        let cancellable = gio::Cancellable::new();

        let scan_started = Instant::now();
        let mut disk_uris: Vec<String> = Vec::new();
        let mut total_indexed = 0usize;
        for (disk, folders) in &folders_by_disk {
            let root_uri = file_uri(Path::new(disk));
            disk_uris.push(root_uri.clone());
            index
                .configure(&root_uri, Caching::Enabled, disk, HiddenItems::Skip)
                .unwrap();
            let gen = index.begin_scan(&root_uri).unwrap();
            for folder in folders {
                let folder_uri = file_uri(Path::new(folder));
                let _ = reader.read_folder(&folder_uri, HiddenItems::Skip, &cancellable, &mut |batch| {
                    let (n, _) = index.store_scanned_local_fast(&root_uri, &gen, &batch)?;
                    total_indexed += n;
                    Ok(())
                });
            }
            index
                .finish_scan(&root_uri, &gen, &crate::search::scan::ScanOutcome::Complete)
                .unwrap();
        }
        let scan_elapsed = scan_started.elapsed();

        // Reload in a fresh SearchIndex handle to prove disk persistence!
        let reloaded = SearchIndex::open(cache_dir.path()).unwrap();
        let status = reloaded.status().unwrap();
        let oxdb_bytes = fs::metadata(cache_dir.path().join(SNAPSHOT_FILE)).map_or(0, |m| m.len());
        println!(
            "Indexed {total_indexed} entries across {} disks in {:?} | oxdb={} B ({:.1} B/entry) | total_status_bytes={} B",
            disk_uris.len(),
            scan_elapsed,
            oxdb_bytes,
            oxdb_bytes as f64 / total_indexed.max(1) as f64,
            status.index_size_bytes,
        );

        let mut this_pc_found = 0usize;
        let mut own_disk_found = 0usize;
        let mut cross_disk_leaks = 0usize;
        let mut latencies_us: Vec<u128> = Vec::new();

        for (disk, _parent, file_path) in &samples {
            let target_uri = file_uri(Path::new(file_path));
            let disk_uri = file_uri(Path::new(disk));
            let file_name = Path::new(file_path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();

            // 1. Search from This PC (all local disks)
            let mut query = SearchQuery::new(&file_name);
            query.limit = 200;
            let page_all = LocalSearchPage {
                roots: disk_uris.clone(),
                ..LocalSearchPage::default()
            };
            let t0 = Instant::now();
            let res_all = reloaded.search_local_disks(&query, &page_all, None).unwrap();
            latencies_us.push(t0.elapsed().as_micros());
            if res_all.hits.iter().any(|h| h.uri == target_uri) {
                this_pc_found += 1;
            } else {
                println!("MISS (This PC): {file_path}");
            }

            // 2. Search scoped to its own disk
            let page_own = LocalSearchPage {
                roots: vec![disk_uri.clone()],
                ..LocalSearchPage::default()
            };
            let res_own = reloaded.search_local_disks(&query, &page_own, None).unwrap();
            if res_own.hits.iter().any(|h| h.uri == target_uri) {
                own_disk_found += 1;
            } else {
                println!("MISS (own disk {disk}): {file_path}");
            }

            // 3. Search scoped to every OTHER disk -> must NOT contain target_uri
            for other_uri in &disk_uris {
                if other_uri == &disk_uri {
                    continue;
                }
                let page_other = LocalSearchPage {
                    roots: vec![other_uri.clone()],
                    ..LocalSearchPage::default()
                };
                let res_other = reloaded.search_local_disks(&query, &page_other, None).unwrap();
                if res_other.hits.iter().any(|h| h.uri == target_uri) {
                    cross_disk_leaks += 1;
                    println!("LEAK ({other_uri} returned {target_uri})");
                }
            }
        }

        latencies_us.sort_unstable();
        let median_us = latencies_us[latencies_us.len() / 2];
        let max_us = *latencies_us.last().unwrap();
        println!(
            "EVAL RESULT: samples={} | This PC={}/{} | Own disk={}/{} | Cross-disk leaks={} | median_query={}µs | max_query={}µs",
            samples.len(),
            this_pc_found,
            samples.len(),
            own_disk_found,
            samples.len(),
            cross_disk_leaks,
            median_us,
            max_us,
        );
        assert_eq!(this_pc_found, samples.len(), "This PC missed some files");
        assert_eq!(own_disk_found, samples.len(), "Own-disk search missed some files");
        assert_eq!(cross_disk_leaks, 0, "Cross-disk isolation leaked files");
    }

    /// Benchmarks load time and query latency directly against an existing
    /// `search-index.oxdb` snapshot (read-only) specified via `OX_BENCH_OXDB`.
    #[test]
    #[ignore = "opt-in benchmark against a real search-index.oxdb snapshot"]
    fn benchmark_real_oxdb_snapshot() {
        use std::time::Instant;

        let oxdb = PathBuf::from(std::env::var("OX_BENCH_OXDB").expect("set OX_BENCH_OXDB"));
        let bytes = fs::metadata(&oxdb).unwrap().len();
        let t0 = Instant::now();
        let roots = read_snapshot(&oxdb).unwrap();
        let load_ms = t0.elapsed();
        let total_folders: usize = roots.values().map(|r| r.folders.len()).sum();
        let total_files: usize = roots.values().map(|r| r.files.len()).sum();
        println!(
            "Loaded {} ({:.2} MB) in {:?}: {} roots, {} folders + {} files = {} total",
            oxdb.display(),
            bytes as f64 / (1024.0 * 1024.0),
            load_ms,
            roots.len(),
            total_folders,
            total_files,
            total_folders + total_files
        );
        for (uri, r) in &roots {
            println!(
                "  root {uri}: {} folders, {} files",
                r.folders.len(),
                r.files.len()
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let store = CompactStore::open(dir.path());
        {
            let mut st = store.state.write().unwrap();
            st.roots = roots;
        }
        let enabled_roots: Vec<IndexRoot> = store
            .state
            .read()
            .unwrap()
            .roots
            .keys()
            .map(|uri| IndexRoot {
                uri: uri.clone(),
                label: uri.clone(),
                caching: crate::search::Caching::Enabled,
                status: crate::search::RootStatus::Ready,
                updated: Some(1),
                scanned: 0,
                error: None,
                generation: None,
                hidden_items: HiddenItems::Skip,
                update_mode: crate::search::UpdateMode::LiveLocalEvents,
                watch_count: 0,
                watch_error: None,
                last_event: None,
                entry_count: 0,
                origin: crate::search::RootOrigin::Disk,
            })
            .collect();
        let page = LocalSearchPage {
            roots: enabled_roots.iter().map(|r| r.uri.clone()).collect(),
            ..LocalSearchPage::default()
        };

        for (query, limit) in [
            ("car", 500),
            ("car", 2000),
            ("car", 10_000),
            ("mp4", 500),
            ("pdf", 500),
            ("zzznonexistentxyz", 500),
        ] {
            let words = vec![query.to_owned()];
            let mut times = Vec::new();
            let mut hit_count = 0;
            let mut sample_names = Vec::new();
            for _ in 0..5 {
                let start = Instant::now();
                let (hits, truncated) = store
                    .search(
                        &enabled_roots,
                        &words,
                        None,
                        HiddenItems::Skip,
                        Some(&page),
                        None,
                        limit,
                        None,
                    )
                    .unwrap();
                times.push(start.elapsed());
                hit_count = hits.len();
                if sample_names.is_empty() {
                    sample_names = hits
                        .iter()
                        .take(5)
                        .map(|h| format!("{} ({})", h.name, if h.is_dir { "dir" } else { "file" }))
                        .collect();
                    let _ = truncated;
                }
            }
            times.sort_unstable();
            println!(
                "query={query:?} limit={limit}: median={:?} max={:?} hits={hit_count} sample={sample_names:?}",
                times[2], times[4]
            );
        }
    }
}
