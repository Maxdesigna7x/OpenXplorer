// SPDX-License-Identifier: AGPL-3.0-only
//! The folder's items in the order it is sorted, as a list model.
//!
//! GTK's sort list model compares two items by calling back into the app
//! through multiple sorters, about two million times for 100,000 items, which
//! held the window for a third of a second each time it was sorted or
//! grouped, and twice for a new sort column. [`SortedItems`] works out what
//! each item sorts by once ([`super::sorters::sort`]) and sorts that. It
//! tells the views the same changes GTK's model does: the smallest range
//! holding everything that moved.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};

use super::sorters::{self, SortRules};
use crate::folder_view::filter::FilterState;
use crate::folder_view::item::FileItem;

/// How many times as many items the list holds as were added for each to
/// be put in its place by itself; more are sorted with the rest.
const FEW_ADDED: usize = 32;

mod imp {
    use std::cell::{Cell, OnceCell, RefCell};
    use std::rc::Rc;

    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use gtk::{gio, glib};

    use crate::folder_view::file_store::FileStore;
    use crate::folder_view::filter::FilterState;
    use crate::folder_view::item::FileItem;
    use crate::folder_view::model::sorters::SortRules;

    /// Private state of [`super::SortedItems`].
    #[derive(Debug, Default)]
    pub(crate) struct SortedItems {
        pub(super) rules: OnceCell<SortRules>,
        /// Optional shared filter predicate evaluated directly on `Entry`
        /// slices so `FileStore` stays virtualized even when filtering.
        pub(super) filter_state: OnceCell<Option<Rc<RefCell<FilterState>>>>,
        /// The underlying `FileStore` when `source` wraps one.
        pub(super) source_store: RefCell<Option<glib::WeakRef<FileStore>>>,
        /// Cached full sorted order of indices into `source_store` so filter
        /// changes can re-project visible rows without re-sorting.
        pub(super) full_order: RefCell<Option<Vec<u32>>>,
        /// The items in the order the source lists them (materialized fallback path).
        pub(super) listed: RefCell<Vec<FileItem>>,
        /// The same items in the order they are sorted (materialized fallback path).
        pub(super) sorted: RefCell<Vec<FileItem>>,
        /// Virtualized fast path: sorted & filtered `u32` indices into [`FileStore`],
        /// avoiding constructing 100,000 [`FileItem`] GObjects off-screen.
        pub(super) virtual_order: RefCell<Option<(glib::WeakRef<FileStore>, Vec<u32>)>>,
        /// Whether the items are sorted; until the rules are complete they
        /// keep the source's order.
        pub(super) sorts: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SortedItems {
        const NAME: &'static str = "OxSortedItems";
        type Type = super::SortedItems;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for SortedItems {}

    impl ListModelImpl for SortedItems {
        fn item_type(&self) -> glib::Type {
            FileItem::static_type()
        }

        fn n_items(&self) -> u32 {
            if let Some((_, indices)) = self.virtual_order.borrow().as_ref() {
                return super::as_position(indices.len());
            }
            super::as_position(self.sorted.borrow().len())
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let position = usize::try_from(position).ok()?;
            if let Some((weak_store, indices)) = self.virtual_order.borrow().as_ref() {
                let idx = *indices.get(position)? as usize;
                let store = weak_store.upgrade()?;
                return store.item_at(idx).map(Cast::upcast);
            }
            self.sorted.borrow().get(position).cloned().map(Cast::upcast)
        }
    }
}

glib::wrapper! {
    /// The items of a source list, sorted.
    pub(crate) struct SortedItems(ObjectSubclass<imp::SortedItems>)
        @implements gio::ListModel;
}

/// `count` as list models count: they hold at most `u32::MAX` items.
fn as_position(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// A position of a list model as an index.
fn as_index(position: u32) -> usize {
    usize::try_from(position).unwrap_or(usize::MAX)
}

impl SortedItems {
    /// The items of `source`, which `rules` will sort once
    /// [`SortedItems::sort`] is called.
    #[cfg(test)]
    pub(super) fn new(source: &impl IsA<gio::ListModel>, rules: SortRules) -> Self {
        Self::new_filtered(source, rules, None)
    }

    /// The items of `source`, sorted by `rules` and optionally filtered
    /// directly on `Entry` slices via `filter_state` to preserve virtualization.
    pub(super) fn new_filtered(
        source: &impl IsA<gio::ListModel>,
        rules: SortRules,
        filter_state: Option<Rc<RefCell<FilterState>>>,
    ) -> Self {
        let model: Self = glib::Object::new();
        model
            .imp()
            .rules
            .set(rules)
            .expect("a new model has no rules yet");
        model
            .imp()
            .filter_state
            .set(filter_state)
            .expect("a new model has no filter yet");
        source.as_ref().connect_items_changed(glib::clone!(
            #[weak]
            model,
            move |source, position, removed, added| model.follow(source, position, removed, added)
        ));
        model.follow(source.as_ref(), 0, 0, source.as_ref().n_items());
        model
    }

    fn rules(&self) -> &SortRules {
        self.imp().rules.get().expect("SortedItems::new sets the rules")
    }

    /// Visits each item's [`ox_core::entry::Entry`] in sorted display order
    /// without materializing [`FileItem`] GObjects on the virtualized fast path.
    pub(crate) fn for_each_entry(
        &self,
        mut visit: impl FnMut(usize, &ox_core::entry::Entry) -> std::ops::ControlFlow<()>,
    ) {
        if let Some((weak_store, indices)) = self.imp().virtual_order.borrow().as_ref() {
            if let Some(store) = weak_store.upgrade() {
                store.with_entries(|entries| {
                    for (pos, &idx) in indices.iter().enumerate() {
                        if let Some(entry) = entries.get(idx as usize) {
                            if visit(pos, entry).is_break() {
                                break;
                            }
                        }
                    }
                });
            }
            return;
        }
        let sorted = self.imp().sorted.borrow();
        for (pos, item) in sorted.iter().enumerate() {
            if visit(pos, item.entry()).is_break() {
                break;
            }
        }
    }

    /// Runs `read` with the items in order, without the object each lookup
    /// through the list model hands out.
    pub(crate) fn with_items<R>(&self, read: impl FnOnce(&[FileItem]) -> R) -> R {
        if let Some((weak_store, indices)) = self.imp().virtual_order.borrow().as_ref() {
            if let Some(store) = weak_store.upgrade() {
                let items: Vec<FileItem> = indices
                    .iter()
                    .filter_map(|&idx| store.item_at(idx as usize))
                    .collect();
                return read(&items);
            }
            return read(&[]);
        }
        read(&self.imp().sorted.borrow())
    }

    /// Sorts the items by the rules as they are now.
    pub(super) fn sort(&self) {
        let imp = self.imp();
        imp.sorts.set(true);
        imp.full_order.replace(None);
        let store = imp
            .source_store
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade);
        if let Some(store) = store {
            self.rebuild_from_store(&store);
            return;
        }
        let changed = sorters::sort(&mut imp.sorted.borrow_mut(), self.rules());
        if let Some((first, last)) = changed {
            let count = as_position(last + 1 - first);
            self.items_changed(as_position(first), count, count);
        }
    }

    /// Re-evaluates the shared [`FilterState`] over the current [`FileStore`],
    /// reusing the cached sort order on the virtualized fast path.
    pub(super) fn refilter(&self) {
        let imp = self.imp();
        let Some(store) = imp
            .source_store
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade)
        else {
            return;
        };
        let cached = imp.full_order.borrow().clone();
        if let Some(full) = cached {
            let visible = self.project_visible(&store, &full);
            let old_len = self.current_len();
            let new_len = visible.len();
            imp.virtual_order
                .replace(Some((store.downgrade(), visible)));
            if old_len > 0 || new_len > 0 {
                self.items_changed(0, as_position(old_len), as_position(new_len));
            }
            return;
        }
        self.rebuild_from_store(&store);
    }

