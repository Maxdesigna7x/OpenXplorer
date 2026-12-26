// SPDX-License-Identifier: AGPL-3.0-only
//! 7z and RAR archive decoding.
//!
//! Standard 7z archives are decoded in-process with `sevenz-rust2` using a
//! bounded streaming decoder thread (zero temporary files and zero external
//! process spawns). RAR archives and 7z archives using methods outside the
//! built-in decoder (such as PPMd or Deflate) fall back to the external 7-Zip
//! binary (`7zz`/`7z`) under `prlimit`, never letting the codec choose output
//! paths.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use sevenz_rust2::{Archive, BlockDecoder, Password};

use super::zip::{CompressionMethod, DosDateTime, ZipMember};
use super::{ArchiveError, ArchiveStream, ExtractionLimits};
use crate::transfer::Cancellation;
use ArchiveError::SevenZipFailed as Failed;

const LIST_BYTES: u64 = 128 * 1024 * 1024;
/// Memory cap per 7z header/decoder dictionary (256 MiB).
const NATIVE_MEMORY_LIMIT_KB: usize = 256 * 1024;
/// Chunk size streamed from the native 7z decoder thread.
const STREAM_CHUNK: usize = 64 * 1024;
/// Maximum decoded chunks queued ahead of the reader.
const CHANNEL_CHUNKS: usize = 8;
/// Poll interval while waiting on the native decoder thread so cancellation is prompt.
const CHANNEL_POLL: Duration = Duration::from_millis(20);
/// Windows attribute bit for reparse points / symlinks.
const REPARSE_POINT: u32 = 0x0400;
/// 7-Zip flag indicating Unix mode bits in the high 16 bits of `windows_attributes`.
const UNIX_EXTENSION: u32 = 0x8000;

pub(super) fn run(
    dir: &Path,
    args: &[&str],
    limit: u64,
    cancel: &Cancellation,
) -> Result<File, ArchiveError> {
    cancel.check()?;
    let find = |name| glib::find_program_in_path(name).filter(|path| path.is_absolute());
    let tool = find("7zz")
        .or_else(|| find("7z"))
        .ok_or(ArchiveError::MissingSevenZip)?;
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8));
    let mmt_arg = format!("-mmt={threads}");
    let mut output = tempfile::tempfile()?;
    let (command, rest) = args.split_first().ok_or(Failed)?;
    let mut child = Command::new(find("prlimit").ok_or(ArchiveError::MissingSevenZip)?)
        .arg("--as=2147483648")
        .arg(format!("--fsize={limit}"))
        .arg("--")
        .arg(tool)
        .arg(command)
        .args(["-sccUTF-8", "-bd", &mmt_arg])
        .args(rest)
        .current_dir(dir)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let mut polls = 0u32;
    loop {
        if cancel.check().is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ArchiveError::Cancelled);
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(Failed);
            }
            output.rewind()?;
            return Ok(output);
        }
        polls = polls.saturating_add(1);
        let delay = if polls <= 25 { 1 } else { 5 };
        std::thread::sleep(Duration::from_millis(delay));
    }
}

pub(super) fn copy(
    mut input: impl Read,
    mut output: impl Write,
    limit: u64,
    cancel: &Cancellation,
) -> Result<u64, ArchiveError> {
    let mut block = vec![0; 256 * 1024];
    let mut total = 0;
    loop {
        cancel.check()?;
        let n = input.read(&mut block)?;
        if n == 0 {
            return Ok(total);
        }
        total += n as u64;
        if total > limit {
            return Err(ArchiveError::SizeLimitExceeded);
        }
        output.write_all(&block[..n])?;
    }
}

pub(super) struct SevenZip {
    pub(super) members: Vec<ZipMember>,
    backend: Backend,
}

enum Backend {
    Native(NativeSevenZip),
    External(ExternalSevenZip),
}

