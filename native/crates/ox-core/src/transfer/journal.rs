// SPDX-License-Identifier: AGPL-3.0-only
//! The transfer journal: what a copy or move has done so far, kept on disk
//! while it runs, so that one the app never finished (a crash, a kill, a
//! power cut) can be resumed on the next start.
//!
//! Windows 11 File Explorer forgets an interrupted copy. Resuming one is a
//! quality-of-life feature the owner keeps in Pure Windows mode
//! (`native/docs/ui-spec.md` §1.2, rule 2): nothing changes while a copy
//! runs, and the "Unfinished file operation" question after a crash
//! offers Resume, Discard staging and Later.
//!
//! One journal is one JSON file, `<id>.json`, in
//! `$XDG_CACHE_HOME/winspace/transfer-journal/`, beside a lock file,
//! `<id>.lock`, that the run holds (`flock`) while it lives. A journal
//! whose lock can be taken belongs to a run that never finished; a lock,
//! unlike a process id, also tells that inside the Flatpak's own process
//! namespace and after a reboot. The JSON is replaced atomically (a
//! private temporary file, flushed, renamed over it), so a reader sees
//! the old or the new journal, never a mix, and it is read as untrusted
//! input: bounded in size, at most [`MAX_ENTRIES`] items, and checked
//! before anything acts on it.
//!
//! It records:
//!
//! - the request: copy or move, the destination folder and the items;
//! - the items that ended (copied, moved, skipped or failed), which a
//!   resumed run leaves out;
//! - the item being copied: its private staging folder, and for a regular
//!   file of [`RESUMABLE_SIZE`] or more, what the original was (size,
//!   modification time, identity) and a checkpoint: an offset the copy
//!   in staging has safely reached, and the BLAKE3 digest of the
//!   [`TAIL_BLOCK`] bytes before it. A checkpoint is taken every
//!   [`CHECKPOINT_BYTES`], at most once per [`SAVE_INTERVAL`], after the
//!   copy is written out to its drive, so the bytes it vouches for are
//!   there after a power cut.
//!
//! A resumed run ([`ResumePoint`]) takes the interrupted file's staging
//! back and appends to the copy only where everything still matches: the
//! original is the file it was (`NodeInfo::still_describes`), the copy
//! holds at least the checkpoint's bytes, and the block before the
//! checkpoint has the recorded digest both in the copy and in the
//! original. Otherwise that file is copied again from its start. Only
//! local destinations append in place; on shares and devices a resumed
//! run copies whole files again, and leaves out the ones that ended.
//!
//! "Discard staging" removes only the staging folder the journal names,
//! inside its destination, under the engine's own staging name, and,
//! locally, only while it is still the folder the engine created. It is
//! refused for a move: its staging may hold the only copy of an item.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gio::prelude::*;
use serde::{Deserialize, Serialize};

use super::cancellation::Cancellation;
use super::error::TransferError;
use super::names::is_own_staging_name;
use super::node::{ItemIdentity, Node, NodeInfo, NodeKind};
use super::request::MAX_ITEMS;
use super::staging::{discard_stage, StagingPlace};
use super::types::TransferMode;
use crate::gio_node::GioNode;
use crate::private_storage::{
    private_directory, private_file, read_limited_text, replace_file_atomically, PrivateFileOptions,
};
use crate::random::{random_hex, NAME_BYTES};

/// One mebibyte.
const MIB: u64 = 1024 * 1024;

/// The smallest file a resumed run continues part way: smaller files are
/// copied again whole, which costs less than checkpointing them.
pub const RESUMABLE_SIZE: u64 = 16 * MIB;

/// How far a copy goes between two checkpoints, at least.
pub const CHECKPOINT_BYTES: u64 = 8 * MIB;

/// The block before a checkpoint whose digest a resumed run compares, in
/// the copy and in the original.
pub const TAIL_BLOCK: u64 = 64 * 1024;

/// [`TAIL_BLOCK`] as a buffer length.
const TAIL_BLOCK_LEN: usize = 64 * 1024;

/// The most items a journal records: the most one run takes.
pub const MAX_ENTRIES: usize = MAX_ITEMS;

/// The least time between two saves of a journal, and between two
/// checkpoints. A journal of many items waits longer: one more second per
/// 10,000 items, so saving it never takes much of the copy's time. An item
/// that ended within the interval before a crash may be copied again by
/// the resumed run, which then asks about its name as any paste does.
pub const SAVE_INTERVAL: Duration = Duration::from_secs(1);

/// The largest journal read back: 100,000 long URIs fit.
const MAX_JOURNAL_BYTES: u64 = 64 * MIB;

/// The journal format this version writes and reads.
const VERSION: u32 = 1;

/// The suffix of a journal's JSON file.
const JSON_SUFFIX: &str = ".json";

/// The suffix of a journal's lock file.
const LOCK_SUFFIX: &str = ".lock";

/// Copy or move, as the journal stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum JournalMode {
    Copy,
    Move,
}

impl JournalMode {
    /// The journal's mode for `mode`; `None` for Trash and delete, which
    /// stage nothing to resume.
    fn of(mode: TransferMode) -> Option<Self> {
        match mode {
            TransferMode::Copy => Some(JournalMode::Copy),
            TransferMode::Move => Some(JournalMode::Move),
            TransferMode::Trash | TransferMode::Delete => None,
        }
    }

    /// The transfer mode.
    fn mode(self) -> TransferMode {
        match self {
            JournalMode::Copy => TransferMode::Copy,
            JournalMode::Move => TransferMode::Move,
        }
    }
}

