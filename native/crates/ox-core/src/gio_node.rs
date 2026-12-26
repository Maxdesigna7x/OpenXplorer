// SPDX-License-Identifier: AGPL-3.0-only
//! Synchronous GIO/GVfs adapter for the transfer engine.
//!
//! Ports `GioNode` in `v2.0.0:desktop/gio_backend.py`. Calls block, so they belong
//! on a worker, never the GTK main thread. The transfer rules this adapter
//! enforces carry the feature ids of [`crate::transfer`]:
//!
//! | Module | Responsibility |
//! |---|---|
//! | `query` | Metadata and listings that never follow links (XFER-017) |
//! | `move_item` | Native moves (XFER-011), no-replace publishing (XFER-007) and MTP renames (XFER-024) |
//! | `removal` | Trash (XFER-014) and permanent deletion (XFER-015) |
//! | `desktop_metadata` | Whether an item may have emblems or icons that must move with it |
//! | `host_trash` | The host's Trash written directly, when Flatpak's Trash portal refuses or a name is too long for `GLib` |
//! | `local` | Items on this computer read, listed, copied, renamed and removed without GIO |
//! | `local_delete` | Deletion relative to pinned folder descriptors |
//! | `local_tree` | Checking and measuring a local tree before it changes (XFER-020, XFER-028) |
//! | `remote_delete` | Deletion by path on shares and phones |
//! | `into_admin` | Copies into `admin://` that never let root open the source |
//! | `kernel_copy` | Large local files copied by the kernel in reported steps (OPS-021) |
//! | `share_copy` | Files copied to and from SMB shares with few requests |
//! | `streams` | Files read and written in blocks, for verified and speed-limited copies |
//!
//! Permanent deletion of a local item, and cleanup of local staging, run
//! relative to pinned folder descriptors, so a folder swapped for a
//! symbolic link during the deletion cannot redirect it. Remote locations
//! (SMB shares, phones) can only be deleted by path, exactly as the Python
//! app, Nautilus and Dolphin do. A whole folder under `admin://`, where
//! `gvfsd-admin` would delete by path as root, is not deleted here at all:
//! it goes to the pinned walk of [`crate::admin_delete`]. MTP behaviour is
//! regression-tested with simulated devices, not hardware.

mod desktop_metadata;
mod host_trash;
mod into_admin;
mod kernel_copy;
mod local;
mod local_delete;
pub(crate) use local_delete::FolderDeletion;
mod local_tree;
mod move_item;
mod query;
mod remote_delete;
mod removal;
mod share_copy;
mod streams;

pub(crate) use local::confirm_written;
pub(crate) use local_tree::{check_tree, measure_tree};

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::OnceLock;

use gio::prelude::*;

use self::share_copy::ShareCopy;
use crate::location::split_location;
use crate::transfer::{
    check_cancelled, clean_staging, mounted_kind, Cancellation, FilesystemInfo, ItemIdentity, Node, NodeInfo,
    NodeKind, ReadStream, TransferError, WriteGuard, WriteStream,
};

/// A file or folder addressed through GIO, including `GVfs` remote backends.
#[derive(Clone, Debug)]
pub struct GioNode {
    file: gio::File,
    /// The name a copy of a Google Drive item takes, read once
    /// ([`Self::copy_name`]).
    copy_name: OnceLock<Option<OsString>>,
}

impl GioNode {
    /// OPS-047: refuses a native move from elsewhere into `admin://`,
    /// which `gvfsd-admin` would do by renaming the source's path as root.
    /// The engine copies it instead (XFER-013).
    fn refuse_move_into_admin(&self, target: &dyn Node) -> Result<(), TransferError> {
        let target = gio::File::for_uri(&target.uri());
        if into_admin::crosses_into_admin(&self.file, &target) {
            return Err(into_admin::no_native_move());
        }
        Ok(())
    }

