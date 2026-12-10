// SPDX-License-Identifier: AGPL-3.0-only
//! Merging a new listing into a tab's items without emptying the view.
//!
//! A reload of the same folder (F5, a change the directory monitor saw)
//! keeps the rows on screen until the new listing is complete, as
//! `load(t, false)` in `v2.0.0:desktop/ui/app.js` does. GTK's list views follow the
//! item objects for their scroll anchor, keyboard focus and selection, so
//! the listing is merged by URI: items that are gone are removed, new ones
//! are appended (the views sort them), and only items whose details changed
//! are replaced. Every other [`FileItem`] stays the same object. Dolphin's
//! `KDirLister` reports added, deleted and refreshed items the same way.

use std::collections::HashMap;

use gtk::gio;
use gtk::prelude::*;
use ox_core::entry::Entry;

use crate::folder_view::item::FileItem;

/// Maximum number of individual per-item mutations (removals, replacements,
/// insertions) allowed during an in-place reconcile before falling back to a
/// single bulk `splice` of the entire [`gio::ListStore`].
const MAX_INLINE_DELTA_COST: usize = 500;

/// Minimum list length (old or new) at which a > 50% delta switches to a
/// single bulk `splice` instead of per-item mutations, keeping small folders
/// on the object-preserving path.
const MIN_BULK_REPLACE_LEN: usize = 64;

/// The new listing, looked up by URI. The store's items take their entries
/// out of it; what nothing takes is new.
struct NewListing {
    /// The listed entries in listing order; `None` once taken.
    entries: Vec<Option<Entry>>,
    /// Where each URI is in `entries`.
    positions: HashMap<String, usize>,
}

impl NewListing {
    fn new(entries: Vec<Entry>) -> Self {
        let positions = entries
            .iter()
            .enumerate()
            .map(|(position, entry)| (entry.uri.clone(), position))
            .collect();
        let entries = entries.into_iter().map(Some).collect();
        Self { entries, positions }
    }

    /// Borrows the entry for `uri` without removing it, for delta-cost
    /// estimation before mutating the store.
    fn get(&self, uri: &str) -> Option<&Entry> {
        let position = *self.positions.get(uri)?;
        self.entries[position].as_ref()
    }

    /// Takes the entry for `uri` out of the listing, if it is listed.
    fn take(&mut self, uri: &str) -> Option<Entry> {
        let position = *self.positions.get(uri)?;
        self.entries[position].take()
    }

    /// The entries nothing took, in listing order.
    fn into_remaining(self) -> Vec<FileItem> {
        let untaken = self.entries.into_iter().flatten();
        untaken.map(FileItem::new).collect()
    }
}

/// Removes `count` items starting at `start`.
fn remove_run(store: &gio::ListStore, start: u32, count: u32) {
    if count > 0 {
        store.splice(start, count, &[] as &[FileItem]);
    }
}

/// Estimates how many individual mutations (removals + replacements +
/// insertions) an in-place reconcile of `store` against `listing` would incur.
fn estimate_delta_cost(store: &gio::ListStore, listing: &NewListing) -> usize {
    let old_len = store.n_items() as usize;
    let new_len = listing.entries.len();
    let mut matched = 0usize;
    let mut changed = 0usize;
    for position in 0..store.n_items() {
        let item = store
            .item(position)
            .and_downcast::<FileItem>()
            .expect("tab stores hold FileItems");
        if let Some(entry) = listing.get(&item.entry().uri) {
            matched += 1;
            if entry != item.entry() {
                changed += 1;
            }
        }
    }
    let removed = old_len.saturating_sub(matched);
    let inserted = new_len.saturating_sub(matched);
    removed + changed + inserted
}

/// Replaces the entire `store` in a single `splice` so GTK receives one
/// `items-changed` notification instead of hundreds of individual mutations.
fn replace_all(store: &gio::ListStore, entries: Vec<Entry>) {
    let items: Vec<FileItem> = entries.into_iter().map(FileItem::new).collect();
    store.splice(0, store.n_items(), &items);
}

