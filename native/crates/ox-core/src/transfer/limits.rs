// SPDX-License-Identifier: AGPL-3.0-only
//! What the destination's file system can hold (XFER-028): its free space,
//! the FAT file size limit, and whether it stores names with the
//! characters Windows file systems forbid and symbolic links.
//!
//! Beyond the Python app, which showed only the raw GIO error of the item
//! that failed. Follows KIO's `CopyJob` (`ERR_DISK_FULL` after the stat
//! phase, `ERR_FILE_TOO_LARGE_FOR_FAT32`, `handleMsdosFsQuirks`). The
//! questions about names and links are in `unstorable`.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use super::cancellation::Cancellation;
use super::error::TransferError;
use super::guard::MAX_DEPTH;
use super::names::child_node;
use super::node::{Node, NodeFactory, NodeKind};
use super::share_listing::{FreeNames, ListedFiles};
use super::types::{ConflictPolicy, TransferMode};
use super::unstorable::UnstorableReason;
use crate::format::pretty_bytes;
use crate::location::{ends_like_windows_drops, is_reserved_device_name, split_location};

/// The largest file FAT can store: 4 GiB less one byte.
pub const FAT_MAX_FILE_SIZE: u64 = 4 * 1024 * 1024 * 1024 - 1;

/// The printable characters FAT, exFAT and NTFS forbid in names.
const FORBIDDEN_CHARACTERS: &[u8] = b"\"*:<>?\\|";

/// The file system a folder is on, as far as transfers need it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilesystemInfo {
    /// GIO's `filesystem::type`, for example `ext4`, `msdos` or `exfat`.
    pub kind: Option<String>,
    /// The free bytes.
    pub free: Option<u64>,
    /// GIO's `id::filesystem`: two items with the same id are on one file
    /// system, so moving between them is a rename.
    pub id: Option<String>,
}

/// What a destination file system cannot store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StorageRules {
    /// The largest file it stores, when it has a limit (FAT).
    pub(crate) max_file_size: Option<u64>,
    /// True when it forbids [`FORBIDDEN_CHARACTERS`] and control
    /// characters in names (FAT, exFAT, NTFS).
    pub(crate) restricts_names: bool,
    /// False when it cannot store symbolic links (FAT, exFAT).
    pub(crate) stores_links: bool,
}

impl Default for StorageRules {
    /// A file system that stores everything, such as ext4 or Btrfs.
    fn default() -> Self {
        Self {
            max_file_size: None,
            restricts_names: false,
            stores_links: true,
        }
    }
}

/// True when the file system GIO names `kind` can hold symbolic links:
/// not FAT or exFAT ([`StorageRules`]), and not a kernel mount of an SMB
/// share, which makes them only with server extensions or mount options a
/// file manager cannot see.
pub fn stores_symbolic_links(kind: Option<&str>) -> bool {
    let is_smb_mount = kind.is_some_and(|kind| {
        matches!(
            kind.to_ascii_lowercase().as_str(),
            "cifs" | "smb3" | "smbfs" | "smb2"
        )
    });
    StorageRules::of(kind).stores_links && !is_smb_mount
}

/// The type of the file system that holds `path`, for its storage rules:
/// GIO's `filesystem::type` (`gio_kind`), except that GIO names every FUSE
/// file system `fuse` from the kernel's magic number. For those the mount
/// table in `mounts` tells a disk apart: `fuseblk` (NTFS through ntfs-3g
/// or exFAT through exfat-fuse, on a device) and the FUSE subtypes of
/// Windows' file systems (`fuse.exfat`, `fuse.ntfs-3g`, `fuse.fusefat`).
pub(crate) fn mounted_kind(
    gio_kind: Option<&str>,
    path: Option<&Path>,
    mounts: &[crate::search::Mount],
) -> Option<String> {
    let (Some("fuse"), Some(path)) = (gio_kind, path) else {
        return gio_kind.map(String::from);
    };
    let mount_type = crate::search::mount_holding(path, mounts).map(|mount| mount.filesystem_type.as_str());
    let subtype = mount_type
        .and_then(|kind| kind.split_once('.'))
        .map(|(_, subtype)| subtype);
    let kind = match (mount_type, subtype) {
        (Some("fuseblk"), None) => "fuseblk",
        (_, Some("ntfs" | "ntfs-3g" | "ntfs3")) => "ntfs",
        (_, Some("exfat" | "exfat-fuse")) => "exfat",
        (_, Some("fusefat" | "vfat" | "msdos")) => "vfat",
        _ => "fuse",
    };
    Some(kind.to_owned())
}

