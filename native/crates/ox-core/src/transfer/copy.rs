// SPDX-License-Identifier: AGPL-3.0-only
//! Recursive copy into staging. Ports `TransferEngine._copy` in
//! `v2.0.0:desktop/operations.py`.
//!
//! Rules enforced here:
//! - XFER-017: items are inspected without following symbolic links; links
//!   are copied as links and never traversed, so link loops are harmless.
//! - XFER-018: sockets, devices, FIFOs and other special files are refused.
//! - OPS-047: an entry inside a folder that cannot be copied (unreadable,
//!   denied, a special file) is asked about by itself, as Windows Explorer
//!   asks: Retry copies it again, Skip leaves only it out, and the rest of
//!   the folder is still copied ([`ItemFailures::entry_failed`]).
//! - XFER-020: every entry's final location is asked of the write guard
//!   before it is written, so a protected location the check before the
//!   copy could not see (inside a folder it could not list, which the user
//!   then made readable and tried again) stops the whole item, and nothing
//!   of it is published.
//! - Nesting deeper than [`MAX_DEPTH`] stops the copy.
//! - XFER-016: meeting the engine's own staging name inside the source
//!   means the destination is an alias of a folder inside the source (for
//!   example the same share under another host name); the copy stops
//!   instead of copying itself forever.
//! - XFER-004 and XFER-005: staged local folders are owner-only while being
//!   built; the source's mode is recorded and applied only when publishing.
//! - XFER-028: a file larger than the destination file system stores is
//!   refused with a message that says so, and names and links it cannot
//!   store are renamed or left out as the user answers.
//! - XFER-013: for a move finished by copying, every copied source item is
//!   recorded with what it was before its copy, so only those are removed
//!   afterwards, and only while they are unchanged.
//! - A run with [`CopyOptions`](super::CopyOptions) (a check of each copy,
//!   a speed limit) copies regular files through the engine's own streams
//!   and checks each before it is published ([`copy_checked`]); without
//!   them, the backend copies each file by itself.
//! - On suitable storage, a folder's runs of small files are
//!   copied several at a time by a [`FilePool`]; everything else, and
//!   every question, report and check above, stays on this thread in the
//!   folder's order ([`super::parallel`]).
//! - A big regular file copied as the item itself is checkpointed in the
//!   transfer journal while it is copied, and a resumed run continues it
//!   from its checkpoint where everything still matches
//!   ([`copy_resumed`]); else it is copied again from its start.

use std::ffi::OsString;

use super::cancellation::Cancellation;
use super::engine::{Accounting, Checkpoint, SharedAccounting};
use super::error::TransferError;
use super::guard::{nesting_error, MAX_DEPTH};
use super::item_failure::{EntryDecision, ItemFailures};
use super::journal::{ResumableFile, TransferJournal};
use super::labels::{copy_label, verify_label};
use super::limits::StorageRules;
use super::modes::{
    is_admin, path_for_unix_modes, secure_local_staging, DirectoryModes, ModeTarget, ADMIN_MODE_MASK,
    PRIVATE_DIRECTORY_MODE,
};
use super::names::child_node;
use super::node::{ListedChild, Node, NodeInfo, NodeKind, WriteGuard};
use super::options::Copying;
use super::parallel::{FileJob, FilePool, Finished, Handled, Workers, MIN_SMALL_FILES, SMALL_FILE};
use super::source_removal::CopiedItem;
use super::staged_name::StagedName;
use super::staging::clean_staging;
use super::stream_copy::{copy_checked, copy_resumed, FileStep};
use super::types::{progress_fraction, ByteProgress, Progress, ProgressScope};
use super::unstorable::{Fix, Unstorable};

