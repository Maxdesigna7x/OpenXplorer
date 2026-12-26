// SPDX-License-Identifier: AGPL-3.0-only
//! Explicit Trash and permanent deletion, kept as separate operations.
//!
//! Ports `GioNode.trash` and `GioNode.delete_tree` in
//! `v2.0.0:desktop/gio_backend.py`.

use gio::prelude::*;

use super::host_trash::HostTrash;
use super::{desktop_metadata, local, local_delete, remote_delete, GioNode};
use crate::admin_delete;
use crate::integration::Sandbox;
use crate::transfer::{Cancellation, ItemIdentity, NodeKind, TransferError, WriteGuard};

impl GioNode {
    /// Moves the item to the Trash. XFER-014: never falls back to a
    /// permanent delete.
    ///
    /// # Errors
    ///
    /// [`TransferError::Cancelled`] when `cancel` was cancelled, a refusal
    /// for a filesystem root or share, [`TransferError::NotSupported`] with
    /// the Python app's explanation where there is no Trash, and the
    /// backend's error otherwise.
    ///
    /// A local item GIO could not trash is moved to the host's Trash
    /// directly ([`HostTrash`]) when:
    ///
    /// - the app runs inside Flatpak, where GIO trashes local items through
    ///   the Trash portal, which some releases refuse for ordinary files;
    /// - GIO failed because the name is too long. `GLib` names the item's
    ///   description `NAME.trashinfo` and writes it through a temporary
    ///   `NAME.trashinfo.XXXXXX`, so a name of more than 238 of the 255
    ///   bytes a file name may have cannot be trashed at all
    ///   (`ERROR_FILENAME_EXCED_RANGE`). Browsers save downloads with names
    ///   up to the limit. [`HostTrash`] shortens the name the item takes in
    ///   the Trash and keeps the full original path in its description, as
    ///   the Trash specification allows, so Restore still returns it under
    ///   its own name.
    pub(super) fn trash_item(&self, cancel: &Cancellation) -> Result<(), TransferError> {
        cancel.check()?;
        self.require_item()?;
        if self.trash_locally(cancel)? {
            return Ok(());
        }
        let Err(error) = self.file.trash(Some(cancel.cancellable())) else {
            return Ok(());
        };
        cancel.check()?;
        match self.local_path() {
            Some(path) if trashes_directly(&error, Sandbox::detect().is_flatpak()) => {
                HostTrash::of_user().trash(&path, cancel, no_trash_here)
            }
            _ => Err(trash_error(error)),
        }
    }

    /// Moves an item of this computer to the user's own Trash by the rules
    /// GIO follows ([`HostTrash`]), without its request to the metadata
    /// service for each item. Returns whether it is there now; if not, it
    /// was not touched and GIO does it. That is an item that may have
    /// metadata, one on another drive, and every item inside Flatpak.
    ///
    /// # Errors
    ///
    /// Only [`TransferError::Cancelled`].
    fn trash_locally(&self, cancel: &Cancellation) -> Result<bool, TransferError> {
        let Some(path) = self.local_path() else {
            return Ok(false);
        };
        if desktop_metadata::may_exist_for(path.file_name()) || Sandbox::detect().is_flatpak() {
            return Ok(false);
        }
        match HostTrash::of_user().trash_at_home(&path, cancel) {
            Ok(trashed) => Ok(trashed),
            Err(TransferError::Cancelled) => Err(TransferError::Cancelled),
            Err(_) => Ok(false),
        }
    }

