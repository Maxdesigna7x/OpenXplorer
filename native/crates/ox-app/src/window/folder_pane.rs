// SPDX-License-Identifier: AGPL-3.0-only
//! The folder pane: the details and icon views, the empty and error state,
//! and the landing pages.
//!
//! Ports the `main` area of `v2.0.0:desktop/ui/index.html` and `renderContent` in
//! `v2.0.0:desktop/ui/app.js`. Only the visible view is attached to the selection
//! model: a hidden `GtkGridView` still builds and binds its tiles for every
//! change, which made large folders several times slower to list.
//!
//! [`FolderPane`] is a widget subclass around a `GtkOverlay` (the pages,
//! with their notes laid over them). The views are widgets of their
//! own: [`DetailsView`] and [`IconView`], which keeps its tiles' scale.

mod parts;
mod view;
mod zoom;

use std::cell::Cell;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::glib;

use crate::folder_view::cells::CellOwners;
use crate::folder_view::details::DetailsView;
use crate::folder_view::grid::{GroupedSelection, IconView};
use crate::folder_view::model::FolderModel;
use crate::text_size::TextSize;

use super::empty_page::EmptyState;

use parts::PaneParts;
pub(crate) use view::FolderView;

/// How long after a scroll position is restored a relayout may still
/// move it; see [`FolderPane::restore_scroll_position`].
const RELAYOUT_WINDOW: std::time::Duration = std::time::Duration::from_millis(250);

/// What the folder pane shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PanePage {
    /// The folder's items.
    Listing,
    /// The empty, filtered-out, loading or error state.
    Empty,
    /// A landing page (This PC).
    Landing,
}

impl PanePage {
    /// Every page, in the order the pane stacks them.
    const ALL: [PanePage; 3] = [PanePage::Listing, PanePage::Empty, PanePage::Landing];

    /// The name of the page in the pane's stack.
    const fn name(self) -> &'static str {
        match self {
            PanePage::Listing => "listing",
            PanePage::Empty => "empty",
            PanePage::Landing => "landing",
        }
    }
}

mod imp {
    use std::cell::{OnceCell, RefCell};

    use gtk::glib;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;

    use super::PaneParts;

    /// Private state of [`super::FolderPane`].
    #[derive(Debug, Default)]
    pub(crate) struct FolderPane {
        /// The widgets and the folder model, built by `constructed`.
        pub(super) parts: OnceCell<PaneParts>,
        /// The tab, by its store, and the location whose folder style
        /// the pane shows.
        pub(super) styled: RefCell<Option<super::StyledFor>>,
        /// The previous folder's scroll position while its rows are detached.
        pub(super) hidden_scroll: std::cell::Cell<Option<f64>>,
        pub(super) opening_layout:
            std::cell::Cell<Option<(super::FolderView, crate::folder_view::grid::IconSize)>>,
        pub(super) zoom: RefCell<Option<super::zoom::Zoom>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FolderPane {
        const NAME: &'static str = "OxFolderPane";
        type Type = super::FolderPane;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_layout_manager_type::<gtk::BinLayout>();
        }
    }

    impl ObjectImpl for FolderPane {
        fn constructed(&self) {
            self.parent_constructed();
            // The pane takes all the room beside the details pane, as its
            // pages do.
            let pane = self.obj();
            pane.set_hexpand(true);
            pane.set_vexpand(true);
            pane.build_parts();
        }