    fn current_len(&self) -> usize {
        let imp = self.imp();
        imp.virtual_order
            .borrow()
            .as_ref()
            .map_or_else(|| imp.sorted.borrow().len(), |(_, v)| v.len())
    }

    fn project_visible(
        &self,
        store: &crate::folder_view::file_store::FileStore,
        full_order: &[u32],
    ) -> Vec<u32> {
        let filter_rc = self.imp().filter_state.get().and_then(Option::as_ref);
        let Some(filter_rc) = filter_rc else {
            return full_order.to_vec();
        };
        let filter = filter_rc.borrow();
        if filter.accepts_all() {
            return full_order.to_vec();
        }
        store.with_entries(|entries| {
            full_order
                .iter()
                .copied()
                .filter(|&idx| {
                    entries
                        .get(idx as usize)
                        .is_some_and(|entry| filter.matches_entry(entry))
                })
                .collect()
        })
    }

    fn rebuild_from_store(&self, store: &crate::folder_view::file_store::FileStore) {
        let imp = self.imp();
        let maybe_order = if imp.sorts.get() {
            store.with_entries(|entries| sorters::order_of_entries(entries, self.rules()))
        } else {
            Some((0..store.n_items()).collect())
        };
        if let Some(full) = maybe_order {
            let visible = self.project_visible(store, &full);
            let old_len = self.current_len();
            let new_len = visible.len();
            imp.listed.borrow_mut().clear();
            imp.sorted.borrow_mut().clear();
            imp.full_order.replace(Some(full));
            imp.virtual_order
                .replace(Some((store.downgrade(), visible)));
            if old_len > 0 || new_len > 0 {
                self.items_changed(0, as_position(old_len), as_position(new_len));
            }
            return;
        }
        // Fallback when rules need full FileItem (e.g., grouping): still filter
        // raw entries first so hidden/non-matching items are never materialized.
        let matching_indices: Vec<usize> = {
            let filter_rc = imp.filter_state.get().and_then(Option::as_ref);
            store.with_entries(|entries| match filter_rc {
                Some(filter_rc) => {
                    let filter = filter_rc.borrow();
                    if filter.accepts_all() {
                        (0..entries.len()).collect()
                    } else {
                        entries
                            .iter()
                            .enumerate()
                            .filter_map(|(i, entry)| filter.matches_entry(entry).then_some(i))
                            .collect()
                    }
                }
                None => (0..entries.len()).collect(),
            })
        };
        let old_len = self.current_len();
        let items: Vec<FileItem> = matching_indices
            .into_iter()
            .filter_map(|idx| store.item_at(idx))
            .collect();
        imp.full_order.replace(None);
        imp.virtual_order.replace(None);
        *imp.listed.borrow_mut() = items.clone();
        let mut sorted = items;
        if imp.sorts.get() {
            sorters::sort(&mut sorted, self.rules());
        }
        let new_len = sorted.len();
        *imp.sorted.borrow_mut() = sorted;
        if old_len > 0 || new_len > 0 {
            self.items_changed(0, as_position(old_len), as_position(new_len));
        }
    }