/// Copies one source tree into staging, reporting byte progress.
pub(crate) struct Copier<'a> {
    cancel: &'a Cancellation,
    /// The staging this copy builds (see the alias rule), and the real
    /// name an entry's error uses for it.
    name: &'a StagedName,
    /// Final modes of the staged local folders, applied when publishing.
    modes: &'a mut DirectoryModes,
    /// What the destination cannot store, and the user's answers about it.
    unstorable: &'a mut Unstorable,
    emit: &'a mut dyn FnMut(Progress),
    /// How files are copied and checked, and the run's speed limit.
    copying: &'a Copying,
    /// Receives each source item below the top once it is copied, children
    /// before their folder, when the copy finishes a move (XFER-013).
    copied: Option<&'a mut Vec<CopiedItem>>,
    /// Asks about an entry inside a folder that cannot be copied, and
    /// keeps what was left out (OPS-047).
    failures: Option<&'a mut ItemFailures>,
    /// The run's accounting, which a retried entry takes the bytes of
    /// its discarded attempt back from (OPS-021).
    accounting: Option<&'a SharedAccounting>,
    /// Asked about each entry's final location before it is written
    /// (XFER-020), with the URI of the item in staging and of where it is
    /// published, which turn an entry's staged URI into its final one.
    guard: Option<(&'a WriteGuard, String, String)>,
    /// The names from the top item down to the entry being copied.
    entry_path: Vec<String>,
    /// Set when a safety rule stopped the copy (the nesting limit, an
    /// alias of the destination inside the source): the whole item fails,
    /// whatever entry it was found in.
    stopped: bool,
    /// How many small files of a folder are copied at once; 1 copies
    /// one file at a time.
    workers: Workers,
    /// The workers, when small files may be copied at once.
    pool: Option<FilePool>,
    /// Records the item's file and its checkpoints, when the run keeps a
    /// transfer journal.
    journal: Option<&'a TransferJournal>,
    /// The checkpoint an interrupted run left for the item's file, which
    /// the copy continues from where it can.
    resume: Option<&'a ResumableFile>,
}

impl<'a> Copier<'a> {
    /// A copier building into the staging `name`, copying files as
    /// `copying` says.
    pub(crate) fn new(
        cancel: &'a Cancellation,
        name: &'a StagedName,
        modes: &'a mut DirectoryModes,
        unstorable: &'a mut Unstorable,
        emit: &'a mut dyn FnMut(Progress),
        copying: &'a Copying,
    ) -> Self {
        Self {
            cancel,
            name,
            modes,
            unstorable,
            emit,
            copying,
            copied: None,
            failures: None,
            accounting: None,
            guard: None,
            entry_path: Vec::new(),
            stopped: false,
            workers: Workers::Fixed(1),
            pool: None,
            journal: None,
            resume: None,
        }
    }

    /// Copies up to `workers` small files of a folder at once
    /// ([`super::parallel::copy_workers`]).
    pub(crate) fn parallel(mut self, workers: Workers) -> Self {
        self.workers = workers;
        self.pool = (workers.maximum() > 1).then(|| FilePool::new(self.cancel, self.copying));
        self
    }

    /// Records the item's file, when it is a big regular file, and its
    /// checkpoints in `journal`.
    pub(crate) fn journaled(mut self, journal: Option<&'a TransferJournal>) -> Self {
        self.journal = journal;
        self
    }

    /// Continues the item's file from `resume`, the checkpoint of the
    /// partial copy already at the target, where everything still
    /// matches; else that copy is removed and the file copied again.
    pub(crate) fn resuming(mut self, resume: Option<&'a ResumableFile>) -> Self {
        self.resume = resume;
        self
    }

    /// Asks `failures` about an entry inside a folder that cannot be
    /// copied, instead of failing the whole item (OPS-047).
    pub(crate) fn asking(mut self, failures: &'a mut ItemFailures) -> Self {
        self.failures = Some(failures);
        self
    }

    /// Asks `guard` about each entry's final location before it is
    /// written, the entry's place below `staged`, the item in staging,
    /// taken below `published`, where the item is published; a refusal
    /// stops the whole item (XFER-020).
    pub(crate) fn guarded(
        mut self,
        guard: Option<&'a WriteGuard>,
        staged: &dyn Node,
        published: &dyn Node,
    ) -> Self {
        self.guard = guard.map(|guard| (guard, staged.uri(), published.uri()));
        self
    }