        fn dispose(&self) {
            // The overlay is the pane's one child.
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for FolderPane {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            if let Some(child) = self.obj().first_child() {
                if let Some(zoom) = self.zoom.borrow().as_ref() {
                    zoom.snapshot(&self.obj(), &child, snapshot);
                } else {
                    self.obj().snapshot_child(&child, snapshot);
                }
            }
        }
    }
}

glib::wrapper! {
    /// The folder pane, with the shared folder model of its window.
    pub(crate) struct FolderPane(ObjectSubclass<imp::FolderPane>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

/// The CSS class of the pane's overlay while the keyboard is on its empty
/// list (`folder-views.css`).
const KEYBOARD_ON_EMPTY_LIST: &str = "keyboard-on-empty-list";

/// The tab, by its list store, and the location a pane's style was shown
/// for.
#[derive(Debug, Clone)]
pub(crate) struct StyledFor {
    store: glib::WeakRef<crate::folder_view::file_store::FileStore>,
    uri: String,
}

impl FolderPane {
    /// Creates a new `FolderPane` for the window's LRU tab pane pool.
    pub(crate) fn new() -> Self {
        glib::Object::new()
    }

    /// Notes that the pane shows the folder style of `uri` for the tab
    /// whose items are `store`.
    pub(crate) fn set_styled_for(&self, store: &crate::folder_view::file_store::FileStore, uri: &str) {
        self.stop_zoom_animation();
        self.imp().styled.replace(Some(StyledFor {
            store: store.downgrade(),
            uri: uri.to_owned(),
        }));
    }

    /// Notes that the pane shows the folder style `from` shows, for the
    /// same tab, as it does once that pane's style is copied to it.
    pub(crate) fn copy_styled_for(&self, from: &Self) {
        self.stop_zoom_animation();
        let styled = from.imp().styled.borrow().clone();
        self.imp().styled.replace(styled);
    }

    /// Whether the pane shows the folder style of `uri` for the tab whose
    /// items are `store`. A tab moved to another folder keeps its store,
    /// so the location counts too.
    pub(crate) fn is_styled_for(&self, store: &crate::folder_view::file_store::FileStore, uri: &str) -> bool {
        self.imp().styled.borrow().as_ref().is_some_and(|styled| {
            styled.store.upgrade().is_some_and(|shown| shown == *store)
                && ox_core::location::same_location(&styled.uri, uri)
        })
    }

    /// Builds the pages, empty and in the details view.
    fn build_parts(&self) {
        let parts = PaneParts::new();
        let overlay = gtk::Overlay::builder()
            .child(&parts.stack)
            .css_classes(["folder-pane-overlay"])
            .build();
        overlay.add_overlay(&parts.empty_note);
        overlay.connect_get_child_position(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            #[upgrade_or]
            None,
            move |overlay, child| pane.empty_note_place(overlay, child)
        ));
        overlay.add_overlay(&parts.drag_hint);
        overlay.add_overlay(&parts.rubber_band);
        overlay.set_parent(self);
        self.imp()
            .parts
            .set(parts)
            .expect("constructed runs once per object");
        self.show_view(FolderView::Details);
    }

    fn parts(&self) -> &PaneParts {
        self.imp().parts.get().expect("constructed builds the parts")
    }

    /// The active tab's filtered, sorted and selectable items.
    pub(super) fn model(&self) -> &FolderModel {
        &self.parts().model
    }

    /// The details view.
    pub(super) fn details(&self) -> &DetailsView {
        &self.parts().details
    }

    /// The icon view.
    pub(super) fn icon_view(&self) -> &IconView {
        &self.parts().icon_view
    }

    /// Maps cell widgets to their rows.
    pub(super) fn owners(&self) -> &CellOwners {
        &self.parts().owners
    }

    /// The landing page's contents, which the window draws.
    pub(super) fn landing(&self) -> &gtk::Box {
        &self.parts().landing
    }

    /// Shows `page`.
    pub(super) fn show_page(&self, page: PanePage) {
        if self.page() == Some(page) {
            return;
        }
        self.stop_zoom_animation();
        // Keyboard focus follows the page shown, never staying on a page that
        // is hidden: GTK would hand it to whatever control comes next in the
        // focus chain, such as the Details pane's close button.
        let had_focus = self.has_keyboard_focus();
        self.parts().stack.set_visible_child_name(page.name());
        if had_focus {
            self.focus_view();
        }
    }

    /// The page shown now.
    pub(super) fn page(&self) -> Option<PanePage> {
        let name = self.parts().stack.visible_child_name()?;
        PanePage::ALL
            .into_iter()
            .find(|page| page.name() == name.as_str())
    }

    /// Shows or hides "This folder is empty." near the top of the list.
    /// While it shows, the list is described by it for screen readers;
    /// the list's own description stays as it is.
    pub(super) fn show_empty_note(&self, show: bool) {
        self.show_note(show, parts::EMPTY_NOTE);
    }

    /// Says "Working on it..." near the top of the list, where Windows
    /// Explorer says it while it opens a location, with the list's rows
    /// hidden when `hides_rows`: they are the previous folder's.
    pub(super) fn show_working_note(&self, hides_rows: bool) {
        self.hide_rows(hides_rows);
        self.show_note(true, parts::WORKING_NOTE);
    }

    /// While a location is being checked, keep the view and its headers
    /// visible with an empty model. The previous folder keeps its own
    /// selection and can be restored if opening is cancelled.
    pub(super) fn hide_rows(&self, hide: bool) {
        if self.shows_rows() != hide {
            return;
        }
        let scroll = self.scroll_position();
        self.imp().hidden_scroll.set(hide.then_some(scroll));
        let had_focus = self.view_has_focus();
        self.stop_zoom_animation();
        self.bind_view(self.view());
        if !hide {
            self.restore_scroll_position(scroll);
        }
        if had_focus {
            self.focus_view();
        }
    }

    pub(super) fn shows_rows(&self) -> bool {
        self.imp().hidden_scroll.get().is_none()
    }

    /// Preview a choice for a destination without changing the current
    /// folder's layout. Keep the icon size even when the old view is Details.
    pub(super) fn show_opening_layout(&self, view: Option<FolderView>) {
        let saved = &self.imp().opening_layout;
        if let Some(view) = view {
            if saved.get().is_none() {
                saved.set(Some((self.view(), self.icon_view().icon_size())));
            }
            if self.view() != view {
                self.show_view(view);
            }
        } else if let Some((view, size)) = saved.take() {
            self.icon_view().set_icon_size(size);
            self.show_view(view);
        }
    }

    /// Shows or hides the note near the top of the list, saying `text`.
    fn show_note(&self, show: bool, text: &'static str) {
        let note = &self.parts().empty_note;
        note.set_label(ox_core::i18n::gettext_static(text));
        // The row with keyboard focus goes with the last item: the list
        // keeps the keyboard, on its rows' area.
        if show && !note.is_visible() && self.view_has_focus() {
            self.focus_empty_list();
        }
        note.set_visible(show);
        self.show_keyboard_on_empty_list();
        let lists: [gtk::Widget; 2] = [
            self.details().column_view().clone().upcast(),
            self.icon_view().grid().clone().upcast(),
        ];
        for list in lists {
            if show {
                list.update_relation(&[gtk::accessible::Relation::DescribedBy(&[note.upcast_ref()])]);
            } else {
                list.reset_relation(gtk::AccessibleRelation::DescribedBy);
            }
        }
    }

    /// Rings "This folder is empty." while the keyboard is on the empty
    /// list, for the keyboard only, as the item rings are: the list has no
    /// item to ring and draws no ring around itself (ACC-009, ACC-016).
    pub(super) fn show_keyboard_on_empty_list(&self) {
        let window = self.root().and_then(|root| root.downcast::<gtk::Window>().ok());
        let keyboard = window.as_ref().is_some_and(GtkWindowExt::gets_focus_visible);
        let focus = window.as_ref().and_then(GtkWindowExt::focus);
        let view = self.view_widget();
        // On the list itself, or anywhere in it while its rows are hidden:
        // GTK keeps the keyboard on a hidden row then.
        let rows_hidden = !self.shows_rows();
        let on_list = focus.is_some_and(|focus| {
            (focus == view || focus.is_ancestor(&view))
                && (rows_hidden || focus.is::<gtk::ListView>() || focus.is::<gtk::GridView>())
        });
        // The note says "This folder is empty." or, while the rows are
        // hidden, "Working on it..."; either way the list has no item to
        // ring, so the note shows where the keyboard is.
        let on_empty_list = keyboard && on_list && self.parts().empty_note.is_visible();
        if let Some(overlay) = self.parts().stack.parent() {
            if on_empty_list {
                overlay.add_css_class(KEYBOARD_ON_EMPTY_LIST);
            } else {
                overlay.remove_css_class(KEYBOARD_ON_EMPTY_LIST);
            }
        }
    }

    /// The overlay over the pane's pages, for tests.
    #[cfg(test)]
    pub(super) fn parts_overlay(&self) -> Option<gtk::Widget> {
        self.parts().stack.parent()
    }

    /// Whether "This folder is empty." shows.
    pub(super) fn shows_empty_note(&self) -> bool {
        let note = &self.parts().empty_note;
        note.is_visible() && note.label() == ox_core::i18n::gettext_static(parts::EMPTY_NOTE)
    }

    /// What the note near the top of the list says while it shows, for
    /// tests.
    #[cfg(test)]
    pub(super) fn shown_note_text(&self) -> Option<String> {
        let note = &self.parts().empty_note;
        note.is_visible().then(|| note.label().to_string())
    }

    /// Whether the list's rows are hidden, for tests.
    #[cfg(test)]
    pub(super) fn rows_hidden(&self) -> bool {
        !self.shows_rows()
    }

    /// Where the overlay puts "This folder is empty.": centred, a little
    /// under the details view's column titles, or under the top of an
    /// icon view. `None` for its other overlays.
    fn empty_note_place(&self, overlay: &gtk::Overlay, child: &gtk::Widget) -> Option<gtk::gdk::Rectangle> {
        /// Pixels between the titles, or the top, and the note.
        const GAP: f32 = 12.0;
        /// Pixels the note keeps from the pane's sides.
        const SIDE: i32 = 12;
        if child != self.parts().empty_note.upcast_ref::<gtk::Widget>() {
            return None;
        }
        let (_, natural) = child.preferred_size();
        let width = natural.width().min((overlay.width() - 2 * SIDE).max(1));
        let (_, height, _, _) = child.measure(gtk::Orientation::Vertical, width);
        let top = match self.view() {
            FolderView::Details => {
                let titles = self
                    .details()
                    .column_view()
                    .first_child()
                    .filter(|titles| titles.css_name() == "header");
                titles
                    .and_then(|titles| titles.compute_bounds(overlay))
                    .map_or(0.0, |bounds| bounds.y() + bounds.height())
            }
            _ => self
                .icon_view()
                .grid()
                .compute_bounds(overlay)
                .map_or(0.0, |bounds| bounds.y()),
        };
        #[expect(clippy::cast_possible_truncation, reason = "pane coordinates are small")]
        let y = (top + GAP).round() as i32;
        Some(gtk::gdk::Rectangle::new(
            (overlay.width() - width) / 2,
            y,
            width,
            height,
        ))
    }

    /// True while the pane shows "This location is unavailable", also
    /// while the location is listed again from it.
    pub(super) fn shows_unavailable_page(&self) -> bool {
        self.page() == Some(PanePage::Empty) && self.parts().empty.is_unavailable()
    }

    /// Shows the empty page in `state`.
    pub(super) fn show_empty(&self, state: &EmptyState) {
        // Try again may have the keyboard, and the new state hides it, as
        // when trying again finds the folder empty: the keyboard then
        // goes to the page, never staying on a hidden button.
        let had_focus = self.has_keyboard_focus();
        self.parts().empty.show(state);
        self.show_page(PanePage::Empty);
        if had_focus {
            let focus = self.parts().stack.root().and_then(|root| root.focus());
            if !focus.is_some_and(|focus| focus.is_drawable()) {
                self.focus_view();
            }
        }
    }

    /// Shows `hint` over the pane, saying what a drag would do there, or
    /// hides the note.
    pub(super) fn show_drag_hint(&self, hint: Option<&str>) {
        let label = &self.parts().drag_hint;
        label.set_label(hint.unwrap_or_default());
        label.set_visible(hint.is_some());
    }

    /// Draws a rubber band over `view` at `rect`, in the view's
    /// coordinates and clipped to it, or hides it with `None`.
    #[expect(
        clippy::cast_precision_loss,
        reason = "widget sizes are far below 2^23 pixels"
    )]
    pub(super) fn show_rubber_band(&self, view: &gtk::Widget, rect: Option<&gtk::graphene::Rect>) {
        let band = &self.parts().rubber_band;
        let origin = view.compute_point(self, &gtk::graphene::Point::zero());
        let (Some(rect), Some(origin)) = (rect, origin) else {
            band.set_visible(false);
            return;
        };
        let shown = gtk::graphene::Rect::new(0.0, 0.0, view.width() as f32, view.height() as f32);
        let Some(clipped) = rect.intersection(&shown) else {
            band.set_visible(false);
            return;
        };
        // Whole pixels, as GTK lays widgets out.
        #[expect(clippy::cast_possible_truncation, reason = "pixel coordinates")]
        let pixel = |value: f32| value.round() as i32;
        band.set_margin_start(pixel(origin.x() + clipped.x()));
        band.set_margin_top(pixel(origin.y() + clipped.y()));
        band.set_size_request(pixel(clipped.width()).max(1), pixel(clipped.height()).max(1));
        band.set_visible(true);
    }

