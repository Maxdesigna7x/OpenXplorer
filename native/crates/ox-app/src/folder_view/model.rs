// SPDX-License-Identifier: AGPL-3.0-only
//! The list models behind both views: filter, sort and selection.
//!
//! Each tab owns a `gio::ListStore` of [`FileItem`]s; the folder view shows
//! the active tab's store through one filter model (hidden items and the
//! search box), one pure-Rust sorted model ([`SortedItems`]: folders first,
//! then the chosen column in natural order, ties by name ascending, as
//! `filtered()` in app.js) and one multi-selection shared by the details and
//! icon views.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gio, glib};
use ox_core::search::SearchFacets;

use crate::folder_view::details::GroupTitle;
use crate::folder_view::file_store::FileStore;
use crate::folder_view::filter::{ChooserListing, FilterState};
use crate::folder_view::grid::CollapsedGroups;
use crate::folder_view::groups::{GroupClocks, Grouping};
use crate::folder_view::item::FileItem;
use crate::folder_view::sort_roles::SortRole;
use crate::folder_view::sorting::{SortColumn, SortDirection};
use crate::folder_view::tree::FolderTree;

mod sorted_items;
mod sorters;

use sorted_items::SortedItems;
pub(crate) use sorters::column_sorter;
use sorters::{as_item, item_sorter, SortOptions, SortRules};

/// Counts for the status bar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SelectionSummary {
    /// Selected items.
    pub count: u32,
    /// Total size of the selected files (folders count as 0).
    pub bytes: u64,
    /// Something is selected and every selected item is a file with a
    /// known size, so Windows Explorer's status bar gives their size.
    pub all_files: bool,
}

impl SelectionSummary {
    /// The counts of `items`.
    fn of(items: &[FileItem]) -> Self {
        let mut summary = Self {
            all_files: true,
            ..Self::default()
        };
        for item in items {
            summary.count += 1;
            match item.file_size() {
                Some(size) => summary.bytes += size,
                None => summary.all_files = false,
            }
        }
        summary.all_files &= summary.count > 0;
        summary
    }
}

/// The selected items in display order, with their counts.
#[derive(Debug)]
struct SelectedItems {
    items: Vec<FileItem>,
    summary: SelectionSummary,
}

/// The positions in `bitset`, ascending.
fn positions_in(bitset: &gtk::Bitset) -> Vec<u32> {
    let Some((rest, first)) = gtk::BitsetIter::init_first(bitset) else {
        return Vec::new();
    };
    let mut positions = Vec::with_capacity(usize::try_from(bitset.size()).unwrap_or(0));
    positions.push(first);
    positions.extend(rest);
    positions
}

/// The sorter of expanded folders' contents, once there is one, shared
/// with the tree that lists them.
pub(crate) type ItemSorter = Rc<RefCell<Option<gtk::CustomSorter>>>;

/// Whether the items need filtering at all: something narrows them beyond
/// hidden files, or a hidden item is listed while hidden files are not
/// shown.
///
/// GTK's filter model with no filter hands its items through as they are.
/// With a filter, finding the nth shown item searches a bitset, which every
/// lookup pays: sorting 100,000 items, selecting all of them or adding a
/// batch of a listing then cost tenths of a second more. Most large
/// folders hold no hidden files, so most of the time no filter is needed.
fn needs_filter(state: &FilterState, has_hidden: bool) -> bool {
    state.narrows() || (has_hidden && !state.shows_hidden())
}

/// Whether any of the `count` items of `store` from `position` is hidden.
fn any_hidden(store: &FileStore, position: u32, count: u32) -> bool {
    store.any_hidden_in(position, count)
}

/// Whether `column_sorter` is a details view's sorter with no column.
fn is_cleared(column_sorter: &gtk::Sorter) -> bool {
    column_sorter
        .downcast_ref::<gtk::ColumnViewSorter>()
        .is_some_and(|sorter| sorter.n_sort_columns() == 0)
}