    /// Unwraps `source` to an unfiltered [`FileStore`] when eligible for the virtualized fast path.
    fn unfiltered_file_store(source: &gio::ListModel) -> Option<crate::folder_view::file_store::FileStore> {
        if let Some(store) = source.downcast_ref::<crate::folder_view::file_store::FileStore>() {
            return Some(store.clone());
        }
        let filter_model = source.downcast_ref::<gtk::FilterListModel>()?;
        if filter_model.filter().is_some() {
            return None;
        }
        filter_model
            .model()?
            .downcast::<crate::folder_view::file_store::FileStore>()
            .ok()
    }

    /// Takes in a change of the source.
    fn follow(&self, source: &gio::ListModel, position: u32, removed: u32, added: u32) {
        if removed == 0 && added == 0 {
            return;
        }
        let imp = self.imp();
        if let Some(store) = Self::unfiltered_file_store(source) {
            imp.source_store.replace(Some(store.downgrade()));
            self.rebuild_from_store(&store);
            return;
        }
        imp.source_store.replace(None);
        imp.full_order.replace(None);
        // Leaving virtualized mode (e.g., filter became active): clear virtual_order first.
        if let Some((_, old_indices)) = imp.virtual_order.take() {
            let old_len = old_indices.len();
            let all: Vec<FileItem> = (0..source.n_items())
                .filter_map(|p| source.item(p).and_downcast::<FileItem>())
                .collect();
            *imp.listed.borrow_mut() = all.clone();
            let mut sorted = all;
            if imp.sorts.get() {
                sorters::sort(&mut sorted, self.rules());
            }
            let new_len = sorted.len();
            *imp.sorted.borrow_mut() = sorted;
            self.items_changed(0, as_position(old_len), as_position(new_len));
            return;
        }
        let new: Vec<FileItem> = (position..position + added)
            .map(|position| {
                source
                    .item(position)
                    .and_downcast::<FileItem>()
                    .expect("folder models hold FileItems")
            })
            .collect();
        let start = as_index(position);
        let gone: Vec<FileItem> = imp
            .listed
            .borrow_mut()
            .splice(start..start + as_index(removed), new.iter().cloned())
            .collect();
        let (first, old_count, new_count) = {
            let mut sorted = imp.sorted.borrow_mut();
            let taken = take_out(&mut sorted, &gone);
            let kept = sorted.len();
            let put = if imp.sorts.get() {
                self.put_in(&mut sorted, new)
            } else {
                // Not sorted yet: the source's own order.
                let range = (!new.is_empty()).then(|| (start, start + new.len() - 1));
                sorted.splice(start..start, new);
                range
            };
            changed_range(taken, kept + gone.len(), put, sorted.len())
        };
        self.items_changed(as_position(first), as_position(old_count), as_position(new_count));
        // The removed items go only once the views let go of them.
        let_go(gone);
    }

