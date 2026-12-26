// SPDX-License-Identifier: AGPL-3.0-only
//! Files read and written in blocks, for the copies the engine moves
//! itself: a copy that is verified or held to a speed limit
//! ([`crate::transfer::CopyOptions`]).
//!
//! Local files are opened with the kernel's calls, never through a
//! symbolic link, and a new one is created exclusively and owner-only;
//! files elsewhere through GIO's streams, with the run's cancellable, so
//! Cancel stops a read or write a slow server holds up. Any file can be
//! read, so a copy onto a phone can be read back to check it. Files are
//! created only on this computer and on network shares: on phones,
//! cameras, Google Drive and `admin://` the backend's own copy keeps the
//! rules the engine relies on there (staging beside the final name on a
//! phone, copy names on Google Drive, never letting root open the source
//! under `admin://`), and the engine falls back to it.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;

use gio::prelude::*;
use rustix::fs::{Advice, Mode, OFlags};

use super::GioNode;
use crate::transfer::{Cancellation, Node, ReadStream, TransferError, WriteStream};

/// The URI schemes where the engine creates the files it writes in
/// blocks: local files and the network shares `GVfs` streams.
const STREAMED_SCHEMES: [&str; 9] = ["file", "smb", "sftp", "ftp", "ftps", "dav", "davs", "nfs", "afp"];

impl GioNode {
    /// True when the engine may create this file to write it in blocks.
    fn streams(&self) -> bool {
        STREAMED_SCHEMES
            .iter()
            .any(|scheme| self.file.has_uri_scheme(scheme))
    }

    /// See [`Node::read_stream`].
    pub(super) fn open_for_reading(&self, cancel: &Cancellation) -> Result<ReadStream, TransferError> {
        cancel.check()?;
        if let Some(path) = self.local_path() {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let file = rustix::fs::open(&path, flags, Mode::empty())?;
            return Ok(Box::new(File::from(file)));
        }
        let stream = self.file.read(Some(cancel.cancellable()))?;
        Ok(Box::new(GioReader {
            stream: stream.upcast(),
            cancellable: cancel.cancellable().clone(),
        }))
    }

    /// See [`Node::read_stream_at`]: a local file and a seekable stream
    /// start at `offset`; anything else reads up to it first.
    pub(super) fn open_for_reading_at(
        &self,
        offset: u64,
        cancel: &Cancellation,
    ) -> Result<ReadStream, TransferError> {
        cancel.check()?;
        if let Some(path) = self.local_path() {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut file = File::from(rustix::fs::open(&path, flags, Mode::empty())?);
            file.seek(SeekFrom::Start(offset))?;
            return Ok(Box::new(file));
        }
        let stream = self.file.read(Some(cancel.cancellable()))?;
        if offset == 0 {
            return Ok(Box::new(GioReader {
                stream: stream.upcast(),
                cancellable: cancel.cancellable().clone(),
            }));
        }
        let position = i64::try_from(offset).map_err(|_| not_streamed())?;
        if stream.can_seek() {
            stream.seek(position, glib::SeekType::Set, Some(cancel.cancellable()))?;
            return Ok(Box::new(GioReader {
                stream: stream.upcast(),
                cancellable: cancel.cancellable().clone(),
            }));
        }
        let mut reader = GioReader {
            stream: stream.upcast(),
            cancellable: cancel.cancellable().clone(),
        };
        let skipped = io::copy(&mut (&mut reader).take(offset), &mut io::sink())?;
        cancel.check()?;
        if skipped != offset {
            return Err(TransferError::failed(crate::i18n::gettext(
                "The file ended before the place to continue from.",
            )));
        }
        Ok(Box::new(reader))
    }

    /// See [`Node::append_stream`]: only a local regular file, opened
    /// without following a link and never created, is cut to `offset`
    /// and written on from there.
    pub(super) fn reopen_for_appending(
        &self,
        offset: u64,
        cancel: &Cancellation,
    ) -> Result<Box<dyn WriteStream>, TransferError> {
        cancel.check()?;
        let Some(path) = self.local_path() else {
            return Err(not_streamed());
        };
        let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let mut file = File::from(rustix::fs::open(&path, flags, Mode::empty())?);
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() < offset {
            return Err(TransferError::failed(crate::i18n::gettext(
                "The partial copy is not the file it was, so it cannot be continued.",
            )));
        }
        file.set_len(offset)?;
        file.seek(SeekFrom::Start(offset))?;
        Ok(Box::new(LocalWriter(file)))
    }