/// The columns a details view is sorted by, the one chosen last first;
/// none while it is unsorted or `column_sorter` is not its sorter.
fn sorted_columns(column_sorter: &gtk::Sorter) -> Vec<(SortColumn, SortDirection)> {
    let Some(sorter) = column_sorter.downcast_ref::<gtk::ColumnViewSorter>() else {
        return Vec::new();
    };
    (0..sorter.n_sort_columns())
        .filter_map(|position| {
            let (column, sort_type) = sorter.nth_sort_column(position);
            let column = SortColumn::from_key(&column?.id()?)?;
            Some((column, SortDirection::from_sort_type(sort_type)))
        })
        .collect()
}

/// Filter, sort and selection over the active tab's store.
#[derive(Debug)]
pub(crate) struct FolderModel {
    /// Shared with the filter's callback, which GTK calls with no access
    /// to the model.
    filter_state: Rc<RefCell<FilterState>>,
    filter: gtk::CustomFilter,
    filter_model: gtk::FilterListModel,
    sort_model: SortedItems,
    /// The sorted items with expanded folders' contents (VIEW-035).
    tree: FolderTree,
    selection: gtk::MultiSelection,
    rules: SortRules,
    /// Sorts the contents of expanded folders: folders first, role or
    /// column, and name tie-break; created once `attach_column_sorter`
    /// supplies the details view's sorter.
    item_sorter: ItemSorter,
    /// The groups collapsed under their headings, shared by the views
    /// (VIEW-022).
    collapsed: CollapsedGroups,
    /// The store shown, whose collapsed groups stay while it does.
    store: RefCell<Option<glib::WeakRef<FileStore>>>,
    /// The selected items, once looked up; forgotten when the selection or
    /// the items change.
    selected: Rc<RefCell<Option<Rc<SelectedItems>>>>,
    /// Whether the store shown holds a hidden item, and the handler that
    /// keeps that up to date as items are added.
    hidden: Rc<Cell<bool>>,
    hidden_watch: RefCell<Option<(glib::WeakRef<FileStore>, glib::SignalHandlerId)>>,
}

impl FolderModel {
    /// Empty models; [`FolderModel::set_store`] shows a tab's items.
    pub(crate) fn new() -> Self {
        let filter_state = Rc::new(RefCell::new(FilterState::default()));
        let state = Rc::clone(&filter_state);
        let filter = gtk::CustomFilter::new(move |object| {
            let item = as_item(object);
            let state = state.borrow();
            state.accepts(item.lowercase_name(), item.visibility())
                && state.passes_facets(item.entry())
                && state.passes_chooser(item.entry())
        });
        let filter_model = gtk::FilterListModel::new(None::<FileStore>, None::<gtk::Filter>);
        let rules = SortRules::default();
        let sort_model = SortedItems::new(&filter_model, rules.clone());
        let item_sorter = ItemSorter::default();
        let tree = FolderTree::new(&sort_model, &item_sorter, &filter);
        // Folders do not expand yet, so the selection shows the sorted items directly.
        let selection = gtk::MultiSelection::new(Some(sort_model.clone()));
        // Connected first, so the window's handlers, which run after, never
        // read the selection of before the change.
        let selected: Rc<RefCell<Option<Rc<SelectedItems>>>> = Rc::default();
        let forget = Rc::clone(&selected);
        selection.connect_selection_changed(move |_, _, _| {
            forget.replace(None);
        });
        let forget = Rc::clone(&selected);
        selection.connect_items_changed(move |_, _, _, _| {
            forget.replace(None);
        });
        Self {
            filter_state,
            filter,
            filter_model,
            sort_model,
            tree,
            selection,
            rules,
            item_sorter,
            collapsed: CollapsedGroups::default(),
            store: RefCell::default(),
            selected,
            hidden: Rc::default(),
            hidden_watch: RefCell::default(),
        }
    }

