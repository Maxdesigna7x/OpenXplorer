// SPDX-License-Identifier: AGPL-3.0-only
//! One row of a folder listing.
//!
//! Ports `v2.0.0:desktop/entry_model.py` (`classify_entry`) and `entry_from_info`,
//! `enumerate_folder`, `inspect` and `verify_pin` in
//! `v2.0.0:desktop/gio_backend.py`. Navigability is kept separate from mutability:
//! an SMB share in a server listing can be opened but not renamed or
//! trashed.
//!
//! Beyond the Python backend, every entry also carries its Trash origin and
//! deletion date, the backend's rename/trash/delete/write permissions and
//! its GIO icon. Cached thumbnails are looked up separately, for the rows a
//! view shows (see [`THUMBNAIL_ATTRIBUTES`]).
//!
//! The submodules, in the order a listing uses them:
//!
//! - `enumerate`: reading a folder with GIO's asynchronous enumerator.
//! - `info`: `GFileInfo` to [`Entry`], with `attributes` reading the
//!   optional attributes and `classify` and `type_label` deciding what the
//!   row is and what its Type column says.
//! - `inspect`: one item on its own, and Quick access pins.
//! - `thumbnail`: the lazy thumbnail lookup.
//! - `error`: why a folder could not be listed, or an item inspected or
//!   pinned.

mod attributes;
mod classify;
mod enumerate;
mod error;
mod extension;
mod info;
mod inspect;
mod local_rows;
mod meta;
#[cfg(test)]
mod test_support;
mod thumbnail;
mod type_label;

pub use enumerate::{enumerate_folder, enumerate_folder_with_backpressure};
pub use error::EntryError;
pub use extension::known_extension;
pub use info::entry_from_info;
pub use inspect::{inspect, pin_target, verify_pin, PinTarget};
pub use meta::EntryMeta;
pub use thumbnail::{
    cached_thumbnail, thumbnail_file, thumbnail_path, CachedThumbnail, ThumbnailFlavor, THUMBNAIL_ATTRIBUTES,
};

use std::path::PathBuf;
use std::sync::Arc;

use gio::prelude::Cast;

/// Attributes requested for every listed item.
///
/// Thumbnails are deliberately left out. For `thumbnail::*` GIO hashes the
/// URI and looks in the thumbnail cache for every row, rows never scrolled
/// into view included, which made listing 20,000 local files about three
/// times slower. Views ask for [`THUMBNAIL_ATTRIBUTES`] when they show a row.
pub const ATTRIBUTES: &str = concat!(
    "standard::name,standard::display-name,standard::type,standard::is-hidden,",
    "standard::is-symlink,standard::size,standard::content-type,standard::target-uri,",
    "standard::is-virtual,standard::icon,time::modified,",
    "access::can-rename,access::can-trash,access::can-delete,access::can-write,",
    "trash::orig-path,trash::deletion-date,",
    // EntryMeta, for the further sort keys (VIEW-019).
    "time::created,time::access,owner::user,owner::group,unix::mode,standard::symlink-target",
);

/// Lighter attributes for listing local `file://` folders without content
/// sniffing: `standard::fast-content-type` classifies by name/stat without
/// opening files, and `standard::icon` (which in GLib forces full content-type
/// sniffing on local files) is derived in memory from `fast-content-type`.
/// `trash::*` attributes are omitted outside `trash:`.
pub const LOCAL_LISTING_ATTRIBUTES: &str = concat!(
    "standard::name,standard::display-name,standard::type,standard::is-hidden,",
    "standard::is-symlink,standard::size,standard::fast-content-type,standard::target-uri,",
    "standard::is-virtual,time::modified,",
    "access::can-rename,access::can-trash,access::can-delete,access::can-write,",
    "time::created,time::access,owner::user,owner::group,unix::mode,standard::symlink-target",
);

/// Attributes to request when enumerating `uri`.
pub(crate) fn listing_attributes_for(uri: &str) -> &'static str {
    if uri.starts_with("file://") {
        LOCAL_LISTING_ATTRIBUTES
    } else {
        ATTRIBUTES
    }
}