    /// Whether a rubber band is drawn now.
    pub(super) fn rubber_band_shown(&self) -> bool {
        self.parts().rubber_band.is_visible()
    }

    /// The drawn rubber band's width and height, for tests.
    #[cfg(test)]
    pub(super) fn rubber_band_size(&self) -> (i32, i32) {
        self.parts().rubber_band.size_request()
    }

    /// The note over the pane while a drag shows one, for tests.
    #[cfg(test)]
    pub(super) fn drag_hint(&self) -> Option<String> {
        let label = &self.parts().drag_hint;
        label.is_visible().then(|| label.label().to_string())
    }

    /// The empty, loading and error page, for tests.
    #[cfg(test)]
    pub(super) fn empty_page(&self) -> &super::empty_page::EmptyPage {
        &self.parts().empty
    }

    /// The view that lists items now.
    pub(super) fn view(&self) -> FolderView {
        let shown = self.parts().views.visible_child_name();
        if shown.as_deref() == Some(FolderView::Details.stack_name()) {
            return FolderView::Details;
        }
        FolderView::of_grid_layout(self.icon_view().layout())
    }

    /// Switches views. Only the visible view holds the selection model.
    pub(super) fn show_view(&self, view: FolderView) {
        // The view that had the keyboard is hidden by the switch: GTK would
        // hand the keyboard to whatever control comes next in the focus chain.
        // It goes to the view that replaces it, which the window may start at
        // the top. Only the listing page shows the views, so a switch made
        // while the empty page (Try again) or a landing page has the keyboard
        // changes nothing.
        let previous = self.view();
        if previous != view {
            self.stop_zoom_animation();
        }
        let switching_the_listing = self.page() == Some(PanePage::Listing) && self.view_has_focus();
        self.bind_view(view);
        if previous != view && switching_the_listing {
            self.focus_view();
        }
    }