    /// Completes the sorter once the details view exists: folders first,
    /// then a further sort key while one is chosen, then `column_sorter`
    /// (the column view's sorter, which applies the chosen direction), then
    /// names ascending.
    pub(crate) fn attach_column_sorter(&self, column_sorter: &gtk::Sorter) {
        let rules = self.rules.clone();
        let follow = move |column_sorter: &gtk::Sorter| {
            let columns = sorted_columns(column_sorter);
            rules.columns.replace(columns);
        };
        follow(column_sorter);

        let sorter = item_sorter(&self.rules.options, column_sorter.clone());
        self.item_sorter.replace(Some(sorter.clone()));
        self.sort_model.sort();

        let options = Rc::clone(&self.rules.options);
        let sort_model = self.sort_model.downgrade();
        column_sorter.connect_changed(move |column_sorter, _| {
            let sorts_by_columns = options.get().role.is_none();
            // Sorting by another column clears the old one first: the
            // items are sorted once, by the new one.
            if sorts_by_columns && is_cleared(column_sorter) {
                return;
            }
            follow(column_sorter);
            if sorts_by_columns {
                if let Some(sort_model) = sort_model.upgrade() {
                    sort_model.sort();
                }
                sorter.changed(gtk::SorterChange::Different);
            }
        });
    }

    /// Lists folders before files when `first`, else among them.
    pub(crate) fn set_folders_first(&self, first: bool) {
        self.change_item_sort_options(|options| options.folders_first = first);
    }

    /// Whether folders are listed before files.
    pub(crate) fn folders_first(&self) -> bool {
        self.rules.options.get().folders_first
    }

    /// Sorts by a further key and direction, or by the details view's
    /// column again with `None`.
    pub(crate) fn set_sort_role(&self, role: Option<(SortRole, SortDirection)>) {
        self.change_item_sort_options(|options| options.role = role);
    }

    /// The further key the model sorts by, if one is chosen.
    pub(crate) fn sort_role(&self) -> Option<(SortRole, SortDirection)> {
        self.rules.options.get().role
    }

    /// Groups the items by `grouping`, or stops grouping them with
    /// `None`. Dates are grouped by the periods as of now.
    pub(crate) fn set_grouping(&self, grouping: Option<Grouping>) {
        let grouping = grouping.and_then(|grouping| Some((grouping, GroupClocks::now()?)));
        let was_grouped = self.rules.options.get().grouping.is_some();
        if self.grouping() != grouping.map(|(grouping, _)| grouping) {
            // Other groups: none of them is collapsed.
            self.collapsed.borrow_mut().clear();
        }
        let mut options = self.rules.options.get();
        options.grouping = grouping;
        if options == self.rules.options.get() {
            return;
        }
        let selected = self.selected_uris();
        self.rules.options.set(options);
        self.sort_model.sort();
        if grouping.is_some() != was_grouped {
            // GTK 4.14's tree list passes no groups through, so grouped
            // items are shown without it, and folders do not expand.
            if grouping.is_some() {
                self.tree.set_expandable(false);
            }
            self.selection.set_model(Some(&self.shown_items()));
        }
        self.select_uris(&selected);
    }

    /// Lets folders expand in place (VIEW-035), or stops them, keeping the
    /// selection: while they may, the selection shows the tree of the
    /// sorted items and the expanded folders' contents, else the sorted
    /// items themselves.
    pub(crate) fn set_expandable(&self, expandable: bool) {
        if self.tree.is_expandable() == expandable {
            return;
        }
        let selected = self.selected_uris();
        self.tree.set_expandable(expandable);
        self.selection.set_model(Some(&self.shown_items()));
        self.select_uris(&selected);
    }

    /// What the selection shows: the tree while folders may expand and the
    /// items are not grouped, else the sorted items.
    fn shown_items(&self) -> gio::ListModel {
        match self.tree.model() {
            Some(tree) if self.grouping().is_none() => tree.upcast(),
            _ => self.sort_model.clone().upcast(),
        }
    }

