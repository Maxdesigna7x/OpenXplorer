// SPDX-License-Identifier: AGPL-3.0-only
//! Items on this computer read, listed, copied, renamed and removed with
//! system calls instead of through GIO, which spends several times the
//! file system's own time on each small item.
//!
//! Each function answers only what it can answer exactly as GIO would.
//! Anything else (an item that cannot be read, a name that is taken, a
//! file system without a call) is left to the caller's GIO call, which
//! does it or says why it cannot, so what the user is told stays the same.
//!
//! What GIO does besides is kept: a copy gets the original's permissions,
//! modification time and extended attributes (colour tags among them), and
//! an item that may have metadata of the desktop's own, such as a custom
//! icon, is still renamed and removed by GIO ([`desktop_metadata`]).

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Stat, Timespec, Timestamps, CWD, UTIME_OMIT,
};
use rustix::io::Errno;
use xattr::FileExt as _;

use super::desktop_metadata;
use crate::transfer::{
    check_cancelled, Cancellation, ItemIdentity, NodeInfo, NodeKind, TransferError, MAX_DEPTH,
};

/// The permission bits of a mode, without the file type bits.
const PERMISSION_BITS: u32 = 0o7777;

/// The most bytes moved in one read and write.
const BLOCK: usize = 128 * 1024;

/// How the names of the extended attributes GIO's copy gives a copy start.
const USER_ATTRIBUTES: &[u8] = b"user.";

/// What the item at `path` is, never what a link to it points at
/// (XFER-017).
///
/// # Errors
///
/// The system's, [`Errno::NOENT`] for an item that is not there.
pub(super) fn info(path: &Path) -> Result<NodeInfo, Errno> {
    rustix::fs::lstat(path).map(|stat| node_info(&stat))
}

/// What `stat` describes, in the precision GIO reports it in: a time in
/// microseconds and a device number of 32 bits, so that it compares equal
/// with what [`super::query::node_info`] says of the same item.
fn node_info(stat: &Stat) -> NodeInfo {
    let modified = u64::try_from(stat.st_mtime).ok().and_then(|seconds| {
        let microseconds = stat.st_mtime_nsec / 1000;
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds) + Duration::from_micros(microseconds))
    });
    NodeInfo {
        kind: node_kind(FileType::from_raw_mode(stat.st_mode)),
        size: u64::try_from(stat.st_size).unwrap_or(0),
        mode: Some(stat.st_mode & PERMISSION_BITS),
        modified,
        identity: Some(ItemIdentity {
            device: stat.st_dev & u64::from(u32::MAX),
            inode: stat.st_ino,
        }),
    }
}

fn node_kind(file_type: FileType) -> NodeKind {
    match file_type {
        FileType::Directory => NodeKind::Directory,
        FileType::RegularFile => NodeKind::File,
        FileType::Symlink => NodeKind::Symlink,
        _ => NodeKind::Special,
    }
}

/// What a listing says about each item besides its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Facts {
    /// Its kind.
    Kind,
    /// Its kind, and a file's size.
    KindAndSize,
}

/// One item of a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Listed {
    pub(super) name: OsString,
    /// Its kind and size, never those of a link's target; the size is 0
    /// where only the kind was asked for. `None` when it cannot be read.
    pub(super) facts: Option<(NodeKind, u64)>,
}