    fn bind_view(&self, view: FolderView) {
        let parts = self.parts();
        let selection = self.shows_rows().then(|| parts.model.selection());
        match view.grid_layout() {
            None => {
                parts.icon_view.set_model(None);
                parts.details.set_model(selection);
            }
            Some(layout) => {
                parts.icon_view.set_layout(layout);
                parts.details.set_model(None);
                parts.icon_view.set_model(selection);
                parts.icon_view.fit_lines();
            }
        }
        parts.views.set_visible_child_name(view.stack_name());
    }

    /// The visible view's scroll adjustment: the compact list scrolls
    /// sideways, the others down.
    fn visible_vadjustment(&self) -> gtk::Adjustment {
        match self.view() {
            FolderView::Details => self.details().vadjustment(),
            _ => self.icon_view().scroll_adjustment(),
        }
    }

    /// The visible view's vertical scroll position.
    pub(super) fn scroll_position(&self) -> f64 {
        self.imp()
            .hidden_scroll
            .get()
            .unwrap_or_else(|| self.visible_vadjustment().value())
    }

    /// Scrolls the visible view to `position` once the view has measured
    /// its new items; set straight after a model change, the position
    /// would be clamped to the old, shorter list.
    ///
    /// In a grouped list (VIEW-022) GTK lays the rows out again a moment
    /// later, with the group headers, and would move the view to wherever
    /// its scroll anchor went; so the position is set once more at that
    /// first relayout, if it comes within [`RELAYOUT_WINDOW`]. Later
    /// relayouts and the user's own scrolling are left alone.
    pub(super) fn restore_scroll_position(&self, position: f64) {
        if !self.shows_rows() {
            self.imp().hidden_scroll.set(Some(position));
            return;
        }
        self.parts().top_keeper.let_go();
        let adjustment = self.visible_vadjustment();
        adjustment.set_value(position);
        let again = adjustment.clone();
        glib::idle_add_local_once(move || again.set_value(position));
        let handler: Rc<Cell<Option<glib::SignalHandlerId>>> = Rc::default();
        let first = Rc::clone(&handler);
        let relayout = adjustment.connect_changed(move |adjustment| {
            adjustment.set_value(position);
            if let Some(id) = first.take() {
                adjustment.disconnect(id);
            }
        });
        handler.set(Some(relayout));
        glib::timeout_add_local_once(RELAYOUT_WINDOW, move || {
            if let Some(id) = handler.take() {
                adjustment.disconnect(id);
            }
        });
    }

