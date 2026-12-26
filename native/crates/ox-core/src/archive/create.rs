// SPDX-License-Identifier: AGPL-3.0-only
//! Compressing items into a new ZIP (ARC-023).
//!
//! New in the native app, from the Dolphin baseline and Explorer's
//! "Compress to ZIP file"; the Python app could only extract. The safety
//! rules mirror the extractor's:
//!
//! - The new ZIP never replaces anything: a taken name stops before
//!   anything is written, and the file is created only where no item has
//!   the name, so one another program created meanwhile keeps it.
//! - In a local folder it is created under its final name at once and
//!   grows there, as Explorer writes it; a failure or cancellation removes
//!   it, but only while the name still leads to the file it created (its
//!   device and inode), so another program's item is never removed.
//! - On shares and devices, whose items have no identity to check, it is
//!   written under a hidden, random staging name instead, removed on any
//!   failure or cancellation and published by a rename that never
//!   replaces anything ([`Node::publish`]).
//! - Progress is reported in bytes, files and the file's name, as a copy
//!   reports it, so the progress window moves through one large file.
//! - Links are never followed and special files never opened; both are
//!   left out and counted. Sources are only read.
//! - The write guard is asked about the destination folder and the new
//!   ZIP, so nothing is written into a previous version (PROP-024).
//!
//! A name ending in `.tar.xz` gives an XZ-compressed TAR instead of a ZIP,
//! with the same rules (Dolphin's "Compress to…" formats).
//!
//! | Module | Responsibility |
//! |---|---|
//! | `zip_writer` | The ZIP format: headers, deflated data, the central directory |
//! | `tar_writer` | The `.tar.xz` format: ustar headers in an XZ stream |

mod chunks;
mod seven;
mod tar_writer;
mod zip_writer;

use std::ffi::OsStr;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Read;

use gio::prelude::*;
use rustix::fs::OFlags;

use super::progress::JobProgress;
use super::worker::on_worker;
use super::ArchiveError;
use crate::gio_node::GioNode;
use crate::location::{is_smb_server, normalise, validate_name};
use crate::private_storage::KernelOpenFlags;
use crate::random::{random_hex, NAME_BYTES};
use crate::transfer::{
    already_removed, Cancellation, ItemIdentity, Node, NodeKind, Progress, ProgressScope, StagedName,
    TransferError, WriteGuard,
};
use tar_writer::TarWriter;
use zip_writer::{DosTime, ZipWriter, MAX_ENTRIES};

/// The endings that ask for a TAR instead of a ZIP: compressed with XZ,
/// gzip or bzip2 (the Create archive dialog's methods), or plain, as
/// Compress to › TAR File writes it.
const TAR_XZ_ENDING: &str = ".tar.xz";
const TAR_GZ_ENDINGS: [&str; 2] = [".tar.gz", ".tgz"];
const TAR_BZ2_ENDINGS: [&str; 2] = [".tar.bz2", ".tbz2"];
const TAR_ENDING: &str = ".tar";

/// Staging files are `.openxplorer-compress-<32 hex digits>.part`.
const STAGING_PREFIX: &str = ".openxplorer-compress-";
const STAGING_SUFFIX: &str = ".part";

/// What a walk reads about each item.
const WALK_ATTRIBUTES: &str = "standard::name,standard::type,standard::size,time::modified,unix::mode";

/// What to compress, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressionRequest {
    /// The items to put in the ZIP, each at its top.
    pub uris: Vec<String>,
    /// The folder the new ZIP goes in.
    pub destination_uri: String,
    /// The new ZIP's name; nothing may have it yet.
    pub archive_name: String,
}

/// A finished compression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedArchive {
    /// The new ZIP.
    pub uri: String,
    /// Its name.
    pub name: String,
    /// The files and folders it holds.
    pub item_count: usize,
    /// Links and special files left out.
    pub skipped_count: usize,
}

/// One entry of the new ZIP.
#[derive(Debug, Clone)]
struct PlannedEntry {
    /// The item to read; `None` for a folder.
    source: Option<gio::File>,
    /// The entry's name: `Photos/`, `Photos/a.jpg`.
    name: String,
    /// When the item was last modified, in seconds since the Unix epoch.
    modified: Option<u64>,
    /// The file's size, for progress.
    size: u64,
    /// The item's `rwx` bits, which a TAR keeps; a ZIP gets fixed ones.
    mode: Option<u32>,
}

/// Everything a compression will write.
#[derive(Debug, Default)]
struct CompressionPlan {
    entries: Vec<PlannedEntry>,
    skipped_count: usize,
    total_bytes: u64,
}

