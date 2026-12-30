// SPDX-License-Identifier: AGPL-3.0-only
//! What the running instance does for a command line, a launcher quick
//! action or a `FileManager1` request.
//!
//! Ports `command_line`, `show_windows`, `open_settings`, `quit_safely`
//! and `handle_reveal` of `OpenXplorer` in `v2.0.0:desktop/winspace.py`
//! (INT-004, INT-006, INT-007, INT-014, INT-017, INT-023, SET-002,
//! TAB-052).

use gtk::glib;
use gtk::prelude::*;
use ox_core::integration::{FileManagerMethod, FileManagerRequest};

use super::command_line::CommandRequest;
use super::state::{active_window, browser_windows_of, open_first_tab, open_window, AppState};
use super::AppAction;
use crate::app_context::AppContext;
use crate::settings_page::SettingsView;
use crate::window::{BrowserWindow, QUIT_WHILE_WRITING, WAIT_FOR_FORMAT};

/// True when `location` names an existing local directory that can open
/// directly as the window's first tab without first building This PC.
fn is_direct_local_folder(location: &str) -> bool {
    if location.starts_with("file:") {
        gtk::gio::File::for_uri(location)
            .path()
            .is_some_and(|path| path.is_dir())
    } else if !location.contains("://") && !location.starts_with("ox:") {
        std::path::Path::new(location).is_dir()
    } else {
        false
    }
}

impl AppState {
    /// Does what `request` asks.
    pub(super) fn run_command(&self, app: &gtk::Application, request: CommandRequest) -> glib::ExitCode {
        match request {
            CommandRequest::Quit => {
                let quit = self.quit_safely(app);
                return if quit {
                    glib::ExitCode::SUCCESS
                } else {
                    glib::ExitCode::FAILURE
                };
            }
            CommandRequest::Background => {
                // Keep the process pre-warmed in the background with no window open.
                let _ = std::env::set_current_dir("/");
                std::mem::forget(app.hold());
            }
            CommandRequest::FileManagerService => {
                self.context().desktop_integration().start_service_if_enabled();
            }
            CommandRequest::Select(files) => self.select(&files),
            CommandRequest::Windows => self.show_windows(app),
            CommandRequest::Settings => self.open_settings(app),
            CommandRequest::Split {
                locations,
                new_window,
            } => self.open_split(app, locations, new_window),
            CommandRequest::NewWindow(locations) => self.new_window_at(app, locations),
            CommandRequest::Open(locations) => self.open_in_active_window(app, locations),
            CommandRequest::Activate => self.activate(app),
        }
        glib::ExitCode::SUCCESS
    }

    /// `--select`: each file's folder opens with the file selected, as
    /// `FileManager1.ShowItems` does (INT-007).
    fn select(&self, files: &[String]) {
        let integration = self.context().desktop_integration();
        match FileManagerRequest::new(FileManagerMethod::ShowItems, files) {
            Ok(request) => {
                // A request the app cannot show was already reported in
                // the window that took it.
                let _ = integration.show_request(request);
            }
            Err(error) => glib::g_warning!(ox_core::LOG_DOMAIN, "--select: {error}"),
        }
    }

    /// Lists the open windows in the active one, or opens the first
    /// (`show_windows`).
    pub(super) fn show_windows(&self, app: &gtk::Application) {
        let window = active_window(app).unwrap_or_else(|| open_window(app, self.context(), None));
        window.present();
        window.show_open_windows();
    }

    /// Opens Settings in the active window, or in a new window when none
    /// is open (`open_settings`, SET-002).
    pub(super) fn open_settings(&self, app: &gtk::Application) {
        self.context().skin().ensure_secondary_rules();
        let window = active_window(app).unwrap_or_else(|| open_window(app, self.context(), None));
        window.present();
        window.open_settings(None::<SettingsView>);
    }

    /// `--new-window`: a window at the first location, or the configured
    /// startup folder, with the other locations as tabs (INT-006).
    fn new_window_at(&self, app: &gtk::Application, locations: Vec<String>) {
        if let Some(refusal) = self.context().updates().new_window_refusal() {
            report_in_active_window(app, &refusal);
            return;
        }
        let locations = resolve_external_home_launch(self.context(), locations);
        let mut locations = locations.into_iter();
        let window = open_window(app, self.context(), locations.next().as_deref());
        let rest: Vec<String> = locations.collect();
        if !rest.is_empty() {
            window.open_locations_as_tabs(rest);
        }
    }

