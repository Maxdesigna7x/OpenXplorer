// SPDX-License-Identifier: AGPL-3.0-only
//! The name-conflict check before a paste or drop (OPS-026, OPS-027), as
//! Windows Explorer makes it.
//!
//! The Python app asked once about the top-level items whose names were
//! taken (`transferConflicts` in `dispatch` of `v2.0.0:desktop/winspace.py`).
//! Windows instead merges a folder into the folder of its name without
//! asking (Folder Options' "Hide folder merge conflicts" is on by
//! default) and asks only about the files with taken names, inside merged
//! folders too: "The destination has 3 files with the same names". So the
//! check looks inside each folder that meets a folder of its name, and
//! the plan it returns says where every item goes: free items into their
//! folder with the Skip policy, so a name that appears after the check is
//! still never overwritten, a copy into the item's own folder as `name -
//! Copy` without asking, and each conflict as the user answers it
//! ([`super::resolved_transfer`]). A file meeting a folder's name, or a
//! folder a file's, is a conflict, never a merge.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::context::{on_worker, unless_cancelled};
use super::error::OpsError;
use crate::gio_node::GioNode;
use crate::location::{normalise, parent_location, require_item_uri, same_location};
use crate::transfer::{Cancellation, Node, NodeKind, TransferMode, MAX_DEPTH, MAX_ITEMS};

/// Minimum number of incoming items in one folder before we list the
/// destination folder once into a set instead of probing `exists()` per item.
const LISTING_MIN_ITEMS: usize = 32;

/// What the File Conflict window shows of one side of a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ItemFacts {
    /// A folder rather than a file.
    pub is_folder: bool,
    /// A file's size in bytes.
    pub size: Option<u64>,
    /// Last modified, in seconds since the Unix epoch.
    pub modified: Option<u64>,
}

/// One incoming item whose name is taken in the folder it goes into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameConflict {
    /// The incoming item.
    pub incoming_uri: String,
    /// The item of that name already in the destination.
    pub existing_uri: String,
    /// The incoming item's type, size and date.
    pub incoming: ItemFacts,
    /// The existing item's.
    pub existing: ItemFacts,
}

impl NameConflict {
    /// True when both are files of the same size and modification time,
    /// the ones "Skip N files with the same date and size" skips.
    pub fn same_date_and_size(&self) -> bool {
        let (incoming, existing) = (self.incoming, self.existing);
        !incoming.is_folder
            && !existing.is_folder
            && incoming.size.is_some()
            && incoming.modified.is_some()
            && incoming.size == existing.size
            && incoming.modified == existing.modified
    }

    /// The name both items have, as the destination has it: a Recycle
    /// Bin item's own URI need not end in the name it is restored under.
    pub fn name(&self) -> String {
        GioNode::new(&self.existing_uri).display_name()
    }
}

/// How one item of the plan goes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannedKind {
    /// Its name is free: it goes in with Skip.
    Free,
    /// A copy into the folder it is in: `name - Copy`, without asking.
    OwnFolderCopy,
    /// Its name is taken: the conflict of this index decides.
    Conflict(usize),
}

/// One item of the plan and the folder it goes into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedItem {
    /// The item.
    pub uri: String,
    /// The folder it goes into: the destination, or a merged folder in it.
    pub destination_folder: String,
    /// How it goes in.
    pub kind: PlannedKind,
}

/// The plan of a copy or move and its conflicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictScan {
    /// Copy or move.
    pub mode: TransferMode,
    /// The folder the user chose.
    pub destination_folder: String,
    /// The items the user chose, in order.
    pub selection: Vec<String>,
    /// Every item that goes somewhere, in the order of the selection,
    /// each merged folder's contents by name in its place.
    pub items: Vec<PlannedItem>,
    /// The items whose names are taken, in the same order.
    pub conflicts: Vec<NameConflict>,
    /// The incoming folders merged into a folder of their name, the
    /// deepest first. A move removes each once it is empty.
    pub merged_folders: Vec<String>,
}

