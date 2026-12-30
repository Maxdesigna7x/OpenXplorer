// SPDX-License-Identifier: AGPL-3.0-only
//! Immutable compressed base plus an ordered log of complete directory listings.
//! SQLite commits one segment atomically. Readers use a single read transaction
//! and request a bounded read-only mapping of the database pages. The decoded
//! search arenas are still ordinary Rust values. A full scan or compaction
//! publishes a fresh database by rename. No persistent WAL or SHM is needed.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;

use flate2::{read::DeflateDecoder, write::DeflateEncoder, Compression};
use rusqlite::{Connection, OpenFlags};

use super::{CompactRoot, ListedItem, RootBuilder, SearchError};
use crate::private_storage::validate_sqlite_files;

type Roots = BTreeMap<String, Arc<CompactRoot>>;
const MAX_SEGMENTS: i64 = 128;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const SQLITE: &[u8; 16] = b"SQLite format 3\0";

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid local index segment")
}

fn open(path: &Path) -> Result<Connection, SearchError> {
    validate_sqlite_files(path)?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA mmap_size=67108864;")?;
    Ok(db)
}

/// The caller owns a private, unpublished temporary file.
pub(super) fn create(path: &Path, base: &[u8]) -> Result<(), SearchError> {
    let db = open(path)?;
    db.execute_batch(
        "PRAGMA page_size=1024; PRAGMA journal_mode=DELETE;
        BEGIN IMMEDIATE;
        CREATE TABLE segments(seq INTEGER PRIMARY KEY, payload BLOB NOT NULL, crc INTEGER NOT NULL);",
    )?;
    db.execute(
        "INSERT INTO segments VALUES(0,?1,?2)",
        (base, crc32fast::hash(base)),
    )?;
    db.execute_batch("COMMIT")?;
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Delta {
    root: String,
    generation: String,
    folder: String,
    seen: u64,
    items: Vec<ListedItem>,
}

/// False requests compaction, including the first write to a legacy snapshot.
pub(super) fn append(
    path: &Path,
    root: &CompactRoot,
    folder: &str,
    children: &BTreeMap<String, &ListedItem>,
) -> Result<bool, SearchError> {
    if children.len() > 32768 || !is_segmented(path).unwrap_or(false) {
        return Ok(false);
    }
    let mut db = open(path)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (seq, bytes): (i64, i64) = tx.query_row(
        "SELECT max(seq),coalesce(sum(length(payload)),0) FROM segments",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let base: i64 = tx.query_row("SELECT length(payload) FROM segments WHERE seq=0", [], |r| {
        r.get(0)
    })?;
    if seq >= MAX_SEGMENTS || bytes.saturating_sub(base).unsigned_abs() >= MAX_BYTES {
        return Ok(false);
    }
    let delta = Delta {
        root: root.uri.clone(),
        generation: root.generation.clone(),
        seen: root.seen,
        folder: folder.to_owned(),
        items: children
            .iter()
            .map(|(uri, item)| {
                let mut saved = (*item).clone();
                saved.uri.clone_from(uri);
                saved.type_label.clear();
                saved
            })
            .collect(),
    };
    let Ok(raw) = serde_json::to_vec(&delta) else {
        return Ok(false);
    };
    if raw.len() as u64 > MAX_BYTES {
        return Ok(false);
    }
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
    let payload = encoder
        .write_all(&raw)
        .and_then(|()| encoder.finish())
        .map_err(|error| SearchError::Io {
            path: path.to_owned(),
            error,
        })?;
    tx.execute(
        "INSERT INTO segments VALUES(?1,?2,?3)",
        (seq + 1, &payload, crc32fast::hash(&payload)),
    )?;
    tx.commit()?;
    Ok(true)
}

pub(super) fn is_segmented(path: &Path) -> io::Result<bool> {
    let mut header = [0; 16];
    let mut file =
        crate::private_storage::private_file(path, Default::default()).map_err(io::Error::other)?;
    file.read_exact(&mut header)?;
    Ok(&header == SQLITE)
}

pub(super) fn load(path: &Path) -> io::Result<Roots> {
    let mut db = open(path).map_err(io::Error::other)?;
    let tx = db.transaction().map_err(io::Error::other)?;
    let mut statement = tx
        .prepare("SELECT seq,payload,crc FROM segments ORDER BY seq")
        .map_err(io::Error::other)?;
    let mut rows = statement.query([]).map_err(io::Error::other)?;
    let mut roots = None;
    let mut updates = BTreeMap::<String, RootBuilder>::new();
    let mut expected = 0_i64;
    while let Some(row) = rows.next().map_err(io::Error::other)? {
        let seq: i64 = row.get(0).map_err(io::Error::other)?;
        let blob = row
            .get_ref(1)
            .map_err(io::Error::other)?
            .as_blob()
            .map_err(io::Error::other)?;
        if seq != expected
            || seq > MAX_SEGMENTS
            || crc32fast::hash(blob) != row.get::<_, u32>(2).map_err(io::Error::other)?
        {
            return Err(invalid());
        }
        expected += 1;
        if seq == 0 {
            roots = Some(super::decode_snapshot(blob)?);
            continue;
        }
        let mut raw = Vec::new();
        DeflateDecoder::new(blob)
            .take(MAX_BYTES + 1)
            .read_to_end(&mut raw)?;
        if raw.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let delta: Delta = serde_json::from_slice(&raw).map_err(|_| invalid())?;
        let root = roots
            .as_ref()
            .and_then(|map| map.get(&delta.root))
            .ok_or_else(invalid)?;
        if delta.generation != root.generation
            || !super::is_at_or_below(&delta.folder, &delta.root)
            || delta.items.iter().any(|item| {
                !item.is_indexable() || !super::is_same_folder(&super::parent_uri(&item.uri), &delta.folder)
            })
        {
            return Err(invalid());
        }
        let builder = updates
            .entry(delta.root)
            .or_insert_with(|| RootBuilder::from_compact(root, &delta.generation, delta.seen));
        builder.seen = delta.seen;
        let children = delta.items.iter().map(|item| (item.uri.clone(), item)).collect();
        builder
            .replace_folder(&delta.folder, &children)
            .map_err(|_| invalid())?;
    }
    let mut roots = roots.ok_or_else(invalid)?;
    for (uri, builder) in updates {
        roots.insert(uri, Arc::new(builder.finalize().map_err(|_| invalid())?));
    }
    Ok(roots)
}