impl SevenZip {
    pub(super) fn open(
        mut stream: Box<dyn ArchiveStream>,
        local_file: Option<&Path>,
        is_7z: bool,
        cancel: &Cancellation,
        limit: usize,
    ) -> Result<Self, ArchiveError> {
        if is_7z {
            match NativeSevenZip::open(&mut *stream, local_file, cancel, limit) {
                Ok((members, native)) => {
                    return Ok(Self {
                        members,
                        backend: Backend::Native(native),
                    });
                }
                Err(NativeOpenError::Fallback) => {
                    stream.rewind()?;
                }
                Err(NativeOpenError::Fatal(err)) => return Err(err),
            }
        }
        let (members, external) = ExternalSevenZip::open(stream, local_file, cancel, limit)?;
        Ok(Self {
            members,
            backend: Backend::External(external),
        })
    }

    pub(super) fn reader(&mut self, index: usize) -> Result<SevenReader<'_>, ArchiveError> {
        let member = &self.members[index];
        if member.size == 0 {
            return Ok(SevenReader::Empty);
        }
        match &mut self.backend {
            Backend::Native(native) => native.reader(index, member),
            Backend::External(external) => external.reader(member),
        }
    }

    /// Returns a self-contained decoder handle when member `index` lives in
    /// its own independent 7z block (non-solid), allowing parallel extraction.
    pub(crate) fn independent_block(&self, index: usize) -> Option<IndependentSevenBlock> {
        let member = self.members.get(index)?;
        if member.size == 0 || member.size > 16 * 1024 * 1024 {
            return None;
        }
        let Backend::Native(native) = &self.backend else {
            return None;
        };
        native.independent_block(index, member)
    }
}

/// One independent 7z block (holding a single file) that a worker thread can
/// decode in parallel without touching the main decoder stream.
pub(crate) struct IndependentSevenBlock {
    archive: Arc<Archive>,
    source: NativeSource,
    block_idx: usize,
    /// Member name for progress reporting.
    pub(crate) name: String,
    /// Declared uncompressed size.
    pub(crate) size: u64,
    expected_crc: Option<u32>,
}

impl IndependentSevenBlock {
    /// Decodes this block and feeds every chunk to `write_chunk`, verifying
    /// size and CRC-32.
    pub(crate) fn decode_into(
        &self,
        cancel: &Cancellation,
        mut write_chunk: impl FnMut(&[u8]) -> Result<(), ArchiveError>,
    ) -> Result<(), ArchiveError> {
        let mut file = self.source.open_file()?;
        let password = Password::empty();
        let decoder = BlockDecoder::new(1, self.block_idx, &self.archive, &password, &mut file);
        let mut crc = crc32fast::Hasher::new();
        let mut remaining = self.size;
        let mut write_err: Option<ArchiveError> = None;
        let outcome = decoder.for_each_entries(&mut |_entry, reader| {
            let mut block = vec![0u8; STREAM_CHUNK];
            loop {
                if let Err(err) = cancel.check() {
                    write_err = Some(err.into());
                    return Err(sevenz_rust2::Error::Other("cancelled".into()));
                }
                let n = match reader.read(&mut block) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(_) => {
                        write_err = Some(Failed);
                        return Err(sevenz_rust2::Error::Other("read".into()));
                    }
                };
                let count = u64::try_from(n).unwrap_or(u64::MAX);
                let Some(left) = remaining.checked_sub(count) else {
                    write_err = Some(Failed);
                    return Err(sevenz_rust2::Error::Other("size".into()));
                };
                remaining = left;
                crc.update(&block[..n]);
                if let Err(err) = write_chunk(&block[..n]) {
                    write_err = Some(err);
                    return Err(sevenz_rust2::Error::Other("write".into()));
                }
            }
            Ok(true)
        });
        if let Some(err) = write_err {
            return Err(err);
        }
        outcome.map_err(|_| Failed)?;
        if remaining != 0 {
            return Err(ArchiveError::TruncatedMember);
        }
        if let Some(expected) = self.expected_crc {
            if crc.finalize() != expected {
                return Err(Failed);
            }
        }
        Ok(())
    }
}

enum NativeOpenError {
    Fallback,
    Fatal(ArchiveError),
}