impl ConflictScan {
    /// The conflicts the user is asked about.
    pub fn has_conflicts(&self) -> bool {
        !self.conflicts.is_empty()
    }
}

/// The plan of copying or moving (`mode`) `uris` into the folder at
/// `destination_folder`, with every name conflict, inside merged folders
/// too. Hidden items and dangling links count: their names are taken too.
/// A destination reached through a symbolic link is the folder, and an
/// item already in it is in its own folder whatever address it came by.
///
/// # Errors
///
/// No items or more than [`MAX_ITEMS`], a share or device root among them,
/// a destination that is not a folder ("Open a destination folder before
/// pasting."), or the backend's failure. A cancelled check is always
/// [`OpsError::Cancelled`], never a shorter plan the interface would read
/// as "no conflicts" and start copying.
pub async fn scan_name_conflicts(
    mode: TransferMode,
    uris: &[String],
    destination_folder: &str,
    cancel: &Cancellation,
) -> Result<ConflictScan, OpsError> {
    let uris = uris.to_vec();
    let destination_folder = destination_folder.to_owned();
    let cancel = cancel.clone();
    on_worker(move || scan_blocking(mode, &uris, &destination_folder, &cancel)).await
}

/// [`scan_name_conflicts`] on the calling thread.
fn scan_blocking(
    mode: TransferMode,
    uris: &[String],
    destination_folder: &str,
    cancel: &Cancellation,
) -> Result<ConflictScan, OpsError> {
    if uris.is_empty() || uris.len() > MAX_ITEMS {
        return Err(OpsError::failed(crate::i18n::gettext(
            "Select between 1 and 100,000 items.",
        )));
    }
    let items = uris
        .iter()
        .map(|uri| require_item_uri(uri))
        .collect::<Result<Vec<String>, _>>()?;
    let destination = normalise(destination_folder)?;
    let folder = GioNode::new(&destination);
    let kind = unless_cancelled(cancel, || folder.info(Some(cancel)))??.kind;
    // Follows a link: a folder opened through a symbolic link is the
    // folder and takes pasted items like the folder itself, as a drop
    // onto it already did.
    let is_folder = match kind {
        NodeKind::Directory => true,
        NodeKind::Symlink => unless_cancelled(cancel, || folder.is_directory(Some(cancel)))??,
        NodeKind::File | NodeKind::Special => false,
    };
    // The folder's own local path, with every link resolved, so the items
    // already in it are recognised under any of its addresses.
    let destination_path = resolved_path(&folder);
    if !takes_items(is_folder, kind, destination_path.as_deref()) {
        return Err(OpsError::failed(crate::i18n::gettext(
            "Open a destination folder before pasting.",
        )));
    }
    let mut asked: HashMap<String, bool> = HashMap::new();
    let mut scan = ConflictScan {
        mode,
        destination_folder: destination.clone(),
        selection: items.clone(),
        items: Vec::new(),
        conflicts: Vec::new(),
        merged_folders: Vec::new(),
    };
    let top_names = if items.len() >= LISTING_MIN_ITEMS {
        list_existing_names(&folder, cancel)?
    } else {
        None
    };
    for uri in items {
        let own_folder = parent_location(&uri).is_some_and(|parent| {
            same_location(&parent, &destination)
                || is_folder_at(&parent, destination_path.as_deref(), &mut asked)
        });
        if own_folder {
            // A copy into the item's own folder is kept as "name - Copy";
            // a cut item moved into it stays where it is, without asking,
            // and asking would make it meet itself as a name conflict.
            if mode == TransferMode::Copy {
                scan.items.push(PlannedItem {
                    uri,
                    destination_folder: destination.clone(),
                    kind: PlannedKind::OwnFolderCopy,
                });
            }
            continue;
        }
        let source = GioNode::new(&uri);
        Scanner {
            scan: &mut scan,
            cancel,
        }
        .place(&source, &folder, 0, top_names.as_ref())?;
    }
    Ok(scan)
}