    /// Takes a retried entry's discarded bytes back from `accounting`.
    pub(crate) fn accounting(mut self, accounting: &'a SharedAccounting) -> Self {
        self.accounting = Some(accounting);
        self
    }

    /// Records every source item below the top into `copied` once it is
    /// copied (XFER-013).
    pub(crate) fn recording(mut self, copied: Option<&'a mut Vec<CopiedItem>>) -> Self {
        self.copied = copied;
        self
    }

    /// Copies `source` (at nesting `depth`) to the new name `target`.
    ///
    /// # Errors
    ///
    /// The first item that cannot be copied, a refused special file, the
    /// nesting limit, an alias of the destination inside the source, or
    /// [`TransferError::Cancelled`].
    pub(crate) fn copy(
        &mut self,
        source: &dyn Node,
        target: &dyn Node,
        depth: usize,
    ) -> Result<(), TransferError> {
        self.check_item(source, depth)?;
        // XFER-017: inspected without following a symbolic link.
        let info = source.info(Some(self.cancel))?;
        if self.resume.is_some() && info.kind != NodeKind::File {
            // No longer a file: the partial copy goes, and it is copied
            // afresh.
            self.resume = None;
            remove_partial(target)?;
        }
        self.copy_inspected(source, target, &info, depth)
    }

    /// [`Self::copy`] of the item the run is about, which `info` described
    /// just before. A file on a share is not asked about again: it says
    /// what it is once more when it is opened to be copied.
    ///
    /// # Errors
    ///
    /// As [`Self::copy`].
    pub(crate) fn copy_selected(
        &mut self,
        source: &dyn Node,
        info: &NodeInfo,
        target: &dyn Node,
    ) -> Result<(), TransferError> {
        if info.kind != NodeKind::File || !source.is_on_share() || self.copying.options.streams() {
            return self.copy(source, target, 0);
        }
        self.check_item(source, 0)?;
        self.copy_inspected(source, target, info, 0)
    }

    /// Stops before `source` (at nesting `depth`) when the user cancelled,
    /// the nesting limit is reached, or it is the copy's own staging.
    fn check_item(&mut self, source: &dyn Node, depth: usize) -> Result<(), TransferError> {
        self.cancel.check()?;
        if depth > MAX_DEPTH {
            self.stopped = true;
            return Err(nesting_error());
        }
        // XFER-016: the copy met its own staging, so the destination is an
        // alias of a folder inside the source that `guard_destination`
        // could not prove.
        if source.name() == self.name.stage() {
            self.stopped = true;
            return Err(TransferError::InsideSource(crate::i18n::gettext(
                "The destination resolves inside the source through an alias. Copy stopped.",
            )));
        }
        Ok(())
    }

    /// Copies `source`, whose metadata is `info`, to the new name `target`.
    fn copy_inspected(
        &mut self,
        source: &dyn Node,
        target: &dyn Node,
        info: &NodeInfo,
        depth: usize,
    ) -> Result<(), TransferError> {
        match info.kind {
            NodeKind::Directory => self.copy_directory(source, target, info, depth)?,
            NodeKind::File => {
                // XFER-028: FAT stores files up to 4 GiB only.
                let rules = self.unstorable.rules;
                rules.check_file_size(&source.display_name(), info.size)?;
                self.copy_file(source, target, Some(info), depth)?;
            }
            // A link is copied as a link, by the backend.
            NodeKind::Symlink => self.copy_file(source, target, None, depth)?,
            NodeKind::Special => {
                return Err(TransferError::failed(crate::i18n::gettext(
                    "Sockets, devices and other special files are not copied.",
                )));
            }
        }
        Ok(())
    }