/// What GIO says an item is (`standard::type`).
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A folder.
    Directory,
    /// A regular file.
    File,
    /// A symbolic link that was not followed.
    Symlink,
    /// A device node, socket or pipe.
    Special,
    /// An SMB share in a server listing.
    Mountable,
    /// A network shortcut (for example a discovered server).
    Shortcut,
    /// The backend did not say.
    Unknown,
}

impl From<gio::FileType> for EntryKind {
    fn from(file_type: gio::FileType) -> Self {
        match file_type {
            gio::FileType::Directory => Self::Directory,
            gio::FileType::Regular => Self::File,
            gio::FileType::SymbolicLink => Self::Symlink,
            gio::FileType::Special => Self::Special,
            gio::FileType::Mountable => Self::Mountable,
            gio::FileType::Shortcut => Self::Shortcut,
            _ => Self::Unknown,
        }
    }
}

impl EntryKind {
    /// Every kind, so that a stored [`EntryKind::as_str`] name can be read
    /// back. Kept next to `as_str`, which names each variant, so a new kind
    /// is added to both.
    pub(crate) const ALL: [Self; 7] = [
        Self::Directory,
        Self::File,
        Self::Symlink,
        Self::Special,
        Self::Mountable,
        Self::Shortcut,
        Self::Unknown,
    ];

    /// The name the Python backend and web interface use (`directory`,
    /// `file`, `mountable`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::File => "file",
            Self::Symlink => "symlink",
            Self::Special => "special",
            Self::Mountable => "mountable",
            Self::Shortcut => "shortcut",
            Self::Unknown => "unknown",
        }
    }
}

/// One listed item. Plain data, so it can be built on a worker thread and
/// sent to the main thread.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate GIO attribute or classifier result that views read on its own"
)]
pub struct Entry {
    /// The item's own URI.
    pub uri: String,
    /// Display name.
    pub name: String,
    /// What GIO says the item is.
    pub kind: EntryKind,
    /// Opens as a folder when activated.
    pub is_dir: bool,
    /// A network share or shortcut rather than a real item.
    pub is_virtual: bool,
    /// Can be copied, moved, renamed and trashed.
    pub can_operate: bool,
    /// Where a virtual folder navigates to.
    pub target_uri: Option<String>,
    /// `None` for folders and when the backend reports no size.
    pub size: Option<u64>,
    /// Human-readable type, for example "File folder" or "PNG File".
    pub type_label: Arc<str>,
    /// MIME type, when known.
    pub content_type: Option<Arc<str>>,
    /// `time::modified` in seconds since the Unix epoch; `None` when the
    /// backend reports no time, or 0, which the Python app also showed as
    /// unknown.
    pub modified: Option<u64>,
    /// Hidden by name, by the folder's `.hidden` list or by the backend
    /// (`standard::is-hidden`).
    pub is_hidden: bool,
    /// A symbolic link (`standard::is-symlink`); see [`Entry::is_shortcut`].
    pub is_symlink: bool,
    /// For items in `trash:///`: where Restore puts them back.
    pub trash_orig_path: Option<PathBuf>,
    /// For items in `trash:///`: when they were deleted, in seconds since
    /// the Unix epoch.
    pub trash_deletion_date: Option<u64>,
    /// `access::can-rename`; `None` when the backend does not report it.
    pub can_rename: Option<bool>,
    /// `access::can-trash`; `None` when the backend does not report it.
    pub can_trash: Option<bool>,
    /// `access::can-delete`; `None` when the backend does not report it.
    pub can_delete: Option<bool>,
    /// `access::can-write`; `None` when the backend does not report it.
    pub can_write: Option<bool>,
    /// `standard::icon`, serialized with `g_icon_serialize` because a
    /// `GIcon` cannot cross threads. Use [`Entry::icon`].
    pub serialized_icon: Option<glib::Variant>,
    /// The other times, the owner, the permissions and a link's target;
    /// shared via `Arc`, as most entries in a folder share identical metadata.
    pub meta: Arc<EntryMeta>,
}

impl Entry {
    /// Whether the item is a shortcut, as Windows Explorer has them
    /// ([`is_shortcut`]): its name is all name, with no extension to keep
    /// or ask about, and its Type reads "Shortcut".
    pub fn is_shortcut(&self) -> bool {
        is_shortcut(&self.uri, &self.name, self.is_symlink, self.is_virtual)
    }

