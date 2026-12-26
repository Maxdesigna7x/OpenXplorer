// SPDX-License-Identifier: AGPL-3.0-only
//! Following the selection: each tab remembers its own, and the status
//! bar, the details pane and the commands that act on one item follow it.
//!
//! Ports `updateStatus`, `renderDetails` and the selection bookkeeping of
//! `v2.0.0:desktop/ui/app.js` (each tab's `selected` set). When the window swaps,
//! reloads or clears the folder model, GTK reports selection changes the
//! user did not make; [`BrowserWindow::change_model`] keeps those from
//! overwriting the tab's saved selection.

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use ox_core::location::is_smb_location;

use crate::folder_view::shown_name::{shown_name, shows_whole};
use crate::locations::Page;

use super::details_pane::{self, PaneFacts, PreviewRules};
use super::status_bar::StatusSubject;
use super::window_action::WindowAction;
use super::BrowserWindow;

/// The position to select once the items at `selected` (ascending) are
/// removed from `count` shown items: the first one after the last removed
/// item, or the one before when nothing follows (SEL-017).
fn position_after_removal(count: u32, selected: &[u32]) -> Option<u32> {
    let last = *selected.last()?;
    let kept = |position: &u32| selected.binary_search(position).is_err();
    (last + 1..count)
        .find(kept)
        .or_else(|| (0..last).rev().find(kept))
}

impl BrowserWindow {
    /// Selects only the item called `name` in the active tab, as the
    /// snapshot hook's scene asks; `false` when no such item is listed.
    pub(crate) fn select_named(&self, name: &str) -> bool {
        if super::home_page::select_named(self.folder_pane().landing(), name) {
            return true;
        }
        let model = self.folder_pane().model();
        let position =
            (0..model.n_items()).find(|position| model.name_at(*position).as_deref() == Some(name));
        position
            .inspect(|position| model.select_only(*position))
            .is_some()
    }

    /// The item to select after the selection is moved to the Trash or
    /// deleted, so that Delete can be pressed again; `None` when nothing
    /// would be left.
    pub(super) fn uri_after_selection(&self) -> Option<String> {
        let model = self.folder_pane().model();
        let position = position_after_removal(model.n_items(), &model.selected_positions())?;
        model.item(position).map(|item| item.entry().uri.clone())
    }

    /// Updates the status bar and the details pane whenever the selection
    /// or the shown items of the active pane change.
    pub(super) fn follow_selection(&self) {
        for pane in self.folder_panes() {
            self.follow_selection_of(pane);
        }
    }