    /// Scrolls to the first item without moving focus or selecting it.
    /// The item request replaces any pending reveal; an adjustment alone
    /// can be overwritten when GTK next lays out the list.
    pub(super) fn scroll_to_start(&self) {
        self.visible_vadjustment().set_value(0.0);
        if self.model().n_items() > 0 {
            self.scroll_to(0, gtk::ListScrollFlags::NONE, None);
        }
    }

    /// The visible view, as a widget.
    pub(super) fn view_widget(&self) -> gtk::Widget {
        match self.view() {
            FolderView::Details => self.details().column_view().clone().upcast(),
            _ => self.icon_view().grid().clone().upcast(),
        }
    }

    /// The widget that takes the folder's right-click menu, keys and
    /// drops now: the visible view, or the empty page's whole area while
    /// it shows ("This folder is empty"), as an empty folder in Windows
    /// Explorer takes them too.
    pub(super) fn input_widget(&self) -> gtk::Widget {
        if self.page() == Some(PanePage::Empty) {
            self.empty_area()
        } else {
            self.view_widget()
        }
    }

    /// The empty page's whole area.
    pub(super) fn empty_area(&self) -> gtk::Widget {
        self.parts().empty_area.clone().upcast()
    }

    /// Whether the pane shows a folder's list, empty or not, rather than
    /// the empty page or a landing page: one stop for Tab, whose arrows
    /// move among the items.
    pub(super) fn lists_items(&self) -> bool {
        self.page() == Some(PanePage::Listing)
    }

