// SPDX-License-Identifier: AGPL-3.0-only
//! The navigation pane (sidebar).
//!
//! Ports `renderSidebar` and `.sidebar` in `v2.0.0:desktop/ui/app.js` and
//! `style.css`: the rows of [`entries::sidebar_entries`], virtualized inside a
//! `gtk::ListView` backed by a `gio::ListStore` + [`model::SidebarSectionModel`]
//! so expanding hundreds of folders beneath a drive only binds the ~25 visible
//! rows in the viewport. Section dividers are rendered by `GtkListView`'s
//! `header_factory` so keyboard and screen-reader users never land on an empty
//! separator row.

mod branches;
mod collapsing;
mod drop_spots;
pub(super) mod entries;
pub(super) mod menu;
mod model;
mod row;

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib};
use ox_core::location::same_location;

use super::context_menu::{menu_style_for, MENU_KEY, SHIFT_F10_KEY};
use super::menu_popover::{MenuPopover, MenuStyle};
use super::saved_search::saved_search_target;
use super::window_action::WindowAction;
use super::BrowserWindow;
use super::{gestures, preferences};

pub(super) use drop_spots::SidebarDropSpot;
pub(super) use entries::{recent_and_bin_entries, sidebar_entries};
use entries::{RowLevel, RowTarget, Section, SidebarEntry};
use model::{SidebarRowItem, SidebarSectionModel};
use row::{sidebar_row_of, SidebarRow};

/// Retain up to one ListView buffer of reusable row contents when a branch closes.
const RECYCLED_ROW_LIMIT: usize = 200;

/// Whether a row shows something hidden, listed while "Show all
/// entries" is on (SIDE-010).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum HiddenRow {
    /// A row shown as usual.
    #[default]
    Shown,
    /// A standard folder hidden from Quick access.
    Place,
    /// A row of a hidden section.
    Section,
}

/// The class that dims a hidden row.
pub(super) const HIDDEN_ROW_CLASS: &str = "hidden-place";

mod imp {
    use gtk::prelude::*;
    use std::cell::{Cell, OnceCell, RefCell};

    use gtk::subclass::prelude::*;
    use gtk::{gio, glib};

    use super::{
        branches::Branches, row::RowLook, HiddenRow, MenuPopover, Section, SidebarEntry, SidebarRowItem,
    };

    /// Private state of [`super::Sidebar`].
    #[derive(Debug, Default)]
    pub(crate) struct Sidebar {
        /// The virtualized list of rows, built by `constructed`.
        pub(super) list: OnceCell<gtk::ListView>,
        /// Backing store of currently visible [`super::SidebarRowItem`]s.
        pub(super) store: OnceCell<gio::ListStore>,
        pub(super) drop_item: glib::WeakRef<SidebarRowItem>,
        /// Single-selection wrapper around the section model.
        pub(super) selection: OnceCell<gtk::SingleSelection>,
        /// The mounted drives and their expanded folders.
        pub(super) branches: RefCell<Branches>,
        pub(super) base_rows: RefCell<Vec<(SidebarEntry, HiddenRow)>>,
        /// All logical rows in order (including children of collapsed sections).
        pub(super) entries: RefCell<Vec<SidebarEntry>>,
        /// The rows' context menu, built by `constructed`.
        pub(super) menu: OnceCell<MenuPopover>,
        /// Where in the list the menu last opened, for "Show more options",
        /// which opens the classic menu there.
        pub(super) menu_point: Cell<Option<(f64, f64)>>,
        /// The row the Menu key or Shift+F10 opened the menu from, which
        /// takes the keyboard back when the menu closes.
        pub(super) menu_opener: glib::WeakRef<SidebarRowItem>,
        /// The rows' icon size in pixels, 0 for automatic (SIDE-012).
        pub(super) icon_size: Cell<u32>,
        /// Mounted drives show a capacity bar under their name (SIDE-018),
        /// with Settings' "Show more items in the navigation pane".
        pub(super) capacity_bars: Cell<bool>,
        pub(super) pin_icons: Cell<ox_core::settings::IconOptions>,
        /// The look the current widgets in `list` were built with.
        pub(super) drawn_look: Cell<Option<RowLook>>,
        /// Which rows show something hidden, in logical row order (SIDE-010).
        pub(super) hidden_rows: RefCell<Vec<HiddenRow>>,
        /// Whether anything is hidden, which "Show all entries" lists.
        pub(super) anything_hidden: Cell<bool>,
        /// The sections collapsed with their chevron or the arrow keys
        /// (SIDE-033).
        pub(super) collapsed: RefCell<Vec<Section>>,
        /// The collapsed section a drag is held over, and the wait before
        /// it expands (DND-027).
        pub(super) drag_expand: RefCell<Option<(Section, glib::SourceId)>>,
        /// The location last given to `select`, whose closest place is
        /// highlighted.
        pub(super) location: RefCell<Option<String>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Sidebar {
        const NAME: &'static str = "OxSidebar";
        type Type = super::Sidebar;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for Sidebar {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().build_pane();
        }

        fn dispose(&self) {
            if let Some(menu) = self.menu.get() {
                menu.unparent();
            }
        }
    }

