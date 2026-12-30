// SPDX-License-Identifier: AGPL-3.0-only
//! How scans and live updates write to the cache.
//!
//! Ports `begin`, `put_batch`, `finish`, `replace_directory` and
//! `directories` from `v2.0.0:desktop/search_index.py`.
//!
//! Safety rule "only a complete scan prunes" (SRCH-024): each scan has a
//! [`ScanGeneration`]; entries it did not see are deleted only when it
//! finishes with [`ScanOutcome::Complete`]. A cancelled, offline or partly
//! failed scan keeps the earlier results.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{OptionalExtension, Transaction};

use super::compact::is_local_root;
use super::error::{check_cancelled, SearchError};
use super::index::{begin_immediate, bump_revision, set_root_count, SearchIndex, MAX_ERROR_CHARS};
use super::root::{HiddenItems, IndexRoot, RootStatus, ScanGeneration};
use super::text::{
    display_path, fold, folder_prefix, is_at_or_below, is_same_folder, parent_uri, truncate_chars, unix_now,
};
use crate::entry::{Entry, EntryKind};
use crate::location::normalise;

/// Longest stored name, in characters.
const MAX_NAME_CHARS: usize = 4096;

/// Inserts an entry, or updates the one a root already has for its URI.
const UPSERT_ENTRY: &str = "
    INSERT INTO entries(root, uri, parent, name, search_text, is_dir, hidden, size, modified, kind, type,
                        generation, seen)
    VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
    ON CONFLICT(root, uri) DO UPDATE SET
        parent=excluded.parent, name=excluded.name, search_text=excluded.search_text,
        is_dir=excluded.is_dir, hidden=excluded.hidden, size=excluded.size, modified=excluded.modified,
        kind=excluded.kind, type=excluded.type, generation=excluded.generation, seen=excluded.seen";

/// One item of a folder listing, as the index needs it.
///
/// Virtual items (shares and shortcuts, the only ones with a target URI)
/// are never indexed, so no target is kept.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate GIO attribute that the index rules read on its own"
)]
pub struct ListedItem {
    /// The item's URI.
    pub uri: String,
    /// Display name.
    pub name: String,
    /// What GIO says the item is.
    pub kind: EntryKind,
    /// Opens as a folder.
    pub is_dir: bool,
    /// Hidden by name or by the backend.
    pub is_hidden: bool,
    /// A symbolic link; never indexed or followed.
    pub is_symlink: bool,
    /// A share or shortcut rather than a real item; never indexed.
    pub is_virtual: bool,
    /// Size in bytes; `None` for folders.
    pub size: Option<u64>,
    /// Modification time in seconds since the epoch.
    pub modified: Option<u64>,
    /// The Type column text, for example "PDF Document".
    pub type_label: String,
}

impl ListedItem {
    /// Whether the index may store the item at all.
    ///
    /// Safety rule "symlinks and virtual items never enter the index"
    /// (`put_batch` in `search_index.py`, `index_directory` in
    /// `gio_backend.py`): a link or a virtual target could point outside
    /// the folder the user opted in.
    pub(crate) fn is_indexable(&self) -> bool {
        let is_link = self.is_symlink || self.kind == EntryKind::Symlink;
        !is_link && !self.is_virtual
    }
}

impl From<Entry> for ListedItem {
    fn from(entry: Entry) -> Self {
        Self {
            uri: entry.uri,
            name: entry.name,
            kind: entry.kind,
            is_dir: entry.is_dir,
            is_hidden: entry.is_hidden,
            is_symlink: entry.is_symlink,
            is_virtual: entry.is_virtual,
            size: entry.size,
            modified: entry.modified,
            type_label: entry.type_label.to_string(),
        }
    }
}

/// How a scan ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScanOutcome {
    /// Every folder was read: entries the scan did not see are pruned.
    Complete,
    /// Cancelled, offline or partly unreadable: earlier results are kept.
    Incomplete {
        /// Why, shown in the Search settings.
        error: String,
    },
}

/// One `entries` row, ready to store.
struct StoredEntry<'a> {
    uri: String,
    parent: String,
    item: &'a ListedItem,
}

impl<'a> StoredEntry<'a> {
    /// The row for `item` in `parent`.
    fn new(uri: String, parent: String, item: &'a ListedItem) -> Self {
        Self { uri, parent, item }
    }

