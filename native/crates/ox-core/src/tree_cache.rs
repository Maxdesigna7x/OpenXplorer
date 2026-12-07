// SPDX-License-Identifier: AGPL-3.0-only
//! Persistent, SQLite-backed folder tree cache and fast local directory scanner.
//!
//! Designed for slow disks (spinning HDDs, USB drives, NTFS/FUSE mounts):
//! - Uses `std::fs::read_dir` + `DirEntry::file_type()` (`d_type` from
//!   `getdents64`) on local `file://` folders so enumerating subdirectories
//!   requires zero per-file `stat()` syscalls.
//! - Keeps a hot in-memory `HashMap` shared across windows (`RwLock`) for
//!   sub-microsecond UI reads without touching SQLite on the main thread.
//! - Persists discovered folder trees in a bounded SQLite WAL database
//!   (`~/.cache/winspace/tree-cache.sqlite`) via an asynchronous background
//!   writer thread, and loads them asynchronously on startup.
//! - Stores each parent folder's `mtime` so revalidation is a single `stat()`
//!   when the folder has not changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use gio::prelude::*;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

/// Maximum number of folders retained in the persistent SQLite cache (~1–2 MB).
const MAX_PERSISTED_FOLDERS: usize = 10_000;
/// Prune oldest rows once the table exceeds this threshold.
const PRUNE_THRESHOLD: usize = 10_500;
/// Maximum queued write commands before dropping non-essential persistence writes.
const WRITER_QUEUE_CAPACITY: usize = 256;

/// One direct subdirectory of a cached folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSubfolder {
    /// Display name of the subfolder.
    pub name: String,
    /// Canonical `file://` URI of the subfolder.
    pub uri: String,
    /// Whether the folder is hidden (starts with `.`).
    pub is_hidden: bool,
}

/// Cached direct subdirectories of a folder, along with the parent's `mtime`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedTreeFolder {
    /// Parent directory modification time in seconds since Unix epoch, if known.
    pub parent_mtime: Option<u64>,
    /// Sorted list of all direct subdirectories (hidden and visible).
    pub children: Vec<CachedSubfolder>,
}

impl CachedTreeFolder {
    /// Whether this folder has at least one subdirectory under `show_hidden`.
    #[must_use]
    pub fn has_children(&self, show_hidden: bool) -> bool {
        if show_hidden {
            !self.children.is_empty()
        } else {
            self.children.iter().any(|child| !child.is_hidden)
        }
    }

    /// Direct subdirectories visible under `show_hidden`.
    #[must_use]
    pub fn visible_children(&self, show_hidden: bool) -> Vec<CachedSubfolder> {
        if show_hidden {
            self.children.clone()
        } else {
            self.children
                .iter()
                .filter(|child| !child.is_hidden)
                .cloned()
                .collect()
        }
    }
}

enum PersistOp {
    Put { uri: String, folder: CachedTreeFolder },
    Invalidate { uri: String },
}

/// Shared in-memory + SQLite WAL persistent folder tree cache.
#[derive(Debug)]
pub struct TreeCache {
    entries: Arc<RwLock<HashMap<String, CachedTreeFolder>>>,
    writer: Option<SyncSender<PersistOp>>,
}

impl TreeCache {
    /// Opens (or creates) a persistent tree cache at `db_path`, loading existing
    /// entries on a background thread and spawning a single background SQLite
    /// writer thread so UI operations never block on disk I/O.
    #[must_use]
    pub fn open(db_path: PathBuf) -> Arc<Self> {
        let entries = Arc::new(RwLock::new(HashMap::new()));
        let (tx, rx) = mpsc::sync_channel::<PersistOp>(WRITER_QUEUE_CAPACITY);

        let load_entries = Arc::clone(&entries);
        let load_path = db_path.clone();
        let _ = std::thread::Builder::new()
            .name("ox-tree-cache-io".into())
            .spawn(move || {
                let Ok(mut conn) = open_db(&load_path) else {
                    return;
                };
                if let Ok(loaded) = load_all(&conn) {
                    if let Ok(mut guard) = load_entries.write() {
                        for (uri, folder) in loaded {
                            // Keep fresher in-memory entries written before load finished.
                            guard.entry(uri).or_insert(folder);
                        }
                    }
                }
                run_writer_loop(&mut conn, rx);
            });

        Arc::new(Self {
            entries,
            writer: Some(tx),
        })
    }

