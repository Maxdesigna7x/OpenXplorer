// SPDX-License-Identifier: AGPL-3.0-only
//! The database layout, shared with the Python app, and its upgrades.
//!
//! Ports the schema of `SearchIndex.__init__` in `v2.0.0:desktop/search_index.py`.
//! Both apps open the same `search.sqlite3`, so the tables, columns and
//! stored words are Python's. The additions for pinned folders (SRCH-040),
//! the `roots.pin_added` column with a default and the `index_migrations`
//! table, and for frequently opened folders, the `roots.frequent_added`
//! column and the `folder_visits` and `frequent_skipped` tables, are ones
//! the Python app reads past.

use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

use super::root::{RootStatus, SearchEngine};
use super::text::unix_now;

/// The tables and indexes of the first release.
const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS roots(
        uri TEXT PRIMARY KEY, label TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1,
        status TEXT NOT NULL DEFAULT 'Not indexed', updated REAL NOT NULL DEFAULT 0,
        scanned INTEGER NOT NULL DEFAULT 0, error TEXT NOT NULL DEFAULT '',
        generation TEXT NOT NULL DEFAULT '', include_hidden INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS entries(
        id INTEGER PRIMARY KEY, root TEXT NOT NULL, uri TEXT NOT NULL,
        parent TEXT NOT NULL, name TEXT NOT NULL, search_text TEXT NOT NULL,
        is_dir INTEGER NOT NULL, hidden INTEGER NOT NULL, size INTEGER,
        modified REAL NOT NULL, kind TEXT NOT NULL, type TEXT NOT NULL,
        generation TEXT NOT NULL, seen REAL NOT NULL,
        UNIQUE(root,uri));
    DROP INDEX IF EXISTS entries_root_uri;
    CREATE INDEX IF NOT EXISTS entries_parent ON entries(parent);
    CREATE TABLE IF NOT EXISTS index_requests (key TEXT PRIMARY KEY, kind TEXT, uri TEXT, created REAL);
    CREATE TABLE IF NOT EXISTS index_migrations(name TEXT PRIMARY KEY, applied REAL NOT NULL);
    CREATE TABLE IF NOT EXISTS index_options(name TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS folder_visits(uri TEXT PRIMARY KEY, score REAL NOT NULL, updated REAL NOT NULL);
    CREATE TABLE IF NOT EXISTS frequent_skipped(uri TEXT PRIMARY KEY, skipped REAL NOT NULL);
";

/// A durable revision shared by independent processes. Triggers also
/// observe writers from older releases, which know nothing of this table.
/// Metadata changes count even when names, counts and timestamps stay the
/// same. Bookkeeping-only writes do not invalidate searches.
const CONTENT_REVISION: &str = "
    CREATE TABLE IF NOT EXISTS cache_revision(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision INTEGER NOT NULL);
    INSERT OR IGNORE INTO cache_revision(singleton, revision) VALUES(1, 0);
    CREATE TRIGGER IF NOT EXISTS cache_entry_insert AFTER INSERT ON entries BEGIN
        UPDATE cache_revision SET revision=revision+1 WHERE singleton=1; END;
    CREATE TRIGGER IF NOT EXISTS cache_entry_delete AFTER DELETE ON entries BEGIN
        UPDATE cache_revision SET revision=revision+1 WHERE singleton=1; END;
    CREATE TRIGGER IF NOT EXISTS cache_entry_update AFTER UPDATE ON entries
        WHEN old.root IS NOT new.root OR old.uri IS NOT new.uri OR old.parent IS NOT new.parent
          OR old.name IS NOT new.name OR old.search_text IS NOT new.search_text
          OR old.is_dir IS NOT new.is_dir OR old.hidden IS NOT new.hidden OR old.size IS NOT new.size
          OR old.modified IS NOT new.modified OR old.kind IS NOT new.kind OR old.type IS NOT new.type BEGIN
        UPDATE cache_revision SET revision=revision+1 WHERE singleton=1; END;
    CREATE TRIGGER IF NOT EXISTS cache_root_insert AFTER INSERT ON roots BEGIN
        UPDATE cache_revision SET revision=revision+1 WHERE singleton=1; END;
    CREATE TRIGGER IF NOT EXISTS cache_root_delete AFTER DELETE ON roots BEGIN
        UPDATE cache_revision SET revision=revision+1 WHERE singleton=1; END;
    CREATE TRIGGER IF NOT EXISTS cache_root_update AFTER UPDATE ON roots
        WHEN old.uri IS NOT new.uri OR old.enabled IS NOT new.enabled
          OR old.generation IS NOT new.generation OR old.include_hidden IS NOT new.include_hidden
          OR old.status IS NOT new.status OR old.updated IS NOT new.updated BEGIN
        UPDATE cache_revision SET revision=revision+1 WHERE singleton=1; END;
";

/// How many entries each root holds, kept exact by the triggers below.
///
/// Counting one root's entries reads its whole index range: a root with a
/// million entries costs about a second of CPU per count, and the app reads
/// the roots every five seconds and after every change while it shows a
/// window. The triggers make that one row instead, and they also observe
/// writers from older releases, which know nothing of this table. A row
/// follows the entries, not the root: it goes with a root's last entry, so
/// entries a writer leaves behind are still counted if the root comes back,
/// and nothing of a removed root stays once its entries are gone.
const ROOT_COUNTS: &str = "
    CREATE TABLE IF NOT EXISTS root_counts(root TEXT PRIMARY KEY, entries INTEGER NOT NULL);
    CREATE TRIGGER IF NOT EXISTS root_count_insert AFTER INSERT ON entries BEGIN
        INSERT INTO root_counts(root, entries) VALUES(new.root, 1)
        ON CONFLICT(root) DO UPDATE SET entries=entries+1; END;
    CREATE TRIGGER IF NOT EXISTS root_count_delete AFTER DELETE ON entries BEGIN
        UPDATE root_counts SET entries=entries-1 WHERE root=old.root;
        DELETE FROM root_counts WHERE root=old.root AND entries<=0; END;
    CREATE TRIGGER IF NOT EXISTS root_count_move AFTER UPDATE OF root ON entries
        WHEN old.root IS NOT new.root BEGIN
        UPDATE root_counts SET entries=entries-1 WHERE root=old.root;
        DELETE FROM root_counts WHERE root=old.root AND entries<=0;
        INSERT INTO root_counts(root, entries) VALUES(new.root, 1)
        ON CONFLICT(root) DO UPDATE SET entries=entries+1; END;
";

/// The name [`ROOT_COUNTS`] is recorded under once every cached entry was
/// counted into it.
const ROOT_COUNTS_MIGRATION: &str = "root-counts";

/// Migration that moves local roots (`file:///`) out of SQLite `entries` into
/// the compact binary snapshot (`search-index.oxdb`) and reclaims disk space.
const COMPACT_LOCAL_MIGRATION: &str = "compact-local-index-v1";

/// Counts the entries a database an older release wrote already holds.
const COUNT_EXISTING_ENTRIES: &str = "
    INSERT OR REPLACE INTO root_counts(root, entries)
        SELECT root, count(*) FROM entries GROUP BY root;
";

/// Columns added to `roots` after the first release, with their
/// declarations (SRCH-034). `pin_added` marks roots added because their
/// folder is pinned (SRCH-040), `frequent_added` roots added because their
/// folder is opened often.
const ADDED_ROOT_COLUMNS: [(&str, &str); 7] = [
    ("update_mode", "TEXT NOT NULL DEFAULT 'Not watching'"),
    ("watch_count", "INTEGER NOT NULL DEFAULT 0"),
    ("watch_error", "TEXT NOT NULL DEFAULT ''"),
    ("last_event", "REAL NOT NULL DEFAULT 0"),
    ("pin_added", "INTEGER NOT NULL DEFAULT 0"),
    ("frequent_added", "INTEGER NOT NULL DEFAULT 0"),
    ("auto_disk_added", "INTEGER NOT NULL DEFAULT 0"),
];

/// The trigram full-text index over `entries.search_text`.
const FULL_TEXT_TABLE: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS names_fts USING \
    fts5(search_text,content='entries',content_rowid='id',tokenize='trigram')";

/// Triggers that keep the full-text index in step with `entries`.
const FULL_TEXT_TRIGGERS: &str = "
    CREATE TRIGGER IF NOT EXISTS names_insert AFTER INSERT ON entries BEGIN
        INSERT INTO names_fts(rowid,search_text) VALUES(new.id,new.search_text); END;
    CREATE TRIGGER IF NOT EXISTS names_delete AFTER DELETE ON entries BEGIN
        INSERT INTO names_fts(names_fts,rowid,search_text) VALUES('delete',old.id,old.search_text); END;
    CREATE TRIGGER IF NOT EXISTS names_update AFTER UPDATE OF search_text ON entries
        WHEN old.search_text<>new.search_text BEGIN
        INSERT INTO names_fts(names_fts,rowid,search_text) VALUES('delete',old.id,old.search_text);
        INSERT INTO names_fts(rowid,search_text) VALUES(new.id,new.search_text); END;
";

/// Fills the full-text index from every row of `entries`.
const REBUILD_FULL_TEXT: &str = "INSERT INTO names_fts(names_fts) VALUES('rebuild')";

/// The message a recovered root shows.
const INTERRUPTED_MESSAGE: &str = "Refresh to finish the interrupted scan.";

/// Creates missing tables, adds missing columns and returns the matching
/// engine this SQLite supports.
///
/// Runs in one immediate transaction, so two processes opening an older
/// database at once cannot both add the same column.
///
/// # Errors
///
/// Any SQLite error other than a missing FTS5 module or trigram tokenizer.
pub(super) fn prepare(connection: &mut Connection) -> rusqlite::Result<SearchEngine> {
    // WAL gives readers their own snapshot, so a search never waits for a
    // scan that is writing (`search_index.py`: SMB latency cannot block a
    // query). The mode is stored in the file, so it is set once here.
    connection.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute_batch(TABLES)?;
    add_missing_root_columns(&transaction)?;
    transaction.execute_batch(CONTENT_REVISION)?;
    transaction.execute_batch(ROOT_COUNTS)?;
    count_existing_entries(&transaction)?;
    let needs_vacuum = migrate_legacy_local_entries(&transaction)?;
    let engine = create_full_text_index(&transaction)?;
    transaction.commit()?;
    if needs_vacuum {
        let _ = connection.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);");
    }
    Ok(engine)
}

/// Removes legacy local (`file:///`) rows from SQLite `entries` once so the
/// compact binary store owns them and disk space is reclaimed.
fn migrate_legacy_local_entries(transaction: &Transaction<'_>) -> rusqlite::Result<bool> {
    let migrated: bool = transaction.query_row(
        "SELECT count(*) > 0 FROM index_migrations WHERE name=?1",
        [COMPACT_LOCAL_MIGRATION],
        |row| row.get(0),
    )?;
    if migrated {
        return Ok(false);
    }
    let has_legacy_local: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM entries WHERE root LIKE 'file:///%')",
        (),
        |row| row.get(0),
    )?;
    if has_legacy_local {
        // Drop FTS5 triggers and virtual table first so deleting millions of
        // legacy local rows does not run millions of FTS5 delete triggers.
        // `create_full_text_index` recreates and rebuilds it for any remaining
        // non-local (e.g. SMB) entries.
        transaction.execute_batch(
            "DROP TRIGGER IF EXISTS names_insert;
             DROP TRIGGER IF EXISTS names_delete;
             DROP TRIGGER IF EXISTS names_update;
             DROP TABLE IF EXISTS names_fts;",
        )?;
        transaction.execute("DELETE FROM entries WHERE root LIKE 'file:///%'", ())?;
        transaction.execute("DELETE FROM root_counts WHERE root LIKE 'file:///%'", ())?;
        transaction.execute(
            "UPDATE roots SET status=?1, updated=0, scanned=0, generation='', error=''
             WHERE uri LIKE 'file:///%' AND enabled=1",
            [RootStatus::NotIndexed.as_str()],
        )?;
    }
    transaction.execute(
        "INSERT OR IGNORE INTO index_migrations(name, applied) VALUES(?1, ?2)",
        (COMPACT_LOCAL_MIGRATION, unix_now()),
    )?;
    Ok(has_legacy_local)
}