    /// Locations from the command line or another app (NAV-042). With no
    /// window open, a direct local folder opens straight as the first tab
    /// without building and discarding This PC; files, shares and other
    /// targets fall back to `open_locations`. Otherwise they open in new
    /// tabs of the active window, or in a new window when Settings asks
    /// for that, so the tab in use stays where it is, as in Dolphin.
    pub(super) fn open_in_active_window(&self, app: &gtk::Application, locations: Vec<String>) {
        let locations = resolve_external_home_launch(self.context(), locations);
        let Some(window) = active_window(app) else {
            if let Some(first_folder) = locations
                .first()
                .filter(|uri| is_direct_local_folder(uri))
                .cloned()
            {
                let window = open_window(app, self.context(), Some(&first_folder));
                let rest: Vec<String> = locations.into_iter().skip(1).collect();
                if !rest.is_empty() {
                    window.open_locations_as_tabs(rest);
                }
                return;
            }
            open_window(app, self.context(), None).open_locations(locations);
            return;
        };
        if self
            .context()
            .settings_data()
            .preferences
            .external_folders_in_new_window
        {
            self.new_window_at(app, locations);
            return;
        }
        window.present();
        window.open_locations_as_tabs(locations);
    }

    /// Quit `OpenXplorer`: every window closes and the Show in folder
    /// service stops, unless an update is installing or a window writes
    /// files (`quit_safely`, TAB-052). Returns whether the application
    /// quits.
    pub(super) fn quit_safely(&self, app: &gtk::Application) -> bool {
        if let Some(refusal) = self.context().updates().quit_refusal() {
            report_in_every_window(app, &refusal);
            return false;
        }
        // Nor a format, which cannot be cancelled (DEV-012).
        if self.context().formats_a_drive() {
            report_in_every_window(app, ox_core::i18n::gettext_static(WAIT_FOR_FORMAT));
            return false;
        }
        // Data safety: Quit never cuts off a write, in any window.
        if browser_windows_of(app).any(|window| window.has_running_write()) {
            report_in_every_window(app, QUIT_WHILE_WRITING);
            return false;
        }
        // SET-010: one question for every window with several tabs, then
        // Quit again, so the windows close without asking each.
        let asking: Vec<BrowserWindow> = browser_windows_of(app)
            .filter(BrowserWindow::asks_before_closing_tabs)
            .collect();
        if let Some(parent) = active_window(app).filter(|_| !asking.is_empty()) {
            let app = app.clone();
            glib::spawn_future_local(async move {
                if parent.confirm_quit_with_tabs(&asking).await {
                    app.activate_action(AppAction::Quit.name(), None);
                }
            });
            return false;
        }
        for window in app.windows() {
            window.close();
        }
        if !app.windows().is_empty() {
            return false;
        }
        self.context().desktop_integration().stop_file_manager_service();
        app.quit();
        true
    }
}

/// Shows a `FileManager1` request in the active window, or a new one
/// (`handle_reveal`): the caller's startup ID first, so the desktop lets
/// the window take focus (INT-023), then the folders or items. When
/// Settings opens folders from other apps in a new window (NAV-042), the
/// request gets a window of its own, unless an update forbids another
/// window now (UPD-005), when it goes to the active window as before.
pub(super) fn show_file_manager_request(
    app: &gtk::Application,
    context: &AppContext,
    request: &FileManagerRequest,
    startup_id: &str,
) {
    let in_new_window = context.settings_data().preferences.external_folders_in_new_window
        && context.updates().new_window_refusal().is_none();
    if in_new_window {
        show_in_new_window(app, context, request, startup_id);
        return;
    }
    let window = active_window(app).unwrap_or_else(|| open_window(app, context, None));
    raise_for_caller(&window, window_token(&window, request, startup_id));
    window.show_file_manager_request(request);
}

/// The caller's token for `window` itself. A token lets one window take
/// focus: `ShowItemProperties` asks for a Properties window, which opens a
/// moment later, so that window takes it and `window` none.
fn window_token<'a>(window: &BrowserWindow, request: &FileManagerRequest, startup_id: &'a str) -> &'a str {
    let is_properties = request.method() == ox_core::integration::FileManagerMethod::ShowItemProperties;
    if is_properties && !startup_id.is_empty() {
        window.hand_startup_id_to_properties(startup_id);
        return "";
    }
    startup_id
}