    /// Creates an in-memory-only cache (for unit tests without persistence).
    #[must_use]
    pub fn in_memory() -> Arc<Self> {
        Arc::new(Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            writer: None,
        })
    }

    /// Looks up a cached folder in RAM in O(1) without touching disk.
    #[must_use]
    pub fn get(&self, uri: &str) -> Option<CachedTreeFolder> {
        if !uri.starts_with("file://") {
            return None;
        }
        let guard = self.entries.read().ok()?;
        if let Some(hit) = guard.get(uri) {
            return Some(hit.clone());
        }
        let key = canonical_uri(uri);
        if key == uri {
            return None;
        }
        guard.get(&key).cloned()
    }

    /// Stores `folder` in RAM immediately and schedules asynchronous SQLite persistence.
    pub fn put(&self, uri: &str, folder: CachedTreeFolder) {
        if !uri.starts_with("file://") {
            return;
        }
        let key = canonical_uri(uri);
        if let Ok(mut guard) = self.entries.write() {
            if guard.get(&key) == Some(&folder) {
                return;
            }
            guard.insert(key.clone(), folder.clone());
        }
        if let Some(writer) = &self.writer {
            let _ = writer.try_send(PersistOp::Put { uri: key, folder });
        }
    }

    /// Removes `uri` from RAM and schedules asynchronous SQLite deletion.
    pub fn invalidate(&self, uri: &str) {
        if !uri.starts_with("file://") {
            return;
        }
        let key = canonical_uri(uri);
        if let Ok(mut guard) = self.entries.write() {
            guard.remove(&key);
        }
        if let Some(writer) = &self.writer {
            let _ = writer.try_send(PersistOp::Invalidate { uri: key });
        }
    }
}

/// Scans direct subdirectories of a local `file://` URI using `std::fs::read_dir`
/// (`d_type` without per-file `stat()` syscalls). Blocks; call on a worker thread.
#[must_use]
pub fn scan_subfolders_fast(uri: &str) -> Option<CachedTreeFolder> {
    let path = local_path(uri)?;
    scan_path_subfolders(&path)
}

/// Revalidates `uri` against `cached_mtime`: if the directory's `mtime` on disk
/// still matches `cached_mtime`, returns `Ok(None)` in a single `stat()` without
/// re-reading the directory. Otherwise re-scans and returns `Ok(Some(fresh))`.
/// Returns `Err(())` if the folder is no longer readable. Blocks; call on a worker thread.
pub fn revalidate_subfolders_fast(
    uri: &str,
    cached_mtime: Option<u64>,
) -> Result<Option<CachedTreeFolder>, ()> {
    let path = local_path(uri).ok_or(())?;
    let current_mtime = dir_mtime(&path);
    if cached_mtime.is_some() && current_mtime == cached_mtime {
        return Ok(None);
    }
    scan_path_subfolders(&path).map(Some).ok_or(())
}

/// Current modification time (seconds since Unix epoch) of a local `file://` folder.
#[must_use]
pub fn local_dir_mtime(uri: &str) -> Option<u64> {
    let path = local_path(uri)?;
    dir_mtime(&path)
}

fn scan_path_subfolders(path: &Path) -> Option<CachedTreeFolder> {
    let parent_mtime = dir_mtime(path);
    let read_dir = std::fs::read_dir(path).ok()?;
    let mut children = Vec::new();
    for entry in read_dir.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        // Match NOFOLLOW_SYMLINKS: only real directories, not symlinks.
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_hidden = name.starts_with('.');
        let child_uri = gio::File::for_path(entry.path()).uri().to_string();
        children.push(CachedSubfolder {
            name,
            uri: child_uri,
            is_hidden,
        });
    }
    children.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Some(CachedTreeFolder {
        parent_mtime,
        children,
    })
}

fn local_path(uri: &str) -> Option<PathBuf> {
    if !uri.starts_with("file://") {
        return None;
    }
    gio::File::for_uri(uri).path()
}

fn canonical_uri(uri: &str) -> String {
    gio::File::for_uri(uri).uri().to_string()
}