/// Marks roots left "Indexing" or "Queued" by a stopped application as
/// "Interrupted" (SRCH-025).
///
/// Safety rule "only the index owner recovers": a second process opening
/// a folder must not mark a live scan interrupted, so only the elected
/// owner calls this (`recover_interrupted` in `search_index.py`).
///
/// # Errors
///
/// The database's error.
pub(super) fn recover_interrupted(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE roots SET status=?1, error=?2 WHERE status IN (?3, ?4)",
        (
            RootStatus::Interrupted.as_str(),
            INTERRUPTED_MESSAGE,
            RootStatus::Indexing.as_str(),
            RootStatus::Queued.as_str(),
        ),
    )?;
    Ok(())
}

/// Counts the entries a database an older release wrote already holds, once
/// per database: the triggers count what is written after they exist.
fn count_existing_entries(transaction: &Transaction<'_>) -> rusqlite::Result<()> {
    let is_counted: bool = transaction.query_row(
        "SELECT count(*) > 0 FROM index_migrations WHERE name=?1",
        [ROOT_COUNTS_MIGRATION],
        |row| row.get(0),
    )?;
    if is_counted {
        return Ok(());
    }
    transaction.execute_batch(COUNT_EXISTING_ENTRIES)?;
    transaction.execute(
        "INSERT OR IGNORE INTO index_migrations(name, applied) VALUES(?1, ?2)",
        (ROOT_COUNTS_MIGRATION, unix_now()),
    )?;
    Ok(())
}

