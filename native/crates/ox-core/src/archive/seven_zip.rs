// SPDX-License-Identifier: AGPL-3.0-only
//! External 7-Zip codec. Never let the codec choose output paths. Decode
//! solid archives once into an anonymous file, then use the normal checked
//! member and publication pipeline, including for selected members.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use super::zip::{CompressionMethod, DosDateTime, ZipMember};
use super::{ArchiveError, ArchiveStream, ExtractionLimits};
use crate::transfer::Cancellation;
use ArchiveError::SevenZipFailed as Failed;

const LIST_BYTES: u64 = 128 * 1024 * 1024;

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
    let mut output = tempfile::tempfile()?;
    let mut child = Command::new(find("prlimit").ok_or(ArchiveError::MissingSevenZip)?)
        .arg("--as=2147483648")
        .arg(format!("--fsize={limit}"))
        .arg("--")
        .arg(tool)
        .args(args)
        .args(["-sccUTF-8", "-bd", "-mmt=2"])
        .current_dir(dir)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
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
        std::thread::sleep(Duration::from_millis(40));
    }
}

pub(super) fn copy(
    mut input: impl Read,
    mut output: impl Write,
    limit: u64,
    cancel: &Cancellation,
) -> Result<u64, ArchiveError> {
    let mut block = vec![0; 65536];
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
    dir: tempfile::TempDir,
    data: Option<File>,
    total: u64,
    cancel: Cancellation,
}

impl SevenZip {
    pub(super) fn open(
        stream: Box<dyn ArchiveStream>,
        cancel: &Cancellation,
        limit: usize,
    ) -> Result<Self, ArchiveError> {
        let dir = tempfile::tempdir()?;
        let limits = ExtractionLimits::default();
        let input = File::create(dir.path().join("source"))?;
        let packed = copy(stream, input, limits.max_total_bytes, cancel)?;
        let mut listing = String::new();
        run(dir.path(), &["l", "-slt", "-ba", "source"], LIST_BYTES, cancel)?.read_to_string(&mut listing)?;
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
        Ok(Self {
            members,
            dir,
            data: None,
            total,
            cancel: cancel.clone(),
        })
    }

    pub(super) fn reader(&mut self, index: usize) -> Result<SevenReader<'_>, ArchiveError> {
        if self.data.is_none() {
            let file = run(self.dir.path(), &["x", "-so", "source"], self.total, &self.cancel)?;
            if file.metadata()?.len() != self.total {
                return Err(Failed);
            }
            self.data = Some(file);
        }
        let file = self.data.as_mut().ok_or(Failed)?;
        let member = &self.members[index];
        file.seek(SeekFrom::Start(member.header_offset))?;
        Ok(SevenReader {
            data: file.take(member.size),
            crc: crc32fast::Hasher::new(),
            expected: member.crc32,
        })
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

pub(super) struct SevenReader<'a> {
    data: std::io::Take<&'a mut File>,
    crc: crc32fast::Hasher,
    expected: u32,
}
impl SevenReader<'_> {
    pub(super) fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, ArchiveError> {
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
