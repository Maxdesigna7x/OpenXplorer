// SPDX-License-Identifier: AGPL-3.0-only
//! Virtualized `gio::ListModel` storing plain [`ox_core::entry::Entry`] values
//! and instantiating [`FileItem`] GObjects lazily on demand for visible rows.
//!
//! Replaces `gio::ListStore<FileItem>` on folder tabs so a 100,000-file folder
//! avoids allocating 100,000 `GObject` instances and 100,000 `GSequenceNode`s.

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};
use ox_core::entry::Entry;

use crate::folder_view::item::FileItem;

/// Number of recently materialized [`FileItem`] objects kept strongly alive so
/// visible rows and scroll neighbours reuse the exact same GObject instance.
const HOT_CACHE_LIMIT: usize = 256;

mod imp {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use gtk::{gio, glib};
    use ox_core::entry::Entry;

    use crate::folder_view::item::FileItem;

    /// Private state of [`super::FileStore`].
    #[derive(Debug, Default)]
    pub(crate) struct FileStore {
        /// Backing plain-Rust entries in insertion order.
        pub(super) entries: RefCell<Vec<Entry>>,
        /// Weak references to any currently-alive [`FileItem`]s by index,
        /// ensuring GTK always sees the same GObject identity while a row is bound.
        pub(super) weak: RefCell<HashMap<usize, glib::WeakRef<FileItem>>>,
        /// Amortized threshold for pruning dead weak references (prevents O(N²) when many items are alive).
        pub(super) weak_prune_at: Cell<usize>,
        /// Direct slots for adjacent visible rows. Each slot carries its full index.
        pub(super) hot: RefCell<Vec<Option<(usize, FileItem)>>>,
        /// Optional pinned strong items (used when callers insert pre-built
        /// [`FileItem`]s with mutated state such as measured folder sizes).
        pub(super) pinned: RefCell<HashMap<usize, FileItem>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FileStore {
        const NAME: &'static str = "OxFileStore";
        type Type = super::FileStore;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for FileStore {}

    impl ListModelImpl for FileStore {
        fn item_type(&self) -> glib::Type {
            FileItem::static_type()
        }

        fn n_items(&self) -> u32 {
            u32::try_from(self.entries.borrow().len()).unwrap_or(u32::MAX)
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let index = usize::try_from(position).ok()?;
            self.obj().item_at(index).map(Cast::upcast)
        }
    }
}

glib::wrapper! {
    /// A virtualized list of folder entries implementing [`gio::ListModel`].
    pub(crate) struct FileStore(ObjectSubclass<imp::FileStore>)
        @implements gio::ListModel;
}

impl Default for FileStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FileStore {
    /// Creates an empty virtualized file store.
    pub(crate) fn new() -> Self {
        glib::Object::new()
    }

    /// Runs `read` with the backing slice of [`Entry`] values without
    /// materializing any [`FileItem`] GObjects.
    pub(crate) fn with_entries<R>(&self, read: impl FnOnce(&[Entry]) -> R) -> R {
        read(&self.imp().entries.borrow())
    }

    /// Returns a cloned [`Entry`] at `index` without materializing a [`FileItem`].
    pub(crate) fn entry_at(&self, index: usize) -> Option<Entry> {
        self.imp().entries.borrow().get(index).cloned()
    }

    /// Returns whether any entry in `start..start+count` is hidden, without
    /// allocating any [`FileItem`] GObjects.
    pub(crate) fn any_hidden_in(&self, position: u32, count: u32) -> bool {
        let start = usize::try_from(position).unwrap_or(usize::MAX);
        let len = usize::try_from(count).unwrap_or(0);
        let entries = self.imp().entries.borrow();
        let end = start.saturating_add(len).min(entries.len());
        start < end && entries[start..end].iter().any(|e| e.is_hidden)
    }