/// An item's identity as the journal stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentityRecord {
    device: u64,
    inode: u64,
}

impl From<ItemIdentity> for IdentityRecord {
    fn from(identity: ItemIdentity) -> Self {
        Self {
            device: identity.device,
            inode: identity.inode,
        }
    }
}

impl From<IdentityRecord> for ItemIdentity {
    fn from(record: IdentityRecord) -> Self {
        Self {
            device: record.device,
            inode: record.inode,
        }
    }
}

/// A modification time as the journal stores it: after the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TimeRecord {
    seconds: u64,
    nanos: u32,
}

impl TimeRecord {
    /// `time`, or `None` before the epoch, which is then not compared.
    fn of(time: SystemTime) -> Option<Self> {
        let since = time.duration_since(UNIX_EPOCH).ok()?;
        Some(Self {
            seconds: since.as_secs(),
            nanos: since.subsec_nanos(),
        })
    }

    /// The time, or `None` when it is out of range.
    fn time(self) -> Option<SystemTime> {
        if self.nanos >= 1_000_000_000 {
            return None;
        }
        UNIX_EPOCH.checked_add(Duration::new(self.seconds, self.nanos))
    }
}

/// Where a big file's copy has safely got to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointRecord {
    /// The bytes of the copy written out to its drive.
    offset: u64,
    /// The BLAKE3 digest, in hex, of the [`TAIL_BLOCK`] bytes before
    /// `offset`.
    tail: String,
}

/// The regular file being copied as the item itself, at least
/// [`RESUMABLE_SIZE`] bytes: what the original was when its copy began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileRecord {
    size: u64,
    #[serde(default)]
    modified: Option<TimeRecord>,
    #[serde(default)]
    identity: Option<IdentityRecord>,
    #[serde(default)]
    checkpoint: Option<CheckpointRecord>,
}

/// The item being copied or moved when the journal was saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ActiveRecord {
    /// Its index in the request's items.
    item: u32,
    /// The URI of its private staging folder, once it has one.
    #[serde(default)]
    staging: Option<String>,
    /// That folder's identity, recorded when the engine made it private.
    #[serde(default)]
    staging_identity: Option<IdentityRecord>,
    /// The file being copied, when the item is a big regular file.
    #[serde(default)]
    file: Option<FileRecord>,
}

/// One journal, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    version: u32,
    mode: JournalMode,
    /// The folder the items go into.
    destination: String,
    /// The items the user asked for, in order.
    items: Vec<String>,
    /// The indices of the items that ended, in the order they did.
    #[serde(default)]
    settled: Vec<u32>,
    /// What the runs measured they write, when they measured it.
    #[serde(default)]
    total_bytes: Option<u64>,
    /// The bytes written so far.
    #[serde(default)]
    copied_bytes: u64,
    /// The bytes written when the last item ended: what the ended items
    /// wrote, which a resumed run does not write again.
    #[serde(default)]
    settled_bytes: u64,
    /// The item being copied.
    #[serde(default)]
    active: Option<ActiveRecord>,
}

impl Record {
    /// True when nothing in the record contradicts the rules a journal
    /// written by this app keeps. A journal is untrusted input: a damaged
    /// or planted one is removed rather than acted on.
    fn is_valid(&self) -> bool {
        let count = self.items.len();
        let indices_valid = self
            .settled
            .iter()
            .all(|index| usize::try_from(*index).is_ok_and(|index| index < count));
        self.version == VERSION
            && (1..=MAX_ENTRIES).contains(&count)
            && self.settled.len() <= count
            && indices_valid
            && !self.destination.is_empty()
            && self.items.iter().all(|item| !item.is_empty())
            && self
                .active
                .as_ref()
                .is_none_or(|active| active.is_valid(count, &self.destination))
    }
}

impl ActiveRecord {
    /// True when the item is one of `count` and its staging is the
    /// engine's own, directly inside `destination`.
    fn is_valid(&self, count: usize, destination: &str) -> bool {
        if usize::try_from(self.item).map_or(true, |item| item >= count) {
            return false;
        }
        let Some(staging) = &self.staging else {
            return self.file.is_none() && self.staging_identity.is_none();
        };
        if !is_staging_in(staging, destination) {
            return false;
        }
        self.file.as_ref().is_none_or(FileRecord::is_valid)
    }
}

impl FileRecord {
    /// True for a file resumable in size whose checkpoint lies inside it.
    fn is_valid(&self) -> bool {
        let time_valid = self.modified.is_none_or(|time| time.time().is_some());
        let checkpoint_valid = self.checkpoint.as_ref().is_none_or(|checkpoint| {
            checkpoint.offset >= TAIL_BLOCK
                && checkpoint.offset <= self.size
                && blake3::Hash::from_hex(&checkpoint.tail).is_ok()
        });
        self.size >= RESUMABLE_SIZE && time_valid && checkpoint_valid
    }

    /// What the original was.
    fn info(&self) -> NodeInfo {
        NodeInfo {
            kind: NodeKind::File,
            size: self.size,
            mode: None,
            modified: self.modified.and_then(TimeRecord::time),
            identity: self.identity.map(ItemIdentity::from),
        }
    }
}

/// True when `staging` is a staging name of the engine's own, directly
/// inside the folder `destination`.
fn is_staging_in(staging: &str, destination: &str) -> bool {
    let file = gio::File::for_uri(staging);
    let own_name = file
        .basename()
        .and_then(|name| name.to_str().map(is_own_staging_name))
        .unwrap_or(false);
    let in_destination = file
        .parent()
        .is_some_and(|parent| parent.equal(&gio::File::for_uri(destination)));
    own_name && in_destination
}