    /// Addresses a canonical URI. Validate user-entered locations before
    /// constructing the node, using [`crate::location::normalise`].
    pub fn new(uri: &str) -> Self {
        Self::from_file(gio::File::for_uri(uri))
    }

    /// Wraps a file obtained from GIO enumeration or a local path.
    pub fn from_file(file: gio::File) -> Self {
        Self {
            file,
            copy_name: OnceLock::new(),
        }
    }

    /// The name `GVfs` gives a copy of an item whose address names it by
    /// ID (DEV-013): Google Drive's `standard::copy-name`, the item's
    /// title with any `/` made `-`, and its ID added when another item in
    /// its folder has the same title; its sanitised title for the drive's
    /// top folders, which have no copy name. `None` for every other item,
    /// which is named by its address, or when the backend does not say.
    ///
    /// Blocks on the first call for a Google Drive item, as every query
    /// of this adapter does.
    fn copy_name(&self) -> Option<&OsString> {
        let read = || {
            if !self.file.has_uri_scheme("google-drive") {
                return None;
            }
            let info = self
                .file
                .query_info(
                    "standard::copy-name,standard::display-name",
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    gio::Cancellable::NONE,
                )
                .ok()?;
            // GVfs gives My Drive, Shared with me and Shared drives no copy
            // name; their titles are the name, with any "/" made "-" as
            // copy names have it.
            let name = info.attribute_as_string("standard::copy-name").or_else(|| {
                info.attribute_as_string("standard::display-name")
                    .map(|title| title.replace('/', "-").into())
            })?;
            let is_one_component = !name.is_empty() && !name.contains('/') && name != "." && name != "..";
            is_one_component.then(|| OsString::from(name.as_str()))
        };
        self.copy_name.get_or_init(read).as_ref()
    }

    /// True for an item on a phone or another MTP device.
    fn is_mtp(&self) -> bool {
        self.file.has_uri_scheme("mtp")
    }

    /// The path of a `file:` item. `GVfs` FUSE paths of remote items do not
    /// count: their backends cannot pin folders or change Unix modes.
    fn local_path(&self) -> Option<PathBuf> {
        local_path_of(&self.file)
    }

    /// OPS-035: refuses filesystem roots, whole shares and whole devices, like
    /// `require_item_uri` in `v2.0.0:desktop/core.py`.
    fn require_item(&self) -> Result<(), TransferError> {
        if self.file.parent().is_none() {
            return Err(TransferError::failed(crate::i18n::gettext(
                "Filesystem roots cannot be changed as items.",
            )));
        }
        crate::location::require_item_uri(&self.uri())?;
        Ok(())
    }
}

impl Node for GioNode {
    fn uri(&self) -> String {
        self.file.uri().to_string()
    }

    fn name(&self) -> OsString {
        // A Google Drive address ends in an ID; its copy takes the title.
        if let Some(name) = self.copy_name() {
            return name.clone();
        }
        // Only a URI without a path has no base name; its URI is the only
        // name left to show.
        match self.file.basename() {
            Some(name) => name.into_os_string(),
            None => OsString::from(self.uri()),
        }
    }

    fn path(&self) -> Option<PathBuf> {
        self.file.path()
    }

    fn child(&self, name: &OsStr) -> Box<dyn Node> {
        Box::new(Self::from_file(self.file.child(name)))
    }

    fn parent(&self) -> Option<Box<dyn Node>> {
        let parent = self.file.parent()?;
        Some(Box::new(Self::from_file(parent)))
    }

    fn exists(&self, cancel: Option<&Cancellation>) -> bool {
        // query_exists follows links on some backends; a dangling link is
        // still a taken destination name and must participate in conflicts.
        self.query_info(cancel).is_ok()
    }

    fn info(&self, cancel: Option<&Cancellation>) -> Result<NodeInfo, TransferError> {
        self.query_info(cancel)
    }

