// SPDX-License-Identifier: AGPL-3.0-only
//! The storage abstraction the transfer engine works on.
//!
//! Ports the `Node` protocol and `Info` of `v2.0.0:desktop/operations.py`.
//! Production uses [`crate::gio_node::GioNode`]; tests use a local-disk fake
//! with the same contract (the Rust counterpart of
//! `v2.0.0:desktop/tests/local_provider.py`, in `tests/transfer_support/`).

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use super::cancellation::Cancellation;
use super::error::TransferError;
use super::limits::FilesystemInfo;
use super::staging::clean_staging;
use super::stream_copy::{ReadStream, WriteStream};

/// What an item is, queried without following symbolic links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    /// A folder.
    Directory,
    /// A regular file.
    File,
    /// A symbolic link, copied as a link and never traversed.
    Symlink,
    /// Sockets, devices, FIFOs and anything else the engine never copies.
    Special,
}

/// The metadata the engine needs about one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInfo {
    /// What the item is, without following a symbolic link.
    pub kind: NodeKind,
    /// Size in bytes as the backend reports it.
    pub size: u64,
    /// Unix permission bits when the backend reports them (not on MTP).
    pub mode: Option<u32>,
    /// The last modification time, when the backend reports it.
    pub modified: Option<SystemTime>,
    /// Which local object the item is, when the backend reports it.
    pub identity: Option<ItemIdentity>,
}

impl NodeInfo {
    /// What a listing says of a regular file of `size` bytes.
    pub(crate) fn listed_file(size: u64) -> Self {
        Self {
            kind: NodeKind::File,
            size,
            mode: None,
            modified: None,
            identity: None,
        }
    }

    /// True when `current`, queried later, still describes the item this
    /// info describes: the same object and kind, and for anything but a
    /// folder the same size and modification time. A value either query
    /// lacks is not compared. A folder's own size and time change with its
    /// entries, which are checked one by one instead (XFER-013).
    pub(crate) fn still_describes(&self, current: &NodeInfo) -> bool {
        if self.kind != current.kind || !agree(self.identity, current.identity) {
            return false;
        }
        self.kind == NodeKind::Directory
            || (self.size == current.size && agree(self.modified, current.modified))
    }
}

/// True when two optional values are equal or either is unknown.
fn agree<T: PartialEq>(earlier: Option<T>, later: Option<T>) -> bool {
    match (earlier, later) {
        (Some(earlier), Some(later)) => earlier == later,
        _ => true,
    }
}

/// Which local filesystem object an item is (`st_dev`, `st_ino`). The
/// engine records it for a staging folder right after creating it, so
/// cleanup can refuse a different folder that was moved in under the same
/// name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemIdentity {
    /// The device holding the item.
    pub device: u64,
    /// The item's inode on that device.
    pub inode: u64,
}

/// A child and the facts already available from a no-follow listing.
/// Only for planning. A copy or removal must inspect the item afresh.
pub struct ListedChild {
    /// The listed item.
    pub node: Box<dyn Node>,
    /// Its kind and size, if the listing supplied both.
    pub facts: Option<(NodeKind, u64)>,
}

/// One file or folder in some backend. Mirrors the Python `Node` protocol in
/// `v2.0.0:desktop/operations.py`, plus the device capabilities added for MTP.
///
/// Every query that inspects an item (`info`, `children`) must not follow
/// symbolic links: the engine copies links as links and never traverses them.
/// Every method that returns a [`TransferError`] reports the backend's own
/// error; the variants the engine acts on are named in each method.
///
/// Cancellation takes three forms, by what a method is used for:
///
/// - `Option<&Cancellation>` for the short steps the engine also takes
///   after the user cancelled: checking, publishing, replacing and
///   relisting. Cleanup and the recovery of a replacement pass `None`,
///   because stopping halfway would leave staging or a moved-aside
///   original behind; the user's steps pass `Some`.
/// - `&Cancellation` for the long operations the user starts and may stop
///   at any time: copying a file, moving to the Trash and deleting a tree.
/// - No token for [`Node::delete`], which removes only the engine's own
///   staging or backups, or one source item a move has already copied:
///   that cleanup must finish even after the user
///   cancelled (`_clean_staging` and `_discard_stage` in
///   `v2.0.0:desktop/operations.py` take no cancellation either).
pub trait Node: Send + Sync {
    /// The canonical URI.
    fn uri(&self) -> String;

