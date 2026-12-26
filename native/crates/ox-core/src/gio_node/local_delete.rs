// SPDX-License-Identifier: AGPL-3.0-only
//! Deletion of local items relative to pinned folder descriptors: the
//! user's confirmed permanent deletions and the engine's own staging.
//!
//! Ports `GioNode._delete_recursive` in `v2.0.0:desktop/gio_backend.py` and
//! `_clean_staging` in `v2.0.0:desktop/operations.py` for `file:` items, with
//! stronger protection than the Python app's path-based walks.
//!
//! Rules enforced here (XFER-015 for the user's deletions, XFER-002 for
//! staging cleanup):
//! - The folder that holds the item is opened once, following symbolic
//!   links like the path the user saw (`~/Music` may be a link to a data
//!   drive). Everything below it is reached through descriptors without
//!   following links, so renaming a folder or swapping it for a link during
//!   the deletion cannot redirect it into another tree.
//! - A symbolic link is removed as a link; its target is never touched.
//! - A folder is checked to still be the folder that was opened before each
//!   of its items and before it is removed; otherwise the deletion stops.
//! - A user deletion asks the write guard about every item (XFER-020) and
//!   can be cancelled; the nesting limit applies.
//! - Staging cleanup starts only while the staging name still leads to the
//!   folder the engine created, and makes each of its folders owner-only
//!   before emptying it (a copied read-only mode must not block cleanup).
//!   It ignores cancellation: it runs after a cancelled copy.
//! - A deletion never leaves the drive the item is on. A mount point (a
//!   drive, share or bind mount) is refused as the item, and a mount inside
//!   the item stops the deletion before anything is removed when the mount
//!   table shows it, or before the walk enters it otherwise.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;

use gio::prelude::*;
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, Stat};

use crate::safe_walk::{identity_of, mount_of, require_same_item, require_still_named, Mount};
use crate::transfer::{
    check_cancelled, nesting_error, Cancellation, ItemIdentity, NodeKind, TransferError, WriteGuard,
    MAX_DEPTH, PRIVATE_DIRECTORY_MODE, STAGING_LEVELS,
};

/// Minimum total entries in a folder before spawning scoped worker threads.
/// Smaller folders stay on the calling thread with zero thread-spawn overhead.
const PARALLEL_ENTRY_THRESHOLD: usize = 64;

/// Minimum sibling subdirectories in a folder before distributing their
/// subtrees across scoped worker threads.
const PARALLEL_DIR_THRESHOLD: usize = 4;

/// Upper bound on concurrent deletion workers on non-rotational storage.
const MAX_PARALLEL_WORKERS: usize = 4;

/// Number of leaf entries each worker claims per atomic fetch when a folder
/// contains no subdirectories, keeping atomic contention negligible.
const LEAF_BATCH_SIZE: usize = 16;

/// Scheduling niceness applied best-effort to spawned deletion worker threads
/// so foreground UI and interactive I/O stay responsive.
const WORKER_NICE: i32 = 10;

/// Returns `true` when Linux sysfs reports that block device `(major, minor)`
/// is backed by rotational (HDD) media. Falls back to `false` (SSD / virtual
/// filesystem) when sysfs has no rotational attribute.
fn is_rotational_device(major: u32, minor: u32) -> bool {
    let direct = format!("/sys/dev/block/{major}:{minor}/queue/rotational");
    let parent = format!("/sys/dev/block/{major}:{minor}/../queue/rotational");
    for candidate in [direct, parent] {
        if let Ok(contents) = std::fs::read_to_string(candidate) {
            return contents.trim() == "1";
        }
    }
    false
}

/// Chooses how many worker threads to use for `drive`: `1` on rotational
/// drives to avoid seek thrashing, or `min(4, available_parallelism)` on
/// non-rotational / virtual filesystems.
fn parallel_worker_count(drive: Option<Mount>) -> usize {
    if let Some(mount) = drive {
        if is_rotational_device(mount.device.0, mount.device.1) {
            return 1;
        }
    }
    thread::available_parallelism().map_or(1, |count| count.get().min(MAX_PARALLEL_WORKERS))
}

