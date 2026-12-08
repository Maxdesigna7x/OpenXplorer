// SPDX-License-Identifier: AGPL-3.0-only
//! Appearance: the theme, the text size and font, the compact view, the
//! navigation pane's arrows, the app's extra navigation pane rows and tab
//! menu items, the right-click menu and the pane widths.
//!
//! Ports the "Appearance & layout" section of `renderSettingsPage`,
//! `textSizeControls` and `menuPreferenceControls` in
//! `v2.0.0:desktop/ui/app.js` (SET-005). The theme is chosen from three preview
//! cards, as in the settings mockup. Each card's radio button, one group
//! of three, runs the window's `win.theme` action, as the Appearance menu
//! does, so every window changes at once; screen readers hear one choice
//! of three, and the arrow keys move between them. Text size changes at
//! once too, through the shared skin.

use gtk::glib;
use gtk::prelude::*;
use ox_core::settings::{ContextMenu, PreferencesUpdate, StripPosition, Theme};

use super::bindings::{Choice, PreferenceBinding};
use super::group::SettingsGroup;
use super::pages::Category;
use super::parts;
use super::row::{ControlName, RowLayout, SettingRow};
use super::search::RowText;
use super::section::{PageKind, SettingsSection};
use super::SettingsPage;
use crate::icons::Icon;
use crate::text_size::TextSize;
use crate::window::WindowAction;

const THEME: RowText = RowText {
    title: "Theme",
    description: "The app, menus, and network sign-in use the same theme.",
    keywords: "appearance dark light system colour color mode",
};

const TEXT_SIZE: RowText = RowText {
    title: "Text size",
    description: "Ctrl + and Ctrl − change it anywhere; Ctrl 0 resets. Desktop scaling is unchanged.",
    keywords: "zoom font larger smaller ctrl plus minus reset accessibility scale. Ctrl + makes \
               text larger, Ctrl − smaller, and Ctrl 0 resets it. Saved for all windows; desktop \
               scaling is unchanged.",
};

const DESKTOP_FONT: RowText = RowText {
    title: "Use the desktop font",
    description: "Text uses your desktop's interface font and size instead of Segoe UI.",
    keywords: "font typeface family desktop system interface noto segoe size accessibility",
};

const RIGHT_CLICK_MENU: RowText = RowText {
    title: "Right-click menu",
    description: "Windows 10 is compact and shows familiar text commands.",
    keywords: "context menu style windows 10 11 classic compact",
};

const MENU_BUTTONS: RowText = RowText {
    title: "Buttons in the right-click menu",
    description: "Where the Cut, Copy, Rename and Delete buttons appear in the right-click menu. \
                  Near the pointer puts them at the top of a menu that opens downward and at the \
                  bottom of one that opens upward, as Windows does.",
    keywords: "context menu right-click strip buttons icons cut copy rename share delete paste top \
               bottom pointer position windows 11 compact",
};

const SHIFT_F10_CLASSIC: RowText = RowText {
    title: "Shift+F10 opens the classic menu",
    description: "When on, Shift+F10 opens the Windows 10 menu. When off, it opens the same menu \
                  as a right-click and the Menu key, as in Windows 11.",
    keywords: "shift f10 keyboard key context menu right-click classic windows 10 11 compact \
               show more options",
};

const HIDE_EXPAND_ARROWS: RowText = RowText {
    title: "Hide expand arrows in the sidebar",
    description: "As in Windows, the navigation pane's arrows (This PC, Network and the folder tree) \
                  show only while you point at the pane or move through it with the keyboard.",
    keywords: "hide expand arrows chevron expander triangle sidebar navigation pane tree folders \
               windows",
};

const MORE_NAVIGATION_PANE_ITEMS: RowText = RowText {
    title: "Show more items in the navigation pane",
    description: "Adds Recent files, Recent locations, the Recycle Bin and a bar under each drive that \
                  shows how full it is. Off, the navigation pane looks like Windows 11's.",
    keywords: "navigation pane sidebar recent files locations recycle bin trash drive space capacity \
               usage bar extra more rows windows",
};

const MORE_TAB_MENU_ITEMS: RowText = RowText {
    title: "Show more items in the tab menu",
    description: "Adds Move tab to new window, Move tab to window… and Open windows… to the menu you \
                  get when you right-click a tab. Off, the tab menu looks like Windows 11's.",
    keywords: "tab menu right-click move tab new window open windows extra more items windows",
};

const PANE_WIDTHS: RowText = RowText {
    title: "Sidebar and column widths",
    description: "Restore the default widths in every window.",
    keywords: "reset layout widths sidebar resize columns",
};