    /// True while keyboard focus is inside the visible view, or on the
    /// empty page while it shows.
    pub(super) fn view_has_focus(&self) -> bool {
        let view = self.input_widget();
        view.has_focus() || view.focus_child().is_some()
    }

    /// True while the keyboard is somewhere in the pane: on its list, on
    /// the empty page or on the landing page that shows. A row the listing
    /// just dropped keeps the window's focus while out of the pane, so the
    /// view's own focus chain counts too.
    pub(super) fn has_keyboard_focus(&self) -> bool {
        self.view_has_focus()
            || self
                .root()
                .and_then(|root| root.downcast::<gtk::Window>().ok())
                .and_then(|window| GtkWindowExt::focus(&window))
                .is_some_and(|focus| focus.is_ancestor(self))
    }

    /// The position of the item with keyboard focus in the visible view:
    /// the one it had last, when focus is elsewhere in the window.
    pub(super) fn focused_position(&self) -> Option<u32> {
        let view = self.view_widget();
        let focused = std::iter::successors(view.focus_child(), WidgetExt::focus_child).last()?;
        self.owners().position_holding(&view, focused)
    }

    /// Gives the item at `uri` keyboard focus once the view has laid out
    /// its items and scrolled to where [`Self::restore_scroll_position`]
    /// put it, if the item is still shown then.
    pub(super) fn focus_item_later(&self, uri: String) {
        glib::idle_add_local_once(glib::clone!(
            #[weak(rename_to = pane)]
            self,
            move || {
                if let Some(position) = pane.model().position_of_uri(&uri) {
                    pane.reveal(position);
                }
            }
        ));
    }

