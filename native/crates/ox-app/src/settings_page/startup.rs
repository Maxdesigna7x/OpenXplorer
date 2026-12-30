// SPDX-License-Identifier: AGPL-3.0-only
//! General ▸ Start up: where new windows, new tabs, and Ctrl+E open
//! (TAB-055), and whether a fresh launch reopens the last window's tabs
//! (TAB-053).

use gtk::prelude::*;
use gtk::{gio, glib};
use ox_core::i18n::gettext;
use ox_core::location::normalise_navigation;
use ox_core::settings::PreferencesUpdate;

use super::bindings::{Choice, PreferenceBinding};
use super::group::SettingsGroup;
use super::parts;
use super::row::{ControlName, RowLayout, SettingRow};
use super::search::RowText;
use super::visuals;
use super::SettingsPage;
use crate::icons::{self, Icon};
use crate::locations::{self, Page};
use crate::window::ButtonStyle;

const RENDERER: RowText = RowText {
    title: "Graphics renderer",
    description:
        "Cairo uses the CPU. Vulkan uses the GPU. Quit OpenXplorer completely and reopen it to apply changes.",
    keywords: "graphics renderer cairo vulkan hardware acceleration software gpu cpu performance restart",
};

const RENDERERS: [Choice<bool>; 2] = [
    Choice {
        value: false,
        label: crate::i18n::message_id("Cairo (default)"),
    },
    Choice {
        value: true,
        label: crate::i18n::message_id("Vulkan"),
    },
];

const STAY_READY: RowText = RowText {
    title: "Keep OpenXplorer ready",
    description: "After you close the last window, OpenXplorer stays in memory for 30 minutes so the \
                  next window opens faster. Off, it closes with its last window.",
    keywords: "fast start faster startup quick launch background preload memory ram resident running \
               close last window quit speed performance",
};

const AUTO_MOUNT_DRIVES: RowText = RowText {
    title: "Auto-mount drives on startup",
    description: "Mount available external and local drives silently in the background when OpenXplorer starts.",
    keywords: "auto mount drives disks external usb hdd ssd startup background warm",
};

const STARTUP_FOLDER: RowText = RowText {
    title: "New windows open at",
    description: "Where new windows, new tabs (Ctrl+T), and Ctrl+E open.",
    keywords: "open new windows at startup start home this pc custom folder location default show on \
               startup open explorer to new tab ctrl+e",
};

const HOME_QUICK_ACCESS: RowText = RowText {
    title: "Open Quick access on Home",
    description: "Home shows your Quick access folders, recent files and favorites instead of the \
                  home folder's contents.",
    keywords: "home page quick access recent files favorites favourites pinned folders windows 11 \
               start page landing",
};

const RESTORE_SESSION: RowText = RowText {
    title: "Reopen my tabs when OpenXplorer starts",
    description: "Starting OpenXplorer without a folder reopens the tabs and split panes from last \
                  time. New windows, new tabs and Ctrl+E still use the start up location above.",
    keywords: "restore previous tabs at startup session remember reopen restore tabs last time \
               startup logon",
};

const CHOSEN_CLASS: &str = "chosen";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupMode {
    ThisPc,
    Home,
    Custom,
}

impl StartupMode {
    fn of(uri: Option<&str>) -> Self {
        match uri {
            None => Self::Home,
            Some(uri) if Page::from_uri(uri) == Some(Page::ThisPc) => Self::ThisPc,
            Some(_) => Self::Custom,
        }
    }
}

/// The startup folder `typed` asks for, relative to `base`: its canonical
/// location, a landing page such as This PC, or an empty text for Home
/// when nothing is typed (Dolphin's "Use Default Location").
///
/// # Errors
///
/// What the message line says about a location the app cannot open, or a
/// local folder that does not exist.
pub(super) fn startup_folder_for(typed: &str, base: Option<&str>) -> Result<String, String> {
    let typed = typed.trim();
    if typed.is_empty() || locations::is_home_alias(typed) || typed.eq_ignore_ascii_case("home") {
        return Ok(String::new());
    }
    if let Some(page) = Page::from_title(typed) {
        return Ok(page.uri().to_owned());
    }
    let uri = normalise_navigation(typed, base, &glib::home_dir()).map_err(|error| error.to_string())?;
    if Page::from_uri(&uri) == Some(Page::Settings) {
        return Err(gettext("Settings cannot be the startup folder."));
    }
    // A share is checked when it is listed, which may ask for a sign-in.
    let is_missing = gio::File::for_uri(&uri).path().is_some_and(|path| !path.is_dir());
    if is_missing {
        return Err(ox_core::i18n::format_message(
            "“{typed}” is not a folder that exists.",
            &[("typed", typed)],
        ));
    }
    Ok(uri)
}

/// The startup folder as the field shows it: a path, a page's title or
/// the location of a share; empty for Home.
fn shown_folder(uri: Option<&str>) -> String {
    let Some(uri) = uri else {
        return String::new();
    };
    match Page::from_uri(uri) {
        Some(page) => page.title().to_owned(),
        None => gio::File::for_uri(uri).parse_name().to_string(),
    }
}