/// Makes `store` hold exactly `entries`, keeping the item objects of
/// entries that did not change when the delta is small, and falling back to a
/// single bulk `splice` when the change exceeds [`MAX_INLINE_DELTA_COST`] or
/// more than half of a bulk listing changes.
///
/// # Panics
///
/// If `store` holds anything but [`FileItem`]s; tab stores are made with
/// `gio::ListStore::new::<FileItem>()`.
pub(crate) fn update_in_place(store: &gio::ListStore, entries: Vec<Entry>) {
    let old_len = store.n_items() as usize;
    let new_len = entries.len();
    if old_len == 0 && new_len == 0 {
        return;
    }
    if old_len == 0 || new_len == 0 {
        replace_all(store, entries);
        return;
    }

    let mut listing = NewListing::new(entries);
    let delta_cost = estimate_delta_cost(store, &listing);
    let max_len = old_len.max(new_len);
    if delta_cost > MAX_INLINE_DELTA_COST || (max_len >= MIN_BULK_REPLACE_LEN && delta_cost * 2 > max_len) {
        let items = listing.into_remaining();
        store.splice(0, store.n_items(), &items);
        return;
    }

    // Walk from the end so removals never shift a position still to visit.
    // `gone_run` counts the gone items directly after `position`, so
    // neighbouring removals are merged into one change.
    let mut gone_run = 0;
    for position in (0..store.n_items()).rev() {
        let item = store
            .item(position)
            .and_downcast::<FileItem>()
            .expect("tab stores hold FileItems");
        let Some(entry) = listing.take(&item.entry().uri) else {
            gone_run += 1;
            continue;
        };
        remove_run(store, position + 1, gone_run);
        gone_run = 0;
        if entry != *item.entry() {
            store.splice(position, 1, &[FileItem::new(entry)]);
        }
    }
    remove_run(store, 0, gone_run);
    store.extend_from_slice(&listing.into_remaining());
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;
    use crate::folder_view::item::store_of_files;
    use crate::test_support::file_entry;

    fn items(store: &gio::ListStore) -> Vec<FileItem> {
        store
            .iter::<FileItem>()
            .map(|item| item.expect("the store is not changed while iterating"))
            .collect()
    }

    fn names(store: &gio::ListStore) -> Vec<String> {
        let mut names: Vec<String> = items(store)
            .iter()
            .map(|item| item.entry().name.clone())
            .collect();
        names.sort();
        names
    }

    /// parity: NAV-013
    #[test]
    fn a_reload_keeps_unchanged_items_as_the_same_objects() {
        let store = store_of_files(&["a.txt", "b.txt"]);
        let before = items(&store);
        update_in_place(&store, vec![file_entry("a.txt"), file_entry("b.txt")]);
        assert_eq!(items(&store), before, "unchanged rows keep their objects");
    }

    /// parity: NAV-013
    #[test]
    fn removed_entries_disappear_and_new_ones_are_added() {
        let store = store_of_files(&["a.txt", "b.txt", "c.txt", "d.txt"]);
        let kept = items(&store)[2].clone();
        update_in_place(&store, vec![file_entry("c.txt"), file_entry("e.txt")]);
        assert_eq!(names(&store), ["c.txt", "e.txt"]);
        assert!(items(&store).contains(&kept), "c.txt is still the same object");
    }

    #[test]
    fn changed_entries_are_replaced() {
        let store = store_of_files(&["a.txt"]);
        let before = items(&store);
        let mut changed = file_entry("a.txt");
        changed.size = Some(4096);
        update_in_place(&store, vec![changed]);
        let after = items(&store);
        assert_ne!(after, before, "a changed entry gets a new item");
        assert_eq!(after[0].entry().size, Some(4096));
    }

    #[test]
    fn an_empty_listing_empties_the_store() {
        let store = store_of_files(&["a.txt", "b.txt"]);
        update_in_place(&store, Vec::new());
        assert_eq!(store.n_items(), 0);
    }

    #[test]
    fn bulk_change_uses_single_splice_fast_path() {
        let initial_names: Vec<String> = (0..600).map(|i| format!("old_{i:04}.txt")).collect();
        let initial_refs: Vec<&str> = initial_names.iter().map(String::as_str).collect();
        let store = store_of_files(&initial_refs);

        let signals = Rc::new(Cell::new(0usize));
        let signals_clone = Rc::clone(&signals);
        store.connect_items_changed(move |_, _, _, _| {
            signals_clone.set(signals_clone.get() + 1);
        });

        let replacement: Vec<Entry> = (0..600).map(|i| file_entry(&format!("new_{i:04}.txt"))).collect();
        update_in_place(&store, replacement);

        assert_eq!(
            signals.get(),
            1,
            "bulk replace must emit a single items-changed signal"
        );
        assert_eq!(store.n_items(), 600);
        assert_eq!(names(&store)[0], "new_0000.txt");
        assert_eq!(names(&store)[599], "new_0599.txt");
    }

    #[test]
    fn majority_change_in_medium_list_uses_single_splice() {
        let initial_names: Vec<String> = (0..100).map(|i| format!("item_{i:03}.txt")).collect();
        let initial_refs: Vec<&str> = initial_names.iter().map(String::as_str).collect();
        let store = store_of_files(&initial_refs);

        let signals = Rc::new(Cell::new(0usize));
        let signals_clone = Rc::clone(&signals);
        store.connect_items_changed(move |_, _, _, _| {
            signals_clone.set(signals_clone.get() + 1);
        });

        // Keep 30 items, change 70 items (> 50% of 100).
        let updated: Vec<Entry> = (0..100)
            .map(|i| {
                let mut entry = file_entry(&format!("item_{i:03}.txt"));
                if i >= 30 {
                    entry.size = Some(8192);
                }
                entry
            })
            .collect();
        update_in_place(&store, updated);

        assert_eq!(
            signals.get(),
            1,
            "majority bulk delta must emit a single items-changed signal"
        );
        assert_eq!(store.n_items(), 100);
    }
}