    /// Materializes (or reuses) the [`FileItem`] at `index`.
    pub(crate) fn item_at(&self, index: usize) -> Option<FileItem> {
        let imp = self.imp();
        let slot = index % HOT_CACHE_LIMIT;
        if let Some(Some((position, item))) = imp.hot.borrow().get(slot) {
            if *position == index {
                return Some(item.clone());
            }
        }
        if let Some(item) = imp.pinned.borrow().get(&index) {
            return Some(item.clone());
        }
        if let Some(existing) = imp.weak.borrow().get(&index).and_then(glib::WeakRef::upgrade) {
            return Some(existing);
        }
        let entry = imp.entries.borrow().get(index)?.clone();
        let item = FileItem::new(entry);
        let mut weak = imp.weak.borrow_mut();
        let prune_at = imp.weak_prune_at.get().max(HOT_CACHE_LIMIT * 4);
        if weak.len() >= prune_at {
            weak.retain(|_, w| w.upgrade().is_some());
            imp.weak_prune_at
                .set((weak.len().saturating_mul(2)).max(HOT_CACHE_LIMIT * 4));
        }
        weak.insert(index, item.downgrade());
        let mut hot = imp.hot.borrow_mut();
        if hot.is_empty() {
            hot.resize_with(HOT_CACHE_LIMIT, || None);
        }
        hot[slot] = Some((index, item.clone()));
        Some(item)
    }

    /// Returns an already-materialized [`FileItem`] at `index` if alive, without
    /// creating a new one.
    pub(crate) fn live_item_at(&self, index: usize) -> Option<FileItem> {
        let imp = self.imp();
        if let Some(item) = imp.pinned.borrow().get(&index) {
            return Some(item.clone());
        }
        imp.weak.borrow().get(&index).and_then(glib::WeakRef::upgrade)
    }

    /// Appends plain [`Entry`] rows without constructing any [`FileItem`] GObjects.
    pub(crate) fn extend_entries(&self, mut new_entries: Vec<Entry>) {
        if new_entries.is_empty() {
            return;
        }
        let (position, removed, added) = {
            let imp = self.imp();
            let mut entries = imp.entries.borrow_mut();
            let old_len = entries.len();
            // Fast zero-reallocation path when a huge worker batch (e.g. 99,800
            // entries from LocalRows) arrives after a tiny first batch (200):
            // absorb the existing small prefix into `new_entries` instead of
            // allocating a second 30 MiB buffer for `entries`.
            if old_len == 0 {
                let added = new_entries.len();
                *entries = new_entries;
                (0, 0, u32::try_from(added).unwrap_or(u32::MAX))
            } else if old_len <= HOT_CACHE_LIMIT && new_entries.len() > old_len * 8 {
                new_entries.extend(entries.drain(..));
                let new_len = new_entries.len();
                *entries = new_entries;
                imp.weak.borrow_mut().clear();
                imp.weak_prune_at.set(HOT_CACHE_LIMIT * 4);
                imp.hot.borrow_mut().clear();
                imp.pinned.borrow_mut().clear();
                (
                    0u32,
                    u32::try_from(old_len).unwrap_or(u32::MAX),
                    u32::try_from(new_len).unwrap_or(u32::MAX),
                )
            } else {
                let add = new_entries.len();
                entries.append(&mut new_entries);
                (
                    u32::try_from(old_len).unwrap_or(u32::MAX),
                    0u32,
                    u32::try_from(add).unwrap_or(u32::MAX),
                )
            }
        };
        self.items_changed(position, removed, added);
    }

    /// Replaces all entries in one operation without constructing [`FileItem`]s.
    pub(crate) fn replace_entries(&self, new_entries: Vec<Entry>) {
        let (removed, added) = {
            let imp = self.imp();
            let mut entries = imp.entries.borrow_mut();
            let old = entries.len();
            let new_len = new_entries.len();
            *entries = new_entries;
            imp.weak.borrow_mut().clear();
            imp.weak_prune_at.set(HOT_CACHE_LIMIT * 4);
            imp.hot.borrow_mut().clear();
            imp.pinned.borrow_mut().clear();
            (
                u32::try_from(old).unwrap_or(u32::MAX),
                u32::try_from(new_len).unwrap_or(u32::MAX),
            )
        };
        if removed > 0 || added > 0 {
            self.items_changed(0, removed, added);
        }
    }

    /// Appends one pre-built [`FileItem`].
    pub(crate) fn append(&self, item: &FileItem) {
        let pos = {
            let imp = self.imp();
            let mut entries = imp.entries.borrow_mut();
            let idx = entries.len();
            entries.push(item.entry().clone());
            imp.weak.borrow_mut().insert(idx, item.downgrade());
            imp.pinned.borrow_mut().insert(idx, item.clone());
            u32::try_from(idx).unwrap_or(u32::MAX)
        };
        self.items_changed(pos, 0, 1);
    }