/// Permanently deletes the local item at `path` and everything inside it.
/// When the caller found it to be something other than a folder (`kind`),
/// nothing inside it is touched: a folder that has taken its place since
/// is removed only while it is empty.
///
/// # Errors
///
/// The first failure, the guard's refusal, the nesting limit or
/// [`TransferError::Cancelled`]; items not yet reached stay in place.
pub(super) fn delete_tree(
    path: &Path,
    kind: Option<NodeKind>,
    cancel: &Cancellation,
    guard: Option<&WriteGuard>,
) -> Result<(), TransferError> {
    cancel.check()?;
    refuse_mounts_in(path)?;
    let mut deletion = Deletion {
        cancel: Some(cancel),
        guard,
        max_depth: MAX_DEPTH,
        folders: FolderAccess::AsFound,
        enter_root: kind.is_none_or(|kind| kind == NodeKind::Directory),
        root_identity: None,
        drive: None,
        parallel_workers: 1,
    };
    deletion.delete_path(path)
}

/// The items directly in one local folder, deleted one at a time by the
/// rules of [`delete_tree`], with the folder opened and the mount table
/// read once for all of them: emptying a Recycle Bin of thousands of items
/// otherwise reads the mount table once per item.
///
/// The mount table is only the first check: the walk still compares each
/// item's drive with the folder's, so a mount made since is refused too.
///
/// Meant for items that leave the Trash for good: as the Trash backend of
/// `GVfs` does when it empties a trashed folder, each folder inside an
/// item is made owner-only before it is emptied, so a read-only folder
/// the user owns does not keep the rest. A folder the user may not change
/// still stops the deletion.
pub(crate) struct FolderDeletion {
    /// The folder, as given.
    folder: PathBuf,
    /// The folder with its links resolved, as the mount table names it.
    resolved: Option<PathBuf>,
    /// The pinned folder.
    pinned: OwnedFd,
    /// Its drive; nothing on another one is deleted.
    drive: Mount,
    /// The mount points when the folder was opened, if they could be read.
    mount_points: Option<std::collections::HashSet<PathBuf>>,
}

impl FolderDeletion {
    /// Opens the folder at the absolute `folder`.
    ///
    /// # Errors
    ///
    /// A path that is not absolute or holds `..`, and a folder that cannot
    /// be opened.
    pub(crate) fn open(folder: &Path) -> Result<Self, TransferError> {
        let pinned = open_parent(folder)?;
        let drive = mount_of(pinned.as_fd(), c"", AtFlags::EMPTY_PATH)?;
        Ok(Self {
            folder: folder.to_path_buf(),
            resolved: std::fs::canonicalize(folder).ok(),
            pinned,
            drive,
            mount_points: crate::sizes::mounts::read_mount_points().ok(),
        })
    }

    /// Permanently deletes `name`, one component directly in the folder,
    /// and everything inside it, as [`delete_tree`] deletes an item whose
    /// kind the caller did not find.
    ///
    /// # Errors
    ///
    /// As [`delete_tree`]; a `name` that is not one component is refused.
    pub(crate) fn delete(&self, name: &OsStr, cancel: &Cancellation) -> Result<(), TransferError> {
        cancel.check()?;
        let is_one_component =
            !name.is_empty() && name != "." && name != ".." && !name.as_bytes().contains(&b'/');
        if !is_one_component {
            return Err(TransferError::failed(crate::i18n::gettext(
                "Choose a file or folder to delete.",
            )));
        }
        let path = self.folder.join(name);
        if let (Some(mount_points), Some(resolved)) = (&self.mount_points, &self.resolved) {
            let item = resolved.join(name);
            match first_mount_in(&item, mount_points) {
                Some(mount_point) if *mount_point == item => return Err(mount_point_refusal(&path)),
                Some(mount_point) => {
                    let inside = mount_point.strip_prefix(&item).unwrap_or(mount_point);
                    return Err(mount_inside_refusal(&path.join(inside)));
                }
                None => {}
            }
        }
        let deletion = Deletion {
            cancel: Some(cancel),
            guard: None,
            max_depth: MAX_DEPTH,
            folders: FolderAccess::MadePrivate,
            enter_root: true,
            root_identity: None,
            drive: Some(self.drive),
            parallel_workers: parallel_worker_count(Some(self.drive)),
        };
        deletion.delete_at(self.pinned.as_fd(), name, &path, 0)
    }

