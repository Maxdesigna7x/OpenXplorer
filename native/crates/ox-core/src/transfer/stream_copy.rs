// SPDX-License-Identifier: AGPL-3.0-only
//! Copying one file through the engine's own streams, for the copy
//! options Windows lacks ([`CopyOptions`]): a speed limit and a check of
//! each copy before it is published.
//!
//! [`StreamCopier`] reads and writes in [`CHUNK_SIZE`] blocks, takes each
//! block through the run's [`Throttle`], and can compute the BLAKE3
//! digest of what passes. [`copy_checked`] copies one regular file with
//! it into staging, then checks the copy as [`CopyVerify`] asks:
//!
//! - Quick: once the copy has the original's metadata, its size must be
//!   the original's, and, where the destination keeps modification
//!   times, its time the original's within [`QUICK_TIME_TOLERANCE`].
//! - Full: the quick check, and the copy is read back from the
//!   destination (local files are first written out and dropped from
//!   memory, so the read reaches the drive) and its digest compared with
//!   the digest of what was read from the original.
//!
//! A copy that fails its check is an error of the item, before anything
//! is published: the staging is removed as for any failed copy
//! (XFER-001, XFER-002), and the user is asked to retry or skip it
//! (OPS-047). A backend that cannot stream ([`Node::create_stream`]) is
//! copied with its own copy, throttled through its progress, and checked
//! the same way; a full check then reads the original again for its
//! digest.
//!
//! Later copy features reuse these parts: [`StreamCopier`] is how bytes
//! move whenever the engine moves them itself, and a copy that resumes
//! part way gives it the rest of a file.

use std::io::{ErrorKind, Read, Write};
use std::time::{Duration, SystemTime};

use super::cancellation::Cancellation;
use super::error::TransferError;
use super::journal::{block_digest, ResumableFile, TAIL_BLOCK};
use super::node::{Node, NodeInfo, NodeKind};
use super::options::{CopyVerify, Copying, QUICK_TIME_TOLERANCE};
use super::throttle::Throttle;

/// The size of the blocks a streamed copy reads, writes and throttles.
pub const CHUNK_SIZE: usize = 256 * 1024;

/// A file opened for reading by [`Node::read_stream`]. It stays on the
/// thread that opened it, as GIO's streams must.
pub type ReadStream = Box<dyn Read>;

/// A file created for writing by [`Node::create_stream`]. It stays on the
/// thread that created it, as GIO's streams must.
pub trait WriteStream: Write {
    /// Writes out what is buffered and closes the file. The copy is
    /// complete only once this succeeds.
    ///
    /// # Errors
    ///
    /// The backend's error, for example a full drive.
    fn finish(self: Box<Self>) -> Result<(), TransferError>;
}

/// What a [`StreamCopier`] moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Streamed {
    /// The bytes read (and, for a copy, written).
    pub(crate) bytes: u64,
    /// Their BLAKE3 digest, when the copier computes one.
    pub(crate) digest: Option<blake3::Hash>,
}

/// Moves bytes from a reader to a writer in [`CHUNK_SIZE`] blocks.
pub(crate) struct StreamCopier<'a> {
    cancel: &'a Cancellation,
    /// Each block is taken from it once moved; `None` without a limit.
    throttle: Option<&'a Throttle>,
    /// Whether the BLAKE3 digest of the bytes is computed.
    digest: bool,
}

impl<'a> StreamCopier<'a> {
    /// A copier stopping when `cancel` is cancelled, held to `throttle`,
    /// computing the digest of the bytes when `digest` is set.
    pub(crate) fn new(cancel: &'a Cancellation, throttle: Option<&'a Throttle>, digest: bool) -> Self {
        Self {
            cancel,
            throttle,
            digest,
        }
    }

    /// Copies everything `reader` holds into `writer`. `progress`
    /// receives the bytes written so far after each block.
    ///
    /// # Errors
    ///
    /// A failure to read or write, or [`TransferError::Cancelled`].
    pub(crate) fn copy(
        &self,
        reader: &mut dyn Read,
        writer: &mut dyn Write,
        progress: &mut dyn FnMut(u64),
    ) -> Result<Streamed, TransferError> {
        self.pass(reader, Some(writer), self.digest, progress)
    }

