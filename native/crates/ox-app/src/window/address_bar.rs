// SPDX-License-Identifier: AGPL-3.0-only
//! The address bar: breadcrumbs, or an editable address.
//!
//! Ports `renderNavigation`, `editAddress` and `finishAddress` in
//! `v2.0.0:desktop/ui/app.js`: the location's icon, then crumbs divided by `/`
//! (`\` on SMB, none after the `/` root) as the current app draws them.
//! As in Windows 11 File Explorer, a chevron after the icon lists the
//! top-level places, and crumbs that do not fit collapse into a « button
//! in its place, so the current folder always shows and a deep path never
//! widens the window ([`crumb_strip`]). Clicking the icon or blank space,
//! or pressing Ctrl+L, edits the address; leaving the entry returns to
//! the breadcrumbs.
//!
//! Each crumb activates `win.go-to`, names itself "Go to …" for screen
//! readers, shows its full address as a tooltip and opens in a background
//! tab on a middle-click; as in Dolphin, a Ctrl+click opens it in a tab
//! and a Shift+click in a window. The address can stay editable text
//! (NAV-029), and the `suggestions` module lists the typed history and
//! completions under the entry.
//!
//! [`AddressBar`] is a `GtkBox` subclass laid out by the template
//! `resources/ui/address-bar.ui`. The window hears what the user typed
//! through [`AddressBar::connect_submitted`] and
//! [`AddressBar::connect_cancelled`], never through the entry itself.

mod crumb_input;
mod crumb_strip;
mod suggestions;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib};
use ox_core::location::Crumb;

use crate::icons::{self, Icon};

use super::crumb_menus;
use super::gestures;
use super::window_action::WindowAction;
use super::BrowserWindow;
use crumb_strip::{CrumbStrip, CRUMB_CLASS, DIVIDER_CLASS};

/// The location icon: 16 pixels (ui-spec.md §4.2; the web app's was 17).
const ICON_SIZE: i32 = 16;

/// The glyph of the edit chevron.
const CHEVRON_GLYPH: i32 = 12;

/// The CSS class of the crumb a drop would go into (DND-011).
const CRUMB_DROP_CLASS: &str = "file-drop-active";

/// What the address bar shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddressMode {
    /// One button per ancestor.
    Crumbs,
    /// A text entry holding the address.
    Entry,
}

impl AddressMode {
    /// The name of the mode's page in the template's stack.
    const fn name(self) -> &'static str {
        match self {
            AddressMode::Crumbs => "crumbs",
            AddressMode::Entry => "entry",
        }
    }
}

/// One crumb as the bar shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CrumbButton {
    /// The folder or page.
    pub crumb: Crumb,
    /// The full address, for the tooltip.
    pub address: String,
    /// The `/` or `\\` drawn before the crumb, if any
    /// ([`ox_core::location::crumb_divider`]).
    pub divider_before: Option<&'static str>,
    /// The crumb of search results, which runs the search again rather
    /// than opening its folder.
    pub refreshes: bool,
}

mod imp {
    use std::cell::{Cell, OnceCell, RefCell};

    use gtk::glib;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;