    /// Removes the file or link `name`, one component directly in the
    /// folder; a folder of that name is refused, never entered.
    ///
    /// # Errors
    ///
    /// The system's error, also for a folder, and for a `name` that is
    /// not one component.
    pub(crate) fn remove_file(&self, name: &OsStr) -> Result<(), TransferError> {
        if name.is_empty() || name.as_bytes().contains(&b'/') {
            return Err(TransferError::failed(crate::i18n::gettext(
                "Choose a file or folder to delete.",
            )));
        }
        fs::unlinkat(self.pinned.as_fd(), name, AtFlags::empty())?;
        Ok(())
    }
}

/// Removes the staging tree at `path`, which the engine created. With
/// `created`, the tree is removed only while its name still leads to that
/// folder.
///
/// # Errors
///
/// The first item that cannot be removed, or a staging name that now leads
/// to another item; the rest stays for the caller to report.
pub(super) fn delete_staging(path: &Path, created: Option<ItemIdentity>) -> Result<(), TransferError> {
    let mut deletion = Deletion {
        cancel: None,
        guard: None,
        // The staging folder and its payload add two levels to the tree.
        max_depth: MAX_DEPTH + STAGING_LEVELS,
        folders: FolderAccess::MadePrivate,
        enter_root: true,
        root_identity: created,
        drive: None,
        parallel_workers: 1,
    };
    deletion.delete_path(path)
}

/// Pins the folder that contains the item, resolving symbolic links in its
/// path once, as the user's view of the path does. The descriptor is
/// `O_PATH`: it only anchors the `*at` calls below it.
fn open_parent(path: &Path) -> Result<OwnedFd, TransferError> {
    // XFER-015: GIO paths are absolute and free of `..`. Anything else means
    // the path is not the one the user saw, and `..` after a link would
    // resolve to the link target's parent, not the folder shown.
    let has_parent_reference = path.components().any(|part| part == Component::ParentDir);
    if !path.is_absolute() || has_parent_reference {
        return Err(TransferError::failed(crate::i18n::gettext(
            "Open the actual folder before deleting its contents.",
        )));
    }
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    fs::open(path, flags, Mode::empty()).map_err(|errno| {
        TransferError::failed(format!(
            "The folder {} could not be opened for deletion. {}",
            path.display(),
            std::io::Error::from(errno)
        ))
    })
}

/// Whether folders keep their modes while they are emptied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderAccess {
    /// The user's folders are never changed; a read-only one stops the
    /// deletion.
    AsFound,
    /// The engine's own staging folders become owner-only first.
    MadePrivate,
}

/// A folder that has been opened and pinned against swaps while its children
/// are removed.
#[derive(Clone, Copy)]
struct PinnedFolder<'a> {
    parent: BorrowedFd<'a>,
    name: &'a OsStr,
    opened: &'a Stat,
    folder: BorrowedFd<'a>,
    path: &'a Path,
    depth: usize,
}

/// One descriptor-pinned deletion and its rules.
#[derive(Clone, Copy)]
struct Deletion<'a> {
    /// Stops between items once cancelled; `None` for staging cleanup.
    cancel: Option<&'a Cancellation>,
    /// Asked about every item before it is removed.
    guard: Option<&'a WriteGuard>,
    /// The deepest nesting walked.
    max_depth: usize,
    /// Whether folders are made owner-only before they are emptied.
    folders: FolderAccess,
    /// Whether the deleted item may be entered when it is a folder.
    enter_root: bool,
    /// The identity the deleted item itself must have, when known.
    root_identity: Option<ItemIdentity>,
    /// The mount of the folder that holds the item, once it is opened;
    /// nothing on another mount is deleted.
    drive: Option<Mount>,
    /// Maximum scoped worker threads to spawn for large folders on
    /// non-rotational media; `1` disables parallel spawning.
    parallel_workers: usize,
}