impl StorageRules {
    /// The rules of the file system GIO names `kind`. `fuseblk` is any
    /// FUSE block file system: NTFS through ntfs-3g in practice, which
    /// stores links, but also exFAT through exfat-fuse, whose links are
    /// then not detected. GIO does not report the FUSE subtype. Items
    /// already on the destination's file system are never asked about
    /// (`Unstorable::start_item`).
    pub(crate) fn of(kind: Option<&str>) -> Self {
        let kind = kind.map(str::to_ascii_lowercase);
        match kind.as_deref() {
            Some("msdos" | "vfat" | "fat" | "fat32") => Self {
                max_file_size: Some(FAT_MAX_FILE_SIZE),
                restricts_names: true,
                stores_links: false,
            },
            Some("exfat") => Self {
                max_file_size: None,
                restricts_names: true,
                stores_links: false,
            },
            Some("ntfs" | "ntfs3" | "fuseblk") => Self {
                restricts_names: true,
                ..Self::default()
            },
            _ => Self::default(),
        }
    }

    /// The refusal of the file `name` of `size` bytes, when it is too large
    /// to be stored here.
    pub(crate) fn check_file_size(&self, name: &str, size: u64) -> Result<(), TransferError> {
        match self.max_file_size {
            Some(limit) if size > limit => Err(TransferError::failed(crate::i18n::format_message(
                "{name} is too large for the destination file system, which only supports files up to 4 GiB.",
                &[("name", name)],
            ))),
            _ => Ok(()),
        }
    }

    /// Why `name` cannot be stored here as it is, if it cannot: it has a
    /// character the file system forbids, or Windows cannot use it (a
    /// device name such as `CON` or `nul.txt`, or a dot or space at its
    /// end). FAT, exFAT and NTFS are Windows' own file systems, and a name
    /// Windows cannot open there is as good as lost to it.
    pub(crate) fn name_problem(&self, name: &OsStr) -> Option<UnstorableReason> {
        if !self.restricts_names {
            return None;
        }
        if name.as_bytes().iter().copied().any(is_forbidden) {
            return Some(UnstorableReason::InvalidCharacters);
        }
        let text = name.to_string_lossy();
        (is_reserved_device_name(&text) || ends_like_windows_drops(&text))
            .then_some(UnstorableReason::WindowsName)
    }

    /// True when `name` cannot be stored here as it is.
    #[cfg(test)]
    pub(crate) fn forbids_name(&self, name: &OsStr) -> bool {
        self.name_problem(name).is_some()
    }
}

/// True for a byte FAT, exFAT and NTFS forbid in names. Every such byte is
/// ASCII, so it never splits a UTF-8 character.
fn is_forbidden(byte: u8) -> bool {
    byte < 0x20 || byte == 0x7f || FORBIDDEN_CHARACTERS.contains(&byte)
}

/// `name` made storable on FAT, exFAT and NTFS: every forbidden
/// character becomes `_`, so does every dot or space at its end, and a
/// Windows device name gets `_` in front (`nul.txt` becomes `_nul.txt`).
pub fn storable_name(name: &OsStr) -> OsString {
    let mut bytes: Vec<u8> = name
        .as_bytes()
        .iter()
        .map(|&byte| if is_forbidden(byte) { b'_' } else { byte })
        .collect();
    let kept = bytes
        .iter()
        .rposition(|byte| !matches!(byte, b'.' | b' '))
        .map_or(0, |last| last + 1);
    bytes[kept..].fill(b'_');
    if is_reserved_device_name(&String::from_utf8_lossy(&bytes)) {
        bytes.insert(0, b'_');
    }
    OsString::from_vec(bytes)
}

/// A copy or move of some items into one folder, as the free-space check
/// sees it.
pub(crate) struct Incoming<'a> {
    /// Copy or move.
    pub(crate) mode: TransferMode,
    /// What happens to taken names.
    pub(crate) policy: ConflictPolicy,
    /// The folder the items go into.
    pub(crate) folder: &'a dyn Node,
    /// Its file system.
    pub(crate) filesystem: &'a FilesystemInfo,
    /// The names a listing of the folder found free.
    pub(crate) free_names: &'a FreeNames,
}