enum NativeSource {
    Path(PathBuf),
    Temp(File),
}

impl NativeSource {
    fn try_clone_source(&self) -> Option<Self> {
        match self {
            Self::Path(path) => Some(Self::Path(path.clone())),
            Self::Temp(file) => file.try_clone().ok().map(Self::Temp),
        }
    }

    fn open_file(&self) -> Result<File, ArchiveError> {
        match self {
            Self::Path(path) => Ok(File::open(path)?),
            Self::Temp(file) => {
                let mut cloned = file.try_clone()?;
                cloned.rewind()?;
                Ok(cloned)
            }
        }
    }
}

struct NativeRequest {
    id: u64,
    block: usize,
}

enum NativeMessage {
    Start(usize),
    Data(Vec<u8>),
    End,
    Failed(ArchiveError),
}

struct NativeDecoderThread {
    requests: Sender<NativeRequest>,
    receiver: Receiver<(u64, NativeMessage)>,
    current: Arc<AtomicU64>,
    wanted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl Drop for NativeDecoderThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct NativeSevenZip {
    archive: Arc<Archive>,
    source: NativeSource,
    member_files: Vec<usize>,
    cancel: Cancellation,
    thread: Option<NativeDecoderThread>,
    request_id: u64,
    active_block: Option<usize>,
    next_file: usize,
}

impl NativeSevenZip {
    fn open(
        stream: &mut dyn ArchiveStream,
        local_file: Option<&Path>,
        cancel: &Cancellation,
        limit: usize,
    ) -> Result<(Vec<ZipMember>, Self), NativeOpenError> {
        cancel.check().map_err(|e| NativeOpenError::Fatal(e.into()))?;
        let limits = ExtractionLimits::default();
        let (mut file, source, packed) = if let Some(path) = local_file {
            let abs = std::path::absolute(path).map_err(|e| NativeOpenError::Fatal(e.into()))?;
            let file = File::open(&abs).map_err(|e| NativeOpenError::Fatal(e.into()))?;
            let packed = file
                .metadata()
                .map_err(|e| NativeOpenError::Fatal(e.into()))?
                .len();
            if packed > limits.max_total_bytes {
                return Err(NativeOpenError::Fatal(ArchiveError::SizeLimitExceeded));
            }
            (file, NativeSource::Path(abs), packed)
        } else {
            let mut temp = tempfile::tempfile().map_err(|e| NativeOpenError::Fatal(e.into()))?;
            let packed =
                copy(stream, &mut temp, limits.max_total_bytes, cancel).map_err(NativeOpenError::Fatal)?;
            temp.rewind().map_err(|e| NativeOpenError::Fatal(e.into()))?;
            let reader = temp.try_clone().map_err(|e| NativeOpenError::Fatal(e.into()))?;
            (reader, NativeSource::Temp(temp), packed)
        };

        let archive =
            match Archive::read_with_memory_limit(&mut file, &Password::empty(), NATIVE_MEMORY_LIMIT_KB) {
                Ok(archive) => archive,
                Err(sevenz_rust2::Error::PasswordRequired | sevenz_rust2::Error::MaybeBadPassword(_)) => {
                    return Err(NativeOpenError::Fatal(ArchiveError::PasswordProtected));
                }
                Err(sevenz_rust2::Error::UnsupportedCompressionMethod(_)) => {
                    return Err(NativeOpenError::Fallback);
                }
                Err(_) => return Err(NativeOpenError::Fallback),
            };

        // Fall back to external 7zz if any block uses a codec not built into our
        // feature set (e.g. AES encryption -> PasswordProtected, PPMd/Deflate -> fallback).
        for block in &archive.blocks {
            for coder in &block.coders {
                if coder.encoder_method_id() == sevenz_rust2::EncoderMethod::AES256_SHA256.id() {
                    return Err(NativeOpenError::Fatal(ArchiveError::PasswordProtected));
                }
            }
        }

        let mut members = Vec::with_capacity(archive.files.len());
        let mut member_files = Vec::with_capacity(archive.files.len());
        let mut total = 0u64;
        for (file_idx, entry) in archive.files.iter().enumerate() {
            cancel.check().map_err(|e| NativeOpenError::Fatal(e.into()))?;
            if entry.is_anti_item {
                return Err(NativeOpenError::Fatal(Failed));
            }
            if members.len() >= limit {
                return Err(NativeOpenError::Fatal(ArchiveError::TooManyEntries));
            }
            if entry.has_windows_attributes {
                if entry.windows_attributes & REPARSE_POINT != 0 {
                    return Err(NativeOpenError::Fatal(ArchiveError::LinkOrSpecialFile));
                }
                if entry.windows_attributes & UNIX_EXTENSION != 0 {
                    let mode = (entry.windows_attributes >> 16) & 0o170_000;
                    if mode != 0 && mode != 0o100_000 && mode != 0o040_000 {
                        return Err(NativeOpenError::Fatal(ArchiveError::LinkOrSpecialFile));
                    }
                }
            }
            let mut name = entry.name.clone();
            if entry.is_directory {
                if entry.size != 0 {
                    return Err(NativeOpenError::Fatal(Failed));
                }
                if !name.ends_with('/') {
                    name.push('/');
                }
            } else if name.ends_with('/') {
                return Err(NativeOpenError::Fatal(Failed));
            }
            if !super::is_safe_member_name(&name) {
                return Err(NativeOpenError::Fatal(ArchiveError::UnsafeMemberPath));
            }
            if entry.size > limits.max_member_bytes {
                return Err(NativeOpenError::Fatal(ArchiveError::MemberTooLarge));
            }
            let next_total = total
                .checked_add(entry.size)
                .ok_or(NativeOpenError::Fatal(Failed))?;
            if next_total > limits.max_total_bytes || next_total > packed.saturating_mul(limits.max_ratio) {
                return Err(NativeOpenError::Fatal(ArchiveError::ArchiveTooLarge));
            }
            let modified = if entry.has_last_modified_date {
                nt_to_dos_time(entry.last_modified_date)
            } else {
                DosDateTime::from_unix_seconds(0)
            };
            let crc32 = if entry.has_crc {
                u32::try_from(entry.crc).unwrap_or(0)
            } else {
                0
            };
            members.push(ZipMember {
                name: name.clone(),
                original_name: name,
                flags: 0,
                method: CompressionMethod::Stored,
                crc32,
                compressed_size: entry.compressed_size,
                size: entry.size,
                header_offset: total,
                data_limit: next_total,
                external_attributes: if entry.has_windows_attributes {
                    entry.windows_attributes
                } else {
                    0
                },
                modified,
            });
            member_files.push(file_idx);
            total = next_total;
        }

        let native = Self {
            archive: Arc::new(archive),
            source,
            member_files,
            cancel: cancel.clone(),
            thread: None,
            request_id: 0,
            active_block: None,
            next_file: 0,
        };
        Ok((members, native))
    }