    /// Reads everything `reader` holds, as a copy would, without writing
    /// it anywhere, for its size and BLAKE3 digest: a copy read back, or
    /// an original the backend copied by itself.
    ///
    /// # Errors
    ///
    /// As [`StreamCopier::copy`].
    pub(crate) fn read_through(
        &self,
        reader: &mut dyn Read,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(u64, blake3::Hash), TransferError> {
        let read = self.pass(reader, None, true, progress)?;
        let digest = read.digest.unwrap_or_else(|| blake3::hash(&[]));
        Ok((read.bytes, digest))
    }

    /// Reads `reader` to its end, writing each block to `writer` when
    /// there is one, and computing the digest when `digest` is set.
    fn pass(
        &self,
        reader: &mut dyn Read,
        mut writer: Option<&mut dyn Write>,
        digest: bool,
        progress: &mut dyn FnMut(u64),
    ) -> Result<Streamed, TransferError> {
        let mut buffer = vec![0_u8; CHUNK_SIZE];
        let mut hasher = digest.then(blake3::Hasher::new);
        let mut bytes = 0_u64;
        loop {
            self.cancel.check()?;
            let read = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(self.explain(error)),
            };
            let block = &buffer[..read];
            if let Some(hasher) = hasher.as_mut() {
                hasher.update(block);
            }
            if let Some(writer) = writer.as_deref_mut() {
                writer.write_all(block).map_err(|error| self.explain(error))?;
            }
            let block_size = read as u64;
            bytes += block_size;
            if let Some(throttle) = self.throttle {
                throttle.take(block_size, self.cancel)?;
            }
            progress(bytes);
        }
        if let Some(writer) = writer {
            writer.flush().map_err(|error| self.explain(error))?;
        }
        Ok(Streamed {
            bytes,
            digest: hasher.map(|hasher| hasher.finalize()),
        })
    }

    /// The user's cancellation explains any error once it is set, as an
    /// aborted GIO read fails with an error of its own. A GIO error keeps
    /// its meaning (a full drive, a denied permission).
    fn explain(&self, error: std::io::Error) -> TransferError {
        if self.cancel.is_cancelled() {
            return TransferError::Cancelled;
        }
        let gio_error = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<glib::Error>());
        match gio_error {
            Some(gio_error) => gio_error.clone().into(),
            None => error.into(),
        }
    }
}

/// How far one checked copy is, for its progress reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileStep {
    /// `written` of `total` bytes are written.
    Writing {
        /// The bytes written so far.
        written: u64,
        /// The file's size.
        total: u64,
    },
    /// The copy of `total` bytes is being read back; `read` so far.
    Verifying {
        /// The bytes of the copy read back so far.
        read: u64,
        /// The bytes the copy holds.
        total: u64,
    },
}

/// Copies the regular file `source`, which `source_info` describes, to
/// the new name `target` in staging, through the engine's streams where
/// the backends have them, and checks the copy as `copying` asks.
/// `report` receives each step; it may wait while the user pauses.
///
/// # Errors
///
/// A failure to copy, a copy that fails its check, or
/// [`TransferError::Cancelled`]. Whatever was written stays in staging,
/// for the caller's cleanup.
pub(crate) fn copy_checked(
    source: &dyn Node,
    source_info: &NodeInfo,
    target: &dyn Node,
    copying: &Copying,
    cancel: &Cancellation,
    report: &mut dyn FnMut(FileStep),
) -> Result<(), TransferError> {
    let verify = copying.options.verify;
    let total = source_info.size;
    let copied = match open_streams(source, target, cancel)? {
        Some((mut reader, writer)) => {
            let copier = StreamCopier::new(cancel, copying.throttle(), verify == CopyVerify::Full);
            let streamed = write_stream(&copier, &mut reader, writer, &mut |written| {
                report(FileStep::Writing { written, total });
            })?;
            Copied {
                bytes: Some(streamed.bytes),
                digest: streamed.digest,
                // A copy the engine wrote has the original's metadata only
                // once it is given it.
                streamed: true,
            }
        }
        None => backend_copy(source, target, copying.throttle(), cancel, report)?,
    };
    finish_copy(source, source_info, target, copied, copying, cancel, report)
}