    /// Moves keyboard focus into the page shown: the list, the empty page's
    /// whole area, or the first card of a landing page. A page with nothing
    /// to focus leaves the keyboard nowhere, rather than on a widget GTK
    /// would hand it to when the page is replaced.
    pub(super) fn focus_view(&self) {
        match self.page() {
            Some(PanePage::Empty) => {
                self.parts().empty_area.grab_focus();
            }
            Some(PanePage::Landing) => {
                // The Settings tab's page is empty, as Settings covers the
                // pane: the keyboard stays in the pane, for Settings to take
                // back what it had once it shows.
                let landing = &self.parts().landing;
                if super::home_page::focus_first(landing) {
                    return;
                }
                let focused = landing.child_focus(gtk::DirectionType::TabForward);
                if !focused && landing.first_child().is_some() {
                    self.release_keyboard();
                }
            }
            _ if !self.shows_rows() || self.model().n_items() == 0 => self.focus_empty_list(),
            _ => {
                self.view_widget().grab_focus();
                self.keep_focus_off_headings();
                // Again once GTK has finished: a click on blank space
                // hands the keyboard to the list's first row after this.
                glib::idle_add_local_once(glib::clone!(
                    #[weak(rename_to = pane)]
                    self,
                    move || pane.keep_focus_off_headings()
                ));
            }
        }
    }

    /// Makes sure the item with the list's keyboard focus shows, for the
    /// keyboard entering the list (Esc in the address bar, Tab): when the
    /// keyboard rests on the list itself, it goes to the first selected
    /// item, scrolled into view, else the first item shown; when it is on
    /// an item scrolled out of view, that item is scrolled into view. GTK's
    /// icon view takes the keyboard on itself until an item had it, and
    /// draws nothing there, and a ring out of view shows nothing either;
    /// Windows draws the focus on an item when the keyboard enters a list
    /// (ACC-016).
    pub(super) fn focus_an_item(&self) {
        if !self.lists_items() || self.model().n_items() == 0 || !self.shows_rows() {
            return;
        }
        if !self.view_has_focus() {
            return;
        }
        let shown = self.positions_shown();
        match (self.focused_position(), self.model().first_selected()) {
            (Some(focused), _) if shown.contains(&focused) => {}
            (Some(focused), _) => self.reveal(focused),
            (None, Some(selected)) if shown.contains(&selected) => self.focus_item(selected),
            (None, Some(selected)) => self.reveal(selected),
            (None, None) => match shown.iter().min() {
                Some(first_shown) => self.focus_item(*first_shown),
                None => self.reveal(0),
            },
        }
    }

    /// The positions of the items whose rows or tiles show in the list's
    /// visible part, at least half of each.
    pub(super) fn positions_shown(&self) -> Vec<u32> {
        let view = self.view_widget();
        let Some(scroller) = view.ancestor(gtk::ScrolledWindow::static_type()) else {
            return Vec::new();
        };
        #[expect(clippy::cast_precision_loss, reason = "pane heights are small")]
        let height = scroller.height() as f32;
        // The details view lays its rows out in a list inside it; the icon
        // views lay their tiles out themselves.
        let lists = std::iter::once(view.clone())
            .chain(std::iter::successors(view.first_child(), WidgetExt::next_sibling))
            .filter(|list| list.is::<gtk::ListBase>() || list.is::<gtk::ListView>());
        lists
            .flat_map(|list| std::iter::successors(list.first_child(), WidgetExt::next_sibling))
            .filter(|item| item.is_mapped() && item.is_child_visible())
            .filter(|item| {
                item.compute_bounds(&scroller).is_some_and(|bounds| {
                    let middle = bounds.y() + bounds.height() / 2.0;
                    (0.0..height).contains(&middle)
                })
            })
            .filter_map(|item| self.owners().position_holding(&view, item))
            .collect()
    }

