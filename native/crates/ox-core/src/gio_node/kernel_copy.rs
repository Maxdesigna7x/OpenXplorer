// SPDX-License-Identifier: AGPL-3.0-only
//! Large local files copied by the kernel in steps, so the copy reports
//! how far it is while it runs (OPS-021).
//!
//! GIO's copy hands a whole local file to `copy_file_range`, and reports
//! only when that call returns. The kernel copies up to 2 GiB in one
//! call, and a file system with a copy of its own, such as a share
//! mounted with the kernel's CIFS or NFS client, which copies on the
//! server, copies the whole file in one call. Until then the progress
//! window is told nothing: it stays at 0% with no speed for minutes
//! while a large file is copied.
//!
//! Here a regular file larger than one [`STEP`] is copied by the kernel
//! as GIO's copy would: cloned at once where the file system shares
//! blocks between files, which GIO tries first; otherwise with
//! `copy_file_range`, still on the server for a share, but at most one
//! [`STEP`] per call, each step reported. Where the kernel cannot copy
//! between the two files, as between different file systems, the file
//! is left to GIO's copy, which then streams it with its own progress.
//! So is any file that is not a large regular file: a link, a special
//! file, a small file.

use std::path::Path;

use rustix::fs::{FileType, Mode, OFlags};
use rustix::io::Errno;

use crate::transfer::{Cancellation, TransferError};

/// The most one call copies, and so the bytes between two reports.
pub(crate) const STEP: u64 = 16 * 1024 * 1024;