impl Deletion<'_> {
    /// Returns a copy of this deletion forced onto a single thread, used
    /// inside spawned workers so nested folders never oversubscribe threads.
    fn sequential(&self) -> Self {
        Self {
            parallel_workers: 1,
            ..*self
        }
    }

    /// Deletes the item at the absolute `path`.
    fn delete_path(&mut self, path: &Path) -> Result<(), TransferError> {
        let parent = path.parent().ok_or_else(|| {
            TransferError::failed(crate::i18n::gettext("Filesystem roots cannot be deleted."))
        })?;
        let name = path.file_name().ok_or_else(|| {
            TransferError::failed(crate::i18n::gettext("Choose a file or folder to delete."))
        })?;
        let parent_folder = open_parent(parent)?;
        self.drive = Some(mount_of(parent_folder.as_fd(), c"", AtFlags::EMPTY_PATH)?);
        self.parallel_workers = parallel_worker_count(self.drive);
        self.delete_at(parent_folder.as_fd(), name, path, 0)
    }

    /// Deletes `name` inside the pinned folder `parent`; `path` is its full
    /// path, used only for the write guard.
    fn delete_at(
        &self,
        parent: BorrowedFd<'_>,
        name: &OsStr,
        path: &Path,
        depth: usize,
    ) -> Result<(), TransferError> {
        check_cancelled(self.cancel)?;
        if depth > self.max_depth {
            return Err(nesting_error());
        }
        if let Some(guard) = self.guard {
            guard(gio::File::for_path(path).uri().as_str())?;
        }
        let seen = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if depth == 0 {
            // XFER-002: cleanup refuses a folder moved in under the staging
            // name; only the folder the engine created is removed.
            self.require_root_identity(&seen)?;
            // A file can be a mount point too (a bind mount of a file).
            self.require_same_drive(parent, name, path, depth)?;
        }
        if FileType::from_raw_mode(seen.st_mode) == FileType::Directory {
            if depth == 0 && !self.enter_root {
                // The caller found no folder here and checked nothing
                // inside it: a folder that took its place goes only while
                // it is empty.
                check_cancelled(self.cancel)?;
                fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
                return Ok(());
            }
            return self.delete_folder(parent, name, path, &seen, depth);
        }
        // unlinkat removes a link itself. If the name raced into a folder,
        // it fails rather than traversing or recursively removing it.
        check_cancelled(self.cancel)?;
        fs::unlinkat(parent, name, AtFlags::empty())?;
        Ok(())
    }

    /// Empties and removes the folder `name`, which was `seen` as a folder
    /// without following links.
    fn delete_folder(
        &self,
        parent: BorrowedFd<'_>,
        name: &OsStr,
        path: &Path,
        seen: &Stat,
        depth: usize,
    ) -> Result<(), TransferError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let folder = fs::openat(parent, name, flags, Mode::empty())?;
        let opened = fs::fstat(&folder)?;
        // XFER-015: the name was swapped for another folder between the
        // `lstat` and the open; stop before touching anything inside it.
        require_same_item(seen, &opened)?;
        // A drive mounted on this folder (also one mounted after the mount
        // table was read): the descriptor is on that drive, so stop before
        // reading anything inside it.
        self.require_drive(mount_of(folder.as_fd(), c"", AtFlags::EMPTY_PATH)?, path, depth)?;
        if self.folders == FolderAccess::MadePrivate {
            // Through the pinned descriptor, so the mode lands on this folder.
            fs::fchmod(&folder, Mode::from_raw_mode(PRIVATE_DIRECTORY_MODE))?;
        }
        let pinned = PinnedFolder {
            parent,
            name,
            opened: &opened,
            folder: folder.as_fd(),
            path,
            depth,
        };
        if self.parallel_workers <= 1 {
            self.delete_folder_streaming(pinned)?;
        } else {
            self.delete_folder_adaptive(pinned)?;
        }
        check_cancelled(self.cancel)?;
        require_still_named(parent, name, &opened)?;
        fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        Ok(())
    }

    /// Streams and deletes every entry of `pinned` on the calling thread with
    /// zero entry-list allocation.
    fn delete_folder_streaming(&self, pinned: PinnedFolder<'_>) -> Result<(), TransferError> {
        for entry in Dir::read_from(pinned.folder)? {
            check_cancelled(self.cancel)?;
            let entry = entry?;
            let child_name = OsStr::from_bytes(entry.file_name().to_bytes());
            if child_name == "." || child_name == ".." {
                continue;
            }
            // Stop if the folder's name was swapped after opening. All I/O
            // still goes through its descriptor, so even a swap after this
            // check cannot redirect the next item's deletion.
            require_still_named(pinned.parent, pinned.name, pinned.opened)?;
            self.delete_at(
                pinned.folder,
                child_name,
                &pinned.path.join(child_name),
                pinned.depth + 1,
            )?;
        }
        Ok(())
    }

    /// Reads `pinned`'s entries and stays single-threaded below the parallel
    /// thresholds; for large flat folders or folders with multiple sibling
    /// subdirectories on non-rotational media, fans out across scoped workers.
    fn delete_folder_adaptive(&self, pinned: PinnedFolder<'_>) -> Result<(), TransferError> {
        let mut entries = Vec::new();
        let mut dir_count = 0usize;
        for entry in Dir::read_from(pinned.folder)? {
            check_cancelled(self.cancel)?;
            let entry = entry?;
            let child_name = OsStr::from_bytes(entry.file_name().to_bytes());
            if child_name == "." || child_name == ".." {
                continue;
            }
            if entry.file_type() == FileType::Directory {
                dir_count += 1;
            }
            entries.push(child_name.to_os_string());
        }
        let use_parallel = entries.len() >= PARALLEL_ENTRY_THRESHOLD || dir_count >= PARALLEL_DIR_THRESHOLD;
        if use_parallel {
            self.delete_entries_parallel(pinned, &entries, dir_count > 0)
        } else {
            for child_name in &entries {
                check_cancelled(self.cancel)?;
                require_still_named(pinned.parent, pinned.name, pinned.opened)?;
                self.delete_at(
                    pinned.folder,
                    child_name,
                    &pinned.path.join(child_name),
                    pinned.depth + 1,
                )?;
            }
            Ok(())
        }
    }

    /// Deletes `entries` inside `pinned` across up to `self.parallel_workers`
    /// scoped threads, preserving `dirfd`-pinning, write guards, cancellation
    /// and first-error reporting.
    fn delete_entries_parallel(
        &self,
        pinned: PinnedFolder<'_>,
        entries: &[OsString],
        has_dirs: bool,
    ) -> Result<(), TransferError> {
        let worker_count = self.parallel_workers.min(entries.len()).max(1);
        let batch_size = if has_dirs { 1 } else { LEAF_BATCH_SIZE };
        let next_index = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let first_error: Mutex<Option<TransferError>> = Mutex::new(None);
        let worker_deletion = self.sequential();

        thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    // Best-effort lower scheduling priority on spawned worker
                    // threads only; never alters the caller thread's priority.
                    let _ = rustix::process::setpriority_process(None, WORKER_NICE);
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            break;
                        }
                        let start = next_index.fetch_add(batch_size, Ordering::Relaxed);
                        if start >= entries.len() {
                            break;
                        }
                        let end = (start + batch_size).min(entries.len());
                        for child_name in &entries[start..end] {
                            if failed.load(Ordering::Relaxed) {
                                return;
                            }
                            let step = check_cancelled(worker_deletion.cancel)
                                .and_then(|()| require_still_named(pinned.parent, pinned.name, pinned.opened))
                                .and_then(|()| {
                                    worker_deletion.delete_at(
                                        pinned.folder,
                                        child_name,
                                        &pinned.path.join(child_name),
                                        pinned.depth + 1,
                                    )
                                });
                            if let Err(err) = step {
                                failed.store(true, Ordering::Relaxed);
                                let mut slot = first_error.lock().unwrap_or_else(PoisonError::into_inner);
                                if slot.is_none() {
                                    *slot = Some(err);
                                }
                                return;
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = first_error.into_inner().unwrap_or_else(PoisonError::into_inner) {
            return Err(err);
        }
        Ok(())
    }

    /// Refuses to go on when `name` in `parent` is on another mount than
    /// the folder that holds the deleted item: it is a mount point.
    fn require_same_drive(
        &self,
        parent: BorrowedFd<'_>,
        name: &OsStr,
        path: &Path,
        depth: usize,
    ) -> Result<(), TransferError> {
        let mount = mount_of(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        self.require_drive(mount, path, depth)
    }

    /// Refuses `mount`, the mount of the item at `path`, unless it is the
    /// drive the deletion started on.
    fn require_drive(&self, mount: Mount, path: &Path, depth: usize) -> Result<(), TransferError> {
        match self.drive {
            Some(drive) if !drive.is_same_as(mount) => Err(if depth == 0 {
                mount_point_refusal(path)
            } else {
                contained_mount_refusal(path)
            }),
            _ => Ok(()),
        }
    }

    /// Refuses an item other than the one the engine recorded, for example
    /// another folder moved in under the staging name by someone who can
    /// write to the destination.
    fn require_root_identity(&self, seen: &Stat) -> Result<(), TransferError> {
        match self.root_identity {
            Some(expected) if expected != identity_of(seen) => Err(TransferError::failed(
                crate::i18n::gettext("Another item now has the staging folder's name. It was left in place."),
            )),
            _ => Ok(()),
        }
    }
}

/// Refuses to delete the item at `path` when the mount table shows that it
/// is a mount point or that something is mounted inside it. Nothing has
/// been deleted yet. When the mount table cannot be read, the walk's own
/// checks still keep the deletion on its drive.
fn refuse_mounts_in(path: &Path) -> Result<(), TransferError> {
    let Ok(mount_points) = crate::sizes::mounts::read_mount_points() else {
        return Ok(());
    };
    let Some(item) = resolved_item_path(path) else {
        return Ok(());
    };
    match first_mount_in(&item, &mount_points) {
        Some(mount_point) if *mount_point == item => Err(mount_point_refusal(path)),
        Some(mount_point) => {
            let inside = mount_point.strip_prefix(&item).unwrap_or(mount_point);
            Err(mount_inside_refusal(&path.join(inside)))
        }
        None => Ok(()),
    }
}

/// `path` with the symbolic links of its folder resolved, as the mount
/// table names mount points. The item itself is not followed: a link is
/// deleted as a link.
fn resolved_item_path(path: &Path) -> Option<PathBuf> {
    let folder = std::fs::canonicalize(path.parent()?).ok()?;
    Some(folder.join(path.file_name()?))
}

/// The mount point that is `item` itself, or else the first one inside it
/// in path order.
fn first_mount_in<'m>(
    item: &Path,
    mount_points: impl IntoIterator<Item = &'m PathBuf>,
) -> Option<&'m PathBuf> {
    mount_points
        .into_iter()
        .filter(|mount_point| mount_point.starts_with(item))
        .min()
}

