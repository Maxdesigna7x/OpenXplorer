// SPDX-License-Identifier: AGPL-3.0-only
//! Writing the planned members into the staging folder and publishing it.
//! Ports the loop of `ZipExtractor.extract` in
//! `v2.0.0:desktop/zip_extraction.py`.

use std::collections::HashMap;
use std::ffi::OsStr;

use super::limits::WrittenBytes;
use super::plan::{ExtractionPlan, ExtractionSummary, PathKind, PlannedMember};
use super::staging::ExtractionStaging;
use super::ZipExtractor;
use crate::archive::progress::JobProgress;
use crate::archive::source::OpenedArchive;
use crate::archive::ArchiveError;
use crate::transfer::{Cancellation, Node};

/// The size of the blocks data is copied in (64 KiB).
const BLOCK_BYTES: usize = 64 * 1024;

/// An archive being read for extraction.
pub(super) type SourceArchive = OpenedArchive;

/// One extraction writing into its staging folder.
pub(super) struct Unpacking<'a> {
    extractor: &'a mut ZipExtractor,
    summary: ExtractionSummary,
    cancel: &'a Cancellation,
    written: WrittenBytes,
    files_done: usize,
}

impl<'a> Unpacking<'a> {
    /// An extraction of an archive `summary` describes, by `extractor`.
    pub(super) fn new(
        extractor: &'a mut ZipExtractor,
        summary: ExtractionSummary,
        cancel: &'a Cancellation,
    ) -> Self {
        Self {
            extractor,
            summary,
            cancel,
            written: WrittenBytes::default(),
            files_done: 0,
        }
    }