const ANIMATE_VIEW_ZOOM: RowText = RowText {
    title: "Animate folder zoom",
    description: "Animate files when you zoom with Ctrl and the wheel.",
    keywords: "wheel icon size motion transition",
};

const ANIMATE_WINDOW_RESIZE: RowText = RowText {
    title: "Animate window resize",
    description: "Animate files when the window changes size.",
    keywords: "window resize reflow motion transition",
};

const LAYOUT_ANIMATION_DURATION: RowText = RowText {
    title: "Animation duration (ms)",
    description: "How long folder zoom and window resize animations last.",
    keywords: "zoom wheel animation speed milliseconds",
};

/// The right-click menu styles, as `menuPreferenceControls` offers them.
const MENU_STYLES: [Choice<ContextMenu>; 2] = [
    Choice {
        value: ContextMenu::Win10,
        label: crate::i18n::message_id("Windows 10 · Classic"),
    },
    Choice {
        value: ContextMenu::Win11,
        label: crate::i18n::message_id("Windows 11 · Compact actions (default)"),
    },
];

/// Where the compact menu's buttons go, the pointer's side first, as
/// Windows 11 draws them.
const STRIP_POSITIONS: [Choice<StripPosition>; 3] = [
    Choice {
        value: StripPosition::Pointer,
        label: crate::i18n::message_id("Near the pointer (default)"),
    },
    Choice {
        value: StripPosition::Top,
        label: crate::i18n::message_id("Always at the top"),
    },
    Choice {
        value: StripPosition::Bottom,
        label: crate::i18n::message_id("Always at the bottom"),
    },
];

/// The class of the chosen theme's card.
const CHOSEN_CLASS: &str = "chosen";

/// A theme card: the choice it stands for, its name and its CSS class.
struct ThemeCard {
    theme: Theme,
    name: &'static str,
    css_class: &'static str,
}

/// The cards, in the mockup's order.
const THEME_CARDS: [ThemeCard; 3] = [
    ThemeCard {
        theme: Theme::System,
        name: crate::i18n::message_id("System"),
        css_class: "system",
    },
    ThemeCard {
        theme: Theme::Light,
        name: crate::i18n::message_id("Light"),
        css_class: "light",
    },
    ThemeCard {
        theme: Theme::Dark,
        name: crate::i18n::message_id("Dark"),
        css_class: "dark",
    },
];

/// The Appearance page.
pub(super) fn build(page: &SettingsPage) -> SettingsSection {
    let category = Category::Appearance;
    let appearance = SettingsSection::new(category.title(), category.lead(), PageKind::Category);
    appearance.append_group(&theme_group(page));
    appearance.append_group(&super::icon_appearance::build(page));
    super::custom_appearance::append_groups(page, &appearance);
    appearance.append_group(&layout_group(page));
    appearance
}

use super::visuals;

/// The theme, the text size and the font.
fn theme_group(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&ox_core::i18n::gettext("Theme"));
    let row = SettingRow::new(THEME);
    row.add_control(&theme_cards(), ControlName::OwnLabel);
    row.set_roomy_layout(RowLayout::ControlsBelow);
    group.add_row(&row);
    let text_size = SettingRow::new(TEXT_SIZE);
    text_size.add_control(&text_size_slider(page), ControlName::RowTitle);
    group.add_row(&text_size);
    group.add_row(&desktop_font_row(page));
    group
}

/// The three theme cards, in a row that wraps in a narrow window, their
/// radio buttons one group.
fn theme_cards() -> gtk::FlowBox {
    let cards = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(3)
        .column_spacing(14)
        .row_spacing(14)
        .homogeneous(true)
        .css_classes(["theme-cards"])
        .build();
    let mut first_radio: Option<gtk::CheckButton> = None;
    for card in THEME_CARDS {
        let radio = theme_radio(&card, first_radio.as_ref());
        let child = gtk::FlowBoxChild::builder()
            .child(&theme_card(&card, &radio))
            .focusable(false)
            .build();
        cards.append(&child);
        first_radio.get_or_insert(radio);
    }
    cards
}

/// The radio button under a card, "System", "Light" or "Dark", in the
/// group of `first`. It runs `win.theme` with the card's choice and is on
/// while that is the window's theme; screen readers hear it as one choice
/// of the group, and the arrow keys move to the next and choose it.
fn theme_radio(card: &ThemeCard, first: Option<&gtk::CheckButton>) -> gtk::CheckButton {
    let radio = gtk::CheckButton::builder()
        .label(ox_core::i18n::gettext(card.name))
        .accessible_role(gtk::AccessibleRole::Radio)
        .css_classes(["theme-radio"])
        .build();
    radio.set_group(first);
    let target = card.theme.as_str().to_variant();
    WindowAction::Theme.assign_with_target_to(&radio, &target);
    radio
}