/// Opens a window whose tabs are the request's, with the items selected
/// and scrolled to, raises it for the caller and then shows the
/// Properties a `ShowItemProperties` request asks for. It begins split,
/// with the request's pane in front, when Settings opens new windows in
/// split view. A window never opens empty: when none of the request's tabs opens, it shows the
/// startup folder, with the reason in its message line.
fn show_in_new_window(
    app: &gtk::Application,
    context: &AppContext,
    request: &FileManagerRequest,
    startup_id: &str,
) {
    let window = BrowserWindow::new(app, context);
    window.open_request_tabs(request);
    if window.tab_count() == 0 {
        open_first_tab(&window, context, None);
    } else if let Some(warning) = context.settings_warning() {
        window.show_message(&warning);
    }
    // Like any new window, it begins split when Settings asks (VIEW-059).
    if context.settings_data().preferences.begin_in_split_view {
        if let Err(error) = window.begin_split_keeping_front() {
            window.show_message(&error.to_string());
        }
    }
    raise_for_caller(&NewWindow(&window), window_token(&window, request, startup_id));
    window.open_request_properties(request);
}

/// A window raised for another program: the two steps whose order
/// decides whether the desktop lets it take focus.
trait RaisedWindow {
    /// Hands over the caller's startup ID (an xdg-activation token on
    /// Wayland, a startup-notification ID on X11).
    fn take_startup_id(&self, startup_id: &str);
    /// Shows the window in front.
    fn raise(&self);
}

impl RaisedWindow for BrowserWindow {
    fn take_startup_id(&self, startup_id: &str) {
        self.set_startup_id(startup_id);
    }

    fn raise(&self) {
        self.present();
    }
}

/// A window not shown yet: raising it shows it for the first time, at the
/// saved size.
struct NewWindow<'a>(&'a BrowserWindow);

impl RaisedWindow for NewWindow<'_> {
    fn take_startup_id(&self, startup_id: &str) {
        self.0.set_startup_id(startup_id);
    }

    fn raise(&self) {
        self.0.present_as_new_window();
    }
}

/// Gives `window` the caller's startup ID before it is presented, so
/// GNOME's focus-stealing prevention lets it come to the front (INT-023).
fn raise_for_caller(window: &impl RaisedWindow, startup_id: &str) {
    if !startup_id.is_empty() {
        window.take_startup_id(startup_id);
    }
    window.raise();
}

/// Shows `message` in the active window, if there is one.
fn report_in_active_window(app: &gtk::Application, message: &str) {
    if let Some(window) = active_window(app) {
        window.show_message(message);
    }
}

/// Shows `message` in every browser window (`broadcast('notice')`).
fn report_in_every_window(app: &gtk::Application, message: &str) {
    for window in browser_windows_of(app) {
        window.show_message(message);
    }
}

/// Desktop shortcuts such as GNOME/Zorin's `Super+E` (`media-keys home`)
/// launch the default file manager with the user's home directory URI
/// (`file:///home/<user>`). When the user has configured a startup location in
/// Settings (such as `This PC`, the default), honour that configured startup
/// location so every desktop entry point opens where Settings asks.
///
/// Navigating to Home from inside the app does not pass through here, and
/// opening any other folder (e.g. `~/Downloads`) is left untouched.
fn resolve_external_home_launch(context: &AppContext, locations: Vec<String>) -> Vec<String> {
    if locations.len() == 1 {
        let home_uri = ox_core::location::file_uri(&glib::home_dir());
        if ox_core::location::same_location(&locations[0], &home_uri) {
            return vec![super::state::startup_location(context)];
        }
    }
    locations
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::{raise_for_caller, RaisedWindow};

    /// Records the steps it is asked to take.
    #[derive(Default)]
    struct RecordedWindow(RefCell<Vec<String>>);

    impl RaisedWindow for RecordedWindow {
        fn take_startup_id(&self, startup_id: &str) {
            self.0.borrow_mut().push(format!("startup ID {startup_id}"));
        }

        fn raise(&self) {
            self.0.borrow_mut().push("present".to_owned());
        }
    }

    /// The caller's startup ID reaches the window before it is presented;
    /// without one the window is only presented.
    ///
    /// parity: INT-023
    #[test]
    fn the_startup_id_comes_before_the_window_is_presented() {
        let window = RecordedWindow::default();
        raise_for_caller(&window, "caller_TIME42");
        assert_eq!(*window.0.borrow(), ["startup ID caller_TIME42", "present"]);

        let window = RecordedWindow::default();
        raise_for_caller(&window, "");
        assert_eq!(*window.0.borrow(), ["present"]);
    }
}
