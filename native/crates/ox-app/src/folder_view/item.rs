// SPDX-License-Identifier: AGPL-3.0-only
//! The list-model object for one listed item.
//!
//! Wraps an [`ox_core::entry::Entry`] with what the views need often and
//! should compute once: the natural-order sort keys, the lower-cased name
//! used by the search filter, and the icon art, and while searching the
//! folder the item is in. A row of `renderRows` in `v2.0.0:desktop/ui/app.js`
//! reads the same fields from the entry. A folder also carries its
//! measured size once the user asked for it (`state.folderSizes` in
//! app.js), which the Size column shows and sorts by.

use std::cell::OnceCell;
use std::path::Path;

use gtk::glib;
use gtk::subclass::prelude::*;
use ox_core::entry::Entry;
use ox_core::location::{is_archive_location, is_smb_share_root, parent_location, LocationContext};
use ox_core::search::display_path;

use crate::folder_view::filter::Visibility;
use crate::folder_view::sorting::{SortKey, SortName};
use crate::icons::{Art, Emblems};
use crate::properties::FolderSizeState;

/// Cold per-item caches allocated lazily on first use so 100,000-file folders
/// stay compact in RAM and fit better in CPU caches.
#[derive(Debug, Default)]
struct ColdFields {
    type_sort_key: OnceCell<SortKey>,
    lowercase_name: OnceCell<Box<str>>,
    folder_path: OnceCell<FolderPath>,
    original_location: OnceCell<FolderPath>,
    address_facts: OnceCell<AddressFacts>,
}

/// A listed entry with what the views compute from it once: its sort key
/// when its [`FileItem`] is created, the rest when first asked.
#[derive(Debug)]
struct PreparedEntry {
    name_sort_key: SortKey,
    /// The icon art and emblems, worked out the first time the item is shown:
    /// a large folder shows few of its items.
    looks: OnceCell<(Art, Emblems)>,
    entry: Entry,
    /// Rarely accessed caches (search/type sort/recycle bin/command facts).
    cold: OnceCell<Box<ColdFields>>,
}

/// What the file commands read from an item's address, cached on the item so
/// selecting thousands of items does not re-parse every URI on every update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AddressFacts {
    /// A whole SMB server or share, which cannot be moved, renamed or trashed.
    pub smb_share_root: bool,
    /// Read-only by its path alone: a snapshot component or inside an archive.
    pub read_only_by_path: bool,
    /// A row of Recent files.
    pub recent_row: bool,
}

impl AddressFacts {
    /// The facts of the item at `uri`.
    pub(crate) fn of(uri: &str) -> Self {
        if uri.starts_with("file:///") {
            return Self {
                smb_share_root: false,
                read_only_by_path: LocationContext::default().is_snapshot_location(uri),
                recent_row: false,
            };
        }
        Self {
            smb_share_root: is_smb_share_root(uri),
            read_only_by_path: LocationContext::default().is_snapshot_location(uri)
                || is_archive_location(uri),
            recent_row: uri.starts_with("recent:") || uri.starts_with("RECENT:"),
        }
    }
}

/// Where an item is, as the Folder path column of a search shows it.
#[derive(Debug)]
pub(crate) struct FolderPath {
    /// The folder's display path, a UNC path for SMB
    /// (`displayUri(e.parentUri||parentUri(e.uri))` in app.js).
    pub text: String,
    /// Its natural-order key, as the column sorts it.
    pub key: SortKey,
}

impl FolderPath {
    /// The folder `entry` is in.
    fn of(entry: &Entry) -> Self {
        let folder = parent_location(&entry.uri).unwrap_or_else(|| entry.uri.clone());
        Self::shown_as(display_path(&folder))
    }

    /// The folder a Recycle Bin item was deleted from, or nothing for an
    /// item that is not in it.
    fn original_of(entry: &Entry) -> Self {
        let folder = entry.trash_orig_path.as_deref().and_then(Path::parent);
        Self::shown_as(
            folder
                .map(|folder| folder.display().to_string())
                .unwrap_or_default(),
        )
    }

