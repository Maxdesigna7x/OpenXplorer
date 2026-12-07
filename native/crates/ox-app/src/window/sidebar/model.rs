// SPDX-License-Identifier: AGPL-3.0-only
//! Virtualized list model for [`super::Sidebar`]: lightweight [`SidebarRowItem`]
//! objects stored in a `gio::ListStore` and grouped into visual sections by
//! [`SidebarSectionModel`] for `gtk::ListView`.

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};

use super::entries::{RowLevel, Section, SidebarEntry};
use super::HiddenRow;

mod item_imp {
    use std::cell::{Cell, RefCell};

    use gtk::glib;
    use gtk::subclass::prelude::*;

    use super::{HiddenRow, RowLevel, Section, SidebarEntry};

    #[derive(Debug)]
    pub(crate) struct SidebarRowItem {
        pub(super) entry: RefCell<SidebarEntry>,
        pub(super) hidden: Cell<HiddenRow>,
        pub(super) branch_uri: RefCell<Option<String>>,
        pub(super) branch_expanded: Cell<Option<bool>>,
        pub(super) can_expand: Cell<bool>,
        pub(super) section_collapsed: Cell<bool>,
        pub(super) drop_class: Cell<Option<&'static str>>,
        pub(super) entry_index: Cell<usize>,
    }

    impl Default for SidebarRowItem {
        fn default() -> Self {
            Self {
                entry: RefCell::new(SidebarEntry {
                    section: Section::Home,
                    level: RowLevel::Place,
                    label: String::new(),
                    icon: crate::icons::Art::Folder,
                    target: super::super::entries::RowTarget::QuickAccess,
                    tooltip: String::new(),
                    pinned: false,
                    menu: None,
                    eject: None,
                }),
                hidden: Cell::new(HiddenRow::Shown),
                branch_uri: RefCell::new(None),
                branch_expanded: Cell::new(None),
                can_expand: Cell::new(false),
                section_collapsed: Cell::new(false),
                drop_class: Cell::new(None),
                entry_index: Cell::new(0),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SidebarRowItem {
        const NAME: &'static str = "OxSidebarRowItem";
        type Type = super::SidebarRowItem;
    }

    impl ObjectImpl for SidebarRowItem {}
}

glib::wrapper! {
    /// One visible row in the sidebar's `gio::ListStore`.
    pub(crate) struct SidebarRowItem(ObjectSubclass<item_imp::SidebarRowItem>);
}

impl SidebarRowItem {
    pub(super) fn new(
        entry: SidebarEntry,
        hidden: HiddenRow,
        branch_uri: Option<String>,
        branch_expanded: Option<bool>,
        can_expand: bool,
        section_collapsed: bool,
        entry_index: usize,
    ) -> Self {
        let obj: Self = glib::Object::new();
        let imp = obj.imp();
        imp.entry.replace(entry);
        imp.hidden.set(hidden);
        imp.branch_uri.replace(branch_uri);
        imp.branch_expanded.set(branch_expanded);
        imp.can_expand.set(can_expand);
        imp.section_collapsed.set(section_collapsed);
        imp.entry_index.set(entry_index);
        obj
    }

    pub(super) fn entry(&self) -> std::cell::Ref<'_, SidebarEntry> {
        self.imp().entry.borrow()
    }

    pub(super) fn hidden(&self) -> HiddenRow {
        self.imp().hidden.get()
    }

    pub(super) fn branch_uri(&self) -> Option<String> {
        self.imp().branch_uri.borrow().clone()
    }

    pub(super) fn branch_expanded(&self) -> Option<bool> {
        self.imp().branch_expanded.get()
    }

    pub(super) fn set_branch_expanded(&self, expanded: Option<bool>) {
        self.imp().branch_expanded.set(expanded);
    }

    pub(super) fn can_expand(&self) -> bool {
        self.imp().can_expand.get()
    }

    pub(super) fn set_can_expand(&self, can_expand: bool) {
        self.imp().can_expand.set(can_expand);
    }

    pub(super) fn section_collapsed(&self) -> bool {
        self.imp().section_collapsed.get()
    }

    pub(super) fn drop_class(&self) -> Option<&'static str> {
        self.imp().drop_class.get()
    }

    pub(super) fn set_drop_class(&self, class: Option<&'static str>) {
        self.imp().drop_class.set(class);
    }

    pub(super) fn entry_index(&self) -> usize {
        self.imp().entry_index.get()
    }

    pub(super) fn set_entry_index(&self, index: usize) {
        self.imp().entry_index.set(index);
    }
}

mod section_model_imp {
    use std::cell::RefCell;

    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use gtk::{gio, glib};

    use super::SidebarRowItem;

    #[derive(Debug, Default)]
    pub(crate) struct SidebarSectionModel {
        pub(super) store: std::cell::OnceCell<gio::ListStore>,
        /// Cached `(start, end)` section ranges by `Section::group()`.
        pub(super) ranges: RefCell<Vec<(u32, u32)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SidebarSectionModel {
        const NAME: &'static str = "OxSidebarSectionModel";
        type Type = super::SidebarSectionModel;
        type Interfaces = (gio::ListModel, gtk::SectionModel);
    }

    impl ObjectImpl for SidebarSectionModel {}

    impl ListModelImpl for SidebarSectionModel {
        fn item_type(&self) -> glib::Type {
            SidebarRowItem::static_type()
        }

        fn n_items(&self) -> u32 {
            self.store.get().map_or(0, gio::ListStore::n_items)
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            self.store.get()?.item(position)
        }
    }

    impl SectionModelImpl for SidebarSectionModel {
        fn section(&self, position: u32) -> (u32, u32) {
            let n = self.n_items();
            if position >= n {
                return (n, u32::MAX);
            }
            let ranges = self.ranges.borrow();
            if let Ok(idx) = ranges.binary_search_by(|&(start, end)| {
                if position < start {
                    std::cmp::Ordering::Greater
                } else if position >= end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            }) {
                return ranges[idx];
            }
            (0, n)
        }
    }
}

glib::wrapper! {
    /// A `gtk::SectionModel` wrapper over a `gio::ListStore` of [`SidebarRowItem`]s
    /// that groups contiguous rows with the same [`Section::group`] so `GtkListView`
    /// renders `.side-separator` headers between groups without putting them inside rows.
    pub(crate) struct SidebarSectionModel(ObjectSubclass<section_model_imp::SidebarSectionModel>)
        @implements gio::ListModel, gtk::SectionModel;
}

impl SidebarSectionModel {
    pub(super) fn new(store: &gio::ListStore) -> Self {
        let model: Self = glib::Object::new();
        model.imp().store.set(store.clone()).expect("store set once");
        model.recompute_ranges();
        store.connect_items_changed(glib::clone!(
            #[weak]
            model,
            move |_, position, removed, added| {
                model.recompute_ranges();
                model.items_changed(position, removed, added);
            }
        ));
        model
    }

    fn recompute_ranges(&self) {
        let Some(store) = self.imp().store.get() else {
            return;
        };
        let n = store.n_items();
        let mut ranges = self.imp().ranges.borrow_mut();
        ranges.clear();
        if n == 0 {
            return;
        }
        let mut start = 0u32;
        let mut current_group = store
            .item(0)
            .and_downcast::<SidebarRowItem>()
            .map(|item| item.entry().section.group());
        for i in 1..n {
            let group = store
                .item(i)
                .and_downcast::<SidebarRowItem>()
                .map(|item| item.entry().section.group());
            if group != current_group {
                ranges.push((start, i));
                start = i;
                current_group = group;
            }
        }
        ranges.push((start, n));
    }
}