    /// The last path component, byte for byte. Linux file names need not be
    /// UTF-8, and a copy must publish exactly the name it read. An item
    /// whose address names it by ID (Google Drive) gives the name its
    /// copy takes instead, as its backend reports it.
    fn name(&self) -> OsString;

    /// The name for labels and messages, with invalid UTF-8 replaced. Never
    /// use it to address an item.
    fn display_name(&self) -> String {
        self.name().to_string_lossy().into_owned()
    }

    /// A local filesystem path, when the item has one.
    fn path(&self) -> Option<PathBuf>;

    /// The item `name` inside this folder. `name` must be one path component;
    /// the engine validates generated and listed names before calling this.
    fn child(&self, name: &OsStr) -> Box<dyn Node>;

    /// The containing folder, or `None` at a root.
    fn parent(&self) -> Option<Box<dyn Node>>;

    /// True when the item exists. Also `false` when the backend cannot
    /// answer; use [`Node::info`] to tell "missing" from "unreachable".
    /// A dangling symbolic link exists: its name is taken.
    fn exists(&self, cancel: Option<&Cancellation>) -> bool;

    /// Kind, size and mode without following a symbolic link.
    ///
    /// # Errors
    ///
    /// [`TransferError::NotFound`] only when the item definitely does not
    /// exist; any other error means its state is unknown.
    fn info(&self, cancel: Option<&Cancellation>) -> Result<NodeInfo, TransferError>;

    /// True for a folder (a link to a folder counts, like the Python app).
    ///
    /// # Errors
    ///
    /// The backend's error when the item cannot be inspected.
    fn is_directory(&self, cancel: Option<&Cancellation>) -> Result<bool, TransferError>;

    /// The folder's items, including hidden ones, without following links.
    ///
    /// # Errors
    ///
    /// The backend's error when the folder cannot be listed completely.
    fn children(&self, cancel: Option<&Cancellation>) -> Result<Vec<Box<dyn Node>>, TransferError>;

    /// Children for read-only planning walks. Backends that already
    /// have type and size in their directory listing can avoid a separate
    /// query for every file.
    ///
    /// # Errors
    ///
    /// As [`Self::children`].
    fn planning_children(&self, cancel: &Cancellation) -> Result<Vec<ListedChild>, TransferError> {
        Ok(self
            .children(Some(cancel))?
            .into_iter()
            .map(|node| ListedChild { node, facts: None })
            .collect())
    }

    /// The path of a real local item, whose tree is walked by path before
    /// it is copied, moved or deleted: the listing of a local folder is as
    /// fresh as asking about each item in it. `None`, the default, has the
    /// tree walked node by node.
    fn walks_by_path(&self) -> Option<PathBuf> {
        None
    }

    /// Creates this folder. Exclusive: it never reuses an existing item.
    ///
    /// # Errors
    ///
    /// [`TransferError::Exists`] when the name is taken; the engine then has
    /// no right to clean up that name.
    fn create_directory(&self, cancel: Option<&Cancellation>) -> Result<(), TransferError>;

    /// Copies one file, or one symbolic link as a link, to the new name
    /// `target`. `progress(current, total)` may be called often. The
    /// callback cannot abort the copy, so implementations must stop with an
    /// error soon after `cancel` is cancelled (GIO does this through the
    /// cancellable; the engine stops reporting progress then).
    ///
    /// # Errors
    ///
    /// [`TransferError::Exists`] when `target` exists: the copy never
    /// overwrites.
    fn copy_file(
        &self,
        target: &dyn Node,
        cancel: &Cancellation,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), TransferError>;

    /// [`Node::info`] and [`Node::copy_file`] in one step, for a regular
    /// file of at most `limit` bytes, where asking about the open file
    /// saves round trips to a server. The info returned is what the file
    /// was when it was opened to be copied. `None`, with nothing created,
    /// when it is not such a file or the backend gains nothing, which is
    /// the default: the caller then takes the two steps.
    ///
    /// # Errors
    ///
    /// As [`Node::copy_file`].
    fn inspect_and_copy(
        &self,
        _target: &dyn Node,
        _limit: u64,
        cancel: &Cancellation,
        _progress: &mut dyn FnMut(u64, u64),
    ) -> Result<Option<NodeInfo>, TransferError> {
        cancel.check()?;
        Ok(None)
    }