    impl WidgetImpl for Sidebar {}
    impl BoxImpl for Sidebar {}
}

glib::wrapper! {
    /// The navigation pane: places and their expanded folders in one list.
    pub(crate) struct Sidebar(ObjectSubclass<imp::Sidebar>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

impl Sidebar {
    /// The virtualized list of rows.
    pub(super) fn list(&self) -> &gtk::ListView {
        self.imp().list.get().expect("constructed builds the list")
    }

    pub(super) fn store(&self) -> &gio::ListStore {
        self.imp().store.get().expect("constructed builds the store")
    }

    pub(super) fn selection(&self) -> &gtk::SingleSelection {
        self.imp().selection.get().expect("constructed builds selection")
    }

    /// Builds the single scrolling navigation pane.
    fn build_pane(&self) {
        self.set_orientation(gtk::Orientation::Vertical);
        self.add_css_class("sidebar");
        self.update_property(&[gtk::accessible::Property::Label(&ox_core::i18n::gettext(
            "Folders and network locations",
        ))]);

        let store = gio::ListStore::new::<SidebarRowItem>();
        let section_model = SidebarSectionModel::new(&store);
        let selection = gtk::SingleSelection::builder()
            .model(&section_model)
            .autoselect(false)
            .can_unselect(true)
            .build();

        let factory = gtk::SignalListItemFactory::new();
        let recycled: Rc<RefCell<Vec<SidebarRow>>> = Rc::default();
        factory.connect_setup(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            #[strong]
            recycled,
            move |_, obj| {
                let Some(list_item) = obj.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let row = recycled.borrow_mut().pop();
                let row = row.unwrap_or_else(|| SidebarRow::new(&sidebar));
                list_item.set_child(Some(&row));
            }
        ));
        factory.connect_bind(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            move |_, obj| {
                let Some(list_item) = obj.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let Some(item) = list_item.item().and_downcast::<SidebarRowItem>() else {
                    return;
                };
                let Some(row) = list_item.child().and_downcast::<SidebarRow>() else {
                    return;
                };
                row.bind(&item, sidebar.row_look(), list_item);
            }
        ));
        factory.connect_unbind(|_, obj| {
            let Some(list_item) = obj.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            if let Some(row) = list_item.child().and_downcast::<SidebarRow>() {
                row.unbind();
            }
        });

        factory.connect_teardown(move |_, obj| {
            let Some(list_item) = obj.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            if let Some(row) = list_item.child().and_downcast::<SidebarRow>() {
                list_item.set_child(gtk::Widget::NONE);
                let mut recycled = recycled.borrow_mut();
                if recycled.len() < RECYCLED_ROW_LIMIT {
                    recycled.push(row);
                }
            }
        });

        let header_factory = gtk::SignalListItemFactory::new();
        header_factory.connect_setup(|_, obj| {
            let Some(header) = obj.downcast_ref::<gtk::ListHeader>() else {
                return;
            };
            header.set_child(Some(&section_separator()));
        });
        header_factory.connect_bind(|_, obj| {
            let Some(header) = obj.downcast_ref::<gtk::ListHeader>() else {
                return;
            };
            if let Some(child) = header.child() {
                child.set_visible(header.start() > 0);
            }
        });

        // Its own class: the sidebar's row rules must not reach the rows
        // of its right-click menu, which the file list's menu rules draw.
        let list = gtk::ListView::builder()
            .model(&selection)
            .factory(&factory)
            .header_factory(&header_factory)
            .single_click_activate(true)
            .css_classes(["places"])
            .build();
        list.update_property(&[gtk::accessible::Property::Label(&ox_core::i18n::gettext(
            "Navigation pane",
        ))]);
        list.connect_activate(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            move |_, position| {
                sidebar.activate_visible_row(position);
            }
        ));

        self.open_places_on_middle_click(&list);
        self.open_places_in_tabs_on_ctrl_click(&list);
        self.open_menus_on_right_click(&list);
        self.collapse_sections_with_arrow_keys(&list);

        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            // The list is never narrower than the narrowest saved sidebar.
            .min_content_width(*preferences::sidebar_widths().start())
            .vexpand(true)
            .child(&list)
            .build();
        self.append(&scroller);

        let imp = self.imp();
        imp.store.set(store).expect("constructed runs once per object");
        imp.selection
            .set(selection)
            .expect("constructed runs once per object");
        imp.list.set(list).expect("constructed runs once per object");
    }

