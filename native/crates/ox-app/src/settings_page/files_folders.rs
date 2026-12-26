// SPDX-License-Identifier: AGPL-3.0-only
//! Files & folders: Dolphin's view options, item counts in a folder's Size
//! (VIEW-037), as its "Number of items", folder sizes (the Python "Folder
//! sizes" section, SET-008), what Replace does with the file it replaces
//! (OPS-028), and previews (VIEW-058), as Dolphin's Previews settings offer
//! them, folded away, and two clipboard extras that Windows 11 File Explorer
//! lacks, both on by default and each one able to be turned off: a picture
//! pasted as a new file (CLIP-015) and the paths copied as text beside the
//! files (CLIP-004). Windows 11's Compact view (VIEW-067) is built here and
//! shown on the Appearance page. Each switch saves its preference or the
//! folder views' options at once, and every window follows.

use gtk::glib;
use gtk::prelude::*;
use ox_core::settings::{PreferencesUpdate, ViewOptions};

use super::bindings::PreferenceBinding;
use super::group::SettingsGroup;
use super::pages::{Category, SettingsView, Subpage};
use super::parts;
use super::row::{ControlName, SettingRow};
use super::search::RowText;
use super::section::{PageKind, SettingsSection};
use super::SettingsPage;

const RELATIVE_DATES: RowText = RowText {
    title: "Relative dates (Today, Yesterday)",
    description: "Show “Today” and “Yesterday” with the time; off, every date is shown in full.",
    keywords: "relative dates date modified time today yesterday absolute short format column",
};

const FOLDER_STYLES: RowText = RowText {
    title: "Remember each folder's view",
    description: "Each folder keeps its own layout, sorting and grouping; off, every folder shares one.",
    keywords: "view properties per folder display style layout sort group remember global",
};

const ITEM_CHECK_BOXES: RowText = RowText {
    title: "Item check boxes",
    description:
        "Each item has a check box that selects it while keeping the others, as in Windows. Also under View.",
    keywords:
        "check box checkbox select multiple toggle hover selection marker plus minus item windows explorer",
};

const CHECKS_ON_CTRL: RowText = RowText {
    title: "Show check boxes only while Ctrl is held",
    description: "Item check boxes stay out of the way until you hold Ctrl to pick several items. \
                  Turn this off to show them whenever you point at an item.",
    keywords: "check box checkbox ctrl control key hold hover show hide select multiple",
};

const EXPANDABLE_FOLDERS: RowText = RowText {
    title: "Expandable folders in Details",
    description: "In the details view, a folder's arrow lists its contents beneath it.",
    keywords: "expandable folders tree expand collapse arrow chevron details subfolders nested",
};

const RECYCLE_REPLACED: RowText = RowText {
    title: "When replacing a file, move the old one to the Recycle Bin",
    description: "Replace in a copy, move or restore keeps the old file in the Recycle Bin, so Undo can \
                  bring it back. Off: the new file overwrites it, as in Windows, and it is gone.",
    keywords: "replace overwrite file conflict copy move paste drag restore recycle bin trash undo old \
               replaced keep windows",
};

const SHOW_PREVIEWS: RowText = RowText {
    title: "Show previews",
    description: "Pictures, videos and documents show their contents instead of an icon.",
    keywords: "thumbnails thumbnail image photo preview icons cache",
};

const REMOTE_PREVIEWS: RowText = RowText {
    title: "Also in network folders",
    description: "Off: files on SMB shares, servers and phones keep their icons, so browsing \
                  them reads no file contents.",
    keywords: "show previews in network folders thumbnails remote network smb nas sftp slow",
};

const LARGE_PREVIEWS: RowText = RowText {
    title: "Skip very large files",
    description: "Files larger than 50 MB keep their icon.",
    keywords: "skip previews of large files thumbnails size limit big files",
};

const PREVIEW_PICTURES: RowText = RowText {
    title: "Pictures",
    description: "Photos, drawings and other images.",
    keywords: "preview pictures thumbnails types plugins jpeg png images",
};

const PREVIEW_VIDEOS: RowText = RowText {
    title: "Videos",
    description: "A frame of each video, made by the desktop's thumbnailer.",
    keywords: "preview videos thumbnails types plugins movies films",
};