    /// Opens this regular file to read its bytes, without following a
    /// symbolic link: for a copy the engine streams itself
    /// ([`CopyOptions`](super::CopyOptions)), and to read a copy back to
    /// verify it.
    ///
    /// # Errors
    ///
    /// [`TransferError::NotSupported`] where the backend does not stream,
    /// which is the default: such a copy uses [`Node::copy_file`].
    fn read_stream(&self, cancel: &Cancellation) -> Result<ReadStream, TransferError> {
        cancel.check()?;
        Err(no_streams())
    }

    /// Creates this file, owner-only, to write a streamed copy into. Like
    /// [`Node::copy_file`], it never overwrites.
    ///
    /// # Errors
    ///
    /// [`TransferError::Exists`] when the name is taken;
    /// [`TransferError::NotSupported`] where the backend does not stream,
    /// which is the default.
    fn create_stream(&self, cancel: &Cancellation) -> Result<Box<dyn WriteStream>, TransferError> {
        cancel.check()?;
        Err(no_streams())
    }

    /// [`Node::read_stream`] from `offset` on: for a copy the transfer
    /// journal resumes part way, and to compare the block before its
    /// checkpoint. The default reads the first `offset` bytes and drops
    /// them; backends that can seek override it.
    ///
    /// # Errors
    ///
    /// As [`Node::read_stream`], and the error of reading up to `offset`.
    fn read_stream_at(&self, offset: u64, cancel: &Cancellation) -> Result<ReadStream, TransferError> {
        let mut reader = self.read_stream(cancel)?;
        let skipped = std::io::copy(&mut reader.by_ref().take(offset), &mut std::io::sink())?;
        cancel.check()?;
        if skipped != offset {
            return Err(TransferError::failed(crate::i18n::gettext(
                "The file ended before the place to continue from.",
            )));
        }
        Ok(reader)
    }

    /// True when a partial copy the engine wrote here can be continued in
    /// place ([`Node::append_stream`]): local files. Elsewhere an
    /// interrupted file is copied again whole.
    fn resumes_partial_files(&self) -> bool {
        false
    }

    /// Reopens this file, a partial copy the engine wrote into its own
    /// staging, keeps its first `offset` bytes and writes on from there,
    /// for a copy the transfer journal resumes. It never creates a file
    /// or follows a link.
    ///
    /// # Errors
    ///
    /// [`TransferError::NotSupported`] where the backend cannot, which is
    /// the default; the backend's error otherwise.
    fn append_stream(
        &self,
        _offset: u64,
        cancel: &Cancellation,
    ) -> Result<Box<dyn WriteStream>, TransferError> {
        cancel.check()?;
        Err(no_streams())
    }

    /// Gives `target`, a streamed copy of this file, the metadata
    /// [`Node::copy_file`] gives a copy: its permissions and times.
    /// Returns whether `target` now has this file's modification time; a
    /// backend that cannot set it is no error, as for its own copy.
    ///
    /// # Errors
    ///
    /// [`TransferError::Cancelled`]; the default copies nothing.
    fn copy_metadata_to(&self, _target: &dyn Node, cancel: &Cancellation) -> Result<bool, TransferError> {
        cancel.check()?;
        Ok(false)
    }

    /// Writes this file out to its drive and forgets what memory still
    /// holds of it, so that reading it back reads the drive (a full check
    /// of a copy). Backends that cannot do either do nothing.
    ///
    /// # Errors
    ///
    /// The drive's error when it cannot write the file out.
    fn drop_cached_pages(&self, cancel: &Cancellation) -> Result<(), TransferError> {
        cancel.check()
    }

    /// A native move or rename with no copy/delete fallback.
    ///
    /// # Errors
    ///
    /// [`TransferError::Exists`] when `target` exists: the move never
    /// overwrites. [`TransferError::NotSupported`] when the backend cannot
    /// move natively, for example across filesystems.
    fn move_native(&self, target: &dyn Node, cancel: Option<&Cancellation>) -> Result<(), TransferError>;