    /// Appends a slice of pre-built [`FileItem`]s.
    pub(crate) fn extend_from_slice(&self, items: &[FileItem]) {
        if items.is_empty() {
            return;
        }
        let (position, added) = {
            let imp = self.imp();
            let mut entries = imp.entries.borrow_mut();
            let start = entries.len();
            entries.reserve(items.len());
            let mut weak = imp.weak.borrow_mut();
            let mut pinned = imp.pinned.borrow_mut();
            for (offset, item) in items.iter().enumerate() {
                let idx = start + offset;
                entries.push(item.entry().clone());
                weak.insert(idx, item.downgrade());
                if items.len() <= HOT_CACHE_LIMIT {
                    pinned.insert(idx, item.clone());
                }
            }
            (
                u32::try_from(start).unwrap_or(u32::MAX),
                u32::try_from(items.len()).unwrap_or(u32::MAX),
            )
        };
        self.items_changed(position, 0, added);
    }

    /// Removes `n_removals` items at `position` and inserts `additions`.
    pub(crate) fn splice(&self, position: u32, n_removals: u32, additions: &[FileItem]) {
        let start = usize::try_from(position).unwrap_or(usize::MAX);
        let rem = usize::try_from(n_removals).unwrap_or(0);
        let add = additions.len();
        if rem == 0 && add == 0 {
            return;
        }
        let (actual_pos, actual_rem) = {
            let imp = self.imp();
            let mut entries = imp.entries.borrow_mut();
            let pos = start.min(entries.len());
            let end = pos.saturating_add(rem).min(entries.len());
            let actual_rem = end - pos;
            let new_entries = additions.iter().map(|i| i.entry().clone());
            entries.splice(pos..end, new_entries);
            imp.hot.borrow_mut().clear();
            // Shift index-keyed caches so surviving items keep their exact GObject identity.
            let mut weak = imp.weak.borrow_mut();
            let mut pinned = imp.pinned.borrow_mut();
            if actual_rem != add {
                let old_weak = std::mem::take(&mut *weak);
                for (idx, w) in old_weak {
                    if idx < pos {
                        weak.insert(idx, w);
                    } else if idx >= end {
                        weak.insert(idx - actual_rem + add, w);
                    }
                }
                let old_pinned = std::mem::take(&mut *pinned);
                for (idx, item) in old_pinned {
                    if idx < pos {
                        pinned.insert(idx, item);
                    } else if idx >= end {
                        pinned.insert(idx - actual_rem + add, item);
                    }
                }
                imp.weak_prune_at
                    .set((weak.len().saturating_mul(2)).max(HOT_CACHE_LIMIT * 4));
            }
            for (off, item) in additions.iter().enumerate() {
                let idx = pos + off;
                weak.insert(idx, item.downgrade());
                if add <= HOT_CACHE_LIMIT {
                    pinned.insert(idx, item.clone());
                } else {
                    pinned.remove(&idx);
                }
            }
            (
                u32::try_from(pos).unwrap_or(u32::MAX),
                u32::try_from(actual_rem).unwrap_or(u32::MAX),
            )
        };
        self.items_changed(actual_pos, actual_rem, u32::try_from(add).unwrap_or(u32::MAX));
    }

    /// Removes one item at `position`.
    pub(crate) fn remove(&self, position: u32) {
        self.splice(position, 1, &[]);
    }

    /// Removes every item from the store.
    pub(crate) fn remove_all(&self) {
        self.replace_entries(Vec::new());
    }

    /// Emits `items_changed` for a single index whose [`FileItem`] metadata updated in place.
    pub(crate) fn notify_changed(&self, index: usize) {
        if let Ok(pos) = u32::try_from(index) {
            self.items_changed(pos, 1, 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::file_entry;

    #[gtk::test]
    fn visible_slots_preserve_identity_after_collision_and_splice() {
        let store = FileStore::new();
        store.extend_entries(
            (0..=HOT_CACHE_LIMIT)
                .map(|i| file_entry(&format!("f{i}")))
                .collect(),
        );
        let first = store.item_at(0).unwrap();
        let last = store.item_at(HOT_CACHE_LIMIT).unwrap();
        assert_ne!(first, last);
        assert_eq!(store.item_at(0), Some(first));
        store.remove(0);
        assert_eq!(store.item_at(HOT_CACHE_LIMIT - 1), Some(last));
        assert!(store.item_at(HOT_CACHE_LIMIT).is_none());
        let new = FileItem::new(file_entry("other"));
        store.splice(0, 1, &[new.clone()]);
        assert_eq!(store.item_at(0), Some(new));
    }
}
