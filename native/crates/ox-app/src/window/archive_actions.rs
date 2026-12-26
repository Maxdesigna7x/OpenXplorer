// SPDX-License-Identifier: AGPL-3.0-only
//! ZIP archives in the window: the archive browser, Extract all…, Extract
//! here and Compress to ZIP file.
//!
//! Ports `archiveDialog`, the `extractDialog` flow after its dialog and
//! the `isZipEntry` item of `entryMenu` in `v2.0.0:desktop/ui/app.js`: opening a
//! ZIP browses it (ARC-002), Extract all… asks where (ARC-009) and runs
//! the extraction with the transfer panel and Cancel (ARC-011), then
//! shows the result in the tab that asked, or a new tab. Extract here
//! (ARC-025) and Compress to ZIP file (ARC-023) come from the Dolphin
//! baseline. One archive operation runs at a time per window, and every
//! write goes through the previous-versions write guard (ARC-020).

use std::rc::Rc;
use std::sync::Arc;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};
use ox_core::archive::{
    lift_single_folder, ArchiveError, CompressionRequest, CreatedArchive, ExtractionRequest,
    GioArchiveOpener, GioExtractionOutput, ZipCompressor, ZipExtractor,
};
use ox_core::entry::Entry;
use ox_core::gio_node::GioNode;
use ox_core::integration::Activation;
use ox_core::location::{is_archive_location, is_smb_server, parent_location, ItemKind};
use ox_core::ops::CreatedItem;
use ox_core::transfer::{Cancellation, Node, NodeFactory};
use ox_core::versions::snapshot_location;

use crate::archive_view::{
    archive_browser, archive_dialog, compressed_file_name, compression_failure_text, extract_dialog,
    extraction_failure_text, extraction_success_text, unique_folder_names, ArchiveDialogActions,
    ArchiveTarget, ExtractDialogSetup, COMPRESSION_STOPPED, EXTRACTION_STOPPED, TAR_ENDING, ZIP_ENDING,
};
use crate::locations::Page;

use super::actions::plain_action;
use super::session::TabId;
use super::transfer_panel::TransferKind;
use super::window_action::WindowAction;
use super::BrowserWindow;

/// Shown when an archive operation is asked for while one runs.
pub(super) const OPERATION_RUNNING: &str =
    crate::i18n::message_id("Finish the current file operation before extracting.");
/// The panel's first label of an extraction.
const PREPARING: &str = crate::i18n::message_id("Preparing extraction…");
/// The panel's first label of a compression.
const PREPARING_COMPRESSION: &str = crate::i18n::message_id("Preparing compression…");

impl BrowserWindow {
    /// Adds the archive actions.
    pub(super) fn install_archive_actions(&self) {
        self.add_action_entries([
            plain_action(WindowAction::ExtractAll, |window| {
                if let Some(archive) = window.selected_archive() {
                    window.open_extract_dialog(&archive);
                }
            }),
            plain_action(WindowAction::ExtractHere, BrowserWindow::extract_here),
            plain_action(WindowAction::CompressToZip, |window| {
                window.compress_selection(ZIP_ENDING);
            }),
            plain_action(WindowAction::CompressToSevenZip, |window| {
                window.compress_selection(".7z")
            }),
            plain_action(WindowAction::CompressToTar, |window| {
                window.compress_selection(TAR_ENDING);
            }),
            plain_action(WindowAction::CompressTo, BrowserWindow::ask_compress_to),
        ]);
    }

    /// Enables the archive commands for what is selected and where.
    pub(super) fn update_archive_actions(&self) {
        for (action, refusal) in self.archive_command_refusals() {
            self.set_action_enabled(action, refusal.is_none());
        }
        self.show_extract_button();
    }

    /// Shows Extract all in the command bar, as Explorer does, while one
    /// ZIP is selected or the tab shows the inside of one.
    pub(super) fn show_extract_button(&self) {
        self.command_bar()
            .show_extract_all(self.selected_archive().is_some());
    }

