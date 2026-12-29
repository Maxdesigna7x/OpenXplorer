// SPDX-License-Identifier: AGPL-3.0-only
//! Folders that expand in place in the details view (VIEW-035).
//!
//! Ports Dolphin's expandable folders (`ExpandableFolders`, on by default):
//! a folder's arrow lists its contents beneath it, indented, filtered and
//! sorted as the folder's own items are. A [`FolderTree`] puts GTK's tree
//! list model between the sorted items and the selection; it passes the
//! items through, so every position the views and the window use names a
//! [`FileItem`], whether it is a folder's own item or one of a sub-folder.
//! A folder is listed when it is expanded and forgotten when it is
//! collapsed, together with the listings beneath it.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk::{gio, glib};

use crate::folder_view::item::FileItem;
use crate::folder_view::loader::{self, Listing};
use crate::folder_view::model::ItemSorter;
use crate::folder_view::reconcile;

/// The tree of expanded folders over the sorted items.
#[derive(Debug, Clone)]
pub(crate) struct FolderTree(Rc<TreeState>);

/// What a [`FolderTree`] keeps; its folders' listings hold it weakly.
#[derive(Debug)]
struct TreeState {
    /// The sorted items the tree is made over.
    sorted: gio::ListModel,
    /// What sorts an expanded folder's contents as the items are.
    sorter: ItemSorter,
    /// What filters an expanded folder's contents.
    filter: gtk::CustomFilter,
    /// The sorted items with the contents of expanded folders beneath them,
    /// while folders may expand.
    tree: RefCell<Option<gtk::TreeListModel>>,
    /// Whether folders may expand now.
    expandable: Cell<bool>,
    /// The running listings of expanded folders, by location.
    listings: RefCell<HashMap<String, ChildListing>>,
    /// Folders to expand again once they are listed, by location (Back and
    /// Forward return to them expanded).
    pending: RefCell<HashSet<String>>,
    /// The rows expanded so far; collapsed ones and those inside collapsed
    /// folders are skipped.
    expanded: RefCell<Vec<glib::WeakRef<gtk::TreeListRow>>>,
    /// The lists that show the tree, which carry [`ARROWS_CLASS`] while
    /// folders may expand.
    views: RefCell<Vec<glib::WeakRef<gtk::Widget>>>,
}

/// A listing belongs to one child store, not just to its folder's URI.
/// Reloading metadata can replace the folder row and its child store.
#[derive(Debug)]
struct ChildListing {
    store: glib::WeakRef<crate::folder_view::file_store::FileStore>,
    /// Kept until collapse or replacement; dropping cancels pending I/O.
    _listing: Listing,
}

impl ChildListing {
    fn new(store: &crate::folder_view::file_store::FileStore, listing: Listing) -> Self {
        Self {
            store: store.downgrade(),
            _listing: listing,
        }
    }

    fn belongs_to(&self, store: &crate::folder_view::file_store::FileStore) -> bool {
        self.store.upgrade().as_ref() == Some(store)
    }
}

/// The class of a list whose folders show arrows; its rows reach further
/// left so the arrows sit inside a row's highlight
/// (`resources/skin/folder-views.css`).
pub(crate) const ARROWS_CLASS: &str = "has-folder-arrows";

/// Gives `view` [`ARROWS_CLASS`] while folders `expandable`, else takes it
/// away.
fn toggle_arrows_class(view: &gtk::Widget, expandable: bool) {
    if expandable {
        view.add_css_class(ARROWS_CLASS);
    } else {
        view.remove_css_class(ARROWS_CLASS);
    }
}

/// The URI of the item `row` shows.
fn row_uri(row: &gtk::TreeListRow) -> Option<String> {
    let item = row.item().and_downcast::<FileItem>()?;
    Some(item.entry().uri.clone())
}

impl FolderTree {
    /// A tree over `sorted`, whose sub-folders' contents are filtered by
    /// `filter` and sorted by `sorter`.
    /// The tree list model is made when folders may expand
    /// ([`FolderTree::set_expandable`]).
    pub(crate) fn new(
        sorted: &impl IsA<gio::ListModel>,
        sorter: &ItemSorter,
        filter: &gtk::CustomFilter,
    ) -> Self {
        Self(Rc::new(TreeState {
            sorted: sorted.as_ref().clone(),
            sorter: Rc::clone(sorter),
            filter: filter.clone(),
            tree: RefCell::default(),
            expandable: Cell::new(false),
            listings: RefCell::default(),
            pending: RefCell::default(),
            expanded: RefCell::default(),
            views: RefCell::default(),
        }))
    }