/// Every item of the folder at `path`, hidden ones too, in the order of
/// their inodes, as GIO lists them, which on a disk is about the order
/// they were written in. `None` when `path` is not a real folder
/// (XFER-017: a link to one is refused) or cannot be listed.
///
/// # Errors
///
/// Only [`TransferError::Cancelled`].
pub(super) fn list(
    path: &Path,
    facts: Facts,
    cancel: Option<&Cancellation>,
) -> Result<Option<Vec<Listed>>, TransferError> {
    check_cancelled(cancel)?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let Ok(folder) = rustix::fs::open(path, flags, Mode::empty()) else {
        return Ok(None);
    };
    let Ok(entries) = Dir::read_from(&folder) else {
        return Ok(None);
    };
    let mut listed = Vec::new();
    for entry in entries {
        check_cancelled(cancel)?;
        let Ok(entry) = entry else {
            return Ok(None);
        };
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        let known = entry.file_type();
        let needs_stat =
            known == FileType::Unknown || (facts == Facts::KindAndSize && known == FileType::RegularFile);
        let facts = if needs_stat {
            match rustix::fs::statat(&folder, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => Some((
                    node_kind(FileType::from_raw_mode(stat.st_mode)),
                    u64::try_from(stat.st_size).unwrap_or(0),
                )),
                // Gone since it was listed.
                Err(Errno::NOENT) => continue,
                Err(_) => None,
            }
        } else {
            Some((node_kind(known), 0))
        };
        listed.push((
            entry.ino(),
            Listed {
                name: OsStr::from_bytes(name.to_bytes()).to_owned(),
                facts,
            },
        ));
    }
    listed.sort_by_key(|(inode, _)| *inode);
    Ok(Some(listed.into_iter().map(|(_, item)| item).collect()))
}