    /// Puts `new` into `sorted` where they sort; the first and last
    /// positions they took.
    fn put_in(&self, sorted: &mut Vec<FileItem>, new: Vec<FileItem>) -> Option<(usize, usize)> {
        if new.is_empty() {
            return None;
        }
        let rules = self.rules();
        if new.len() * FEW_ADDED < sorted.len() {
            let mut range: Option<(usize, usize)> = None;
            let mut new = new;
            sorters::sort(&mut new, rules);
            for item in new {
                let place = sorted.partition_point(|other| {
                    sorters::compare(other, &item, rules) != std::cmp::Ordering::Greater
                });
                sorted.insert(place, item);
                // In order, so each goes in after the one before it.
                range = Some((range.map_or(place, |(first, _)| first), place));
            }
            return range;
        }
        let starts_empty = sorted.is_empty();
        let bulk_append = !starts_empty && new.len() > sorted.len().saturating_mul(4);
        let mut marked: HashSet<*const std::ffi::c_void> = HashSet::new();
        if !starts_empty && !bulk_append {
            marked.reserve(new.len());
            marked.extend(new.iter().map(address));
        }
        sorted.extend(new);
        sorters::sort(sorted, rules);
        if starts_empty || bulk_append {
            return Some((0, sorted.len() - 1));
        }
        let is_new = |item: &FileItem| marked.contains(&address(item));
        let first = sorted.iter().position(is_new)?;
        let last = sorted.iter().rposition(is_new)?;
        Some((first, last))
    }
}

/// Drops `items`, many of them a few at a time while the app is idle:
/// freeing 100,000 items at once held up leaving their folder for a tenth
/// of a second.
fn let_go(mut items: Vec<FileItem>) {
    /// How many items are freed at a time.
    const AT_ONCE: usize = 1024;

    if items.len() <= 4 * AT_ONCE {
        return;
    }
    glib::idle_add_local_full(glib::Priority::LOW, move || {
        items.truncate(items.len().saturating_sub(AT_ONCE));
        if items.is_empty() {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

/// What tells an item from every other one while it lives.
fn address(item: &FileItem) -> *const std::ffi::c_void {
    item.as_ptr().cast_const().cast()
}

/// Takes `gone` out of `sorted`; the first and last positions they had.
fn take_out(sorted: &mut Vec<FileItem>, gone: &[FileItem]) -> Option<(usize, usize)> {
    if gone.is_empty() {
        return None;
    }
    if gone.len() == sorted.len() {
        let last = sorted.len() - 1;
        sorted.clear();
        return Some((0, last));
    }
    if let [item] = gone {
        let place = sorted.iter().position(|other| other == item)?;
        sorted.remove(place);
        return Some((place, place));
    }
    // An item listed twice goes as often as it was removed.
    let mut left: HashMap<*const std::ffi::c_void, usize> = HashMap::with_capacity(gone.len());
    for item in gone {
        *left.entry(address(item)).or_default() += 1;
    }
    let mut range: Option<(usize, usize)> = None;
    let mut position = 0;
    sorted.retain(|item| {
        let goes = left.get_mut(&address(item)).is_some_and(|count| {
            let goes = *count > 0;
            *count = count.saturating_sub(1);
            goes
        });
        if goes {
            range = Some((range.map_or(position, |(first, _)| first), position));
        }
        position += 1;
        !goes
    });
    range
}

/// The smallest change that says what happened to a list of `old` items,
/// now `new`: its first position, and how many items it held and holds.
/// `taken` are the first and last old positions taken out, `put` the first
/// and last new positions put in.
fn changed_range(
    taken: Option<(usize, usize)>,
    old: usize,
    put: Option<(usize, usize)>,
    new: usize,
) -> (usize, usize, usize) {
    let first = match (taken, put) {
        (Some((taken, _)), Some((put, _))) => taken.min(put),
        (Some((first, _)), None) | (None, Some((first, _))) => first,
        (None, None) => return (0, 0, 0),
    };
    let after_taken = taken.map_or(usize::MAX, |(_, last)| old - 1 - last);
    let after_put = put.map_or(usize::MAX, |(_, last)| new - 1 - last);
    let after = after_taken.min(after_put);
    (first, old - after - first, new - after - first)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::folder_view::item::store_of_files;
    use crate::folder_view::sorting::{SortColumn, SortDirection};
    use crate::test_support::file_entry;

    /// A sorted model over `store`, and a copy of it kept only by the
    /// changes it reports.
    fn followed(store: &crate::folder_view::file_store::FileStore) -> (SortedItems, Rc<RefCell<Vec<FileItem>>>) {
        let rules = SortRules::default();
        rules
            .columns
            .replace(vec![(SortColumn::Name, SortDirection::Ascending)]);
        let model = SortedItems::new(store, rules);
        model.sort();
        let copy = Rc::new(RefCell::new(model.with_items(<[FileItem]>::to_vec)));
        let kept = Rc::clone(&copy);
        model.connect_items_changed(move |model, position, removed, added| {
            let new = (position..position + added).map(|position| {
                let item = model.item(position).and_downcast::<FileItem>();
                item.expect("the change is in the list")
            });
            let start = as_index(position);
            kept.borrow_mut()
                .splice(start..start + as_index(removed), new.collect::<Vec<_>>());
        });
        (model, copy)
    }

    fn names(items: &[FileItem]) -> Vec<String> {
        items.iter().map(|item| item.entry().name.clone()).collect()
    }

    /// Whatever the source changes, the items stay sorted and the changes
    /// reported lead a view from the old order to the new one.
    ///
    /// parity: VIEW-015
    #[gtk::test]
    fn the_changes_reported_lead_to_the_sorted_items() {
        let store = store_of_files(&["d.txt", "b.txt", "file 10.txt", "file 2.txt"]);
        let (model, copy) = followed(&store);
        let check = |expected: &[&str]| {
            assert_eq!(model.with_items(names), expected);
            assert_eq!(names(&copy.borrow()), expected);
            assert_eq!(model.n_items(), as_position(expected.len()));
        };
        check(&["b.txt", "d.txt", "file 2.txt", "file 10.txt"]);

        store.append(&FileItem::new(file_entry("c.txt")));
        check(&["b.txt", "c.txt", "d.txt", "file 2.txt", "file 10.txt"]);
        store.remove(1);
        check(&["c.txt", "d.txt", "file 2.txt", "file 10.txt"]);
        let both = [
            FileItem::new(file_entry("z.txt")),
            FileItem::new(file_entry("a.txt")),
        ];
        store.splice(0, 2, &both);
        check(&["a.txt", "c.txt", "file 2.txt", "z.txt"]);
        store.items_changed(0, 1, 1);
        check(&["a.txt", "c.txt", "file 2.txt", "z.txt"]);
        store.remove_all();
        check(&[]);
        store.extend_from_slice(&both);
        check(&["a.txt", "z.txt"]);
    }

    /// Few items added to many are put in their places one by one, and
    /// end where sorting everything puts them.
    #[gtk::test]
    fn a_few_new_items_go_where_sorting_puts_them() {
        let many: Vec<String> = (0..500)
            .map(|number| format!("file {}.txt", number * 2))
            .collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let store = store_of_files(&many);
        let (model, copy) = followed(&store);
        for name in ["file 7.txt", "file 999.txt", "a", "z"] {
            store.append(&FileItem::new(file_entry(name)));
        }
        store.extend_from_slice(&[
            FileItem::new(file_entry("file 501.txt")),
            FileItem::new(file_entry("file 3.txt")),
        ]);
        let shown = model.with_items(names);
        assert_eq!(names(&copy.borrow()), shown);
        model.sort();
        assert_eq!(model.with_items(names), shown);
        assert_eq!(shown.len(), 506);
        assert_eq!(shown[0], "a");
    }
}