    /// Installs this completed staged copy under `target` without ever
    /// overwriting: the step that makes a copy visible under its final name.
    ///
    /// Staged copies are the engine's own items, so a backend may use a
    /// stricter rename than [`Node::move_native`], which also has to carry
    /// the user's item along with its desktop metadata. The default is
    /// [`Node::move_native`].
    ///
    /// # Errors
    ///
    /// [`TransferError::Exists`] when `target` exists, including when
    /// another program created it a moment before; nothing is overwritten.
    fn publish(&self, target: &dyn Node, cancel: Option<&Cancellation>) -> Result<(), TransferError> {
        self.move_native(target, cancel)
    }

    /// Move over an existing file after the user chose Replace.
    ///
    /// # Errors
    ///
    /// [`TransferError::ReplaceUnsupported`] when the backend cannot do this
    /// in one step; the engine then replaces through reversible renames.
    fn replace_native(&self, target: &dyn Node, cancel: Option<&Cancellation>) -> Result<(), TransferError>;

    /// Deletes one file, one link or one empty folder. Only ever called on
    /// staging the engine created, a replacement backup it owns, or a
    /// source item a move has just copied (XFER-013).
    ///
    /// # Errors
    ///
    /// The backend's error, for example for a folder that is not empty.
    fn delete(&self) -> Result<(), TransferError>;

    /// Moves the item to the Trash.
    ///
    /// # Errors
    ///
    /// [`TransferError::NotSupported`] where there is no Trash. It never
    /// falls back to a permanent delete.
    fn trash(&self, cancel: &Cancellation) -> Result<(), TransferError>;

    /// Whether this location has a usable Trash, which decides whether the
    /// app offers "Move to Trash" or an explicit permanent delete.
    ///
    /// # Errors
    ///
    /// [`TransferError::NotMounted`] when the share or device must be
    /// mounted first, so the caller can mount it and ask again. Every other
    /// failure answers `Ok(false)`, like `can_trash` in
    /// `v2.0.0:desktop/gio_backend.py`.
    fn can_trash(&self, cancel: Option<&Cancellation>) -> Result<bool, TransferError>;

    /// Explicit, user-confirmed permanent delete of a whole tree. Symbolic
    /// links are removed as links; their targets are never traversed.
    /// `guard` is asked about every item before it is removed.
    ///
    /// # Errors
    ///
    /// The first failure, the guard's refusal or [`TransferError::Cancelled`];
    /// items not yet reached are left in place.
    fn delete_tree(&self, cancel: &Cancellation, guard: Option<&WriteGuard>) -> Result<(), TransferError>;

    /// [`Node::delete_tree`] for an item the caller found, without
    /// following links, to be `kind`. A backend that pays a round trip per
    /// question (SMB, phones) need not ask again.
    ///
    /// For any `kind` but a folder the item is deleted without looking
    /// inside it, so the caller may skip checking its contents: a folder
    /// that has taken its place since is removed only while it is empty.
    /// A folder is inspected again before it is entered.
    ///
    /// # Errors
    ///
    /// As [`Node::delete_tree`], and the backend's error for a folder that
    /// has taken the place of a non-folder and is not empty.
    fn delete_tree_of_kind(
        &self,
        kind: NodeKind,
        cancel: &Cancellation,
        guard: Option<&WriteGuard>,
    ) -> Result<(), TransferError> {
        if kind == NodeKind::Directory {
            return self.delete_tree(cancel, guard);
        }
        cancel.check()?;
        if let Some(guard) = guard {
            guard(&self.uri())?;
            cancel.check()?;
        }
        self.delete()
    }

    /// [`Node::delete_tree_of_kind`] for an item the user selected, which
    /// `selected` described when the operation started. A backend whose
    /// deletion of a folder runs with more rights than the user's (a whole
    /// folder under `admin://`) refuses one that is no longer the object
    /// `selected.identity` names, so a folder another account renamed onto
    /// the name meanwhile is not deleted in its place.
    ///
    /// # Errors
    ///
    /// As [`Node::delete_tree_of_kind`].
    fn delete_selected_tree(
        &self,
        selected: &NodeInfo,
        cancel: &Cancellation,
        guard: Option<&WriteGuard>,
    ) -> Result<(), TransferError> {
        self.delete_tree_of_kind(selected.kind, cancel, guard)
    }