fn dir_mtime(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

fn open_db(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         CREATE TABLE IF NOT EXISTS tree_folders (
             uri TEXT PRIMARY KEY,
             parent_mtime INTEGER,
             children_json TEXT NOT NULL,
             updated_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_tree_folders_updated
             ON tree_folders(updated_at);",
    )?;
    Ok(conn)
}

fn load_all(conn: &Connection) -> rusqlite::Result<Vec<(String, CachedTreeFolder)>> {
    let mut stmt = conn.prepare(
        "SELECT uri, parent_mtime, children_json
         FROM tree_folders
         ORDER BY updated_at DESC
         LIMIT ?1",
    )?;
    let limit = i64::try_from(MAX_PERSISTED_FOLDERS).unwrap_or(10_000);
    let rows = stmt.query_map([limit], |row| {
        let uri: String = row.get(0)?;
        let parent_mtime: Option<i64> = row.get(1)?;
        let children_json: String = row.get(2)?;
        Ok((uri, parent_mtime, children_json))
    })?;
    let mut loaded = Vec::new();
    for row in rows.flatten() {
        let (uri, parent_mtime, children_json) = row;
        if let Ok(children) = serde_json::from_str::<Vec<CachedSubfolder>>(&children_json) {
            let parent_mtime = parent_mtime.and_then(|v| u64::try_from(v).ok());
            loaded.push((
                uri,
                CachedTreeFolder {
                    parent_mtime,
                    children,
                },
            ));
        }
    }
    Ok(loaded)
}

fn run_writer_loop(conn: &mut Connection, rx: mpsc::Receiver<PersistOp>) {
    let mut pending = Vec::new();
    let mut writes_since_prune = 0usize;
    while let Ok(first) = rx.recv() {
        pending.push(first);
        // Drain any additional queued ops into one SQLite transaction.
        while let Ok(more) = rx.try_recv() {
            pending.push(more);
            if pending.len() >= 64 {
                break;
            }
        }
        let now = now_epoch_secs();
        if let Ok(tx) = conn.transaction() {
            for op in pending.drain(..) {
                match op {
                    PersistOp::Put { uri, folder } => {
                        if let Ok(json) = serde_json::to_string(&folder.children) {
                            let mtime = folder.parent_mtime.and_then(|v| i64::try_from(v).ok());
                            let _ = tx.execute(
                                "INSERT INTO tree_folders (uri, parent_mtime, children_json, updated_at)
                                 VALUES (?1, ?2, ?3, ?4)
                                 ON CONFLICT(uri) DO UPDATE SET
                                     parent_mtime = excluded.parent_mtime,
                                     children_json = excluded.children_json,
                                     updated_at = excluded.updated_at",
                                params![uri, mtime, json, now],
                            );
                            writes_since_prune += 1;
                        }
                    }
                    PersistOp::Invalidate { uri } => {
                        let _ = tx.execute("DELETE FROM tree_folders WHERE uri = ?1", params![uri]);
                    }
                }
            }
            if writes_since_prune >= 128 {
                writes_since_prune = 0;
                let threshold = i64::try_from(PRUNE_THRESHOLD).unwrap_or(10_500);
                let keep = i64::try_from(MAX_PERSISTED_FOLDERS).unwrap_or(10_000);
                let count: i64 = tx
                    .query_row("SELECT COUNT(*) FROM tree_folders", [], |row| row.get(0))
                    .unwrap_or(0);
                if count > threshold {
                    let _ = tx.execute(
                        "DELETE FROM tree_folders
                         WHERE uri NOT IN (
                             SELECT uri FROM tree_folders
                             ORDER BY updated_at DESC
                             LIMIT ?1
                         )",
                        params![keep],
                    );
                }
            }
            let _ = tx.commit();
        } else {
            pending.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_scan_lists_only_real_subdirectories_and_tracks_mtime() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join("Beta")).expect("Beta");
        std::fs::create_dir(dir.path().join("alpha")).expect("alpha");
        std::fs::create_dir(dir.path().join(".hidden_dir")).expect("hidden");
        std::fs::write(dir.path().join("readme.txt"), b"hello").expect("file");

        let uri = gio::File::for_path(dir.path()).uri().to_string();
        let scanned = scan_subfolders_fast(&uri).expect("scan succeeds");
        assert!(scanned.parent_mtime.is_some());
        let visible: Vec<String> = scanned
            .visible_children(false)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(visible, ["alpha", "Beta"]);
        assert!(scanned.has_children(false));
        assert_eq!(scanned.visible_children(true).len(), 3);

        // Unchanged directory mtime short-circuits revalidation with Ok(None).
        let revalidated = revalidate_subfolders_fast(&uri, scanned.parent_mtime);
        assert_eq!(revalidated, Ok(None));
    }

    #[test]
    fn sqlite_persistence_roundtrips_across_reopen() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("tree-cache.sqlite");
        let folder = CachedTreeFolder {
            parent_mtime: Some(1_700_000_000),
            children: vec![CachedSubfolder {
                name: "Projects".into(),
                uri: "file:///mnt/hdd/Projects".into(),
                is_hidden: false,
            }],
        };

        {
            let cache = TreeCache::open(db.clone());
            cache.put("file:///mnt/hdd", folder.clone());
            assert_eq!(cache.get("file:///mnt/hdd"), Some(folder.clone()));
            // Give the background writer thread a moment to flush before drop.
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let reopened = TreeCache::open(db);
        let mut loaded = None;
        for _ in 0..40 {
            if let Some(hit) = reopened.get("file:///mnt/hdd") {
                loaded = Some(hit);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(loaded, Some(folder));
    }
}