    /// Inserts or updates the row for `root`.
    fn upsert(
        &self,
        transaction: &Transaction<'_>,
        root: &str,
        generation: &str,
        seen: f64,
    ) -> rusqlite::Result<()> {
        let name = truncate_chars(&self.item.name, MAX_NAME_CHARS);
        // Words can match folder names in the path (SRCH-008).
        let search_text = fold(&format!("{name} {}", display_path(&self.parent)));
        let size = self.item.size.and_then(|size| i64::try_from(size).ok());
        #[expect(clippy::cast_precision_loss, reason = "seconds since 1970 fit an f64 exactly")]
        let modified = self.item.modified.unwrap_or_default() as f64;
        transaction.execute(
            UPSERT_ENTRY,
            rusqlite::params![
                root,
                self.uri,
                self.parent,
                name,
                search_text,
                self.item.is_dir,
                self.item.is_hidden,
                size,
                modified,
                self.item.kind.as_str(),
                self.item.type_label,
                generation,
                seen,
            ],
        )?;
        Ok(())
    }
}

impl SearchIndex {
    /// Starts a scan of `root`: a new generation, status "Indexing".
    ///
    /// # Errors
    ///
    /// [`SearchError::NotEnabled`] when `root` is not an enabled root, and
    /// database errors.
    pub(crate) fn begin_scan(&self, root: &str) -> Result<ScanGeneration, SearchError> {
        let generation = ScanGeneration::new();
        let connection = self.connect()?;
        let changed = connection.execute(
            "UPDATE roots SET generation=?1, status=?2, scanned=0, error='' WHERE uri=?3 AND enabled=1",
            (generation.as_str(), RootStatus::Indexing.as_str(), root),
        )?;
        if changed != 1 {
            return Err(SearchError::NotEnabled);
        }
        if is_local_root(root) {
            self.compact().begin_scan(root, generation.as_str());
        }
        Ok(generation)
    }

    /// Stores a batch the scan with `generation` read below `root`, and
    /// returns how many entries were stored: none once a newer scan
    /// started or the root was disabled (`put_batch` in Python).
    ///
    /// # Errors
    ///
    /// [`SearchError::Location`] for an item URI that does not normalise,
    /// and database errors.
    pub(crate) fn store_scanned(
        &self,
        root: &str,
        generation: &ScanGeneration,
        items: &[ListedItem],
    ) -> Result<usize, SearchError> {
        // Full-disk scans must leave space for other applications and SQLite's WAL.
        const FREE_SPACE_RESERVE: u64 = 768 * 1024 * 1024;
        let space = rustix::fs::statvfs(self.directory()).map_err(|error| SearchError::Io {
            path: self.directory().to_owned(),
            error: error.into(),
        })?;
        if space.f_bavail.saturating_mul(space.f_frsize) < FREE_SPACE_RESERVE {
            return Err(SearchError::IndexSpaceLow);
        }
        if is_local_root(root) {
            let mut connection = self.connect()?;
            let transaction = begin_immediate(&mut connection)?;
            if current_generation(&transaction, root)?.as_deref() != Some(generation.as_str()) {
                return Ok(0);
            }
            let (stored_count, total_staged) =
                self.compact().store_scanned(root, generation.as_str(), items)?;
            let stored = i64::try_from(stored_count).unwrap_or(i64::MAX);
            transaction.execute("UPDATE roots SET scanned=scanned+?1 WHERE uri=?2", (stored, root))?;
            if !self.compact().has_root(root) {
                set_root_count(&transaction, root, total_staged)?;
            }
            transaction.commit()?;
            return Ok(stored_count);
        }
        let entries = entries_below(root, items)?;
        let mut connection = self.connect()?;
        let transaction = begin_immediate(&mut connection)?;
        // Safety rule "only the current scan writes": a scan that a newer
        // one replaced, or whose root was disabled, stores nothing.
        if current_generation(&transaction, root)?.as_deref() != Some(generation.as_str()) {
            return Ok(0);
        }
        let seen = unix_now();
        for entry in &entries {
            entry.upsert(&transaction, root, generation.as_str(), seen)?;
        }
        let stored = i64::try_from(entries.len()).unwrap_or(i64::MAX);
        transaction.execute("UPDATE roots SET scanned=scanned+?1 WHERE uri=?2", (stored, root))?;
        transaction.commit()?;
        Ok(entries.len())
    }