/// The key an item is looked up by: its canonical URI, as the operations
/// layer hands it to the engine.
fn key(uri: &str) -> String {
    crate::location::require_item_uri(uri).unwrap_or_else(|_| uri.to_owned())
}

/// The files of one journal.
#[derive(Debug, Clone)]
struct Paths {
    /// The folder holding the journals.
    folder: PathBuf,
    /// The journal's random id.
    id: String,
}

impl Paths {
    /// The JSON file.
    fn json(&self) -> PathBuf {
        self.folder.join(format!("{}{JSON_SUFFIX}", self.id))
    }

    /// The lock file.
    fn lock(&self) -> PathBuf {
        self.folder.join(format!("{}{LOCK_SUFFIX}", self.id))
    }

    /// The prefix of the temporary files a save writes.
    fn temporary_prefix(&self) -> String {
        format!(".{}.", self.id)
    }

    /// Writes `record` atomically.
    fn save(&self, record: &Record) -> io::Result<()> {
        let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
        replace_file_atomically(&self.json(), &self.temporary_prefix(), &bytes).map_err(io::Error::other)
    }

    /// Removes the journal, its lock file and any temporary file a save
    /// left; the lock itself is released when its file is closed.
    fn remove(&self) {
        let _ = fs::remove_file(self.json());
        remove_temporaries(&self.folder, &self.temporary_prefix());
        let _ = fs::remove_file(self.lock());
    }
}

/// Removes the files in `folder` whose names start with `prefix`.
fn remove_temporaries(folder: &Path, prefix: &str) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(prefix))
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Opens and locks the lock file at `path` without waiting; `None` while
/// a run holds it.
fn take_lock(path: &Path) -> Option<File> {
    let options = PrivateFileOptions {
        create: true,
        writable: true,
        allow_unlinked: false,
    };
    let file = private_file(path, options).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// The folder of the journals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalFolder {
    folder: PathBuf,
    /// The least time between two saves of a journal.
    interval: Duration,
}

impl JournalFolder {
    /// Journals kept in `folder`.
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
            interval: SAVE_INTERVAL,
        }
    }

    /// Saves each journal at most every `interval` instead of every
    /// [`SAVE_INTERVAL`], and checkpoints its files as often: a test that
    /// stops a run at a chosen point finds everything before it saved.
    #[must_use]
    pub fn saving_every(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Journals kept in the user's cache directory, beside the app's other
    /// `winspace` data. A cleared cache only loses the offer to resume.
    pub fn in_cache_directory() -> Self {
        Self::new(glib::user_cache_dir().join("winspace").join("transfer-journal"))
    }

    /// Starts the journal of a `mode` run of `items` into the folder
    /// `destination`.
    ///
    /// # Errors
    ///
    /// For Trash and delete, no items or more than [`MAX_ENTRIES`], and
    /// when the journal cannot be written. The run may still go on; it
    /// only cannot be resumed after a crash.
    pub fn start(&self, mode: TransferMode, destination: &str, items: &[String]) -> io::Result<JournalRun> {
        let Some(mode) = JournalMode::of(mode) else {
            return Err(io::Error::other("only copies and moves are journalled"));
        };
        if items.is_empty() || items.len() > MAX_ENTRIES || destination.is_empty() {
            return Err(io::Error::other("no journal for this request"));
        }
        private_directory(&self.folder).map_err(io::Error::other)?;
        let paths = Paths {
            folder: self.folder.clone(),
            id: random_hex(NAME_BYTES)?,
        };
        let lock =
            take_lock(&paths.lock()).ok_or_else(|| io::Error::other("the journal cannot be locked"))?;
        let record = Record {
            version: VERSION,
            mode,
            destination: destination.to_owned(),
            items: items.to_vec(),
            settled: Vec::new(),
            total_bytes: None,
            copied_bytes: 0,
            settled_bytes: 0,
            active: None,
        };
        if let Err(error) = paths.save(&record) {
            paths.remove();
            return Err(error);
        }
        Ok(JournalRun::new(paths, lock, record, 0, self.interval))
    }

    /// The journals of runs that never finished, each claimed by its lock
    /// until it is dropped. A journal that is damaged, or breaks the rules
    /// a journal keeps, is removed; so is the lock file of a journal that
    /// is gone.
    pub fn collect(&self) -> Vec<UnfinishedTransfer> {
        let Ok(entries) = fs::read_dir(&self.folder) else {
            return Vec::new();
        };
        let mut ids: Vec<(String, bool)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let (id, is_json) = match (name.strip_suffix(JSON_SUFFIX), name.strip_suffix(LOCK_SUFFIX)) {
                    (Some(id), _) => (id.to_owned(), true),
                    (None, Some(id)) => (id.to_owned(), false),
                    (None, None) => return None,
                };
                is_journal_id(&id).then_some((id, is_json))
            })
            .collect();
        // A journal before its own lock file, so the lock is only cleared
        // once no journal needs it.
        ids.sort_by(|left, right| left.0.cmp(&right.0).then(right.1.cmp(&left.1)));
        ids.dedup_by(|later, earlier| later.0 == earlier.0);
        let mut unfinished = Vec::new();
        for (id, has_json) in ids {
            let paths = Paths {
                folder: self.folder.clone(),
                id,
            };
            // A run still going, in this or another process.
            let Some(lock) = take_lock(&paths.lock()) else {
                continue;
            };
            let record = has_json.then(|| read_record(&paths.json())).flatten();
            match record {
                Some(record) => unfinished.push(UnfinishedTransfer {
                    paths,
                    lock,
                    record,
                    interval: self.interval,
                }),
                None => paths.remove(),
            }
        }
        unfinished
    }
}