    /// Private state of [`super::AddressBar`]: the template's widgets.
    #[derive(Debug, Default, gtk::CompositeTemplate)]
    #[template(file = "../../resources/ui/address-bar.ui")]
    pub(crate) struct AddressBar {
        /// The location's glyph or colour folder.
        #[template_child]
        pub(super) icon: TemplateChild<gtk::Image>,
        /// The breadcrumbs or the entry ([`super::AddressMode`]).
        #[template_child]
        pub(super) stack: TemplateChild<gtk::Stack>,
        /// The chevron or «, the crumb buttons and their dividers.
        #[template_child]
        pub(super) crumbs: TemplateChild<super::CrumbStrip>,
        /// The editable address.
        #[template_child]
        pub(super) entry: TemplateChild<gtk::Entry>,
        /// The chevron that edits the address.
        #[template_child]
        pub(super) edit_button: TemplateChild<gtk::Button>,
        /// The address stays editable text instead of crumbs (NAV-029).
        pub(super) always_editable: Cell<bool>,
        /// The typed history and completions under the entry
        /// ([`super::suggestions`]).
        pub(super) suggestion_popover: OnceCell<gtk::Popover>,
        /// The rows of the list.
        pub(super) suggestion_list: OnceCell<gtk::ListBox>,
        /// Addresses applied with Enter, most recent first (NAV-043).
        pub(super) typed_history: RefCell<Vec<String>>,
        /// The entry's text is being set from the list, not typed.
        pub(super) quiet_change: Cell<bool>,
        /// The entry's text as last typed or set, not taken from the
        /// list, which the entry shows again when the selection moves off
        /// the list or Escape closes it.
        pub(super) text_typed: RefCell<String>,
        /// Escape closed the list, and no edit has come since: completions
        /// that arrive late, for the text as it was, stay closed.
        pub(super) list_dismissed: Cell<bool>,
        /// The protocols offered under the empty entry (NET-029).
        pub(super) protocols: OnceCell<gtk::Popover>,
        /// The local folder URI currently shown as a folder icon.
        pub(super) icon_uri: RefCell<Option<String>>,
        /// The folder icon options used for the current folder icon.
        pub(super) icon_options: Cell<ox_core::settings::IconOptions>,
        /// Pending custom-icon lookup for the current folder.
        pub(super) icon_lookup: RefCell<Option<glib::JoinHandle<()>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for AddressBar {
        const NAME: &'static str = "OxAddressBar";
        type Type = super::AddressBar;
        type ParentType = gtk::Box;

        fn class_init(klass: &mut Self::Class) {
            super::CrumbStrip::ensure_type();
            klass.bind_template();
        }

        fn instance_init(bar: &glib::subclass::InitializingObject<Self>) {
            bar.init_template();
        }
    }

    impl ObjectImpl for AddressBar {
        fn constructed(&self) {
            self.parent_constructed();
            crate::i18n::translate_template(&*self.obj(), "address-bar.ui");
            self.obj().finish_template();
        }

        fn dispose(&self) {
            if let Some(lookup) = self.icon_lookup.take() {
                lookup.abort();
            }
            if let Some(popover) = self.suggestion_popover.get() {
                popover.unparent();
            }
            // The chooser is parented to the entry, which does not know it.
            if let Some(protocols) = self.protocols.get() {
                protocols.unparent();
            }
        }
    }