    /// Runs the window action for the visible row at `position` in `store`.
    fn activate_visible_row(&self, position: u32) {
        let Some(item) = self.store().item(position).and_downcast::<SidebarRowItem>() else {
            return;
        };
        let entry = item.entry();
        let (action, target) = match &entry.target {
            RowTarget::Location(uri) => (WindowAction::GoTo, uri.to_variant()),
            RowTarget::MountVolume(id) => (WindowAction::MountVolume, id.to_variant()),
            RowTarget::SavedSearch(search) => (WindowAction::OpenSavedSearch, saved_search_target(search)),
            RowTarget::QuickAccess => (WindowAction::ToggleSidebarSection, "quickAccess".to_variant()),
            RowTarget::PinDropTail => return,
        };
        action.activate_from(self, Some(&target));
    }

    /// Finds the realized `GtkListView` row widget and its logical `entries`
    /// index at vertical coordinate `y` inside `self.list()`.
    pub(super) fn row_widget_at_y(&self, y: f64) -> Option<(gtk::Widget, usize)> {
        let list = self.list();
        let picked = list.pick(f64::from(list.width()) / 2.0, y, gtk::PickFlags::DEFAULT)?;
        let list_widget = list.upcast_ref::<gtk::Widget>();
        let row_widget = std::iter::successors(Some(picked), WidgetExt::parent)
            .take_while(|widget| widget != list_widget)
            .find(|widget| widget.parent().as_ref() == Some(list_widget))?;
        let index = sidebar_row_of(&row_widget)?.entry_index()?;
        Some((row_widget, index))
    }

    /// Logical `entries` index of the realized row at `y` in `self.list()`.
    pub(super) fn entry_index_at_y(&self, y: f64) -> Option<usize> {
        self.row_widget_at_y(y).map(|(_, index)| index)
    }

