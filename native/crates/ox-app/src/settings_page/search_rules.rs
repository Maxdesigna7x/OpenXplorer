// SPDX-License-Identifier: AGPL-3.0-only
//! Controls for local disk discovery and the native search index exclusions.

use std::cell::Cell;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use ox_core::i18n::gettext;
use ox_core::settings::PreferencesUpdate;

use super::group::SettingsGroup;
use crate::window::ButtonStyle;

use super::parts;
use super::row::{ControlName, SettingRow};
use super::search::RowText;
use super::SettingsPage;

const DISCOVERY: RowText = RowText {
    title: "Index new local disks automatically",
    description: "Add mounted local disks to the native index in the background. Manage existing disks in Indexed folders.",
    keywords: "local drives volumes automatic search discovery",
};
const NAMES: RowText = RowText {
    title: "Omitted filename patterns",
    description: "Separate names or patterns with commas. For example, *.tmp, *.part, *.pyc.",
    keywords: "exclude ignore index file extension pattern glob",
};
const FOLDERS: RowText = RowText {
    title: "Omitted folders",
    description:
        "Enter absolute paths separated by semicolons. The index skips these folders and their contents.",
    keywords: "exclude skip index paths folder directory cache",
};
const SMALL_FOLDERS: RowText = RowText {
    title: "Folders with a minimum file size",
    description:
        "Enter absolute paths separated by semicolons. The minimum applies only inside these folders.",
    keywords: "index exclude tiny small files threshold folder",
};
const SIZE: RowText = RowText {
    title: "Minimum file size in bytes",
    description:
        "Files below this size are omitted only in the folders selected above. Zero keeps every size.",
    keywords: "index exclude tiny bytes minimum size threshold",
};
const EXCEPTIONS: RowText = RowText {
    title: "Folders exempt from these rules",
    description: "Enter absolute paths separated by semicolons. These folders keep files even when another rule would omit them.",
    keywords: "index allow include exception exclude",
};
const APPLY: RowText = RowText {
    title: "Index rules",
    description: "Save the rules and refresh the native index in the background. Use Include omitted files from Search options for a one-time search.",
    keywords: "apply search rules rebuild reset filters",
};

pub(super) fn build(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&gettext("Indexing rules"));
    let discovery = SettingRow::new(DISCOVERY);
    let automatic = parts::switch();
    discovery.add_control(&automatic, ControlName::RowTitle);
    group.add_row(&discovery);

    let names = field(&group, NAMES);
    let folders = field(&group, FOLDERS);
    let small_folders = field(&group, SMALL_FOLDERS);
    let exceptions = field(&group, EXCEPTIONS);
    let minimum = gtk::SpinButton::with_range(0.0, 1_048_576.0, 1.0);
    let size = SettingRow::new(SIZE);
    size.add_control(&minimum, ControlName::RowTitle);
    group.add_row(&size);

    let dirty = Rc::new(Cell::new(false));
    page.follow_preferences(glib::clone!(
        #[weak]
        names,
        #[weak]
        folders,
        #[weak]
        small_folders,
        #[weak]
        exceptions,
        #[weak]
        minimum,
        #[weak]
        automatic,
        #[strong]
        dirty,
        move |preferences| {
            if dirty.get() {
                return;
            }
            let options = &preferences.search_options;
            automatic.set_active(options.discover_disks);
            names.set_text(&options.excluded_names);
            folders.set_text(&options.excluded_folders);
            small_folders.set_text(&options.small_file_folders);
            exceptions.set_text(&options.exception_folders);
            minimum.set_value(f64::from(options.minimum_size));
        }
    ));
    for field in [&names, &folders, &small_folders, &exceptions] {
        field.connect_changed(glib::clone!(
            #[weak]
            page,
            #[strong]
            dirty,
            move |_| {
                if page.is_user_change() {
                    dirty.set(true);
                }
            }
        ));
    }
    minimum.connect_value_changed(glib::clone!(
        #[weak]
        page,
        #[strong]
        dirty,
        move |_| {
            if page.is_user_change() {
                dirty.set(true);
            }
        }
    ));
    automatic.connect_active_notify(glib::clone!(
        #[weak]
        page,
        #[strong]
        dirty,
        move |_| {
            if page.is_user_change() {
                dirty.set(true);
            }
        }
    ));

    let row = SettingRow::new(APPLY);
    let apply = parts::button(&gettext("Apply index rules"), ButtonStyle::Bordered);
    apply.connect_clicked(glib::clone!(
        #[weak]
        page,
        #[weak]
        names,
        #[weak]
        folders,
        #[weak]
        small_folders,
        #[weak]
        exceptions,
        #[weak]
        minimum,
        #[weak]
        automatic,
        move |_| {
            minimum.update();
            let options = ox_core::settings::SearchOptions {
                discover_disks: automatic.is_active(),
                excluded_names: names.text().into(),
                excluded_folders: folders.text().into(),
                small_file_folders: small_folders.text().into(),
                minimum_size: u32::try_from(minimum.value_as_int()).unwrap_or_default(),
                exception_folders: exceptions.text().into(),
            };
            if [
                &options.excluded_folders,
                &options.small_file_folders,
                &options.exception_folders,
            ]
            .into_iter()
            .flat_map(|folders| folders.split([';', '\n']))
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .any(|path| {
                let path = std::path::Path::new(path);
                !path.is_absolute()
                    || path
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)
            }) {
                page.report(&gettext("Enter absolute folder paths separated by semicolons."));
                return;
            }
            dirty.set(false);
            page.save_preferences(PreferencesUpdate {
                search_options: Some(options),
                ..PreferencesUpdate::default()
            });
        }
    ));
    row.add_control(&apply, ControlName::OwnLabel);
    group.add_row(&row);
    group
}

fn field(group: &SettingsGroup, text: RowText) -> gtk::Entry {
    let row = SettingRow::new(text);
    let entry = gtk::Entry::builder()
        .max_length(4096)
        .width_chars(18)
        .hexpand(true)
        .build();
    row.add_control(&entry, ControlName::RowTitle);
    group.add_row(&row);
    entry
}