    /// How many items a permanent delete of this folder removes below it,
    /// links not followed and never entered, so the progress window counts
    /// them down as Windows' "Discovering items" lets it (OPS-021). `None`
    /// where the backend does not count, or could not finish counting: the
    /// run then counts only the selected items.
    fn count_tree(&self, _cancel: &Cancellation) -> Option<u64> {
        None
    }

    /// Removes this staging tree, which the engine created. `created` is
    /// the identity recorded right after the engine made it, when the
    /// backend has one.
    ///
    /// The default walks the tree by path (`clean_staging` in the engine's
    /// `staging` module). Local backends override it to walk relative to
    /// pinned folders and to refuse a folder other than `created`, so a
    /// folder moved in under the staging name before or during cleanup is
    /// never emptied.
    ///
    /// # Errors
    ///
    /// The first item that cannot be removed, or a staging name that now
    /// leads to another item; the caller reports the leftover.
    fn delete_staging(&self, _created: Option<ItemIdentity>) -> Result<(), TransferError> {
        clean_staging(self)
    }

    /// True when copies into this folder are staged beside their final name
    /// (MTP). Asked of the destination folder: its native move cannot
    /// rename across folders, and some devices cannot move across folders
    /// at all. Files and folders are then built under a hidden sibling name
    /// and published by a same-folder rename.
    fn has_sibling_staging(&self) -> bool {
        false
    }

    /// True for an item on an SMB share, where every question about a path
    /// takes round trips to the server and waits for the one before it: the
    /// engine then asks no more than it needs, and stages a single file
    /// beside its final name instead of in a private folder.
    fn is_on_share(&self) -> bool {
        false
    }

    /// True when a native copy into `target_folder` keeps this item's own
    /// name whatever target name is asked for (MTP `CopyObject` within one
    /// device).
    fn native_copy_keeps_name(&self, _target_folder: &dyn Node) -> bool {
        false
    }

    /// Re-lists this folder so a backend's stale path cache is rebuilt
    /// (MTP). Other backends have no such cache and do nothing.
    ///
    /// # Errors
    ///
    /// The backend's error when the folder cannot be listed.
    fn refresh_listing(&self, _cancel: Option<&Cancellation>) -> Result<(), TransferError> {
        Ok(())
    }

    /// The file system this item is on (XFER-028): its type, free space
    /// and id, as far as the backend reports them; `None` when it reports
    /// nothing.
    fn filesystem(&self, _cancel: Option<&Cancellation>) -> Option<FilesystemInfo> {
        None
    }

    /// The id of [`Self::filesystem`], for a caller that needs no more.
    fn filesystem_id(&self, cancel: Option<&Cancellation>) -> Option<String> {
        self.filesystem(cancel).and_then(|info| info.id)
    }

    /// Writes out to its drive what the file system holding this item
    /// still keeps in memory, so the item survives the drive being pulled
    /// or the power lost (XFER-013). Backends that write through, or
    /// cannot be told to, do nothing.
    ///
    /// `published` is who the item published here is, by device and inode,
    /// recorded before it was published: the item at this place must
    /// still be one of them, or what would be written out is some other
    /// item, as when the drive went and its mount point now leads onto the
    /// disk below, which may hold an item of the same name.
    ///
    /// # Errors
    ///
    /// The drive's error when it cannot write the item out, or the item
    /// here is not the one published.
    fn flush(&self, _published: &[ItemIdentity]) -> Result<(), TransferError> {
        Ok(())
    }
}

/// The refusal of a backend that does not stream files.
fn no_streams() -> TransferError {
    TransferError::NotSupported(crate::i18n::gettext(
        "This location cannot be read or written in blocks.",
    ))
}

/// Rejects writes into protected locations such as snapshot folders.
pub type WriteGuard = dyn Fn(&str) -> Result<(), TransferError> + Send + Sync;

/// Resolves a URI to a node.
pub type NodeFactory = Arc<dyn Fn(&str) -> Result<Box<dyn Node>, TransferError> + Send + Sync>;