    /// Appends a local scan batch directly into `CompactStore` in RAM without
    /// opening a SQLite transaction per directory. Call [`flush_scan_progress`]
    /// periodically to check disk space, generation validity and persist
    /// `roots.scanned`.
    pub(crate) fn store_scanned_local_fast(
        &self,
        root: &str,
        generation: &ScanGeneration,
        items: &[ListedItem],
    ) -> Result<(usize, u64), SearchError> {
        self.compact().store_scanned(root, generation.as_str(), items)
    }

    /// Checks free disk space, verifies `generation` is still active and
    /// updates `roots.scanned` (and `root_counts` on initial scans) in one
    /// lightweight SQLite transaction.
    pub(crate) fn flush_scan_progress(
        &self,
        root: &str,
        generation: &ScanGeneration,
        scanned_total: usize,
        staged_total: u64,
    ) -> Result<bool, SearchError> {
        const FREE_SPACE_RESERVE: u64 = 768 * 1024 * 1024;
        let space = rustix::fs::statvfs(self.directory()).map_err(|error| SearchError::Io {
            path: self.directory().to_owned(),
            error: error.into(),
        })?;
        if space.f_bavail.saturating_mul(space.f_frsize) < FREE_SPACE_RESERVE {
            return Err(SearchError::IndexSpaceLow);
        }
        let mut connection = self.connect()?;
        let transaction = begin_immediate(&mut connection)?;
        if current_generation(&transaction, root)?.as_deref() != Some(generation.as_str()) {
            return Ok(false);
        }
        let scanned = i64::try_from(scanned_total).unwrap_or(i64::MAX);
        transaction.execute("UPDATE roots SET scanned=?1 WHERE uri=?2", (scanned, root))?;
        if !self.compact().has_root(root) {
            set_root_count(&transaction, root, staged_total)?;
        }
        transaction.commit()?;
        Ok(true)
    }