    /// Creates the folder `target` for the folder `source`, whose metadata
    /// is `info`, and copies its items.
    fn copy_directory(
        &mut self,
        source: &dyn Node,
        target: &dyn Node,
        info: &NodeInfo,
        depth: usize,
    ) -> Result<(), TransferError> {
        target.create_directory(Some(self.cancel))?;
        if let Some(path) = path_for_unix_modes(target) {
            let final_mode = self.published_mode(info, target)?;
            self.modes
                .record(target.uri(), ModeTarget::Local(path), final_mode);
            secure_local_staging(target)?;
        } else if is_admin(target) {
            // OPS-047: owner-only while it is built, like a local folder,
            // so a folder the source kept private is never published open.
            let final_mode = self.published_mode(info, target)? & ADMIN_MODE_MASK;
            self.modes
                .record(target.uri(), ModeTarget::Admin(target.uri()), final_mode);
            secure_local_staging(target)?;
        }
        self.copy_children(source, target, depth + 1)
    }

    /// The mode the staged local folder `target` gets when it is published:
    /// the source folder's mode; else, for a source backend without Unix
    /// modes, the mode the new folder was created with; else owner-only.
    fn published_mode(&self, source_info: &NodeInfo, target: &dyn Node) -> Result<u32, TransferError> {
        if let Some(source_mode) = source_info.mode {
            return Ok(source_mode);
        }
        let created_mode = target.info(Some(self.cancel))?.mode;
        Ok(created_mode.unwrap_or(PRIVATE_DIRECTORY_MODE))
    }

    /// Copies every item of the folder `source` into the existing folder
    /// `target`, at nesting `depth`.
    ///
    /// # Errors
    ///
    /// As [`Copier::copy`], for the first item that fails.
    pub(crate) fn copy_children(
        &mut self,
        source: &dyn Node,
        target: &dyn Node,
        depth: usize,
    ) -> Result<(), TransferError> {
        // XFER-028: on a drive that renames names it cannot store, or
        // folds case, two entries can take one name; one at a time, the
        // second finds it taken and stops the item.
        if self.workers.maximum() > 1 && self.unstorable.rules == StorageRules::default() {
            return self.copy_children_in_parallel(source.planning_children(self.cancel)?, target, depth);
        }
        for child in source.children(Some(self.cancel))? {
            self.copy_one(child, target, depth)?;
        }
        Ok(())
    }

    /// Copies the entry `child` of a folder into the folder `target`, at
    /// nesting `depth`.
    fn copy_one(
        &mut self,
        child: Box<dyn Node>,
        target: &dyn Node,
        depth: usize,
    ) -> Result<(), TransferError> {
        self.check_item(child.as_ref(), depth)?;
        self.entry_path.push(child.display_name());
        let copied = self.copy_entry(child, target, depth);
        self.entry_path.pop();
        copied
    }

    /// Use the directory listing to schedule runs, never to decide what
    /// to write. On SMB this saves a serialized stat per file. Backends
    /// without listing facts get the same no-follow query as before.
    fn copy_children_in_parallel(
        &mut self,
        mut entries: Vec<ListedChild>,
        target: &dyn Node,
        depth: usize,
    ) -> Result<(), TransferError> {
        let small =
            |entry: &ListedChild| matches!(entry.facts, Some((NodeKind::File, size)) if size <= SMALL_FILE);
        if entries.len() >= MIN_SMALL_FILES {
            for entry in &mut entries {
                self.cancel.check()?;
                if entry.facts.is_none() {
                    entry.facts = entry
                        .node
                        .info(Some(self.cancel))
                        .ok()
                        .map(|info| (info.kind, info.size));
                }
            }
        }
        let small_files = entries.iter().filter(|entry| small(entry)).count();
        let started = self.workers != Workers::Smb && self.pool.as_ref().is_some_and(FilePool::has_started);
        let parallel = small_files >= if started { 2 } else { MIN_SMALL_FILES };
        let mut entries = entries.into_iter();
        // Borrow runs directly from the listing. Only the jobs in the
        // bounded worker queue need storage of their own.
        while !entries.as_slice().is_empty() {
            let count = if parallel {
                entries.as_slice().iter().take_while(|entry| small(entry)).count()
            } else {
                0
            };
            if count >= 2 {
                self.copy_small_files(entries.by_ref().take(count), target, depth)?;
            } else if let Some(entry) = entries.next() {
                self.copy_one(entry.node, target, depth)?;
            }
        }
        Ok(())
    }