    /// The GIO icon for the item's type, for when there is no thumbnail and
    /// no Explorer-style artwork for its type.
    pub fn icon(&self) -> Option<gio::Icon> {
        self.serialized_icon.as_ref().and_then(gio::Icon::deserialize)
    }

    /// An item inside a ZIP browsed as a folder (ARC-026): read-only, with
    /// the type and icon its name suggests. `uri` is its `ox-zip:`
    /// location; `size` is `None` for a folder.
    pub fn archive_member(
        uri: String,
        name: String,
        is_dir: bool,
        size: Option<u64>,
        modified: Option<u64>,
    ) -> Self {
        let content_type = if is_dir {
            None
        } else {
            let (guessed, _) = gio::content_type_guess(Some(name.as_str()), None);
            Some(guessed.to_string())
        };
        let folder_type = is_dir.then_some(classify::FolderType::FileFolder);
        let type_label = type_label::type_label(folder_type, content_type.as_deref(), &name);
        let serialized_icon = content_type
            .as_deref()
            .map(gio::content_type_get_icon)
            .or_else(|| is_dir.then(|| gio::ThemedIcon::new("folder").upcast::<gio::Icon>()))
            .and_then(|icon| gio::prelude::IconExt::serialize(&icon));
        Self {
            uri,
            is_hidden: name.starts_with('.'),
            name,
            kind: if is_dir {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            is_dir,
            is_virtual: false,
            can_operate: true,
            target_uri: None,
            size: if is_dir { None } else { size },
            type_label: Arc::from(type_label),
            content_type: content_type.map(Arc::from),
            modified: modified.filter(|&seconds| seconds > 0),
            is_symlink: false,
            trash_orig_path: None,
            trash_deletion_date: None,
            can_rename: Some(false),
            can_trash: Some(false),
            can_delete: Some(false),
            // Not reported, as Explorer marks no item inside a ZIP: the
            // whole ZIP is read-only, which the commands say.
            can_write: None,
            serialized_icon,
            // Owner, permissions and the like belong to the ZIP, not to its
            // members.
            meta: Arc::default(),
        }
    }

    /// A computer or server found on the network, as Network lists it
    /// (`network:///`, HOME-008): a shortcut to `uri`, the server's list
    /// of shared folders, called `name`, of the type "Computer", as
    /// Windows Explorer's Network calls one. No file command acts on it.
    pub fn network_computer(uri: String, name: String) -> Self {
        let folder_type = classify::FolderType::Computer;
        let serialized_icon = gio::prelude::IconExt::serialize(&gio::ThemedIcon::new("network-server"));
        let type_label = type_label::type_label(Some(folder_type), None, &name);
        Self {
            target_uri: Some(uri.clone()),
            uri,
            name,
            kind: EntryKind::Shortcut,
            is_dir: true,
            is_virtual: true,
            can_operate: false,
            size: None,
            type_label: Arc::from(type_label),
            content_type: None,
            modified: None,
            is_hidden: false,
            is_symlink: false,
            trash_orig_path: None,
            trash_deletion_date: None,
            can_rename: Some(false),
            can_trash: Some(false),
            can_delete: Some(false),
            can_write: Some(false),
            serialized_icon,
            meta: Arc::default(),
        }
    }

    /// The URI to open when the item is activated: the validated target of
    /// a share or shortcut, otherwise the item itself.
    pub fn navigation_uri(&self) -> &str {
        self.target_uri.as_deref().unwrap_or(&self.uri)
    }

    /// The address of the item a command acts on: for a row of Recent
    /// files, the file it stands for ([`EntryMeta::recent_target`]);
    /// otherwise the item's own address.
    pub fn item_uri(&self) -> &str {
        self.meta.recent_target.as_deref().unwrap_or(&self.uri)
    }

    /// This row as the item it stands for: a row of Recent files becomes
    /// its file, at that file's address, for what describes items by
    /// their address (several items' Properties); anything else is
    /// returned as it is.
    #[must_use]
    pub fn as_item(&self) -> Entry {
        let mut item = self.clone();
        if let Some(target) = Arc::make_mut(&mut item.meta).recent_target.take() {
            item.uri = target;
            item.target_uri = None;
        }
        item
    }

    /// The URI to open when the item is activated, as
    /// [`Entry::navigation_uri`], except that a row of Recent files opens
    /// the file it stands for.
    pub fn opened_uri(&self) -> &str {
        self.meta
            .recent_target
            .as_deref()
            .unwrap_or_else(|| self.navigation_uri())
    }
}

/// Whether the item named `name` at `uri` is a shortcut: a symbolic link,
/// the app's shortcut, whose name has no known type's extension, such as
/// "Report.txt - Shortcut", the name the app gives the shortcuts it makes
/// (Windows hides a shortcut's own `.lnk`). A link named for a type
/// ("photo.jpg", "libz.so") stays what Windows makes of a symbolic link:
/// typed by that extension, renamed with it kept and asked about. A
/// server, a share or an item of Recent is never one.
pub(super) fn is_shortcut(uri: &str, name: &str, is_symlink: bool, is_virtual: bool) -> bool {
    is_symlink
        && !is_virtual
        && crate::location::scheme(uri).as_deref() != Some("recent")
        && known_extension(name).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn entries_and_errors_can_cross_threads() {
        assert_send::<Entry>();
        assert_send::<Vec<Entry>>();
        assert_send::<EntryError>();
    }

    #[test]
    fn kinds_use_the_python_names() {
        assert_eq!(EntryKind::from(gio::FileType::Mountable).as_str(), "mountable");
        assert_eq!(EntryKind::from(gio::FileType::SymbolicLink).as_str(), "symlink");
        assert_eq!(EntryKind::from(gio::FileType::Unknown), EntryKind::Unknown);
    }

    /// Regression: the listing asked GIO for thumbnails of every row, which
    /// made large folders about three times slower to list.
    #[test]
    fn listing_attributes_leave_thumbnails_to_the_lazy_lookup() {
        assert!(!ATTRIBUTES.contains("thumbnail::"), "{ATTRIBUTES}");
        assert!(THUMBNAIL_ATTRIBUTES.contains("thumbnail::path"));
        assert!(THUMBNAIL_ATTRIBUTES.contains("thumbnail::is-valid"));
    }

    #[test]
    fn listing_attributes_are_a_well_formed_list() {
        let names: Vec<&str> = ATTRIBUTES.split(',').collect();
        let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!(
            names.len(),
            unique.len(),
            "no duplicate attributes in {ATTRIBUTES}"
        );
        assert!(names.iter().all(|name| name.contains("::")), "{ATTRIBUTES}");
        assert!(names.contains(&"trash::orig-path"));
        assert!(names.contains(&"access::can-write"));
    }

    #[test]
    fn local_listing_attributes_avoid_content_sniffing_and_trash_metadata() {
        let names: Vec<&str> = LOCAL_LISTING_ATTRIBUTES.split(',').collect();
        let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!(names.len(), unique.len(), "no duplicate local attributes");
        assert!(names.contains(&"standard::fast-content-type"));
        assert!(!names.contains(&"standard::content-type"));
        assert!(!names.contains(&"standard::icon"));
        assert!(!LOCAL_LISTING_ATTRIBUTES.contains("trash::"));
        assert!(!LOCAL_LISTING_ATTRIBUTES.contains("thumbnail::"));
        assert_eq!(
            listing_attributes_for("file:///home/demo"),
            LOCAL_LISTING_ATTRIBUTES
        );
        assert_eq!(listing_attributes_for("trash:///"), ATTRIBUTES);
        assert_eq!(listing_attributes_for("smb://nas/share"), ATTRIBUTES);
    }

    #[test]
    fn fast_content_type_populates_type_and_icon_without_standard_icon() {
        let info = gio::FileInfo::new();
        info.set_file_type(gio::FileType::Regular);
        info.set_name("photo.png");
        info.set_display_name("photo.png");
        info.set_attribute_string("standard::fast-content-type", "image/png");
        let entry = entry_from_info(&gio::File::for_uri("file:///tmp/photo.png"), &info);
        assert_eq!(entry.content_type.as_deref(), Some("image/png"));
        assert!(entry.serialized_icon.is_some());
        assert!(entry.icon().is_some());
    }
}