    /// Whether the items are grouped and the day has changed since they
    /// were, so "Today" and the other periods must count from the new day:
    /// setting the same grouping again groups them anew.
    pub(crate) fn day_changed(&self) -> bool {
        let Some((_, clocks)) = self.rules.options.get().grouping else {
            return false;
        };
        GroupClocks::now().is_some_and(|now| now != clocks)
    }

    /// What the items are grouped by, if they are grouped.
    pub(crate) fn grouping(&self) -> Option<Grouping> {
        self.rules.options.get().grouping.map(|(grouping, _)| grouping)
    }

    /// Names the group an item is in, while the items are grouped.
    pub(crate) fn group_titles(&self) -> GroupTitle {
        let options = Rc::clone(&self.rules.options);
        Rc::new(move |item| {
            let (grouping, clocks) = options.get().grouping?;
            Some(item.group_in(grouping, &clocks).title)
        })
    }

    /// Expands every collapsed group while `store` is the one shown, as
    /// it is about to list another folder.
    pub(crate) fn expand_groups_of(&self, store: &FileStore) {
        let shown = self.store.borrow().as_ref().and_then(glib::WeakRef::upgrade);
        if shown.as_ref() == Some(store) {
            self.collapsed.borrow_mut().clear();
        }
    }

    /// The titles of the groups collapsed under their headings.
    pub(crate) fn collapsed_groups(&self) -> &CollapsedGroups {
        &self.collapsed
    }

    /// Applies `change` to the sort options and sorts again once when they
    /// changed.
    fn change_item_sort_options(&self, change: impl FnOnce(&mut SortOptions)) {
        let mut options = self.rules.options.get();
        change(&mut options);
        if options == self.rules.options.get() {
            return;
        }
        self.rules.options.set(options);
        // Not before the details view's sorter arrived.
        if let Some(sorter) = self.item_sorter.borrow().as_ref() {
            self.sort_model.sort();
            sorter.changed(gtk::SorterChange::Different);
        }
    }

    /// The selection model both views display.
    pub(crate) fn selection(&self) -> &gtk::MultiSelection {
        &self.selection
    }

    /// The sorted, filtered items in display order, without the contents
    /// of expanded folders.
    #[cfg(test)]
    pub(crate) fn sorted(&self) -> &SortedItems {
        &self.sort_model
    }

    /// The folders that expand in place in the details view.
    pub(crate) fn tree(&self) -> &FolderTree {
        &self.tree
    }

    /// True when `store` is already the active store mounted on `filter_model`.
    pub(crate) fn shows_store(&self, store: &FileStore) -> bool {
        let shown = self.store.borrow().as_ref().and_then(glib::WeakRef::upgrade);
        shown.as_ref() == Some(store) && self.filter_model.model().is_some()
    }

    /// Shows another tab's items, with no folder expanded and, unless the
    /// store is the one shown, no group collapsed: Windows keeps groups
    /// collapsed only while the folder stays open.
    pub(crate) fn set_store(&self, store: Option<&FileStore>) {
        let shown = self.store.borrow().as_ref().and_then(glib::WeakRef::upgrade);
        if shown.as_ref() == store && self.filter_model.model().is_some() == store.is_some() {
            return;
        }
        if shown.as_ref() != store {
            self.collapsed.borrow_mut().clear();
            self.store.replace(store.map(ObjectExt::downgrade));
        }
        self.tree.collapse_all();
        let watched = self
            .hidden_watch
            .borrow()
            .as_ref()
            .and_then(|(store, _)| store.upgrade());
        if watched.as_ref() != store {
            self.watch_hidden(store);
        }
        self.filter_model.set_model(store);
    }