    fn shown_as(text: String) -> Self {
        let key = SortKey::new(&text);
        Self { text, key }
    }
}

impl PreparedEntry {
    fn new(entry: Entry) -> Self {
        Self {
            name_sort_key: SortKey::new(&entry.name),
            looks: OnceCell::new(),
            entry,
            cold: OnceCell::new(),
        }
    }

    fn cold(&self) -> &ColdFields {
        self.cold.get_or_init(|| Box::new(ColdFields::default()))
    }

    fn looks(&self) -> (Art, Emblems) {
        *self
            .looks
            .get_or_init(|| (Art::for_entry(&self.entry), Emblems::for_entry(&self.entry)))
    }
}

mod imp {
    use std::cell::{Cell, OnceCell, RefCell};

    use gtk::glib;
    use gtk::subclass::prelude::*;

    use super::PreparedEntry;
    use crate::folder_view::groups::{Group, GroupClocks, Grouping};
    use crate::properties::FolderSizeState;

    /// Private state of [`super::FileItem`]: the entry, set once at
    /// construction, and a folder's measured size.
    #[derive(Debug, Default)]
    pub(crate) struct FileItem {
        /// The entry and what is computed from it, set by
        /// [`super::FileItem::new`].
        pub(super) prepared: OnceCell<PreparedEntry>,
        /// What a folder-size scan found, for a folder that was measured.
        pub(super) folder_size: RefCell<Option<Box<FolderSizeState>>>,
        /// How many items a folder holds, once counted (VIEW-037).
        pub(super) item_count: Cell<Option<u32>>,
        /// Cached group key for the active `(Grouping, GroupClocks)` so
        /// `GtkSortListModel` does not recompute date buckets and titles on
        /// every comparison.
        pub(super) cached_group: RefCell<Option<Box<(Grouping, GroupClocks, Group)>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FileItem {
        const NAME: &'static str = "OxFileItem";
        type Type = super::FileItem;
    }

    impl ObjectImpl for FileItem {}
}

glib::wrapper! {
    /// One row of a folder listing.
    pub(crate) struct FileItem(ObjectSubclass<imp::FileItem>);
}

impl FileItem {
    /// Wraps a listed entry.
    pub(crate) fn new(entry: Entry) -> Self {
        let item: Self = glib::Object::new();
        item.imp()
            .prepared
            .set(PreparedEntry::new(entry))
            .expect("a new FileItem has no entry yet");
        item
    }

    fn prepared(&self) -> &PreparedEntry {
        self.imp()
            .prepared
            .get()
            .expect("FileItem::new is the only constructor and sets the entry")
    }

    /// The listed entry.
    pub(crate) fn entry(&self) -> &Entry {
        &self.prepared().entry
    }

    /// The name with its natural-order key, as the Name column sorts it.
    pub(crate) fn sort_name(&self) -> SortName<'_> {
        let prepared = self.prepared();
        SortName {
            key: &prepared.name_sort_key,
            name: &prepared.entry.name,
        }
    }

    /// Natural-order key of the type label.
    pub(crate) fn type_sort_key(&self) -> &SortKey {
        let prepared = self.prepared();
        prepared
            .cold()
            .type_sort_key
            .get_or_init(|| SortKey::new(&prepared.entry.type_label))
    }

    /// Lower-cased name for the search filter.
    pub(crate) fn lowercase_name(&self) -> &str {
        let prepared = self.prepared();
        prepared
            .cold()
            .lowercase_name
            .get_or_init(|| prepared.entry.name.to_lowercase().into_boxed_str())
    }

    /// Cached address facts for file-command availability checks.
    pub(crate) fn address_facts(&self) -> AddressFacts {
        let prepared = self.prepared();
        *prepared
            .cold()
            .address_facts
            .get_or_init(|| AddressFacts::of(&prepared.entry.uri))
    }