    /// Name and guard each file in order. Workers inspect it again just
    /// before copying. Changed kinds and large files return to the serial
    /// path, and failed files are asked about in the folder's order.
    fn copy_small_files(
        &mut self,
        run: impl ExactSizeIterator<Item = ListedChild>,
        target: &dyn Node,
        depth: usize,
    ) -> Result<(), TransferError> {
        // Nested in a run only when a file became a folder meanwhile.
        let Some(mut pool) = self.pool.take() else {
            for entry in run {
                self.copy_one(entry.node, target, depth)?;
            }
            return Ok(());
        };
        pool.start_run(self.workers, run.len());
        let copied = self.hand_out_files(&mut pool, run, target, depth);
        // Whatever happened, nothing writes into staging any more.
        pool.end_run();
        self.pool = Some(pool);
        copied
    }

    /// Hands every file of `run` to `pool` and takes in what became of it.
    fn hand_out_files(
        &mut self,
        pool: &mut FilePool,
        run: impl Iterator<Item = ListedChild>,
        target: &dyn Node,
        depth: usize,
    ) -> Result<(), TransferError> {
        let mut failed = Vec::new();
        for (index, entry) in run.enumerate() {
            let child = entry.node;
            self.cancel.wait_while_paused();
            self.check_item(child.as_ref(), depth)?;
            self.make_room(pool, &mut failed, target, depth)?;
            let mut made = None;
            match self.place(child.as_ref(), NodeKind::File, target, &mut made) {
                Ok(Some(child_target)) => pool.submit(FileJob {
                    index,
                    source: child,
                    target: child_target,
                }),
                Ok(None) => {}
                Err(error) => {
                    let error = self.name.apply(error);
                    // A safety stop (XFER-020) or the user's
                    // cancellation stops the item with its own error,
                    // as `check_item` does.
                    if self.stopped || self.cancel.is_cancelled() {
                        return Err(error);
                    }
                    // The files before it are asked about first, as
                    // when copied one at a time.
                    self.settle(pool, &mut failed, target, depth)?;
                    self.entry_path.push(child.display_name());
                    let asked = self.ask_again(child, target, depth, error, made);
                    self.entry_path.pop();
                    asked?;
                }
            }
        }
        self.settle(pool, &mut failed, target, depth)
    }

    /// Takes in the files workers finished, until the pool has room
    /// for another; once one of them failed or was not copied, waits for
    /// the rest and deals with it ([`Copier::settle`]) before handing out
    /// more.
    fn make_room(
        &mut self,
        pool: &mut FilePool,
        failed: &mut Vec<Finished>,
        target: &dyn Node,
        depth: usize,
    ) -> Result<(), TransferError> {
        loop {
            while let Some(finished) = pool.try_finished() {
                self.finish_small_file(finished, failed);
            }
            if !failed.is_empty() {
                return self.settle(pool, failed, target, depth);
            }
            if pool.has_room() {
                return Ok(());
            }
            if let Some(finished) = pool.wait_finished() {
                self.finish_small_file(finished, failed);
            }
        }
    }

    /// Takes in a file a worker finished: a copied one is reported and
    /// recorded, by what it was when the worker started it; a failed one
    /// is kept in `failed` to be asked about, and one that was no longer
    /// a regular file to be copied one at a time.
    fn finish_small_file(&mut self, finished: Finished, failed: &mut Vec<Finished>) {
        let Ok(Handled::Copied(info)) = finished.result else {
            failed.push(finished);
            return;
        };
        let source = finished.job.source;
        self.cancel.wait_while_paused();
        if !self.cancel.is_cancelled() {
            // Reported as a file copied in one block, so the run's bytes
            // and files add up as when copied one at a time (OPS-021).
            let name = source.display_name();
            let speed_limit_mib = self.copying.options.speed_limit_mib;
            let size = info.size;
            (self.emit)(file_progress(
                &name,
                FileStep::Writing { written: 0, total: 0 },
                true,
                speed_limit_mib,
            ));
            (self.emit)(file_progress(
                &name,
                FileStep::Writing {
                    written: size,
                    total: size,
                },
                false,
                speed_limit_mib,
            ));
        }
        if let Some(copied) = self.copied.as_deref_mut() {
            copied.push(CopiedItem { node: source, info });
        }
    }