impl CompressionPlan {
    /// The files to compress, for the items remaining; folders are not
    /// counted, as a copy counts only files.
    fn file_count(&self) -> u64 {
        let files = self.entries.iter().filter(|entry| entry.source.is_some()).count();
        u64::try_from(files).unwrap_or(u64::MAX)
    }
}

/// The checked destination of a compression.
struct Destination {
    /// The folder the new ZIP goes in.
    folder: Box<dyn Node>,
    /// The new ZIP, which does not exist yet.
    archive: Box<dyn Node>,
}

/// Compresses items into new ZIP archives.
pub struct ZipCompressor {
    /// Receives progress on the worker thread.
    emit: Box<dyn FnMut(Progress) + Send>,
    write_guard: Option<Box<WriteGuard>>,
    /// The compression level, 1 (faster) to 9 (smaller); each format's
    /// default without one.
    level: Option<u32>,
}

impl fmt::Debug for ZipCompressor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ZipCompressor")
            .field("has_write_guard", &self.write_guard.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for ZipCompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl ZipCompressor {
    /// A compressor without progress reports or a write guard.
    pub fn new() -> Self {
        Self {
            emit: Box::new(|_| {}),
            write_guard: None,
            level: None,
        }
    }

    /// Compresses at `level`, 1 (faster) to 9 (smaller), as the Create
    /// archive dialog's Compression level slider asks; a plain TAR is not
    /// compressed at all.
    #[must_use]
    pub fn with_level(mut self, level: u32) -> Self {
        self.level = Some(level.clamp(1, 9));
        self
    }

    /// Receives progress; it is called on the thread the compression runs
    /// on.
    #[must_use]
    pub fn with_progress(mut self, emit: impl FnMut(Progress) + Send + 'static) -> Self {
        self.emit = Box::new(emit);
        self
    }

    /// Rejects writes into protected locations such as snapshot folders.
    #[must_use]
    pub fn with_write_guard(
        mut self,
        guard: impl Fn(&str) -> Result<(), TransferError> + Send + Sync + 'static,
    ) -> Self {
        self.write_guard = Some(Box::new(guard));
        self
    }

    /// Compresses the request's items into a new ZIP. Blocking; see
    /// [`Self::compress_in_background`].
    ///
    /// # Errors
    ///
    /// [`ArchiveError::NotARealFolder`] for a destination that is not a
    /// folder, [`ArchiveError::ArchiveExists`] for a taken name,
    /// [`ArchiveError::NothingToCompress`],
    /// [`ArchiveError::DuplicateSelectedNames`],
    /// [`ArchiveError::TooLargeToCompress`], the write guard's refusal,
    /// the errors of reading the items or writing the ZIP, or
    /// [`ArchiveError::Cancelled`]. Nothing is left behind on failure,
    /// except a staging file that could not be removed, which
    /// [`ArchiveError::ArchiveLeftBehind`] reports.
    pub fn compress(
        &mut self,
        request: &CompressionRequest,
        cancel: &Cancellation,
    ) -> Result<CreatedArchive, ArchiveError> {
        let destination_uri = normalise(&request.destination_uri)?;
        let name = validate_name(&request.archive_name)?.to_owned();
        let destination = self.prepare_destination(&destination_uri, &name, cancel)?;
        self.report(format!("Preparing {name}…"), 0.0);
        let plan = plan(&request.uris, cancel)?;
        if is_local(destination.archive.as_ref()) {
            self.compress_in_place(&plan, destination.archive.as_ref(), &name, cancel)?;
        } else {
            self.compress_staged(&plan, &destination, &name, cancel)?;
        }
        let finished = JobProgress {
            files_total: plan.file_count(),
            ..JobProgress::default()
        };
        (self.emit)(finished.finished_report(format!("Compressed {name}")));
        Ok(CreatedArchive {
            uri: destination.archive.uri(),
            name,
            item_count: plan.entries.len(),
            skipped_count: plan.skipped_count,
        })
    }

    /// Writes the new archive under its final name, as Explorer does: it
    /// is created there at once, never over an existing item, and grows
    /// until it is finished. A failure or cancellation removes it again,
    /// unless another item has taken its name meanwhile, which is left
    /// alone. Only for local folders, where the created file's identity
    /// confirms that the name still leads to it before it is removed.
    fn compress_in_place(
        &mut self,
        plan: &CompressionPlan,
        archive: &dyn Node,
        name: &str,
        cancel: &Cancellation,
    ) -> Result<(), ArchiveError> {
        // Safety rule ARC-023: created new, so an item another program
        // created under the name since the check keeps it.
        let output = match gio::File::for_uri(&archive.uri())
            .create(gio::FileCreateFlags::NONE, Some(cancel.cancellable()))
        {
            Ok(output) => output,
            Err(error) if error.matches(gio::IOErrorEnum::Exists) => return Err(ArchiveError::ArchiveExists),
            Err(error) => return Err(ArchiveError::from(error).unless_cancelled(cancel)),
        };
        let created = created_identity(&output);
        if let Err(error) = self.write_archive(plan, &output, ArchiveFormat::for_name(name), cancel) {
            return Err(discard_created(archive, created, error.unless_cancelled(cancel)));
        }
        still_named(archive, created)
    }

    /// Writes the new archive under a hidden, random staging name and
    /// publishes it by a rename that never replaces anything. For shares
    /// and devices, whose items have no identity to check before a partial
    /// archive under its final name is removed.
    fn compress_staged(
        &mut self,
        plan: &CompressionPlan,
        destination: &Destination,
        name: &str,
        cancel: &Cancellation,
    ) -> Result<(), ArchiveError> {
        let stage_name = staging_name()?;
        // An error names the new archive, never its staging.
        let staged = StagedName::new(&stage_name, &[], name);
        let staging = destination.folder.child(OsStr::new(&stage_name));
        let written = gio::File::for_uri(&staging.uri())
            .create(gio::FileCreateFlags::NONE, Some(cancel.cancellable()))
            .map_err(ArchiveError::from)
            .and_then(|output| self.write_archive(plan, &output, ArchiveFormat::for_name(name), cancel));
        if let Err(error) = written {
            return Err(discard(
                staging.as_ref(),
                error.naming(&staged).unless_cancelled(cancel),
            ));
        }
        // Safety rule ARC-023: the rename never replaces an item another
        // program created under the name meanwhile.
        if let Err(error) = staging.publish(destination.archive.as_ref(), Some(cancel)) {
            let cause = match error {
                TransferError::Exists(_) => ArchiveError::ArchiveExists,
                other => ArchiveError::from(other).naming(&staged).unless_cancelled(cancel),
            };
            return Err(discard(staging.as_ref(), cause));
        }
        Ok(())
    }

    /// [`Self::compress`] on a GIO worker thread, for the main loop to
    /// await.
    ///
    /// # Errors
    ///
    /// See [`Self::compress`].
    pub async fn compress_in_background(
        mut self,
        request: CompressionRequest,
        cancel: Cancellation,
    ) -> Result<CreatedArchive, ArchiveError> {
        on_worker(move || self.compress(&request, &cancel)).await
    }

    /// Checks the destination folder and the new name before anything is
    /// read or written.
    fn prepare_destination(
        &self,
        destination_uri: &str,
        name: &str,
        cancel: &Cancellation,
    ) -> Result<Destination, ArchiveError> {
        self.check_writable(destination_uri)?;
        let folder: Box<dyn Node> = Box::new(GioNode::new(destination_uri));
        let is_folder = folder.info(Some(cancel))?.kind == NodeKind::Directory;
        if is_smb_server(destination_uri) || !is_folder {
            return Err(ArchiveError::NotARealFolder);
        }
        let archive = folder.child(OsStr::new(name));
        self.check_writable(&archive.uri())?;
        // Safety rule ARC-023: an existing item, even a dangling link,
        // keeps its name.
        if archive.exists(Some(cancel)) {
            return Err(ArchiveError::ArchiveExists);
        }
        Ok(Destination { folder, archive })
    }

    /// Writes every planned entry into `output`, a new file, in `format`.
    fn write_archive(
        &mut self,
        plan: &CompressionPlan,
        output: &gio::FileOutputStream,
        format: ArchiveFormat,
        cancel: &Cancellation,
    ) -> Result<(), ArchiveError> {
        let stream = output.clone().upcast::<gio::OutputStream>().into_write();
        let mut writer = match format {
            ArchiveFormat::Seven => return self.write_seven(plan, output, "-t7z", cancel),
            ArchiveFormat::Zip
                if plan.entries.len() > MAX_ENTRIES || plan.total_bytes >= u64::from(u32::MAX) =>
            {
                return self.write_seven(plan, output, "-tzip", cancel)
            }
            ArchiveFormat::TarXz if plan.total_bytes >= 2 * 1024 * 1024 => {
                EntryWriter::Tar(Box::new(TarWriter::parallel(
                    stream,
                    super::tar::TarCompression::Xz,
                    self.level,
                    chunks::Packing::new(cancel),
                )?))
            }
            ArchiveFormat::TarXz => EntryWriter::Tar(Box::new(TarWriter::xz(stream, self.level)?)),
            ArchiveFormat::TarGz if plan.total_bytes >= 2 * 1024 * 1024 => {
                EntryWriter::Tar(Box::new(TarWriter::parallel(
                    stream,
                    super::tar::TarCompression::Gzip,
                    self.level,
                    chunks::Packing::new(cancel),
                )?))
            }
            ArchiveFormat::TarGz => EntryWriter::Tar(Box::new(TarWriter::gzip(stream, self.level))),
            ArchiveFormat::TarBz2 if plan.total_bytes >= 2 * 1024 * 1024 => {
                EntryWriter::Tar(Box::new(TarWriter::parallel(
                    stream,
                    super::tar::TarCompression::Bzip2,
                    self.level,
                    chunks::Packing::new(cancel),
                )?))
            }
            ArchiveFormat::TarBz2 => EntryWriter::Tar(Box::new(TarWriter::bzip2(stream, self.level))),
            ArchiveFormat::Tar => EntryWriter::Tar(Box::new(TarWriter::plain(stream))),
            ArchiveFormat::Zip => {
                let writer = ZipWriter::new(stream);
                EntryWriter::Zip(match self.level {
                    Some(level) => writer.with_level(level),
                    None => writer,
                })
            }
        };
        let mut job = JobProgress {
            bytes_total: plan.total_bytes,
            files_total: plan.file_count(),
            ..JobProgress::default()
        };
        for (index, entry) in plan.entries.iter().enumerate() {
            cancel.check()?;
            let label = format!(
                "Compressing {} ({}/{})",
                entry.name,
                index + 1,
                plan.entries.len()
            );
            let Some(source) = &entry.source else {
                self.report(label, fraction(job.bytes_done, plan.total_bytes));
                writer.add_folder(entry)?;
                continue;
            };
            // OPS-021: bytes, items and the name, block by block, as a copy
            // reports them, so even one large file moves the bar smoothly.
            let start = job;
            let emit = &mut self.emit;
            let mut report = |written: u64| {
                // A file that grew since it was measured counts as measured.
                let written = written.min(entry.size);
                let current = JobProgress {
                    bytes_done: start.bytes_done + written,
                    ..start
                };
                emit(current.file_report(label.clone(), &entry.name, (written, entry.size)));
            };
            report(0);
            let mut content = open_source(source, cancel)?;
            writer.add_file(entry, &mut content, cancel, &mut report)?;
            job.bytes_done += entry.size;
            job.files_done += 1;
        }
        writer.finish()?;
        // Closed without the cancellable, so the file is flushed and
        // released however the compression ends.
        output.close(gio::Cancellable::NONE)?;
        Ok(())
    }

    /// Asks the write guard, if there is one, about `uri`.
    fn check_writable(&self, uri: &str) -> Result<(), ArchiveError> {
        match &self.write_guard {
            Some(guard) => Ok(guard(uri)?),
            None => Ok(()),
        }
    }

    fn report(&mut self, label: String, fraction: f64) {
        (self.emit)(Progress {
            label,
            fraction,
            scope: ProgressScope::Batch,
            bytes: None,
            items: None,
            name: None,
        });
    }
}

/// Opens a planned source, which may have changed since the tree was read.
fn open_source(source: &gio::File, cancel: &Cancellation) -> Result<Box<dyn Read>, ArchiveError> {
    cancel.check()?;
    if source.uri_scheme().as_deref() == Some("file") {
        if let Some(path) = source.path() {
            // Check the opened file itself: a replacement link must not be
            // followed, and a replacement FIFO must not wait for a writer.
            let file = OpenOptions::new()
                .read(true)
                .kernel_flags(OFlags::NOFOLLOW | OFlags::NONBLOCK)
                .open(path)?;
            if !file.metadata()?.is_file() {
                return Err(ArchiveError::SourceChanged);
            }
            return Ok(Box::new(file));
        }
    }
    // GIO has no atomic no-follow read for remote backends. Refresh its
    // metadata before opening, without claiming protection against a
    // server changing the item between these calls.
    let info = source.query_info(
        "standard::type",
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        Some(cancel.cancellable()),
    )?;
    if info.file_type() != gio::FileType::Regular {
        return Err(ArchiveError::SourceChanged);
    }
    let stream = source.read(Some(cancel.cancellable()))?;
    Ok(Box::new(stream.upcast::<gio::InputStream>().into_read()))
}

/// `done` of `total`, between 0 and 1.
#[expect(clippy::cast_precision_loss, reason = "a progress bar needs no exact bytes")]
fn fraction(done: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    done as f64 / total as f64
}

/// Every entry the items at `uris` give, folders before their contents.
fn plan(uris: &[String], cancel: &Cancellation) -> Result<CompressionPlan, ArchiveError> {
    let mut plan = CompressionPlan::default();
    let mut top_names: Vec<String> = Vec::new();
    for uri in uris {
        let file = gio::File::for_uri(&normalise(uri)?);
        let Some(name) = file.basename().and_then(|name| name.to_str().map(str::to_owned)) else {
            plan.skipped_count += 1;
            continue;
        };
        if top_names.contains(&name) {
            return Err(ArchiveError::DuplicateSelectedNames);
        }
        top_names.push(name.clone());
        add_item(&mut plan, &file, name, cancel)?;
    }
    if plan.entries.is_empty() {
        return Err(ArchiveError::NothingToCompress);
    }
    Ok(plan)
}

/// Adds `file`, named `name` in the ZIP, and everything inside it.
fn add_item(
    plan: &mut CompressionPlan,
    file: &gio::File,
    name: String,
    cancel: &Cancellation,
) -> Result<(), ArchiveError> {
    let info = file.query_info(
        WALK_ATTRIBUTES,
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        Some(cancel.cancellable()),
    )?;
    let modified = modified_seconds(&info);
    let mode = info
        .has_attribute("unix::mode")
        .then(|| info.attribute_uint32("unix::mode") & 0o777);
    match info.file_type() {
        gio::FileType::Regular => {
            let size = u64::try_from(info.size()).unwrap_or(0);
            plan.total_bytes += size;
            push_entry(plan, Some(file.clone()), name, (modified, mode), size)
        }
        gio::FileType::Directory => {
            push_entry(plan, None, format!("{name}/"), (modified, mode), 0)?;
            add_folder_contents(plan, file, &name, cancel)
        }
        // Links are never followed and special files never opened.
        _ => {
            plan.skipped_count += 1;
            Ok(())
        }
    }
}

/// Adds the items inside the folder `folder`, named `name` in the ZIP.
fn add_folder_contents(
    plan: &mut CompressionPlan,
    folder: &gio::File,
    name: &str,
    cancel: &Cancellation,
) -> Result<(), ArchiveError> {
    let children = folder.enumerate_children(
        "standard::name",
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        Some(cancel.cancellable()),
    )?;
    while let Some(info) = children.next_file(Some(cancel.cancellable()))? {
        cancel.check()?;
        let child = children.child(&info);
        let Some(child_name) = info.name().to_str().map(str::to_owned) else {
            plan.skipped_count += 1;
            continue;
        };
        add_item(plan, &child, format!("{name}/{child_name}"), cancel)?;
    }
    Ok(())
}

/// Adds one entry, within the extraction entry budget.
fn push_entry(
    plan: &mut CompressionPlan,
    source: Option<gio::File>,
    name: String,
    (modified, mode): (Option<u64>, Option<u32>),
    size: u64,
) -> Result<(), ArchiveError> {
    if plan.entries.len() >= super::ExtractionLimits::default().max_entries {
        return Err(ArchiveError::TooLargeToCompress);
    }
    plan.entries.push(PlannedEntry {
        source,
        name,
        modified,
        size,
        mode,
    });
    Ok(())
}

/// The format a compression writes.
enum EntryWriter<W: std::io::Write> {
    Zip(ZipWriter<W>),
    Tar(Box<TarWriter<W>>),
}

impl<W: std::io::Write> EntryWriter<W> {
    fn add_folder(&mut self, entry: &PlannedEntry) -> Result<(), ArchiveError> {
        match self {
            Self::Zip(writer) => writer.add_folder(&entry.name, DosTime::from_unix_seconds(entry.modified)),
            Self::Tar(writer) => writer.add_folder(
                &entry.name,
                entry.modified.unwrap_or(0),
                entry.mode.unwrap_or(0o755),
            ),
        }
    }

    fn add_file(
        &mut self,
        entry: &PlannedEntry,
        content: &mut dyn std::io::Read,
        cancel: &Cancellation,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(), ArchiveError> {
        match self {
            Self::Zip(writer) => {
                let modified = DosTime::from_unix_seconds(entry.modified);
                writer.add_file(&entry.name, modified, content, cancel, progress)
            }
            Self::Tar(writer) => writer.add_file(
                &entry.name,
                (entry.modified.unwrap_or(0), entry.mode.unwrap_or(0o644)),
                entry.size,
                content,
                cancel,
                progress,
            ),
        }
    }

    fn finish(self) -> Result<W, ArchiveError> {
        match self {
            Self::Zip(writer) => writer.finish(),
            Self::Tar(writer) => writer.finish(),
        }
    }
}

/// The format a new archive is written in, by its name's ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveFormat {
    Zip,
    Seven,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
}

impl ArchiveFormat {
    /// `.tar.xz`, `.tar.gz` or `.tgz`, `.tar.bz2` or `.tbz2`, and `.tar`
    /// (in any case) ask for a TAR; anything else is a ZIP.
    fn for_name(name: &str) -> Self {
        let ends_with = |ending: &str| {
            name.len() >= ending.len()
                && name
                    .get(name.len() - ending.len()..)
                    .is_some_and(|tail| tail.eq_ignore_ascii_case(ending))
        };
        if ends_with(".7z") {
            Self::Seven
        } else if ends_with(TAR_XZ_ENDING) {
            Self::TarXz
        } else if TAR_GZ_ENDINGS.iter().any(|ending| ends_with(ending)) {
            Self::TarGz
        } else if TAR_BZ2_ENDINGS.iter().any(|ending| ends_with(ending)) {
            Self::TarBz2
        } else if ends_with(TAR_ENDING) {
            Self::Tar
        } else {
            Self::Zip
        }
    }
}

/// `time::modified`, in seconds since the Unix epoch.
fn modified_seconds(info: &gio::FileInfo) -> Option<u64> {
    info.has_attribute("time::modified")
        .then(|| info.attribute_uint64("time::modified"))
}

/// A new staging name: hidden, random and unpredictable, like the
/// extractor's.
fn staging_name() -> Result<String, ArchiveError> {
    let digits = random_hex(NAME_BYTES).map_err(|error| {
        TransferError::failed(format!("Could not reserve a private staging name. {error}"))
    })?;
    Ok(format!("{STAGING_PREFIX}{digits}{STAGING_SUFFIX}"))
}

/// Removes a staging file this compression created. The first error is
/// the one the user needs; the hidden leftover names itself.
/// Removes the staging file after `cause` stopped the compression, and
/// returns the error to report: `cause`, or
/// [`ArchiveError::ArchiveLeftBehind`] with the file's exact location when
/// it could not be removed.
fn discard(staging: &dyn Node, cause: ArchiveError) -> ArchiveError {
    match staging.delete() {
        Ok(()) => cause,
        // A staging file that was never created, or that is confirmed gone,
        // leaves nothing behind.
        Err(cleanup) if already_removed(staging, &cleanup) => cause,
        Err(cleanup) => ArchiveError::ArchiveLeftBehind {
            cause: Box::new(cause),
            staging_uri: staging.uri(),
            cleanup,
        },
    }
}

/// Whether `archive` is in a local folder, where it is written in place.
fn is_local(archive: &dyn Node) -> bool {
    gio::File::for_uri(&archive.uri()).has_uri_scheme("file") && archive.path().is_some()
}

/// The device and inode of the file `output` writes, from the open file
/// itself.
fn created_identity(output: &gio::FileOutputStream) -> Option<ItemIdentity> {
    let info = output
        .query_info("unix::device,unix::inode", gio::Cancellable::NONE)
        .ok()?;
    (info.has_attribute("unix::device") && info.has_attribute("unix::inode")).then(|| ItemIdentity {
        device: u64::from(info.attribute_uint32("unix::device")),
        inode: info.attribute_uint64("unix::inode"),
    })
}

/// Removes the partial archive this compression created under its final
/// name after `cause` stopped it, and returns the error to report:
/// `cause`, or [`ArchiveError::ArchiveLeftBehind`] with its location when
/// it could not be removed. An item that has taken the name since, which
/// is not the file `created` describes, is never removed.
fn discard_created(archive: &dyn Node, created: Option<ItemIdentity>, cause: ArchiveError) -> ArchiveError {
    let Some(created) = created else {
        // Without the file's identity, nothing under the name is known to
        // be ours; it is reported rather than removed.
        return left_behind(archive, cause, unidentified());
    };
    match archive.info(None) {
        Ok(info) if info.identity == Some(created) => {}
        // GIO answers with an empty info when the folder cannot be
        // searched: not known either way, so the archive may remain.
        Ok(info) if info.identity.is_none() => return left_behind(archive, cause, unidentified()),
        // Another program's item: nothing of ours to remove.
        Ok(_) => return cause,
        // Confirmed gone: nothing left behind.
        Err(lookup) if already_removed(archive, &lookup) => return cause,
        // Not known either way: the partial archive may still be there.
        Err(lookup) => return left_behind(archive, cause, lookup),
    }
    match archive.delete_staging(Some(created)) {
        Ok(()) => cause,
        Err(cleanup) if already_removed(archive, &cleanup) => cause,
        Err(cleanup) => left_behind(archive, cause, cleanup),
    }
}

/// Confirms that the finished archive is still the file `created`
/// describes, so a file another program moved in under the name is never
/// reported as the new archive. Nothing is removed either way: the item
/// under the name is not ours, and ours may now be elsewhere.
fn still_named(archive: &dyn Node, created: Option<ItemIdentity>) -> Result<(), ArchiveError> {
    // Without an identity there is nothing to compare; local files have one.
    let Some(created) = created else {
        return Ok(());
    };
    match archive.info(None) {
        Ok(info) if info.identity == Some(created) => Ok(()),
        Ok(info) if info.identity.is_none() => Err(unidentified().into()),
        Ok(_) => Err(moved_or_replaced()),
        Err(lookup) if already_removed(archive, &lookup) => Err(moved_or_replaced()),
        Err(lookup) => Err(lookup.into()),
    }
}

/// The item under the archive's name could not be identified, so it was
/// neither removed nor taken for the new archive.
fn unidentified() -> TransferError {
    TransferError::failed(crate::i18n::gettext(
        "The new archive could not be told apart from another item, so it was left in place.",
    ))
}

/// The new archive was moved, removed or replaced while it was written.
fn moved_or_replaced() -> ArchiveError {
    ArchiveError::Backend(TransferError::failed(crate::i18n::gettext(
        "The new archive was moved or replaced while it was written. Nothing was removed.",
    )))
}

/// `cause`, adding that the partial archive at `archive` remains.
fn left_behind(archive: &dyn Node, cause: ArchiveError, cleanup: TransferError) -> ArchiveError {
    ArchiveError::ArchiveLeftBehind {
        cause: Box::new(cause),
        staging_uri: archive.uri(),
        cleanup,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::archive::{ArchiveBrowser, GioArchiveOpener};
    use crate::location::file_uri;

    /// A folder `Photos` with two files and a link, and a file beside it.
    fn sources(root: &Path) -> Vec<String> {
        let photos = root.join("Photos");
        fs::create_dir(&photos).unwrap();
        fs::write(photos.join("a.jpg"), b"first picture").unwrap();
        fs::write(photos.join("b.jpg"), b"second picture").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", photos.join("link")).unwrap();
        fs::write(root.join("notes.txt"), b"notes").unwrap();
        vec![file_uri(&photos), file_uri(&root.join("notes.txt"))]
    }

    /// Compress `uris` into `name` in `root`.
    fn request(root: &Path, uris: Vec<String>, name: &str) -> CompressionRequest {
        CompressionRequest {
            uris,
            destination_uri: file_uri(root),
            archive_name: name.to_owned(),
        }
    }

    /// The names in `root`.
    fn names_in(root: &Path) -> Vec<String> {
        let items = fs::read_dir(root).unwrap().filter_map(Result::ok);
        items
            .map(|item| item.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// parity: ARC-023
    #[test]
    fn items_are_compressed_into_a_new_zip_without_following_links() {
        let root = tempfile::tempdir().unwrap();
        let uris = sources(root.path());
        let cancel = Cancellation::new();

        let created = ZipCompressor::new()
            .compress(&request(root.path(), uris, "Photos.zip"), &cancel)
            .unwrap();

        assert_eq!(created.name, "Photos.zip");
        assert_eq!(created.item_count, 4);
        assert_eq!(created.skipped_count, 1);
        let browser = ArchiveBrowser::new(Arc::new(GioArchiveOpener), root.path().join("previews"));
        let top = browser.list(&created.uri, "", &cancel).unwrap();
        let top_names: Vec<&str> = top.entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(top_names, ["Photos", "notes.txt"]);
        let inside = browser.list(&created.uri, "Photos/", &cancel).unwrap();
        let inside_names: Vec<&str> = inside.entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(inside_names, ["a.jpg", "b.jpg"]);
        let is_staging = |name: &String| name.starts_with(STAGING_PREFIX);
        assert!(!names_in(root.path()).iter().any(is_staging));

        // A `.tar.xz` name writes an XZ-compressed TAR with the same items.
        let long_name = format!("{}.jpg", "n".repeat(120));
        fs::write(root.path().join("Photos").join(&long_name), b"long").unwrap();
        for (name, mode) in [("a.jpg", 0o750), ("b.jpg", 0o640)] {
            let permissions = std::os::unix::fs::PermissionsExt::from_mode(mode);
            fs::set_permissions(root.path().join("Photos").join(name), permissions).unwrap();
        }
        let uris = vec![file_uri(&root.path().join("Photos"))];
        let tar = ZipCompressor::new()
            .compress(&request(root.path(), uris, "Photos.tar.xz"), &cancel)
            .unwrap();
        let inside = browser.list(&tar.uri, "Photos/", &cancel).unwrap();
        let inside_names: Vec<&str> = inside.entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(inside_names, ["a.jpg", "b.jpg", long_name.as_str()]);
        let copy = browser.preview_member(&tar.uri, "Photos/b.jpg", &cancel).unwrap();
        assert_eq!(fs::read(copy.path).unwrap(), b"second picture");
        // A TAR keeps each item's permissions, so a program stays runnable.
        let archive = super::super::tar::TarArchive::open(
            Box::new(fs::File::open(root.path().join("Photos.tar.xz")).unwrap()),
            super::super::tar::TarCompression::Xz,
            100,
            &cancel,
        )
        .unwrap();
        let mode_of = |name: &str| {
            let member = archive
                .members()
                .iter()
                .find(|member| member.name == name)
                .unwrap();
            (member.external_attributes >> 16) & 0o777
        };
        assert_eq!(mode_of("Photos/a.jpg"), 0o750);
        assert_eq!(mode_of("Photos/b.jpg"), 0o640);
    }

    /// parity: ARC-023
    #[test]
    fn an_existing_name_is_never_replaced() {
        let root = tempfile::tempdir().unwrap();
        let uris = sources(root.path());
        fs::write(root.path().join("Photos.zip"), b"keep me").unwrap();

        let refused =
            ZipCompressor::new().compress(&request(root.path(), uris, "Photos.zip"), &Cancellation::new());

        assert_eq!(refused, Err(ArchiveError::ArchiveExists));
        assert_eq!(fs::read(root.path().join("Photos.zip")).unwrap(), b"keep me");
    }

    /// parity: ARC-023, PROP-024
    #[test]
    fn the_write_guard_keeps_the_zip_out_of_protected_folders() {
        let root = tempfile::tempdir().unwrap();
        let uris = sources(root.path());
        let refuse = |_: &str| Err(TransferError::failed("Previous-version locations are read-only."));
        let mut compressor = ZipCompressor::new().with_write_guard(refuse);

        let refused = compressor.compress(&request(root.path(), uris, "Photos.zip"), &Cancellation::new());

        assert!(refused.is_err());
        assert!(!root.path().join("Photos.zip").exists());
    }

    /// parity: ARC-023
    /// A phone can answer "not found" for a staging file it still has, so
    /// that answer only counts as cleaned up once the folder's listing
    /// confirms it; until then the file is reported where it is.
    ///
    /// parity: ARC-023, XFER-022
    #[test]
    fn a_phones_unconfirmed_not_found_still_reports_the_staging_file() {
        use crate::test_support::RemoteStage;

        let still_listed = RemoteStage::on_phone(".openxplorer-compress-1.part", true);
        let gone = RemoteStage::on_phone(".openxplorer-compress-2.part", false);

        let reported = discard(&still_listed, ArchiveError::IncompleteWrite).to_string();
        assert!(
            reported.contains("remains at mtp://phone.example/Folder/.openxplorer-compress-1.part."),
            "{reported}"
        );
        assert_eq!(discard(&gone, ArchiveError::Cancelled), ArchiveError::Cancelled);
    }

    #[test]
    fn a_cancelled_compression_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        let uris = sources(root.path());
        let cancel = Cancellation::new();
        cancel.cancel();

        let refused = ZipCompressor::new().compress(&request(root.path(), uris, "Photos.zip"), &cancel);

        assert!(refused.is_err());
        let is_output = |name: &String| {
            let is_zip = Path::new(name)
                .extension()
                .is_some_and(|extension| extension == "zip");
            is_zip || name.starts_with(STAGING_PREFIX)
        };
        assert!(!names_in(root.path()).iter().any(is_output));
    }
}