    /// Whether GIO marks the item hidden, for the filter.
    pub(crate) fn visibility(&self) -> Visibility {
        if self.entry().is_hidden {
            Visibility::Hidden
        } else {
            Visibility::Visible
        }
    }

    /// The folder the item is in, for the Folder path column of a search
    /// (VIEW-042). Worked out when first asked, as a folder listing never
    /// shows it.
    pub(crate) fn folder_path(&self) -> &FolderPath {
        let prepared = self.prepared();
        prepared
            .cold()
            .folder_path
            .get_or_init(|| FolderPath::of(&prepared.entry))
    }

    /// The folder a Recycle Bin item was deleted from, for its Original
    /// location column (VIEW-062).
    pub(crate) fn original_location(&self) -> &FolderPath {
        let prepared = self.prepared();
        prepared
            .cold()
            .original_location
            .get_or_init(|| FolderPath::original_of(&prepared.entry))
    }

    /// The icon art for the item.
    pub(crate) fn art(&self) -> Art {
        self.prepared().looks().0
    }

    /// The emblems over the item's icon: a link, a lock.
    pub(crate) fn emblems(&self) -> Emblems {
        self.prepared().looks().1
    }

    /// The size of a file; `None` for folders and for files of unknown
    /// size, which show an empty Size cell and add nothing to a selection's
    /// total.
    pub(crate) fn file_size(&self) -> Option<u64> {
        let entry = self.entry();
        if entry.is_dir {
            return None;
        }
        entry.size
    }

    /// What a folder-size scan found for this folder, if it was measured.
    pub(crate) fn folder_size(&self) -> Option<FolderSizeState> {
        self.imp().folder_size.borrow().as_deref().cloned()
    }

    /// Records what a folder-size scan found for this folder.
    pub(crate) fn set_folder_size(&self, state: FolderSizeState) {
        self.imp().folder_size.replace(Some(Box::new(state)));
    }

    /// How many items the folder holds, once counted.
    pub(crate) fn item_count(&self) -> Option<u32> {
        self.imp().item_count.get()
    }

    /// Records how many items the folder holds.
    pub(crate) fn set_item_count(&self, count: u32) {
        self.imp().item_count.set(Some(count));
    }

    /// The size the Size column sorts by: a file's size, a folder's
    /// measured size, else 0 (`itemSize` in app.js).
    pub(crate) fn sort_size(&self) -> u64 {
        if self.entry().is_dir {
            return self
                .imp()
                .folder_size
                .borrow()
                .as_deref()
                .map_or(0, FolderSizeState::sort_bytes);
        }
        self.entry().size.unwrap_or(0)
    }

    /// The item's group for `(grouping, clocks)`, cached on the item so
    /// repeated sort comparisons avoid recomputing date buckets and titles.
    pub(crate) fn group_in(
        &self,
        grouping: crate::folder_view::groups::Grouping,
        clocks: &crate::folder_view::groups::GroupClocks,
    ) -> crate::folder_view::groups::Group {
        let imp = self.imp();
        if let Some(cached) = imp.cached_group.borrow().as_deref() {
            let (cached_grouping, cached_clocks, group) = cached;
            if *cached_grouping == grouping && cached_clocks == clocks {
                return group.clone();
            }
        }
        let group = crate::folder_view::groups::group_in(grouping, self, clocks);
        imp.cached_group
            .replace(Some(Box::new((grouping, *clocks, group.clone()))));
        group
    }
}

/// A tab's store holding a file called each of `names`, for tests of the
/// models built over it.
#[cfg(test)]
pub(crate) fn store_of_files(names: &[&str]) -> crate::folder_view::file_store::FileStore {
    let store = crate::folder_view::file_store::FileStore::new();
    for name in names {
        store.append(&FileItem::new(crate::test_support::file_entry(name)));
    }
    store
}