    /// Marks `view` with [`ARROWS_CLASS`] while folders may expand, from
    /// now on.
    pub(crate) fn mark_arrows_on(&self, view: &impl IsA<gtk::Widget>) {
        let view = view.as_ref();
        toggle_arrows_class(view, self.is_expandable());
        self.0.views.borrow_mut().push(view.downgrade());
    }

    /// The sorted items with expanded folders' contents, for the selection
    /// to show while folders may expand; `None` while they may not, when
    /// the selection shows the sorted items themselves.
    pub(crate) fn model(&self) -> Option<gtk::TreeListModel> {
        self.0.tree.borrow().clone()
    }

    /// Lets folders expand, making the tree list model, or collapses them
    /// all, stops them and lets the tree list model go.
    pub(crate) fn set_expandable(&self, expandable: bool) {
        if expandable {
            let made = self.0.tree.borrow().is_some();
            if !made {
                self.0
                    .tree
                    .replace(Some(tree_over(&self.0.sorted, &self.0.sorter, &self.0.filter)));
            }
        } else {
            self.collapse_all();
            self.0.tree.replace(None);
        }
        self.0.expandable.set(expandable);
        self.0.views.borrow_mut().retain(|view| {
            let Some(view) = view.upgrade() else {
                return false;
            };
            toggle_arrows_class(&view, expandable);
            true
        });
    }

    /// Whether folders may expand now.
    pub(crate) fn is_expandable(&self) -> bool {
        self.0.expandable.get()
    }

    /// The tree row at `position`.
    pub(crate) fn row(&self, position: u32) -> Option<gtk::TreeListRow> {
        self.0.tree.borrow().as_ref()?.row(position)
    }

    /// Expands or collapses `row`, listing a folder that expands.
    pub(crate) fn set_expanded(&self, row: &gtk::TreeListRow, expanded: bool) {
        if !self.is_expandable() || !row.is_expandable() || row.is_expanded() == expanded {
            return;
        }
        let Some(uri) = row_uri(row) else { return };
        if !expanded {
            self.collapse_branch(row);
            return;
        }
        row.set_expanded(true);
        self.0.expanded.borrow_mut().push(row.downgrade());
        if let Some(children) = row.children() {
            self.list_children(&uri, &children);
        }
    }

    /// Cancels every listing below `row`, deepest first. Cached partial
    /// contents must not make the next expansion look fully listed.
    fn collapse_branch(&self, row: &gtk::TreeListRow) {
        let mut descendants: Vec<gtk::TreeListRow> = self
            .expanded_rows()
            .into_iter()
            .filter(|candidate| {
                candidate == row
                    || std::iter::successors(candidate.parent(), gtk::TreeListRow::parent)
                        .any(|parent| parent == *row)
            })
            .collect();
        descendants.sort_by_key(|child| std::cmp::Reverse(child.depth()));
        for child in descendants {
            if let Some(uri) = row_uri(&child) {
                self.0.listings.borrow_mut().remove(&uri);
            }
            if let Some(store) = child.children().as_ref().and_then(child_store) {
                store.remove_all();
            }
            child.set_expanded(false);
        }
    }

    /// The rows expanded now, outermost first.
    fn expanded_rows(&self) -> Vec<gtk::TreeListRow> {
        let mut expanded = self.0.expanded.borrow_mut();
        expanded.retain(|row| row.upgrade().is_some_and(|row| row.is_expanded()));
        let mut rows: Vec<gtk::TreeListRow> = expanded.iter().filter_map(glib::WeakRef::upgrade).collect();
        rows.sort_by_key(gtk::TreeListRow::depth);
        rows
    }

    /// The locations of the expanded folders, outermost first.
    pub(crate) fn expanded_uris(&self) -> Vec<String> {
        self.expanded_rows().iter().filter_map(row_uri).collect()
    }

    /// Expands the folders at `uris` once they are listed, the ones inside
    /// others once those are expanded and listed.
    pub(crate) fn expand_when_listed(&self, uris: Vec<String>) {
        self.0.pending.replace(uris.into_iter().collect());
        self.expand_pending();
    }