/// The refusal to delete an item because the mount table shows a mount
/// at `path` inside it, before anything was deleted.
fn mount_inside_refusal(path: &Path) -> TransferError {
    TransferError::failed(crate::i18n::format_message(
        "A drive or share is mounted at {path}, inside the item being deleted. Nothing was \
         deleted. Unmount it first.",
        &[("path", &path.display().to_string())],
    ))
}

/// The refusal to delete a mount point.
fn mount_point_refusal(path: &Path) -> TransferError {
    TransferError::failed(crate::i18n::format_message(
        "{path} is where a drive or share is mounted, so it was not deleted. Unmount it first.",
        &[("path", &path.display().to_string())],
    ))
}

/// The refusal to enter the mount point at `path` inside the deleted item.
fn contained_mount_refusal(path: &Path) -> TransferError {
    TransferError::failed(crate::i18n::format_message(
        "A drive or share is mounted at {path}. Deleting never goes into another drive, so it \
         stopped there. Unmount it first.",
        &[("path", &path.display().to_string())],
    ))
}

#[cfg(test)]
mod mount_tests;

#[cfg(test)]
mod tests {
    //! GIO only produces absolute paths without `..`, so the integration
    //! tests in `tests/gio_node_cases/removal.rs` cannot reach the refusal
    //! of other paths; it is tested here.