    /// Ends the scan with `generation`. A superseded scan changes nothing.
    ///
    /// # Errors
    ///
    /// Database errors.
    pub(crate) fn finish_scan(
        &self,
        root: &str,
        generation: &ScanGeneration,
        outcome: &ScanOutcome,
    ) -> Result<(), SearchError> {
        let mut connection = self.connect()?;
        let transaction = begin_immediate(&mut connection)?;
        if current_generation(&transaction, root)?.as_deref() != Some(generation.as_str()) {
            return Ok(());
        }
        let local = is_local_root(root);
        match outcome {
            // Safety rule "only a complete scan prunes" (SRCH-024): what
            // this scan did not see is gone only when it read everything.
            ScanOutcome::Complete => {
                if local {
                    let count = self.compact().finish_scan(root, generation.as_str(), true)?;
                    set_root_count(&transaction, root, count)?;
                    bump_revision(&transaction)?;
                    let scanned = i64::try_from(count).unwrap_or(i64::MAX);
                    transaction.execute(
                        "UPDATE roots SET updated=?1, status=?2, scanned=?3, error='' WHERE uri=?4",
                        (unix_now(), RootStatus::Ready.as_str(), scanned, root),
                    )?;
                } else {
                    transaction.execute(
                        "DELETE FROM entries WHERE root=?1 AND generation<>?2",
                        (root, generation.as_str()),
                    )?;
                    transaction.execute(
                        "UPDATE roots SET updated=?1, status=?2, error='' WHERE uri=?3",
                        (unix_now(), RootStatus::Ready.as_str(), root),
                    )?;
                }
            }
            ScanOutcome::Incomplete { error } => {
                if local {
                    let count = self.compact().finish_scan(root, generation.as_str(), false)?;
                    set_root_count(&transaction, root, count)?;
                    bump_revision(&transaction)?;
                    let scanned = i64::try_from(count).unwrap_or(i64::MAX);
                    transaction.execute(
                        "UPDATE roots SET status=?1, scanned=?2, error=?3 WHERE uri=?4",
                        (
                            RootStatus::Incomplete.as_str(),
                            scanned,
                            truncate_chars(error, MAX_ERROR_CHARS),
                            root,
                        ),
                    )?;
                } else {
                    transaction.execute(
                        "UPDATE roots SET status=?1, error=?2 WHERE uri=?3",
                        (
                            RootStatus::Incomplete.as_str(),
                            truncate_chars(error, MAX_ERROR_CHARS),
                            root,
                        ),
                    )?;
                }
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Makes the cached children of `folder` exactly `items` and returns the
    /// folders among them that were not cached as folders before, for the
    /// caller to read next (`replace_directory` in Python).
    ///
    /// Safety rule "never prune after a failed read": the caller passes
    /// only a complete listing. A deleted or renamed folder, or one that
    /// became a file, loses its cached descendants; the files themselves
    /// are never touched. Items outside `root` or not directly in `folder`
    /// are ignored. A listing whose root was cleared, reconfigured or
    /// rescanned while it was read is discarded inside the transaction.
    ///
    /// # Errors
    ///
    /// [`SearchError::Location`] for an item URI that does not normalise,
    /// and database errors.
    pub(crate) fn replace_folder_contents(
        &self,
        root: &IndexRoot,
        folder: &str,
        items: &[ListedItem],
        cancellable: &gio::Cancellable,
    ) -> Result<Vec<String>, SearchError> {
        let Some(generation) = &root.generation else {
            return Ok(Vec::new());
        };
        let children = children_of(&root.uri, folder, items)?;
        let mut connection = self.connect()?;
        let transaction = begin_immediate(&mut connection)?;
        check_cancelled(cancellable)?;
        // A clear, reconfiguration or new scan may have happened during the
        // listing, or while this writer waited for SQLite. Check the state
        // the listing belongs to under the same lock as its replacement.
        let is_current: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM roots
             WHERE uri=?1 AND enabled=1 AND generation=?2 AND include_hidden=?3)",
            (
                &root.uri,
                generation.as_str(),
                root.hidden_items == HiddenItems::Include,
            ),
            |row| row.get(0),
        )?;
        if !is_current {
            return Ok(Vec::new());
        }
        let root_uri = root.uri.as_str();
        let seen = unix_now();
        if is_local_root(root_uri) {
            let Some((new_folders, count)) =
                self.compact()
                    .replace_folder_contents(root_uri, generation.as_str(), folder, &children)?
            else {
                return Ok(Vec::new());
            };
            set_root_count(&transaction, root_uri, count)?;
            bump_revision(&transaction)?;
            transaction.execute("UPDATE roots SET last_event=?1 WHERE uri=?2", (seen, root_uri))?;
            check_cancelled(cancellable)?;
            transaction.commit()?;
            return Ok(new_folders);
        }
        let cached = cached_children(&transaction, root_uri, folder)?;
        for (uri, was_folder) in &cached {
            let still_a_folder = children.get(uri).is_some_and(|item| item.is_dir);
            if !children.contains_key(uri) || (*was_folder && !still_a_folder) {
                delete_subtree(&transaction, root_uri, uri)?;
            }
        }
        for (uri, item) in &children {
            let entry = StoredEntry::new(uri.clone(), folder.to_owned(), item);
            entry.upsert(&transaction, root_uri, generation.as_str(), seen)?;
        }
        transaction.execute("UPDATE roots SET last_event=?1 WHERE uri=?2", (seen, root_uri))?;
        check_cancelled(cancellable)?;
        transaction.commit()?;
        let new_folders = children
            .into_iter()
            .filter(|(uri, item)| item.is_dir && cached.get(uri) != Some(&true))
            .map(|(uri, _)| uri)
            .collect();
        Ok(new_folders)
    }

    /// Up to `limit` cached folders of `root` whose URIs sort after `after`,
    /// for the next batch of network checks (`directories` in Python).
    ///
    /// # Errors
    ///
    /// Database errors.
    pub(crate) fn cached_folders_after(
        &self,
        root: &str,
        after: &str,
        limit: usize,
    ) -> Result<Vec<String>, SearchError> {
        if is_local_root(root) {
            return Ok(self.compact().cached_folders_after(root, after, limit));
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let connection = self.connect()?;
        let mut statement = connection
            .prepare("SELECT uri FROM entries WHERE root=?1 AND is_dir=1 AND uri>?2 ORDER BY uri LIMIT ?3")?;
        let folders = statement.query_map((root, after, limit), |row| row.get(0))?;
        Ok(folders.collect::<rusqlite::Result<_>>()?)
    }
}

/// The rows for the indexable items strictly below `root`.
fn entries_below<'a>(root: &str, items: &'a [ListedItem]) -> Result<Vec<StoredEntry<'a>>, SearchError> {
    let mut entries = Vec::new();
    for item in items.iter().filter(|item| item.is_indexable()) {
        let uri = normalise(&item.uri)?;
        if uri == root || !is_at_or_below(&uri, root) {
            continue;
        }
        let parent = parent_uri(&uri);
        entries.push(StoredEntry::new(uri, parent, item));
    }
    Ok(entries)
}