/// Child names already present in one destination folder, used to test name
/// conflicts in O(1) without calling `exists()` per incoming item.
///
/// `folded` holds lowercased names as a case-insensitive prefilter so
/// case-insensitive file systems (FAT/exFAT/NTFS/SMB) never get a false
/// negative: an exact hit is taken, a folded miss is definitely free, and a
/// case-only match falls back to `exists()`.
struct ExistingNames {
    exact: HashSet<OsString>,
    folded: HashSet<String>,
}

/// Lists `folder`'s direct child names into an [`ExistingNames`] set.
/// Returns `Ok(None)` if the folder cannot be listed so the caller falls back
/// to per-item `exists()` checks, while still propagating cancellation.
fn list_existing_names(folder: &GioNode, cancel: &Cancellation) -> Result<Option<ExistingNames>, OpsError> {
    if cancel.is_cancelled() {
        return Err(OpsError::Cancelled);
    }
    // Only use `std::fs::read_dir` on real local `file://` URIs so remote
    // GVfs FUSE mounts still go through GIO with cancellable support.
    if folder.uri().starts_with("file://") {
        if let Some(path) = folder.path() {
            let Ok(entries) = std::fs::read_dir(&path) else {
                return Ok(None);
            };
            let mut exact = HashSet::new();
            let mut folded = HashSet::new();
            for entry in entries {
                if cancel.is_cancelled() {
                    return Err(OpsError::Cancelled);
                }
                let Ok(entry) = entry else {
                    return Ok(None);
                };
                let name = entry.file_name();
                folded.insert(name.to_string_lossy().to_lowercase());
                exact.insert(name);
            }
            return Ok(Some(ExistingNames { exact, folded }));
        }
    }
    match unless_cancelled(cancel, || folder.children(Some(cancel))) {
        Ok(Ok(children)) => {
            let mut exact = HashSet::with_capacity(children.len());
            let mut folded = HashSet::with_capacity(children.len());
            for child in children {
                let name = child.name();
                folded.insert(name.to_string_lossy().to_lowercase());
                exact.insert(name);
            }
            Ok(Some(ExistingNames { exact, folded }))
        }
        Ok(Err(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// True when a paste may go into a destination that is a folder (`is_folder`,
/// asked following links) of `kind`, whose own local path, every link
/// resolved, is `path`. A link takes items only where its own path resolves:
/// an address that does not — a share's symbolic link, which no identity
/// check can compare — may be the item's own folder under another name, and
/// the merge planned into it would then remove it.
fn takes_items(is_folder: bool, kind: NodeKind, path: Option<&Path>) -> bool {
    is_folder && (kind != NodeKind::Symlink || path.is_some())
}

/// The local path of `node` with every link resolved. `None` for a location
/// without one (a share, a phone), which is only ever compared by address.
fn resolved_path(node: &GioNode) -> Option<PathBuf> {
    std::fs::canonicalize(node.path()?).ok()
}

/// True when the folder at `uri` is `path`, a local folder's own path with
/// every link resolved: a folder and its symbolic links are one folder.
/// `asked` keeps the answer of each folder, so a paste of many items from
/// one folder resolves that folder once.
fn is_folder_at(uri: &str, path: Option<&Path>, asked: &mut HashMap<String, bool>) -> bool {
    let Some(path) = path else {
        return false;
    };
    *asked
        .entry(uri.to_owned())
        .or_insert_with(|| resolved_path(&GioNode::new(uri)).as_deref() == Some(path))
}

/// Walks the incoming items and the folders they merge into.
struct Scanner<'a> {
    scan: &'a mut ConflictScan,
    cancel: &'a Cancellation,
}

impl Scanner<'_> {
    /// Plans `source` going into `folder`, at merge `depth`.
    fn place(
        &mut self,
        source: &GioNode,
        folder: &GioNode,
        depth: usize,
        existing_names: Option<&ExistingNames>,
    ) -> Result<(), OpsError> {
        let cancel = self.cancel;
        // OPS-027: a query the user cancelled answers "free", and "no
        // conflicts" starts the copy at once, so it must not count.
        if cancel.is_cancelled() {
            return Err(OpsError::Cancelled);
        }
        let name = source.name();
        let existing_if_taken = match existing_names {
            Some(names) if names.exact.contains(&name) => Some(GioNode::new(&folder.child(&name).uri())),
            Some(names) if !names.folded.contains(&name.to_string_lossy().to_lowercase()) => None,
            _ => {
                let candidate = GioNode::new(&folder.child(&name).uri());
                let taken = unless_cancelled(cancel, || candidate.exists(Some(cancel)))?;
                taken.then_some(candidate)
            }
        };
        let Some(existing) = existing_if_taken else {
            self.free(source, folder);
            return Ok(());
        };
        // An incoming item that is gone or cannot be read does not stop
        // the check: its name is still taken, so it stays a conflict,
        // with its own facts unknown and never merged, and is answered
        // like any other. Should it be back by its turn, the answer
        // applies; otherwise the copy or move asks about it alone
        // (OPS-047), while the other items are pasted.
        let incoming = match facts(source, cancel) {
            Ok(incoming) => incoming,
            Err(OpsError::NotFound(_) | OpsError::PermissionDenied(_)) => {
                let present = facts(&existing, cancel)?;
                self.conflict(source, folder, &existing, ItemFacts::default(), present);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let present = facts(&existing, cancel)?;
        // The folder copied into itself or a folder inside it is left to
        // the engine, which refuses it with its own message.
        let inside_itself = existing.uri() == source.uri() || is_inside(&existing.uri(), &source.uri());
        if incoming.is_folder && present.is_folder && depth < MAX_DEPTH && !inside_itself {
            let mut children = unless_cancelled(cancel, || source.children(Some(cancel)))??;
            children.sort_by_key(|child| child.display_name().to_lowercase());
            let child_names = if children.len() >= LISTING_MIN_ITEMS {
                list_existing_names(&existing, cancel)?
            } else {
                None
            };
            for child in children {
                self.place(
                    &GioNode::new(&child.uri()),
                    &existing,
                    depth + 1,
                    child_names.as_ref(),
                )?;
            }
            self.scan.merged_folders.push(source.uri());
            return Ok(());
        }
        if inside_itself {
            self.free(source, folder);
            return Ok(());
        }
        self.conflict(source, folder, &existing, incoming, present);
        Ok(())
    }

    /// Plans `source` going into `folder` as a conflict with `existing`,
    /// the item of its name there, with each side's facts.
    fn conflict(
        &mut self,
        source: &GioNode,
        folder: &GioNode,
        existing: &GioNode,
        incoming: ItemFacts,
        present: ItemFacts,
    ) {
        let index = self.scan.conflicts.len();
        self.scan.conflicts.push(NameConflict {
            incoming_uri: source.uri(),
            existing_uri: existing.uri(),
            incoming,
            existing: present,
        });
        self.scan.items.push(PlannedItem {
            uri: source.uri(),
            destination_folder: folder.uri(),
            kind: PlannedKind::Conflict(index),
        });
    }

    /// Plans `source` going into `folder` under its free name.
    fn free(&mut self, source: &GioNode, folder: &GioNode) {
        self.scan.items.push(PlannedItem {
            uri: source.uri(),
            destination_folder: folder.uri(),
            kind: PlannedKind::Free,
        });
    }
}

/// True when `uri` is inside the folder at `folder`.
fn is_inside(uri: &str, folder: &str) -> bool {
    let folder = folder.trim_end_matches('/');
    uri.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'))
}

/// The type, size and date of `node`, read without following a link.
pub(super) fn facts(node: &GioNode, cancel: &Cancellation) -> Result<ItemFacts, OpsError> {
    let info = unless_cancelled(cancel, || node.info(Some(cancel)))??;
    let is_folder = info.kind == NodeKind::Directory;
    let modified = info
        .modified
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs());
    Ok(ItemFacts {
        is_folder,
        size: (!is_folder).then_some(info.size),
        modified,
    })
}

#[cfg(test)]
mod tests {
    use gio::prelude::FileExt;

    use super::*;

    fn file(size: u64, modified: u64) -> ItemFacts {
        ItemFacts {
            is_folder: false,
            size: Some(size),
            modified: Some(modified),
        }
    }

    fn conflict(incoming: ItemFacts, existing: ItemFacts) -> NameConflict {
        NameConflict {
            incoming_uri: "file:///tmp/in/report.png".into(),
            existing_uri: "file:///tmp/out/report.png".into(),
            incoming,
            existing,
        }
    }

    /// A link is a destination only where its own path resolves, so the
    /// items already in it are recognised under any of its addresses.
    #[test]
    fn a_link_destination_needs_its_own_path() {
        let path = Path::new("/home/anna/Arcade");

        assert!(takes_items(true, NodeKind::Directory, None));
        assert!(takes_items(true, NodeKind::Symlink, Some(path)));
        assert!(!takes_items(true, NodeKind::Symlink, None));
        assert!(!takes_items(false, NodeKind::Directory, Some(path)));
    }

    /// parity: OPS-028
    #[test]
    fn only_two_files_alike_in_date_and_size_count_as_the_same() {
        let folder = ItemFacts {
            is_folder: true,
            size: None,
            modified: Some(5),
        };
        assert!(conflict(file(4, 5), file(4, 5)).same_date_and_size());
        assert!(!conflict(file(4, 5), file(4, 6)).same_date_and_size());
        assert!(!conflict(file(4, 5), file(3, 5)).same_date_and_size());
        assert!(!conflict(folder, folder).same_date_and_size());
        assert!(!conflict(ItemFacts::default(), ItemFacts::default()).same_date_and_size());
        assert_eq!(conflict(file(1, 1), file(1, 1)).name(), "report.png");
    }

    #[test]
    fn inside_means_below_the_folder_not_beside_it() {
        assert!(is_inside("file:///a/Photos/Photos", "file:///a/Photos"));
        assert!(!is_inside("file:///a/Photos 2", "file:///a/Photos"));
        assert!(!is_inside("file:///a/Photos", "file:///a/Photos"));
    }

    #[test]
    fn bulk_scan_lists_destination_once_and_preserves_order_and_merges() {
        let root = tempfile::tempdir().expect("tempdir");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(src.join("Album")).expect("src/Album");
        std::fs::create_dir_all(dst.join("Album")).expect("dst/Album");

        let mut uris = Vec::new();
        for i in 0..40 {
            let name = format!("file_{i:02}.txt");
            let src_file = src.join(&name);
            std::fs::write(&src_file, format!("in-{i}")).expect("write src");
            if i % 10 == 0 {
                std::fs::write(dst.join(&name), format!("old-{i}")).expect("write dst");
            }
            uris.push(gio::File::for_path(&src_file).uri().to_string());
        }
        std::fs::write(src.join("Album/nested.txt"), "new").expect("write nested src");
        std::fs::write(dst.join("Album/nested.txt"), "old").expect("write nested dst");
        uris.push(gio::File::for_path(src.join("Album")).uri().to_string());

        let dst_uri = gio::File::for_path(&dst).uri().to_string();
        let cancel = Cancellation::new();
        let scan = scan_blocking(TransferMode::Copy, &uris, &dst_uri, &cancel).expect("scan");

        // 4 top-level conflicts (0, 10, 20, 30) + 1 merged nested conflict
        assert_eq!(scan.conflicts.len(), 5);
        assert_eq!(
            scan.conflicts.iter().map(NameConflict::name).collect::<Vec<_>>(),
            vec![
                "file_00.txt",
                "file_10.txt",
                "file_20.txt",
                "file_30.txt",
                "nested.txt"
            ]
        );
        assert_eq!(scan.merged_folders.len(), 1);
        assert_eq!(scan.items.len(), 41);
        assert_eq!(scan.items[0].kind, PlannedKind::Conflict(0));
        assert_eq!(scan.items[1].kind, PlannedKind::Free);
        assert_eq!(scan.items[40].kind, PlannedKind::Conflict(4));
    }
}