impl Incoming<'_> {
    /// Finds, before anything is written, whether the items that will be
    /// written fit in the destination's free space. Items a move
    /// only renames, and items Skip will leave alone, need no space. An
    /// item that cannot be measured counts as empty: its copy reports the
    /// problem. `on_folder` is called before each folder is listed, so the
    /// caller can show that a long walk is under way. When they fit, returns
    /// what the run writes, when the destination's free space is known and
    /// so the items were measured.
    ///
    /// # Errors
    ///
    /// [`TransferError::Cancelled`], or a failure to measure an item.
    pub(crate) fn check_free_space(
        &self,
        factory: &NodeFactory,
        uris: &[&str],
        cancel: &Cancellation,
        on_folder: &mut dyn FnMut(),
    ) -> Result<FreeSpace, TransferError> {
        let Some(free) = self.filesystem.free else {
            return Ok(FreeSpace::Fits(None));
        };
        let mut needed = 0_u64;
        let mut files = 0_u64;
        let sources: Vec<Box<dyn Node>> = uris.iter().filter_map(|uri| factory(uri).ok()).collect();
        // A move within one file system measures nothing.
        let listed = if self.mode == TransferMode::Copy {
            ListedFiles::of(sources.iter().map(AsRef::as_ref), cancel)
        } else {
            ListedFiles::default()
        };
        let mut shares = HashMap::new();
        for source in &sources {
            if !self.writes(source.as_ref(), &mut shares, cancel) {
                continue;
            }
            let tree = match listed.size(source.as_ref()) {
                Some(bytes) => TreeTotals { bytes, files: 1 },
                None => measure(source.as_ref(), cancel, on_folder)?,
            };
            needed = needed.saturating_add(tree.bytes);
            files = files.saturating_add(tree.files);
        }
        // Every item is counted, so the question can say how much the run
        // needs, as Windows does.
        if needed > free {
            return Ok(FreeSpace::Short(Shortfall { needed, free }));
        }
        Ok(FreeSpace::Fits(Some(TreeTotals { bytes: needed, files })))
    }

    /// True when the run will write `source`'s bytes into the folder. A
    /// move counts only when both file systems are known to differ: one
    /// that turns out to need a copy still stops at a full disk, item by
    /// item, without publishing anything partial. `shares` keeps the file
    /// system of each share: its mount's, whichever item is asked.
    fn writes(
        &self,
        source: &dyn Node,
        shares: &mut HashMap<String, Option<String>>,
        cancel: &Cancellation,
    ) -> bool {
        let written = match share_of(source).filter(|_| self.mode == TransferMode::Move) {
            Some(share) => {
                let id = shares
                    .entry(share)
                    .or_insert_with(|| source.filesystem_id(Some(cancel)));
                differ(id.as_ref(), self.filesystem)
            }
            None => writes_bytes(self.mode, source, self.filesystem, cancel),
        };
        if !written {
            return false;
        }
        // Checked under the source's own name. A name the destination
        // forbids is never taken there, so an item that will be renamed
        // always counts: the check is conservative.
        if self.policy == ConflictPolicy::Skip && !self.free_names.is_free(&source.name()) {
            let is_taken = child_node(self.folder, source.name())
                .is_ok_and(|destination| destination.exists(Some(cancel)));
            return !is_taken;
        }
        true
    }
}

/// True when copying or moving (`mode`) `source` into a folder on the
/// file system `destination` writes its bytes: always for a copy; for a
/// move only when both file systems are known to differ, as a move
/// within one renames.
fn writes_bytes(
    mode: TransferMode,
    source: &dyn Node,
    destination: &FilesystemInfo,
    cancel: &Cancellation,
) -> bool {
    if mode != TransferMode::Move {
        return true;
    }
    differ(source.filesystem_id(Some(cancel)).as_ref(), destination)
}

/// True when the file system `source_id` and `destination` are both known
/// and not the same.
fn differ(source_id: Option<&String>, destination: &FilesystemInfo) -> bool {
    matches!(
        (source_id, &destination.id),
        (Some(source_id), Some(destination_id)) if source_id != destination_id
    )
}

/// The server and share of an item on a share, as its address spells them.
fn share_of(item: &dyn Node) -> Option<String> {
    if !item.is_on_share() {
        return None;
    }
    let parts = split_location(&item.uri()).ok()?;
    let share = parts.path.trim_start_matches('/').split('/').next()?;
    Some(format!("{}/{share}", parts.authority))
}

/// What the free-space check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FreeSpace {
    /// The items fit, with what was measured of them when the free space
    /// is known.
    Fits(Option<TreeTotals>),
    /// They do not.
    Short(Shortfall),
}