    /// Makes `staging` private, writes every planned member into it and
    /// publishes it as `target`.
    ///
    /// # Errors
    ///
    /// The first failure; the caller then removes `staging`.
    pub(super) fn run(
        &mut self,
        archive: &mut SourceArchive,
        plan: &ExtractionPlan,
        staging: &mut ExtractionStaging,
        target: &dyn Node,
    ) -> Result<(), ArchiveError> {
        staging.make_private()?;
        let mut folders = StagedFolders::new(staging.folder());
        // Bound the number of small, independent ZIP records in flight.
        // The folder plan is still applied in order and all workers join
        // before publication or any failure cleanup.
        let mut pool = crate::archive::pool::OrderedPool::new(6);
        for member in &plan.members {
            self.cancel.check()?;
            folders.create_folders(member, self.cancel)?;
            match (member.kind, &member.link_target) {
                (PathKind::File, _) => {
                    let file = folders.file(&member.segments);
                    if self.summary.file_count >= 8 && file.uri().starts_with("file:///") {
                        if let SourceArchive::Zip(zip) = archive {
                            if let Some(mut part) = zip.independent(member.index)? {
                                if pool.is_full() {
                                    self.finish_one(&mut pool)?;
                                }
                                let cancel = self.cancel.clone();
                                let output = std::sync::Arc::clone(&self.extractor.output);
                                let limits = self.extractor.limits;
                                pool.submit(move || {
                                    let member = &part.members()[0];
                                    let (name, size) = (member.name.clone(), member.size);
                                    let mut source = part.open_member(0)?;
                                    let mut out = output.create(file.as_ref(), &cancel)?;
                                    let mut written = WrittenBytes::default();
                                    let mut block = vec![0; BLOCK_BYTES];
                                    loop {
                                        cancel.check()?;
                                        let count = source.read_chunk(&mut block)?;
                                        if count == 0 {
                                            break;
                                        }
                                        written.add(count);
                                        limits.check_written(written, size)?;
                                        if out.write_block(&block[..count], &cancel)? != count {
                                            return Err(ArchiveError::IncompleteWrite);
                                        }
                                    }
                                    out.close()?;
                                    if written.member != size {
                                        return Err(ArchiveError::TruncatedMember);
                                    }
                                    Ok((name, size))
                                });
                                continue;
                            }
                        } else if let SourceArchive::Seven(seven) = archive {
                            if let Some(part) = seven.independent_block(member.index) {
                                if pool.is_full() {
                                    self.finish_one(&mut pool)?;
                                }
                                let cancel = self.cancel.clone();
                                let output = std::sync::Arc::clone(&self.extractor.output);
                                let limits = self.extractor.limits;
                                pool.submit(move || {
                                    let mut out = output.create(file.as_ref(), &cancel)?;
                                    let mut written = WrittenBytes::default();
                                    let size = part.size;
                                    part.decode_into(&cancel, |chunk| {
                                        written.add(chunk.len());
                                        limits.check_written(written, size)?;
                                        if out.write_block(chunk, &cancel)? != chunk.len() {
                                            return Err(ArchiveError::IncompleteWrite);
                                        }
                                        Ok(())
                                    })?;
                                    out.close()?;
                                    if written.member != size {
                                        return Err(ArchiveError::TruncatedMember);
                                    }
                                    Ok((part.name, size))
                                });
                                continue;
                            }
                        } else if let SourceArchive::Tar(tar) = archive {
                            if let Some((bytes, range)) = tar.kept_data(member.index) {
                                if pool.is_full() {
                                    self.finish_one(&mut pool)?;
                                }
                                let cancel = self.cancel.clone();
                                let output = std::sync::Arc::clone(&self.extractor.output);
                                let limits = self.extractor.limits;
                                let name = tar.members()[member.index].name.clone();
                                let size = tar.members()[member.index].size;
                                pool.submit(move || {
                                    let mut out = output.create(file.as_ref(), &cancel)?;
                                    let mut written = WrittenBytes::default();
                                    let slice = &bytes[range];
                                    for chunk in slice.chunks(BLOCK_BYTES) {
                                        cancel.check()?;
                                        written.add(chunk.len());
                                        limits.check_written(written, size)?;
                                        if out.write_block(chunk, &cancel)? != chunk.len() {
                                            return Err(ArchiveError::IncompleteWrite);
                                        }
                                    }
                                    out.close()?;
                                    if written.member != size {
                                        return Err(ArchiveError::TruncatedMember);
                                    }
                                    Ok((name, size))
                                });
                                continue;
                            }
                        }
                    }
                    while pool.len() > 0 {
                        self.finish_one(&mut pool)?;
                    }
                    self.write_file(archive, member.index, file.as_ref())?;
                }
                // ARC-016: a checked relative link, created new; nothing is
                // ever written through it.
                (PathKind::Link, Some(target)) => {
                    let link = folders.file(&member.segments);
                    self.extractor
                        .output
                        .create_link(link.as_ref(), target, self.cancel)?;
                    self.files_done += 1;
                }
                _ => {}
            }
        }
        while pool.len() > 0 {
            self.finish_one(&mut pool)?;
        }
        self.cancel.check()?;
        staging.publish(target, self.cancel)
    }

    fn finish_one(
        &mut self,
        pool: &mut crate::archive::pool::OrderedPool<Result<(String, u64), ArchiveError>>,
    ) -> Result<(), ArchiveError> {
        let (name, size) = pool.next().ok_or(ArchiveError::IncompleteWrite)???;
        self.written.start_member();
        self.report_file(&name, (0, size));
        self.written
            .add(usize::try_from(size).map_err(|_| ArchiveError::MemberTooLarge)?);
        self.extractor.limits.check_written(self.written, size)?;
        self.report_file(&name, (size, size));
        self.files_done += 1;
        Ok(())
    }

