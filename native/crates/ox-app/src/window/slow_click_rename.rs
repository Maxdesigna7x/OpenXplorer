// SPDX-License-Identifier: AGPL-3.0-only
//! A slow second click on the name of the only selected item renames it
//! in place (OPS-011).
//!
//! As in Windows File Explorer and Dolphin's "two-clicks renaming": a
//! plain click on the name of the item that is already the only one
//! selected starts the rename once a double-click interval has passed
//! with no second click. A double-click, a drag, a click elsewhere, any
//! key but a modifier alone, any command (Delete, Ctrl+D, a refresh, a
//! navigation), the selection
//! changing, the clicked item going and the window losing focus cancel
//! it, and so does another tab or pane becoming active; nothing starts
//! while renaming is not allowed there. The rename is for the item
//! clicked, in the pane clicked: it never starts on another item that
//! comes to stand at its position, nor in the other pane of a split tab.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib};

use super::file_ops::FileCommand;
use super::session::{PaneSide, TabId};
use super::BrowserWindow;
use crate::folder_view::cells::FileCell;

/// GTK's double-click time when the settings do not say (`GtkSettings`).
const DEFAULT_DOUBLE_CLICK: u32 = 400;

/// The rename a slow second click has scheduled, if any, and when the
/// last press was.
#[derive(Debug, Default)]
pub(super) struct SlowClickRename {
    pending: RefCell<Option<PendingRename>>,
    /// The list's own click handling can reset GTK's click count, so a
    /// double-click is also told by the time since the press before.
    last_press: Cell<Option<Instant>>,
}

/// A rename a slow second click scheduled.
#[derive(Debug)]
struct PendingRename {
    timer: glib::SourceId,
    /// What was clicked: the item's URI, in the pane on `side` of the
    /// tab `tab`.
    uri: String,
    tab: Option<TabId>,
    side: PaneSide,
}

/// What a primary press on the folder view lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NamePress {
    /// The item's position, when the press is on an item's name text.
    pub(super) on_name_of: Option<u32>,
    /// The press's click count: 2 for the second press of a double-click.
    pub(super) clicks: i32,
    /// The modifiers held.
    pub(super) modifiers: gdk::ModifierType,
}

/// Whether `press` asks for a rename of the item at its position, when
/// `selected` are the positions selected before the press.
fn asks_for_rename(press: NamePress, selected: &[u32]) -> Option<u32> {
    let position = press.on_name_of?;
    let held = gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK;
    let plain = !press.modifiers.intersects(held);
    (press.clicks == 1 && plain && selected == [position]).then_some(position)
}

/// Whether `key` is a modifier, which pressed alone does nothing.
fn is_modifier(key: gdk::Key) -> bool {
    matches!(
        key,
        gdk::Key::Shift_L
            | gdk::Key::Shift_R
            | gdk::Key::Control_L
            | gdk::Key::Control_R
            | gdk::Key::Alt_L
            | gdk::Key::Alt_R
            | gdk::Key::Meta_L
            | gdk::Key::Meta_R
            | gdk::Key::Super_L
            | gdk::Key::Super_R
            | gdk::Key::Hyper_L
            | gdk::Key::Hyper_R
            | gdk::Key::ISO_Level3_Shift
            | gdk::Key::ISO_Level5_Shift
            | gdk::Key::Caps_Lock
            | gdk::Key::Num_Lock
            | gdk::Key::Shift_Lock
    )
}

/// The desktop's double-click interval.
fn double_click_interval() -> Duration {
    let millis = gtk::Settings::default()
        .map(|settings| settings.gtk_double_click_time())
        .and_then(|time| u32::try_from(time).ok())
        .unwrap_or(DEFAULT_DOUBLE_CLICK);
    Duration::from_millis(u64::from(millis))
}