    impl WidgetImpl for AddressBar {}
    impl BoxImpl for AddressBar {}
}

glib::wrapper! {
    /// The address bar in the navigation row.
    pub(crate) struct AddressBar(ObjectSubclass<imp::AddressBar>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

impl AddressBar {
    /// Adds what the template cannot express: the glyphs, the chevrons'
    /// actions, and the crumbs' click handling.
    fn finish_template(&self) {
        let imp = self.imp();
        icons::set_icon(&imp.icon, Icon::FileFolder, ICON_SIZE);
        let chevron = icons::image(Icon::ChevronDown16, CHEVRON_GLYPH);
        imp.edit_button.set_child(Some(&chevron));
        WindowAction::AddressHistory.assign_to(&*imp.edit_button);
        self.add_strip_menus();
        self.edit_on_blank_click();
        self.add_crumb_clipboard_shortcuts();
        self.add_location_menu();
        imp.entry.set_extra_menu(Some(&address_options_menu()));
        self.add_suggestions();
        let protocols = super::address_protocols::protocol_chooser(&imp.entry);
        imp.protocols
            .set(protocols)
            .expect("the template is finished once");
    }

    /// The chevron after the icon lists the top-level places, and the «
    /// in its place the crumbs it hides, then those places, as Windows 11
    /// File Explorer's address bar does.
    fn add_strip_menus(&self) {
        let strip = &*self.imp().crumbs;
        strip
            .root_button()
            .update_property(&[gtk::accessible::Property::Label(&ox_core::i18n::gettext(
                "Show locations",
            ))]);
        strip.root_button().connect_clicked(glib::clone!(
            #[weak(rename_to = bar)]
            self,
            move |button| {
                if let Some(window) = bar.root().and_downcast::<BrowserWindow>() {
                    window.show_places_menu(button.upcast_ref());
                }
            }
        ));
        strip
            .overflow_button()
            .update_property(&[gtk::accessible::Property::Label(&ox_core::i18n::gettext(
                "Show earlier folders",
            ))]);
        strip.overflow_button().connect_clicked(glib::clone!(
            #[weak(rename_to = bar)]
            self,
            move |button| {
                if let Some(window) = bar.root().and_downcast::<BrowserWindow>() {
                    window.show_hidden_crumbs_menu(button.upcast_ref(), &bar.hidden_crumbs());
                }
            }
        ));
    }

    /// A click on the location icon or on blank space around the crumbs
    /// starts editing. Crumb buttons and dividers claim their own clicks,
    /// so only the icon and blank space get here.
    fn edit_on_blank_click(&self) {
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        click.connect_released(glib::clone!(
            #[weak(rename_to = bar)]
            self,
            move |gesture, _, _, _| {
                if bar.mode() != AddressMode::Crumbs {
                    return;
                }
                WindowAction::Location.activate_from(&bar, None);
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        ));
        self.add_controller(click);
    }

    /// A real move to another control ends editing. The window's logical
    /// focus still names the entry during a desktop keyboard grab.
    pub(super) fn show_crumbs_when_focus_leaves(&self, window: &BrowserWindow) {
        window.connect_focus_widget_notify(glib::clone!(
            #[weak(rename_to = bar)]
            self,
            move |window| {
                let entry = &*bar.imp().entry;
                let editing = GtkWindowExt::focus(window).is_some_and(|focus| {
                    focus == *entry.upcast_ref::<gtk::Widget>() || focus.is_ancestor(entry)
                });
                if !editing && bar.mode() == AddressMode::Entry && !bar.is_always_editable() {
                    bar.imp().stack.set_visible_child_name(AddressMode::Crumbs.name());
                }
            }
        ));
    }

    /// Calls `on_submitted` with the typed address when Enter is pressed
    /// in the entry.
    pub(super) fn connect_submitted(&self, on_submitted: impl Fn(&str) + 'static) {
        self.imp()
            .entry
            .connect_activate(move |entry| on_submitted(entry.text().as_str()));
    }

    /// Calls `on_cancelled` when Escape is pressed in the entry, which
    /// the entry then ignores.
    pub(super) fn connect_cancelled(&self, on_cancelled: impl Fn() + 'static) {
        let escape = gtk::EventControllerKey::new();
        escape.connect_key_pressed(move |_, key, _, _| {
            if key != gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            on_cancelled();
            glib::Propagation::Stop
        });
        self.imp().entry.add_controller(escape);
    }

    /// What the bar shows now.
    pub(super) fn mode(&self) -> AddressMode {
        let shown = self.imp().stack.visible_child_name();
        if shown.as_deref() == Some(AddressMode::Entry.name()) {
            AddressMode::Entry
        } else {
            AddressMode::Crumbs
        }
    }

    /// Shows the location's crumbs, address text and icon. Text the user
    /// is typing is left alone.
    pub(super) fn show_location(
        &self,
        uri: &str,
        crumbs: &[CrumbButton],
        address: &str,
        icon: Icon,
        icon_options: ox_core::settings::IconOptions,
    ) {
        let imp = self.imp();
        self.set_location_icon(uri, icon, icon_options);
        self.set_tooltip_text(Some(&ox_core::i18n::format_message(
            "{address} · Click blank space or press Ctrl+L to edit",
            &[("address", address)],
        )));
        let typing = self.mode() == AddressMode::Entry && imp.entry.focus_child().is_some();
        if !typing {
            imp.entry.set_text(address);
        }
        self.show_crumb_buttons(crumbs);
    }

    /// Re-reads the custom icon of `uri` if the address bar is showing it.
    pub(super) fn refresh_custom_icon(&self, uri: &str) {
        let imp = self.imp();
        let matches = imp
            .icon_uri
            .borrow()
            .as_deref()
            .is_some_and(|shown| ox_core::location::same_location(shown, uri));
        if matches {
            let options = imp.icon_options.get();
            self.set_location_icon(uri, Icon::FileFolder, options);
        }
    }

    fn set_location_icon(&self, uri: &str, icon: Icon, icon_options: ox_core::settings::IconOptions) {
        let imp = self.imp();
        if let Some(lookup) = imp.icon_lookup.take() {
            lookup.abort();
        }
        if icon != Icon::FileFolder {
            imp.icon_uri.replace(None);
            icons::set_icon(&imp.icon, icon, ICON_SIZE);
            return;
        }
        imp.icon_options.set(icon_options);
        icons::set_folder_image(&imp.icon, ICON_SIZE, icon_options);
        if !uri.starts_with("file:") {
            imp.icon_uri.replace(None);
            return;
        }
        imp.icon_uri.replace(Some(uri.to_owned()));
        let uri = uri.to_owned();
        let bar = self.downgrade();
        let task = glib::spawn_future_local(async move {
            let custom = crate::folder_view::CustomIcon::for_local_uri(&uri).await;
            if custom.is_empty() {
                return;
            }
            let Some((display, scale, direction)) = bar
                .upgrade()
                .map(|bar| (bar.display(), bar.scale_factor().max(1), bar.direction()))
            else {
                return;
            };
            let paintable = custom.paintable(&display, ICON_SIZE, scale, direction).await;
            if let (Some(paintable), Some(bar)) = (paintable, bar.upgrade()) {
                let imp = bar.imp();
                if imp.icon_uri.borrow().as_deref() == Some(uri.as_str()) {
                    imp.icon.set_pixel_size(ICON_SIZE);
                    imp.icon.set_paintable(Some(&paintable));
                }
            }
        });
        imp.icon_lookup.replace(Some(task));
    }

    /// Replaces the crumb buttons, the last one announced as the current
    /// location (`aria-current` in app.js).
    fn show_crumb_buttons(&self, crumbs: &[CrumbButton]) {
        let crumb_box = &*self.imp().crumbs;
        crumb_box.clear();
        let last = crumbs.len().saturating_sub(1);
        for (index, crumb) in crumbs.iter().enumerate() {
            let next = crumbs.get(index + 1).map(|next| next.crumb.uri.as_str());
            if crumb.divider_before.is_some() {
                let label = divider_label();
                if let Some(previous) = index.checked_sub(1).and_then(|previous| crumbs.get(previous)) {
                    crumb_menus::open_subfolders_on_click(&label, &previous.crumb.uri, &crumb.crumb.uri);
                }
                crumb_box.append(&label);
            }
            let button = crumb_button(crumb);
            if !crumb.refreshes {
                crumb_menus::open_subfolders_on_down(&button, &crumb.crumb.uri, next);
            }
            if index == last {
                button.update_property(&[gtk::accessible::Property::Description(&ox_core::i18n::gettext(
                    "Current location",
                ))]);
            }
            crumb_box.append(&button);
        }
    }

    /// Replaces the entry with the breadcrumbs, resetting the entry to
    /// `address` so typed text is discarded. An address kept editable
    /// stays text.
    pub(super) fn show_crumbs(&self, address: &str) {
        let imp = self.imp();
        imp.entry.set_text(address);
        let mode = if self.is_always_editable() {
            AddressMode::Entry
        } else {
            AddressMode::Crumbs
        };
        imp.stack.set_visible_child_name(mode.name());
    }

    /// Keeps the address as editable text instead of crumbs, or returns to
    /// the crumbs (NAV-029).
    pub(super) fn set_always_editable(&self, editable: bool) {
        self.imp().always_editable.set(editable);
        let address = self.imp().entry.text();
        self.show_crumbs(&address);
    }

    /// Whether the address stays editable text.
    pub(super) fn is_always_editable(&self) -> bool {
        self.imp().always_editable.get()
    }

    /// Shows the entry holding `address`, focused with all text selected.
    pub(super) fn edit(&self, address: &str) {
        let imp = self.imp();
        imp.entry.set_text(address);
        imp.stack.set_visible_child_name(AddressMode::Entry.name());
        imp.entry.grab_focus();
        imp.entry.select_region(0, -1);
    }

    /// Whether the entry has keyboard focus with its whole text selected,
    /// as Ctrl+L leaves it: a second Ctrl+L then returns to the crumbs, as
    /// in Dolphin (NAV-028).
    pub(super) fn edits_whole_address(&self) -> bool {
        let entry = &*self.imp().entry;
        let focused = entry.has_focus() || entry.focus_child().is_some();
        let length = i32::try_from(entry.text().chars().count()).unwrap_or(i32::MAX);
        self.mode() == AddressMode::Entry && focused && entry.selection_bounds() == Some((0, length))
    }

    /// The editable address, for tests.
    #[cfg(test)]
    pub(super) fn entry(&self) -> gtk::Entry {
        self.imp().entry.get()
    }

    /// The protocol chooser, for tests.
    #[cfg(test)]
    pub(super) fn protocol_chooser(&self) -> gtk::Popover {
        self.imp().protocols.get().expect("built with the bar").clone()
    }

    /// The folder of the crumb at (`x`, `y`) in the bar, where a drop
    /// would go; `None` elsewhere and while the address is edited.
    pub(super) fn crumb_location_at(&self, x: f64, y: f64) -> Option<String> {
        let target = self.crumb_at(x, y)?.action_target_value()?;
        target.str().map(str::to_owned)
    }

    /// The crumb at (`x`, `y`) in the bar; `None` elsewhere and while the
    /// address is edited.
    pub(super) fn crumb_at(&self, x: f64, y: f64) -> Option<gtk::Button> {
        if self.mode() != AddressMode::Crumbs {
            return None;
        }
        let picked = self.pick(x, y, gtk::PickFlags::DEFAULT)?;
        let crumb = std::iter::successors(Some(picked), WidgetExt::parent)
            .find(|widget| widget.has_css_class(CRUMB_CLASS))?;
        crumb.downcast::<gtk::Button>().ok()
    }

    /// Opens `text` as though it was typed into the address and Enter
    /// pressed.
    pub(super) fn submit_text(&self, text: &str) {
        let entry = &*self.imp().entry;
        entry.set_text(text);
        entry.emit_by_name::<()>("activate", &[]);
    }

    /// Highlights the crumb of `folder` as where a drop would go, or none
    /// (DND-011).
    pub(super) fn highlight_crumb(&self, folder: Option<&str>) {
        for button in self.crumb_buttons() {
            let target = button.action_target_value();
            let is_target = folder.is_some() && target.as_ref().and_then(glib::Variant::str) == folder;
            if is_target {
                button.add_css_class(CRUMB_DROP_CLASS);
            } else {
                button.remove_css_class(CRUMB_DROP_CLASS);
            }
        }
    }

    /// Every crumb button, first to last, those the « hides included.
    pub(super) fn crumb_buttons(&self) -> Vec<gtk::Button> {
        self.imp()
            .crumbs
            .items()
            .into_iter()
            .filter(|item| item.has_css_class(CRUMB_CLASS))
            .filter_map(|item| item.downcast::<gtk::Button>().ok())
            .collect()
    }

    /// The crumbs the « hides because the bar is too narrow for them,
    /// first to last.
    pub(super) fn hidden_crumbs(&self) -> Vec<gtk::Button> {
        self.imp().crumbs.hidden_crumbs()
    }

    /// The chevron after the icon and the « shown in its place, for tests.
    #[cfg(test)]
    pub(super) fn strip_buttons(&self) -> (gtk::Button, gtk::Button) {
        let strip = &*self.imp().crumbs;
        (strip.root_button().clone(), strip.overflow_button().clone())
    }
}

/// The address bar's options, added to the entry's own menu so an
/// address kept editable can return to crumbs (NAV-029).
fn address_options_menu() -> gio::Menu {
    let menu = gio::Menu::new();
    let editable = WindowAction::EditableLocation.detailed_name();
    menu.append(Some("Keep address editable"), Some(&editable));
    menu.append(
        Some("Show full path"),
        Some(&WindowAction::ShowFullPath.detailed_name()),
    );
    menu
}

/// The divider between crumbs: Windows 11 Explorer's chevron, drawn by
/// the skin (`.crumb-divider`), where app.js wrote the path's `/` or `\\`.
/// Hidden from screen readers as `aria-hidden` hides it in app.js.
fn divider_label() -> gtk::Label {
    gtk::Label::builder()
        .accessible_role(gtk::AccessibleRole::Presentation)
        .css_classes([DIVIDER_CLASS])
        .build()
}

/// A crumb that opens its folder, named "Go to …" for screen readers; the
/// crumb of search results runs the search again.
fn crumb_button(crumb: &CrumbButton) -> gtk::Button {
    let uri = crumb.crumb.uri.as_str();
    if crumb.refreshes {
        return gtk::Button::builder()
            .label(&crumb.crumb.label)
            .tooltip_text(&crumb.address)
            .action_name(WindowAction::Refresh.detailed_name())
            .css_classes([CRUMB_CLASS])
            .build();
    }
    let button = gtk::Button::builder()
        .label(&crumb.crumb.label)
        .tooltip_text(&crumb.address)
        .action_name(WindowAction::GoTo.detailed_name())
        .action_target(&uri.to_variant())
        .css_classes([CRUMB_CLASS])
        .build();
    button.update_property(&[gtk::accessible::Property::Label(&ox_core::i18n::format_message(
        "Go to {label}",
        &[("label", &crumb.crumb.label)],
    ))]);
    gestures::open_folder_on_middle_click(&button, uri);
    crumb_input::open_elsewhere_on_modified_click(&button, uri);
    button
}