    /// Writes the member at `index` into the new file `file`.
    ///
    /// # Errors
    ///
    /// Damaged data, a write the destination did not fully accept, a
    /// member that yields more or fewer bytes than it declares, or the
    /// backend's error.
    fn write_file(
        &mut self,
        archive: &mut SourceArchive,
        index: usize,
        file: &dyn Node,
    ) -> Result<(), ArchiveError> {
        let member = &archive.members()[index];
        let (name, declared_size) = (member.name.clone(), member.size);
        let mut source = archive.open_member(index)?;
        let mut output = self.extractor.output.create(file, self.cancel)?;
        let mut block = vec![0u8; BLOCK_BYTES];
        self.written.start_member();
        // OPS-021: every file, even an empty one, is reported as it starts,
        // as compression and copies report it.
        self.report_file(&name, (0, declared_size));
        loop {
            self.cancel.check()?;
            let count = source.read_chunk(&mut block)?;
            if count == 0 {
                break;
            }
            self.written.add(count);
            self.extractor.limits.check_written(self.written, declared_size)?;
            let accepted = output.write_block(&block[..count], self.cancel)?;
            // ARC-013: a short write would leave a silently truncated file.
            if accepted != count {
                return Err(ArchiveError::IncompleteWrite);
            }
            self.report_file(&name, (self.written.member, declared_size));
        }
        output.close()?;
        // ARC-017: a member that ends early is damaged or forged.
        if self.written.member != declared_size {
            return Err(ArchiveError::TruncatedMember);
        }
        self.files_done += 1;
        Ok(())
    }

    /// Reports the file being extracted, `written` bytes into its
    /// `size`, with the bytes and files of the whole extraction (OPS-021),
    /// as a copy reports them.
    fn report_file(&mut self, name: &str, (written, size): (u64, u64)) {
        let file_number = self.files_done + 1;
        let file_count = self.summary.file_count;
        let label = format!("Extracting {name} · {file_number}/{file_count} files");
        let job = JobProgress {
            bytes_done: self.written.total,
            bytes_total: self.summary.unpacked_bytes,
            files_done: count(self.files_done),
            files_total: count(file_count),
        };
        self.extractor.emit(job.file_report(label, name, (written, size)));
    }
}

/// `files` as a progress count.
pub(super) fn count(files: usize) -> u64 {
    u64::try_from(files).unwrap_or(u64::MAX)
}

/// The folders created in the staging folder so far, by path.
struct StagedFolders<'a> {
    root: &'a dyn Node,
    /// Created folders, keyed by their segments joined with `/`.
    created: HashMap<String, Box<dyn Node>>,
}

impl<'a> StagedFolders<'a> {
    fn new(root: &'a dyn Node) -> Self {
        Self {
            root,
            created: HashMap::new(),
        }
    }

    /// ARC-019: creates the folders `member`'s path implies, and the member
    /// itself for a folder entry, unless an earlier member created them.
    ///
    /// # Errors
    ///
    /// The backend's error when a folder cannot be created.
    fn create_folders(&mut self, member: &PlannedMember, cancel: &Cancellation) -> Result<(), ArchiveError> {
        let segments = &member.segments;
        let folder_depth = match member.kind {
            PathKind::Folder => segments.len(),
            PathKind::File | PathKind::Link => segments.len() - 1,
        };
        for depth in 1..=folder_depth {
            let key = segments[..depth].join("/");
            if self.created.contains_key(&key) {
                continue;
            }
            let folder = self.child(&segments[..depth - 1], &segments[depth - 1]);
            folder.create_directory(Some(cancel))?;
            self.created.insert(key, folder);
        }
        Ok(())
    }

    /// The node of the file with path `segments`, whose folders exist.
    fn file(&self, segments: &[String]) -> Box<dyn Node> {
        let (name, folder) = segments
            .split_last()
            .expect("a planned member path has at least one segment");
        self.child(folder, name)
    }

    /// The item `name` in the created folder `folder_segments`, or in the
    /// staging folder itself when that is empty.
    fn child(&self, folder_segments: &[String], name: &str) -> Box<dyn Node> {
        let parent = if folder_segments.is_empty() {
            self.root
        } else {
            self.created
                .get(&folder_segments.join("/"))
                .expect("folders are created parents first")
                .as_ref()
        };
        // ARC-014: `name` is a checked, single path component.
        parent.child(OsStr::new(name))
    }
}
