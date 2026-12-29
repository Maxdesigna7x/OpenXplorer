// SPDX-License-Identifier: AGPL-3.0-only
//! Staying loaded for a while after the last window closes, so the next
//! one opens at once.
//!
//! Windows Explorer's process outlives its windows. A new process of ours
//! spends most of a start on what the next one needs again: loading GTK,
//! reading its theme, starting the graphics driver, finding fonts. So
//! while Settings ▸ General ▸ Start up ▸ "Keep `OpenXplorer` ready"
//! (`stayReady`) is on, the application ends [`STAY_READY`] after its last
//! window closed rather than at once; a launch or a Show in folder request
//! meanwhile gets its window from it, and the wait starts over when that
//! one closes.
//!
//! Without a window the process gives up what it may stand in the way of:
//!
//! - It leaves the folder it was started in, which could be on a drive to
//!   eject.
//! - Its run counts as ended ([`crate::crash_guard`]), so a session that
//!   ends by killing it is no crash.
//! - It ends once an upgrade replaced it, so the next launch is the new
//!   version, and nobody is asked to restart an app they do not see.
//!
//! A process started from a terminal ends with its last window, as the
//! shell, or a script, waits for it.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gio, glib};

use crate::app_context::AppContext;

/// Written by Flatpak inside the sandbox of a running app once a newer
/// version of it is installed.
const FLATPAK_UPDATED: &str = "/app/.updated";

/// Keeps `app` permanently loaded in the background after its last window
/// closes while `stay_ready` is enabled, so subsequent launches open at once.
///
/// The background hold is released immediately if:
/// - the user disables `stay_ready` in Settings,
/// - `Installed::watch` detects that the binary/AppImage/Flatpak was upgraded,
/// - or `app.quit()` (`--quit`) is invoked.
pub(super) fn follow(app: &gtk::Application, context: &AppContext) {
    if has_terminal() {
        return;
    }
    let installed = Installed::of_this_process();
    let hold: Rc<RefCell<Option<gio::ApplicationHoldGuard>>> = Rc::default();
    let sync_hold = {
        let hold = Rc::clone(&hold);
        move |app: &gtk::Application, context: &AppContext| {
            let want = should_stay_ready(context);
            let mut slot = hold.borrow_mut();
            if want && slot.is_none() {
                *slot = Some(app.hold());
            } else if !want && slot.is_some() {
                slot.take();
                app.set_inactivity_timeout(0);
            }
        }
    };
    // Acquire hold at startup if enabled so `--background` or post-close stays resident.
    sync_hold(app, context);
    app.connect_window_added(glib::clone!(
        #[weak]
        context,
        #[strong]
        sync_hold,
        move |app, _| {
            sync_hold(app, &context);
        }
    ));
    let watches: RefCell<Vec<gio::FileMonitor>> = RefCell::default();
    app.connect_window_removed({
        let hold = Rc::clone(&hold);
        move |app, _| {
            if !app.windows().is_empty() || hold.borrow().is_none() {
                return;
            }
            if installed.is_replaced() {
                end_when_unused(app, &hold);
                return;
            }
            // Nothing the app opens is relative to its own folder: launches
            // send theirs along.
            let _ = std::env::set_current_dir("/");
            if watches.borrow().is_empty() {
                watches.replace(installed.watch(app, Rc::clone(&hold)));
            }
        }
    });
    context.connect_places_changed(glib::clone!(
        #[weak]
        app,
        #[weak]
        context,
        move || {
            sync_hold(&app, &context);
        }
    ));
}

/// Whether the application should stay permanently resident in the background
/// after its last window closes.
fn should_stay_ready(context: &AppContext) -> bool {
    context.settings_data().preferences.stay_ready
}

/// Ends `app` now if nothing uses it, else as soon as nothing does, such
/// as the clipboard it still serves.
fn end_when_unused(app: &gtk::Application, hold: &Rc<RefCell<Option<gio::ApplicationHoldGuard>>>) {
    app.set_inactivity_timeout(0);
    hold.borrow_mut().take();
}

/// Whether the process was started from a terminal.
fn has_terminal() -> bool {
    std::fs::File::open("/dev/tty").is_ok()
}

/// The files that tell whether this process still is the installed app.
#[derive(Debug)]
struct Installed {
    /// The program, and the `AppImage` it came in.
    programs: Vec<PathBuf>,
    /// The program's own file was already gone at the start.
    unknown: bool,
}

impl Installed {
    fn of_this_process() -> Self {
        let program = std::env::current_exe().ok();
        let image = std::env::var_os("APPIMAGE").map(PathBuf::from);
        let programs: Vec<PathBuf> = program.into_iter().chain(image).collect();
        Self {
            unknown: programs.is_empty(),
            programs,
        }
    }

    /// Whether an upgrade has replaced or removed the program since the
    /// process started.
    fn is_replaced(&self) -> bool {
        // Linux names a replaced program's old file "… (deleted)".
        let now = std::env::current_exe().ok();
        self.unknown
            || now.as_ref() != self.programs.first()
            || self.programs.iter().any(|program| !program.exists())
            || std::path::Path::new(FLATPAK_UPDATED).exists()
    }

    /// Ends `app` once an upgrade replaces the program while no window is
    /// open.
    fn watch(
        &self,
        app: &gtk::Application,
        hold: Rc<RefCell<Option<gio::ApplicationHoldGuard>>>,
    ) -> Vec<gio::FileMonitor> {
        let flatpak = std::path::Path::new("/.flatpak-info")
            .exists()
            .then(|| PathBuf::from(FLATPAK_UPDATED));
        self.programs
            .iter()
            .cloned()
            .chain(flatpak)
            .filter_map(|path| {
                let monitor = gio::File::for_path(path)
                    .monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
                    .ok()?;
                monitor.connect_changed(glib::clone!(
                    #[weak]
                    app,
                    #[strong]
                    hold,
                    move |_, _, _, _| {
                        if app.windows().is_empty() {
                            end_when_unused(&app, &hold);
                        }
                    }
                ));
                Some(monitor)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use ox_core::settings::PreferencesUpdate;

    use super::*;
    use crate::test_support::harness::{Fixture, TestWindow};

    #[gtk::test]
    fn the_wait_after_the_last_window_follows_the_setting() {
        let fixture = Fixture::standard();
        let test = TestWindow::open(&fixture.uri());
        assert!(should_stay_ready(&test.context), "on by default");
        test.context.remember_preferences(PreferencesUpdate {
            stay_ready: Some(false),
            ..PreferencesUpdate::default()
        });
        crate::test_support::harness::wait_until("resident mode disabled", || {
            !should_stay_ready(&test.context)
        });
    }

    #[test]
    fn a_program_is_replaced_once_its_file_is_gone() {
        let mut installed = Installed::of_this_process();
        assert!(!installed.is_replaced(), "{installed:?}");
        let image = tempfile::NamedTempFile::new().expect("a temporary file");
        installed.programs.push(image.path().to_owned());
        assert!(!installed.is_replaced());
        drop(image);
        assert!(installed.is_replaced());
    }
}