    fn independent_block(&self, index: usize, member: &ZipMember) -> Option<IndependentSevenBlock> {
        let file_idx = *self.member_files.get(index)?;
        let block_idx = self
            .archive
            .stream_map
            .file_block_index
            .get(file_idx)
            .copied()
            .flatten()?;
        // Only run in parallel when this block holds no other file with data.
        let first = *self.archive.stream_map.block_first_file_index.get(block_idx)?;
        if first != file_idx {
            return None;
        }
        let next_block_first = self
            .archive
            .stream_map
            .block_first_file_index
            .get(block_idx + 1)
            .copied()
            .unwrap_or(self.archive.files.len());
        let sole_stream = (file_idx + 1..next_block_first).all(|other| {
            self.archive
                .stream_map
                .file_block_index
                .get(other)
                .copied()
                .flatten()
                != Some(block_idx)
        });
        if !sole_stream {
            return None;
        }
        let entry = self.archive.files.get(file_idx)?;
        let source = self.source.try_clone_source()?;
        Some(IndependentSevenBlock {
            archive: Arc::clone(&self.archive),
            source,
            block_idx,
            name: member.name.clone(),
            size: member.size,
            expected_crc: entry.has_crc.then_some(member.crc32),
        })
    }

    fn ensure_thread(&mut self) -> Result<(), ArchiveError> {
        if self.thread.is_some() {
            return Ok(());
        }
        let mut source_file = self.source.open_file()?;
        let archive = Arc::clone(&self.archive);
        let cancel = self.cancel.clone();
        let (req_tx, req_rx) = channel::<NativeRequest>();
        let (msg_tx, msg_rx) = sync_channel::<(u64, NativeMessage)>(CHANNEL_CHUNKS);
        let current = Arc::new(AtomicU64::new(0));
        let wanted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let t_current = Arc::clone(&current);
        let t_wanted = Arc::clone(&wanted);
        let t_stop = Arc::clone(&stop);
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 4)) as u32;

