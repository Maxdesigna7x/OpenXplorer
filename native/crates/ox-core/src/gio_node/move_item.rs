// SPDX-License-Identifier: AGPL-3.0-only
//! Native moves and the MTP device rename rules.
//!
//! Ports `GioNode.move_native`, `GioNode.replace_native` and
//! `GioNode._rename_mtp` in `v2.0.0:desktop/gio_backend.py`.
//!
//! Rules enforced here:
//! - XFER-011: no move ever falls back to copy-then-delete
//!   (`NO_FALLBACK_FOR_MOVE`).
//! - A move without Replace never overwrites. A local item is renamed by
//!   the kernel, which refuses a taken name in the same step. One that may
//!   have `GVfs` metadata (Nautilus emblems, custom icons), which a plain
//!   rename leaves behind, is moved by GIO, which moves that too. GIO checks the target and then renames, which leaves
//!   a tiny window for another program to create the name in between; the
//!   Python app has the same window.
//! - XFER-007: publishing a local staged copy closes that window: the
//!   kernel's atomic no-replace rename refuses a taken name. A staged copy
//!   has no metadata to carry (GIO copies without `ALL_METADATA`), so
//!   nothing is lost.
//! - XFER-024: on MTP, a move within one folder is a rename
//!   (`set_display_name`, MTP `SetObjectPropValue`), and a move to another
//!   folder keeps the item's name (MTP `MoveObject`).
//! - XFER-026: on MTP, Replace is never done in one step, because `GVfs`
//!   deletes the existing item before it moves and cannot restore it.

use gio::prelude::*;
use rustix::fs::{renameat_with, RenameFlags, CWD};
use rustix::io::Errno;

use super::{gio_cancellable, local, local_path_of, GioNode};
use crate::transfer::{check_cancelled, verify_installation, Cancellation, Node, TransferError};

/// Whether a move may overwrite an existing item at the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Overwrite {
    /// The target name must be free.
    Never,
    /// The user explicitly chose Replace for this item.
    Replace,
}

/// XFER-011 and XFER-017: `MOVE_FLAGS` in `v2.0.0:desktop/gio_backend.py`. A move
/// never follows a link and never degrades to copy-then-delete.
const MOVE_FLAGS: gio::FileCopyFlags =
    gio::FileCopyFlags::NOFOLLOW_SYMLINKS.union(gio::FileCopyFlags::NO_FALLBACK_FOR_MOVE);

impl GioNode {
    /// Moves or renames this item to `target` natively.
    ///
    /// # Errors
    ///
    /// [`TransferError::Cancelled`] when `cancel` was cancelled, a refusal
    /// for a filesystem root or share, [`TransferError::ReplaceUnsupported`]
    /// when `overwrite` asks for a replacement the backend cannot make in
    /// one step, [`TransferError::NotSupported`] for a move the backend
    /// could only do by copying, and the backend's error otherwise.
    pub(super) fn move_item(
        &self,
        target: &dyn Node,
        cancel: Option<&Cancellation>,
        overwrite: Overwrite,
    ) -> Result<(), TransferError> {
        check_cancelled(cancel)?;
        self.require_item()?;
        let target_file = gio::File::for_uri(&target.uri());
        if overwrite == Overwrite::Never {
            let paths = self.local_path().zip(local_path_of(&target_file));
            if paths.is_some_and(|(source, target)| local::rename(&source, &target)) {
                return Ok(());
            }
        }
        if !self.is_mtp() {
            return self.move_with_gio(&target_file, cancel, overwrite);
        }
        // XFER-026: the engine replaces through reversible renames instead.
        if overwrite == Overwrite::Replace {
            return Err(TransferError::ReplaceUnsupported(crate::i18n::gettext(
                "This device cannot replace an item in one step.",
            )));
        }
        self.move_on_device(target, &target_file, cancel)
    }

    /// XFER-024: a move on a phone, where a rename and a move to another
    /// folder are different device calls and cannot be combined.
    fn move_on_device(
        &self,
        target: &dyn Node,
        target_file: &gio::File,
        cancel: Option<&Cancellation>,
    ) -> Result<(), TransferError> {
        if self.has_same_parent(target_file) {
            return self.rename_mtp(target, cancel);
        }
        // GVfs would report success and keep the old name.
        if self.name() != target.name() {
            return Err(TransferError::failed(crate::i18n::gettext(
                "This device can move an item to another folder or rename it, \
                 but not both in one step. Nothing was changed.",
            )));
        }
        self.move_with_gio(target_file, cancel, Overwrite::Never)
    }

    /// `g_file_move` with [`MOVE_FLAGS`], overwriting only for Replace.
    fn move_with_gio(
        &self,
        target_file: &gio::File,
        cancel: Option<&Cancellation>,
        overwrite: Overwrite,
    ) -> Result<(), TransferError> {
        let flags = match overwrite {
            Overwrite::Never => MOVE_FLAGS,
            Overwrite::Replace => MOVE_FLAGS | gio::FileCopyFlags::OVERWRITE,
        };
        self.file
            .move_(target_file, flags, gio_cancellable(cancel), None)
            .map_err(|error| move_error(error, overwrite))
    }