/// Adds the [`ADDED_ROOT_COLUMNS`] an older database lacks.
fn add_missing_root_columns(transaction: &Transaction<'_>) -> rusqlite::Result<()> {
    let existing = root_columns(transaction)?;
    for (column, declaration) in ADDED_ROOT_COLUMNS {
        if existing.iter().any(|name| name == column) {
            continue;
        }
        transaction.execute(
            &format!("ALTER TABLE roots ADD COLUMN {column} {declaration}"),
            (),
        )?;
    }
    Ok(())
}

/// The names of the columns `roots` has now.
fn root_columns(transaction: &Transaction<'_>) -> rusqlite::Result<Vec<String>> {
    let mut statement = transaction.prepare("SELECT name FROM pragma_table_info('roots')")?;
    let names = statement.query_map((), |row| row.get(0))?;
    names.collect()
}

/// Creates the trigram index and its triggers; falls back to substring
/// matching when this SQLite has no FTS5 or no trigram tokenizer.
///
/// A database created where FTS5 was missing already holds entries a new
/// index does not know. The triggers index rows only as they change, and
/// a rescan leaves unchanged names unchanged, so those entries would never
/// match a word of three or more characters again. Python had this gap;
/// here a new index is built from the existing entries at once.
fn create_full_text_index(transaction: &Transaction<'_>) -> rusqlite::Result<SearchEngine> {
    let is_new = !has_full_text_table(transaction)?;
    match transaction.execute(FULL_TEXT_TABLE, ()) {
        Ok(_) => {}
        Err(error) if is_missing_feature(&error) => return Ok(SearchEngine::SubstringFallback),
        Err(error) => return Err(error),
    }
    transaction.execute_batch(FULL_TEXT_TRIGGERS)?;
    if is_new {
        transaction.execute(REBUILD_FULL_TEXT, ())?;
    }
    Ok(SearchEngine::Trigram)
}

