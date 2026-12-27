// SPDX-License-Identifier: AGPL-3.0-only
//! Asking whether to run a program or script that is opened (OPEN-008).
//!
//! Dolphin asks "Open" or "Execute" when an executable file is opened.
//! Here that question is a choice in Settings ("Ask whether to run
//! programs and scripts"), off by default, so `OpenXplorer` keeps its rule
//! that opening never runs anything (OPEN-007): without the setting a
//! program opens in its viewer or editor, as before. There is no setting
//! that runs programs without asking. Running goes through the same
//! checks as dropping files on a program ([`super::file_drop`]): the
//! execute permission is checked again, a program on a share or a
//! removable drive asks again, and a script runs in the terminal.

use std::os::unix::fs::PermissionsExt;

use ox_core::entry::Entry;
use ox_core::network::local_path;

use super::file_drop::{query_program, ProgramKind, ProgramTarget};
use super::BrowserWindow;
use super::ButtonStyle;
use crate::dialog::Dialog;

/// MIME types that identify an AppImage executable bundle.
const APPIMAGE_CONTENT_TYPES: [&str; 2] = ["application/vnd.appimage", "application/x-iso9660-appimage"];

/// Returns whether `entry` is an AppImage package (by MIME type or `.AppImage`
/// extension).
fn is_appimage(entry: &Entry) -> bool {
    let by_mime = entry.content_type.as_deref().is_some_and(|ct| {
        APPIMAGE_CONTENT_TYPES
            .iter()
            .any(|appimage| gtk::gio::content_type_equals(ct, appimage))
    });
    let by_ext = entry.name.to_ascii_lowercase().ends_with(".appimage");
    by_mime || by_ext
}

/// What to do with an opened item that may be a program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RunChoice {
    /// Open it in its application, as any file.
    Open,
    /// Run it.
    Run(ProgramTarget),
    /// Do nothing.
    Cancel,
}

impl BrowserWindow {
    /// Whether to run `entry`, open it or do nothing: executable AppImages run
    /// directly (since they are self-contained application bundles with no
    /// viewer app), non-executable local AppImages offer to set `+x` and run,
    /// and other executables follow the "Ask whether to run programs and
    /// scripts" setting.
    pub(super) async fn run_or_open(&self, entry: &Entry) -> RunChoice {
        let appimage = is_appimage(entry);
        if !appimage && !self.context().settings_data().preferences.ask_to_run_programs {
            return RunChoice::Open;
        }
        if let Some(program) = query_program(entry).await {
            if appimage && !self.context().settings_data().preferences.ask_to_run_programs {
                return RunChoice::Run(program);
            }
            let message = ox_core::i18n::format_message(
                "“{name}” is a program or script. Run it, or open it in its application?",
                &[("name", &program.name)],
            );
            let dialog = Dialog::new(self, &ox_core::i18n::gettext("Run this program?"), &message);
            dialog.add_cancel_button();
            // Open is first and primary, so Enter never runs it by accident.
            let open = dialog.add_button(&ox_core::i18n::gettext("Open"), ButtonStyle::Accent);
            let run = dialog.add_button(&ox_core::i18n::gettext("Run"), ButtonStyle::Bordered);
            dialog.open();
            let answer = dialog.next_response().await;
            dialog.finish();
            return match answer {
                Some(choice) if choice == open => RunChoice::Open,
                Some(choice) if choice == run => RunChoice::Run(program),
                _ => RunChoice::Cancel,
            };
        }
        if appimage {
            return self.offer_make_appimage_executable(entry).await;
        }
        RunChoice::Open
    }

    /// When a local `.AppImage` is not marked executable yet, offers to add
    /// the user execute bit (`chmod u+x`) and run it immediately.
    async fn offer_make_appimage_executable(&self, entry: &Entry) -> RunChoice {
        let Some(path) = local_path(&entry.uri) else {
            return RunChoice::Open;
        };
        let Ok(metadata) = std::fs::metadata(&path) else {
            return RunChoice::Open;
        };
        if !metadata.is_file() {
            return RunChoice::Open;
        }
        let message = ox_core::i18n::format_message(
            "“{name}” is an AppImage without execute permission. Allow running it as a program?",
            &[("name", &entry.name)],
        );
        let dialog = Dialog::new(
            self,
            &ox_core::i18n::gettext("Allow executing AppImage?"),
            &message,
        );
        dialog.add_cancel_button();
        let allow = dialog.add_button(&ox_core::i18n::gettext("Allow and run"), ButtonStyle::Accent);
        dialog.open();
        let answer = dialog.next_response().await;
        dialog.finish();
        if answer != Some(allow) {
            return RunChoice::Cancel;
        }
        let mut perms = metadata.permissions();
        perms.set_mode(perms.mode() | 0o100);
        if let Err(error) = std::fs::set_permissions(&path, perms) {
            self.show_message(&error.to_string());
            return RunChoice::Cancel;
        }
        RunChoice::Run(ProgramTarget {
            uri: entry.uri.clone(),
            name: entry.name.clone(),
            kind: ProgramKind::Binary,
        })
    }
}
