// SPDX-License-Identifier: AGPL-3.0-only
//! Permanent deletion on remote GIO locations: SMB shares, phones (MTP) and
//! other `GVfs` backends. Local folders use the descriptor-pinned walk in
//! `local_delete` instead.
//!
//! Ports `GioNode._delete_recursive` in `v2.0.0:desktop/gio_backend.py`.
//!
//! Rules enforced here (XFER-015):
//! - Every item is inspected without following symbolic links. Only real
//!   folders are entered; links, shortcuts, mountables and special files
//!   are deleted as items, so a link's target is never touched.
//! - The write guard is asked about every item before it is removed, and
//!   the nesting limit applies, exactly as for local deletion.
//! - The first failure stops the deletion; items not yet reached stay in
//!   place. Folders are emptied first because remote backends only remove
//!   empty folders.
//!
//! Deletion is by path. `GVfs` offers no handle that pins a remote folder, so
//! a rename on the server during the deletion can redirect later steps.
//! This is an accepted limit shared with the Python app, Nautilus and
//! Dolphin (KIO); SMB servers also resolve their own symbolic links, which
//! every client then sees as folders.

use gio::prelude::*;

use super::query::{enumerate_kinds, node_kind};
use crate::transfer::{nesting_error, Cancellation, NodeKind, TransferError, WriteGuard, MAX_DEPTH};

/// Permanently deletes `file` and, for a folder, everything inside it.
/// `kind` is what the caller found `file` to be, without following links;
/// `None` asks the backend.
///
/// Every question is a round trip to the share, and `GVfs` runs one at a
/// time per SMB mount, so the walk asks only about folders: other items
/// keep the kind the caller or the folder listing reported and are
/// deleted at once. GIO never deletes a folder with items in it, so a
/// folder that has taken such an item's place since fails the deletion.
///
/// # Errors
///
/// The first failure, the guard's refusal, the nesting limit or
/// [`TransferError::Cancelled`]; items not yet reached stay in place.
pub(super) fn delete_tree(
    file: &gio::File,
    kind: Option<NodeKind>,
    cancel: &Cancellation,
    guard: Option<&WriteGuard>,
) -> Result<(), TransferError> {
    RemoteDeletion { cancel, guard }.delete(file, kind, 0)
}

/// How many items are inside `folder` at nesting `depth`, counting every
/// item of the folders below it. Only items the listing reports as real
/// folders are entered: links, and items whose kind the backend does not
/// report, count as one.
///
/// # Errors
///
/// The first listing that fails, the nesting limit or
/// [`TransferError::Cancelled`].
pub(super) fn count_below(
    folder: &gio::File,
    cancel: &Cancellation,
    depth: usize,
) -> Result<u64, TransferError> {
    cancel.check()?;
    if depth > MAX_DEPTH {
        return Err(nesting_error());
    }
    let mut count: u64 = 0;
    for (child, kind) in enumerate_kinds(folder, Some(cancel))? {
        count = count.saturating_add(1);
        if kind == Some(NodeKind::Directory) {
            count = count.saturating_add(count_below(&child, cancel, depth + 1)?);
        }
    }
    Ok(count)
}

/// One user-confirmed permanent deletion.
struct RemoteDeletion<'a> {
    cancel: &'a Cancellation,
    guard: Option<&'a WriteGuard>,
}