const PREVIEW_DOCUMENTS: RowText = RowText {
    title: "Documents and other files",
    description: "PDFs, office documents, fonts and every other type the desktop can preview.",
    keywords: "preview documents and other files thumbnails types plugins pdf office fonts",
};

const PASTE_PICTURES: RowText = RowText {
    title: "Paste pictures as new files",
    description: "Paste in a folder saves a copied picture, such as a screenshot, as a new \
                  image file. Off: Paste is unavailable for a picture, as in Windows.",
    keywords: "paste picture image screenshot clipboard png new file ctrl+v save",
};

const COPY_PATHS: RowText = RowText {
    title: "Also copy paths as text",
    description: "Copy and Cut also put the items' paths on the clipboard, so a terminal or \
                  text editor pastes them. Off: only the files are copied, as in Windows; \
                  Copy as path still copies paths.",
    keywords: "copy cut paths text clipboard terminal editor plain ctrl+c paste location",
};

const COMPACT_DENSITY: RowText = RowText {
    title: "Compact view",
    description: "Rows in the file list and the navigation pane stand closer, so more items fit.",
    keywords: "density spacing padding rows tight dense smaller",
};

const ITEM_COUNTS: RowText = RowText {
    title: "Show the number of items in folders",
    description: "The Size column says how many items a folder on this computer holds.",
    keywords: "details folder size count items contents",
};

const FOLDER_SIZES: RowText = RowText {
    title: "Calculate folder sizes",
    description: "Right-click a folder → Calculate folder size. Results last for this session.",
    keywords: "zfs logical bytes size on disk compressed snapshots disk usage. Results are kept \
               only for this window session.",
};

const HOW_SIZES_ARE_COUNTED: RowText = RowText {
    title: "How sizes are counted",
    description: "Logical file bytes, the space on disk, what a scan skips, and its limits.",
    keywords: "folder sizes scans run on demand outside the browsing worker pool compressed zfs \
               space snapshot usage hidden files links nested filesystem mounts snapshot \
               collections 1 million entries 5 minutes partial total cancel recalculate",
};

/// The two paragraphs of the Python "Folder sizes" section.
const FOLDER_SIZES_HELP: [&str; 2] = [
    "Right-click a folder → Calculate folder size. Scans run on demand, outside the browsing worker \
     pool. Size is the logical file bytes; Size on disk is the space the files take, which on \
     ZFS is the compressed space. Neither is snapshot usage. Results are kept only for this \
     window session. Recalculate to pick up later changes.",
    "Scans include hidden files, but skip links, nested filesystem mounts and snapshot \
     collections. Each folder is limited to 1 million entries or 5 minutes between I/O calls. \
     Inaccessible or excluded entries produce a partial total. Cancel stops the active scan and \
     any queued folders.",
];

/// How a switch reads and changes one of the folder views' options.
#[derive(Clone, Copy)]
struct ViewOptionBinding {
    read: fn(&ViewOptions) -> bool,
    write: fn(&mut ViewOptions, bool),
}

/// The Files & folders page.
pub(super) fn build(page: &SettingsPage) -> SettingsSection {
    let category = Category::FilesAndFolders;
    let files = SettingsSection::new(category.title(), category.lead(), PageKind::Category);
    files.append_group(&folder_views_group(page));
    files.append_group(&details_group(page));
    files.append_group(&replacing_group(page));
    files.append_group(&clipboard_group(page));
    files.append_group(&previews_group(page));
    files
}