    use super::*;
    use crate::test_support::temporary_folder;

    /// parity: XFER-015
    #[test]
    fn a_relative_or_dotdot_path_is_refused_before_anything_is_opened() {
        let refusal = TransferError::failed("Open the actual folder before deleting its contents.");

        let relative = open_parent(Path::new("relative")).err();
        let through_parent = open_parent(Path::new("/tmp/a/../b")).err();

        assert_eq!(relative, Some(refusal.clone()));
        assert_eq!(through_parent, Some(refusal));
    }

    /// parity: XFER-015
    #[test]
    fn an_absolute_folder_path_is_opened() {
        let root = temporary_folder();

        let opened = open_parent(root.path());

        assert!(opened.is_ok(), "{:?}", opened.err());
    }

    /// A folder that took the place of an item the caller found to be a
    /// file is never emptied: the caller checked nothing inside it.
    ///
    /// parity: XFER-015, XFER-020
    #[test]
    fn a_folder_found_as_a_file_is_removed_only_while_empty() {
        let root = temporary_folder();
        let full = root.path().join("full");
        std::fs::create_dir(&full).expect("create the folder");
        std::fs::write(full.join("kept"), b"kept").expect("write");
        let empty = root.path().join("empty");
        std::fs::create_dir(&empty).expect("create the folder");

        let full_deleted = delete_tree(&full, Some(NodeKind::File), &Cancellation::new(), None);
        let empty_deleted = delete_tree(&empty, Some(NodeKind::File), &Cancellation::new(), None);

        assert!(full_deleted.is_err());
        assert_eq!(std::fs::read(full.join("kept")).expect("read"), b"kept");
        assert_eq!(empty_deleted, Ok(()));
        assert!(!empty.exists());
    }