    /// XFER-015: permanently deletes the item and everything inside it.
    /// Local items are deleted relative to pinned folder descriptors, and
    /// so is a whole folder under `admin://`, through the privileged
    /// helper of [`crate::admin_delete`]. Every other location, a single
    /// `admin://` file or link included, is deleted by path, as the Python
    /// app does. `kind` is what the caller found the item to be, as for
    /// [`Node::delete_tree_of_kind`](crate::transfer::Node::delete_tree_of_kind):
    /// anything but a folder is deleted without looking inside it.
    /// `selected` is the item's identity when the user's deletion started,
    /// if known; a whole `admin://` folder that is no longer that object
    /// is refused rather than deleted as root.
    ///
    /// # Errors
    ///
    /// A refusal for a filesystem root or share, a refusal from `guard`,
    /// [`TransferError::Cancelled`], and the first error that stopped the
    /// deletion; what was deleted before it stays deleted.
    pub(super) fn delete_item_tree(
        &self,
        kind: Option<NodeKind>,
        selected: Option<ItemIdentity>,
        cancel: &Cancellation,
        guard: Option<&WriteGuard>,
    ) -> Result<(), TransferError> {
        self.require_item()?;
        if let Some(path) = self.local_path() {
            return local_delete::delete_tree(&path, kind, cancel, guard);
        }
        match admin_delete::admin_item(&self.file, kind, cancel)? {
            Some(admin_delete::AdminItem::Folder(now)) => {
                let expected = admin_delete::bound_identity(selected, now)?;
                admin_delete::delete_tree(&self.file, expected, cancel, guard)
            }
            // Never a folder: deleted as the one item it is now.
            Some(admin_delete::AdminItem::Single(kind)) => {
                remote_delete::delete_tree(&self.file, Some(kind), cancel, guard)
            }
            None => remote_delete::delete_tree(&self.file, kind, cancel, guard),
        }
    }

    /// How many items a permanent delete of this folder removes below it,
    /// for the progress window (OPS-021): one listing per folder, links
    /// and other items never entered. `None` under `admin://`, whose
    /// helper deletes a folder whole without reporting its items, and when
    /// a listing fails or the user cancels, which the deletion then meets
    /// itself.
    pub(super) fn count_items_below(&self, cancel: &Cancellation) -> Option<u64> {
        if self.file.has_uri_scheme("admin") {
            return None;
        }
        if let Some(path) = self.local_path() {
            return local::count_below(&path, cancel, 0);
        }
        remote_delete::count_below(&self.file, cancel, 0).ok()
    }
}

/// Whether a local item GIO failed to trash with `error` goes to the
/// host's Trash directly: always inside Flatpak, and anywhere when its name
/// is too long for `GLib`'s description of it. A name of 239 to 245 bytes
/// leaves room for `NAME.trashinfo` but not for the temporary file `GLib`
/// writes it through, which fails in the file-error domain instead of the
/// I/O one.
fn trashes_directly(error: &glib::Error, is_flatpak: bool) -> bool {
    is_flatpak
        || error.matches(gio::IOErrorEnum::FilenameTooLong)
        || error.matches(glib::FileError::Nametoolong)
}

/// Maps a failed move to the Trash. A location without a Trash gets the
/// Python app's explanation, which says the item was kept.
fn trash_error(error: glib::Error) -> TransferError {
    if !error.matches(gio::IOErrorEnum::NotSupported) {
        return error.into();
    }
    no_trash_here()
}

/// The Python app's explanation for a location without a Trash, which
/// says the item was kept.
fn no_trash_here() -> TransferError {
    TransferError::NotSupported(crate::i18n::gettext(
        "Trash is not supported at this location. The original item was not \
         permanently deleted. Delete it permanently instead, or use the server’s \
         recycle-bin policy.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(code: gio::IOErrorEnum) -> glib::Error {
        glib::Error::new(code, "demo")
    }

    #[test]
    fn a_name_too_long_for_glib_goes_to_the_trash_directly_outside_flatpak_too() {
        assert!(trashes_directly(&error(gio::IOErrorEnum::FilenameTooLong), false));
        assert!(trashes_directly(&error(gio::IOErrorEnum::FilenameTooLong), true));
    }

    #[test]
    fn a_name_too_long_for_glibs_temporary_description_goes_to_the_trash_directly_too() {
        let error = glib::Error::new(glib::FileError::Nametoolong, "demo");
        assert!(trashes_directly(&error, false));
        let error = glib::Error::new(glib::FileError::Acces, "demo");
        assert!(!trashes_directly(&error, false));
    }

    #[test]
    fn other_failures_go_to_the_trash_directly_only_inside_flatpak() {
        assert!(trashes_directly(&error(gio::IOErrorEnum::PermissionDenied), true));
        assert!(!trashes_directly(
            &error(gio::IOErrorEnum::PermissionDenied),
            false
        ));
        assert!(!trashes_directly(&error(gio::IOErrorEnum::NotSupported), false));
    }
}
