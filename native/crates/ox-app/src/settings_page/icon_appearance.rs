// SPDX-License-Identifier: AGPL-3.0-only
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use ox_core::i18n::{format_message, gettext};
use ox_core::icon_packs;
use ox_core::settings::{AppearanceChange, IconOptions, IconThemeChoice, PreferencesUpdate};

use super::group::SettingsGroup;
use super::row::{ControlName, RowLayout, SettingRow};
use super::search::RowText;
use super::SettingsPage;
use crate::i18n::message_id;
use crate::icons::icon_style;

const THEMES: [(IconThemeChoice, &str); 4] = [
    (IconThemeChoice::Desktop, message_id("System icon theme")),
    (IconThemeChoice::PapirusDark, "Papirus Dark"),
    (IconThemeChoice::Numix, "Numix"),
    (IconThemeChoice::FlatRemix, "Flat Remix Blue"),
];
const COLORS: [(&str, u32); 4] = [
    (message_id("Yellow"), 0xff_cb49),
    (message_id("Blue"), 0x54_a9f8),
    (message_id("Green"), 0x65_c38b),
    (message_id("Purple"), 0xb0_8ae9),
];

pub(super) fn build(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&gettext("Icon theme"));
    let mut first = None;
    for (choice, title) in THEMES {
        let (row, select) = theme_row(page, choice, title, first.as_ref());
        group.add_row(&row);
        first.get_or_insert(select);
    }
    group.add_row(&color_row(page, false));
    group.add_row(&color_row(page, true));
    group
}

fn save(page: &SettingsPage, change: AppearanceChange) {
    page.save_preferences(PreferencesUpdate {
        appearance_change: Some(change),
        ..PreferencesUpdate::default()
    });
}

fn theme_row(
    page: &SettingsPage,
    choice: IconThemeChoice,
    title: &'static str,
    first: Option<&gtk::CheckButton>,
) -> (SettingRow, gtk::CheckButton) {
    let pack = icon_packs::pack(choice);
    let row = SettingRow::new(RowText {
        title,
        description: if pack.is_none() {
            message_id("Follow the icon theme selected in the desktop.")
        } else {
            ""
        },
        keywords: "icons theme pack download folders",
    });
    let select = gtk::CheckButton::new();
    select.set_group(first);
    select.update_property(&[gtk::accessible::Property::Label(&gettext(title))]);
    row.add_control(&select, ControlName::OwnLabel);
    select.connect_toggled(glib::clone!(
        #[weak]
        page,
        move |select| {
            if select.is_active() && page.is_user_change() {
                save(&page, AppearanceChange::IconTheme(choice));
            }
        }
    ));

    if let Some(pack) = pack {
        add_download_control(page, &row, &select, choice, pack);
    }

    page.follow_preferences(glib::clone!(
        #[weak]
        select,
        move |preferences| {
            select.set_active(preferences.appearance_options.file_icons.theme == choice);
        }
    ));
    (row, select)
}

fn add_download_control(
    page: &SettingsPage,
    row: &SettingRow,
    select: &gtk::CheckButton,
    choice: IconThemeChoice,
    pack: &'static icon_packs::IconPack,
) {
    let download = gtk::Button::with_label(&gettext("Download"));
    let status = gtk::Label::new(None);
    status.set_wrap(true);
    status.set_visible(false);
    row.add_control(&download, ControlName::OwnLabel);
    row.add_control(&status, ControlName::OwnLabel);
    row.set_roomy_layout(RowLayout::ControlsBelow);
    page.follow_preferences(glib::clone!(
        #[weak]
        select,
        #[weak]
        download,
        move |_| {
            let available = icon_style::available(&select.display(), choice);
            select.set_sensitive(available);
            download.set_visible(!available);
        }
    ));
    download.connect_clicked(glib::clone!(
        #[weak]
        page,
        #[weak]
        select,
        #[weak]
        status,
        move |download| {
            download.set_sensitive(false);
            status.set_label(&gettext("Downloading icons…"));
            status.set_visible(true);
            let page = page.downgrade();
            let select = select.downgrade();
            let download = download.downgrade();
            let status = status.downgrade();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || pack.install()).await;
                if let (Some(download), Some(status), Some(select), Some(page)) = (
                    download.upgrade(),
                    status.upgrade(),
                    select.upgrade(),
                    page.upgrade(),
                ) {
                    match result {
                        Ok(Ok(())) => {
                            status.set_visible(false);
                            download.set_visible(false);
                            select.set_sensitive(true);
                            if select.is_active() {
                                save(&page, AppearanceChange::IconTheme(choice));
                            } else {
                                select.set_active(true);
                            }
                        }
                        error => {
                            let error = match error {
                                Ok(Err(error)) => error.to_string(),
                                _ => gettext("The icon download stopped unexpectedly."),
                            };
                            status.set_label(&format_message(
                                "Could not download icons: {error}",
                                &[("error", &error)],
                            ));
                            download.set_sensitive(true);
                        }
                    }
                }
            });
        }
    ));
}