/// The Start up group.
pub(super) fn startup_group(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&gettext("Start up"));
    group.add_row(&startup_folder_row(page));

    let home = SettingRow::new(HOME_QUICK_ACCESS);
    home.set_info_visual(&visuals::home_quick_access_preview());
    let home_quick_access = PreferenceBinding {
        read: |preferences| preferences.home_quick_access,
        write: |on| PreferencesUpdate {
            home_quick_access: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    home.add_control(&page.preference_switch(home_quick_access), ControlName::RowTitle);
    group.add_row(&home);

    let restore = SettingRow::new(RESTORE_SESSION);
    let binding = PreferenceBinding {
        read: |preferences| preferences.restore_session,
        write: |on| PreferencesUpdate {
            restore_session: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    restore.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    group.add_row(&restore);
    let ready = SettingRow::new(STAY_READY);
    let stay_ready = PreferenceBinding {
        read: |preferences| preferences.stay_ready,
        write: |on| PreferencesUpdate {
            stay_ready: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    ready.add_control(&page.preference_switch(stay_ready), ControlName::RowTitle);
    group.add_row(&ready);

    let auto_mount = SettingRow::new(AUTO_MOUNT_DRIVES);
    let auto_mount_drives = PreferenceBinding {
        read: |preferences| preferences.auto_mount_drives,
        write: |on| PreferencesUpdate {
            auto_mount_drives: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    auto_mount.add_control(
        &page.preference_switch(auto_mount_drives),
        ControlName::RowTitle,
    );
    group.add_row(&auto_mount);

    let renderer = SettingRow::new(RENDERER);
    let binding = PreferenceBinding {
        read: |preferences| preferences.use_vulkan,
        write: |use_vulkan| PreferencesUpdate {
            use_vulkan: Some(use_vulkan),
            ..PreferencesUpdate::default()
        },
    };
    renderer.add_control(
        &page.preference_choice(&RENDERERS, binding),
        ControlName::RowTitle,
    );
    group.add_row(&renderer);
    group
}

/// "New windows open at": three clean mode cards (This PC / Home / Custom folder)
/// with an expandable custom path bar (Entry + Browse… + Use current + Apply).
fn startup_folder_row(page: &SettingsPage) -> SettingRow {
    let row = SettingRow::new(STARTUP_FOLDER);

    let wrapper = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .hexpand(true)
        .css_classes(["startup-picker"])
        .build();

    let cards = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .homogeneous(true)
        .css_classes(["startup-cards"])
        .build();

    let (pc_btn, pc_radio) = startup_choice_card(Icon::Desktop, &gettext("This PC"), None);
    let (home_btn, home_radio) = startup_choice_card(Icon::Home, &gettext("Home"), Some(&pc_radio));
    let (custom_btn, custom_radio) =
        startup_choice_card(Icon::Folder, &gettext("Custom folder"), Some(&pc_radio));

    cards.append(&pc_btn);
    cards.append(&home_btn);
    cards.append(&custom_btn);
    wrapper.append(&cards);

    // Custom folder bar (shown when Custom folder is selected).
    let custom_bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .hexpand(true)
        .visible(false)
        .css_classes(["startup-custom-bar"])
        .build();

    let field = gtk::Entry::builder()
        .placeholder_text(gettext("Choose or type a folder path…"))
        .hexpand(true)
        .build();
    field.update_property(&[gtk::accessible::Property::Label(STARTUP_FOLDER.title)]);

    let apply = parts::button(&gettext("Apply"), ButtonStyle::Accent);
    let browse = parts::button(&gettext("Browse…"), ButtonStyle::Bordered);
    let current = parts::button(&gettext("Use current"), ButtonStyle::Bordered);

    custom_bar.append(&field);
    custom_bar.append(&apply);
    custom_bar.append(&browse);
    custom_bar.append(&current);
    wrapper.append(&custom_bar);

    // Sync UI with saved preferences.
    page.follow_preferences(glib::clone!(
        #[weak]
        pc_btn,
        #[weak]
        pc_radio,
        #[weak]
        home_btn,
        #[weak]
        home_radio,
        #[weak]
        custom_btn,
        #[weak]
        custom_radio,
        #[weak]
        custom_bar,
        #[weak]
        field,
        move |preferences| {
            let mode = StartupMode::of(preferences.startup_folder.as_deref());
            sync_card(&pc_btn, &pc_radio, mode == StartupMode::ThisPc);
            sync_card(&home_btn, &home_radio, mode == StartupMode::Home);
            sync_card(&custom_btn, &custom_radio, mode == StartupMode::Custom);
            custom_bar.set_visible(mode == StartupMode::Custom);
            if mode == StartupMode::Custom {
                field.set_text(&shown_folder(preferences.startup_folder.as_deref()));
            }
        }
    ));

    // Mode radio handlers.
    pc_radio.connect_toggled(glib::clone!(
        #[weak]
        page,
        #[weak]
        custom_bar,
        move |radio| {
            if radio.is_active() && page.is_user_change() {
                custom_bar.set_visible(false);
                page.save_preferences(PreferencesUpdate {
                    startup_folder: Some(Page::ThisPc.uri().to_owned()),
                    ..PreferencesUpdate::default()
                });
            }
        }
    ));

    home_radio.connect_toggled(glib::clone!(
        #[weak]
        page,
        #[weak]
        custom_bar,
        move |radio| {
            if radio.is_active() && page.is_user_change() {
                custom_bar.set_visible(false);
                page.choose_startup_folder("");
            }
        }
    ));

    custom_radio.connect_toggled(glib::clone!(
        #[weak]
        pc_btn,
        #[weak]
        home_btn,
        #[weak]
        custom_btn,
        #[weak]
        custom_bar,
        #[weak]
        field,
        move |radio| {
            if radio.is_active() {
                pc_btn.remove_css_class(CHOSEN_CLASS);
                home_btn.remove_css_class(CHOSEN_CLASS);
                custom_btn.add_css_class(CHOSEN_CLASS);
                custom_bar.set_visible(true);
                field.grab_focus();
            }
        }
    ));

    // Custom path saving (Enter or Apply button).
    field.connect_activate(glib::clone!(
        #[weak]
        page,
        move |field| page.choose_startup_folder(&field.text())
    ));
    apply.connect_clicked(glib::clone!(
        #[weak]
        page,
        #[weak]
        field,
        move |_| page.choose_startup_folder(&field.text())
    ));

    // Browse… opens a native folder picker.
    browse.connect_clicked(glib::clone!(
        #[weak]
        page,
        #[weak]
        field,
        move |_| {
            let Some(parent) = page.root().and_downcast::<gtk::Window>() else {
                return;
            };
            let dialog = gtk::FileDialog::builder()
                .title(gettext("Choose startup folder"))
                .modal(true)
                .build();
            let page = page.downgrade();
            let field = field.downgrade();
            glib::spawn_future_local(async move {
                if let (Ok(file), Some(page), Some(field)) = (
                    dialog.select_folder_future(Some(&parent)).await,
                    page.upgrade(),
                    field.upgrade(),
                ) {
                    let uri = file.uri().to_string();
                    field.set_text(&file.parse_name());
                    page.choose_startup_folder(&uri);
                }
            });
        }
    ));

    // Use current folder button.
    current.connect_clicked(glib::clone!(
        #[weak]
        page,
        move |_| {
            if let Some(origin) = page.index_origin() {
                page.choose_startup_folder(&origin);
            }
        }
    ));

    row.add_control(&wrapper, ControlName::OwnLabel);
    row.set_roomy_layout(RowLayout::ControlsBelow);
    row
}

fn startup_choice_card(
    icon: Icon,
    label: &str,
    group: Option<&gtk::CheckButton>,
) -> (gtk::Box, gtk::CheckButton) {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk::Align::Center)
        .css_classes(["startup-card"])
        .build();

    let radio = gtk::CheckButton::builder()
        .accessible_role(gtk::AccessibleRole::Radio)
        .css_classes(["theme-radio"])
        .build();
    radio.set_group(group);
    radio.update_property(&[gtk::accessible::Property::Label(label)]);

    let glyph = icons::image(icon, 18);
    glyph.add_css_class("startup-card-icon");
    let text = gtk::Label::builder()
        .label(label)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["startup-card-label"])
        .build();

    card.append(&radio);
    card.append(&glyph);
    card.append(&text);

    let click = gtk::GestureClick::new();
    click.connect_released(glib::clone!(
        #[weak]
        radio,
        move |_, _, _, _| {
            radio.activate();
        }
    ));
    card.add_controller(click);

    (card, radio)
}

fn sync_card(card: &gtk::Box, radio: &gtk::CheckButton, active: bool) {
    radio.set_active(active);
    if active {
        card.add_css_class(CHOSEN_CLASS);
    } else {
        card.remove_css_class(CHOSEN_CLASS);
    }
}

impl SettingsPage {
    /// Saves `typed` as the startup folder, or says why it cannot be one
    /// and shows the saved folder again.
    pub(super) fn choose_startup_folder(&self, typed: &str) {
        match startup_folder_for(typed, self.index_origin().as_deref()) {
            Ok(folder) => self.save_preferences(PreferencesUpdate {
                startup_folder: Some(folder),
                ..PreferencesUpdate::default()
            }),
            Err(message) => self.report(&message),
        }
        // The field shows what is saved, also after a refusal.
        self.show_current_preferences();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder that exists is kept as its location, nothing typed is
    /// Home, and a missing folder is refused with a message.
    ///
    /// parity: TAB-055
    #[test]
    fn only_a_folder_that_exists_becomes_the_startup_folder() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let path = folder.path().to_str().expect("a UTF-8 path");

        let chosen = startup_folder_for(path, None).expect("an existing folder");
        let missing = startup_folder_for(&format!("{path}/missing"), None);

        assert_eq!(gio::File::for_uri(&chosen).path().as_deref(), Some(folder.path()));
        assert_eq!(startup_folder_for("  ", None), Ok(String::new()));
        let message = missing.expect_err("a missing folder is refused");
        assert!(message.ends_with("is not a folder that exists."), "{message}");
    }
}