    /// Waits for every file handed to `pool`, then, in the folder's order,
    /// asks about each that failed and copies it again one at a time or
    /// leaves it out as the user answers (OPS-047), and copies each that
    /// was no longer a regular file one at a time, as what it is now.
    fn settle(
        &mut self,
        pool: &mut FilePool,
        failed: &mut Vec<Finished>,
        target: &dyn Node,
        depth: usize,
    ) -> Result<(), TransferError> {
        while let Some(finished) = pool.wait_finished() {
            self.finish_small_file(finished, failed);
        }
        failed.sort_by_key(|finished| finished.job.index);
        for Finished { job, result } in failed.drain(..) {
            let error = match result {
                Ok(Handled::Copied(_)) => continue,
                // Nothing was made of it: copied as any other entry.
                Ok(Handled::Serial) => {
                    self.copy_one(job.source, target, depth)?;
                    continue;
                }
                Err(error) => error,
            };
            let error = self.name.apply(error);
            let made = Some(job.target.name());
            self.entry_path.push(job.source.display_name());
            let asked = self.ask_again(job.source, target, depth, error, made);
            self.entry_path.pop();
            asked?;
        }
        Ok(())
    }

    /// Asks about the entry `child`, which failed with `error` after its
    /// name `made` was taken in staging, and copies it again one at a
    /// time or leaves it out as the user answers. Nothing of it was
    /// reported, so there are no bytes to take back.
    fn ask_again(
        &mut self,
        child: Box<dyn Node>,
        target: &dyn Node,
        depth: usize,
        error: TransferError,
        made: Option<OsString>,
    ) -> Result<(), TransferError> {
        if self.entry_failed(child.as_ref(), target, error, made, None)? {
            self.copy_entry(child, target, depth)
        } else {
            Ok(())
        }
    }

    /// Copies the entry `child` of a folder into the folder `target`, at
    /// nesting `depth`. When it cannot be copied, the user is asked about
    /// it alone (OPS-047): what it left in staging is removed, then it is
    /// copied again or left out. An error the whole item stops for (a
    /// cancellation, a location that is gone) is returned.
    fn copy_entry(
        &mut self,
        child: Box<dyn Node>,
        target: &dyn Node,
        depth: usize,
    ) -> Result<(), TransferError> {
        loop {
            let copied_before = self.copied.as_deref().map_or(0, Vec::len);
            let checkpoint = self.accounting.map(Accounting::checkpoint);
            let mut made = None;
            let error = match self.try_entry(child.as_ref(), target, depth, &mut made) {
                Ok(Some(info)) => {
                    if let Some(copied) = self.copied.as_deref_mut() {
                        copied.push(CopiedItem { node: child, info });
                    }
                    return Ok(());
                }
                Ok(None) => return Ok(()),
                // The question and the report name the entry's real path.
                Err(error) => self.name.apply(error),
            };
            // A failed directory attempt may have recorded completed
            // descendants. Its staging can now be discarded, so none of
            // those records may authorize deleting originals during a move.
            if let Some(copied) = self.copied.as_deref_mut() {
                copied.truncate(copied_before);
            }
            if !self.entry_failed(child.as_ref(), target, error, made, checkpoint)? {
                return Ok(());
            }
        }
    }