    /// Follows whether `store` holds a hidden item, giving the filter model
    /// its filter when one arrives ([`needs_filter`]).
    fn watch_hidden(&self, store: Option<&FileStore>) {
        if let Some((old, handler)) = self.hidden_watch.take() {
            if let Some(old) = old.upgrade() {
                old.disconnect(handler);
            }
        }
        let has_hidden = store.is_some_and(|store| any_hidden(store, 0, store.n_items()));
        self.hidden.set(has_hidden);
        let needed = needs_filter(&self.filter_state.borrow(), has_hidden);
        if needed != self.filter_model.filter().is_some() {
            // Let go of the old store first, so it is not filtered again
            // on its way out.
            self.filter_model.set_model(None::<&FileStore>);
            self.apply_filter_need();
        }
        let Some(store) = store else { return };
        // The filter model takes the store first, so its handler runs
        // before this one.
        self.filter_model.set_model(Some(store));
        let hidden = Rc::clone(&self.hidden);
        let state = Rc::clone(&self.filter_state);
        let filter_model = self.filter_model.clone();
        let filter = self.filter.clone();
        let handler = store.connect_items_changed(move |store, position, _, added| {
            if !hidden.get() && any_hidden(store, position, added) {
                hidden.set(true);
                if needs_filter(&state.borrow(), true) {
                    filter_model.set_filter(Some(&filter));
                }
            } else if hidden.get() && store.n_items() == 0 {
                // Emptied to list another folder in the same tab.
                hidden.set(false);
                if !needs_filter(&state.borrow(), false) {
                    filter_model.set_filter(None::<&gtk::Filter>);
                }
            }
        });
        self.hidden_watch.replace(Some((store.downgrade(), handler)));
    }

    /// Gives the items the filter before hidden items are added to
    /// `store`, while it is the store shown, so they are never handed
    /// through even for a moment.
    pub(crate) fn expect_hidden_items(&self, store: &FileStore) {
        let watched = self
            .hidden_watch
            .borrow()
            .as_ref()
            .and_then(|(store, _)| store.upgrade());
        if watched.as_ref() == Some(store) && !self.hidden.get() {
            self.hidden.set(true);
            self.apply_filter_need();
        }
    }

    /// Gives the filter model its filter while items must be left out, and
    /// none while every item is shown.
    fn apply_filter_need(&self) {
        let needed = needs_filter(&self.filter_state.borrow(), self.hidden.get());
        if needed != self.filter_model.filter().is_some() {
            self.filter_model.set_filter(needed.then_some(&self.filter));
        }
    }

    /// Items shown (after filtering), expanded folders' contents included.
    pub(crate) fn n_items(&self) -> u32 {
        self.selection.n_items()
    }

    /// How many of `store`'s items the folder lists, searched or not: the
    /// hidden ones count only while hidden files are shown, as the Python
    /// backend lists them (`enumerate_folder(uri, showHidden)`).
    pub(crate) fn listed_count(&self, store: &FileStore) -> u32 {
        let filter = self.filter_state.borrow();
        let hides_nothing = filter.shows_hidden() || (self.shows_store(store) && !self.hidden.get());
        if hides_nothing && filter.passes_every_entry() {
            return store.n_items();
        }
        let listed = store.with_entries(|entries| {
            entries
                .iter()
                .filter(|entry| {
                    let visibility = if entry.is_hidden {
                        crate::folder_view::filter::Visibility::Hidden
                    } else {
                        crate::folder_view::filter::Visibility::Visible
                    };
                    filter.lists(visibility) && filter.passes_chooser(entry)
                })
                .count()
        });
        u32::try_from(listed).unwrap_or(u32::MAX)
    }

    /// The item at a display position.
    pub(crate) fn item(&self, position: u32) -> Option<FileItem> {
        self.selection.item(position).and_downcast::<FileItem>()
    }

    /// Runs `read` with the shown items in display order. While folders
    /// may not expand they are read where the sorted list keeps them:
    /// looking 100,000 of them up one by one takes longer than most of
    /// what is done with them.
    pub(crate) fn with_shown_items<R>(&self, read: impl FnOnce(&[FileItem]) -> R) -> R {
        if self.selection.model().as_ref() == Some(self.sort_model.upcast_ref()) {
            return self.sort_model.with_items(read);
        }
        let items: Vec<FileItem> = (0..self.n_items())
            .filter_map(|position| self.item(position))
            .collect();
        read(&items)
    }