    fn is_directory(&self, cancel: Option<&Cancellation>) -> Result<bool, TransferError> {
        check_cancelled(cancel)?;
        // Follows links on purpose: a destination reached through a link to
        // a folder is a folder, as in the Python app.
        let info = self.file.query_info(
            "standard::type",
            gio::FileQueryInfoFlags::NONE,
            gio_cancellable(cancel),
        )?;
        Ok(info.file_type() == gio::FileType::Directory)
    }

    fn children(&self, cancel: Option<&Cancellation>) -> Result<Vec<Box<dyn Node>>, TransferError> {
        self.list_children(cancel)
    }

    fn planning_children(
        &self,
        cancel: &Cancellation,
    ) -> Result<Vec<crate::transfer::ListedChild>, TransferError> {
        self.list_for_planning(cancel)
    }

    fn walks_by_path(&self) -> Option<PathBuf> {
        self.local_path()
    }

    fn create_directory(&self, cancel: Option<&Cancellation>) -> Result<(), TransferError> {
        check_cancelled(cancel)?;
        // XFER-002: `make_directory` is exclusive and fails on a taken name.
        self.file.make_directory(gio_cancellable(cancel))?;
        Ok(())
    }

    fn copy_file(
        &self,
        target: &dyn Node,
        cancel: &Cancellation,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), TransferError> {
        cancel.check()?;
        let target_file = gio::File::for_uri(&target.uri());
        // OPS-047: `gvfsd-admin` never opens the source by its path.
        if into_admin::crosses_into_admin(&self.file, &target_file) {
            return into_admin::copy_into_admin(&self.file, &target_file, cancel, progress);
        }
        // OPS-021: a large local file is copied by the kernel in steps,
        // each reported, where GIO's copy would report only at the end.
        if let (Some(source), Some(target)) = (self.local_path(), local_path_of(&target_file)) {
            if local::copy_small(&source, &target, kernel_copy::STEP, cancel, progress)?.is_some() {
                return Ok(());
            }
            if kernel_copy::copy_in_steps(&source, &target, cancel, progress)? {
                // The attributes GIO's copy gives a copy, and, as there, a
                // destination that cannot store one is no error.
                let _ = self.file.copy_attributes(
                    &target_file,
                    gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
                    Some(cancel.cancellable()),
                );
                return cancel.check();
            }
        }
        if let ShareCopy::Copied(_) = share_copy::copy(self, &target_file, u64::MAX, cancel, progress)? {
            return Ok(());
        }
        let mut report = |current: i64, total: i64| progress(byte_count(current), byte_count(total));
        // XFER-002: without OVERWRITE the copy refuses an existing target,
        // which keeps the engine's "never overwrite" rule for staging and
        // uploads. XFER-017: a link is copied as a link.
        self.file.copy(
            &target_file,
            gio::FileCopyFlags::NOFOLLOW_SYMLINKS,
            Some(cancel.cancellable()),
            Some(&mut report),
        )?;
        Ok(())
    }