    /// Finds the realized `SidebarRow` widget currently bound to logical
    /// `entry_index`, if that row is in the visible viewport.
    pub(super) fn realized_row_for_entry(&self, entry_index: usize) -> Option<(gtk::Widget, SidebarRow)> {
        let list = self.list();
        let mut child = list.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            let Some(row) = sidebar_row_of(&widget) else {
                continue;
            };
            if row.entry_index() == Some(entry_index) {
                return Some((widget, row));
            }
        }
        None
    }

    /// Finds the visible store position of logical `entry_index`.
    pub(super) fn visible_position_of(&self, entry_index: usize) -> Option<u32> {
        let store = self.store();
        let n = store.n_items();
        // Fast path: binary search because `entry_index` is strictly increasing in `store`.
        let mut lo = 0u32;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let mid_idx = store
                .item(mid)
                .and_downcast::<SidebarRowItem>()
                .map_or(usize::MAX, |item| item.entry_index());
            match mid_idx.cmp(&entry_index) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    /// Logical `entries` index of the currently selected row, if any.
    pub(super) fn selected_entry_index(&self) -> Option<usize> {
        let pos = self.selection().selected();
        if pos == gtk::INVALID_LIST_POSITION {
            return None;
        }
        self.store()
            .item(pos)
            .and_downcast::<SidebarRowItem>()
            .map(|item| item.entry_index())
    }

    /// Logical `entries` index of the row that currently has keyboard focus
    /// inside `self.list()`.
    pub(super) fn focused_entry_index(&self) -> Option<usize> {
        let focus = self.list().focus_child()?;
        let row = sidebar_row_of(&focus)?;
        row.entry_index()
    }

    /// Moves keyboard focus to the row for logical `entry_index`, scrolling it
    /// into view if necessary.
    pub(super) fn focus_entry(&self, entry_index: usize) -> bool {
        let Some(vis_pos) = self.visible_position_of(entry_index) else {
            return false;
        };
        if let Some((widget, _)) = self.realized_row_for_entry(entry_index) {
            if widget.grab_focus() {
                return true;
            }
        }
        self.list().scroll_to(vis_pos, gtk::ListScrollFlags::FOCUS, None);
        self.realized_row_for_entry(entry_index)
            .is_some_and(|(widget, _)| widget.grab_focus())
    }

    /// Focuses the selected row in the sidebar, or the first focusable row when
    /// none is selected (used by Tab/F6 focus traversal).
    pub(in crate::window) fn focus_selected_or_first(&self) -> bool {
        if let Some(entry_index) = self.selected_entry_index() {
            if self.focus_entry(entry_index) {
                return true;
            }
        }
        self.list().child_focus(gtk::DirectionType::TabForward)
    }

    /// A middle-click on a place opens it in a tab; volumes that still
    /// have to be mounted do nothing.
    fn open_places_on_middle_click(&self, list: &gtk::ListView) {
        let gesture = gestures::middle_click(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            move |gesture, x, y| {
                let Some(uri) = sidebar.clicked_location(x, y) else {
                    return;
                };
                let action = gestures::open_action(gesture.current_event_state());
                action.activate_from(&sidebar, Some(&uri.to_variant()));
            }
        ));
        list.add_controller(gesture);
    }

    /// Ctrl+click on a place opens it in a background tab and
    /// Ctrl+Shift+click in a tab in front, as in Dolphin's Places panel;
    /// a plain click goes on to the row. Like a middle-click it acts on
    /// release, so Ctrl+drag still drags the place: a drag cancels it.
    fn open_places_in_tabs_on_ctrl_click(&self, list: &gtk::ListView) {
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let pending: Rc<RefCell<Option<(WindowAction, String)>>> = Rc::default();
        click.connect_pressed(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            #[strong]
            pending,
            move |gesture, _, x, y| {
                let action = tab_action_for_click(gestures::held_modifiers(gesture));
                let target = action.zip(sidebar.clicked_location(x, y));
                if target.is_none() {
                    gesture.set_state(gtk::EventSequenceState::Denied);
                }
                pending.replace(target);
            }
        ));
        click.connect_stopped(glib::clone!(
            #[strong]
            pending,
            move |_| {
                pending.take();
            }
        ));
        click.connect_cancel(glib::clone!(
            #[strong]
            pending,
            move |_, _| {
                pending.take();
            }
        ));
        click.connect_released(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            move |gesture, _, _, _| {
                let Some((action, uri)) = pending.take() else {
                    return;
                };
                // Claiming keeps the row from also opening in this tab.
                gesture.set_state(gtk::EventSequenceState::Claimed);
                action.activate_from(&sidebar, Some(&uri.to_variant()));
            }
        ));
        list.add_controller(click);
    }

    /// A right-click on a row opens its menu there, in the style the file
    /// list's right-click menu takes (the Settings choice "Right-click
    /// menu"), or the classic one while Shift is held, as in Windows 11.
    /// From the keyboard, the Menu key and Shift+F10 open the focused
    /// row's menu, as on the file list, Shift+F10 the classic menu when
    /// the Settings choice "Shift+F10 opens the classic menu" is on.
    fn open_menus_on_right_click(&self, list: &gtk::ListView) {
        let menu = MenuPopover::new(Vec::new());
        // Placed as the file list's right-click menu is: at the pointer,
        // without a drop-down's offset.
        menu.set_offset(0, 0);
        menu.set_position(gtk::PositionType::Bottom);
        menu.set_parent(self);
        // As on the file list and the tabs, the row a key opened the menu
        // from takes the keyboard back when it closes, Escape included.
        menu.connect_closed(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            move |_| {
                // Kept for "Show more options", which reopens the menu.
                if let Some(item) = sidebar.imp().menu_opener.upgrade() {
                    if let Some((widget, row)) = sidebar.realized_row_for_entry(item.entry_index()) {
                        if widget.is_drawable() && row.is_bound_to(&item) {
                            widget.grab_focus();
                        }
                    }
                }
            }
        ));
        self.imp()
            .menu
            .set(menu)
            .expect("constructed runs once per object");
        // The release opens the menu, as in Windows Explorer, so a
        // right-button drag can start from the press (DND-027).
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_SECONDARY);
        click.connect_released(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            move |gesture, _, x, y| {
                let style = menu_style_for(sidebar.preferred_menu_style(), gesture.current_event_state());
                sidebar.imp().menu_opener.set(None);
                if sidebar.show_menu(x, y, style) {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
            }
        ));
        list.add_controller(click);
        list.add_controller(self.menu_shortcuts());
    }

    /// The Menu key and Shift+F10 on the list.
    fn menu_shortcuts(&self) -> gtk::ShortcutController {
        let shortcuts = gtk::ShortcutController::new();
        for (key, shift_f10) in [(MENU_KEY, false), (SHIFT_F10_KEY, true)] {
            let action = gtk::CallbackAction::new(glib::clone!(
                #[weak(rename_to = sidebar)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _| {
                    let style = if shift_f10 {
                        sidebar.shift_f10_menu_style()
                    } else {
                        sidebar.preferred_menu_style()
                    };
                    if sidebar.show_focused_row_menu(style) {
                        glib::Propagation::Stop
                    } else {
                        glib::Propagation::Proceed
                    }
                }
            ));
            let trigger = gtk::ShortcutTrigger::parse_string(key);
            shortcuts.add_shortcut(gtk::Shortcut::new(trigger, Some(action)));
        }
        // Alt+Enter opens the Properties of the focused row's folder or
        // drive, as a drive's menu says, or This PC's where its menu has
        // them. It never reaches the file list's selection.
        let properties = gtk::CallbackAction::new(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, _| {
                let Some(entry) = sidebar.focused_entry() else {
                    return glib::Propagation::Proceed;
                };
                match &entry.target {
                    RowTarget::Location(uri) if !ox_core::location::is_virtual_location(uri) => {
                        WindowAction::PropertiesOf.activate_from(&sidebar, Some(&uri.to_variant()));
                    }
                    RowTarget::Location(_)
                        if entry.level == RowLevel::Group
                            && entry.section == Section::ThisPc
                            && crate::integration::system_information().is_some() =>
                    {
                        WindowAction::SystemProperties.activate_from(&sidebar, None);
                    }
                    _ => {}
                }
                glib::Propagation::Stop
            }
        ));
        for key in ["<Alt>Return", "<Alt>KP_Enter"] {
            let trigger = gtk::ShortcutTrigger::parse_string(key);
            shortcuts.add_shortcut(gtk::Shortcut::new(trigger, Some(properties.clone())));
        }
        shortcuts
    }

    /// The drive whose row has the keyboard, if a drive's row has it:
    /// what Ctrl+C copies there, as Windows Explorer copies the focused
    /// item of its navigation pane.
    pub(in crate::window) fn focused_drive(&self) -> Option<String> {
        let row_widget = self.list().focus_child()?;
        let focus = self.root().and_then(|root| root.focus())?;
        if !(focus == row_widget || focus.is_ancestor(&row_widget)) {
            return None;
        }
        let index = sidebar_row_of(&row_widget)?.entry_index()?;
        let entries = self.imp().entries.borrow();
        match &entries.get(index)?.menu {
            Some(super::place_menus::PlaceMenu::Drive { uri, .. }) => Some(uri.clone()),
            _ => None,
        }
    }

    /// The entry of the focused row, if any.
    fn focused_entry(&self) -> Option<SidebarEntry> {
        let index = self.focused_entry_index()?;
        self.imp().entries.borrow().get(index).cloned()
    }

    /// The style the window's file list opens its right-click menu in;
    /// the compact one outside a window.
    fn preferred_menu_style(&self) -> MenuStyle {
        self.root()
            .and_downcast::<super::BrowserWindow>()
            .map_or(MenuStyle::Compact, |window| window.preferred_menu_style())
    }

    /// The style Shift+F10 opens in the window's file list; the compact
    /// one outside a window.
    fn shift_f10_menu_style(&self) -> MenuStyle {
        self.root()
            .and_downcast::<super::BrowserWindow>()
            .map_or(MenuStyle::Compact, |window| window.shift_f10_menu_style())
    }

    /// Opens the menu of the focused row in `style`, below the start of
    /// its label; false without a focused row.
    fn show_focused_row_menu(&self, style: MenuStyle) -> bool {
        let list = self.list();
        let Some(row) = list.focus_child() else {
            return false;
        };
        let Some(bounds) = row.compute_bounds(list) else {
            return false;
        };
        let x = f64::from(bounds.x()) + 24.0;
        let y = f64::from(bounds.y() + bounds.height() / 2.0);
        let item = sidebar_row_of(&row).and_then(|row| row.bound_item());
        self.imp().menu_opener.set(item.as_ref());
        self.show_menu(x, y, style)
    }

    /// "Show more options": the classic menu of the row whose compact
    /// menu was open, where it was.
    pub(super) fn show_more_options(&self) {
        if let Some((x, y)) = self.imp().menu_point.get() {
            self.show_menu(x, y, MenuStyle::Classic);
        }
    }

    /// Opens the menu of the row at (`x`, `y`) of the list in `style`;
    /// false where the row has none.
    fn show_menu(&self, x: f64, y: f64, style: MenuStyle) -> bool {
        let Some((entries, strip)) = self.menu_at(y, style) else {
            return false;
        };
        self.imp().menu_point.set(Some((x, y)));
        #[expect(clippy::cast_possible_truncation, reason = "pointer positions are small")]
        let in_list = gtk::graphene::Point::new(x as f32, y as f32);
        let Some(point) = self.list().compute_point(self, &in_list) else {
            return false;
        };
        let menu = self.imp().menu.get().expect("constructed builds the menu");
        menu.set_entries(entries);
        menu.set_style_and_strip(style, strip);
        #[expect(clippy::cast_possible_truncation, reason = "pointer positions are small")]
        let target = gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1);
        menu.set_pointing_to(Some(&target));
        menu.popup();
        true
    }

    /// Right-clicks the row labelled `label`, pressing and releasing the
    /// button, and returns the sidebar's menu, for tests.
    #[cfg(test)]
    pub(super) fn right_click_row(&self, label: &str) -> MenuPopover {
        let index = self
            .labels()
            .iter()
            .position(|shown| shown == label)
            .unwrap_or_else(|| panic!("the sidebar shows {label}"));
        let row = self.scroll_to_row_for_test(index);
        let bounds = row.compute_bounds(self.list()).expect("a shown row has bounds");
        let middle = f64::from(bounds.y() + bounds.height() / 2.0);
        let right_click = self
            .list()
            .observe_controllers()
            .iter::<glib::Object>()
            .filter_map(Result::ok)
            .filter_map(|controller| controller.downcast::<gtk::GestureClick>().ok())
            .find(|click| click.button() == gdk::BUTTON_SECONDARY)
            .expect("the sidebar takes right-clicks");
        assert_eq!(
            self.entry_index_at_y(middle),
            Some(index),
            "right-click targets {label}"
        );
        right_click.emit_by_name::<()>("pressed", &[&1_i32, &1.0_f64, &middle]);
        right_click.emit_by_name::<()>("released", &[&1_i32, &1.0_f64, &middle]);
        self.imp()
            .menu
            .get()
            .expect("constructed builds the menu")
            .clone()
    }

    /// The location of the row at `y` in the list, if it opens one.
    pub(super) fn location_at(&self, y: f64) -> Option<String> {
        let index = self.entry_index_at_y(y)?;
        let entries = self.imp().entries.borrow();
        match &entries.get(index)?.target {
            RowTarget::Location(uri) => Some(uri.clone()),
            RowTarget::MountVolume(_)
            | RowTarget::QuickAccess
            | RowTarget::PinDropTail
            | RowTarget::SavedSearch(_) => None,
        }
    }

    /// The location a click at (`x`, `y`) in the list opens: its row's,
    /// unless it lands on a chevron, which only collapses or expands its
    /// section (SIDE-033).
    pub(super) fn clicked_location(&self, x: f64, y: f64) -> Option<String> {
        let picked = self.list().pick(x, y, gtk::PickFlags::DEFAULT);
        if picked.is_some_and(|widget| row::is_on_chevron(&widget)) {
            return None;
        }
        self.location_at(y)
    }

    /// Builds a [`SidebarRowItem`] for `entry` at logical `entry_index`.
    pub(super) fn make_row_item(
        &self,
        entry: &SidebarEntry,
        hidden: HiddenRow,
        entry_index: usize,
    ) -> SidebarRowItem {
        let branch_uri = self
            .branch_options()
            .shown
            .then(|| self.drive_key(entry))
            .flatten();
        let branch_expanded = branch_uri
            .as_ref()
            .map(|uri| self.imp().branches.borrow().expanded.contains(uri));
        let can_expand = branch_uri.as_ref().is_some_and(|uri| self.has_children(uri));
        let section_collapsed = self.is_collapsed(entry.section);
        SidebarRowItem::new(
            entry.clone(),
            hidden,
            branch_uri,
            branch_expanded,
            can_expand,
            section_collapsed,
            entry_index,
        )
    }

    /// Whether `entry` is visible given the currently collapsed sections.
    pub(super) fn is_entry_visible(&self, entry: &SidebarEntry) -> bool {
        match entry.level {
            RowLevel::Place | RowLevel::Group => true,
            RowLevel::Child | RowLevel::Descendant(_) => !self.is_collapsed(entry.section),
        }
    }

    /// Rebuilds the `gio::ListStore` from `imp.entries` and `imp.hidden_rows`,
    /// omitting rows inside collapsed sections.
    pub(super) fn sync_visible_store(&self) {
        let entries = self.imp().entries.borrow();
        let hidden_rows = self.imp().hidden_rows.borrow();
        let mut items = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            if !self.is_entry_visible(entry) {
                continue;
            }
            let hidden = hidden_rows.get(index).copied().unwrap_or_default();
            items.push(self.make_row_item(entry, hidden, index));
        }
        drop(hidden_rows);
        drop(entries);
        let store = self.store();
        store.splice(0, store.n_items(), &items);
    }

    /// Replaces the rows.
    #[cfg(test)]
    pub(super) fn set_entries(&self, entries: Vec<SidebarEntry>) {
        let hidden = vec![HiddenRow::Shown; entries.len()];
        self.set_entries_and_hidden(entries, hidden);
    }

    /// Replaces the rows with `rows`, dimming the hidden ones shown, and
    /// records whether `anything_hidden` (SIDE-010). Unchanged rows with the
    /// same visual look are kept in place so mounted drives do not re-measure
    /// and flicker their capacity bars.
    pub(super) fn set_rows(&self, rows: Vec<(SidebarEntry, HiddenRow)>, anything_hidden: bool) {
        let imp = self.imp();
        imp.anything_hidden.set(anything_hidden);
        if imp.drawn_look.get() == Some(self.row_look()) && *imp.base_rows.borrow() == rows {
            return;
        }
        imp.base_rows.replace(rows);
        self.rebuild_branches();
    }

    /// Redraws the one row that goes to the same place as `entry` as
    /// `entry`, keeping its selection, focus and dimming; the other rows
    /// stay as they are. False when no row goes there.
    pub(super) fn replace_entry(&self, entry: SidebarEntry) -> bool {
        let imp = self.imp();
        let Some(index) = imp
            .entries
            .borrow()
            .iter()
            .position(|row| row.target == entry.target)
        else {
            return false;
        };
        if let Some((cached, _)) = imp
            .base_rows
            .borrow_mut()
            .iter_mut()
            .find(|(base, _)| base.target == entry.target && base.section == entry.section)
        {
            *cached = entry.clone();
        }
        imp.entries.borrow_mut()[index] = entry;
        let was_selected = self.selected_entry_index() == Some(index);
        let was_focused = self.focused_entry_index() == Some(index);
        if let Some(vis_pos) = self.visible_position_of(index) {
            let item = {
                let entries = imp.entries.borrow();
                let hidden = imp.hidden_rows.borrow().get(index).copied().unwrap_or_default();
                self.make_row_item(&entries[index], hidden, index)
            };
            self.store().splice(vis_pos, 1, &[item]);
            if was_selected {
                self.selection().set_selected(vis_pos);
            }
            if was_focused {
                self.focus_entry(index);
            }
        }
        true
    }

    /// Replaces `entries` and `hidden` in one store splice.
    pub(super) fn set_entries_and_hidden(&self, entries: Vec<SidebarEntry>, hidden: Vec<HiddenRow>) {
        self.imp().entries.replace(entries);
        self.imp().hidden_rows.replace(hidden);
        self.imp().drawn_look.set(Some(self.row_look()));
        self.sync_visible_store();
    }

    /// How the rows are drawn now: their icon size and whether drives show
    /// a capacity bar.
    fn row_look(&self) -> row::RowLook {
        row::RowLook {
            icon_size: self.imp().icon_size.get(),
            capacity_bars: self.imp().capacity_bars.get(),
            pin_icons: self.imp().pin_icons.get(),
        }
    }

    pub(super) fn set_pin_icons(&self, options: ox_core::settings::IconOptions) {
        self.imp().pin_icons.set(options);
    }

    /// Draws a capacity bar under each mounted drive from the next time
    /// the rows are drawn, when `shown` (SIDE-018, SIDE-034).
    pub(super) fn set_capacity_bars(&self, shown: bool) {
        self.imp().capacity_bars.set(shown);
    }

    /// Draws the rows' icons `size` pixels big, or at the automatic size
    /// for 0 (Dolphin's Places panel Icon Size, SIDE-012).
    pub(super) fn set_icon_size(&self, size: u32) {
        if self.imp().icon_size.replace(size) == size {
            return;
        }
        let selected = self.selected_entry_index();
        self.imp().drawn_look.set(Some(self.row_look()));
        self.sync_visible_store();
        if let Some(entry_index) = selected {
            if let Some(vis_pos) = self.visible_position_of(entry_index) {
                self.selection().set_selected(vis_pos);
            }
        }
    }

    /// Highlights the row for `uri`, else the closest place that holds it
    /// (Dolphin's Places panel), or none. While that place's section is
    /// collapsed, its head is highlighted instead, as Explorer highlights
    /// the collapsed parent (SIDE-033).
    pub(super) fn select(&self, uri: &str) {
        let previous = self.imp().location.replace(Some(uri.to_owned()));
        if previous.as_deref() != Some(uri) {
            self.follow_drive_path(uri, false);
        }
        self.highlight_location();
    }

    /// Highlights the place for the location last given to [`Self::select`].
    fn highlight_location(&self) {
        let index = {
            let entries = self.imp().entries.borrow();
            let location = self.imp().location.borrow();
            let closest = location.as_deref().and_then(|uri| closest_place(&entries, uri));
            closest.map(|index| self.shown_holder(&entries, index))
        };
        let vis_pos = index.and_then(|index| self.visible_position_of(index));
        match vis_pos {
            Some(pos) => self.selection().set_selected(pos),
            None => self.selection().set_selected(gtk::INVALID_LIST_POSITION),
        }
    }

    /// The labels shown, for tests.
    #[cfg(test)]
    pub(super) fn labels(&self) -> Vec<String> {
        let entries = self.imp().entries.borrow();
        entries.iter().map(|entry| entry.label.clone()).collect()
    }

    /// Label of the currently selected row, for tests.
    #[cfg(test)]
    pub(in crate::window) fn selected_label(&self) -> Option<String> {
        let index = self.selected_entry_index()?;
        self.imp().entries.borrow().get(index).map(|e| e.label.clone())
    }

    /// The realized `GtkListView` row widget at logical `index`, for tests.
    #[cfg(test)]
    pub(in crate::window) fn row_widget_at(&self, index: usize) -> Option<gtk::Widget> {
        self.realized_row_for_entry(index).map(|(w, _)| w)
    }

    /// Scrolls to a place and waits for GTK to lay out its recycled row.
    #[cfg(test)]
    pub(in crate::window) fn scroll_to_row_for_test(&self, index: usize) -> gtk::Widget {
        let pos = self.visible_position_of(index).expect("the place is shown");
        self.list().scroll_to(pos, gtk::ListScrollFlags::NONE, None);
        if let Some(window) = self.root().and_downcast::<BrowserWindow>() {
            crate::test_support::harness::wait_for_frames(&window, 2);
        }
        crate::test_support::harness::wait_until("the place's row to be allocated", || {
            self.row_widget_at(index)
                .is_some_and(|row| row.is_mapped() && row.height() > 0)
        });
        self.row_widget_at(index).expect("the place has a row")
    }

    /// All currently realized `GtkListView` row widgets in visual order, for tests.
    #[cfg(test)]
    pub(in crate::window) fn realized_rows(&self) -> Vec<gtk::Widget> {
        let mut rows = Vec::new();
        let mut child = self.list().first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if sidebar_row_of(&widget).is_some_and(|row| row.entry_index().is_some()) {
                rows.push(widget);
            }
        }
        rows
    }

    /// Activates the row at logical `index`, for tests.
    #[cfg(test)]
    pub(in crate::window) fn activate_row_at(&self, index: usize) -> bool {
        let Some(vis_pos) = self.visible_position_of(index) else {
            return false;
        };
        self.list().emit_by_name::<()>("activate", &[&vis_pos]);
        true
    }
}

