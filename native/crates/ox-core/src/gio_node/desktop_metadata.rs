// SPDX-License-Identifier: AGPL-3.0-only
//! Whether the desktop may keep metadata of its own for a local item.
//!
//! `GVfs` keeps what other file managers set on an item, such as an emblem
//! or a custom icon, outside the item, by its path. GIO therefore asks its
//! metadata service, twice over D-Bus, to move or forget that metadata
//! with every item it renames, trashes or deletes, which takes longer than
//! all the rest. Hardly any item has metadata, so an item that certainly
//! has none is renamed or removed without asking.
//!
//! The service writes the full path or every part of it into its files, so
//! an item whose name is in none of them has no metadata, and neither has
//! anything inside it. A name that is there, or files that cannot be read
//! or are large, only mean that GIO is asked as before.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The folder of the service's files in the user's data folder, or in the
/// runtime folder when that is on NFS.
const FOLDER: &str = "gvfs-metadata";

/// The most bytes looked through for a name; with more, GIO is asked.
const LARGEST: u64 = 512 * 1024;

/// How long what was read is gone by. The service writes a change at once.
const FRESH: Duration = Duration::from_millis(100);

/// The names the service's files held when they were last read.
struct Names {
    read: Instant,
    folders: [PathBuf; 2],
    /// `None` when they could not be read or are too large.
    text: Option<String>,
}

static NAMES: Mutex<Option<Names>> = Mutex::new(None);

/// Whether the item `name`, or anything inside it, may have metadata.
pub(super) fn may_exist_for(name: Option<&OsStr>) -> bool {
    let Some(name) = name.and_then(OsStr::to_str) else {
        return true;
    };
    let folders = [
        glib::user_data_dir().join(FOLDER),
        glib::user_runtime_dir().join(FOLDER),
    ];
    let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    let fresh = names
        .take()
        .filter(|names| names.read.elapsed() < FRESH && names.folders == folders);
    let names = names.insert(fresh.unwrap_or_else(|| Names {
        read: Instant::now(),
        text: read_all(&folders),
        folders,
    }));
    names.text.as_deref().is_none_or(|text| text.contains(name))
}

/// The text of every file in `folders`, runs of NUL bytes made one;
/// `None` when it cannot be read whole or is larger than [`LARGEST`].
fn read_all(folders: &[PathBuf]) -> Option<String> {
    let mut left = LARGEST;
    let mut text = String::new();
    for folder in folders {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for entry in entries {
            read_into(&entry.ok()?.path(), &mut left, &mut text)?;
        }
    }
    Some(text)
}

/// Adds the text of the file at `path` to `text`.
fn read_into(path: &Path, left: &mut u64, text: &mut String) -> Option<()> {
    // The service replaces a file by renaming another over it; one gone
    // since it was listed has a successor this listing may lack.
    let status = fs::symlink_metadata(path).ok()?;
    if !status.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    let file = fs::File::open(path).ok()?;
    file.take(*left + 1).read_to_end(&mut bytes).ok()?;
    *left = left.checked_sub(bytes.len() as u64)?;
    for part in bytes.split(|&byte| byte == 0).filter(|part| !part.is_empty()) {
        text.push_str(&String::from_utf8_lossy(part));
        text.push('\0');
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_in_the_services_files_may_have_metadata_and_another_has_none() {
        let data = tempfile::tempdir().expect("a folder");
        let folders = [data.path().join(FOLDER), data.path().join("none")];
        assert_eq!(read_all(&folders).as_deref(), Some(""), "no service files");

        fs::create_dir(&folders[0]).expect("the service's folder");
        let log = b"\xda\x1ajournal\0\0\0\0\x01\xff\xd8/Photos/Caf\xc3\xa9.txt\0icon\0\0\0\0\0";
        fs::write(folders[0].join("home-1.log"), log).expect("its journal");
        let text = read_all(&folders).expect("readable");
        assert!(text.contains("Photos") && text.contains("Café.txt"));
        assert!(!text.contains("Report.txt"));

        let large = vec![b'a'; usize::try_from(LARGEST).expect("a size") + 1];
        fs::write(folders[0].join("root"), large).expect("a large file");
        assert_eq!(read_all(&folders), None, "too large to look through");
    }
}