    /// Visits each shown item's [`ox_core::entry::Entry`] in display order
    /// without materializing off-screen [`FileItem`] GObjects.
    pub(crate) fn for_each_shown_entry(
        &self,
        mut visit: impl FnMut(usize, &ox_core::entry::Entry) -> std::ops::ControlFlow<()>,
    ) {
        if self.selection.model().as_ref() == Some(self.sort_model.upcast_ref()) {
            self.sort_model.for_each_entry(visit);
            return;
        }
        for pos in 0..self.n_items() {
            if let Some(item) = self.item(pos) {
                if visit(pos as usize, item.entry()).is_break() {
                    break;
                }
            }
        }
    }

    /// The display position of the item at `uri`, if it is shown.
    pub(crate) fn position_of_uri(&self, uri: &str) -> Option<u32> {
        let mut found = None;
        self.for_each_shown_entry(|pos, entry| {
            if entry.uri == uri {
                found = u32::try_from(pos).ok();
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        });
        found
    }

    /// The display name at a position, or `None` past the end.
    pub(crate) fn name_at(&self, position: u32) -> Option<String> {
        let item = self.item(position)?;
        Some(item.entry().name.clone())
    }

    /// Sets the search text; returns true when the shown items changed.
    pub(crate) fn set_query(&self, query: &str) -> bool {
        let change = self.filter_state.borrow_mut().set_query_change(query);
        if let Some(change) = change {
            let was_filtering = self.filter_model.filter().is_some();
            self.apply_filter_need();
            let is_filtering = self.filter_model.filter().is_some();
            if (was_filtering && is_filtering) || self.tree.model().is_some() {
                self.filter.changed(change);
            }
            true
        } else {
            false
        }
    }

    /// Sets the search options chosen (SRCH-037, SRCH-043) and typed
    /// (SRCH-044); returns true when they changed.
    pub(crate) fn set_facets(&self, facets: SearchFacets, typed: SearchFacets) -> bool {
        self.update_filter(|state| state.set_facets(facets, typed))
    }

    /// Whether hidden items are shown.
    pub(crate) fn shows_hidden(&self) -> bool {
        self.filter_state.borrow().shows_hidden()
    }

    /// Shows or hides hidden items; returns true when that changed.
    pub(crate) fn set_show_hidden(&self, show: bool) -> bool {
        self.update_filter(|state| state.set_show_hidden(show))
    }

    /// Narrows the items as a file dialog asks (INT-032); returns true
    /// when the shown items changed.
    pub(crate) fn set_chooser_listing(&self, listing: ChooserListing) -> bool {
        self.update_filter(|state| state.set_chooser(listing))
    }

    /// Applies `update` to the filter state and, when it reports a change,
    /// filters the items again. Returns what `update` returned.
    fn update_filter(&self, update: impl FnOnce(&mut FilterState) -> bool) -> bool {
        // The borrow ends with this statement: filtering again calls the
        // filter's callback, which borrows the state too.
        let changed = update(&mut self.filter_state.borrow_mut());
        if changed {
            let was_filtering = self.filter_model.filter().is_some();
            self.apply_filter_need();
            let is_filtering = self.filter_model.filter().is_some();
            if (was_filtering && is_filtering) || self.tree.model().is_some() {
                self.filter.changed(gtk::FilterChange::Different);
            }
        }
        changed
    }

    /// Number of selected items in O(1) without allocating or cloning GObjects.
    pub(crate) fn selected_count(&self) -> u32 {
        u32::try_from(self.selection.selection().size()).unwrap_or(u32::MAX)
    }

    /// Display positions of the selected items, ascending.
    pub(crate) fn selected_positions(&self) -> Vec<u32> {
        positions_in(&self.selection.selection())
    }

    /// The selected items and their summary, looked up again only after
    /// the selection or the items changed.
    fn selected(&self) -> Rc<SelectedItems> {
        if let Some(selected) = self.selected.borrow().as_ref() {
            return Rc::clone(selected);
        }
        let positions = self.selected_positions();
        let items: Vec<FileItem> = if positions.is_empty() {
            Vec::new()
        } else {
            positions
                .into_iter()
                .filter_map(|pos| self.item(pos))
                .collect()
        };
        let selected = Rc::new(SelectedItems {
            summary: SelectionSummary::of(&items),
            items,
        });
        self.selected.replace(Some(Rc::clone(&selected)));
        selected
    }

    /// Runs `read` with the selected items in display order without cloning
    /// the cached `Vec<FileItem>`.
    pub(crate) fn with_selected_items<R>(&self, read: impl FnOnce(&[FileItem]) -> R) -> R {
        let selected = self.selected();
        read(&selected.items)
    }

    /// The selected items in display order.
    pub(crate) fn selected_items(&self) -> Vec<FileItem> {
        self.selected().items.clone()
    }

    /// The first selected position, if any.
    pub(crate) fn first_selected(&self) -> Option<u32> {
        let bitset = self.selection.selection();
        if bitset.is_empty() {
            return None;
        }
        Some(bitset.minimum())
    }

    /// Count and size of the selection, cached until the selection or items change.
    pub(crate) fn summary(&self) -> SelectionSummary {
        self.selected().summary
    }

    /// Returns true if any selected item matches `predicate`, stopping at the first match.
    pub(crate) fn any_selected(&self, predicate: impl FnMut(&FileItem) -> bool) -> bool {
        if let Some(selected) = self.selected.borrow().as_ref() {
            return selected.items.iter().any(predicate);
        }
        let bitset = self.selection.selection();
        if bitset.is_empty() {
            return false;
        }
        let mut predicate = predicate;
        let Some((mut iter, first)) = gtk::BitsetIter::init_first(&bitset) else {
            return false;
        };
        if self.item(first).as_ref().is_some_and(&mut predicate) {
            return true;
        }
        while let Some(pos) = iter.next() {
            if self.item(pos).as_ref().is_some_and(&mut predicate) {
                return true;
            }
        }
        false
    }

    /// Selects only `position`.
    pub(crate) fn select_only(&self, position: u32) {
        self.selection.select_item(position, true);
    }

    /// Selects exactly the items at `positions`.
    pub(crate) fn select_positions(&self, positions: &[u32]) {
        let selected = gtk::Bitset::new_empty();
        for &position in positions {
            selected.add(position);
        }
        let everything = gtk::Bitset::new_range(0, self.n_items());
        self.selection.set_selection(&selected, &everything);
    }

    /// Selects every shown item.
    pub(crate) fn select_all(&self) {
        self.selection.select_all();
    }

    /// Clears the selection.
    pub(crate) fn select_none(&self) {
        self.selection.unselect_all();
    }

    /// Selects exactly the items that were not selected.
    pub(crate) fn invert_selection(&self) {
        let count = self.n_items();
        let everything = gtk::Bitset::new_range(0, count);
        let inverted = gtk::Bitset::new_range(0, count);
        inverted.subtract(&self.selection.selection());
        self.selection.set_selection(&inverted, &everything);
    }

    /// URIs of the selected items, in display order.
    pub(crate) fn selected_uris(&self) -> Vec<String> {
        self.selected()
            .items
            .iter()
            .map(|item| item.entry().uri.clone())
            .collect()
    }

    /// Selects exactly the items whose URIs are in `uris` (after a tab
    /// switch or a reload). URIs that are not listed are ignored.
    ///
    /// One pass over the rows with a set lookup: a whole selected folder of
    /// 20,000 photos is restored in milliseconds, not seconds.
    pub(crate) fn select_uris(&self, uris: &[String]) {
        if uris.is_empty() {
            self.select_none();
            return;
        }
        let wanted: HashSet<&str> = uris.iter().map(String::as_str).collect();
        let selected = gtk::Bitset::new_empty();
        let count = self.n_items();
        self.for_each_shown_entry(|index, entry| {
            if wanted.contains(entry.uri.as_str()) {
                if let Ok(position) = u32::try_from(index) {
                    selected.add(position);
                }
            }
            std::ops::ControlFlow::Continue(())
        });
        let everything = gtk::Bitset::new_range(0, count);
        self.selection.set_selection(&selected, &everything);
    }
}

impl Default for FolderModel {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder_view::item::store_of_files;
    use crate::test_support::file_entry;