/// "Compact view", which the Appearance page shows.
pub(super) fn compact_view_row(page: &SettingsPage) -> SettingRow {
    let row = SettingRow::new(COMPACT_DENSITY);
    let binding = PreferenceBinding {
        read: |preferences| preferences.compact_density,
        write: |on| PreferencesUpdate {
            compact_density: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    row.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    row
}

/// "Remember each folder's view".
fn folder_views_group(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&ox_core::i18n::gettext("Folder views"));
    let row = SettingRow::new(FOLDER_STYLES);
    let binding = PreferenceBinding {
        read: |preferences| preferences.per_folder_views,
        write: |on| PreferencesUpdate {
            per_folder_views: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    row.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    group.add_row(&row);
    let preload = SettingRow::new(RowText {title:"Preload folders", description:"Start reading a folder when the pointer rests on it. This also applies to selected folders on the current network share.",keywords:"speed hover network preload"});
    preload.add_control(
        &page.preference_switch(PreferenceBinding {
            read: |p| p.preload_folders,
            write: |on| PreferencesUpdate {
                preload_folders: Some(on),
                ..PreferencesUpdate::default()
            },
        }),
        ControlName::RowTitle,
    );
    group.add_row(&preload);
    group
}

/// What the views show of each item, and folder sizes.
fn details_group(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&ox_core::i18n::gettext("Details"));
    let relative_dates = SettingRow::new(RELATIVE_DATES);
    let binding = PreferenceBinding {
        read: |preferences| !preferences.absolute_dates,
        write: |on| PreferencesUpdate {
            absolute_dates: Some(!on),
            ..PreferencesUpdate::default()
        },
    };
    relative_dates.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    group.add_row(&relative_dates);
    let item_counts = SettingRow::new(ITEM_COUNTS);
    let binding = ViewOptionBinding {
        read: |options| options.count_folder_items,
        write: |options, on| options.count_folder_items = on,
    };
    item_counts.add_control(&view_option_switch(page, binding), ControlName::RowTitle);
    group.add_row(&item_counts);
    let rows = [
        (
            EXPANDABLE_FOLDERS,
            PreferenceBinding {
                read: |preferences| preferences.expandable_folders,
                write: |on| PreferencesUpdate {
                    expandable_folders: Some(on),
                    ..PreferencesUpdate::default()
                },
            },
        ),
        (
            ITEM_CHECK_BOXES,
            PreferenceBinding {
                read: |preferences| preferences.selection_marker,
                write: |on| PreferencesUpdate {
                    selection_marker: Some(on),
                    ..PreferencesUpdate::default()
                },
            },
        ),
        (
            CHECKS_ON_CTRL,
            PreferenceBinding {
                read: |preferences| preferences.item_checks_on_ctrl,
                write: |on| PreferencesUpdate {
                    item_checks_on_ctrl: Some(on),
                    ..PreferencesUpdate::default()
                },
            },
        ),
    ];
    for (text, binding) in rows {
        let row = SettingRow::new(text);
        if text == EXPANDABLE_FOLDERS {
            row.set_info_visual(&super::visuals::expandable_folders_preview());
        } else if text == ITEM_CHECK_BOXES {
            row.set_info_visual(&super::visuals::item_checkbox_preview());
        }
        let switch = page.preference_switch(binding);
        if text == CHECKS_ON_CTRL {
            page.follow_preferences(glib::clone!(
                #[weak]
                switch,
                move |preferences| switch.set_sensitive(preferences.selection_marker)
            ));
        }
        row.add_control(&switch, ControlName::RowTitle);
        group.add_row(&row);
    }
    add_folder_size_rows(page, &group);
    group
}

/// What Replace does with the file it replaces in a copy, move, paste,
/// drag or Recycle Bin restore. On by default, the owner's choice; off,
/// the old file is overwritten, as in Windows 11.
fn replacing_group(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&ox_core::i18n::gettext("Copying and moving"));
    let row = SettingRow::new(RECYCLE_REPLACED);
    let binding = PreferenceBinding {
        read: |preferences| preferences.recycle_replaced_files,
        write: |on| PreferencesUpdate {
            recycle_replaced_files: Some(on),
            ..PreferencesUpdate::default()
        },
    };
    row.add_control(&page.preference_switch(binding), ControlName::RowTitle);
    group.add_row(&row);
    group
}

/// The clipboard's extras beyond Windows, each on by default.
fn clipboard_group(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&ox_core::i18n::gettext("Clipboard"));
    let rows = [
        (
            PASTE_PICTURES,
            PreferenceBinding {
                read: |preferences| preferences.paste_pictures_as_files,
                write: |on| PreferencesUpdate {
                    paste_pictures_as_files: Some(on),
                    ..PreferencesUpdate::default()
                },
            },
        ),
        (
            COPY_PATHS,
            PreferenceBinding {
                read: |preferences| preferences.copy_paths_as_text,
                write: |on| PreferencesUpdate {
                    copy_paths_as_text: Some(on),
                    ..PreferencesUpdate::default()
                },
            },
        ),
    ];
    for (text, binding) in rows {
        let row = SettingRow::new(text);
        row.add_control(&page.preference_switch(binding), ControlName::RowTitle);
        group.add_row(&row);
    }
    group
}