/// Copies the regular file at `source` to the new file at `target`,
/// reporting the bytes copied so far and the file's size to `progress`
/// after each step. Returns `false`, with nothing created, when the file
/// is not one copied here, so the caller copies it its own way.
///
/// The new file is created exclusively and owner-only, never through a
/// link, like the engine's own streamed copies; the caller gives it the
/// original's attributes.
///
/// # Errors
///
/// A failure while copying, or [`TransferError::Cancelled`]. What was
/// copied stays in `target`, for the caller's cleanup.
pub(super) fn copy_in_steps(
    source: &Path,
    target: &Path,
    cancel: &Cancellation,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<bool, TransferError> {
    cancel.check()?;
    // Non-blocking, so a pipe put in the file's place never holds the
    // open; a link is not followed.
    let read = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let Ok(input) = rustix::fs::open(source, read, Mode::empty()) else {
        return Ok(false);
    };
    let Ok(stat) = rustix::fs::fstat(&input) else {
        return Ok(false);
    };
    let size = u64::try_from(stat.st_size).unwrap_or(0);
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || size <= STEP {
        return Ok(false);
    }
    // XFER-002: exclusive, so an existing item is never reused. A target
    // that cannot be created is left to the caller's copy, which reports
    // why as it always has.
    let create = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let Ok(output) = rustix::fs::open(target, create, Mode::RUSR | Mode::WUSR) else {
        return Ok(false);
    };
    if rustix::fs::ioctl_ficlone(&output, &input).is_ok() {
        progress(size, size);
        return Ok(true);
    }
    // As GIO's copy: the size the file had when its copy began, no more,
    // so a file that grows meanwhile still ends.
    let mut copied = 0_u64;
    while copied < size {
        cancel.check()?;
        let step = usize::try_from(STEP.min(size - copied)).unwrap_or(usize::MAX);
        match rustix::fs::copy_file_range(&input, None, &output, None, step) {
            Ok(0) if copied == 0 => return left_to_caller(output, target),
            // The original is shorter than it was: never a short copy.
            Ok(0) => return Err(TransferError::failed(crate::i18n::gettext(
                "The original changed while it was copied, so the copy was not kept. Nothing was published.",
            ))),
            Ok(written) => {
                copied = copied.saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
                progress(copied, size);
            }
            Err(Errno::INTR) => {}
            Err(error) if copied == 0 && kernel_cannot_copy(error) => return left_to_caller(output, target),
            Err(error) => return Err(cancelled_or(error, cancel)),
        }
    }
    // Keep the fork's buffered local-copy behaviour. As for small files,
    // force delayed write errors to surface on network and FUSE mounts.
    super::local::confirm_written(&std::fs::File::from(output))
        .map_err(|error| cancelled_or(error, cancel))?;
    Ok(true)
}

/// Nothing was copied into `target`, created as `output`: it is removed,
/// and the file goes to the caller's copy under the same name, as if
/// never created here.
fn left_to_caller(output: rustix::fd::OwnedFd, target: &Path) -> Result<bool, TransferError> {
    drop(output);
    rustix::fs::unlink(target)?;
    Ok(false)
}

/// True for the errors of a kernel that cannot copy between the two
/// files, as GIO reads them before it falls back to streaming: different
/// file systems, a file system or kernel without the call.
fn kernel_cannot_copy(error: Errno) -> bool {
    matches!(
        error,
        Errno::XDEV | Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL
    )
}

/// The user's cancellation explains an error that comes once it is set.
fn cancelled_or(error: Errno, cancel: &Cancellation) -> TransferError {
    if cancel.is_cancelled() {
        TransferError::Cancelled
    } else {
        error.into()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A disposable folder for one test.
    fn folder() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temporary folder")
    }

    /// True when the file system of `folder` clones a file at once, as
    /// btrfs and XFS do, which leaves a copy no steps to report.
    fn clones_files(folder: &Path) -> bool {
        let (original, clone) = (folder.join("clone test"), folder.join("clone test copy"));
        fs::write(&original, vec![0_u8; 64 * 1024]).unwrap();
        let cloned = fs::File::open(&original)
            .and_then(|source| Ok((source, fs::File::create(&clone)?)))
            .is_ok_and(|(source, target)| rustix::fs::ioctl_ficlone(&target, &source).is_ok());
        let _ = (fs::remove_file(&original), fs::remove_file(&clone));
        cloned
    }

    /// A large file is copied in steps, each reported as it is done,
    /// rather than reported only once it is all copied; the copy holds
    /// the original's bytes.
    ///
    /// parity: OPS-021
    #[test]
    fn a_large_file_reports_each_step_of_its_copy() {
        let folder = folder();
        let (source, target) = (folder.path().join("big.bin"), folder.path().join("copy.bin"));
        let size = STEP * 2 + 12_345;
        let bytes: Vec<u8> = (0..size)
            .map(|index| u8::try_from(index % 251).unwrap())
            .collect();
        fs::write(&source, &bytes).unwrap();
        let mut reports = Vec::new();

        let copied = copy_in_steps(&source, &target, &Cancellation::new(), &mut |done, total| {
            reports.push((done, total));
        })
        .unwrap();

        assert!(copied);
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert_eq!(reports.last(), Some(&(size, size)));
        if clones_files(folder.path()) {
            assert_eq!(reports.len(), 1, "cloned at once: {reports:?}");
        } else {
            assert_eq!(reports, [(STEP, size), (STEP * 2, size), (size, size)]);
        }
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "owner-only until the caller gives it the original's");
    }

    /// A small file, a link and a name already taken are left to the
    /// caller's copy, with nothing created or changed.
    #[test]
    fn anything_but_a_large_regular_file_is_left_to_the_callers_copy() {
        let folder = folder();
        let small = folder.path().join("small.txt");
        fs::write(&small, b"small").unwrap();
        let big = folder.path().join("big.bin");
        fs::write(&big, vec![1_u8; usize::try_from(STEP).unwrap() + 1]).unwrap();
        let link = folder.path().join("link.bin");
        std::os::unix::fs::symlink(&big, &link).unwrap();
        let taken = folder.path().join("taken.bin");
        fs::write(&taken, b"keep me").unwrap();
        let cancel = Cancellation::new();
        let mut ignore = |_, _| {};

        let target = |name: &str| folder.path().join(name);
        assert!(!copy_in_steps(&small, &target("a"), &cancel, &mut ignore).unwrap());
        assert!(!copy_in_steps(&link, &target("b"), &cancel, &mut ignore).unwrap());
        assert!(!copy_in_steps(&big, &taken, &cancel, &mut ignore).unwrap());

        assert!(!target("a").exists() && !target("b").exists());
        assert_eq!(fs::read(&taken).unwrap(), b"keep me");
    }

    /// Cancel stops the copy between two steps.
    #[test]
    fn cancel_stops_the_copy_between_steps() {
        let folder = folder();
        let (source, target) = (folder.path().join("big.bin"), folder.path().join("copy.bin"));
        fs::write(&source, vec![2_u8; usize::try_from(STEP * 3).unwrap()]).unwrap();
        let cancel = Cancellation::new();
        let cancel_in_progress = cancel.clone();

        let copied = copy_in_steps(&source, &target, &cancel, &mut |done, total| {
            if done < total {
                cancel_in_progress.cancel();
            }
        });

        match copied {
            Err(TransferError::Cancelled) => {
                let written = fs::metadata(&target).unwrap().len();
                assert!(written < STEP * 3, "stopped before the end: {written}");
            }
            // Cloned at once: there was no step to stop between.
            Ok(true) => assert_eq!(fs::metadata(&target).unwrap().len(), STEP * 3),
            other => panic!("{other:?}"),
        }
    }
}