/// A card: the preview in the card's colours over its `radio`. Clicking
/// the preview chooses the card too, and the chosen card is outlined.
fn theme_card(card: &ThemeCard, radio: &gtk::CheckButton) -> gtk::Box {
    let theme_card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .css_classes(["theme-card", card.css_class])
        .build();
    let preview = theme_preview();
    let click = gtk::GestureClick::new();
    click.connect_released(glib::clone!(
        #[weak]
        radio,
        move |_, _, _, _| {
            radio.activate();
        }
    ));
    preview.add_controller(click);
    theme_card.append(&preview);
    theme_card.append(radio);
    radio.connect_active_notify(glib::clone!(
        #[weak]
        theme_card,
        move |radio| outline_when_chosen(&theme_card, radio)
    ));
    theme_card
}

/// Outlines `theme_card` while its `radio` is on.
fn outline_when_chosen(theme_card: &gtk::Box, radio: &gtk::CheckButton) {
    if radio.is_active() {
        theme_card.add_css_class(CHOSEN_CLASS);
    } else {
        theme_card.remove_css_class(CHOSEN_CLASS);
    }
}

/// A small window in the card's colours: a title strip, a sidebar and
/// three lines of content, drawn by `resources/skin/settings.css`.
fn theme_preview() -> gtk::Box {
    let preview = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .overflow(gtk::Overflow::Hidden)
        .css_classes(["theme-preview"])
        .build();
    preview.append(&gtk::Box::builder().css_classes(["preview-title"]).build());
    let body = gtk::Box::builder().css_classes(["preview-body"]).build();
    body.append(&gtk::Box::builder().css_classes(["preview-sidebar"]).build());
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(true)
        .css_classes(["preview-content"])
        .build();
    for line_class in ["preview-accent-line", "preview-line", "preview-short-line"] {
        content.append(&gtk::Box::builder().css_classes([line_class]).build());
    }
    body.append(&content);
    preview.append(&body);
    preview
}

/// "Right-click menu": the menu's style.
fn right_click_menu_row(page: &SettingsPage) -> SettingRow {
    let menu = SettingRow::new(RIGHT_CLICK_MENU);
    menu.set_info_visual(&visuals::context_menu_preview());
    let binding = PreferenceBinding {
        read: |preferences| preferences.context_menu,
        write: |style| PreferencesUpdate {
            context_menu: Some(style),
            ..PreferencesUpdate::default()
        },
    };
    menu.add_control(
        &page.preference_choice(&MENU_STYLES, binding),
        ControlName::RowTitle,
    );
    // The folder views' context menus follow the choice when they open
    // (CMD-008, src/window/context_menu.rs).
    menu
}

/// "Buttons in the right-click menu": where the compact menu's strip sits.
/// Every compact menu reads it when it opens (`src/window/menu_popover`).
fn menu_buttons_row(page: &SettingsPage) -> SettingRow {
    let row = SettingRow::new(MENU_BUTTONS);
    row.set_info_visual(&visuals::context_menu_preview());
    let binding = PreferenceBinding {
        read: |preferences| preferences.strip_position,
        write: |position| PreferencesUpdate {
            strip_position: Some(position),
            ..PreferencesUpdate::default()
        },
    };
    row.add_control(
        &page.preference_choice(&STRIP_POSITIONS, binding),
        ControlName::RowTitle,
    );
    row
}

/// "Shift+F10 opens the classic menu": the switch saves the choice, which
/// the keyboard menus read when Shift+F10 opens one
/// (`src/window/context_menu.rs`).
fn shift_f10_row(page: &SettingsPage) -> SettingRow {
    let row = SettingRow::new(SHIFT_F10_CLASSIC);
    let switch = page.preference_switch(PreferenceBinding {
        read: |preferences| preferences.shift_f10_classic,
        write: |on| PreferencesUpdate {
            shift_f10_classic: Some(on),
            ..PreferencesUpdate::default()
        },
    });
    row.add_control(&switch, ControlName::RowTitle);
    row
}