/// Whether the database has the full-text table already.
fn has_full_text_table(transaction: &Transaction<'_>) -> rusqlite::Result<bool> {
    transaction.query_row(
        "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name='names_fts'",
        (),
        |row| row.get(0),
    )
}

/// "no such module: fts5" and "no such tokenizer: trigram" are generic
/// SQLite errors; busy or I/O errors are not and are reported instead.
fn is_missing_feature(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(ErrorCode::Unknown)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::search::fixtures::{found_names, root_state, SHARE};
    use crate::search::index::SearchIndex;
    use crate::search::requests::IndexRequest;
    use crate::search::root::UpdateMode;

    /// A database of the first release: no monitoring columns, no request
    /// table and no full-text index, holding one cached file.
    const FIRST_RELEASE_DATABASE: &str = r"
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
        INSERT INTO roots(uri, label, status, updated) VALUES('smb://nas/share', 'share', 'Ready', 1700000000);
        INSERT INTO entries(root, uri, parent, name, search_text, is_dir, hidden, size, modified, kind, type,
                            generation, seen)
            VALUES('smb://nas/share', 'smb://nas/share/bank.pdf', 'smb://nas/share', 'bank.pdf',
                   'bank.pdf \\nas\share', 0, 0, 12, 1, 'file', 'File', 'first', 1700000000);
    ";

    /// A temporary cache directory holding [`FIRST_RELEASE_DATABASE`].
    fn first_release_cache() -> TempDir {
        let directory = tempfile::tempdir().unwrap();
        let connection = rusqlite::Connection::open(directory.path().join("search.sqlite3")).unwrap();
        connection.execute_batch(FIRST_RELEASE_DATABASE).unwrap();
        directory
    }

    /// parity: SRCH-034
    #[test]
    fn an_older_database_is_upgraded_in_place() {
        let directory = first_release_cache();

        let index = SearchIndex::open(directory.path()).unwrap();

        let root = root_state(&index, SHARE);
        assert_eq!(root.update_mode, UpdateMode::NotWatching);
        assert_eq!(root.watch_count, 0);
        assert_eq!(root.entry_count, 1);
        let request = IndexRequest::Refresh {
            root: SHARE.to_owned(),
        };
        index.enqueue(&request).unwrap();
        assert_eq!(index.drain_requests().unwrap(), [request]);
    }

    /// A new full-text index is built from the entries already cached, so
    /// they match words of three or more characters at once.
    ///
    /// parity: SRCH-010, SRCH-034
    #[test]
    fn entries_cached_before_the_full_text_index_are_found() {
        let directory = first_release_cache();

        let index = SearchIndex::open(directory.path()).unwrap();

        assert_eq!(found_names(&index, "bank"), ["bank.pdf"]);
        assert_eq!(found_names(&index, "ba"), ["bank.pdf"]);
    }

    /// The revision works after upgrading an old cache, across independent
    /// handles, even if a writer preserves counts and every timestamp.
    #[test]
    fn content_revisions_notice_same_count_same_time_external_changes() {
        let directory = first_release_cache();
        let owner = SearchIndex::open(directory.path()).unwrap();
        let follower = SearchIndex::open(directory.path()).unwrap();
        let before = follower.status().unwrap();
        let connection = owner.connect().unwrap();

        connection
            .execute(
                "UPDATE entries SET name='plan.pdf', search_text='plan.pdf' WHERE name='bank.pdf'",
                (),
            )
            .unwrap();

        let after = follower.status().unwrap();
        assert_eq!(
            before.roots, after.roots,
            "counts, times and generations are unchanged"
        );
        assert!(after.contents_revision > before.contents_revision);
        assert_eq!(found_names(&follower, "plan"), ["plan.pdf"]);
        assert_eq!(
            follower.status().unwrap().contents_revision,
            after.contents_revision
        );
        connection
            .execute("UPDATE roots SET watch_count=watch_count+1", ())
            .unwrap();
        assert_eq!(
            follower.status().unwrap().contents_revision,
            after.contents_revision,
            "monitoring alone does not rerun searches"
        );
        drop(connection);
        drop(owner);
        drop(follower);
        let reopened = SearchIndex::open(directory.path()).unwrap();
        assert_eq!(
            reopened.status().unwrap().contents_revision,
            after.contents_revision
        );
    }

    /// Opening an upgraded database again changes nothing.
    ///
    /// parity: SRCH-034
    #[test]
    fn opening_an_upgraded_database_again_keeps_it() {
        let directory = first_release_cache();
        drop(SearchIndex::open(directory.path()).unwrap());

        let index = SearchIndex::open(directory.path()).unwrap();

        assert_eq!(found_names(&index, "bank"), ["bank.pdf"]);
        assert_eq!(root_state(&index, SHARE).entry_count, 1);
    }
}