    /// Why the archive command `action` is disabled, when it is one.
    pub(super) fn archive_refusal(&self, action: WindowAction) -> Option<&'static str> {
        self.archive_command_refusals()
            .into_iter()
            .find(|(command, _)| *command == action)
            .and_then(|(_, refusal)| refusal)
    }

    /// Each archive command with why it is disabled, `None` when it is
    /// enabled: the one rule both the enabled state and the explanation
    /// come from.
    fn archive_command_refusals(&self) -> [(WindowAction, Option<&'static str>); 6] {
        let busy = self
            .is_writing_files()
            .then_some("Wait for the running file operation to finish.");
        let no_archive = self
            .selected_archive()
            .is_none()
            .then_some("Select one ZIP archive.");
        let nothing_selected =
            (self.folder_pane().model().summary().count == 0).then_some("Select the items to compress.");
        let read_only = !self
            .current_uri()
            .is_some_and(|uri| self.is_writable_folder(&uri));
        let read_only = read_only.then_some("This folder is read-only.");
        [
            (WindowAction::ExtractAll, busy.or(no_archive)),
            (WindowAction::ExtractHere, busy.or(no_archive).or(read_only)),
            (
                WindowAction::CompressToZip,
                busy.or(nothing_selected).or(read_only),
            ),
            (
                WindowAction::CompressToSevenZip,
                busy.or(nothing_selected).or(read_only),
            ),
            (
                WindowAction::CompressToTar,
                busy.or(nothing_selected).or(read_only),
            ),
            (WindowAction::CompressTo, busy.or(nothing_selected).or(read_only)),
        ]
    }

    /// The one selected item, when it is a ZIP archive, else the ZIP the
    /// tab shows the inside of (ARC-026). A ZIP inside a ZIP is not one
    /// here: it has no file of its own to extract.
    fn selected_archive(&self) -> Option<ArchiveTarget> {
        let model = self.folder_pane().model();
        let one = if model.selected_count() == 1 {
            model
                .first_selected()
                .and_then(|pos| model.item(pos))
                .and_then(|item| {
                    (!is_archive_location(&item.entry().uri))
                        .then(|| archive_target(item.entry()))
                        .flatten()
                })
        } else {
            None
        };
        one.or_else(|| self.shown_zip())
    }

    /// True for a folder the user may write into: not a page, a server
    /// listing or a previous version (`writableLocation`).
    fn is_writable_folder(&self, uri: &str) -> bool {
        is_writable_location(uri, &self.imp().locations.borrow().snapshot_roots)
    }

    /// Opens the ZIP `entry` in the archive browser (ARC-002, ARC-003).
    pub(super) fn open_archive(&self, entry: &Entry) {
        let Some(archive) = archive_target(entry) else {
            return;
        };
        let shown_path = self.imp().locations.borrow().display_location(&archive.uri);
        let browser = archive_browser();
        let actions = ArchiveDialogActions {
            extract_all: Box::new(glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[strong]
                archive,
                move || window.open_extract_dialog(&archive)
            )),
            open_externally: Box::new(glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[strong(rename_to = uri)]
                archive.uri,
                move || window.open_externally(&uri)
            )),
            open_copy: Rc::new(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |uri: String| {
                    window.open_externally(&uri);
                    if let Some(path) = gio::File::for_uri(&uri).path() {
                        super::zip_folder::remove_copy_later(path);
                    }
                }
            )),
        };
        let frame = archive_dialog(&archive, browser, &shown_path, actions);
        self.present_window_dialog(&frame);
    }

    /// Opens `uri` in the desktop's application for its type: an archive
    /// in the archive manager, a member's private copy in its viewer.
    /// `OpenXplorer` is never chosen, even when it is the default for
    /// ZIPs: asking the desktop for the default would reopen the archive
    /// here (ARC-021).
    pub(super) fn open_externally(&self, uri: &str) {
        let uri = uri.to_owned();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let opened = window
                    .context()
                    .open_uri_in_application(uri, window.upcast_ref())
                    .await;
                if let Err(message) = opened {
                    window.show_message(&message);
                }
            }
        ));
    }

    /// True when no write runs in this window, no update waits for its
    /// restart and no drive is formatted; otherwise says why, as one
    /// operation runs at a time (OPS-024) and writes wait for the restart
    /// (UPD-006) and the format (DEV-012).
    pub(super) fn may_start_archive_operation(&self) -> bool {
        match self.archive_operation_refusal() {
            Some(refusal) => {
                self.show_message(&refusal);
                false
            }
            None => true,
        }
    }

    /// Why an archive operation cannot start now (see
    /// [`Self::may_start_archive_operation`]), or `None` when it can.
    pub(super) fn archive_operation_refusal(&self) -> Option<String> {
        if self.is_writing_files() {
            return Some(ox_core::i18n::gettext_static(OPERATION_RUNNING).to_owned());
        }
        self.write_refusal()
    }

    /// Asks where to extract `archive` (Extract all…).
    fn open_extract_dialog(&self, archive: &ArchiveTarget) {
        if !self.may_start_archive_operation() {
            return;
        }
        let default_destination = self.default_extraction_folder(&archive.uri);
        let shown_destination = self
            .imp()
            .locations
            .borrow()
            .display_location(&default_destination);
        let roots = self.imp().locations.borrow().snapshot_roots.clone();
        let setup = ExtractDialogSetup {
            default_destination,
            shown_destination,
            inspector: self.zip_extractor(),
            is_writable: Box::new(move |uri| is_writable_location(uri, &roots)),
        };
        let origin = self.imp().session.borrow().active_id();
        let external_uri = archive.uri.clone();
        let frame = extract_dialog(
            archive,
            setup,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[strong]
                archive,
                move |choice| window.extract_archive(&archive, choice, origin)
            ),
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || window.open_externally(&external_uri)
            ),
        );
        self.present_window_dialog(&frame);
    }

    /// The folder Extract all… suggests: the archive's own folder when it
    /// is writable, else Downloads, else the home folder.
    fn default_extraction_folder(&self, archive_uri: &str) -> String {
        let parent = parent_location(archive_uri).filter(|parent| self.is_writable_folder(parent));
        if let Some(parent) = parent {
            return parent;
        }
        let downloads = self
            .context()
            .known_folders()
            .into_iter()
            .find(|place| place.known_folder == Some(ox_core::places::KnownFolder::Downloads));
        downloads.map_or_else(|| self.imp().locations.borrow().home_uri(), |place| place.uri)
    }

    /// An extractor over GIO that the write guard protects (ARC-020).
    pub(super) fn zip_extractor(&self) -> ZipExtractor {
        let factory: NodeFactory = Arc::new(|uri: &str| Ok(Box::new(GioNode::new(uri)) as Box<dyn Node>));
        ZipExtractor::new(Arc::new(GioArchiveOpener), factory, Arc::new(GioExtractionOutput))
            .with_write_guard(self.context().previous_versions().write_guard())
    }

    /// Extract here: into a new folder beside the archive, named after it,
    /// or `<name> (2)` and so on while a name is taken; an archive holding
    /// one top-level folder gives that folder instead (ARC-025).
    fn extract_here(&self) {
        let (Some(archive), Some(folder)) = (self.selected_archive(), self.current_uri()) else {
            return;
        };
        if !self.may_start_archive_operation() {
            return;
        }
        let cancel = Cancellation::new();
        let label = ox_core::i18n::gettext_static(PREPARING);
        if !self.claim_transfer_panel(TransferKind::Archive, label, &cancel) {
            return;
        }
        self.update_archive_actions();
        let base_name = ox_core::archive::suggested_folder_name(&archive.name).unwrap_or_default();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let extracted = window
                    .extract_into_free_name(&archive, &folder, &base_name, &cancel)
                    .await;
                window.finish_archive_operation();
                // Windows Explorer says nothing after Cancel.
                if extracted.as_ref().is_err_and(ArchiveError::is_cancelled) {
                    return;
                }
                let outcome = extracted.map_err(|error| extraction_failure_text(&error));
                window.report_in_folder(
                    &folder,
                    outcome,
                    ox_core::i18n::gettext_static(EXTRACTION_STOPPED),
                );
            }
        ));
    }

    /// Extracts `archive` into `folder` under the first free name based on
    /// `base_name`; the extractor refuses a taken name without writing.
    async fn extract_into_free_name(
        &self,
        archive: &ArchiveTarget,
        folder: &str,
        base_name: &str,
        cancel: &Cancellation,
    ) -> Result<String, ArchiveError> {
        for name in unique_folder_names(base_name) {
            let request = ExtractionRequest {
                archive_uri: archive.uri.clone(),
                destination_uri: folder.to_owned(),
                folder_name: name,
            };
            let extractor = self.zip_extractor().with_progress(self.progress_reporter(cancel));
            self.describe_extraction(cancel, &request);
            match extractor.extract_in_background(request, cancel.clone()).await {
                Err(ArchiveError::DestinationExists) => {}
                Ok(extracted) => {
                    // A lone top-level folder becomes the output (ARC-025).
                    let lifted = gio::spawn_blocking(move || lift_single_folder(extracted)).await;
                    let lifted = lifted.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                    return Ok(extraction_success_text(&lifted));
                }
                Err(error) => return Err(error),
            }
        }
        Err(ArchiveError::DestinationExists)
    }

    /// Compress to ZIP file: the selection into a new ZIP in the folder,
    /// named after the first item (ARC-023).
    fn compress_selection(&self, ending: &'static str) {
        let selected = self.folder_pane().model().selected_items();
        let (Some(first), Some(folder)) = (selected.first(), self.current_uri()) else {
            return;
        };
        let uris: Vec<String> = selected.iter().map(|item| item.entry().uri.clone()).collect();
        let first_name = first.entry().name.clone();
        self.compress_items(uris, folder, first_name, ending);
    }

    /// Compresses `uris` into a new archive in `folder`, named after
    /// `first_name`, the first item's name, with `ending`: a ZIP for
    /// `.zip`, a plain TAR for `.tar`.
    pub(super) fn compress_items(
        &self,
        uris: Vec<String>,
        folder: String,
        first_name: String,
        ending: &'static str,
    ) {
        if !self.may_start_archive_operation() {
            return;
        }
        let cancel = Cancellation::new();
        let label = ox_core::i18n::gettext_static(PREPARING_COMPRESSION);
        if !self.claim_transfer_panel(TransferKind::Archive, label, &cancel) {
            return;
        }
        self.update_archive_actions();
        let origin = self.imp().session.borrow().active_id();
        let generation = self.imp().input_generation.get();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let created = window
                    .compress_into_free_name(uris, &folder, (&first_name, ending), &cancel)
                    .await;
                window.finish_archive_operation();
                match created {
                    Err(error) if error.is_cancelled() => {}
                    Err(error) => window.report_in_folder(
                        &folder,
                        Err(compression_failure_text(&error)),
                        ox_core::i18n::gettext_static(COMPRESSION_STOPPED),
                    ),
                    Ok(created) => window.conclude_compression(&created, &folder, (origin, generation)),
                }
            }
        ));
    }

    /// After Compress to › ZIP File or TAR File, as in Windows 11: Undo
    /// can take the new archive away again (to the Recycle Bin), and,
    /// when nothing the user did since would be disturbed, it is selected
    /// and renamed in place, as a new folder is; otherwise the folder is
    /// only listed again. `(origin, generation)` are the tab and the
    /// input count when the command was chosen.
    fn conclude_compression(
        &self,
        created: &CreatedArchive,
        folder: &str,
        (origin, generation): (Option<TabId>, u64),
    ) {
        let item = CreatedItem {
            uri: created.uri.clone(),
            kind: ItemKind::File,
        };
        let undisturbed = origin.is_some_and(|tab| self.is_undisturbed_since(generation, tab, folder));
        if undisturbed {
            self.rename_created(Ok(item));
        } else {
            self.context().record_operation(item.undo_record());
            self.reload_tabs_showing(folder);
        }
    }

    /// Compresses `uris` into `folder` under the first free archive name
    /// for `first_name` with `ending`; the compressor refuses a taken name
    /// without writing.
    async fn compress_into_free_name(
        &self,
        uris: Vec<String>,
        folder: &str,
        (first_name, ending): (&str, &str),
        cancel: &Cancellation,
    ) -> Result<CreatedArchive, ArchiveError> {
        for archive_name in compressed_file_name(first_name, ending) {
            let request = CompressionRequest {
                uris: uris.clone(),
                destination_uri: folder.to_owned(),
                archive_name,
            };
            let compressor = ZipCompressor::new()
                .with_write_guard(self.context().previous_versions().write_guard())
                .with_progress(self.progress_reporter(cancel));
            self.describe_compression(cancel, &request);
            match compressor.compress_in_background(request, cancel.clone()).await {
                Err(ArchiveError::ArchiveExists) => {}
                Ok(created) => return Ok(created),
                Err(error) => return Err(error),
            }
        }
        Err(ArchiveError::ArchiveExists)
    }

    /// Lists `folder` again, then shows a failed operation's message in the
    /// dialog titled `stopped_title`; success is not mentioned, as in
    /// Windows Explorer.
    pub(super) fn report_in_folder(
        &self,
        folder: &str,
        outcome: Result<String, String>,
        stopped_title: &str,
    ) {
        self.reload_tabs_showing(folder);
        if let Err(failure) = outcome {
            self.show_result_dialog(stopped_title, &failure);
        }
    }

    /// Hides the panel and enables the archive commands again.
    pub(super) fn finish_archive_operation(&self) {
        self.transfer_panel().finish();
        self.update_archive_actions();
    }
}

/// `entry` as an archive to act on, when it is a ZIP (`isZipEntry`).
fn archive_target(entry: &Entry) -> Option<ArchiveTarget> {
    let is_archive = Activation::for_entry(entry) == Ok(Activation::BrowseArchive);
    is_archive.then(|| ArchiveTarget {
        uri: entry.uri.clone(),
        name: entry.name.clone(),
    })
}

/// True for a location the user may extract into (`writableLocation`):
/// not a page, a server listing or a previous version.
fn is_writable_location(uri: &str, snapshot_roots: &[String]) -> bool {
    if is_archive_location(uri) {
        // A ZIP opened like a folder is read-only (ARC-026).
        return false;
    }
    let is_page = Page::from_uri(uri).is_some();
    let is_previous_version = snapshot_location(uri, snapshot_roots).is_some();
    !is_page && !is_smb_server(uri) && !is_previous_version
}
