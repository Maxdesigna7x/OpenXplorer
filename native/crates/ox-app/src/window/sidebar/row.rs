// SPDX-License-Identifier: AGPL-3.0-only
//! One sidebar row as a recycled widget for `GtkListView`: the `.side-entry`
//! row of `renderSidebar` in `v2.0.0:desktop/ui/app.js`, styled by
//! `resources/skin/sidebar.css`.
//!
//! Each visible slot in the `GtkListView` allocates a single [`SidebarRow`]
//! once and rebinds it on scroll or branch expand/collapse without creating
//! per-entry GTK widgets.

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;

use crate::icons::{self, Art, ArtImage, Icon};
use crate::window::landing;
use crate::window::place_menus::{removal_action, PlaceMenu};
use crate::window::window_action::WindowAction;

use super::entries::{EjectButton, RowLevel, RowTarget, Section};
use super::model::SidebarRowItem;
use super::{HiddenRow, Sidebar, HIDDEN_ROW_CLASS};

/// Glyphs and art are 16 pixels, as Windows 11's navigation pane icons
/// (owner decision 2026-11-06; the web's were 18 and 19).
const GLYPH_SIZE: i32 = 16;
const ART_SIZE: i32 = 16;

/// The expander chevron of This PC and Network (`icon('down')` at 9px).
const EXPANDER_SIZE: i32 = 9;

/// The class of the chevron of This PC and Network.
const CHEVRON_CLASS: &str = "side-expander";

/// The pin of a Quick access row.
const PIN_SIZE: i32 = 11;

/// The eject glyph of a removable drive's row.
const EJECT_SIZE: i32 = 14;

/// The class of the dashed drop tail of an empty Quick access.
pub(super) const PIN_DROP_TAIL_CLASS: &str = "quick-drop-tail";

/// CSS classes toggled on the list row widget per bound item.
const ROW_DYNAMIC_CLASSES: [&str; 9] = [
    "group",
    "indent",
    "branch",
    "quick-access",
    PIN_DROP_TAIL_CLASS,
    HIDDEN_ROW_CLASS,
    "file-drop-active",
    "drop-before",
    "drop-end",
];

/// How every row is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RowLook {
    /// The icon size in pixels, 0 for automatic (SIDE-012).
    pub icon_size: u32,
    /// Mounted drives show a capacity bar (SIDE-018); off, as Windows 11's
    /// navigation pane draws them (SIDE-034).
    pub capacity_bars: bool,
    pub pin_icons: ox_core::settings::IconOptions,
}

#[derive(Debug)]
struct RowIcon {
    art: Art,
    size: i32,
    pin: Option<(String, ox_core::settings::IconOptions)>,
}

#[derive(Debug)]
struct RowParts {
    content: gtk::Box,
    chevron_slot: gtk::Box,
    chevron: gtk::Button,
    icon_slot: gtk::Box,
    name_label: gtk::Label,
    capacity_slot: gtk::Box,
    pin_icon: gtk::Image,
    eject_slot: gtk::Box,
}

mod imp {
    use std::cell::{Cell, OnceCell, RefCell};

    use gtk::glib;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;

    use super::{EjectButton, RowIcon, RowParts, SidebarRowItem};

    #[derive(Debug, Default)]
    pub(crate) struct SidebarRow {
        pub(super) parts: OnceCell<RowParts>,
        pub(super) item: RefCell<Option<SidebarRowItem>>,
        pub(super) icon_cache: RefCell<Option<RowIcon>>,
        pub(super) capacity_uri: RefCell<Option<String>>,
        pub(super) eject_cache: RefCell<Option<EjectButton>>,
        pub(super) chevron_expanded: Cell<Option<bool>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SidebarRow {
        const NAME: &'static str = "OxSidebarRow";
        type Type = super::SidebarRow;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_layout_manager_type::<gtk::BinLayout>();
        }
    }

    impl ObjectImpl for SidebarRow {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().build_parts();
        }

        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for SidebarRow {}
}