    /// A model showing a tab's store of files called `names`, and the store.
    fn model_with(names: &[&str]) -> (FolderModel, FileStore) {
        let store = store_of_files(names);
        let model = FolderModel::new();
        model.set_store(Some(&store));
        (model, store)
    }

    fn uri(name: &str) -> String {
        file_entry(name).uri
    }

    fn sorted_selection(model: &FolderModel) -> Vec<String> {
        let mut selected = model.selected_uris();
        selected.sort();
        selected
    }

    /// parity: NAV-014
    #[gtk::test]
    fn restoring_a_selection_selects_exactly_the_listed_uris() {
        let (model, _store) = model_with(&["a.txt", "b.txt", "c.txt"]);
        let saved = [uri("c.txt"), uri("a.txt"), uri("gone.txt"), uri("a.txt")];
        model.select_uris(&saved);
        assert_eq!(sorted_selection(&model), [uri("a.txt"), uri("c.txt")]);
    }

    #[gtk::test]
    fn restoring_an_empty_selection_clears_it() {
        let (model, _store) = model_with(&["a.txt", "b.txt"]);
        model.select_all();
        model.select_uris(&[]);
        assert!(model.selected_uris().is_empty());
    }

    #[gtk::test]
    fn the_folder_counts_hidden_items_only_while_they_are_shown() {
        let (model, store) = model_with(&["a.txt", "b.txt"]);
        let mut cache = file_entry(".cache");
        cache.is_hidden = true;
        store.append(&FileItem::new(cache));
        model.set_query("a.txt");
        assert_eq!(
            model.listed_count(&store),
            2,
            "a search does not change the count"
        );
        model.set_show_hidden(true);
        assert_eq!(model.listed_count(&store), 3);
    }