fn color_row(page: &SettingsPage, details: bool) -> SettingRow {
    let row = SettingRow::new(RowText {
        title: if details {
            message_id("Folder color in Details")
        } else {
            message_id("Folder color")
        },
        description: if details {
            message_id("Choose a separate color for folders in the Details view.")
        } else {
            message_id("Color regular folders in the other views and Quick access.")
        },
        keywords: "folder icons color colour custom palette",
    });
    let default = gettext(if details {
        "White (default)"
    } else {
        "Theme default"
    });
    let presets = [default]
        .into_iter()
        .chain(COLORS.iter().map(|(label, _)| gettext(label)))
        .collect::<Vec<_>>();
    let model = gtk::StringList::new(&presets.iter().map(String::as_str).collect::<Vec<_>>());
    let custom_index = u32::try_from(presets.len()).expect("small color palette");
    let picker = gtk::DropDown::new(Some(model.clone()), None::<gtk::Expression>);
    picker.set_valign(gtk::Align::Center);
    let custom = gtk::Button::with_label(&gettext("Custom color…"));
    row.add_control(&picker, ControlName::RowTitle);
    row.add_control(&custom, ControlName::OwnLabel);
    row.set_roomy_layout(RowLayout::ControlsBelow);

    page.follow_preferences(glib::clone!(
        #[weak]
        picker,
        move |preferences| {
            let color = selected_color(details, preferences.appearance_options.file_icons);
            if model.n_items() > custom_index {
                model.remove(custom_index);
            }
            let selected = match color {
                None => 0,
                Some(rgb) => {
                    if let Some(index) = COLORS.iter().position(|(_, preset)| *preset == rgb) {
                        u32::try_from(index + 1).expect("small color palette")
                    } else {
                        model.append(&format!("#{rgb:06X}"));
                        custom_index
                    }
                }
            };
            picker.set_selected(selected);
        }
    ));
    picker.connect_selected_notify(glib::clone!(
        #[weak]
        page,
        move |picker| {
            if page.is_user_change() {
                let selected = picker.selected();
                if selected == 0 {
                    save(&page, color_change(details, None));
                } else if let Some((_, rgb)) = COLORS.get((selected - 1) as usize) {
                    save(&page, color_change(details, Some(*rgb)));
                }
            }
        }
    ));
    connect_custom_color(page, &custom, details);
    row
}

fn selected_color(details: bool, options: IconOptions) -> Option<u32> {
    if details {
        options.detail_folder_color
    } else {
        options.folder_color
    }
}

fn color_change(details: bool, color: Option<u32>) -> AppearanceChange {
    if details {
        AppearanceChange::DetailFolderColor(color)
    } else {
        AppearanceChange::FolderColor(color)
    }
}

fn connect_custom_color(page: &SettingsPage, custom: &gtk::Button, details: bool) {
    custom.connect_clicked(glib::clone!(
        #[weak]
        page,
        move |_| {
            let Some(parent) = page.root().and_downcast::<gtk::Window>() else {
                return;
            };
            let initial = selected_color(
                details,
                page.context()
                    .settings_data()
                    .preferences
                    .appearance_options
                    .file_icons,
            )
            .unwrap_or(if details { 0xff_ffff } else { COLORS[0].1 });
            let [_, red, green, blue] = initial.to_be_bytes();
            let initial = gdk::RGBA::new(
                f32::from(red) / 255.0,
                f32::from(green) / 255.0,
                f32::from(blue) / 255.0,
                1.0,
            );
            let dialog = gtk::ColorDialog::builder()
                .title(gettext("Custom folder color"))
                .with_alpha(false)
                .build();
            let page = page.downgrade();
            glib::spawn_future_local(async move {
                if let (Ok(color), Some(page)) = (
                    dialog.choose_rgba_future(Some(&parent), Some(&initial)).await,
                    page.upgrade(),
                ) {
                    save(
                        &page,
                        color_change(details, Some(super::custom_appearance::packed_color(&color))),
                    );
                }
            });
        }
    ));
}
