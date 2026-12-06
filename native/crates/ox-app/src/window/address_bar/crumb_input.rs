// SPDX-License-Identifier: AGPL-3.0-only
//! Clipboard shortcuts and modified mouse clicks in breadcrumb mode.

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib};

use super::super::window_action::WindowAction;
use super::AddressBar;

impl AddressBar {
    /// Breadcrumbs copy the current path and paste into the editor. Once
    /// it has focus, GTK handles the normal text clipboard bindings.
    pub(super) fn add_crumb_clipboard_shortcuts(&self) {
        let shortcuts = gtk::ShortcutController::new();
        for (keys, copy) in [
            ("<Primary>c|<Primary>Insert", true),
            ("<Primary>v|<Shift>Insert", false),
        ] {
            let trigger = gtk::ShortcutTrigger::parse_string(keys);
            let run = gtk::CallbackAction::new(move |widget, _| {
                let Some(bar) = widget.downcast_ref::<AddressBar>() else {
                    return glib::Propagation::Proceed;
                };
                if bar.mode() != super::AddressMode::Crumbs {
                    return glib::Propagation::Proceed;
                }
                if copy {
                    WindowAction::CopyAddress.activate_from(bar, None);
                } else {
                    WindowAction::Location.activate_from(bar, None);
                    if let Some(editor) = bar.imp().entry.delegate().and_downcast::<gtk::Text>() {
                        let _ = WidgetExt::activate_action(&editor, "clipboard.paste", None);
                    }
                }
                glib::Propagation::Stop
            });
            shortcuts.add_shortcut(gtk::Shortcut::new(trigger, Some(run)));
        }
        self.add_controller(shortcuts);
    }
}

/// Where a click with `modifiers` opens a crumb, as in Dolphin: Ctrl in a
/// background tab, Ctrl+Shift in a tab in front, Shift in a new window;
/// `None` for a plain click, which navigates the tab.
fn modified_click_action(modifiers: gdk::ModifierType) -> Option<WindowAction> {
    let control = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
    let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
    match (control, shift) {
        (true, false) => Some(WindowAction::OpenTabBackground),
        (true, true) => Some(WindowAction::OpenTab),
        (false, true) => Some(WindowAction::OpenWindow),
        (false, false) => None,
    }
}

/// Opens `uri` in a tab or a window on a Ctrl+click or a Shift+click on
/// `button` (NAV-019), before the button takes the click as its own.
pub(super) fn open_elsewhere_on_modified_click(button: &gtk::Button, uri: &str) {
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let uri = uri.to_owned();
    click.connect_pressed(move |gesture, _, _, _| {
        let Some(action) = modified_click_action(gesture.current_event_state()) else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if let Some(button) = gesture.widget() {
            action.activate_from(&button, Some(&uri.to_variant()));
        }
    });
    button.add_controller(click);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// parity: NAV-019
    #[test]
    fn ctrl_opens_a_crumb_in_a_tab_and_shift_in_a_window() {
        let control = gdk::ModifierType::CONTROL_MASK;
        let shift = gdk::ModifierType::SHIFT_MASK;

        let action = modified_click_action;

        assert_eq!(action(control), Some(WindowAction::OpenTabBackground));
        assert_eq!(action(control | shift), Some(WindowAction::OpenTab));
        assert_eq!(action(shift), Some(WindowAction::OpenWindow));
        assert_eq!(action(gdk::ModifierType::empty()), None);
    }
}