impl RemoteDeletion<'_> {
    /// Deletes `file` at nesting `depth`, children first. `kind` is what
    /// it was last seen to be, when known.
    fn delete(&self, file: &gio::File, kind: Option<NodeKind>, depth: usize) -> Result<(), TransferError> {
        self.cancel.check()?;
        if let Some(guard) = self.guard {
            guard(&file.uri())?;
            // The guard inspects the location and can take a while: stop
            // before touching the item if the user cancelled meanwhile.
            self.cancel.check()?;
        }
        if depth > MAX_DEPTH {
            return Err(nesting_error());
        }
        let kind = match kind {
            Some(kind) if kind != NodeKind::Directory => kind,
            // A folder is asked about again after the guard: a link that
            // took its place since it was listed is deleted as a link.
            _ => self.kind(file)?,
        };
        // Only a real folder is entered: a link is deleted as a link.
        if kind == NodeKind::Directory {
            for (child, child_kind) in enumerate_kinds(file, Some(self.cancel))? {
                self.delete(&child, child_kind, depth + 1)?;
            }
        }
        self.cancel.check()?;
        file.delete(Some(self.cancel.cancellable()))?;
        Ok(())
    }

    /// What `file` is, never what a link to it points at.
    fn kind(&self, file: &gio::File) -> Result<NodeKind, TransferError> {
        let info = file.query_info(
            "standard::type",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            Some(self.cancel.cancellable()),
        )?;
        Ok(node_kind(info.file_type()))
    }
}

#[cfg(test)]
mod tests {
    //! The deletion runs here on `file://` trees, which exercise the same
    //! GIO calls a remote backend receives. SMB and phone runs are part of
    //! the manual validation in `native/VALIDATION.md`.

    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use super::*;
    use crate::test_support::temporary_folder;

    /// Deletes the local tree at `path` through the remote deletion walk.
    fn delete(path: &Path, cancel: &Cancellation, guard: Option<&WriteGuard>) -> Result<(), TransferError> {
        delete_tree(&gio::File::for_path(path), None, cancel, guard)
    }

    /// Ported from `_delete_recursive` in `v2.0.0:desktop/gio_backend.py`: hidden items
    /// and empty folders go too. GIO removes only empty folders, so a tree
    /// that is gone was emptied children first.
    ///
    /// parity: XFER-015
    #[test]
    fn nested_folders_hidden_items_and_empty_folders_are_all_deleted() {
        let root = temporary_folder();
        let selected = root.path().join("selected");
        fs::create_dir_all(selected.join("nested/empty")).expect("create the tree");
        fs::write(selected.join("nested/data"), b"delete me").expect("write");
        fs::write(selected.join(".hidden"), b"delete me too").expect("write");

        let result = delete(&selected, &Cancellation::new(), None);

        assert_eq!(result, Ok(()));
        assert!(!selected.exists());
    }

    /// parity: XFER-015, XFER-017
    #[test]
    fn a_link_to_a_folder_is_removed_without_touching_its_target() {
        let root = temporary_folder();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).expect("create the target");
        fs::write(outside.join("kept"), b"kept").expect("write");
        let selected = root.path().join("selected");
        fs::create_dir(&selected).expect("create the selected folder");
        symlink(&outside, selected.join("link")).expect("create the link");

        let result = delete(&selected, &Cancellation::new(), None);