/// Items that do not fit in the destination's free space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shortfall {
    /// The bytes the items need.
    pub(crate) needed: u64,
    /// The bytes free there.
    pub(crate) free: u64,
}

impl Shortfall {
    /// The error that refuses the run, for the folder called
    /// `destination`: "Not enough free space on …".
    pub(crate) fn error(self, destination: &str) -> TransferError {
        TransferError::NoSpace(crate::i18n::format_message(
            "Not enough free space on {destination}: {needed} needed, {free} free.",
            &[
                ("destination", destination),
                ("needed", &pretty_bytes(self.needed)),
                ("free", &pretty_bytes(self.free)),
            ],
        ))
    }
}

/// The same free-space rule for a payload the app already holds, rather
/// than for items it was asked to copy: the refusal of writing `needed`
/// bytes into `folder`, or `None` when they fit or its free space is
/// unknown (XFER-028).
///
/// Pasting a picture from the clipboard writes bytes measured before the
/// first one is written, so nothing has to be walked as a copy's tree is.
/// `cancel` stops the query of a share that does not answer, so pressing
/// Cancel ends the paste instead of waiting for the backend.
pub(crate) fn payload_refusal(
    folder: &dyn Node,
    needed: u64,
    cancel: Option<&Cancellation>,
) -> Option<TransferError> {
    let free = folder.filesystem(cancel)?.free?;
    (needed > free).then(|| Shortfall { needed, free }.error(&folder.display_name()))
}

/// What the free-space check measured of the items a run writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TreeTotals {
    /// The bytes of their files.
    pub(crate) bytes: u64,
    /// How many files they hold, for the items remaining (OPS-021).
    pub(crate) files: u64,
}

impl TreeTotals {
    /// These totals and `other`'s together.
    pub(crate) fn plus(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_add(other.bytes),
            files: self.files.saturating_add(other.files),
        }
    }
}

/// [`tree_size`] of the item `node`, walked by path where it is local.
fn measure(
    node: &dyn Node,
    cancel: &Cancellation,
    on_folder: &mut dyn FnMut(),
) -> Result<TreeTotals, TransferError> {
    match node.walks_by_path() {
        Some(path) => crate::gio_node::measure_tree(&path, cancel, on_folder),
        None => tree_size(node, None, cancel, 0, on_folder),
    }
}