        std::thread::Builder::new()
            .name("ox-7z-decode".to_owned())
            .spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    if t_stop.load(Ordering::SeqCst) || t_current.load(Ordering::SeqCst) != req.id {
                        continue;
                    }
                    let result = decode_block(
                        &archive,
                        &mut source_file,
                        threads,
                        req.id,
                        req.block,
                        &msg_tx,
                        &t_current,
                        &t_wanted,
                        &t_stop,
                        &cancel,
                    );
                    if let Err(err) = result {
                        let _ = msg_tx.send((req.id, NativeMessage::Failed(err)));
                    }
                }
            })?;

        self.thread = Some(NativeDecoderThread {
            requests: req_tx,
            receiver: msg_rx,
            current,
            wanted,
            stop,
        });
        Ok(())
    }

    fn reader(&mut self, index: usize, member: &ZipMember) -> Result<SevenReader<'_>, ArchiveError> {
        let file_idx = self.member_files[index];
        let block_idx = self
            .archive
            .stream_map
            .file_block_index
            .get(file_idx)
            .copied()
            .flatten()
            .ok_or(Failed)?;

        self.ensure_thread()?;
        let need_new_block = self.active_block != Some(block_idx) || file_idx < self.next_file;
        let thread = self.thread.as_ref().ok_or(Failed)?;
        thread.wanted.store(file_idx, Ordering::SeqCst);
        if need_new_block {
            self.request_id = self.request_id.wrapping_add(1);
            thread.current.store(self.request_id, Ordering::SeqCst);
            thread
                .requests
                .send(NativeRequest {
                    id: self.request_id,
                    block: block_idx,
                })
                .map_err(|_| Failed)?;
            self.active_block = Some(block_idx);
            self.next_file = self
                .archive
                .stream_map
                .block_first_file_index
                .get(block_idx)
                .copied()
                .unwrap_or(0);
        }

        let request_id = self.request_id;
        // Advance through the channel until the decoder announces `Start(file_idx)`.
        loop {
            match recv_cancel(&thread.receiver, &self.cancel)? {
                (id, _) if id != request_id => continue,
                (_, NativeMessage::Start(started)) if started == file_idx => {
                    self.next_file = file_idx + 1;
                    break;
                }
                (_, NativeMessage::Start(started)) if started < file_idx => {
                    self.next_file = started + 1;
                }
                (_, NativeMessage::Data(_) | NativeMessage::End) => {}
                (_, NativeMessage::Failed(err)) => {
                    self.active_block = None;
                    return Err(err);
                }
                (_, NativeMessage::Start(_)) => {
                    self.active_block = None;
                    return Err(Failed);
                }
            }
        }

        let entry = &self.archive.files[file_idx];
        Ok(SevenReader::Native(NativeReader {
            receiver: &thread.receiver,
            request_id,
            cancel: &self.cancel,
            pending: Vec::new(),
            offset: 0,
            finished: false,
            remaining: member.size,
            crc: crc32fast::Hasher::new(),
            expected_crc: entry.has_crc.then_some(member.crc32),
        }))
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_block(
    archive: &Archive,
    source: &mut File,
    threads: u32,
    request_id: u64,
    block_idx: usize,
    sender: &SyncSender<(u64, NativeMessage)>,
    current: &AtomicU64,
    wanted: &AtomicUsize,
    stop: &AtomicBool,
    cancel: &Cancellation,
) -> Result<(), ArchiveError> {
    let first = *archive
        .stream_map
        .block_first_file_index
        .get(block_idx)
        .ok_or(Failed)?;
    let mut next = first;
    let mut ended: Option<Result<(), ArchiveError>> = None;
    let password = Password::empty();
    let decoder = BlockDecoder::new(threads, block_idx, archive, &password, source);
    let outcome = decoder.for_each_entries(&mut |_entry, reader| {
        let file = next;
        next += 1;
        let send_result = stream_entry(request_id, file, reader, sender, current, wanted, stop, cancel);
        match send_result {
            Ok(()) => Ok(true),
            Err(early) => {
                ended = Some(early);
                Err(sevenz_rust2::Error::Other("stopped".into()))
            }
        }
    });
    match (outcome, ended) {
        (_, Some(res)) => res,
        (Ok(_), None) => Ok(()),
        (Err(_), None) => Err(Failed),
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_entry(
    request_id: u64,
    file: usize,
    reader: &mut dyn Read,
    sender: &SyncSender<(u64, NativeMessage)>,
    current: &AtomicU64,
    wanted: &AtomicUsize,
    stop: &AtomicBool,
    cancel: &Cancellation,
) -> Result<(), Result<(), ArchiveError>> {
    if current.load(Ordering::SeqCst) != request_id {
        return Err(Ok(()));
    }
    sender
        .send((request_id, NativeMessage::Start(file)))
        .map_err(|_| Err(ArchiveError::Cancelled))?;
    let is_wanted = file >= wanted.load(Ordering::SeqCst);
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err(Err(ArchiveError::Cancelled));
        }
        if cancel.check().is_err() {
            return Err(Err(ArchiveError::Cancelled));
        }
        if current.load(Ordering::SeqCst) != request_id {
            return Err(Ok(()));
        }
        let mut chunk = vec![0u8; STREAM_CHUNK];
        let count = read_full(reader, &mut chunk).map_err(|_| Err(Failed))?;
        if count == 0 {
            break;
        }
        if is_wanted {
            chunk.truncate(count);
            sender
                .send((request_id, NativeMessage::Data(chunk)))
                .map_err(|_| Err(ArchiveError::Cancelled))?;
        }
    }
    sender
        .send((request_id, NativeMessage::End))
        .map_err(|_| Err(ArchiveError::Cancelled))
}