/// The tab a primary click with `modifiers` opens a place in: with Ctrl,
/// a background tab, or one in front with Shift too; `None` for a click
/// that opens the place in the current tab.
fn tab_action_for_click(modifiers: gdk::ModifierType) -> Option<WindowAction> {
    modifiers
        .contains(gdk::ModifierType::CONTROL_MASK)
        .then(|| gestures::open_action(modifiers))
}

/// The index of the entry for `uri`: the first that opens it, else the one
/// whose folder holds it most closely, as Dolphin highlights Documents in
/// Documents/Reports; `None` when no place holds it.
fn closest_place(entries: &[SidebarEntry], uri: &str) -> Option<usize> {
    let location = |entry: &SidebarEntry| match &entry.target {
        RowTarget::Location(candidate) => Some(candidate.clone()),
        RowTarget::MountVolume(_)
        | RowTarget::QuickAccess
        | RowTarget::PinDropTail
        | RowTarget::SavedSearch(_) => None,
    };
    let exact = entries
        .iter()
        .position(|entry| location(entry).is_some_and(|candidate| same_location(&candidate, uri)));
    if exact.is_some() {
        return exact;
    }
    let file = gio::File::for_uri(uri);
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| Some((index, location(entry)?)))
        .filter(|(_, candidate)| file.has_prefix(&gio::File::for_uri(candidate)))
        // The deepest holder wins; among equals, the first row.
        .min_by_key(|(index, candidate)| (std::cmp::Reverse(candidate.trim_end_matches('/').len()), *index))
        .map(|(index, _)| index)
}