glib::wrapper! {
    /// A reusable row widget inside the sidebar's `GtkListView`.
    pub(crate) struct SidebarRow(ObjectSubclass<imp::SidebarRow>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl SidebarRow {
    pub(super) fn new(sidebar: &Sidebar) -> Self {
        let row: Self = glib::Object::new();
        row.connect_chevron(sidebar);
        row.connect_map(Self::style_list_row);
        row
    }

    fn build_parts(&self) {
        let content = gtk::Box::builder().css_classes(["side-entry"]).build();

        let chevron = gtk::Button::builder()
            .css_classes([CHEVRON_CLASS])
            .valign(gtk::Align::Center)
            .focus_on_click(false)
            .can_focus(false)
            .build();
        let chevron_slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        chevron_slot.append(&chevron);
        chevron_slot.set_visible(false);
        content.append(&chevron_slot);

        let icon_slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        icon_slot.set_valign(gtk::Align::Center);
        content.append(&icon_slot);

        let name_label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["name"])
            .build();
        let capacity_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let texts_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        texts_box.append(&name_label);
        texts_box.append(&capacity_slot);
        content.append(&texts_box);

        let pin_icon = icons::image(Icon::Pin, PIN_SIZE);
        pin_icon.add_css_class("pin");
        pin_icon.set_visible(false);
        content.append(&pin_icon);

        let eject_slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        eject_slot.set_valign(gtk::Align::Center);
        eject_slot.set_visible(false);
        content.append(&eject_slot);

        let overlay = gtk::Overlay::builder().child(&content).build();
        overlay.add_overlay(&selection_bar());
        overlay.set_parent(self);

        let _ = self.imp().parts.set(RowParts {
            content,
            chevron_slot,
            chevron,
            icon_slot,
            name_label,
            capacity_slot,
            pin_icon,
            eject_slot,
        });
    }

    fn parts(&self) -> &RowParts {
        self.imp().parts.get().expect("constructed builds parts")
    }

    fn connect_chevron(&self, sidebar: &Sidebar) {
        let chevron = &self.parts().chevron;
        chevron.connect_clicked(glib::clone!(
            #[weak(rename_to = row)]
            self,
            #[weak]
            sidebar,
            move |_| {
                let uri = row
                    .imp()
                    .item
                    .borrow()
                    .as_ref()
                    .and_then(SidebarRowItem::branch_uri);
                if let Some(uri) = uri {
                    sidebar.toggle_branch(&uri);
                }
            }
        ));
    }

    pub(super) fn entry_index(&self) -> Option<usize> {
        self.imp().item.borrow().as_ref().map(SidebarRowItem::entry_index)
    }

    pub(super) fn bound_item(&self) -> Option<SidebarRowItem> {
        self.imp().item.borrow().clone()
    }

    pub(super) fn is_bound_to(&self, item: &SidebarRowItem) -> bool {
        self.imp().item.borrow().as_ref() == Some(item)
    }

    /// Binds `item` onto this recycled widget and its enclosing `ListView` row.
    pub(super) fn bind(&self, item: &SidebarRowItem, look: RowLook, list_item: &gtk::ListItem) {
        let imp = self.imp();
        let parts = self.parts();
        let entry = item.entry();
        imp.item.replace(Some(item.clone()));

        let is_drop_tail = matches!(entry.target, RowTarget::PinDropTail);
        list_item.set_selectable(!is_drop_tail);
        list_item.set_activatable(!is_drop_tail);
        list_item.set_focusable(!is_drop_tail);
        list_item.set_accessible_label(&entry.label);
        list_item.set_accessible_description(&entry.tooltip);

        self.bind_chevron(item, &entry);

        // Icon (cached by `(Art, size)` to avoid rebuilding identical folder icons).
        // Expanded folder branches in the tree show an open-folder glyph.
        let effective_art = if item.branch_expanded() == Some(true)
            && entry.icon == Art::Glyph(Icon::Folder)
        {
            Art::Glyph(Icon::FolderOpen)
        } else {
            entry.icon
        };
        let (default_size, icon_class) = match effective_art {
            Art::Glyph(_) | Art::TintedGlyph(..) => (GLYPH_SIZE, "side-glyph"),
            Art::Folder | Art::ZipFolder | Art::File(_) | Art::Network(_) => (ART_SIZE, "side-art"),
        };
        let size = i32::try_from(look.icon_size)
            .ok()
            .filter(|chosen| *chosen > 0)
            .unwrap_or(default_size);
        let pin = match &entry.target {
            RowTarget::Location(uri) if entry.section == Section::QuickAccess => Some(uri.as_str()),
            _ => None,
        };
        let wanted_pin = pin.map(|uri| (uri, look.pin_icons));
        let already_shown = imp.icon_cache.borrow().as_ref().is_some_and(|shown| {
            shown.art == effective_art
                && shown.size == size
                && shown.pin.as_ref().map(|(uri, options)| (uri.as_str(), *options)) == wanted_pin
        });
        if !already_shown {
            while let Some(child) = parts.icon_slot.first_child() {
                parts.icon_slot.remove(&child);
            }
            let image = pin.map_or_else(
                || ArtImage::new(effective_art, size),
                |uri| ArtImage::new_for_pin(effective_art, size, uri, look.pin_icons),
            );
            image.add_css_class(icon_class);
            if matches!(effective_art, Art::Network(_)) {
                image.set_tooltip_text(Some(&ox_core::i18n::gettext("Network share")));
            }
            parts.icon_slot.append(&image);
            imp.icon_cache.replace(Some(RowIcon {
                art: effective_art,
                size,
                pin: wanted_pin.map(|(uri, options)| (uri.to_owned(), options)),
            }));
        }

        // Name & optional drive capacity bar.
        if parts.name_label.text().as_str() != entry.label {
            parts.name_label.set_label(&entry.label);
        }
        let drive_uri = match &entry.menu {
            Some(PlaceMenu::Drive { uri, .. }) if look.capacity_bars => Some(uri.clone()),
            _ => None,
        };
        if *imp.capacity_uri.borrow() != drive_uri {
            if let Some(child) = parts.capacity_slot.first_child() {
                parts.capacity_slot.remove(&child);
            }
            if let Some(uri) = drive_uri.as_deref() {
                // Each measurement owns a separate destination. An old result
                // cannot paint a recycled row after its drive changes.
                let capacity = gtk::Box::new(gtk::Orientation::Vertical, 0);
                parts.capacity_slot.append(&capacity);
                landing::show_capacity(&capacity, uri, false);
            }
            imp.capacity_uri.replace(drive_uri);
        }

        // Pin icon.
        parts.pin_icon.set_visible(entry.pinned);

        // Eject button (only on removable drives).
        if *imp.eject_cache.borrow() != entry.eject {
            while let Some(child) = parts.eject_slot.first_child() {
                parts.eject_slot.remove(&child);
            }
            if let Some(ref eject) = entry.eject {
                parts.eject_slot.append(&eject_button(eject));
                parts.eject_slot.set_visible(true);
            } else {
                parts.eject_slot.set_visible(false);
            }
            imp.eject_cache.replace(entry.eject.clone());
        }

        if self.is_mapped() {
            self.style_list_row();
        }
    }

    fn bind_chevron(&self, item: &SidebarRowItem, entry: &super::SidebarEntry) {
        let parts = self.parts();
        parts.chevron.set_action_name(None);
        parts.chevron.set_action_target_value(None);

        let (label, expanded, visible, slot_width, indent) = if let Some(expanded) = item.branch_expanded() {
            let indent = i32::from(entry.level.depth().saturating_sub(1).min(12)) * 16;
            (entry.label.as_str(), expanded, item.can_expand(), 14, indent)
        } else if let Some((key, label)) = entry.section.hiding().filter(|_| entry.level == RowLevel::Group) {
            parts.chevron.set_action_target_value(Some(&key.to_variant()));
            WindowAction::ToggleSidebarSection.assign_to(&parts.chevron);
            (label, !item.section_collapsed(), true, -1, 0)
        } else {
            parts.chevron_slot.set_visible(false);
            parts.content.set_margin_start(0);
            return;
        };
        parts.chevron_slot.set_size_request(slot_width, -1);
        parts.chevron_slot.set_visible(true);
        parts.chevron.set_visible(visible);
        parts.content.set_margin_start(indent);
        if !visible {
            return;
        }
        if self.imp().chevron_expanded.replace(Some(expanded)) == Some(expanded) {
            update_chevron_label(&parts.chevron, label, expanded);
        } else {
            draw_named_chevron(&parts.chevron, label, expanded);
        }
    }

    fn style_list_row(&self) {
        // On the first bind the enclosing GTK row can still be floating.
        // Wait until it is mapped before taking a reference to its parent.
        let item = self.imp().item.borrow();
        let (Some(parent), Some(item)) = (self.parent(), item.as_ref()) else {
            return;
        };
        let entry = item.entry();
        for class in ROW_DYNAMIC_CLASSES {
            parent.remove_css_class(class);
        }
        match entry.level {
            RowLevel::Place => {}
            RowLevel::Group => parent.add_css_class("group"),
            RowLevel::Child | RowLevel::Descendant(_) => parent.add_css_class("indent"),
        }
        if entry.section == Section::QuickAccess {
            parent.add_css_class("quick-access");
        }
        if matches!(entry.target, RowTarget::PinDropTail) {
            parent.add_css_class(PIN_DROP_TAIL_CLASS);
        }
        if item.hidden() != HiddenRow::Shown {
            parent.add_css_class(HIDDEN_ROW_CLASS);
        }
        if let Some(class) = item.drop_class() {
            parent.add_css_class(class);
        }
        parent.set_tooltip_text(Some(&entry.tooltip));
        if let Some(expanded) = item.branch_expanded() {
            parent.add_css_class("branch");
            parent.update_state(&[gtk::accessible::State::Expanded(
                item.can_expand().then_some(expanded),
            )]);
        } else if entry.level == RowLevel::Group {
            parent.update_state(&[gtk::accessible::State::Expanded(Some(!item.section_collapsed()))]);
        } else {
            parent.reset_state(gtk::AccessibleState::Expanded);
        }
    }

    pub(super) fn unbind(&self) {
        self.imp().item.take();
    }

    /// Updates just the expanded chevron, folder-open icon, and accessible state in place.
    pub(super) fn set_expanded_visual(&self, name: &str, expanded: bool, can_expand: bool) {
        let parts = self.parts();
        parts.chevron.set_visible(can_expand);
        if can_expand {
            if self.imp().chevron_expanded.replace(Some(expanded)) == Some(expanded) {
                update_chevron_label(&parts.chevron, name, expanded);
            } else {
                draw_named_chevron(&parts.chevron, name, expanded);
            }
        }
        // Swap folder glyph between closed and open in-place when toggling a branch.
        let swap_to = {
            let cache = self.imp().icon_cache.borrow();
            cache.as_ref().and_then(|shown| {
                if matches!(shown.art, Art::Glyph(Icon::Folder | Icon::FolderOpen)) {
                    let target = if expanded {
                        Art::Glyph(Icon::FolderOpen)
                    } else {
                        Art::Glyph(Icon::Folder)
                    };
                    (shown.art != target).then_some((target, shown.size, shown.pin.clone()))
                } else {
                    None
                }
            })
        };
        if let Some((target, size, pin)) = swap_to {
            while let Some(child) = parts.icon_slot.first_child() {
                parts.icon_slot.remove(&child);
            }
            let image = ArtImage::new(target, size);
            image.add_css_class("side-glyph");
            parts.icon_slot.append(&image);
            self.imp().icon_cache.replace(Some(RowIcon {
                art: target,
                size,
                pin,
            }));
        }
        let state = can_expand.then_some(expanded);
        if let Some(parent) = self.is_mapped().then(|| self.parent()).flatten() {
            parent.update_state(&[gtk::accessible::State::Expanded(state)]);
        }
    }

    /// Updates just the drop highlight CSS class on this realized row.
    pub(super) fn set_drop_class_visual(&self, class: Option<&'static str>) {
        let update = |target: &gtk::Widget| {
            for c in ["file-drop-active", "drop-before", "drop-end"] {
                target.remove_css_class(c);
            }
            if let Some(c) = class {
                target.add_css_class(c);
            }
        };
        if let Some(parent) = self.is_mapped().then(|| self.parent()).flatten() {
            update(&parent);
        }
    }
}

/// The eject button of a removable drive: runs Eject, or Disconnect for a
/// drive that can only be unmounted.
fn eject_button(eject: &EjectButton) -> gtk::Button {
    let button = gtk::Button::builder()
        .child(&icons::image(Icon::ArrowEject, EJECT_SIZE))
        .tooltip_text(eject.label)
        .valign(gtk::Align::Center)
        .css_classes(["side-eject"])
        .build();
    button.update_property(&[gtk::accessible::Property::Label(eject.label)]);
    removal_action(eject.removal).assign_with_target_to(&button, &eject.uri.to_variant());
    button
}

fn update_chevron_label(chevron: &gtk::Button, name: &str, expanded: bool) {
    let label = if expanded {
        ox_core::i18n::format_message("Collapse {section}", &[("section", name)])
    } else {
        ox_core::i18n::format_message("Expand {section}", &[("section", name)])
    };
    chevron.set_tooltip_text(Some(&label));
    chevron.update_property(&[gtk::accessible::Property::Label(&label)]);
}

pub(super) fn draw_named_chevron(chevron: &gtk::Button, name: &str, expanded: bool) {
    let glyph = if expanded {
        Icon::ChevronDown16
    } else {
        Icon::ChevronRight16
    };
    chevron.set_child(Some(&icons::image(glyph, EXPANDER_SIZE)));
    update_chevron_label(chevron, name, expanded);
}

/// Whether `widget` is a row's chevron or inside one.
pub(super) fn is_on_chevron(widget: &gtk::Widget) -> bool {
    std::iter::successors(Some(widget.clone()), WidgetExt::parent)
        .take_while(|widget| !widget.is::<SidebarRow>() && !widget.is::<gtk::ListView>())
        .any(|widget| widget.has_css_class(CHEVRON_CLASS))
}

/// The accent bar that marks the selected row.
fn selection_bar() -> gtk::Box {
    gtk::Box::builder()
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Start)
        .can_target(false)
        .css_classes(["pill"])
        .build()
}

/// Finds the [`SidebarRow`] inside a `GtkListView` row widget (or the widget itself).
pub(super) fn sidebar_row_of(widget: &gtk::Widget) -> Option<SidebarRow> {
    if let Ok(row) = widget.clone().downcast::<SidebarRow>() {
        return Some(row);
    }
    widget
        .first_child()
        .and_then(|child| child.downcast::<SidebarRow>().ok())
}
