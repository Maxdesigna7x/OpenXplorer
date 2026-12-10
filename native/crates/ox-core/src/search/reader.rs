// SPDX-License-Identifier: AGPL-3.0-only
//! Reading one folder for the index.
//!
//! Ports `index_directory` in `v2.0.0:desktop/gio_backend.py`, which the Python
//! service receives as its `list_directory` function. The service takes
//! any [`FolderReader`]; the app passes [`GioFolderReader`].

use std::collections::HashSet;
use std::fs;
use std::mem;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use gio::prelude::*;

use super::error::{check_cancelled, SearchError};
use super::root::HiddenItems;
use super::scan::ListedItem;
use super::text::local_path;
use crate::entry::{entry_from_info, EntryError, EntryKind, ATTRIBUTES};
use crate::location::{file_uri, normalise};

/// Items handed to the index at once.
const BATCH_SIZE: usize = 512;

/// Reads the items of one folder, in batches.
pub trait FolderReader: Send + Sync {
    /// Calls `receive` with each batch of the items in `folder`, leaving
    /// out hidden items unless `hidden_items` includes them.
    ///
    /// # Errors
    ///
    /// Why the folder could not be read, [`SearchError::Cancelled`] once
    /// `cancellable` is cancelled, or the first error `receive` returns,
    /// which stops the reading.
    fn read_folder(
        &self,
        folder: &str,
        hidden_items: HiddenItems,
        cancellable: &gio::Cancellable,
        receive: &mut dyn FnMut(Vec<ListedItem>) -> Result<(), SearchError>,
    ) -> Result<(), SearchError>;
}

/// Reads folders natively via `std::fs::read_dir` for local paths and through
/// GIO for `GVfs` shares.
///
/// Safety rules of `index_directory`: metadata only (no file is opened),
/// symlinks are neither followed nor listed, virtual items are left out,
/// and nothing is ever mounted. An unmounted share fails with
/// [`EntryError::NotMounted`], which ends the scan of that root.
#[derive(Debug, Clone, Copy, Default)]
pub struct GioFolderReader;

impl FolderReader for GioFolderReader {
    fn read_folder(
        &self,
        folder: &str,
        hidden_items: HiddenItems,
        cancellable: &gio::Cancellable,
        receive: &mut dyn FnMut(Vec<ListedItem>) -> Result<(), SearchError>,
    ) -> Result<(), SearchError> {
        let folder = normalise(folder)?;
        if let Some(path) = local_path(&folder) {
            return read_local_folder(&path, hidden_items, cancellable, receive);
        }
        let file = gio::File::for_uri(&folder);
        let enumerator = file
            .enumerate_children(
                ATTRIBUTES,
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                Some(cancellable),
            )
            .map_err(EntryError::from)?;
        let result = read_batches(&enumerator, hidden_items, cancellable, receive);
        // Closing only releases the enumerator; the listing's own result is
        // what the scan reports.
        let _ = enumerator.close(gio::Cancellable::NONE);
        result
    }
}

/// Fast local directory scan using `std::fs::read_dir` + `d_type`, avoiding
/// per-entry GIO object allocation and MIME sniffing during full-disk crawls.
fn read_local_folder(
    path: &Path,
    hidden_items: HiddenItems,
    cancellable: &gio::Cancellable,
    receive: &mut dyn FnMut(Vec<ListedItem>) -> Result<(), SearchError>,
) -> Result<(), SearchError> {
    check_cancelled(cancellable)?;
    let entries = fs::read_dir(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => SearchError::Read(EntryError::NotFound(error.to_string())),
        std::io::ErrorKind::NotADirectory => SearchError::Read(EntryError::NotDirectory(error.to_string())),
        std::io::ErrorKind::PermissionDenied => {
            SearchError::Read(EntryError::PermissionDenied(error.to_string()))
        }
        _ => SearchError::Io {
            path: path.to_path_buf(),
            error,
        },
    })?;
    let mut batch = Vec::with_capacity(BATCH_SIZE);
    let mut saw_dot_hidden = false;
    for entry in entries {
        check_cancelled(cancellable)?;
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let os_name = entry.file_name();
        let name = os_name.to_string_lossy();
        if name == ".hidden" {
            saw_dot_hidden = true;
        }
        let is_hidden = name.starts_with('.');
        if hidden_items == HiddenItems::Skip && is_hidden {
            continue;
        }
        let is_dir = file_type.is_dir();
        let is_file = file_type.is_file();
        let kind = if is_dir {
            EntryKind::Directory
        } else if is_file {
            EntryKind::File
        } else {
            EntryKind::Special
        };
        // Directories never need a size and skipping stat() on them avoids
        // millions of unnecessary inode reads on large trees.
        let (size, modified) = if is_dir {
            (None, None)
        } else {
            match entry.metadata() {
                Ok(meta) => {
                    let mtime = u64::try_from(meta.mtime()).ok().filter(|&t| t > 0);
                    (Some(meta.len()), mtime)
                }
                Err(_) => (None, None),
            }
        };
        let child_path = entry.path();
        batch.push(ListedItem {
            uri: file_uri(&child_path),
            name: name.into_owned(),
            kind,
            is_dir,
            is_hidden,
            is_symlink: false,
            is_virtual: false,
            size,
            modified,
            type_label: String::new(),
        });
        // If we haven't seen `.hidden`, we can flush large folders in chunks;
        // if `.hidden` exists in this directory, filter before delivering.
        if !saw_dot_hidden && batch.len() >= BATCH_SIZE {
            receive(mem::take(&mut batch))?;
        }
    }
    if saw_dot_hidden {
        if let Some(hidden_names) = read_dot_hidden(path) {
            if hidden_items == HiddenItems::Skip {
                batch.retain(|item| !hidden_names.contains(&item.name));
            } else {
                for item in &mut batch {
                    if hidden_names.contains(&item.name) {
                        item.is_hidden = true;
                    }
                }
            }
        }
    }
    if !batch.is_empty() {
        receive(batch)?;
    }
    Ok(())
}

/// Reads optional `.hidden` file entries in `dir`, matching GIO's hidden rule.
fn read_dot_hidden(dir: &Path) -> Option<HashSet<String>> {
    let text = fs::read_to_string(dir.join(".hidden")).ok()?;
    let set: HashSet<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    (!set.is_empty()).then_some(set)
}

/// Reads every item of `enumerator` and hands them over in batches.
fn read_batches(
    enumerator: &gio::FileEnumerator,
    hidden_items: HiddenItems,
    cancellable: &gio::Cancellable,
    receive: &mut dyn FnMut(Vec<ListedItem>) -> Result<(), SearchError>,
) -> Result<(), SearchError> {
    let mut batch = Vec::with_capacity(BATCH_SIZE);
    loop {
        check_cancelled(cancellable)?;
        let Some(info) = enumerator
            .next_file(Some(cancellable))
            .map_err(EntryError::from)?
        else {
            break;
        };
        // Read as an attribute: GVfs's SMB backend sets it only on dot
        // names, and GIO warns on every item that lacks it otherwise.
        if hidden_items == HiddenItems::Skip && info.boolean("standard::is-hidden") {
            continue;
        }
        let item = ListedItem::from(entry_from_info(&enumerator.child(&info), &info));
        if item.is_indexable() {
            batch.push(item);
        }
        if batch.len() >= BATCH_SIZE {
            receive(mem::take(&mut batch))?;
        }
    }
    if !batch.is_empty() {
        receive(batch)?;
    }
    Ok(())
}