/// The indexable items directly in `folder` below `root`, by canonical
/// URI. A later item with the same URI replaces an earlier one.
fn children_of<'a>(
    root: &str,
    folder: &str,
    items: &'a [ListedItem],
) -> Result<BTreeMap<String, &'a ListedItem>, SearchError> {
    let mut children = BTreeMap::new();
    for item in items.iter().filter(|item| item.is_indexable()) {
        let uri = normalise(&item.uri)?;
        let is_in_root = uri != root && is_at_or_below(&uri, root);
        if is_in_root && is_same_folder(&parent_uri(&uri), folder) {
            children.insert(uri, item);
        }
    }
    Ok(children)
}

/// The generation of `root` while it is enabled; `None` when it is
/// missing or disabled. An enabled root that was never scanned has the
/// empty generation.
fn current_generation(transaction: &Transaction<'_>, root: &str) -> rusqlite::Result<Option<String>> {
    transaction
        .query_row(
            "SELECT generation FROM roots WHERE uri=?1 AND enabled=1",
            [root],
            |row| row.get(0),
        )
        .optional()
}

/// The cached children of `folder`, with whether each was a folder.
fn cached_children(
    transaction: &Transaction<'_>,
    root: &str,
    folder: &str,
) -> rusqlite::Result<HashMap<String, bool>> {
    let mut statement = transaction.prepare("SELECT uri, is_dir FROM entries WHERE root=?1 AND parent=?2")?;
    let children = statement.query_map((root, folder), |row| Ok((row.get(0)?, row.get(1)?)))?;
    children.collect()
}

/// Deletes the cached entry `uri` and everything cached below it.
fn delete_subtree(transaction: &Transaction<'_>, root: &str, uri: &str) -> rusqlite::Result<()> {
    let prefix = folder_prefix(uri);
    // '/' is followed by '0' in SQLite's binary text order. This half-open
    // range therefore contains exactly the descendants, including encoded
    // and Unicode names, while using the existing (root, uri) index. A
    // substr predicate scanned the whole root for every removed child.
    let end = format!("{}0", uri.trim_end_matches('/'));
    transaction.execute("DELETE FROM entries WHERE root=?1 AND uri=?2", (root, uri))?;
    transaction.execute(
        "DELETE FROM entries WHERE root=?1 AND uri>=?2 AND uri<?3",
        (root, &prefix, &end),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::search::fixtures::{listed_file, ScannedShare, SHARE};

    /// Removing one child must not visit every other cached item. Count
    /// SQLite work instead of elapsed time so slow CI machines can verify
    /// that the URI index bounds the deletion.
    #[test]
    fn pruning_a_small_subtree_does_not_scan_unrelated_entries() {
        let share = ScannedShare::new();
        let items: Vec<_> = (0..4096)
            .map(|number| listed_file(SHARE, &format!("report-{number}.txt")))
            .collect();
        share.store(&items);
        let mut connection = share.index.connect().unwrap();
        let steps = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&steps);
        connection
            .progress_handler(
                1000,
                Some(move || {
                    observed.fetch_add(1000, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let transaction = begin_immediate(&mut connection).unwrap();

        delete_subtree(&transaction, SHARE, &items[0].uri).unwrap();

        let used = steps.load(Ordering::Relaxed);
        assert!(used < 10_000, "deleting one cached file took {used} SQLite steps");
        transaction.commit().unwrap();
        assert!(share.found_names("report-0.txt").is_empty());
    }
}