    fn inspect_and_copy(
        &self,
        target: &dyn Node,
        limit: u64,
        cancel: &Cancellation,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<Option<NodeInfo>, TransferError> {
        let target = gio::File::for_uri(&target.uri());
        if let (Some(source), Some(target_path)) = (self.local_path(), local_path_of(&target)) {
            return local::copy_small(&source, &target_path, limit, cancel, progress);
        }
        // Asking about a local file first costs nothing.
        if !self.file.has_uri_scheme("smb") {
            return Ok(None);
        }
        match share_copy::copy(self, &target, limit, cancel, progress)? {
            ShareCopy::Copied(info) => Ok(Some(info)),
            ShareCopy::Left => Ok(None),
        }
    }

    fn read_stream(&self, cancel: &Cancellation) -> Result<ReadStream, TransferError> {
        self.open_for_reading(cancel)
    }

    fn create_stream(&self, cancel: &Cancellation) -> Result<Box<dyn WriteStream>, TransferError> {
        self.create_for_writing(cancel)
    }

    fn read_stream_at(&self, offset: u64, cancel: &Cancellation) -> Result<ReadStream, TransferError> {
        self.open_for_reading_at(offset, cancel)
    }

    fn resumes_partial_files(&self) -> bool {
        self.local_path().is_some()
    }

    fn append_stream(
        &self,
        offset: u64,
        cancel: &Cancellation,
    ) -> Result<Box<dyn WriteStream>, TransferError> {
        self.reopen_for_appending(offset, cancel)
    }

    fn copy_metadata_to(&self, target: &dyn Node, cancel: &Cancellation) -> Result<bool, TransferError> {
        self.copy_metadata(target, cancel)
    }

    fn drop_cached_pages(&self, cancel: &Cancellation) -> Result<(), TransferError> {
        self.write_out_and_forget(cancel)
    }

    fn move_native(&self, target: &dyn Node, cancel: Option<&Cancellation>) -> Result<(), TransferError> {
        self.refuse_move_into_admin(target)?;
        self.move_item(target, cancel, move_item::Overwrite::Never)
    }

    fn publish(&self, target: &dyn Node, cancel: Option<&Cancellation>) -> Result<(), TransferError> {
        self.publish_item(target, cancel)
    }

    fn replace_native(&self, target: &dyn Node, cancel: Option<&Cancellation>) -> Result<(), TransferError> {
        self.refuse_move_into_admin(target)?;
        self.move_item(target, cancel, move_item::Overwrite::Replace)
    }

    fn delete(&self) -> Result<(), TransferError> {
        if self.local_path().is_some_and(|path| local::remove(&path)) {
            return Ok(());
        }
        self.file.delete(gio::Cancellable::NONE)?;
        Ok(())
    }

    fn trash(&self, cancel: &Cancellation) -> Result<(), TransferError> {
        self.trash_item(cancel)
    }

    fn can_trash(&self, cancel: Option<&Cancellation>) -> Result<bool, TransferError> {
        let queried = self.file.query_info(
            "access::can-trash",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio_cancellable(cancel),
        );
        match queried {
            Ok(info) => Ok(info.boolean("access::can-trash")),
            // A share unmounted in the background must reach the caller, so
            // it can mount and ask again instead of offering a permanent
            // delete for a location that has a Trash.
            Err(error) if error.matches(gio::IOErrorEnum::NotMounted) => Err(error.into()),
            Err(_) => Ok(false),
        }
    }

    fn delete_tree(&self, cancel: &Cancellation, guard: Option<&WriteGuard>) -> Result<(), TransferError> {
        self.delete_item_tree(None, None, cancel, guard)
    }

    fn delete_tree_of_kind(
        &self,
        kind: NodeKind,
        cancel: &Cancellation,
        guard: Option<&WriteGuard>,
    ) -> Result<(), TransferError> {
        self.delete_item_tree(Some(kind), None, cancel, guard)
    }

    fn delete_selected_tree(
        &self,
        selected: &NodeInfo,
        cancel: &Cancellation,
        guard: Option<&WriteGuard>,
    ) -> Result<(), TransferError> {
        self.delete_item_tree(Some(selected.kind), selected.identity, cancel, guard)
    }

    fn count_tree(&self, cancel: &Cancellation) -> Option<u64> {
        self.count_items_below(cancel)
    }

    fn delete_staging(&self, created: Option<ItemIdentity>) -> Result<(), TransferError> {
        // Remote staging can only be removed by path, as in the Python app.
        match self.local_path() {
            Some(path) => local_delete::delete_staging(&path, created),
            None => clean_staging(self),
        }
    }

    fn has_sibling_staging(&self) -> bool {
        self.is_mtp()
    }

    fn is_on_share(&self) -> bool {
        self.file.has_uri_scheme("smb")
    }

    fn native_copy_keeps_name(&self, target_folder: &dyn Node) -> bool {
        let target_uri = target_folder.uri();
        let target_is_mtp = gio::File::for_uri(&target_uri).has_uri_scheme("mtp");
        self.is_mtp() && target_is_mtp && same_authority(&self.uri(), &target_uri)
    }

    fn refresh_listing(&self, cancel: Option<&Cancellation>) -> Result<(), TransferError> {
        if self.is_mtp() {
            self.list_children(cancel)?;
        }
        Ok(())
    }

    fn flush(&self, published: &[ItemIdentity]) -> Result<(), TransferError> {
        // Only real local items: a GVfs FUSE path of a share or phone is
        // written through by its backend.
        let Some(path) = self.file.path().filter(|_| self.file.has_uri_scheme("file")) else {
            return Ok(());
        };
        flush_file_system(&path, published)
    }

    fn filesystem_id(&self, cancel: Option<&Cancellation>) -> Option<String> {
        let info = self.file.query_info(
            "id::filesystem",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio_cancellable(cancel),
        );
        info.ok()?.attribute_string("id::filesystem").map(String::from)
    }

    fn filesystem(&self, cancel: Option<&Cancellation>) -> Option<FilesystemInfo> {
        let filesystem = self
            .file
            .query_filesystem_info("filesystem::type,filesystem::free", gio_cancellable(cancel))
            .ok();
        let id = self.filesystem_id(cancel);
        let gio_kind = filesystem
            .as_ref()
            .and_then(|info| info.attribute_string("filesystem::type"));
        // XFER-028: GIO names every FUSE drive `fuse`; the mount table
        // tells an NTFS or exFAT USB stick apart.
        let mounts = match gio_kind.as_deref() {
            Some("fuse") => crate::search::read_mounts().unwrap_or_default(),
            _ => Vec::new(),
        };
        let kind = mounted_kind(gio_kind.as_deref(), self.file.path().as_deref(), &mounts);
        let free = filesystem
            .as_ref()
            .filter(|info| info.has_attribute("filesystem::free"))
            .map(|info| info.attribute_uint64("filesystem::free"));
        // Nothing reported when both queries failed.
        (filesystem.is_some() || id.is_some()).then_some(FilesystemInfo { kind, free, id })
    }
}

/// Writes out the file system that holds the item at `path`, which must be
/// one of `published` (by device and inode, recorded before the item was
/// published), with `syncfs(2)` through its folder: the item itself may be
/// a link, or a file its owner cannot read.
///
/// The folder is opened first and the item looked up through that open
/// folder, so what is written out is the file system the copy is on. A
/// USB stick pulled out between the copy and this flush may be unmounted
/// meanwhile (udisks unmounts a drive that went away), and its mount point
/// then leads onto the disk below, whose folder may hold an item of the
/// same name: flushing that disk would succeed and say nothing of the
/// copy, and the move would then remove the original. So unless the item
/// found is the one published, on the file system of the folder opened,
/// nothing is taken as written out and the move keeps its original. The
/// open folder holds its file system, even one unmounted lazily since, so
/// the flush reaches the drive the item was found on.
///
/// # Errors
///
/// The folder cannot be opened, the item in it is not one of `published`
/// or is on another file system, or the drive reports a write error.
fn flush_file_system(path: &std::path::Path, published: &[ItemIdentity]) -> Result<(), TransferError> {
    use rustix::fs::{AtFlags, Mode, OFlags};
    // "The device is not connected.": the item found is not the copy the
    // move published, or not on its drive.
    let not_the_copy = || TransferError::from(std::io::Error::from(rustix::io::Errno::NODEV));
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(not_the_copy());
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let opened = rustix::fs::open(folder, flags, Mode::empty()).map_err(std::io::Error::from)?;
    let held = rustix::fs::fstat(&opened).map_err(std::io::Error::from)?;
    // The copy must be there before the flush, and still after it: one
    // removed or replaced while it was written out was not written out.
    let is_still_the_copy = || -> Result<bool, TransferError> {
        let item =
            rustix::fs::statat(&opened, name, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
        let is_published = published
            .iter()
            .any(|identity| is_same_item(*identity, item.st_dev, item.st_ino));
        Ok(is_published && item.st_dev == held.st_dev)
    };
    if !is_still_the_copy()? {
        return Err(not_the_copy());
    }
    rustix::fs::syncfs(&opened).map_err(std::io::Error::from)?;
    if !is_still_the_copy()? {
        return Err(not_the_copy());
    }
    Ok(())
}

/// Whether `identity` is the item on device `device` with inode `inode`.
/// GIO reports a device number in 32 bits (`unix::device`), so only those
/// are compared when the identity came from it.
fn is_same_item(identity: ItemIdentity, device: u64, inode: u64) -> bool {
    let low = |device: u64| device & u64::from(u32::MAX);
    identity.inode == inode && (identity.device == device || identity.device == low(device))
}

/// True when both URIs name the same host or device, like comparing
/// `uri.split('/')[2]` in `v2.0.0:desktop/gio_backend.py`.
fn same_authority(first: &str, second: &str) -> bool {
    match (split_location(first), split_location(second)) {
        (Ok(first), Ok(second)) => first.authority == second.authority,
        _ => false,
    }
}

/// The path of `file` when it is a real local item ([`GioNode::local_path`]).
fn local_path_of(file: &gio::File) -> Option<PathBuf> {
    file.has_uri_scheme("file").then(|| file.path()).flatten()
}

/// A size or byte count from GIO. GIO never reports a negative one; a
/// broken backend's is shown as zero.
fn byte_count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// The GIO cancellable behind an optional cancellation, for GIO calls.
fn gio_cancellable(cancel: Option<&Cancellation>) -> Option<&gio::Cancellable> {
    cancel.map(Cancellation::cancellable)
}

#[cfg(test)]
mod flush_tests {
    use std::os::unix::fs::MetadataExt;

    use super::{flush_file_system, ItemIdentity};
    use crate::transfer::Node;

    /// Who the item at `path` is, as GIO reports it.
    fn identity_of(path: &std::path::Path) -> ItemIdentity {
        let node = super::GioNode::new(&crate::location::file_uri(path));
        node.info(None).expect("its info").identity.expect("an identity")
    }

    /// A copy is written out through the folder it is in while it is the
    /// item published there; one no longer there, or replaced by another
    /// item of the same name, as when its drive was unmounted and the
    /// folder's name leads onto the disk below that holds such an item, is
    /// refused, so a move by copying keeps its original.
    ///
    /// parity: XFER-013
    #[test]
    fn a_copy_is_written_out_only_while_its_folder_still_holds_it() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let copy = folder.path().join("Report.txt");
        std::fs::write(&copy, "fictional report").expect("the copy");
        let published = [identity_of(&copy)];
        let node = super::GioNode::new(&crate::location::file_uri(&copy));

        assert!(node.flush(&published).is_ok(), "the copy is written out");
        assert!(
            node.flush(&[]).is_err(),
            "an item not known to be published is not"
        );

        // Another item now has the copy's name: same folder, same disk.
        let other = folder.path().join("Other report.txt");
        std::fs::write(&other, "another fictional report").expect("another item");
        let first_inode = std::fs::metadata(&copy).expect("the copy").ino();
        std::fs::rename(&other, &copy).expect("the other item takes the name");
        assert_ne!(std::fs::metadata(&copy).expect("the item").ino(), first_inode);
        assert!(
            flush_file_system(&copy, &published).is_err(),
            "another item under the copy's name is not taken as written out"
        );

        std::fs::remove_file(&copy).expect("the item goes");
        assert!(
            flush_file_system(&copy, &published).is_err(),
            "a copy no longer in its folder is not taken as written out"
        );
    }
}