        assert_eq!(result, Ok(()));
        assert!(!selected.exists());
        assert_eq!(fs::read(outside.join("kept")).expect("read"), b"kept");
    }

    /// A folder is asked about again before it is entered, so a link that
    /// took the place of a listed folder is removed as a link.
    ///
    /// parity: XFER-015, XFER-017
    #[test]
    fn a_link_in_place_of_a_folder_seen_earlier_is_removed_as_a_link() {
        let root = temporary_folder();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).expect("create the target");
        fs::write(outside.join("kept"), b"kept").expect("write");
        let link = root.path().join("was-a-folder");
        symlink(&outside, &link).expect("create the link");

        let result = delete_tree(
            &gio::File::for_path(&link),
            Some(NodeKind::Directory),
            &Cancellation::new(),
            None,
        );

        assert_eq!(result, Ok(()));
        assert!(fs::symlink_metadata(&link).is_err());
        assert_eq!(fs::read(outside.join("kept")).expect("read"), b"kept");
    }

    /// An item last seen as a file is deleted without a further question,
    /// and GIO never deletes a folder with items in it, so a folder that
    /// took its place is not emptied.
    ///
    /// parity: XFER-015, XFER-020
    #[test]
    fn a_folder_in_place_of_a_file_seen_earlier_is_not_emptied() {
        let root = temporary_folder();
        let folder = root.path().join("was-a-file");
        fs::create_dir(&folder).expect("create the folder");
        fs::write(folder.join("kept"), b"kept").expect("write");

        let result = delete_tree(
            &gio::File::for_path(&folder),
            Some(NodeKind::File),
            &Cancellation::new(),
            None,
        );

        assert!(result.is_err());
        assert_eq!(fs::read(folder.join("kept")).expect("read"), b"kept");
    }

    /// parity: XFER-015, XFER-020
    #[test]
    fn a_protected_descendant_stops_the_deletion_before_it_is_removed() {
        let root = temporary_folder();
        let selected = root.path().join("selected");
        let protected = selected.join("sub/.snapshot");
        fs::create_dir_all(&protected).expect("create the tree");
        fs::write(protected.join("version"), b"backup").expect("write");
        let guard = |uri: &str| {
            if uri.contains(".snapshot") {
                Err(TransferError::failed("Protected snapshot."))
            } else {
                Ok(())
            }
        };

        let result = delete(&selected, &Cancellation::new(), Some(&guard));

        assert_eq!(result, Err(TransferError::failed("Protected snapshot.")));
        assert_eq!(fs::read(protected.join("version")).expect("read"), b"backup");
    }

    /// The walk by path can be redirected: a folder it has already
    /// inspected and swapped for a symbolic link before the walk reaches
    /// the items inside it sends the next step through that link, and the
    /// item deleted is the link target’s, not the one that was there.
    ///
    /// This is the limit the module header describes. It is accepted for a
    /// remote backend, which resolves its own paths on the server, and it
    /// is why `admin://` folders are not deleted this way:
    /// `admin_delete::tests::a_folder_swapped_for_a_link_during_the_walk_is_not_followed`
    /// is the same race against the walk that replaced it.
    ///
    /// parity: XFER-015
    #[test]
    fn a_folder_swapped_for_a_link_during_the_walk_is_followed() {
        let root = temporary_folder();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).expect("create the tree outside");
        fs::write(outside.join("bait"), b"not yours").expect("write its item");
        let selected = root.path().join("selected");
        let inner = selected.join("inner");
        fs::create_dir_all(&inner).expect("create the selected tree");
        fs::write(inner.join("bait"), b"mine").expect("write its item");
        let (swapped, target) = (inner.clone(), outside.clone());
        let swap = move |uri: &str| {
            if uri.ends_with("/inner/bait") {
                fs::remove_dir_all(&swapped).expect("the folder is removed");
                symlink(&target, &swapped).expect("the link replaces it");
            }
            Ok(())
        };

        let result = delete(&selected, &Cancellation::new(), Some(&swap));

        assert_eq!(result, Ok(()));
        assert!(
            !outside.join("bait").exists(),
            "the walk by path no longer follows the swap; the comparison with \
             admin_delete needs rewriting"
        );
    }

    /// parity: XFER-015
    #[test]
    fn nesting_deeper_than_the_limit_is_refused() {
        let root = temporary_folder();
        let selected = root.path().join("selected");
        let deepest = (0..=MAX_DEPTH).fold(selected.clone(), |path, _| path.join("d"));
        fs::create_dir_all(&deepest).expect("create the deep tree");

        let result = delete(&selected, &Cancellation::new(), None);

        assert_eq!(result, Err(nesting_error()));
        assert!(deepest.exists());
    }

    /// parity: XFER-015
    #[test]
    fn cancellation_stops_the_deletion_and_keeps_the_rest() {
        let root = temporary_folder();
        let selected = root.path().join("selected");
        fs::create_dir(&selected).expect("create the selected folder");
        fs::write(selected.join("data"), b"kept").expect("write");
        let cancel = Cancellation::new();
        let requested = cancel.clone();
        let cancelling_guard = move |_uri: &str| {
            requested.cancel();
            Ok(())
        };

        let result = delete(&selected, &cancel, Some(&cancelling_guard));

        assert_eq!(result, Err(TransferError::Cancelled));
        assert_eq!(fs::read(selected.join("data")).expect("read"), b"kept");
    }
}