    /// See [`Node::create_stream`].
    pub(super) fn create_for_writing(
        &self,
        cancel: &Cancellation,
    ) -> Result<Box<dyn WriteStream>, TransferError> {
        cancel.check()?;
        if !self.streams() {
            return Err(not_streamed());
        }
        if let Some(path) = self.local_path() {
            // XFER-002: exclusive, so an existing item is never reused.
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let file = rustix::fs::open(&path, flags, Mode::RUSR | Mode::WUSR)?;
            return Ok(Box::new(LocalWriter(File::from(file))));
        }
        // `create` never replaces an existing item.
        let stream = self
            .file
            .create(gio::FileCreateFlags::PRIVATE, Some(cancel.cancellable()))?;
        Ok(Box::new(GioWriter {
            stream: stream.upcast(),
            cancellable: cancel.cancellable().clone(),
        }))
    }

    /// See [`Node::copy_metadata_to`]: GIO copies the attributes its own
    /// copy gives a copy (permissions and times), and, as there, a
    /// destination that cannot store one is no error.
    pub(super) fn copy_metadata(
        &self,
        target: &dyn Node,
        cancel: &Cancellation,
    ) -> Result<bool, TransferError> {
        cancel.check()?;
        let target = gio::File::for_uri(&target.uri());
        let copied = self.file.copy_attributes(
            &target,
            gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
            Some(cancel.cancellable()),
        );
        cancel.check()?;
        Ok(copied.is_ok())
    }

    /// See [`Node::drop_cached_pages`]: a local file is written out to
    /// its drive, then dropped from the page cache, so reading it back
    /// reads what the drive holds. A share has no page cache here.
    pub(super) fn write_out_and_forget(&self, cancel: &Cancellation) -> Result<(), TransferError> {
        cancel.check()?;
        let Some(path) = self.local_path() else {
            return Ok(());
        };
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = File::from(rustix::fs::open(&path, flags, Mode::empty())?);
        file.sync_data()?;
        // Only advice: a kernel that keeps the pages still reads the
        // written data back.
        rustix::fs::fadvise(file.as_fd(), 0, None, Advice::DontNeed).ok();
        Ok(())
    }
}

/// The refusal for an item the engine does not stream.
fn not_streamed() -> TransferError {
    TransferError::NotSupported(crate::i18n::gettext(
        "This location cannot be read or written in blocks.",
    ))
}

/// A GIO error as an I/O error that keeps it, so the engine reports it
/// as GIO's own (a full drive, a denied permission).
fn io_error(error: glib::Error) -> io::Error {
    io::Error::other(error)
}

/// A file on a share, read with the run's cancellable.
struct GioReader {
    stream: gio::InputStream,
    cancellable: gio::Cancellable,
}

impl Read for GioReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream
            .read(buffer, Some(&self.cancellable))
            .map_err(io_error)
    }
}

/// A new local file.
struct LocalWriter(File);

impl Write for LocalWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl WriteStream for LocalWriter {
    fn finish(mut self: Box<Self>) -> Result<(), TransferError> {
        self.0.flush()?;
        Ok(())
    }
}

/// A new file on a share, written with the run's cancellable.
struct GioWriter {
    stream: gio::OutputStream,
    cancellable: gio::Cancellable,
}

impl Write for GioWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let written = self
            .stream
            .write(buffer, Some(&self.cancellable))
            .map_err(io_error)?;
        usize::try_from(written).map_err(|_| io::Error::other("negative write"))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush(Some(&self.cancellable)).map_err(io_error)
    }
}

impl WriteStream for GioWriter {
    /// A share may report a failed write only when the file is closed.
    fn finish(self: Box<Self>) -> Result<(), TransferError> {
        self.stream.close(Some(&self.cancellable))?;
        Ok(())
    }
}