/// Copies the regular file at `source`, when it holds at most `limit`
/// bytes, to the new file at `target`, and gives it the original's
/// permissions, modification time and extended attributes. Returns what
/// the original was when it was opened to be copied, or `None`, with
/// nothing created, when it is not such a file or cannot be copied here.
/// `progress` receives the bytes copied and the file's size after each
/// block, and may wait.
///
/// The new file is created exclusively and owner-only, never through a
/// link (XFER-002, XFER-017). As with GIO's copy, a destination that
/// cannot store an attribute is no error.
///
/// # Errors
///
/// A failure while copying, or [`TransferError::Cancelled`]. What was
/// copied stays in `target`, for the caller's cleanup.
pub(super) fn copy_small(
    source: &Path,
    target: &Path,
    limit: u64,
    cancel: &Cancellation,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Option<NodeInfo>, TransferError> {
    cancel.check()?;
    // Non-blocking, so a pipe put in the file's place never holds the
    // open; a link is not followed.
    let read = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let Ok(input) = rustix::fs::open(source, read, Mode::empty()).map(File::from) else {
        return Ok(None);
    };
    let Ok(stat) = rustix::fs::fstat(&input) else {
        return Ok(None);
    };
    let info = node_info(&stat);
    if info.kind != NodeKind::File || info.size > limit {
        return Ok(None);
    }
    let create = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let Ok(output) = rustix::fs::open(target, create, Mode::RUSR | Mode::WUSR).map(File::from) else {
        return Ok(None);
    };
    // Cloned where the file system shares blocks between files, as GIO's
    // copy tries first.
    if info.size > 0 && rustix::fs::ioctl_ficlone(&output, &input).is_ok() {
        progress(info.size, info.size);
    } else if !copy_bytes(&input, &output, (info.size, limit), cancel, progress)? {
        // It grew past the limit: copied as the larger file it is now.
        drop(output);
        rustix::fs::unlink(target)?;
        return Ok(None);
    }
    copy_attributes(&input, &output, &stat);
    confirm_written(&output)?;
    cancel.check()?;
    Ok(Some(info))
}

/// The file systems, by the type `fstatfs` reports, that report a failed
/// write as it is made: ext2 to ext4, Btrfs, XFS, F2FS, bcachefs, ZFS,
/// tmpfs, ramfs, FAT, exFAT, NTFS and overlays.
const REPORTS_WRITES_AT_ONCE: [u32; 12] = [
    0xEF53,
    0x9123_683E,
    0x5846_5342,
    0xF2F5_2010,
    0xCA45_1A4E,
    0x2FC1_2FC1,
    0x0102_1994,
    0x8584_58F6,
    0x4D44,
    0x2011_BAB0,
    0x7366_746E,
    0x794C_7630,
];

/// Has the file system of the finished file `output` say whether every
/// write reached it, before the file counts as done. A share mounted by the
/// kernel (NFS, CIFS) or a FUSE drive can keep written data in memory and
/// report a full drive or a lost connection only when the file is closed,
/// which Rust does without looking: a short file would pass for a whole one.
///
/// # Errors
///
/// The write that failed.
pub(crate) fn confirm_written(output: &File) -> Result<(), Errno> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the type is a 32-bit number, held in a wider one on some machines"
    )]
    let file_system = rustix::fs::fstatfs(output).map(|status| status.f_type as u32);
    if file_system.is_ok_and(|kind| REPORTS_WRITES_AT_ONCE.contains(&kind)) {
        return Ok(());
    }
    loop {
        match rustix::fs::fdatasync(output) {
            // Nothing more to report on request.
            Ok(()) | Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP | Errno::ROFS) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Copies what `input` holds, `size` bytes when it was opened, to
/// `output`; `false` once there are more than `limit`. A file is read to
/// its end, as the system's own files report another size than they have.
fn copy_bytes(
    input: &File,
    output: &File,
    (size, limit): (u64, u64),
    cancel: &Cancellation,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<bool, TransferError> {
    // One byte more than the file, so a small one ends in one more read.
    let wanted = usize::try_from(size.saturating_add(1)).map_or(BLOCK, |size| size.clamp(4096, BLOCK));
    let mut buffer = vec![0_u8; wanted];
    let mut copied = 0_u64;
    loop {
        cancel.check()?;
        let count = match rustix::io::read(input, &mut buffer) {
            Ok(0) => return Ok(true),
            Ok(count) => count,
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        };
        copied = copied.saturating_add(count as u64);
        if copied > limit {
            return Ok(false);
        }
        let mut block = &buffer[..count];
        while !block.is_empty() {
            match rustix::io::write(output, block) {
                Ok(0) => return Err(Errno::IO.into()),
                Ok(written) => block = &block[written..],
                Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        progress(copied, size.max(copied));
    }
}

/// Gives the copy `output` the extended attributes of `input`, and the
/// permissions and modification time in `stat`, in that order: a copy
/// made read-only takes no more extended attributes.
fn copy_attributes(input: &File, output: &File, stat: &Stat) {
    copy_extended_attributes(input, output);
    let _ = rustix::fs::fchmod(output, Mode::from_raw_mode(stat.st_mode & PERMISSION_BITS));
    let times = Timestamps {
        last_access: Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
        last_modification: Timespec {
            tv_sec: stat.st_mtime,
            tv_nsec: i64::try_from(stat.st_mtime_nsec).unwrap_or(0),
        },
    };
    let _ = rustix::fs::futimens(output, &times);
}

/// Gives `output` the extended attributes of `input` that GIO's copy gives
/// a copy: the user's own, colour tags among them.
fn copy_extended_attributes(input: &File, output: &File) {
    let Ok(names) = input.list_xattr() else {
        return;
    };
    for name in names.filter(|name| name.as_bytes().starts_with(USER_ATTRIBUTES)) {
        if let Ok(Some(value)) = input.get_xattr(&name) {
            let _ = output.set_xattr(&name, &value);
        }
    }
}

/// Renames `source` to `target` where that is all a move takes: both are on
/// one file system, `target` is free and the desktop has no metadata to
/// move with the item ([`desktop_metadata`]). Returns whether it was
/// renamed; if not, nothing was changed and GIO moves it or says why not.
///
/// The kernel checks the name and renames in one step, so an item another
/// program put under it a moment ago is never replaced (XFER-007).
pub(crate) fn rename(source: &Path, target: &Path) -> bool {
    [source, target]
        .iter()
        .all(|path| !desktop_metadata::may_exist_for(path.file_name()))
        && rustix::fs::renameat_with(CWD, source, CWD, target, RenameFlags::NOREPLACE).is_ok()
}

/// Removes the file, the link or the empty folder at `path`, unless the
/// desktop may have metadata of it to forget ([`desktop_metadata`]).
/// Returns whether it was removed; if not, it is still there.
pub(super) fn remove(path: &Path) -> bool {
    let Ok(info) = info(path) else {
        return false;
    };
    let flags = if info.kind == NodeKind::Directory {
        AtFlags::REMOVEDIR
    } else {
        AtFlags::empty()
    };
    !desktop_metadata::may_exist_for(path.file_name()) && rustix::fs::unlinkat(CWD, path, flags).is_ok()
}

/// How many items are inside the folder at `path`, at nesting `depth`,
/// counting every item of the folders below it. Links are never entered.
/// `None` when a folder cannot be listed, the folders are nested too
/// deeply or the user cancelled.
pub(super) fn count_below(path: &Path, cancel: &Cancellation, depth: usize) -> Option<u64> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut count = 0_u64;
    for item in list(path, Facts::Kind, Some(cancel)).ok()?? {
        count = count.saturating_add(1);
        if matches!(item.facts, Some((NodeKind::Directory, _))) {
            count = count.saturating_add(count_below(&path.join(&item.name), cancel, depth + 1)?);
        }
    }
    Some(count)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    use super::*;
    use crate::test_support::temporary_folder;

    const LIMIT: u64 = 1024 * 1024;

    fn copy(source: &Path, target: &Path) -> Option<NodeInfo> {
        copy_small(source, target, LIMIT, &Cancellation::new(), &mut |_, _| {}).expect("no failure")
    }

    /// A copy has the original's bytes, permissions, time to the nanosecond
    /// and colour tags, a read-only original's too, and is described as GIO
    /// describes the original, so a move can compare the two.
    ///
    /// parity: XFER-013
    #[test]
    fn a_small_copy_has_what_gios_copy_has() {
        let folder = temporary_folder();
        let (source, target) = (folder.path().join("a.txt"), folder.path().join("b.txt"));
        fs::write(&source, vec![7_u8; 300_000]).unwrap();
        let tagged = xattr::set(&source, "user.xdg.tags", b"red").is_ok();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o444)).unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::new(1_500_000_000, 123_456_789);
        fs::File::open(&source).unwrap().set_modified(time).unwrap();

        let info = copy(&source, &target).expect("copied here");

        assert_eq!(fs::read(&target).unwrap(), fs::read(&source).unwrap());
        let copied = fs::metadata(&target).unwrap();
        assert_eq!(copied.mode() & PERMISSION_BITS, 0o444);
        assert_eq!(copied.modified().unwrap(), time);
        if tagged {
            assert_eq!(
                xattr::get(&target, "user.xdg.tags").unwrap().as_deref(),
                Some(&b"red"[..])
            );
        }
        let queried = gio::prelude::FileExt::query_info(
            &gio::File::for_path(&source),
            super::super::query::INFO_ATTRIBUTES,
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
        )
        .unwrap();
        assert_eq!(info, super::super::query::node_info(&queried));
    }

    /// parity: XFER-002, XFER-017
    #[test]
    fn a_link_a_larger_file_and_a_taken_name_are_left_to_the_caller() {
        let folder = temporary_folder();
        let path = |name: &str| folder.path().join(name);
        fs::write(path("small"), b"small").unwrap();
        fs::write(path("large"), vec![1; usize::try_from(LIMIT).unwrap() + 1]).unwrap();
        fs::write(path("taken"), b"keep me").unwrap();
        symlink(path("small"), path("link")).unwrap();

        assert_eq!(copy(&path("link"), &path("new")), None);
        assert_eq!(copy(&path("large"), &path("new")), None);
        assert_eq!(copy(&path("small"), &path("taken")), None);

        assert!(!path("new").exists());
        assert_eq!(fs::read(path("taken")).unwrap(), b"keep me");
    }

    /// parity: XFER-007, XFER-017
    #[test]
    fn a_rename_never_replaces_and_a_linked_folder_is_not_listed() {
        let folder = temporary_folder();
        let path = |name: &str| folder.path().join(name);
        fs::write(path("a"), b"a").unwrap();
        fs::write(path("b"), b"b").unwrap();
        fs::create_dir(path("folder")).unwrap();
        symlink(path("folder"), path("link")).unwrap();

        assert!(!rename(&path("a"), &path("b")));

        assert_eq!(fs::read(path("b")).unwrap(), b"b");
        assert_eq!(list(&path("link"), Facts::Kind, None), Ok(None));
        assert_eq!(list(&path("folder"), Facts::Kind, None), Ok(Some(Vec::new())));
    }
}