/// True for the random id of a journal.
fn is_journal_id(id: &str) -> bool {
    id.len() == NAME_BYTES * 2 && id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The journal at `path`, when it is readable and valid.
fn read_record(path: &Path) -> Option<Record> {
    let file = private_file(path, PrivateFileOptions::default()).ok()?;
    let text = read_limited_text(file, path, MAX_JOURNAL_BYTES).ok()?;
    let record: Record = serde_json::from_str(&text).ok()?;
    record.is_valid().then_some(record)
}

/// What a running journal keeps besides its record.
#[derive(Debug)]
struct State {
    paths: Paths,
    /// Held while the run lives.
    _lock: File,
    record: Record,
    /// The index of each item by its key.
    index: HashMap<String, u32>,
    /// Which items ended.
    settled: Vec<bool>,
    /// The item the engine is on, when the request holds it.
    current: Option<u32>,
    /// When the journal was last saved.
    saved_at: Option<Instant>,
    /// When the active file was last checkpointed.
    checkpointed_at: Option<Instant>,
    /// The bytes earlier attempts wrote for the items that ended.
    carried: u64,
    /// What this attempt's runs measured they write.
    planned: Option<u64>,
    /// The bytes this attempt's finished runs wrote.
    written_before: u64,
    /// The bytes the current run wrote.
    run_written: u64,
    /// Set once the run finished, after which nothing is saved.
    finished: bool,
    /// The least time between two saves, for a small journal.
    base_interval: Duration,
}

impl State {
    /// The bytes written so far.
    fn copied(&self) -> u64 {
        self.carried
            .saturating_add(self.written_before)
            .saturating_add(self.run_written)
    }

    /// The interval between saves for this journal's size.
    fn interval(&self) -> Duration {
        let extra = u64::try_from(self.record.items.len() / 10_000).unwrap_or(u64::MAX);
        self.base_interval.saturating_add(Duration::from_secs(extra))
    }

    /// Saves the journal, unless it was saved within the interval and
    /// `force` is false. A journal that cannot be saved only resumes less
    /// precisely.
    fn save(&mut self, force: bool) {
        if self.finished {
            return;
        }
        let recent = self.saved_at.is_some_and(|at| at.elapsed() < self.interval());
        if recent && !force {
            return;
        }
        self.record.copied_bytes = self.copied();
        self.record.total_bytes = self.planned.map(|planned| planned.saturating_add(self.carried));
        let _ = self.paths.save(&self.record);
        self.saved_at = Some(Instant::now());
    }
}

/// The journal of one running copy or move, shared with the engine.
/// Cloning it shares it.
#[derive(Clone)]
pub struct TransferJournal {
    state: Arc<Mutex<State>>,
}

impl std::fmt::Debug for TransferJournal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("TransferJournal").finish_non_exhaustive()
    }
}

impl TransferJournal {
    /// The journal's state.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The index of the item at `uri`, when the request holds it: items
    /// the engine copies inside a merged folder are not the request's.
    fn index_of(state: &State, uri: &str) -> Option<u32> {
        state.index.get(&key(uri)).copied()
    }

    /// A run of the engine measured that it writes `bytes`, when it
    /// measured them; what the previous run wrote is kept.
    pub(crate) fn run_planned(&self, bytes: Option<u64>) {
        let mut state = self.lock();
        state.written_before = state.written_before.saturating_add(state.run_written);
        state.run_written = 0;
        if let Some(bytes) = bytes {
            state.planned = Some(state.planned.unwrap_or(0).saturating_add(bytes));
        }
    }

    /// The engine starts the item at `uri`: the staging, file and
    /// checkpoints it reports next are that item's. An item the request
    /// does not hold (one inside a merged folder) is not recorded.
    pub(crate) fn item_started(&self, uri: &str) {
        let mut state = self.lock();
        let index = Self::index_of(&state, uri);
        state.current = index;
        let Some(index) = index else {
            return;
        };
        // The staging and checkpoint an earlier attempt left stay recorded
        // until that item ends: an item a resumed run copies first never
        // takes their place, so a second crash still finds them.
        let keeps_earlier = state
            .record
            .active
            .as_ref()
            .is_some_and(|active| active.item == index || active.staging.is_some());
        if !keeps_earlier {
            state.record.active = Some(ActiveRecord {
                item: index,
                staging: None,
                staging_identity: None,
                file: None,
            });
        }
    }

    /// The current item's record.
    fn current_active(state: &mut State) -> Option<&mut ActiveRecord> {
        let current = state.current?;
        state
            .record
            .active
            .as_mut()
            .filter(|active| active.item == current)
    }

    /// The engine made `staging` the private staging folder of the
    /// current item; `identity` is the folder's, when it is local.
    pub(crate) fn staging_created(&self, staging: &dyn Node, identity: Option<ItemIdentity>) {
        let mut state = self.lock();
        let uri = staging.uri();
        if !is_staging_in(&uri, &state.record.destination) {
            return;
        }
        let Some(active) = Self::current_active(&mut state) else {
            return;
        };
        // Taken over by a resumed run: its file and checkpoint stay.
        if active.staging.as_deref() != Some(uri.as_str()) {
            active.file = None;
        }
        active.staging = Some(uri);
        active.staging_identity = identity.map(IdentityRecord::from);
        state.save(false);
    }