fn read_full(reader: &mut dyn Read, chunk: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < chunk.len() {
        match reader.read(&mut chunk[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn recv_cancel(
    receiver: &Receiver<(u64, NativeMessage)>,
    cancel: &Cancellation,
) -> Result<(u64, NativeMessage), ArchiveError> {
    loop {
        cancel.check()?;
        match receiver.recv_timeout(CHANNEL_POLL) {
            Ok(msg) => return Ok(msg),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(Failed),
        }
    }
}

fn nt_to_dos_time(time: sevenz_rust2::NtTime) -> DosDateTime {
    let unix = std::time::SystemTime::try_from(time)
        .ok()
        .and_then(|st| st.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    DosDateTime::from_unix_seconds(unix)
}

struct ExternalSevenZip {
    dir: tempfile::TempDir,
    source_arg: String,
    data: Option<File>,
    total: u64,
    cancel: Cancellation,
}

impl ExternalSevenZip {
    fn open(
        stream: Box<dyn ArchiveStream>,
        local_file: Option<&Path>,
        cancel: &Cancellation,
        limit: usize,
    ) -> Result<(Vec<ZipMember>, Self), ArchiveError> {
        let dir = tempfile::tempdir()?;
        let limits = ExtractionLimits::default();
        let (source_arg, packed) = if let Some(path) = local_file.and_then(|p| {
            let abs: PathBuf = std::path::absolute(p).ok()?;
            let len = std::fs::metadata(&abs).ok()?.len();
            let text = abs.to_str()?.to_owned();
            // Avoid paths that 7-Zip could misread as switches or listfiles.
            (!text.starts_with(['-', '@'])).then_some((text, len))
        }) {
            if path.1 > limits.max_total_bytes {
                return Err(ArchiveError::SizeLimitExceeded);
            }
            path
        } else {
            let input = File::create(dir.path().join("source"))?;
            let packed = copy(stream, input, limits.max_total_bytes, cancel)?;
            ("source".to_owned(), packed)
        };
        let mut listing = String::new();
        run(
            dir.path(),
            &["l", "-slt", "-ba", "--", &source_arg],
            LIST_BYTES,
            cancel,
        )?
        .read_to_string(&mut listing)?;
        let mut total = 0;
        let mut members = Vec::new();
        for record in listing
            .trim_end_matches('\n')
            .split("\n\n")
            .filter(|s| !s.is_empty())
        {
            cancel.check()?;
            if members.len() >= limit {
                return Err(ArchiveError::TooManyEntries);
            }
            let member = parse(record, total)?;
            total = member.data_limit;
            if total > limits.max_total_bytes || total > packed.saturating_mul(limits.max_ratio) {
                return Err(ArchiveError::ArchiveTooLarge);
            }
            members.push(member);
        }
        let external = Self {
            dir,
            source_arg,
            data: None,
            total,
            cancel: cancel.clone(),
        };
        Ok((members, external))
    }

    fn reader(&mut self, member: &ZipMember) -> Result<SevenReader<'_>, ArchiveError> {
        if self.data.is_none() {
            let file = run(
                self.dir.path(),
                &["x", "-so", "--", &self.source_arg],
                self.total,
                &self.cancel,
            )?;
            if file.metadata()?.len() != self.total {
                return Err(Failed);
            }
            self.data = Some(file);
        }
        let file = self.data.as_mut().ok_or(Failed)?;
        file.seek(SeekFrom::Start(member.header_offset))?;
        Ok(SevenReader::External(ExternalReader {
            data: file.take(member.size),
            crc: crc32fast::Hasher::new(),
            expected: member.crc32,
        }))
    }
}

fn parse(record: &str, offset: u64) -> Result<ZipMember, ArchiveError> {
    let mut lines = record.lines();
    let mut name = lines
        .next()
        .and_then(|line| line.strip_prefix("Path = "))
        .ok_or(Failed)?
        .to_owned();
    let mut size = None;
    let mut crc = None;
    let mut directory = false;
    for line in lines {
        let (key, value) = line.split_once(" = ").ok_or(Failed)?;
        match key {
            "Path" => return Err(Failed),
            "Size" => size = Some(value.parse::<u64>().map_err(|_| Failed)?),
            "CRC" if !value.is_empty() => crc = Some(u32::from_str_radix(value, 16).map_err(|_| Failed)?),
            "Encrypted" if value == "+" => return Err(ArchiveError::PasswordProtected),
            "Attributes" => {
                directory |= value.starts_with('D') || value.starts_with('d');
                if value
                    .split_whitespace()
                    .any(|s| s.starts_with(['l', 'b', 'c', 's', 'p']))
                {
                    return Err(ArchiveError::LinkOrSpecialFile);
                }
            }
            "Folder" => directory |= value == "+",
            "Symbolic Link" | "Hard Link" if !value.is_empty() => {
                return Err(ArchiveError::LinkOrSpecialFile)
            }
            _ => {}
        }
    }
    let size = size.ok_or(Failed)?;
    if directory {
        if size != 0 {
            return Err(Failed);
        }
        name.push('/');
    } else if name.ends_with('/') {
        return Err(Failed);
    }
    if !super::is_safe_member_name(&name) {
        return Err(ArchiveError::UnsafeMemberPath);
    }
    if size > ExtractionLimits::default().max_member_bytes {
        return Err(ArchiveError::MemberTooLarge);
    }
    // Solid blocks share a packed size. Enforce the ratio on the whole
    // stream and require a per-file CRC to verify stream boundaries.
    let crc32 = if size == 0 { 0 } else { crc.ok_or(Failed)? };
    Ok(ZipMember {
        name: name.clone(),
        original_name: name,
        flags: 0,
        method: CompressionMethod::Stored,
        crc32,
        compressed_size: size,
        size,
        header_offset: offset,
        data_limit: offset.checked_add(size).ok_or(Failed)?,
        external_attributes: 0,
        modified: DosDateTime::from_unix_seconds(0),
    })
}

pub(super) enum SevenReader<'a> {
    Empty,
    Native(NativeReader<'a>),
    External(ExternalReader<'a>),
}

pub(super) struct NativeReader<'a> {
    receiver: &'a Receiver<(u64, NativeMessage)>,
    request_id: u64,
    cancel: &'a Cancellation,
    pending: Vec<u8>,
    offset: usize,
    finished: bool,
    remaining: u64,
    crc: crc32fast::Hasher,
    expected_crc: Option<u32>,
}

pub(super) struct ExternalReader<'a> {
    data: std::io::Take<&'a mut File>,
    crc: crc32fast::Hasher,
    expected: u32,
}

impl SevenReader<'_> {
    pub(super) fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, ArchiveError> {
        match self {
            Self::Empty => Ok(0),
            Self::Native(reader) => reader.read_chunk(buffer),
            Self::External(reader) => reader.read_chunk(buffer),
        }
    }
}

impl NativeReader<'_> {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, ArchiveError> {
        if self.offset < self.pending.len() {
            let n = (self.pending.len() - self.offset).min(buffer.len());
            buffer[..n].copy_from_slice(&self.pending[self.offset..self.offset + n]);
            self.offset += n;
            if self.offset == self.pending.len() {
                self.pending.clear();
                self.offset = 0;
            }
            return self.account(buffer, n);
        }
        if self.finished {
            return Ok(0);
        }
        loop {
            match recv_cancel(self.receiver, self.cancel)? {
                (id, _) if id != self.request_id => continue,
                (_, NativeMessage::Data(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    let n = chunk.len().min(buffer.len());
                    buffer[..n].copy_from_slice(&chunk[..n]);
                    if n < chunk.len() {
                        self.pending = chunk;
                        self.offset = n;
                    }
                    return self.account(buffer, n);
                }
                (_, NativeMessage::End) => {
                    self.finished = true;
                    if self.remaining != 0 {
                        return Err(ArchiveError::TruncatedMember);
                    }
                    if let Some(expected) = self.expected_crc {
                        if self.crc.clone().finalize() != expected {
                            return Err(Failed);
                        }
                    }
                    return Ok(0);
                }
                (_, NativeMessage::Failed(err)) => {
                    self.finished = true;
                    return Err(err);
                }
                (_, NativeMessage::Start(_)) => {
                    self.finished = true;
                    return Err(Failed);
                }
            }
        }
    }

    fn account(&mut self, buffer: &[u8], n: usize) -> Result<usize, ArchiveError> {
        let count = u64::try_from(n).unwrap_or(u64::MAX);
        self.remaining = self.remaining.checked_sub(count).ok_or(Failed)?;
        self.crc.update(&buffer[..n]);
        Ok(n)
    }
}

impl ExternalReader<'_> {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, ArchiveError> {
        let n = self.data.read(buffer)?;
        self.crc.update(&buffer[..n]);
        if self.data.limit() == 0 && self.crc.clone().finalize() != self.expected {
            return Err(Failed);
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_unsafe_external_records() {
        for record in [
            "Path = ../escape\nSize = 0",
            "Path = /absolute\nSize = 0",
            "Path = bad\nSize = 0\nAttributes = A lrwxrwxrwx",
            "Path = protected\nSize = 0\nEncrypted = +",
            "Path = missing-crc\nSize = 10",
            "Path = huge\nSize = 99999999999\nCRC = AAAAAAAA",
        ] {
            assert!(parse(record, 0).is_err());
        }
    }
}