    #[test]
    fn parallel_delete_removes_large_flat_directory() {
        let root = temporary_folder();
        let target = root.path().join("flat_500");
        std::fs::create_dir(&target).expect("create target dir");
        for i in 0..500 {
            std::fs::write(target.join(format!("file_{i:04}.txt")), b"payload").expect("write file");
        }

        let outcome = delete_tree(&target, Some(NodeKind::Directory), &Cancellation::new(), None);

        assert_eq!(outcome, Ok(()));
        assert!(!target.exists());
    }

    #[test]
    fn parallel_delete_removes_nested_directory_tree() {
        let root = temporary_folder();
        let target = root.path().join("nested_20x30");
        std::fs::create_dir(&target).expect("create target dir");
        for dir_idx in 0..20 {
            let sub = target.join(format!("dir_{dir_idx:02}"));
            std::fs::create_dir(&sub).expect("create subdir");
            for file_idx in 0..30 {
                std::fs::write(sub.join(format!("item_{file_idx:02}.dat")), b"data")
                    .expect("write nested file");
            }
        }

        let outcome = delete_tree(&target, Some(NodeKind::Directory), &Cancellation::new(), None);

        assert_eq!(outcome, Ok(()));
        assert!(!target.exists());
    }

    #[test]
    fn parallel_delete_honours_cancellation() {
        let root = temporary_folder();
        let target = root.path().join("cancel_parallel");
        std::fs::create_dir(&target).expect("create target dir");
        for i in 0..200 {
            std::fs::write(target.join(format!("file_{i:04}.txt")), b"x").expect("write file");
        }
        let cancel = Cancellation::new();
        let seen = AtomicUsize::new(0);
        let cancel_clone = cancel.clone();
        let guard = move |_uri: &str| -> Result<(), TransferError> {
            if seen.fetch_add(1, Ordering::Relaxed) >= 20 {
                cancel_clone.cancel();
            }
            Ok(())
        };

        let outcome = delete_tree(&target, Some(NodeKind::Directory), &cancel, Some(&guard));

        assert_eq!(outcome, Err(TransferError::Cancelled));
        assert!(
            target.exists(),
            "cancelled deletion leaves the root folder in place"
        );
    }

    #[test]
    fn parallel_delete_honours_write_guard_refusal() {
        let root = temporary_folder();
        let target = root.path().join("guard_parallel");
        std::fs::create_dir(&target).expect("create target dir");
        let protected = target.join("protected.txt");
        for i in 0..150 {
            std::fs::write(target.join(format!("file_{i:04}.txt")), b"x").expect("write file");
        }
        std::fs::write(&protected, b"keep me").expect("write protected file");
        let protected_uri = gio::File::for_path(&protected).uri().to_string();
        let refusal = TransferError::failed("Protected item.");
        let refusal_clone = refusal.clone();
        let guard = move |uri: &str| -> Result<(), TransferError> {
            if uri == protected_uri {
                Err(refusal_clone.clone())
            } else {
                Ok(())
            }
        };

        let outcome = delete_tree(
            &target,
            Some(NodeKind::Directory),
            &Cancellation::new(),
            Some(&guard),
        );

        assert_eq!(outcome, Err(refusal));
        assert!(protected.exists(), "protected file must never be deleted");
        assert_eq!(std::fs::read(&protected).expect("read protected"), b"keep me");
    }
}