    /// The engine starts copying the current item, the regular file
    /// `info` describes, into the payload of its staging. Only a file of
    /// [`RESUMABLE_SIZE`] or more is recorded. When `continuing` an
    /// interrupted copy of the same file, its checkpoint stays until a
    /// later one replaces it; a copy that starts over clears it.
    pub(crate) fn file_started(&self, info: &NodeInfo, continuing: bool) {
        if info.kind != NodeKind::File || info.size < RESUMABLE_SIZE {
            return;
        }
        let mut state = self.lock();
        let Some(active) = Self::current_active(&mut state).filter(|active| active.staging.is_some()) else {
            return;
        };
        let checkpoint = active
            .file
            .take()
            .filter(|file| continuing && file.info().still_describes(info))
            .and_then(|file| file.checkpoint);
        active.file = Some(FileRecord {
            size: info.size,
            modified: info.modified.and_then(TimeRecord::of),
            identity: info.identity.map(IdentityRecord::from),
            checkpoint,
        });
        state.checkpointed_at = None;
        state.save(true);
    }

    /// The copy of the current file into `payload` has written `written`
    /// bytes, and the run `run_written`: a checkpoint is taken when one is
    /// due. The copy is first written out to its drive, so the checkpoint
    /// never vouches for bytes still only in memory.
    ///
    /// # Errors
    ///
    /// Only [`TransferError::Cancelled`]; a checkpoint that cannot be
    /// taken is left out.
    pub(crate) fn checkpoint(
        &self,
        payload: &dyn Node,
        written: u64,
        run_written: u64,
        cancel: &Cancellation,
    ) -> Result<(), TransferError> {
        let mut state = self.lock();
        state.run_written = run_written;
        let recent = state
            .checkpointed_at
            .is_some_and(|at| at.elapsed() < state.interval());
        let Some(file) = Self::current_active(&mut state).and_then(|active| active.file.as_mut()) else {
            return Ok(());
        };
        let last = file.checkpoint.as_ref().map_or(0, |checkpoint| checkpoint.offset);
        if recent
            || written < TAIL_BLOCK
            || written > file.size
            || written < last.saturating_add(CHECKPOINT_BYTES)
        {
            return Ok(());
        }
        match payload.drop_cached_pages(cancel) {
            Ok(()) => {}
            Err(error) if error.is_cancelled() => return Err(error),
            Err(_) => return Ok(()),
        }
        let Some(tail) = block_digest(payload, written - TAIL_BLOCK, cancel)? else {
            return Ok(());
        };
        file.checkpoint = Some(CheckpointRecord {
            offset: written,
            tail: tail.to_hex().to_string(),
        });
        state.checkpointed_at = Some(Instant::now());
        state.save(true);
        Ok(())
    }

    /// The item at `uri` ended, copied, moved, skipped or failed; the run
    /// had written `run_written` bytes by then.
    pub(crate) fn item_settled(&self, uri: &str, run_written: u64) {
        let mut state = self.lock();
        state.run_written = run_written;
        let Some(index) = Self::index_of(&state, uri) else {
            return;
        };
        let slot = usize::try_from(index)
            .ok()
            .and_then(|slot| state.settled.get_mut(slot));
        if let Some(settled) = slot.filter(|settled| !**settled) {
            *settled = true;
            state.record.settled.push(index);
        }
        if state
            .record
            .active
            .as_ref()
            .is_some_and(|active| active.item == index)
        {
            state.record.active = None;
        }
        state.current = None;
        state.record.settled_bytes = state.copied();
        state.save(false);
    }

    /// Removes the journal: the run finished.
    fn remove(&self) {
        let mut state = self.lock();
        if !std::mem::replace(&mut state.finished, true) {
            state.paths.remove();
        }
    }
}

/// The digest of the [`TAIL_BLOCK`] bytes of `node` from `start`, or
/// `None` when they cannot all be read.
///
/// # Errors
///
/// Only [`TransferError::Cancelled`].
pub(crate) fn block_digest(
    node: &dyn Node,
    start: u64,
    cancel: &Cancellation,
) -> Result<Option<blake3::Hash>, TransferError> {
    let mut reader = match node.read_stream_at(start, cancel) {
        Ok(reader) => reader,
        Err(error) if error.is_cancelled() => return Err(error),
        Err(_) => return Ok(None),
    };
    let mut block = Vec::with_capacity(TAIL_BLOCK_LEN);
    if reader.by_ref().take(TAIL_BLOCK).read_to_end(&mut block).is_err() {
        cancel.check()?;
        return Ok(None);
    }
    Ok((block.len() == TAIL_BLOCK_LEN).then(|| blake3::hash(&block)))
}

/// A running copy or move's journal, owned by whoever started the run:
/// dropping it once the run ends removes the journal. A run that stops by
/// panicking keeps it, as a crash would, and so does a resumed run
/// dropped before it started ([`UnfinishedTransfer::resume`]).
#[derive(Debug)]
pub struct JournalRun {
    journal: TransferJournal,
    /// Whether dropping it keeps the journal for the next start.
    keep: bool,
}