    /// Asks about the entry `child` that failed with `error`, after its
    /// name `made` was taken in staging, and removes what it left there.
    /// Returns whether to copy it again, taking back the bytes it wrote
    /// since `checkpoint`, or an error when the whole item stops.
    fn entry_failed(
        &mut self,
        child: &dyn Node,
        target: &dyn Node,
        error: TransferError,
        made: Option<OsString>,
        checkpoint: Option<Checkpoint>,
    ) -> Result<bool, TransferError> {
        let decision = match self.failures.as_deref_mut() {
            // The user's cancellation explains any error, and a safety
            // stop is never one entry's problem.
            _ if self.cancel.is_cancelled() || self.stopped => EntryDecision::Fail,
            Some(failures) => failures.entry_failed(&self.entry_path.join("/"), &child.uri(), &error),
            None => EntryDecision::Fail,
        };
        match decision {
            EntryDecision::Fail => return Err(error),
            EntryDecision::Cancel => return Err(TransferError::Cancelled),
            EntryDecision::Retry | EntryDecision::Skip => {
                if let Some(name) = made {
                    self.discard_partial(target, name)?;
                }
            }
        }
        // The retry writes the discarded attempt's bytes again.
        if let (EntryDecision::Retry, Some(accounting), Some(checkpoint)) =
            (decision, self.accounting, checkpoint)
        {
            Accounting::roll_back(accounting, checkpoint);
        }
        Ok(decision == EntryDecision::Retry)
    }

    /// Copies the entry `child` into the folder `target` once; `made`
    /// receives the name it is copied under before anything is created.
    /// Returns what `child` was when it was read, or `None` when the
    /// destination cannot store it and the user left it out (XFER-028).
    fn try_entry(
        &mut self,
        child: &dyn Node,
        target: &dyn Node,
        depth: usize,
        made: &mut Option<OsString>,
    ) -> Result<Option<NodeInfo>, TransferError> {
        // XFER-017: inspected without following a symbolic link.
        let info = child.info(Some(self.cancel))?;
        let Some(child_target) = self.place(child, info.kind, target, made)? else {
            return Ok(None);
        };
        self.copy_inspected(child, child_target.as_ref(), &info, depth)?;
        Ok(Some(info))
    }

    /// The new place in the folder `target` of the entry `child`, of
    /// kind `kind`, which the write guard allowed; `made` receives
    /// its name. `None` when the destination cannot store it and the user
    /// left it out (XFER-028).
    fn place(
        &mut self,
        child: &dyn Node,
        kind: NodeKind,
        target: &dyn Node,
        made: &mut Option<OsString>,
    ) -> Result<Option<Box<dyn Node>>, TransferError> {
        // XFER-028: a name or link the destination cannot store.
        let Fix::Name(name) = self.unstorable.fix(child, Some(kind), self.cancel)? else {
            return Ok(None);
        };
        let child_target = child_node(target, &name)?;
        self.check_guard(child_target.as_ref())?;
        // XFER-028: a name made storable, or one the drive folds to another's
        // case, may be an earlier entry's. It stops the item, as a copy onto
        // it would, and is never taken for this entry's to remove.
        if self.unstorable.rules != StorageRules::default() && child_target.exists(Some(self.cancel)) {
            return Err(TransferError::Exists(crate::i18n::format_message(
                "An item named “{name}” already exists. Nothing was overwritten.",
                &[("name", &child_target.display_name())],
            )));
        }
        *made = Some(name);
        Ok(Some(child_target))
    }

    /// Asks the write guard about the final location of `target`, an
    /// entry in staging; a refusal is a safety stop of the whole item.
    fn check_guard(&mut self, target: &dyn Node) -> Result<(), TransferError> {
        let Some((guard, staged, published)) = &self.guard else {
            return Ok(());
        };
        // An entry's URI below the staged item, escaped as URIs escape
        // names, is its URI below the published item. Anything else is
        // asked about as it is.
        let uri = target.uri();
        let below = uri
            .strip_prefix(staged.as_str())
            .filter(|rest| rest.starts_with('/'));
        let final_uri = match below {
            Some(rest) => format!("{}{rest}", published.trim_end_matches('/')),
            None => uri,
        };
        let refused = guard(&final_uri);
        self.stopped |= refused.is_err();
        refused
    }

    /// Removes what a failed entry left in staging under `name` in the
    /// folder `target`: a part of a file, or a folder and what was copied
    /// into it. Staging is the engine's own, so this never touches the
    /// user's files.
    fn discard_partial(&mut self, target: &dyn Node, name: OsString) -> Result<(), TransferError> {
        let partial = child_node(target, name)?;
        if !partial.exists(Some(self.cancel)) {
            return Ok(());
        }
        self.modes.forget_below(&partial.uri());
        clean_staging(partial.as_ref())
    }

