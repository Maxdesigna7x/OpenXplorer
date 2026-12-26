// SPDX-License-Identifier: AGPL-3.0-only
//! Files copied to and from SMB shares with few requests.
//!
//! `GVfs` serves one request at a time per share, and every question about
//! a path costs it several round trips to the server. GIO's own copy asks
//! about the original by path before and after its bytes, and writes them
//! in blocks that wait for the server a few hundred kilobytes at a time.
//!
//! Here the original is opened once and says what it is through that open
//! file, which is also the very file the bytes are read from. Bytes for a
//! share are gathered into blocks that grow while the server takes them
//! quickly. A copy gets what GIO's copy gives it: the original's
//! modification time and, on this computer, the default permissions of a
//! new file.

use std::time::{Duration, Instant};

use gio::prelude::*;

use super::query::{node_info, INFO_ATTRIBUTES};
use super::GioNode;
use crate::transfer::{Cancellation, NodeInfo, NodeKind, TransferError};

/// The most read at once, and the first block written to a share.
const FIRST_BLOCK: usize = 256 * 1024;

/// The largest block written to a share.
const LARGEST_BLOCK: usize = 4 * 1024 * 1024;

/// Blocks grow while the server takes one within this, so progress still
/// moves several times a second on a slow connection.
const QUICK_BLOCK: Duration = Duration::from_millis(100);

/// Blocks shrink again once one takes longer than this.
const SLOW_BLOCK: Duration = Duration::from_millis(400);

/// What [`copy`] did.
pub(super) enum ShareCopy {
    /// It copied the file, which was this when it was opened.
    Copied(NodeInfo),
    /// Not a file copied here; nothing was created.
    Left,
}

/// Copies the regular file `source` to the new file `target` when either
/// is on an SMB share and the file holds at most `limit` bytes. `progress`
/// receives the bytes written and the file's size, and may wait.
///
/// # Errors
///
/// A failure to read or write, [`TransferError::Exists`] when `target`
/// exists, or [`TransferError::Cancelled`]. What was written stays in
/// `target`, for the caller's cleanup.
pub(super) fn copy(
    source: &GioNode,
    target: &gio::File,
    limit: u64,
    cancel: &Cancellation,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<ShareCopy, TransferError> {
    cancel.check()?;
    let to_share = target.has_uri_scheme("smb");
    let supported = |file: &gio::File| file.has_uri_scheme("smb") || file.has_uri_scheme("file");
    let from_share = source.file.has_uri_scheme("smb");
    if !(from_share || to_share) || !supported(&source.file) || !supported(target) {
        return Ok(ShareCopy::Left);
    }
    // XFER-017: a local link is copied as a link, and a local pipe is never
    // opened. A share's server resolves its links itself.
    if !from_share && source.query_info(Some(cancel))?.kind != NodeKind::File {
        return Ok(ShareCopy::Left);
    }
    let cancellable = Some(cancel.cancellable());
    let input = match source.file.read(cancellable) {
        Ok(input) => input,
        Err(error) if error.matches(gio::IOErrorEnum::IsDirectory) => return Ok(ShareCopy::Left),
        Err(error) => return Err(error.into()),
    };
    let info = match input.query_info(INFO_ATTRIBUTES, cancellable) {
        Ok(info) => info,
        // A backend that cannot say what an open file is.
        Err(error) if error.matches(gio::IOErrorEnum::NotSupported) => return Ok(ShareCopy::Left),
        Err(error) => return Err(error.into()),
    };
    if !info.has_attribute("standard::type") || !info.has_attribute("standard::size") {
        return Ok(ShareCopy::Left);
    }
    let facts = node_info(&info);
    // A server can report no size for a file that has content, as for one
    // the system makes while it is read: GIO's copy reads it to its end.
    if facts.kind != NodeKind::File || facts.size == 0 || facts.size > limit {
        return Ok(ShareCopy::Left);
    }

    // XFER-002: `create` never replaces an existing item.
    let output = target.create(gio::FileCreateFlags::NONE, cancellable)?;
    let written = write_all(&input, &output, to_share, facts.size, cancel, progress)?;
    // A share may report a failed write only when the file is closed.
    output.close(cancellable)?;
    // Closing the original cannot change what was read.
    let _ = input.close(cancellable);
    if written < facts.size {
        return Err(TransferError::failed(crate::i18n::gettext(
            "The original changed while it was copied, so the copy was not kept. Nothing was published.",
        )));
    }
    keep_time(target, &info, cancel);
    cancel.check()?;
    Ok(ShareCopy::Copied(facts))
}

/// Writes the first `size` bytes of `input` to `output`; returns how much
/// there was. Like the kernel's copy of a local file, that is the size the
/// file had when its copy began, no more, so a file that grows meanwhile
/// still ends, and the server is not asked whether anything follows.
fn write_all(
    input: &gio::FileInputStream,
    output: &gio::FileOutputStream,
    to_share: bool,
    size: u64,
    cancel: &Cancellation,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<u64, TransferError> {
    let cancellable = Some(cancel.cancellable());
    let mut block = FIRST_BLOCK;
    let mut buffer = vec![0_u8; block];
    let mut written = 0_u64;
    while written < size {
        cancel.check()?;
        let wanted = usize::try_from(size - written).map_or(block, |left| left.min(block));
        // A share gets full blocks; a local file each read as it comes.
        let read = if to_share {
            let (read, error) = input.read_all(&mut buffer[..wanted], cancellable)?;
            if let Some(error) = error {
                return Err(error.into());
            }
            read
        } else {
            input.read(&mut buffer[..wanted], cancellable)?
        };
        if read == 0 {
            break;
        }
        let started = Instant::now();
        let (_, error) = output.write_all(&buffer[..read], cancellable)?;
        if let Some(error) = error {
            return Err(error.into());
        }
        if to_share && read == block {
            block = next_block(block, started.elapsed());
            if buffer.len() < block {
                buffer.resize(block, 0);
            }
        }
        written = written.saturating_add(read as u64);
        progress(written, size);
    }
    Ok(written)
}

/// The size of the block after one of `block` bytes that took `elapsed`.
fn next_block(block: usize, elapsed: Duration) -> usize {
    if elapsed < QUICK_BLOCK {
        (block * 2).min(LARGEST_BLOCK)
    } else if elapsed > SLOW_BLOCK {
        (block / 2).max(FIRST_BLOCK)
    } else {
        block
    }
}

/// Gives `target` the modification time in `info`. As in GIO's copy, a
/// destination that cannot store it is no error.
fn keep_time(target: &gio::File, info: &gio::FileInfo, cancel: &Cancellation) {
    if !info.has_attribute("time::modified") {
        return;
    }
    let time = gio::FileInfo::new();
    time.set_attribute_uint64("time::modified", info.attribute_uint64("time::modified"));
    if info.has_attribute("time::modified-usec") && !target.has_uri_scheme("smb") {
        time.set_attribute_uint32(
            "time::modified-usec",
            info.attribute_uint32("time::modified-usec"),
        );
    }
    let _ = target.set_attributes_from_info(
        &time,
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        Some(cancel.cancellable()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_grow_on_a_quick_server_and_shrink_on_a_slow_one() {
        let quick = Duration::from_millis(5);
        let mut block = FIRST_BLOCK;
        for _ in 0..10 {
            block = next_block(block, quick);
        }
        assert_eq!(block, LARGEST_BLOCK);
        assert_eq!(next_block(block, Duration::from_millis(200)), LARGEST_BLOCK);
        for _ in 0..10 {
            block = next_block(block, Duration::from_secs(1));
        }
        assert_eq!(block, FIRST_BLOCK);
    }
}