/// The line between two sections.
fn section_separator() -> gtk::Separator {
    let line = gtk::Separator::new(gtk::Orientation::Horizontal);
    line.add_css_class("side-separator");
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icons::{Art, Icon};

    fn place(label: &str, uri: &str) -> SidebarEntry {
        SidebarEntry {
            section: Section::QuickAccess,
            level: entries::RowLevel::Place,
            label: label.to_owned(),
            icon: Art::Glyph(Icon::Folder),
            target: RowTarget::Location(uri.to_owned()),
            tooltip: label.to_owned(),
            pinned: false,
            menu: None,
            eject: None,
        }
    }

    /// parity: SIDE-004
    #[test]
    fn the_closest_place_that_holds_the_location_is_highlighted() {
        let entries = [
            place("Local Disk", "file:///"),
            place("Home", "file:///home/demo"),
            place("Documents", "file:///home/demo/Documents"),
            place("Docs", "file:///home/demo/Docs"),
        ];
        let at = |uri: &str| closest_place(&entries, uri).map(|index| entries[index].label.as_str());
        assert_eq!(at("file:///home/demo/Documents/Reports/2026"), Some("Documents"));
        assert_eq!(at("file:///home/demo/Documents/"), Some("Documents"));
        assert_eq!(at("file:///home/demo/Docs2"), Some("Home"), "not a name prefix");
        assert_eq!(at("file:///etc"), Some("Local Disk"));
        assert_eq!(at("smb://studio-nas/projects"), None);
    }

    /// parity: SIDE-015
    #[test]
    fn ctrl_click_opens_a_place_in_a_background_tab_and_with_shift_in_front() {
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let shift = gdk::ModifierType::SHIFT_MASK;
        assert_eq!(tab_action_for_click(gdk::ModifierType::empty()), None);
        assert_eq!(tab_action_for_click(shift), None);
        assert_eq!(tab_action_for_click(ctrl), Some(WindowAction::OpenTabBackground));
        assert_eq!(tab_action_for_click(ctrl | shift), Some(WindowAction::OpenTab));
    }
}