    /// Copies one file, or one link as a link, reporting its byte progress.
    /// While the user pauses, the copy waits between blocks (OPS-021). A
    /// regular file, which `regular` describes, is copied and checked as
    /// the run's copy options say; without options the backend copies it.
    /// The item itself (`depth` 0), a big regular file, is checkpointed in
    /// the run's journal, and continued from an interrupted run's
    /// checkpoint where it can be.
    fn copy_file(
        &mut self,
        source: &dyn Node,
        target: &dyn Node,
        regular: Option<&NodeInfo>,
        depth: usize,
    ) -> Result<(), TransferError> {
        let name = source.display_name();
        let cancel = self.cancel;
        let copying = self.copying;
        let speed_limit_mib = copying.options.speed_limit_mib;
        let resume = self.resume.take().filter(|_| depth == 0 && regular.is_some());
        let journal = self
            .journal
            .filter(|_| depth == 0 && target.resumes_partial_files())
            .zip(regular);
        if let Some((journal, info)) = journal {
            journal.file_started(info, resume.is_some());
        }
        let accounting = self.accounting;
        let emit = &mut *self.emit;
        let mut report = |step: FileStep, file_started: bool| {
            cancel.wait_while_paused();
            // Nothing more is reported once the user cancelled.
            if cancel.is_cancelled() {
                return;
            }
            emit(file_progress(&name, step, file_started, speed_limit_mib));
            if let (Some((journal, _)), FileStep::Writing { written, .. }) = (journal, step) {
                // After the copy's bytes are reported: the run's count
                // includes them. A cancellation stops the copy itself.
                let run_written = accounting.map_or(0, |counts| Accounting::checkpoint(counts).written());
                let _ = journal.checkpoint(target, written, run_written, cancel);
            }
        };
        // An explicit boundary lets the engine accumulate bytes even when
        // adjacent files have the same size, and count the files. It is
        // throttled after accounting.
        report(FileStep::Writing { written: 0, total: 0 }, true);
        if let Some(file) = resume {
            let info = regular.unwrap_or(&file.info);
            let resumed = copy_resumed(source, info, target, file, copying, cancel, &mut |step| {
                report(step, false);
            })?;
            if resumed {
                return Ok(());
            }
            remove_partial(target)?;
            // Copied again from its start: the old checkpoint no longer
            // describes what is in staging.
            if let Some((journal, info)) = journal {
                journal.file_started(info, false);
            }
        }
        match regular.filter(|_| copying.options.streams()) {
            Some(info) => copy_checked(source, info, target, copying, cancel, &mut |step| {
                report(step, false);
            }),
            None => source.copy_file(target, cancel, &mut |written, total| {
                report(FileStep::Writing { written, total }, false);
            }),
        }
    }
}

/// The report of `step` of copying the file `name`; `file_started` for
/// the first report of a file.
fn file_progress(name: &str, step: FileStep, file_started: bool, speed_limit_mib: u32) -> Progress {
    // Reading a copy back writes nothing more: the bytes written stay
    // where they are, and the label says what happens.
    let (label, done, written, total, verifying) = match step {
        FileStep::Writing { written, total } => {
            (copy_label(name, written, total), written, written, total, false)
        }
        FileStep::Verifying { read, total } => (verify_label(name), read, total, total, true),
    };
    Progress {
        label,
        fraction: progress_fraction(done, total),
        scope: ProgressScope::File,
        bytes: Some(ByteProgress {
            file_written: written,
            file_size: total,
            // The engine fills in what the batch writes.
            batch_size: None,
            batch_written: 0,
            file_started,
            verifying,
            speed_limit_mib,
        }),
        items: None,
        name: Some(name.to_owned()),
    }
}

/// Removes the partial copy `target` an interrupted run left in staging
/// the engine took over, before the item is copied again from its start;
/// nothing to do when there is none.
fn remove_partial(target: &dyn Node) -> Result<(), TransferError> {
    match target.info(None) {
        Ok(_) => clean_staging(target),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(error),
    }
}