    /// Connects selection and item-count notifications for `pane`.
    pub(super) fn follow_selection_of(&self, pane: &super::folder_pane::FolderPane) {
        let model = pane.model();
        model.selection().connect_selection_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            pane,
            move |_, _, _| {
                if window.is_active_pane(&pane) {
                    window.selection_changed();
                }
            }
        ));
        model.selection().connect_items_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            pane,
            move |_, _, _, _| {
                if window.is_active_pane(&pane) && !window.imp().changing_model.get() {
                    window.update_status();
                    window.update_pane_count();
                }
            }
        ));
    }

    fn selection_changed(&self) {
        if self.imp().changing_model.get() {
            return;
        }
        // The user chose: a tab's results found again keep that choice.
        self.forget_results_view();
        self.save_selection();
        self.update_selection_state();
        let model = self.folder_pane().model();
        if model.selected_count() == 1 {
            if let Some(item) = model.first_selected().and_then(|pos| model.item(pos)) {
                let entry = item.entry();
                if entry.kind == ox_core::entry::EntryKind::Directory
                    && !entry.is_symlink
                    && entry.uri.starts_with("file://")
                {
                    self.sidebar().prefetch_subfolders(vec![entry.uri.clone()]);
                }
            }
        }
    }

    /// Refreshes derived UI once the complete model change is visible.
    fn update_selection_state(&self) {
        self.update_status();
        self.update_details_pane();
        let selected = self.folder_pane().model().selected_count();
        if selected == 1 {
            let model = self.folder_pane().model();
            if let Some(item) = model.first_selected().and_then(|pos| model.item(pos)) {
                let e = item.entry();
                if e.is_dir && !e.is_symlink && ox_core::location::is_smb_location(&e.uri) {
                    self.prepare_folder(Some(&e.uri));
                }
            }
        }
        self.set_action_enabled(WindowAction::Open, selected >= 1);
        self.set_action_enabled(WindowAction::PinSelected, selected == 1);
        self.update_file_commands();
        self.update_open_location_action(selected);
        self.update_show_target_action();
        self.update_properties_actions();
        self.update_size_actions();
        self.update_archive_actions();
        self.update_share_command();
        self.update_send_to_actions();
        self.picker_selection_changed();
    }

    /// Runs `change`, which swaps, reloads or clears the folder model,
    /// without saving the selection changes it causes as the tab's own.
    pub(super) fn change_model(&self, change: impl FnOnce()) {
        // A change may run inside another, as ending a search does while
        // the window leaves a folder.
        let was_changing = self.imp().changing_model.replace(true);
        change();
        if !was_changing {
            // Reconciliation can emit thousands of intermediate item and
            // selection changes. Recompute totals and commands once. Keep
            // the guard set so a picker does not replace a typed filename
            // with the programmatically restored selection.
            self.update_selection_state();
        }
        self.imp().changing_model.set(was_changing);
    }

    /// Remembers the active tab's selection, for a reload or tab switch.
    /// A selection a Show in folder request asked for is kept until its
    /// listing shows it.
    pub(super) fn save_selection(&self) {
        let selected = self.folder_pane().model().selected_uris();
        if let Some(tab) = self.imp().session.borrow_mut().active_mut() {
            if !tab.reveals_selection {
                tab.selected = selected;
            }
        }
    }

    /// Shows the item count and the selection in the status bar.
    pub(super) fn update_status(&self) {
        let on_page = self.current_uri().as_deref().and_then(Page::drawn_at).is_some();
        let shown = self.folder_pane().model().n_items();
        let home_items = super::home_page::item_count(self.folder_pane().landing())
            .filter(|_| self.current_uri().as_deref() == Some(Page::Home.uri()));
        let subject = if let Some(shown) = home_items {
            // Home counts its tiles and rows, as Windows 11's does.
            StatusSubject::Folder {
                shown,
                loading: false,
            }
        } else if on_page {
            StatusSubject::Page
        } else if let Some(count) = self.search_count(shown) {
            StatusSubject::Search(count)
        } else {
            StatusSubject::Folder {
                shown,
                loading: self.is_busy() && self.is_slow(),
            }
        };
        let selected = self.folder_pane().model().summary();
        self.status_bar().set_counts(subject, selected);
        self.show_watch_state();
    }

    /// The items the list shows, as the pane counts them with nothing
    /// selected: a search's results while searching, as the status bar
    /// counts them and Windows' pane does; else the folder's listed items.
    fn shown_item_count(&self) -> u32 {
        let model = self.folder_pane().model();
        if let Some(count) = self.search_count(model.n_items()) {
            return count.shown;
        }
        let active = self.imp().session.borrow().active_id();
        let store = active.and_then(|id| self.tab_store(id));
        store.map_or(0, |store| model.listed_count(&store))
    }

    /// Redraws the pane when what it counts changed: only while it is
    /// open and shows the count, with nothing selected or under the
    /// pointer, so a list that changes under a selection costs nothing.
    fn update_pane_count(&self) {
        let pane = self.details_pane();
        let counting =
            pane.is_visible() && pane.hovered().is_none() && self.folder_pane().model().selected_count() == 0;
        if counting {
            self.update_details_pane();
        }
    }

    /// Shows the selection's properties, or the folder's, in the details
    /// pane.
    pub(super) fn update_details_pane(&self) {
        let pane = self.details_pane();
        if !pane.is_visible() {
            return;
        }
        if self.folder_pane().page() == Some(crate::window::folder_pane::PanePage::Landing) {
            let selected_drives = self.selected_drive_tiles();
            if !selected_drives.is_empty() {
                self.update_details_pane_for_drives(&selected_drives);
                return;
            }
        }
        let selection = match pane.hovered() {
            Some(hovered) => vec![hovered],
            None => self.folder_pane().model().selected_items(),
        };
        let Some(folder_uri) = self.current_uri() else {
            return;
        };
        let folder_item_count = self.shown_item_count();
        // Only an SMB folder's picture needs the Network list, and the pane
        // follows every change of the selection.
        let network = if is_smb_location(&folder_uri) {
            self.network_locations()
        } else {
            Vec::new()
        };
        let locations = self.imp().locations.borrow();
        let mut content = details_pane::pane_content(&PaneFacts {
            selection: &selection,
            folder_uri: &folder_uri,
            folder_item_count,
            locations: &locations,
            network: &network,
            condensed_dates: pane.options().condensed_dates,
            preview_rules: PreviewRules {
                // A recent item or a search result is judged by its own
                // location too, as its thumbnail is.
                remote: self.is_remote_folder(&folder_uri)
                    || selection.iter().any(|item| {
                        let entry = item.entry();
                        self.is_remote_folder(&entry.uri)
                            || entry
                                .meta
                                .recent_target
                                .as_deref()
                                .is_some_and(|target| self.is_remote_folder(target))
                    }),
                remote_previews: self
                    .context()
                    .settings_data()
                    .preferences
                    .view_options
                    .remote_previews,
            },
        });
        // One item is named as the file list names it (VIEW-069).
        if let [item] = selection.as_slice() {
            let entry = item.entry();
            if content.name == entry.name {
                let extensions = self.file_name_extensions();
                shown_name(&entry.name, shows_whole(entry), extensions).clone_into(&mut content.name);
            }
        }
        pane.set_content(&content);
    }

    /// Shows rich drive/volume details in the Details pane when one or more
    /// drive or network tiles are selected on This PC.
    fn update_details_pane_for_drives(&self, uris: &[String]) {
        use crate::icons::{Art, Icon};
        use crate::volumes::VolumeKind;

        let places = self.places();
        let network = self.network_locations();
        let details: Vec<details_pane::DriveDetail> = uris
            .iter()
            .map(|uri| {
                let row = places
                    .drives
                    .iter()
                    .chain(places.cloud_volumes.iter())
                    .find(|row| row.uri() == Some(uri.as_str()));
                let net = network.iter().find(|loc| loc.uri == *uri);
                let (label, kind_label, art) = if let Some(row) = row {
                    let (kind_label, art) = match row.kind {
                        VolumeKind::Cloud => (
                            ox_core::i18n::gettext("Cloud storage"),
                            Art::Glyph(Icon::Organization),
                        ),
                        VolumeKind::Device => (ox_core::i18n::gettext("Device"), Art::Glyph(Icon::Phone)),
                        VolumeKind::Drive => {
                            (ox_core::i18n::gettext("Local Disk"), Art::Glyph(Icon::HardDrive))
                        }
                    };
                    (row.label.clone(), kind_label, art)
                } else if let Some(net) = net {
                    (
                        net.label.clone(),
                        ox_core::i18n::gettext("Network location"),
                        Art::Glyph(Icon::Organization),
                    )
                } else {
                    (
                        uri.clone(),
                        ox_core::i18n::gettext("Local Disk"),
                        Art::Glyph(Icon::HardDrive),
                    )
                };
                let cap = super::landing::cached_capacity(uri);
                details_pane::DriveDetail {
                    label,
                    uri: uri.clone(),
                    kind_label,
                    art,
                    filesystem: None,
                    size: cap.map(|c| c.size),
                    free: cap.map(|c| c.free),
                    read_only: false,
                }
            })
            .collect();

        self.details_pane()
            .set_content(&details_pane::drive_pane_content(&details));

        // For a single selected drive, fetch filesystem type / fresh capacity /
        // read-only status asynchronously without blocking the GTK main thread.
        if let [single] = details.as_slice() {
            let mut enriched = single.clone();
            let target_uri = single.uri.clone();
            let window = self.downgrade();
            glib::spawn_future_local(async move {
                let file = gio::File::for_uri(&target_uri);
                let Ok(info) = file
                    .query_filesystem_info_future(
                        "filesystem::type,filesystem::size,filesystem::free,filesystem::readonly",
                        glib::Priority::DEFAULT,
                    )
                    .await
                else {
                    return;
                };
                if let Some(fs_type) = info.attribute_string("filesystem::type") {
                    enriched.filesystem = Some(fs_type.to_string());
                }
                if info.has_attribute("filesystem::size") && info.has_attribute("filesystem::free") {
                    let size = info.attribute_uint64("filesystem::size");
                    let free = info.attribute_uint64("filesystem::free");
                    if size > 0 {
                        enriched.size = Some(size);
                        enriched.free = Some(free.min(size));
                    }
                }
                if info.has_attribute("filesystem::readonly") {
                    enriched.read_only = info.boolean("filesystem::readonly");
                }
                let Some(window) = window.upgrade() else {
                    return;
                };
                if window.details_pane().is_visible()
                    && window.folder_pane().page() == Some(crate::window::folder_pane::PanePage::Landing)
                    && window.selected_drive_tiles().as_slice() == [target_uri.as_str()]
                {
                    window
                        .details_pane()
                        .set_content(&details_pane::drive_pane_content(&[enriched]));
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reload changes every file's metadata in place, keeping the
    /// selection, and an explicit selection afterwards still saves at once.
    #[gtk::test]
    fn a_large_metadata_reload_keeps_the_selection() {
        use crate::folder_view::{item::FileItem, reconcile};
        use crate::test_support::harness::{Fixture, TestWindow};

        let fixture = Fixture::with_files(1024);
        let test = TestWindow::open(&fixture.uri());
        let model = test.window.folder_model();
        model.select_only(0);
        let selected = model.selected_uris();
        let active = test.window.imp().session.borrow().active_id().unwrap();
        let store = test.window.tab_store(active).unwrap();
        let entries: Vec<_> = store
            .iter::<FileItem>()
            .map(|item| {
                let mut entry = item.unwrap().entry().clone();
                entry.size = Some(entry.size.unwrap_or_default() + 1);
                entry
            })
            .collect();

        test.window.change_model(|| {
            reconcile::update_in_place(&store, entries);
            test.window.change_model(|| model.select_uris(&selected));
        });

        assert_eq!(model.selected_uris(), selected);
        model.select_only(1);
        assert_eq!(
            test.window.imp().session.borrow().active().unwrap().selected,
            model.selected_uris(),
            "an explicit selection still saves immediately"
        );
    }

    /// parity: SEL-017
    #[test]
    fn removal_selects_the_next_item_or_the_one_before() {
        assert_eq!(position_after_removal(6, &[1, 2]), Some(3));
        assert_eq!(position_after_removal(6, &[0, 5]), Some(4));
        assert_eq!(position_after_removal(6, &[4, 5]), Some(3));
        assert_eq!(position_after_removal(2, &[0, 1]), None);
        assert_eq!(position_after_removal(3, &[]), None);
    }
}