    /// Installs this completed staged copy under `target` without ever
    /// overwriting (see the module rules). Remote items, and local
    /// filesystems that lack no-replace renames (some network and FUSE
    /// filesystems), are published by the ordinary native move.
    ///
    /// # Errors
    ///
    /// [`TransferError::Exists`] when `target` is taken (nothing is
    /// overwritten), [`TransferError::NotSupported`] across filesystems,
    /// and every error of [`Self::move_item`].
    pub(super) fn publish_item(
        &self,
        target: &dyn Node,
        cancel: Option<&Cancellation>,
    ) -> Result<(), TransferError> {
        check_cancelled(cancel)?;
        let target_path = GioNode::new(&target.uri()).local_path();
        let (Some(staged_path), Some(target_path)) = (self.local_path(), target_path) else {
            if let Some(name) = self.share_rename(target) {
                self.require_item()?;
                self.file.set_display_name(&name, gio_cancellable(cancel))?;
                return Ok(());
            }
            return self.move_item(target, cancel, Overwrite::Never);
        };
        self.require_item()?;
        // XFER-007: the name check and the rename are one kernel step, so a
        // name another program created a moment ago is never replaced.
        match renameat_with(CWD, &staged_path, CWD, &target_path, RenameFlags::NOREPLACE) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST) => Err(name_taken(target)),
            Err(Errno::XDEV) => Err(native_move_unsupported()),
            // The filesystem does not know the flag: publish the way the
            // Python app always does, with GIO's check-then-rename.
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
                self.move_item(target, cancel, Overwrite::Never)
            }
            Err(errno) => Err(errno.into()),
        }
    }

    /// The new name when publishing under `target` renames an item within
    /// its folder on a share. `GVfs` renames it with the check its move
    /// makes, that the name is free right before it is taken, but without
    /// first asking about the item itself, which costs three round trips.
    fn share_rename(&self, target: &dyn Node) -> Option<String> {
        let target_file = gio::File::for_uri(&target.uri());
        let renames = self.file.has_uri_scheme("smb") && self.has_same_parent(&target_file);
        renames.then(|| target.name().into_string().ok()).flatten()
    }

    /// True when `target_file` is in this item's folder: an MTP rename
    /// rather than a move.
    fn has_same_parent(&self, target_file: &gio::File) -> bool {
        match (self.file.parent(), target_file.parent()) {
            (Some(source_parent), Some(target_parent)) => source_parent.equal(&target_parent),
            _ => false,
        }
    }

    /// A same-folder rename through MTP `SetObjectPropValue`. A taken name
    /// is refused before the device is asked; the device itself also
    /// refuses one (reported as a failure) and never replaces the other
    /// item.
    fn rename_mtp(&self, target: &dyn Node, cancel: Option<&Cancellation>) -> Result<(), TransferError> {
        check_cancelled(cancel)?;
        if target.exists(cancel) {
            return Err(name_taken(target));
        }
        // MTP object names are text; an item is never given a lossily
        // converted name.
        let target_name = target.name();
        let Some(new_name) = target_name.to_str() else {
            return Err(TransferError::failed(crate::i18n::gettext(
                "This device only accepts names that are valid UTF-8. Nothing was changed.",
            )));
        };
        match self.file.set_display_name(new_name, gio_cancellable(cancel)) {
            Ok(_) => Ok(()),
            Err(error) => self.settle_failed_rename(target, error),
        }
    }

    /// A device can finish a rename after the client stopped waiting for
    /// it (cancellation, timeout), so a reported failure is checked against
    /// what actually happened. Both folders are relisted, and success needs
    /// the definite absence of the old name: a disconnected device is never
    /// counted as success.
    fn settle_failed_rename(&self, target: &dyn Node, error: glib::Error) -> Result<(), TransferError> {
        if verify_installation(self, target).is_ok() {
            return Ok(());
        }
        let both_names_exist = self.info(None).is_ok() && target.info(None).is_ok();
        if both_names_exist {
            return Err(name_taken(target));
        }
        Err(error.into())
    }
}

/// The refusal of a move or publication onto a name that is taken.
fn name_taken(target: &dyn Node) -> TransferError {
    TransferError::Exists(crate::i18n::format_message(
        "An item named “{name}” already exists. Nothing was overwritten.",
        &[("name", &target.display_name())],
    ))
}

/// Maps a failed native move. With Replace, "cannot overwrite here" asks the
/// engine for its reversible replacement (XFER-010); without it, an
/// unsupported move (for example across filesystems) is refused with an
/// explanation and the source untouched (XFER-011). The engine then
/// finishes the move by copying if the user agrees, and reports this
/// refusal otherwise (XFER-013).
fn move_error(error: glib::Error, overwrite: Overwrite) -> TransferError {
    let code = error.kind::<gio::IOErrorEnum>();
    let unsupported = matches!(
        code,
        Some(gio::IOErrorEnum::NotSupported | gio::IOErrorEnum::WouldRecurse)
    );
    let exists = code == Some(gio::IOErrorEnum::Exists);
    if overwrite == Overwrite::Replace && (unsupported || exists) {
        return TransferError::ReplaceUnsupported(crate::i18n::gettext(
            "The backend does not support direct overwrite.",
        ));
    }
    if unsupported {
        return native_move_unsupported();
    }
    error.into()
}

/// The refusal of a move the backend can only do by copying, word for word
/// as `v2.0.0:desktop/gio_backend.py` reports it. The user sees it when they
/// declined to finish the move by copying, or nobody could be asked.
fn native_move_unsupported() -> TransferError {
    TransferError::NotSupported(crate::i18n::gettext(
        "A native move is not supported here. Cross-filesystem/cross-share moves are \
         deliberately disabled. Copy, verify, then trash the source separately.",
    ))
}