    /// GTK's filter and sort models keep their result: setting the same
    /// words or hidden flag again recomputes nothing, as app.js memoised
    /// `filtered()`, and only a real change filters again.
    ///
    /// parity: PERF-004
    #[gtk::test]
    fn the_shown_items_are_recomputed_only_when_their_inputs_change() {
        let (model, _store) = model_with(&["a.txt", "b.txt", "report.txt"]);
        model.set_query("report");
        let changes = Rc::new(std::cell::Cell::new(0));
        let counter = Rc::clone(&changes);
        model
            .sorted()
            .connect_items_changed(move |_, _, _, _| counter.set(counter.get() + 1));
        let first = model.item(0);

        assert!(!model.set_query("  Report "), "the same words");
        assert!(!model.set_show_hidden(false), "the same hidden flag");
        assert_eq!(changes.get(), 0);
        assert_eq!(model.item(0), first, "the kept rows are reused");

        assert!(model.set_query("a"));
        assert!(changes.get() > 0);
        assert_eq!(model.n_items(), 1);
    }

    #[gtk::test]
    fn a_position_past_the_end_has_no_name() {
        let (model, _store) = model_with(&["a.txt", "b.txt"]);
        assert_eq!(model.name_at(1).as_deref(), Some("b.txt"));
        assert_eq!(model.name_at(2), None);
    }

    /// parity: NAV-014
    #[gtk::test]
    fn a_whole_selected_folder_is_restored() {
        let names: Vec<String> = (0..2000).map(|number| format!("photo {number}.jpg")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (model, _store) = model_with(&names);
        let everything: Vec<String> = names.iter().map(|name| uri(name)).collect();
        model.select_uris(&everything);
        assert_eq!(model.summary().count, 2000);
    }
}