/// "Use the desktop font": driven directly from [`Skin::uses_desktop_font`]
/// so toggling updates the skin immediately and saves asynchronously without
/// `TEXT_SIZE_CHANGED` reverting the switch to stale preference data.
fn desktop_font_row(page: &SettingsPage) -> SettingRow {
    let row = SettingRow::new(DESKTOP_FONT);
    let skin = page.context().skin().clone();
    let family = skin.desktop_font_family();
    if let Some(ref family_name) = family {
        row.set_description(&ox_core::i18n::format_message(
            "Desktop font: {font}",
            &[("font", family_name)],
        ));
    }
    row.set_info_visual(&visuals::desktop_font_preview(family.as_deref()));

    let switch = parts::switch();
    page.follow_preferences(glib::clone!(
        #[weak]
        switch,
        #[weak]
        skin,
        move |_| {
            switch.set_active(skin.uses_desktop_font());
        }
    ));
    switch.connect_active_notify(glib::clone!(
        #[weak]
        page,
        #[weak]
        skin,
        move |switch| {
            if !page.is_user_change() {
                return;
            }
            let on = switch.is_active();
            skin.set_uses_desktop_font(on);
            page.save_preferences(PreferencesUpdate {
                desktop_font: Some(on),
                ..PreferencesUpdate::default()
            });
        }
    ));
    row.add_control(&switch, ControlName::RowTitle);
    row
}

