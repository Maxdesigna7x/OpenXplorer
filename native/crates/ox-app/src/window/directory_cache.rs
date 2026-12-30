// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded in-memory LRU cache of recently listed local folders.
//!
//! Navigating back to a recently visited folder on a slow disk (HDD, USB,
//! FUSE/NTFS, kernel CIFS mount) shows the cached rows immediately while the
//! live directory enumeration runs in the background and reconciles changes
//! in place (stale-while-revalidate).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ox_core::entry::Entry;

/// Maximum number of distinct folders retained in memory per window.
const MAX_FOLDERS: usize = 32;
/// Maximum total entries cached across all folders in one window.
const MAX_TOTAL_ENTRIES: usize = 10_000;
/// Single folders larger than this are not cached to bound memory and clone cost.
const MAX_FOLDER_ENTRIES: usize = 4_000;
/// Cached snapshots older than this are ignored.
const ENTRY_TTL: Duration = Duration::from_secs(120);

#[derive(Debug)]
struct CachedFolder {
    uri: String,
    entries: Vec<Entry>,
    cached_at: Instant,
}

/// Bounded LRU cache of recently listed `file://` folders.
#[derive(Debug, Default)]
pub(super) struct DirectoryCache {
    folders: VecDeque<CachedFolder>,
    total_entries: usize,
}

impl DirectoryCache {
    /// Returns cached entries for `uri` if present and still fresh.
    pub(super) fn get(&mut self, uri: &str) -> Option<Vec<Entry>> {
        self.get_at(uri, Instant::now())
    }

    fn get_at(&mut self, uri: &str, now: Instant) -> Option<Vec<Entry>> {
        if !is_cacheable(uri) {
            return None;
        }
        let index = self
            .folders
            .iter()
            .position(|folder| ox_core::location::same_location(&folder.uri, uri))?;
        let folder = self.folders.remove(index)?;
        if now.saturating_duration_since(folder.cached_at) > ENTRY_TTL {
            self.total_entries = self.total_entries.saturating_sub(folder.entries.len());
            return None;
        }
        let entries = folder.entries.clone();
        self.folders.push_back(folder);
        Some(entries)
    }

    /// True when `uri` with `count` items can be stored in the cache, so
    /// callers can skip cloning entries of large folders that would be dropped.
    pub(super) fn accepts(uri: &str, count: usize) -> bool {
        is_cacheable(uri) && count <= MAX_FOLDER_ENTRIES
    }

    /// Stores `entries` for `uri`, evicting the least-recently-used folders as needed.
    pub(super) fn put(&mut self, uri: &str, entries: Vec<Entry>) {
        self.put_at(uri, entries, Instant::now());
    }

    fn put_at(&mut self, uri: &str, entries: Vec<Entry>, now: Instant) {
        if !is_cacheable(uri) || entries.len() > MAX_FOLDER_ENTRIES {
            self.invalidate(uri);
            return;
        }
        self.invalidate(uri);
        // Recency order differs from insertion order after a cache hit.
        // Release every expired snapshot, even if it is never visited again.
        self.folders.retain(|folder| {
            let fresh = now.saturating_duration_since(folder.cached_at) <= ENTRY_TTL;
            if !fresh {
                self.total_entries -= folder.entries.len();
            }
            fresh
        });
        self.total_entries += entries.len();
        self.folders.push_back(CachedFolder {
            uri: uri.to_owned(),
            entries,
            cached_at: now,
        });
        while self.folders.len() > MAX_FOLDERS || self.total_entries > MAX_TOTAL_ENTRIES {
            let Some(evicted) = self.folders.pop_front() else {
                break;
            };
            self.total_entries = self.total_entries.saturating_sub(evicted.entries.len());
        }
    }

    /// Drops any cached snapshot for `uri`.
    pub(super) fn invalidate(&mut self, uri: &str) {
        if let Some(index) = self
            .folders
            .iter()
            .position(|folder| ox_core::location::same_location(&folder.uri, uri))
        {
            if let Some(removed) = self.folders.remove(index) {
                self.total_entries = self.total_entries.saturating_sub(removed.entries.len());
            }
        }
    }
}

/// Only local/mounted `file://` folders are cached; virtual, archive, and
/// unmounted/authenticated `smb://` locations are always listed fresh.
fn is_cacheable(uri: &str) -> bool {
    uri.starts_with("file://")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ox_core::entry::{EntryKind, EntryMeta};

    fn sample_entry(name: &str) -> Entry {
        Entry {
            uri: format!("file:///tmp/{name}"),
            name: name.to_owned(),
            kind: EntryKind::File,
            is_dir: false,
            is_virtual: false,
            can_operate: true,
            target_uri: None,
            size: Some(42),
            type_label: "File".into(),
            content_type: None,
            modified: None,
            is_hidden: false,
            is_symlink: false,
            trash_orig_path: None,
            trash_deletion_date: None,
            can_rename: None,
            can_trash: None,
            can_delete: None,
            can_write: None,
            serialized_icon: None,
            meta: std::sync::Arc::default(),
        }
    }

    #[test]
    fn caches_and_invalidates_local_folders_only() {
        let mut cache = DirectoryCache::default();
        let now = Instant::now();
        cache.put_at("smb://nas/share", vec![sample_entry("a")], now);
        assert!(cache.get_at("smb://nas/share", now).is_none());

        cache.put_at("file:///tmp/docs", vec![sample_entry("a")], now);
        assert_eq!(cache.get_at("file:///tmp/docs", now).map(|v| v.len()), Some(1));

        cache.invalidate("file:///tmp/docs");
        assert!(cache.get_at("file:///tmp/docs", now).is_none());
    }

    #[test]
    fn a_new_listing_releases_expired_snapshots_even_after_a_recent_hit() {
        let mut cache = DirectoryCache::default();
        let start = Instant::now();
        let later = start + ENTRY_TTL;
        cache.put_at("file:///tmp/old", vec![sample_entry("a")], start);
        cache.put_at("file:///tmp/fresh", vec![sample_entry("b")], later);
        assert!(cache.get_at("file:///tmp/old", later).is_some());
        cache.put_at(
            "file:///tmp/new",
            vec![sample_entry("c")],
            later + Duration::from_secs(1),
        );
        assert_eq!(cache.total_entries, 2);
        assert_eq!(cache.folders.len(), 2);
        assert_eq!(cache.folders.front().unwrap().uri, "file:///tmp/fresh");
    }

    #[test]
    fn expires_stale_entries_and_evicts_lru() {
        let mut cache = DirectoryCache::default();
        let start = Instant::now();
        cache.put_at("file:///tmp/old", vec![sample_entry("a")], start);
        assert!(cache
            .get_at("file:///tmp/old", start + ENTRY_TTL + Duration::from_secs(1))
            .is_none());

        for i in 0..(MAX_FOLDERS + 5) {
            cache.put_at(&format!("file:///tmp/dir-{i}"), vec![sample_entry("f")], start);
        }
        assert!(cache.folders.len() <= MAX_FOLDERS);
        assert!(cache.get_at("file:///tmp/dir-0", start).is_none());
        assert!(cache
            .get_at(&format!("file:///tmp/dir-{}", MAX_FOLDERS + 4), start)
            .is_some());
    }
}