    /// Lets the window hold no keyboard focus, for a page that has nothing
    /// to focus.
    fn release_keyboard(&self) {
        let window = self.root().and_then(|root| root.downcast::<gtk::Window>().ok());
        if let Some(window) = window {
            GtkWindowExt::set_focus(&window, None::<&gtk::Widget>);
        }
    }

    /// Gives an empty list keyboard focus on its rows' area. The details
    /// view would hand it to its first column title, whose Space and Enter
    /// sort the folder instead of acting on it.
    fn focus_empty_list(&self) {
        let view = self.view_widget();
        let rows = std::iter::successors(view.first_child(), WidgetExt::next_sibling)
            .find(ObjectExt::is::<gtk::ListView>)
            .unwrap_or(view);
        rows.grab_focus();
    }

    /// The grouped model the visible view lists, while it heads the
    /// folder's groups: Details, Tiles or Content of a grouped folder.
    pub(super) fn grouped(&self) -> Option<GroupedSelection> {
        match self.view() {
            FolderView::Details => self.details().grouped(),
            _ => self.icon_view().grouped(),
        }
    }

    /// Moves the keyboard from a group heading to an item when the list
    /// takes it: GTK starts at the list's first row, which is a heading
    /// in a grouped view, and the heading's outline would show while an
    /// item is selected. As in Windows 11, the keyboard starts on the first
    /// selected item shown, else the first item shown; a heading takes it
    /// only from a click or an arrow.
    fn keep_focus_off_headings(&self) {
        let Some(layout) = self.grouped().and_then(|grouped| grouped.layout()) else {
            return;
        };
        let on_item = self
            .root()
            .and_then(|root| root.focus())
            .and_then(|focus| self.owners().position_of(&focus))
            .is_some();
        if on_item {
            return;
        }
        let selected = self
            .model()
            .selected_positions()
            .into_iter()
            .find(|position| layout.shows(*position));
        if let Some(position) = selected.or_else(|| layout.end_item(false)) {
            self.focus_item(position);
        }
    }

    /// Scrolls to `position` and gives it keyboard focus.
    pub(super) fn reveal(&self, position: u32) {
        self.scroll_to(position, gtk::ListScrollFlags::FOCUS, None);
    }

    /// Gives `position` keyboard focus without scrolling the view.
    pub(super) fn focus_item(&self, position: u32) {
        let stay = gtk::ScrollInfo::new();
        stay.set_enable_horizontal(false);
        stay.set_enable_vertical(false);
        self.scroll_to(position, gtk::ListScrollFlags::FOCUS, Some(stay));
    }

    /// Selects only `position`, makes it the anchor Shift extends a range
    /// from, scrolls to it and gives it keyboard focus, as a click on it
    /// does.
    pub(super) fn select_and_reveal(&self, position: u32) {
        self.scroll_to(
            position,
            gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT,
            None,
        );
    }

    /// Moves to `position` with `flags`, scrolling as `scroll` allows.
    fn scroll_to(&self, position: u32, flags: gtk::ListScrollFlags, scroll: Option<gtk::ScrollInfo>) {
        if scroll.is_none() {
            // Scrolling to an item wins over a list kept at its top.
            self.parts().top_keeper.let_go();
        }
        match self.view() {
            FolderView::Details => self.details().scroll_to(position, flags, scroll),
            _ => {
                self.icon_view().scroll_to(position, flags, scroll);
            }
        }
    }

    /// Draws the icon view's cells for text of `size`.
    pub(super) fn set_text_size(&self, size: TextSize) {
        self.icon_view().set_text_size(size);
    }
}