/// Discrete stepped slider for text sizes (80%..200%, snapping strictly to
/// the supported levels with no intermediate values) paired with a live
/// percentage label beside it.
fn text_size_slider(page: &SettingsPage) -> gtk::Box {
    let sizes: Vec<TextSize> = TextSize::all().collect();
    let max_index = (sizes.len().saturating_sub(1)) as f64;
    let adjustment = gtk::Adjustment::new(0.0, 0.0, max_index, 1.0, 1.0, 0.0);
    let scale = gtk::Scale::builder()
        .orientation(gtk::Orientation::Horizontal)
        .adjustment(&adjustment)
        .digits(0)
        .round_digits(0)
        .draw_value(false)
        .width_request(196)
        .valign(gtk::Align::Center)
        .css_classes(["settings-slider", "text-size-slider"])
        .build();
    for (index, size) in sizes.iter().enumerate() {
        let mark_label = (*size == TextSize::DEFAULT).then_some("•");
        scale.add_mark(index as f64, gtk::PositionType::Bottom, mark_label);
    }
    let readout = gtk::Label::builder()
        .xalign(1.0)
        .width_chars(14)
        .valign(gtk::Align::Center)
        .css_classes(["slider-readout"])
        .build();

    let skin = page.context().skin().clone();
    let shown_sizes = sizes.clone();
    page.follow_preferences(glib::clone!(
        #[weak]
        scale,
        #[weak]
        readout,
        #[weak]
        skin,
        move |_| {
            let current = skin.text_size();
            let index = shown_sizes
                .iter()
                .position(|size| *size == current)
                .unwrap_or_default();
            scale.set_value(index as f64);
            readout.set_text(&text_size_label(current));
        }
    ));

    scale.connect_value_changed(glib::clone!(
        #[weak]
        page,
        #[weak]
        readout,
        move |scale| {
            let snapped = scale
                .value()
                .round()
                .clamp(0.0, (sizes.len().saturating_sub(1)) as f64);
            if (scale.value() - snapped).abs() > f64::EPSILON {
                scale.set_value(snapped);
                return;
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let index = snapped as usize;
            let Some(&size) = sizes.get(index) else {
                return;
            };
            readout.set_text(&text_size_label(size));
            if !page.is_user_change() {
                return;
            }
            if page.context().skin().text_size() != size {
                choose_text_size(&page, size);
            }
        }
    ));

    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .valign(gtk::Align::Center)
        .css_classes(["slider-control"])
        .build();
    container.append(&scale);
    container.append(&readout);
    container
}

/// "125%", or "100% (default)" (`textSizeControls`).
fn text_size_label(size: TextSize) -> String {
    let percent = size.percent();
    if size == TextSize::DEFAULT {
        ox_core::i18n::format_message("{percent}% (default)", &[("percent", &percent.to_string())])
    } else {
        format!("{percent}%")
    }
}

/// Draws text at `size` in every window and saves it, as
/// `changeTextSize` does.
fn choose_text_size(page: &SettingsPage, size: TextSize) {
    page.context().skin().set_text_size(size);
    page.save_preferences(PreferencesUpdate {
        text_size: Some(size.percent()),
        ..PreferencesUpdate::default()
    });
}

/// The compact view, the navigation pane's arrows, the app's extra
/// navigation pane rows and tab menu items, the right-click menu,
/// Shift+F10's menu and the pane widths.
fn layout_group(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&ox_core::i18n::gettext("Layout"));
    let compact = super::files_folders::compact_view_row(page);
    compact.set_info_visual(&visuals::compact_view_preview());
    group.add_row(&compact);
    let animate = SettingRow::new(ANIMATE_VIEW_ZOOM);
    let binding = PreferenceBinding {
        read: |preferences| preferences.animate_view_zoom,
        write: |on| PreferencesUpdate {
            animate_view_zoom: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    animate.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    group.add_row(&animate);
    let animate_resize = SettingRow::new(ANIMATE_WINDOW_RESIZE);
    let binding = PreferenceBinding {
        read: |preferences| preferences.animate_window_resize,
        write: |on| PreferencesUpdate {
            animate_window_resize: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    animate_resize.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    group.add_row(&animate_resize);
    group.add_row(&animation_duration_row(page));
    let arrows = SettingRow::new(HIDE_EXPAND_ARROWS);
    arrows.set_info_visual(&visuals::expand_arrows_preview());
    let binding = PreferenceBinding {
        read: |preferences| preferences.hide_expand_arrows,
        write: |hidden| PreferencesUpdate {
            hide_expand_arrows: Some(hidden),
            ..PreferencesUpdate::default()
        },
    };
    arrows.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    group.add_row(&arrows);
    let pane_items = SettingRow::new(MORE_NAVIGATION_PANE_ITEMS);
    pane_items.set_info_visual(&visuals::more_sidebar_items_preview());
    let binding = PreferenceBinding {
        read: |preferences| preferences.more_navigation_pane_items,
        write: |on| PreferencesUpdate {
            more_navigation_pane_items: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    pane_items.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    group.add_row(&pane_items);
    let tab_menu_items = SettingRow::new(MORE_TAB_MENU_ITEMS);
    let binding = PreferenceBinding {
        read: |preferences| preferences.more_tab_menu_items,
        write: |on| PreferencesUpdate {
            more_tab_menu_items: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    tab_menu_items.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    group.add_row(&tab_menu_items);
    group.add_row(&right_click_menu_row(page));
    group.add_row(&menu_buttons_row(page));
    group.add_row(&shift_f10_row(page));
    let row = SettingRow::new(PANE_WIDTHS);
    let reset = parts::button_with_glyph(&ox_core::i18n::gettext("Reset"), Icon::ArrowClockwise);
    WindowAction::ResetLayout.assign_to(&reset);
    row.add_control(&reset, ControlName::OwnLabel);
    group.add_row(&row);
    group
}

fn animation_duration_row(page: &SettingsPage) -> SettingRow {
    let row = SettingRow::new(LAYOUT_ANIMATION_DURATION);
    let spin = gtk::SpinButton::with_range(1.0, 500.0, 1.0);
    spin.set_numeric(true);
    page.follow_preferences(glib::clone!(
        #[weak]
        spin,
        move |preferences| {
            spin.set_value(f64::from(preferences.view_zoom_ms));
            spin.set_sensitive(preferences.animate_view_zoom || preferences.animate_window_resize);
        }
    ));
    spin.connect_value_changed(glib::clone!(
        #[weak]
        page,
        move |spin| {
            if page.is_user_change() {
                page.save_preferences(PreferencesUpdate {
                    view_zoom_ms: u32::try_from(spin.value_as_int()).ok(),
                    ..PreferencesUpdate::default()
                });
            }
        }
    ));
    row.add_control(&spin, ControlName::RowTitle);
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_sizes_read_as_percentages_with_the_default_marked() {
        let labels: Vec<String> = TextSize::all().map(text_size_label).collect();
        assert_eq!(
            labels,
            [
                "80%",
                "90%",
                "100% (default)",
                "110%",
                "125%",
                "150%",
                "175%",
                "200%"
            ]
        );
    }

    #[test]
    fn the_menu_styles_are_the_python_choices_classic_first() {
        let values = MENU_STYLES.map(|choice| choice.value);
        assert_eq!(values, ContextMenu::ALL);
        assert_eq!(MENU_STYLES[0].label, "Windows 10 · Classic");
    }

    /// parity: CMD-008
    #[test]
    fn the_strip_positions_offer_the_pointers_side_first_as_the_default() {
        let values = STRIP_POSITIONS.map(|choice| choice.value);
        assert_eq!(values, StripPosition::ALL);
        assert_eq!(StripPosition::default(), StripPosition::Pointer);
        assert_eq!(STRIP_POSITIONS[0].label, "Near the pointer (default)");
    }
}