    /// Expands the listed folders that wait to be expanded again.
    fn expand_pending(&self) {
        let mut position = 0;
        while !self.0.pending.borrow().is_empty() {
            let Some(row) = self.row(position) else { return };
            let waits = row_uri(&row).is_some_and(|uri| self.0.pending.borrow_mut().remove(&uri));
            if waits {
                self.set_expanded(&row, true);
            }
            position += 1;
        }
    }

    /// Collapses every expanded folder and stops their listings.
    pub(crate) fn collapse_all(&self) {
        for row in self.expanded_rows().into_iter().filter(|row| row.depth() == 0) {
            self.collapse_branch(&row);
        }
        self.0.expanded.borrow_mut().clear();
        self.0.listings.borrow_mut().clear();
        self.0.pending.borrow_mut().clear();
    }

    /// Refreshes the expanded contents too when F5 or a file operation
    /// reloads the containing folder, keeping unchanged item objects.
    pub(crate) fn refresh_expanded(&self) {
        for row in self.expanded_rows() {
            let Some(uri) = row_uri(&row) else { continue };
            let Some(store) = row.children().as_ref().and_then(child_store) else {
                continue;
            };
            let entries = Rc::new(RefCell::new(Vec::new()));
            let batch = Rc::clone(&entries);
            let weak_store = store.downgrade();
            let state = Rc::downgrade(&self.0);
            let listing = loader::list_folder(
                &uri,
                move |next| batch.borrow_mut().extend(next),
                move |result| {
                    if result.is_ok() {
                        if let (Some(store), Some(state)) = (weak_store.upgrade(), state.upgrade()) {
                            let tree = FolderTree(state);
                            let expanded = tree.expanded_uris();
                            reconcile::update_in_place(&store, entries.take());
                            tree.expand_when_listed(expanded);
                        }
                    }
                },
            );
            self.0
                .listings
                .borrow_mut()
                .insert(uri, ChildListing::new(&store, listing));
        }
    }

    /// Lists the folder at `uri` into `children`, the sorted list the tree
    /// made for it, unless it is listed already.
    fn list_children(&self, uri: &str, children: &gio::ListModel) {
        let Some(store) = child_store(children) else {
            return;
        };
        let already_listing = self
            .0
            .listings
            .borrow()
            .get(uri)
            .is_some_and(|listing| listing.belongs_to(&store));
        if store.n_items() > 0 || already_listing {
            return;
        }
        let weak_store = store.downgrade();
        let tree: Weak<TreeState> = Rc::downgrade(&self.0);
        let listing = loader::list_folder(
            uri,
            move |entries| {
                if let Some(store) = weak_store.upgrade() {
                    let items: Vec<FileItem> = entries.into_iter().map(FileItem::new).collect();
                    store.extend_from_slice(&items);
                }
                if let Some(state) = tree.upgrade() {
                    FolderTree(state).expand_pending();
                }
            },
            |_| {},
        );
        self.0
            .listings
            .borrow_mut()
            .insert(uri.to_owned(), ChildListing::new(&store, listing));
    }
}

/// GTK's tree list model over `sorted`, whose sub-folders' contents are
/// filtered by `filter` and sorted by `sorter`.
fn tree_over(sorted: &gio::ListModel, sorter: &ItemSorter, filter: &gtk::CustomFilter) -> gtk::TreeListModel {
    let create = {
        let sorter = Rc::clone(sorter);
        let filter = filter.clone();
        move |object: &glib::Object| -> Option<gio::ListModel> {
            let item = object.downcast_ref::<FileItem>()?;
            // GTK caches a None answer permanently. Whether the UI
            // currently allows expansion must not change this answer.
            if !item.entry().is_dir || item.entry().is_virtual {
                return None;
            }
            Some(child_items(&sorter, &filter).upcast())
        }
    };
    gtk::TreeListModel::new(sorted.clone(), true, false, create)
}

/// An empty, filtered and sorted list for a folder's contents; the folder
/// is listed into it when it expands.
fn child_items(sorter: &ItemSorter, filter: &gtk::CustomFilter) -> gtk::SortListModel {
    let store = crate::folder_view::file_store::FileStore::new();
    let filtered = gtk::FilterListModel::new(Some(store), Some(filter.clone()));
    gtk::SortListModel::new(Some(filtered), sorter.borrow().clone())
}