/// The bytes and the number of the files in `node`'s tree, links not
/// followed. `on_folder` is called before each folder is listed.
fn tree_size(
    node: &dyn Node,
    listed: Option<(NodeKind, u64)>,
    cancel: &Cancellation,
    depth: usize,
    on_folder: &mut dyn FnMut(),
) -> Result<TreeTotals, TransferError> {
    cancel.check()?;
    let Some((kind, size)) =
        listed.or_else(|| node.info(Some(cancel)).ok().map(|info| (info.kind, info.size)))
    else {
        cancel.check()?;
        return Ok(TreeTotals::default());
    };
    match kind {
        NodeKind::File => Ok(TreeTotals {
            bytes: size,
            files: 1,
        }),
        NodeKind::Directory if depth < MAX_DEPTH => {
            on_folder();
            let Ok(children) = node.planning_children(cancel) else {
                cancel.check()?;
                return Ok(TreeTotals::default());
            };
            let mut total = TreeTotals::default();
            for child in children {
                total = total.plus(tree_size(
                    child.node.as_ref(),
                    child.facts,
                    cancel,
                    depth + 1,
                    on_folder,
                )?);
            }
            Ok(total)
        }
        _ => Ok(TreeTotals::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// parity: XFER-028
    #[test]
    fn windows_file_systems_restrict_names_and_fat_restricts_sizes_and_links() {
        let fat = StorageRules::of(Some("msdos"));
        let exfat = StorageRules::of(Some("exfat"));
        let ntfs = StorageRules::of(Some("fuseblk"));
        let ext4 = StorageRules::of(Some("ext4"));

        assert!(fat.forbids_name(OsStr::new("a:b.txt")) && exfat.forbids_name(OsStr::new("why?")));
        assert!(ntfs.forbids_name(OsStr::new("tab\there")));
        assert!(!fat.forbids_name(OsStr::new("Holiday (2026).jpg")));
        assert!(!ext4.forbids_name(OsStr::new("a:b.txt")));
        assert!(!fat.stores_links && !exfat.stores_links && ntfs.stores_links && ext4.stores_links);
        assert!(stores_symbolic_links(Some("ext4")) && stores_symbolic_links(None));
        assert!(!stores_symbolic_links(Some("vfat")) && !stores_symbolic_links(Some("CIFS")));
        assert!(fat.check_file_size("big.iso", FAT_MAX_FILE_SIZE).is_ok());
        let refused = fat.check_file_size("big.iso", FAT_MAX_FILE_SIZE + 1).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "big.iso is too large for the destination file system, which only supports files up to 4 GiB."
        );
        assert!(exfat.check_file_size("big.iso", u64::MAX).is_ok());
        assert_eq!(storable_name(OsStr::new("a:b*c?.txt")), OsStr::new("a_b_c_.txt"));
    }

    /// Windows' device names and names ending in a dot or a space cannot
    /// be stored on its file systems; each gets a name Windows can open.
    ///
    /// parity: XFER-028
    #[test]
    fn names_windows_cannot_use_are_refused_and_made_storable() {
        let ntfs = StorageRules::of(Some("ntfs3"));
        let ext4 = StorageRules::of(Some("ext4"));
        for name in ["CON", "nul.txt", "Com1.tar.gz", "notes.", "draft ", "AUX .log"] {
            assert_eq!(
                ntfs.name_problem(OsStr::new(name)),
                Some(UnstorableReason::WindowsName),
                "{name}"
            );
            assert_eq!(ext4.name_problem(OsStr::new(name)), None, "{name}");
        }
        for name in ["console.txt", "com10", "nulled.txt", ".hidden", "a.b"] {
            assert_eq!(ntfs.name_problem(OsStr::new(name)), None, "{name}");
        }
        assert_eq!(
            ntfs.name_problem(OsStr::new("con?.txt")),
            Some(UnstorableReason::InvalidCharacters),
            "a forbidden character is named first"
        );
        let cases = [
            ("CON", "_CON"),
            ("nul.txt", "_nul.txt"),
            ("notes.", "notes_"),
            ("draft  ", "draft__"),
            ("AUX .log", "_AUX .log"),
            ("con.", "con_"),
            ("a:b.", "a_b_"),
            ("...", "___"),
        ];
        for (name, storable) in cases {
            let fixed = storable_name(OsStr::new(name));
            assert_eq!(fixed, OsStr::new(storable), "{name}");
            assert_eq!(ntfs.name_problem(&fixed), None, "{name} becomes storable");
        }
    }

    /// GIO names every FUSE file system `fuse`, from the kernel's magic
    /// number, so a USB stick in NTFS through ntfs-3g (`fuseblk` in the
    /// mount table) or in exFAT through exfat-fuse took no Windows name
    /// rules, and `a:b.txt` was written where Windows cannot open it. The
    /// mount table's type tells them apart.
    /// parity: XFER-028
    #[test]
    fn a_fuse_drive_takes_the_rules_of_the_file_system_in_the_mount_table() {
        let table = b"36 25 0:41 / /media/oxtest/USB\\040STICK rw,relatime - fuseblk /dev/sdb1 rw\n\
            37 25 0:42 / /media/oxtest/CARD rw - fuse.exfat /dev/sdc1 rw\n\
            38 25 0:43 / /media/oxtest/OLD rw - fuse.fusefat /dev/sdd1 rw\n\
            39 25 0:44 / /home/oxtest/Phone rw - fuse.jmtpfs jmtpfs rw\n";
        let mounts = crate::search::parse_mounts(table);
        let kind = |path: &str| mounted_kind(Some("fuse"), Some(Path::new(path)), &mounts);
        assert_eq!(kind("/media/oxtest/USB STICK/Photos").as_deref(), Some("fuseblk"));
        assert_eq!(kind("/media/oxtest/CARD").as_deref(), Some("exfat"));
        assert_eq!(kind("/media/oxtest/OLD/a").as_deref(), Some("vfat"));
        assert_eq!(kind("/home/oxtest/Phone/DCIM").as_deref(), Some("fuse"));
        assert_eq!(
            mounted_kind(Some("ext4"), Some(Path::new("/media/oxtest/CARD")), &mounts).as_deref(),
            Some("ext4"),
            "only GIO's fuse is looked up"
        );
        assert_eq!(mounted_kind(Some("fuse"), None, &mounts).as_deref(), Some("fuse"));
        let rules = |path: &str| StorageRules::of(kind(path).as_deref());
        assert!(rules("/media/oxtest/USB STICK").forbids_name(OsStr::new("a:b.txt")));
        assert!(!rules("/media/oxtest/CARD").stores_links);
        assert!(!rules("/home/oxtest/Phone").forbids_name(OsStr::new("a:b.txt")));
    }
}