/// Previews, folded away: what most people never change.
fn previews_group(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new_folded(&ox_core::i18n::gettext("Previews and thumbnails"));
    add_preview_rows(page, &group);
    group
}

/// The preview settings, which share the folder views' options record.
fn add_preview_rows(page: &SettingsPage, group: &SettingsGroup) {
    let rows = [
        (
            SHOW_PREVIEWS,
            ViewOptionBinding {
                read: |options| options.show_previews,
                write: |options, on| options.show_previews = on,
            },
        ),
        (
            PREVIEW_PICTURES,
            ViewOptionBinding {
                read: |options| options.preview_pictures,
                write: |options, on| options.preview_pictures = on,
            },
        ),
        (
            PREVIEW_VIDEOS,
            ViewOptionBinding {
                read: |options| options.preview_videos,
                write: |options, on| options.preview_videos = on,
            },
        ),
        (
            PREVIEW_DOCUMENTS,
            ViewOptionBinding {
                read: |options| options.preview_documents,
                write: |options, on| options.preview_documents = on,
            },
        ),
        (
            REMOTE_PREVIEWS,
            ViewOptionBinding {
                read: |options| options.remote_previews,
                write: |options, on| options.remote_previews = on,
            },
        ),
        (
            LARGE_PREVIEWS,
            ViewOptionBinding {
                read: |options| options.skip_large_previews,
                write: |options, on| options.skip_large_previews = on,
            },
        ),
    ];
    for (text, binding) in rows {
        let row = SettingRow::new(text);
        let switch = view_option_switch(page, binding);
        if text != SHOW_PREVIEWS {
            page.follow_preferences(glib::clone!(
                #[weak]
                switch,
                move |preferences| switch.set_sensitive(preferences.view_options.show_previews)
            ));
        }
        row.add_control(&switch, ControlName::RowTitle);
        group.add_row(&row);
    }
}

/// A switch showing the option `binding` reads, which saves the user's
/// changes into the current options.
fn view_option_switch(page: &SettingsPage, binding: ViewOptionBinding) -> gtk::Switch {
    let switch = parts::switch();
    let read = binding.read;
    page.follow_preferences(glib::clone!(
        #[weak]
        switch,
        move |preferences| switch.set_active(read(&preferences.view_options))
    ));
    let write = binding.write;
    switch.connect_active_notify(glib::clone!(
        #[weak]
        page,
        move |switch| {
            if !page.is_user_change() {
                return;
            }
            let mut options = page.context().settings_data().preferences.view_options;
            write(&mut options, switch.is_active());
            page.save_preferences(PreferencesUpdate {
                view_options: Some(options),
                ..PreferencesUpdate::default()
            });
        }
    ));
    switch
}

/// "Calculate folder sizes", a command of the folder's context menu, and
/// the row that opens how sizes are counted.
fn add_folder_size_rows(page: &SettingsPage, group: &SettingsGroup) {
    group.add_row(&SettingRow::new(FOLDER_SIZES));
    let details = SettingRow::new(HOW_SIZES_ARE_COUNTED);
    let open = parts::chevron_button(HOW_SIZES_ARE_COUNTED.title);
    open.connect_clicked(glib::clone!(
        #[weak]
        page,
        move |_| page.show_view(SettingsView::Subpage(Subpage::FolderSizes))
    ));
    details.add_control(&open, ControlName::OwnLabel);
    group.add_row(&details);
}

/// The page of how folder sizes are counted: the Python section's help.
pub(super) fn build_folder_sizes() -> SettingsSection {
    let sizes = SettingsSection::new(
        &ox_core::i18n::gettext("Folder sizes"),
        "How Calculate folder size counts a folder, and what it leaves out.",
        PageKind::Subpage,
    );
    for paragraph in FOLDER_SIZES_HELP {
        sizes.append_text(&parts::paragraph(paragraph));
    }
    sizes
}