impl BrowserWindow {
    /// Cancels a scheduled rename when the window loses focus, when a key
    /// other than a modifier is pressed, when a window command runs, and
    /// when the clicked item stops being the only one selected or goes.
    pub(super) fn install_slow_click_rename(&self) {
        self.connect_is_active_notify(|window| {
            if !window.is_active() {
                window.cancel_slow_click_rename();
            }
        });
        // Before any widget acts on the key, whatever it then does with
        // it: commands, Space for the preview, type-to-select.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |keys, key, _, _| {
                let modifier_alone = is_modifier(key)
                    || keys
                        .current_event()
                        .and_then(|event| event.downcast::<gdk::KeyEvent>().ok())
                        .is_some_and(|event| event.is_modifier());
                if !modifier_alone {
                    window.cancel_slow_click_rename();
                }
                glib::Propagation::Proceed
            }
        ));
        self.add_controller(keys);
        for name in self.list_actions() {
            let Some(action) = self.lookup_action(&name).and_downcast::<gio::SimpleAction>() else {
                continue;
            };
            // A handler on a stateful action's activate replaces its
            // default change of state; those commands (view, sorting)
            // keep the clicked item, which the checks below follow.
            if action.state().is_some() {
                continue;
            }
            action.connect_activate(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_, _| window.cancel_slow_click_rename()
            ));
        }
        for pane in self.folder_panes() {
            self.follow_slow_click_rename_of(pane);
        }
    }

    /// Cancels a scheduled slow-click rename when `pane`'s selection or items
    /// change.
    pub(super) fn follow_slow_click_rename_of(&self, pane: &super::folder_pane::FolderPane) {
        let selection = pane.model().selection().clone();
        selection.connect_selection_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _, _| window.drop_stale_slow_click_rename()
        ));
        selection.connect_items_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _, _, _| window.drop_stale_slow_click_rename()
        ));
    }

    /// Watches primary presses on `view` for a slow second click on a
    /// name.
    pub(super) fn attach_slow_click_rename(&self, view: &gtk::Widget) {
        let press = gtk::GestureClick::new();
        press.set_button(gdk::BUTTON_PRIMARY);
        // Before the list selects what the press lands on.
        press.set_propagation_phase(gtk::PropagationPhase::Capture);
        press.connect_pressed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            view,
            move |press, clicks, x, y| {
                let name_press = NamePress {
                    on_name_of: window.name_text_at(&view, x, y),
                    clicks,
                    modifiers: press.current_event_state(),
                };
                window.name_pressed(name_press);
            }
        ));
        view.add_controller(press);
    }

    /// The position of the item whose name text is at (`x`, `y`) in
    /// `view`, if a name is there.
    fn name_text_at(&self, view: &gtk::Widget, x: f64, y: f64) -> Option<u32> {
        let picked = view.pick(x, y, gtk::PickFlags::DEFAULT)?;
        let cell = picked
            .ancestor(FileCell::static_type())
            .and_downcast::<FileCell>()?;
        #[expect(clippy::cast_possible_truncation, reason = "pointer positions are small")]
        let in_view = gtk::graphene::Point::new(x as f32, y as f32);
        let point = view.compute_point(&cell, &in_view)?;
        if !cell.name_text_contains(point) {
            return None;
        }
        self.folder_pane().owners().position_holding(view, picked)
    }

    /// A primary press on the folder view: cancels the rename scheduled
    /// before, and schedules one when `press` is a slow second click on
    /// the name of the only selected item.
    pub(super) fn name_pressed(&self, press: NamePress) {
        self.cancel_slow_click_rename();
        let now = Instant::now();
        let earlier = self.imp().slow_click_rename.last_press.replace(Some(now));
        if earlier.is_some_and(|earlier| now.duration_since(earlier) < double_click_interval()) {
            return;
        }
        let model = self.folder_pane().model();
        let selected = model.selected_positions();
        let Some(position) = asks_for_rename(press, &selected) else {
            return;
        };
        let Some(item) = model.item(position) else {
            return;
        };
        if !self.allows(FileCommand::Rename) || self.are_item_clicks_paused() {
            return;
        }
        let uri = item.entry().uri.clone();
        let rename = glib::timeout_add_local_once(
            double_click_interval(),
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || {
                    let Some(pending) = window.imp().slow_click_rename.pending.take() else {
                        return;
                    };
                    // Losing focus, a command, another pane and a changed
                    // selection cancelled it already; this checks once
                    // more, as the rename is for the clicked item alone.
                    let wanted = window.is_still_clicked(&pending)
                        && window.allows(FileCommand::Rename)
                        && !window.are_item_clicks_paused();
                    if wanted {
                        glib::spawn_future_local(async move { window.rename_selection().await });
                    }
                }
            ),
        );
        let pending = PendingRename {
            timer: rename,
            uri,
            tab: self.imp().session.borrow().active_id(),
            side: self.active_side(),
        };
        self.imp().slow_click_rename.pending.replace(Some(pending));
    }

    /// Whether the pane clicked for `pending` is still the active one,
    /// with the item clicked the only one selected.
    fn is_still_clicked(&self, pending: &PendingRename) -> bool {
        // A selection change can come while the session is changing; the
        // pane is then not known to be the one clicked.
        let tab = self.imp().session.try_borrow().map(|session| session.active_id());
        tab.is_ok_and(|tab| tab == pending.tab)
            && self.active_side() == pending.side
            && self.is_only_selected(&pending.uri)
    }

    /// Whether the item at `uri` is the only one selected in the active
    /// folder view.
    fn is_only_selected(&self, uri: &str) -> bool {
        // The count first: a selection of thousands is not listed on
        // every change.
        let model = self.folder_pane().model();
        model.selection().selection().size() == 1 && model.selected_uris() == [uri]
    }

    /// Drops the scheduled rename once its item is no longer the only
    /// one selected, or no longer listed, or its pane is no longer active.
    fn drop_stale_slow_click_rename(&self) {
        let stale = self
            .imp()
            .slow_click_rename
            .pending
            .borrow()
            .as_ref()
            .is_some_and(|pending| !self.is_still_clicked(pending));
        if stale {
            self.cancel_slow_click_rename();
        }
    }

    /// Drops the rename a slow second click scheduled, if any.
    pub(super) fn cancel_slow_click_rename(&self) {
        if let Some(pending) = self.imp().slow_click_rename.pending.take() {
            pending.timer.remove();
        }
    }
}