/// Continues the copy of the regular file `source` into `target`, the
/// partial copy an interrupted run left in its staging, from the
/// checkpoint `file` (the transfer journal's): only when the original is
/// still the file it was, `source_info` describing it now, and the block
/// before the checkpoint has the recorded digest both in the copy and in
/// the original. Then the copy is checked as `copying` asks and given the
/// original's metadata, as [`copy_checked`] does.
///
/// Returns `false`, having written nothing, when the copy cannot be
/// continued: the caller copies the file again from its start.
///
/// # Errors
///
/// A failure while continuing the copy, a copy that fails its check, or
/// [`TransferError::Cancelled`]. Whatever was written stays in staging,
/// for the caller's cleanup.
pub(crate) fn copy_resumed(
    source: &dyn Node,
    source_info: &NodeInfo,
    target: &dyn Node,
    file: &ResumableFile,
    copying: &Copying,
    cancel: &Cancellation,
    report: &mut dyn FnMut(FileStep),
) -> Result<bool, TransferError> {
    let offset = file.offset;
    if !target.resumes_partial_files() || !file.info.still_describes(source_info) || offset < TAIL_BLOCK {
        return Ok(false);
    }
    let partial = match target.info(Some(cancel)) {
        Ok(partial) => partial,
        Err(error) if error.is_cancelled() => return Err(error),
        Err(_) => return Ok(false),
    };
    if partial.kind != NodeKind::File || partial.size < offset {
        return Ok(false);
    }
    // The copy still holds what the checkpoint vouched for, and the
    // original still holds the same bytes there.
    let start = offset - TAIL_BLOCK;
    if block_digest(target, start, cancel)? != Some(file.tail)
        || block_digest(source, start, cancel)? != Some(file.tail)
    {
        return Ok(false);
    }
    let mut reader = match source.read_stream_at(offset, cancel) {
        Ok(reader) => reader,
        Err(TransferError::NotSupported(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    let writer = match target.append_stream(offset, cancel) {
        Ok(writer) => writer,
        Err(TransferError::NotSupported(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    let total = source_info.size;
    // What the interrupted run wrote counts as written.
    report(FileStep::Writing {
        written: offset,
        total,
    });
    let copier = StreamCopier::new(cancel, copying.throttle(), false);
    let streamed = write_stream(&copier, &mut reader, writer, &mut |written| {
        report(FileStep::Writing {
            written: offset.saturating_add(written),
            total,
        });
    })?;
    let bytes = offset.saturating_add(streamed.bytes);
    if bytes != total {
        return Err(TransferError::failed(crate::i18n::gettext(
            "The original changed while it was copied, so the copy was not kept. Nothing was published.",
        )));
    }
    let copied = Copied {
        bytes: Some(bytes),
        // Only the rest was read: a full check reads the original again.
        digest: None,
        streamed: true,
    };
    finish_copy(source, source_info, target, copied, copying, cancel, report)?;
    Ok(true)
}

/// Checks the copy `target` of `source`, which `copied` wrote, as
/// `copying` asks, and gives it the original's metadata.
fn finish_copy(
    source: &dyn Node,
    source_info: &NodeInfo,
    target: &dyn Node,
    copied: Copied,
    copying: &Copying,
    cancel: &Cancellation,
    report: &mut dyn FnMut(FileStep),
) -> Result<(), TransferError> {
    let verify = copying.options.verify;
    let total = source_info.size;
    if verify == CopyVerify::Full {
        let check = ContentCheck {
            copied,
            total,
            throttle: copying.throttle(),
        };
        check.run(source, target, cancel, report)?;
    }
    let times_kept = if copied.streamed {
        source.copy_metadata_to(target, cancel)?
    } else {
        // The backend's copy gave the metadata it could; whether the
        // destination kept the time is not known.
        false
    };
    if verify != CopyVerify::Off {
        verify_metadata(source_info, target, times_kept, cancel)?;
    }
    Ok(())
}

/// What the copy of one file wrote.
#[derive(Debug, Clone, Copy)]
struct Copied {
    /// The bytes written, when the engine wrote them.
    bytes: Option<u64>,
    /// The digest of what was read from the original, when computed.
    digest: Option<blake3::Hash>,
    /// Whether the engine wrote the copy through its streams.
    streamed: bool,
}

/// An original opened for reading and its copy created for writing.
type Streams = (ReadStream, Box<dyn WriteStream>);

/// The original opened for reading and the copy created for writing, or
/// `None` when either backend cannot stream.
fn open_streams(
    source: &dyn Node,
    target: &dyn Node,
    cancel: &Cancellation,
) -> Result<Option<Streams>, TransferError> {
    let reader = match source.read_stream(cancel) {
        Ok(reader) => reader,
        Err(TransferError::NotSupported(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    match target.create_stream(cancel) {
        Ok(writer) => Ok(Some((reader, writer))),
        Err(TransferError::NotSupported(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Copies `reader` into `writer` with `copier`, then closes `writer`;
/// a failed copy closes it too and returns the copy's error.
fn write_stream(
    copier: &StreamCopier,
    reader: &mut ReadStream,
    mut writer: Box<dyn WriteStream>,
    progress: &mut dyn FnMut(u64),
) -> Result<Streamed, TransferError> {
    let streamed = copier.copy(reader.as_mut(), writer.as_mut(), progress)?;
    writer.finish()?;
    Ok(streamed)
}

/// Copies `source` to `target` with the backend's own copy, held to
/// `throttle` through its progress reports: GIO reports from the thread
/// that copies, so waiting there holds the copy back.
fn backend_copy(
    source: &dyn Node,
    target: &dyn Node,
    throttle: Option<&Throttle>,
    cancel: &Cancellation,
    report: &mut dyn FnMut(FileStep),
) -> Result<Copied, TransferError> {
    let mut paid = 0_u64;
    source.copy_file(target, cancel, &mut |written, total| {
        report(FileStep::Writing { written, total });
        if let Some(throttle) = throttle {
            // A cancellation stops the backend's copy through its
            // cancellable; the wait only has to end.
            throttle.take(written.saturating_sub(paid), cancel).ok();
        }
        paid = paid.max(written);
    })?;
    Ok(Copied {
        bytes: None,
        digest: None,
        streamed: false,
    })
}

/// Full: the copy is read back from the destination, and its digest
/// compared with the original's.
struct ContentCheck<'a> {
    /// What the copy wrote.
    copied: Copied,
    /// The original's size, for the reports when the backend copied.
    total: u64,
    /// The run's speed limit, which reading back keeps to as well.
    throttle: Option<&'a Throttle>,
}

impl ContentCheck<'_> {
    /// Reads the copy `target` of `source` back and compares the digests.
    fn run(
        &self,
        source: &dyn Node,
        target: &dyn Node,
        cancel: &Cancellation,
        report: &mut dyn FnMut(FileStep),
    ) -> Result<(), TransferError> {
        let copier = StreamCopier::new(cancel, self.throttle, true);
        let total = self.copied.bytes.unwrap_or(self.total);
        let original = if let Some(digest) = self.copied.digest {
            digest
        } else {
            // The backend copied by itself: read the original for its
            // digest, reported as checking, so Pause holds it too.
            let mut reader = source.read_stream(cancel).map_err(unreadable)?;
            report(FileStep::Verifying { read: 0, total });
            copier
                .read_through(reader.as_mut(), &mut |read| {
                    report(FileStep::Verifying { read, total });
                })?
                .1
        };
        // What the drive holds, not what is still in memory.
        target.drop_cached_pages(cancel)?;
        let mut reader = target.read_stream(cancel).map_err(unreadable)?;
        report(FileStep::Verifying { read: 0, total });
        let (read, digest) = copier.read_through(reader.as_mut(), &mut |read| {
            report(FileStep::Verifying { read, total });
        })?;
        let same_length = self.copied.bytes.is_none_or(|bytes| bytes == read);
        if same_length && digest == original {
            return Ok(());
        }
        Err(TransferError::failed(crate::i18n::gettext(
            "The copy read back from the destination does not match the original, so it was not \
             kept. Nothing was published.",
        )))
    }
}

/// The error when a full check cannot read the original or the copy.
fn unreadable(error: TransferError) -> TransferError {
    if error.is_cancelled() {
        return error;
    }
    TransferError::failed(crate::i18n::format_message(
        "The copy could not be read back to verify it, so it was not kept. {error}",
        &[("error", &error.to_string())],
    ))
}

/// Quick: the copy's size must be the original's, and its modification
/// time too, within [`QUICK_TIME_TOLERANCE`], when `times_kept`.
fn verify_metadata(
    source_info: &NodeInfo,
    target: &dyn Node,
    times_kept: bool,
    cancel: &Cancellation,
) -> Result<(), TransferError> {
    let copy = target.info(Some(cancel))?;
    if copy.size != source_info.size {
        return Err(TransferError::failed(crate::i18n::format_message(
            "The copy is {copied} bytes, but the original is {original} bytes, so it was not kept. \
             Nothing was published.",
            &[
                ("copied", &crate::format::group_digits(copy.size)),
                ("original", &crate::format::group_digits(source_info.size)),
            ],
        )));
    }
    let times = source_info.modified.zip(copy.modified);
    if let Some((original, copied)) = times.filter(|_| times_kept) {
        if !within_tolerance(original, copied) {
            return Err(TransferError::failed(crate::i18n::gettext(
                "The copy's modification date does not match the original's, so it was not kept. \
                 Nothing was published.",
            )));
        }
    }
    Ok(())
}

/// True when two modification times differ by at most
/// [`QUICK_TIME_TOLERANCE`] seconds.
fn within_tolerance(original: SystemTime, copied: SystemTime) -> bool {
    let difference = original
        .duration_since(copied)
        .or_else(|_| copied.duration_since(original))
        .unwrap_or(Duration::MAX);
    difference <= Duration::from_secs(QUICK_TIME_TOLERANCE)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// A file of `size` bytes that is not all one value.
    fn pattern(size: usize) -> Vec<u8> {
        (0..size)
            .map(|index| u8::try_from(index % 251).expect("below 251"))
            .collect()
    }

    #[test]
    fn the_digest_of_a_copy_read_back_tells_a_flipped_bit() {
        let cancel = Cancellation::new();
        let original = pattern(100_000);
        let mut flipped = original.clone();
        flipped[54_321] ^= 0b0000_1000;
        let copier = StreamCopier::new(&cancel, None, true);

        let (bytes, digest) = copier
            .read_through(&mut Cursor::new(&flipped), &mut |_| {})
            .expect("read");

        assert_eq!(bytes, original.len() as u64);
        assert_ne!(digest, blake3::hash(&original));
    }

    #[test]
    fn a_cancelled_copy_stops_before_the_next_block() {
        let cancel = Cancellation::new();
        let original = pattern(CHUNK_SIZE * 4);
        let mut copy = Vec::new();

        let copied =
            StreamCopier::new(&cancel, None, false)
                .copy(&mut Cursor::new(&original), &mut copy, &mut |_| cancel.cancel());

        assert_eq!(copied, Err(TransferError::Cancelled));
        assert_eq!(copy.len(), CHUNK_SIZE);
    }

    #[test]
    fn quick_times_allow_two_seconds_either_way() {
        let now = SystemTime::now();
        assert!(within_tolerance(now, now + Duration::from_secs(2)));
        assert!(within_tolerance(now + Duration::from_secs(2), now));
        assert!(!within_tolerance(now, now + Duration::from_millis(2_001)));
        assert!(!within_tolerance(now + Duration::from_mins(1), now));
    }
}