impl JournalRun {
    /// A journal of `record` at `paths`, locked by `lock`, whose earlier
    /// attempts wrote `carried` bytes for the items that ended.
    fn new(paths: Paths, lock: File, record: Record, carried: u64, interval: Duration) -> Self {
        let mut settled = vec![false; record.items.len()];
        for index in &record.settled {
            if let Some(slot) = usize::try_from(*index)
                .ok()
                .and_then(|index| settled.get_mut(index))
            {
                *slot = true;
            }
        }
        let index = record
            .items
            .iter()
            .zip(0_u32..)
            .map(|(item, index)| (key(item), index))
            .collect();
        let state = State {
            paths,
            _lock: lock,
            record,
            index,
            settled,
            current: None,
            saved_at: None,
            checkpointed_at: None,
            carried,
            planned: None,
            written_before: 0,
            run_written: 0,
            finished: false,
            base_interval: interval,
        };
        Self {
            journal: TransferJournal {
                state: Arc::new(Mutex::new(state)),
            },
            keep: false,
        }
    }

    /// The journal, for the engine.
    pub fn journal(&self) -> TransferJournal {
        self.journal.clone()
    }

    /// The run started: dropping the journal from now on removes it.
    pub fn remove_when_dropped(&mut self) {
        self.keep = false;
    }
}

impl Drop for JournalRun {
    fn drop(&mut self) {
        if self.keep || std::thread::panicking() {
            return;
        }
        self.journal.remove();
    }
}

/// The big file a resumed run may continue part way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResumableFile {
    /// What the original was when its copy began.
    pub(crate) info: NodeInfo,
    /// The bytes of the copy written out to its drive.
    pub(crate) offset: u64,
    /// The digest of the [`TAIL_BLOCK`] bytes before `offset`.
    pub(crate) tail: blake3::Hash,
}

/// The item an interrupted run was copying, for the resumed run: its
/// staging, and the file it may continue part way.
#[derive(Debug, Clone)]
pub struct ResumePoint {
    /// The item's key.
    source: String,
    /// The URI of its private staging folder.
    staging: String,
    /// That folder's identity, when it is local.
    staging_identity: Option<ItemIdentity>,
    /// The file to continue, when the item is a big regular file with a
    /// checkpoint.
    file: Option<ResumableFile>,
    /// Set once the resumed run took the staging over.
    adopted: Arc<AtomicBool>,
    /// Copy or move.
    mode: TransferMode,
}

impl ResumePoint {
    /// The staging folder of `source` copied into `destination_folder`,
    /// when this point is that item's.
    pub(crate) fn staging_for(
        &self,
        source: &dyn Node,
        destination_folder: &dyn Node,
    ) -> Option<Box<dyn Node>> {
        if key(&source.uri()) != self.source {
            return None;
        }
        let name = gio::File::for_uri(&self.staging).basename()?;
        let staging = destination_folder.child(name.as_os_str());
        (staging.uri() == self.staging).then_some(staging)
    }

    /// The staging folder's identity, when it was recorded.
    pub(crate) fn staging_identity(&self) -> Option<ItemIdentity> {
        self.staging_identity
    }

    /// The file to continue, if any.
    pub(crate) fn file(&self) -> Option<&ResumableFile> {
        self.file.as_ref()
    }

    /// Copy or move.
    pub fn mode(&self) -> TransferMode {
        self.mode
    }

    /// Records that the resumed run took the staging over: its own
    /// cleanup removes it from now on.
    pub(crate) fn adopt(&self) {
        self.adopted.store(true, Ordering::SeqCst);
    }

    /// True once the resumed run took the staging over.
    pub fn was_adopted(&self) -> bool {
        self.adopted.load(Ordering::SeqCst)
    }

    /// Once the resumed run ended: removes the interrupted item's staging
    /// when the run did not take it over (it copied that item afresh, or
    /// never reached it). A move's staging is removed only while the
    /// original is still there, so it never held the only copy; else it
    /// is kept, and its URI returned for the user to inspect.
    ///
    /// # Errors
    ///
    /// The staging that could not be removed, with the reason.
    pub fn clean_up(&self) -> Result<(), (String, TransferError)> {
        if self.was_adopted() {
            return Ok(());
        }
        // Gone already: the item ended before the crash, and its staging
        // went with it.
        let staging = GioNode::new(&self.staging);
        if staging.info(None).is_err_and(|error| error.is_not_found()) {
            return Ok(());
        }
        if self.mode == TransferMode::Move {
            let original = GioNode::new(&self.source);
            if original.info(None).is_err() {
                return Err((
                    self.staging.clone(),
                    TransferError::RecoveryRequired(crate::i18n::gettext(
                        "The interrupted move left this staging folder. Inspect it before removing it.",
                    )),
                ));
            }
        }
        discard_owned_staging(&self.staging, self.staging_identity)
            .map_err(|error| (self.staging.clone(), error))
    }
}

/// Removes the staging folder at `uri`, which a journal names, while it is
/// still the engine's own: a folder under a staging name and, where
/// `identity` was recorded, the very folder the engine created. A folder
/// that is gone needs nothing.
fn discard_owned_staging(uri: &str, identity: Option<ItemIdentity>) -> Result<(), TransferError> {
    let staging = GioNode::new(uri);
    let own_name = staging.name().to_str().is_some_and(is_own_staging_name);
    let Some(folder) = staging.parent().filter(|_| own_name) else {
        return Err(TransferError::failed(crate::i18n::gettext(
            "This is not a staging folder of OpenXplorer's, so it was not removed.",
        )));
    };
    match staging.info(None) {
        Ok(info) if info.kind == NodeKind::Directory => {}
        // A single file is staged by itself on a share.
        Ok(info) if info.kind == NodeKind::File && folder.is_on_share() => {}
        Ok(_) => {
            return Err(TransferError::failed(crate::i18n::gettext(
                "This is not a staging folder of OpenXplorer's, so it was not removed.",
            )))
        }
        Err(error) if error.is_not_found() => return Ok(()),
        Err(error) => return Err(error),
    }
    let place = StagingPlace::of(folder.as_ref());
    discard_stage(&staging, identity, place, &std::thread::sleep)
}

