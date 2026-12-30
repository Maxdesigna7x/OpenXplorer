// SPDX-License-Identifier: AGPL-3.0-only
//! Mouse gestures: middle-click to open in a tab or close a tab, and the
//! mouse's Back and Forward buttons.
//!
//! Ports `bindMiddleClick` and `bindMiddleOpen` in `v2.0.0:desktop/ui/app.js` and
//! the mouse-button history keys in `v2.0.0:desktop/winspace.py`. A middle-click
//! acts on release, only when the press started on the same widget (GTK
//! cancels the gesture when the pointer drags away), never changes the
//! selection and never launches a file. It opens a folder in a background
//! tab; with Shift held, the new tab comes to the front.

use std::cell::Cell;
use std::rc::Rc;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;

use super::session::Direction;
use super::window_action::WindowAction;

/// The mouse's Back side button (X11 button 8).
const BACK_BUTTON: u32 = 8;
/// The mouse's Forward side button (X11 button 9).
const FORWARD_BUTTON: u32 = 9;
/// What `GtkGestureSingle` takes as "listen to every button".
pub(super) const EVERY_BUTTON: u32 = 0;

/// The smallest distance a wheel notch scrolls the tabs.
const MIN_WHEEL_STEP: f64 = 40.0;

/// The way through history a mouse button goes, if it is a side button.
pub(super) fn history_direction(button: u32) -> Option<Direction> {
    match button {
        BACK_BUTTON => Some(Direction::Backward),
        FORWARD_BUTTON => Some(Direction::Forward),
        _ => None,
    }
}

/// The modifiers held during `controller`'s current event. GTK has no
/// public way to synthesise pointer events, so tests hold modifiers with
/// [`hold_modifiers_for_tests`] instead.
pub(super) fn held_modifiers(controller: &impl IsA<gtk::EventController>) -> gdk::ModifierType {
    #[cfg(test)]
    if let Some(held) = TEST_MODIFIERS.with(Cell::get) {
        return held;
    }
    controller.current_event_state()
}

#[cfg(test)]
thread_local! {
    /// The modifiers a test holds for the gestures, if any.
    static TEST_MODIFIERS: Cell<Option<gdk::ModifierType>> = const { Cell::new(None) };
}

/// Has the gestures see `held` as the modifiers held, until `None`.
#[cfg(test)]
pub(super) fn hold_modifiers_for_tests(held: Option<gdk::ModifierType>) {
    TEST_MODIFIERS.with(|modifiers| modifiers.set(held));
}

/// The action that opens a folder from a middle-click, and whether the tab
/// comes to the front: only with Shift.
pub(super) fn open_action(modifiers: gdk::ModifierType) -> WindowAction {
    if modifiers.contains(gdk::ModifierType::SHIFT_MASK) {
        WindowAction::OpenTab
    } else {
        WindowAction::OpenTabBackground
    }
}

/// A middle-button gesture that claims its press, so neither primary-paste
/// nor the title bar's middle-click action sees it, and calls `on_click`
/// with the gesture and the release position. The modifiers held are
/// `gesture.current_event_state()`. Only a release that follows its press
/// counts: one after the gesture stopped (the pointer moved away) or was
/// cancelled, or with no press, does nothing, and a press acts once.
pub(super) fn middle_click(on_click: impl Fn(&gtk::GestureClick, f64, f64) + 'static) -> gtk::GestureClick {
    let gesture = gtk::GestureClick::new();
    gesture.set_button(gdk::BUTTON_MIDDLE);
    let pressed = Rc::new(Cell::new(false));
    gesture.connect_pressed(glib::clone!(
        #[strong]
        pressed,
        move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            pressed.set(true);
        }
    ));
    gesture.connect_stopped(glib::clone!(
        #[strong]
        pressed,
        move |_| pressed.set(false)
    ));
    gesture.connect_cancel(glib::clone!(
        #[strong]
        pressed,
        move |_, _| pressed.set(false)
    ));
    gesture.connect_released(move |gesture, _, x, y| {
        if pressed.replace(false) {
            on_click(gesture, x, y);
        }
    });
    gesture
}

/// Opens `uri` in a new tab when `widget` is middle-clicked.
pub(super) fn open_folder_on_middle_click(widget: &impl IsA<gtk::Widget>, uri: &str) {
    let uri = uri.to_owned();
    let gesture = middle_click(move |gesture, _, _| {
        let Some(widget) = gesture.widget() else {
            return;
        };
        let action = open_action(gesture.current_event_state());
        action.activate_from(&widget, Some(&uri.to_variant()));
    });
    widget.add_controller(gesture);
}

/// Calls `step_history` with the button's direction when a mouse side
/// button is pressed anywhere in `window`. Other buttons pass through
/// untouched.
pub(super) fn connect_history_buttons(
    window: &impl IsA<gtk::Widget>,
    step_history: impl Fn(Direction) + 'static,
) {
    let gesture = gtk::GestureClick::new();
    // Every button reaches the handler, which denies all but the side
    // buttons, so other clicks go on to the widgets below.
    gesture.set_button(EVERY_BUTTON);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    gesture.connect_pressed(move |gesture, _, _, _| {
        let Some(direction) = history_direction(gesture.current_button()) else {
            gesture.set_state(gtk::EventSequenceState::Denied);
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        step_history(direction);
    });
    window.add_controller(gesture);
}

/// Scrolls `scroller` sideways with a plain mouse wheel, as the
/// breadcrumbs do in app.js; GTK scrolls sideways only with Shift.
pub(super) fn scroll_sideways_with_wheel(scroller: &gtk::ScrolledWindow) {
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    wheel.connect_scroll(glib::clone!(
        #[weak]
        scroller,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |wheel, _, delta_y| {
            if delta_y == 0.0
                || wheel
                    .current_event_state()
                    .contains(gdk::ModifierType::CONTROL_MASK)
            {
                return glib::Propagation::Proceed;
            }
            let adjustment = scroller.hadjustment();
            let max = (adjustment.upper() - adjustment.page_size()).max(adjustment.lower());
            if max <= adjustment.lower() {
                return glib::Propagation::Proceed;
            }
            let delta = match wheel.unit() {
                gdk::ScrollUnit::Surface => delta_y,
                _ => delta_y * adjustment.step_increment().max(MIN_WHEEL_STEP),
            };
            let next = (adjustment.value() + delta).clamp(adjustment.lower(), max);
            adjustment.set_value(next);
            glib::Propagation::Stop
        }
    ));
    scroller.add_controller(wheel);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_buttons_step_through_history() {
        assert_eq!(history_direction(BACK_BUTTON), Some(Direction::Backward));
        assert_eq!(history_direction(FORWARD_BUTTON), Some(Direction::Forward));
        assert_eq!(history_direction(gdk::BUTTON_PRIMARY), None);
        assert_eq!(history_direction(gdk::BUTTON_SECONDARY), None);
    }

    #[test]
    fn shift_brings_a_middle_clicked_tab_to_the_front() {
        assert_eq!(
            open_action(gdk::ModifierType::empty()),
            WindowAction::OpenTabBackground
        );
        assert_eq!(open_action(gdk::ModifierType::SHIFT_MASK), WindowAction::OpenTab);
    }
}