/// The store under a list [`child_items`] made.
fn child_store(children: &gio::ListModel) -> Option<crate::folder_view::file_store::FileStore> {
    let sorted = children.downcast_ref::<gtk::SortListModel>()?;
    let filtered = sorted.model().and_downcast::<gtk::FilterListModel>()?;
    filtered.model().and_downcast::<crate::folder_view::file_store::FileStore>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::harness::{wait_until, Fixture};

    /// What the selection shows while folders may expand.
    fn shown(tree: &FolderTree) -> gtk::TreeListModel {
        tree.model().expect("folders may expand")
    }

    /// A metadata refresh replaces the parent row, so its previous
    /// completed listing cannot stand in for the new row's empty store.
    #[gtk::test]
    fn replacing_an_expanded_folder_reloads_its_new_child_store() {
        let fixture = Fixture::standard();
        std::fs::write(fixture.path("Documents/inside.txt"), b"Synthetic data").unwrap();
        let mut entry = crate::test_support::folder_entry("Documents");
        entry.uri = fixture.uri_of("Documents");
        let store = crate::folder_view::file_store::FileStore::new();
        store.append(&FileItem::new(entry.clone()));
        let sorted = gtk::SortListModel::new(Some(store.clone()), None::<gtk::Sorter>);
        let tree = FolderTree::new(&sorted, &ItemSorter::default(), &gtk::CustomFilter::new(|_| true));
        tree.set_expandable(true);
        let old_row = tree.row(0).unwrap();
        tree.set_expanded(&old_row, true);
        wait_until("the original child listing", || shown(&tree).n_items() == 2);
        let expanded = tree.expanded_uris();

        entry.modified = Some(entry.modified.unwrap_or_default() + 1);
        reconcile::update_in_place(&store, vec![entry]);
        let new_row = tree.row(0).unwrap();
        assert_ne!(new_row, old_row);
        tree.expand_when_listed(expanded);

        wait_until("children below the replacement row", || {
            shown(&tree).n_items() == 2
        });
        assert!(new_row.is_expanded());
        assert_eq!(
            shown(&tree)
                .item(1)
                .and_downcast::<FileItem>()
                .unwrap()
                .entry()
                .name,
            "inside.txt"
        );
        tree.collapse_all();
    }

    /// Collapsing a branch stops its descendants and reopening lists fresh
    /// contents, including files created while it was closed.
    ///
    /// parity: VIEW-035
    #[gtk::test]
    fn collapsing_a_branch_discards_all_its_child_listings() {
        let fixture = Fixture::standard();
        let nested = fixture.path("Documents").join("Nested");
        std::fs::create_dir(&nested).expect("a nested folder");
        std::fs::write(nested.join("inside.txt"), b"Synthetic data\n").expect("an inner file");
        let mut entry = crate::test_support::folder_entry("Documents");
        entry.uri = fixture.uri_of("Documents");
        let store = crate::folder_view::file_store::FileStore::new();
        store.append(&FileItem::new(entry));
        let sorted = gtk::SortListModel::new(Some(store), None::<gtk::Sorter>);
        let filter = gtk::CustomFilter::new(|_| true);
        let tree = FolderTree::new(&sorted, &ItemSorter::default(), &filter);
        assert!(
            tree.model().is_none(),
            "no tree model while folders cannot expand"
        );
        tree.set_expandable(true);
        let documents = tree.row(0).expect("Documents");
        assert!(documents.is_expandable());
        tree.set_expanded(&documents, true);
        wait_until("Nested to be listed", || shown(&tree).n_items() == 2);
        let child = tree.row(1).expect("Nested");
        tree.set_expanded(&child, true);
        wait_until("the nested file", || shown(&tree).n_items() == 3);
        assert_eq!(tree.0.listings.borrow().len(), 2);
        tree.set_expanded(&documents, false);
        assert_eq!(shown(&tree).n_items(), 1);
        assert!(
            tree.0.listings.borrow().is_empty(),
            "descendant listings are cancelled too"
        );
        std::fs::write(fixture.path("Documents").join("new.txt"), b"Synthetic data\n").expect("another file");
        tree.set_expanded(&documents, true);
        wait_until("fresh contents on reopen", || shown(&tree).n_items() == 3);
        assert!((0..shown(&tree).n_items())
            .filter_map(|position| shown(&tree).item(position).and_downcast::<FileItem>())
            .any(|item| item.entry().name == "new.txt"));
        std::fs::remove_file(fixture.path("Documents").join("new.txt")).expect("remove a fixture file");
        tree.refresh_expanded();
        wait_until("refresh removes stale expanded children", || {
            shown(&tree).n_items() == 2
        });
        tree.collapse_all();
    }
}