/// A journal of a run that never finished, claimed by its lock until it
/// is dropped, which keeps it for later.
#[derive(Debug)]
pub struct UnfinishedTransfer {
    paths: Paths,
    lock: File,
    record: Record,
    /// The least time between two saves when it is resumed.
    interval: Duration,
}

impl UnfinishedTransfer {
    /// Copy or move.
    pub fn mode(&self) -> TransferMode {
        self.record.mode.mode()
    }

    /// The folder the items were going into.
    pub fn destination(&self) -> &str {
        &self.record.destination
    }

    /// How many items the user asked for.
    pub fn item_count(&self) -> usize {
        self.record.items.len()
    }

    /// The items that did not end, in their order: what a resumed run
    /// copies or moves.
    pub fn remaining(&self) -> Vec<String> {
        let mut settled = vec![false; self.record.items.len()];
        for index in &self.record.settled {
            if let Some(slot) = usize::try_from(*index)
                .ok()
                .and_then(|index| settled.get_mut(index))
            {
                *slot = true;
            }
        }
        self.record
            .items
            .iter()
            .zip(settled)
            .filter(|(_, settled)| !settled)
            .map(|(item, _)| item.clone())
            .collect()
    }

    /// The bytes written before the run stopped.
    pub fn copied_bytes(&self) -> u64 {
        self.record.copied_bytes
    }

    /// What the run measured it writes, when it did.
    pub fn total_bytes(&self) -> Option<u64> {
        self.record.total_bytes
    }

    /// The URI of the staging folder of the item the run was copying.
    pub fn staging(&self) -> Option<&str> {
        self.record.active.as_ref()?.staging.as_deref()
    }

    /// Whether "Discard staging" may forget the run, removing its staging
    /// when it has one: for a copy, also one that stopped between items,
    /// at a question, or on a device, which records no staging. A move's
    /// staging may hold the only copy of an item.
    pub fn can_discard(&self) -> bool {
        self.mode() == TransferMode::Copy
    }

    /// The point a resumed run continues the interrupted item from, when
    /// it has staging.
    pub fn resume_point(&self) -> Option<ResumePoint> {
        let active = self.record.active.as_ref()?;
        let staging = active.staging.clone()?;
        let source = self.record.items.get(usize::try_from(active.item).ok()?)?;
        let file = active.file.as_ref().and_then(|file| {
            let checkpoint = file.checkpoint.as_ref()?;
            Some(ResumableFile {
                info: file.info(),
                offset: checkpoint.offset,
                tail: blake3::Hash::from_hex(&checkpoint.tail).ok()?,
            })
        });
        Some(ResumePoint {
            source: key(source),
            staging,
            staging_identity: active.staging_identity.map(ItemIdentity::from),
            file,
            adopted: Arc::new(AtomicBool::new(false)),
            mode: self.mode(),
        })
    }

    /// Continues the journal for the resumed run of `remaining`, the items
    /// it still copies or moves. The record of the item an interrupted
    /// run was on goes when `remaining` leaves that item out (a move that
    /// finished it before the crash), so the items the run copies record
    /// their own staging and checkpoints. Until
    /// [`JournalRun::remove_when_dropped`] says the run started, dropping
    /// it keeps the journal, so a run that could not start (its
    /// destination is unavailable, another job holds its files) is offered
    /// again on the next start.
    pub fn resume(mut self, remaining: &[String]) -> JournalRun {
        let left: std::collections::HashSet<String> = remaining.iter().map(|uri| key(uri)).collect();
        let active_left = self.record.active.as_ref().is_some_and(|active| {
            usize::try_from(active.item)
                .ok()
                .and_then(|index| self.record.items.get(index))
                .is_some_and(|item| left.contains(&key(item)))
        });
        if !active_left {
            self.record.active = None;
        }
        let carried = self.record.settled_bytes;
        let mut run = JournalRun::new(self.paths, self.lock, self.record, carried, self.interval);
        run.keep = true;
        run
    }

    /// "Discard staging": removes the staging folder the journal names,
    /// only while it is still the engine's own, then the journal.
    ///
    /// # Errors
    ///
    /// For a move, whose staging may hold the only copy of an item, and
    /// when the staging cannot be removed; the journal is then kept.
    pub fn discard_staging(self) -> Result<(), TransferError> {
        if self.mode() != TransferMode::Copy {
            return Err(TransferError::failed(crate::i18n::gettext(
                "An interrupted move may have left the only copy of an item in its staging, so it is not \
                 discarded. Inspect the folder instead.",
            )));
        }
        if let Some(active) = &self.record.active {
            if let Some(staging) = &active.staging {
                let identity = active.staging_identity.map(ItemIdentity::from);
                discard_owned_staging(staging, identity)?;
            }
        }
        self.forget();
        Ok(())
    }

    /// Removes the journal without touching anything it names.
    pub fn forget(self) {
        self.paths.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(path: &Path) -> String {
        gio::File::for_path(path).uri().to_string()
    }

    #[test]
    fn a_finished_run_removes_its_journal_and_a_running_one_is_not_collected() {
        let temp = tempfile::tempdir().expect("a temporary folder");
        let folder = JournalFolder::new(temp.path().join("journal"));
        let items = vec![uri(&temp.path().join("a.txt"))];
        let destination = uri(temp.path());

        let running = folder
            .start(TransferMode::Copy, &destination, &items)
            .expect("a journal");
        assert!(folder.collect().is_empty(), "a running journal is locked");
        drop(running);

        assert!(folder.collect().is_empty());
        let left = fs::read_dir(temp.path().join("journal"))
            .expect("the folder")
            .count();
        assert_eq!(left, 0, "a finished run leaves nothing");
    }

    /// Starts a journal of `items` into `destination`, runs `steps` on it,
    /// then stops as a crash would; returns what the next start finds.
    fn crashed(
        folder: &JournalFolder,
        mode: TransferMode,
        destination: &str,
        items: &[String],
        steps: impl FnOnce(&TransferJournal),
    ) -> UnfinishedTransfer {
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let run = folder.start(mode, destination, items).expect("a journal");
            steps(&run.journal());
            panic!("simulated crash");
        }));
        assert!(crashed.is_err());
        let mut unfinished = folder.collect();
        assert_eq!(unfinished.len(), 1, "the crashed run's journal is found");
        unfinished.remove(0)
    }

    #[test]
    fn a_copy_that_stopped_between_items_can_be_discarded() {
        let temp = tempfile::tempdir().expect("a temporary folder");
        let folder = JournalFolder::new(temp.path().join("journal")).saving_every(Duration::ZERO);
        let items = vec![uri(&temp.path().join("a.txt")), uri(&temp.path().join("b.txt"))];
        let transfer = crashed(
            &folder,
            TransferMode::Copy,
            &uri(temp.path()),
            &items,
            |journal| {
                journal.item_started(&items[0]);
                journal.item_settled(&items[0], 0);
            },
        );

        assert!(transfer.staging().is_none(), "it stopped between items");
        assert!(transfer.can_discard(), "Discard still forgets it");
        transfer.discard_staging().expect("forgotten");

        assert!(folder.collect().is_empty(), "the journal is gone");
    }

    #[test]
    fn a_resumed_move_forgets_the_item_it_finished_before_the_crash() {
        let temp = tempfile::tempdir().expect("a temporary folder");
        let destination = temp.path().join("Backup");
        fs::create_dir(&destination).expect("the destination");
        let folder = JournalFolder::new(temp.path().join("journal")).saving_every(SAVE_INTERVAL);
        let items = vec![uri(&temp.path().join("a.txt")), uri(&temp.path().join("b.txt"))];
        let finished = destination.join(format!(".winspace-transfer-{}.part", "a".repeat(32)));
        let transfer = crashed(
            &folder,
            TransferMode::Move,
            &uri(&destination),
            &items,
            |journal| {
                journal.item_started(&items[0]);
                fs::create_dir(&finished).expect("a's staging");
                journal.staging_created(&GioNode::new(&uri(&finished)), None);
                // a is moved, and its staging removed, within the save
                // interval: the journal still names them when the app stops.
                fs::remove_dir(&finished).expect("a's staging goes");
                journal.item_settled(&items[0], 0);
            },
        );
        let point = transfer.resume_point().expect("the journal names a's staging");
        // The source of a is gone, so the resumed move leaves it out.
        let remaining = vec![items[1].clone()];

        let b_staging = destination.join(format!(".winspace-transfer-{}.part", "b".repeat(32)));
        let resumed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let run = transfer.resume(&remaining);
            let journal = run.journal();
            journal.item_started(&remaining[0]);
            fs::create_dir(&b_staging).expect("b's staging");
            journal.staging_created(&GioNode::new(&uri(&b_staging)), None);
            panic!("simulated second crash");
        }));
        assert!(resumed.is_err());

        assert_eq!(point.clean_up(), Ok(()), "staging that is gone needs no report");
        let again = folder.collect();
        assert_eq!(again.len(), 1);
        assert_eq!(
            again[0].staging(),
            Some(uri(&b_staging).as_str()),
            "b records its own staging"
        );
    }

    #[test]
    fn a_damaged_or_planted_journal_is_removed_unread() {
        let temp = tempfile::tempdir().expect("a temporary folder");
        let journals = temp.path().join("journal");
        let folder = JournalFolder::new(&journals);
        private_directory(&journals).expect("the folder");
        let id = "0123456789abcdef0123456789abcdef";
        fs::write(journals.join(format!("{id}.json")), b"{not json").expect("a damaged journal");
        // Staging outside its destination is never anyone's to remove.
        let planted = Record {
            version: VERSION,
            mode: JournalMode::Copy,
            destination: uri(temp.path()),
            items: vec![uri(&temp.path().join("a"))],
            settled: Vec::new(),
            total_bytes: None,
            copied_bytes: 0,
            settled_bytes: 0,
            active: Some(ActiveRecord {
                item: 0,
                staging: Some(uri(Path::new("/home/user/Documents"))),
                staging_identity: None,
                file: None,
            }),
        };
        let other = "fedcba9876543210fedcba9876543210";
        let bytes = serde_json::to_vec(&planted).expect("json");
        fs::write(journals.join(format!("{other}.json")), bytes).expect("a planted journal");

        assert!(folder.collect().is_empty());
        assert_eq!(fs::read_dir(&journals).expect("the folder").count(), 0);
    }
}
