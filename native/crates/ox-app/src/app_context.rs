// SPDX-License-Identifier: AGPL-3.0-only
//! What the windows of one application share: the skin, the settings file,
//! the standard folders, the network services (the keyring, sign-outs and
//! the network locations visited this session) and the way files are
//! opened.
//!
//! The Python app kept these on its `Gtk.Application` (`settings_store`,
//! `visited_network`, `launch_default` in `v2.0.0:desktop/winspace.py`) and
//! broadcast `environmentChanged` to every window. Here an [`AppContext`]
//! emits `places-changed`, which every window connects to, when a pin, a
//! saved share, a visited server, a standard folder ([`known_folders`]) or
//! a preference changes, and `layout-reset` when Settings restores the
//! default pane widths. The network services are [`network_places`]'s.
//! Every window shares the previous-versions service
//! ([`previous_versions`]), whose protection the file operations run with,
//! and the undo journal of the file operations ([`file_operations`]). It
//! also holds the search cache the windows share ([`search_cache`]), and
//! the application's [`Updates`] and [`DesktopIntegration`], so every
//! window shows the same update and integration state, and the drives
//! being formatted and the quick writes, which wait for each other in
//! every window ([`write_holds`]).

mod default_open;
mod desktop_bookmarks;
mod external_open;
mod file_operations;
mod known_folders;
mod network_places;
mod previous_versions;
mod recent_privacy;
mod saved_searches;
mod search_cache;
mod write_holds;

pub(crate) use default_open::add_to_desktop_history;
pub(crate) use recent_privacy::{desktop_recent_policy, RecentPolicy};
pub(crate) use write_holds::WriteHold;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use ox_core::entry::Entry;
use ox_core::folder_locations::FolderRelocation;
use ox_core::places::FolderLocations;
use ox_core::settings::{
    FolderTemplate, PreferencesUpdate, RecentEntry, Settings, SettingsData, SettingsError, ViewProperties,
    ViewScope,
};
use ox_core::versions::PreviousVersions;

use crate::integration::DesktopIntegration;
use crate::settings_store::{Change, Reply, SettingsStore};
use crate::theme::Skin;
use crate::update::Updates;

/// Emitted when the sidebar or the landing pages may list something else.
const PLACES_CHANGED: &str = "places-changed";

/// How long after one check at launch the next launch checks again: a
/// day, in seconds.
const UPDATE_CHECK_INTERVAL: u64 = 24 * 60 * 60;

/// Emitted when every window returns its sidebar and columns to their
/// default widths ("Reset sidebar and column widths" in Settings).
const LAYOUT_RESET: &str = "layout-reset";
/// Every folder's display style changed at once: applied to all folders
/// or reset.
const FOLDER_VIEWS_CHANGED: &str = "folder-views-changed";

/// Emitted when Undo or Redo would now do something else, so every window
/// relabels the commands.
const JOURNAL_CHANGED: &str = "journal-changed";

/// Emitted with a server's host and whether to clear its cached file
/// names, once Sign out of server finished (NET-022).
const SERVER_SIGNED_OUT: &str = "server-signed-out";

mod imp {
    use std::cell::{Cell, OnceCell, RefCell};
    use std::rc::Rc;
    use std::sync::{Arc, OnceLock};

    use gtk::glib::subclass::Signal;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use gtk::{gio, glib};
    use ox_core::folder_locations::FolderRelocation;
    use ox_core::ops::UndoJournal;
    use ox_core::places::Place;
    use ox_core::versions::PreviousVersions;

    use super::{FOLDER_VIEWS_CHANGED, JOURNAL_CHANGED, LAYOUT_RESET, PLACES_CHANGED, SERVER_SIGNED_OUT};
    use crate::integration::DesktopIntegration;
    use crate::network::NetworkServices;
    use crate::search::SearchCache;
    use crate::settings_store::SettingsStore;
    use crate::theme::Skin;
    use crate::update::Updates;

    /// Private state of [`super::AppContext`].
    #[derive(Debug, Default)]
    pub(crate) struct AppContext {
        /// The skin every window draws with.
        pub(super) skin: OnceCell<Skin>,
        /// The shared settings file and its queue of changes.
        pub(super) settings: OnceCell<Rc<SettingsStore>>,
        /// The keyring, the servers being signed out, the network
        /// locations browsed this session and the kernel's SMB mounts.
        pub(super) network: NetworkServices,
        /// Quick access rows of the standard folders, as last read from
        /// `user-dirs.dirs`.
        pub(super) known_folders: RefCell<Vec<Place>>,
        /// Reports changes of `user-dirs.dirs`, so the standard folders
        /// are read again; `None` where the file cannot be watched.
        pub(super) user_dirs_monitor: RefCell<Option<gio::FileMonitor>>,
        /// The number of the latest reading of `user-dirs.dirs` started; a
        /// reading that finishes after a newer one started is dropped.
        pub(super) latest_folder_reading: Cell<u64>,
        /// What Undo and Redo can do, shared by every window as Dolphin's
        /// undo manager is.
        pub(super) undo_journal: RefCell<UndoJournal>,
        /// The previous-versions service, whose read-only rule every file
        /// operation's worker asks, hence shared across threads.
        pub(super) previous_versions: OnceCell<Arc<PreviousVersions>>,
        /// The search cache and its index service.
        pub(super) search_cache: SearchCache,
        /// Shared in-memory + SQLite WAL folder tree cache for the sidebar and lookahead prefetch.
        pub(super) tree_cache: OnceCell<Arc<ox_core::tree_cache::TreeCache>>,
        /// The searches saved to the sidebar, as last read (SRCH-038).
        pub(super) saved_searches: RefCell<Vec<ox_core::search::SavedSearch>>,
        /// The number of the reading the saved searches come from; an
        /// older one that arrives later is dropped.
        pub(super) saved_searches_reading: Cell<u64>,
        /// Moves the standard folders (the Properties Location tab); a
        /// test replaces it with one over its own folders.
        pub(super) folder_relocation: RefCell<Option<Arc<FolderRelocation>>>,
        /// The application's updates, made on first use.
        pub(super) updates: OnceCell<Updates>,
        /// "Install updates without asking for a password", where this
        /// build has it, found on first use.
        pub(super) passwordless_updates: OnceCell<Option<ox_core::update::PasswordlessUpdates>>,
        /// The number of drives being formatted, which file writes wait
        /// for.
        pub(super) drives_formatting: Rc<Cell<u32>>,
        /// The number of writes running outside the operation panel,
        /// which formatting waits for.
        pub(super) held_writes: Rc<Cell<u32>>,
        /// The desktop integration, made on first use.
        pub(super) desktop_integration: OnceCell<DesktopIntegration>,
        /// The worker mirroring the pins into the desktop's places list,
        /// once the application turns it on (SIDE-013).
        pub(super) bookmarks_mirror:
            RefCell<Option<std::sync::mpsc::Sender<Vec<ox_core::settings::Bookmark>>>>,
        /// The pins as last mirrored there.
        pub(super) exported_pins: RefCell<Option<Vec<ox_core::settings::Bookmark>>>,
        /// The progress window of the running file operations, while one
        /// is open.
        pub(super) progress_window: RefCell<Option<crate::window::ProgressWindow>>,
        /// GNOME's privacy settings, which say what may be remembered of
        /// the files opened, when the desktop has them.
        pub(super) privacy: RefCell<Option<gtk::gio::Settings>>,
        /// In tests, the files that would have been opened.
        #[cfg(test)]
        pub(super) recorded_launches: RefCell<Option<Vec<String>>>,
        /// In tests that ask for it, the programs that would have run.
        #[cfg(test)]
        pub(super) recorded_runs: RefCell<Option<Vec<String>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for AppContext {
        const NAME: &'static str = "OxAppContext";
        type Type = super::AppContext;
    }

    impl ObjectImpl for AppContext {
        fn signals() -> &'static [Signal] {
            static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
            SIGNALS.get_or_init(|| {
                vec![
                    Signal::builder(PLACES_CHANGED).build(),
                    Signal::builder(LAYOUT_RESET).build(),
                    Signal::builder(FOLDER_VIEWS_CHANGED).build(),
                    Signal::builder(JOURNAL_CHANGED).build(),
                    Signal::builder(SERVER_SIGNED_OUT)
                        .param_types([String::static_type(), bool::static_type()])
                        .build(),
                ]
            })
        }
    }
}

glib::wrapper! {
    /// The state every window of one application shares.
    pub(crate) struct AppContext(ObjectSubclass<imp::AppContext>);
}

impl AppContext {
    /// Shares `skin` and the settings read at startup between windows, and
    /// the user's standard folders.
    pub(crate) fn new(skin: Skin, settings: Settings) -> Self {
        Self::with_folder_locations(skin, settings, FolderLocations::from_environment())
    }

    /// [`Self::new`] with the standard folders of `folder_locations`, so
    /// tests can move them without touching the user's own
    /// `user-dirs.dirs`.
    ///
    /// # Panics
    ///
    /// Never: a new object has no skin or settings yet.
    pub(crate) fn with_folder_locations(
        skin: Skin,
        settings: Settings,
        folder_locations: FolderLocations,
    ) -> Self {
        let context: Self = glib::Object::new();
        let imp = context.imp();
        imp.skin.set(skin).expect("a new AppContext has no skin yet");
        let versions = PreviousVersions::new(settings.directory());
        imp.previous_versions
            .set(Arc::new(versions))
            .expect("a new AppContext has no previous-versions service yet");
        let relocation = FolderRelocation::new(folder_locations.clone(), settings.directory().to_owned());
        imp.folder_relocation.replace(Some(Arc::new(relocation)));
        imp.settings
            .set(SettingsStore::new(settings))
            .expect("a new AppContext has no settings yet");
        let tree_cache_path = glib::user_cache_dir().join("winspace").join("tree-cache.sqlite");
        imp.tree_cache
            .set(ox_core::tree_cache::TreeCache::open(tree_cache_path))
            .expect("a new AppContext has no tree cache yet");
        context.watch_known_folders(folder_locations);
        context.read_saved_searches();
        context.follow_recent_privacy();
        context
    }

    /// Shared in-memory + SQLite WAL folder tree cache.
    pub(crate) fn tree_cache(&self) -> Arc<ox_core::tree_cache::TreeCache> {
        Arc::clone(
            self.imp()
                .tree_cache
                .get()
                .expect("AppContext::new is the only constructor and sets the tree cache"),
        )
    }

    /// The display skin shared by every window.
    pub(crate) fn skin(&self) -> &Skin {
        self.imp()
            .skin
            .get()
            .expect("AppContext::new is the only constructor and sets the skin")
    }

    fn settings(&self) -> &Rc<SettingsStore> {
        self.imp()
            .settings
            .get()
            .expect("AppContext::new is the only constructor and sets the settings")
    }

    /// The progress window of the running file operations, while one is
    /// open.
    pub(crate) fn progress_window(&self) -> Option<crate::window::ProgressWindow> {
        self.imp().progress_window.borrow().clone()
    }

    /// Records the open progress window, or that none is open.
    pub(crate) fn set_progress_window(&self, window: Option<&crate::window::ProgressWindow>) {
        self.imp().progress_window.replace(window.cloned());
    }

    /// The settings as last read or changed.
    pub(crate) fn settings_data(&self) -> SettingsData {
        self.settings().data()
    }

    /// The duration of folder zoom animations, if enabled.
    pub(crate) fn view_animation_ms(&self) -> Option<u32> {
        self.settings().view_animation_ms()
    }

    /// The duration of window resize animations, if enabled.
    pub(crate) fn resize_animation_ms(&self) -> Option<u32> {
        self.settings().resize_animation_ms()
    }

    /// The settings folder (`~/.config/winspace`).
    pub(crate) fn settings_directory(&self) -> PathBuf {
        self.settings().directory()
    }

    /// Moves the standard folders, for the Properties Location tab.
    ///
    /// # Panics
    ///
    /// Never: the constructor sets it.
    pub(crate) fn folder_relocation(&self) -> Arc<FolderRelocation> {
        let relocation = self.imp().folder_relocation.borrow();
        Arc::clone(
            relocation
                .as_ref()
                .expect("the constructor sets the folder relocation"),
        )
    }

    /// Moves the standard folders with `relocation` from now on.
    #[cfg(test)]
    pub(crate) fn use_folder_relocation(&self, relocation: FolderRelocation) {
        self.imp().folder_relocation.replace(Some(Arc::new(relocation)));
    }

    /// Looks for a newer release once a day, from the launch, unless
    /// Settings › About turned that off (UPD-001). `now` is the time in
    /// seconds since the Unix epoch; a last check in the future, after
    /// the clock was set back, does not hold the next one off.
    pub(crate) fn check_for_updates_if_due(&self, now: u64) {
        let preferences = self.settings_data().preferences;
        if !preferences.update_checks {
            return;
        }
        if crate::update::is_flatpak() {
            self.updates()
                .set_automatic_flatpak(preferences.install_updates_automatically);
            self.updates().check_automatically(None);
            return;
        }
        let checked_recently = preferences
            .update_checked_at
            .is_some_and(|last| last <= now && now - last < UPDATE_CHECK_INTERVAL);
        if checked_recently {
            return;
        }
        self.remember_preferences(PreferencesUpdate {
            update_checked_at: Some(now),
            ..PreferencesUpdate::default()
        });
        self.updates()
            .check_automatically(preferences.update_notice_dismissed);
    }

    /// The application's updates, shared by every window.
    pub(crate) fn updates(&self) -> &Updates {
        self.imp().updates.get_or_init(Updates::for_this_build)
    }

    /// Uses `updates` instead of this build's, for tests with a simulated
    /// GitHub and package manager.
    ///
    /// # Panics
    ///
    /// When the updates were used already.
    #[cfg(test)]
    pub(crate) fn use_updates(&self, updates: Updates) {
        self.imp()
            .updates
            .set(updates)
            .expect("the test sets the updates before using them");
    }

    /// "Install updates without asking for a password", if this build has
    /// it: only the stable Debian package with the update helper does.
    pub(crate) fn passwordless_updates(&self) -> Option<&ox_core::update::PasswordlessUpdates> {
        self.imp()
            .passwordless_updates
            .get_or_init(crate::update::passwordless_for_this_build)
            .as_ref()
    }

    /// Uses `setting` instead of this build's, for tests on a fake
    /// system.
    ///
    /// # Panics
    ///
    /// When the setting was used already.
    #[cfg(test)]
    pub(crate) fn use_passwordless_updates(&self, setting: Option<ox_core::update::PasswordlessUpdates>) {
        self.imp()
            .passwordless_updates
            .set(setting)
            .expect("the test sets the setting before using it");
    }

    /// The desktop integration, shared by every window.
    pub(crate) fn desktop_integration(&self) -> &DesktopIntegration {
        self.imp()
            .desktop_integration
            .get_or_init(|| DesktopIntegration::new(&self.settings_directory()))
    }

    /// Uses `integration` instead of the desktop's, for tests that must
    /// not change the associations of the session they run in.
    ///
    /// # Panics
    ///
    /// When the integration was used already.
    #[cfg(test)]
    pub(crate) fn use_desktop_integration(&self, integration: DesktopIntegration) {
        self.imp()
            .desktop_integration
            .set(integration)
            .expect("the test sets the integration before using it");
    }

    /// Why the settings fell back to defaults at startup, if they did.
    pub(crate) fn settings_warning(&self) -> Option<String> {
        self.settings().warning()
    }

    /// Re-reads the settings file off the main thread and tells every
    /// window when another process changed it.
    pub(crate) fn reload_settings(&self) {
        let context = self.downgrade();
        self.settings().reload(move |changed| {
            let Some(context) = context.upgrade() else {
                return;
            };
            if changed {
                context.notify_places_changed();
            }
        });
    }

    /// Queues a settings change off the main thread. On success every
    /// window hears `places-changed`; `reply` hears the outcome either way.
    pub(crate) fn change_settings(
        &self,
        change: Change,
        reply: impl FnOnce(Result<(), SettingsError>) + 'static,
    ) {
        let context = self.downgrade();
        let after: Reply = Box::new(move |result| {
            let succeeded = result.is_ok();
            reply(result);
            if !succeeded {
                return;
            }
            if let Some(context) = context.upgrade() {
                context.notify_places_changed();
            }
        });
        self.settings().change(change, after);
    }

    /// Saves every valid value of `update` off the main thread, as
    /// `update_preferences` in `v2.0.0:desktop/core.py` does; `reply` hears the
    /// outcome.
    pub(crate) fn update_preferences(
        &self,
        update: PreferencesUpdate,
        reply: impl FnOnce(Result<(), SettingsError>) + 'static,
    ) {
        let automatic_flatpak = update
            .install_updates_automatically
            .filter(|_| crate::update::is_flatpak());
        let context = self.downgrade();
        let change: Change =
            Box::new(move |settings: &mut Settings| settings.update_preferences(&update).map(|_| ()));
        self.change_settings(change, move |result| {
            if let (true, Some(enabled), Some(context)) =
                (result.is_ok(), automatic_flatpak, context.upgrade())
            {
                context.updates().set_automatic_flatpak(enabled);
                if enabled {
                    context.updates().check_automatically(None);
                }
            }
            reply(result);
        });
    }

    /// Saves every valid value of `update` off the main thread without
    /// telling the windows that the settings changed, for a preference
    /// only the window that changed it reads, such as the progress
    /// window's details: the browsing windows do not redraw their places
    /// and folders for it.
    pub(crate) fn remember_preferences(&self, update: PreferencesUpdate) {
        self.remember_preferences_with_reply(update, |_| {});
    }

    /// Like [`Self::remember_preferences`], while reporting any save failure
    /// to `reply`.
    pub(crate) fn remember_preferences_with_reply(
        &self,
        update: PreferencesUpdate,
        reply: impl FnOnce(Result<(), SettingsError>) + 'static,
    ) {
        let change: Change =
            Box::new(move |settings: &mut Settings| settings.update_preferences(&update).map(|_| ()));
        self.settings().change(change, Box::new(reply));
    }

    /// Queues `change` off the main thread, in turn with every other
    /// change, without telling the windows: for a choice only the window
    /// that made it shows, such as a section of Home folded.
    pub(crate) fn remember_change(&self, change: Change) {
        self.settings().change(change, Box::new(|_| {}));
    }

    /// Saves `properties` as the display style of `uri` with `scope` off
    /// the main thread (VIEW-020); `reply` hears the outcome.
    pub(crate) fn remember_view(
        &self,
        uri: String,
        properties: ViewProperties,
        scope: ViewScope,
        reply: impl FnOnce(Result<(), SettingsError>) + 'static,
    ) {
        let change: Change = Box::new(move |settings: &mut Settings| {
            settings.remember_view(&uri, properties, scope).map(|_| ())
        });
        self.change_settings(change, reply);
    }

    /// Saves `properties` as the display style of `uri` with `scope` off
    /// the main thread without emitting `places-changed`, so an interactive
    /// zoom does not trigger a full window places redraw mid-animation.
    pub(crate) fn remember_view_silently(
        &self,
        uri: String,
        properties: ViewProperties,
        scope: ViewScope,
        reply: impl FnOnce(Result<(), SettingsError>) + 'static,
    ) {
        let change: Change = Box::new(move |settings: &mut Settings| {
            settings.remember_view(&uri, properties, scope).map(|_| ())
        });
        self.settings().change(change, Box::new(reply));
    }

    /// Optimizes the folder at `uri` for `template`, and its sub-folders
    /// with `subfolders`, off the main thread (PROP-036), where
    /// `downloads` is the Downloads folder; `reply` hears
    /// the outcome, after which every window shows the folders in their
    /// new style.
    pub(crate) fn customize_folder(
        &self,
        uri: String,
        downloads: Option<String>,
        template: FolderTemplate,
        subfolders: bool,
        reply: impl FnOnce(Result<(), SettingsError>) + 'static,
    ) {
        let change: Change = Box::new(move |settings: &mut Settings| {
            settings
                .customize_folder(&uri, downloads.as_deref(), template, subfolders)
                .map(|_| ())
        });
        self.change_settings(change, self.announcing_folder_views(reply));
    }

    /// Forgets every folder's display style and the shared one; `reply`
    /// hears the outcome, after which every window shows the default.
    pub(crate) fn reset_folder_views(&self, reply: impl FnOnce(Result<(), SettingsError>) + 'static) {
        let change: Change = Box::new(|settings: &mut Settings| settings.reset_folder_views().map(|_| ()));
        self.change_settings(change, self.announcing_folder_views(reply));
    }

    /// Makes `properties` the style of every folder (Windows' Apply to
    /// Folders); `reply` hears the outcome, after which every window shows
    /// it.
    pub(crate) fn apply_view_to_all_folders(
        &self,
        properties: ViewProperties,
        reply: impl FnOnce(Result<(), SettingsError>) + 'static,
    ) {
        let change: Change = Box::new(move |settings: &mut Settings| {
            settings
                .remember_view("", properties, ViewScope::AllFolders)
                .map(|_| ())
        });
        self.change_settings(change, self.announcing_folder_views(reply));
    }

    /// `reply`, then, once saved, [`FOLDER_VIEWS_CHANGED`] for every window.
    fn announcing_folder_views(
        &self,
        reply: impl FnOnce(Result<(), SettingsError>) + 'static,
    ) -> impl FnOnce(Result<(), SettingsError>) + 'static {
        let context = self.downgrade();
        move |result: Result<(), SettingsError>| {
            let saved = result.is_ok();
            reply(result);
            if let (true, Some(context)) = (saved, context.upgrade()) {
                context.emit_by_name::<()>(FOLDER_VIEWS_CHANGED, &[]);
            }
        }
    }

    /// Calls `callback` whenever every folder's display style changed.
    pub(crate) fn connect_folder_views_changed(
        &self,
        callback: impl Fn() + 'static,
    ) -> glib::SignalHandlerId {
        self.connect_local(FOLDER_VIEWS_CHANGED, false, move |_| {
            callback();
            None
        })
    }

    /// Tells every window to return its sidebar and columns to their
    /// default widths.
    pub(crate) fn announce_layout_reset(&self) {
        self.emit_by_name::<()>(LAYOUT_RESET, &[]);
    }

    /// Calls `callback` whenever the layout is reset in any window.
    pub(crate) fn connect_layout_reset(&self, callback: impl Fn() + 'static) -> glib::SignalHandlerId {
        self.connect_local(LAYOUT_RESET, false, move |_| {
            callback();
            None
        })
    }

    /// Tells every window to redraw its sidebar and landing page.
    fn notify_places_changed(&self) {
        self.export_pins();
        self.emit_by_name::<()>(PLACES_CHANGED, &[]);
    }

    /// Calls `callback` whenever the places may have changed.
    pub(crate) fn connect_places_changed(&self, callback: impl Fn() + 'static) -> glib::SignalHandlerId {
        self.connect_local(PLACES_CHANGED, false, move |_| {
            callback();
            None
        })
    }

    /// Records `recent` at the top of the recently opened files.
    pub(super) fn remember_open(&self, recent: RecentEntry) {
        let change: Change = Box::new(move |settings| settings.remember_open(recent));
        // Recording a recent file is best effort, as in the Python app: the
        // file already opened, and a busy settings lock must not say otherwise.
        self.change_settings(change, |_| {});
    }

    /// Records the files [`Self::open_file`] would open instead of opening
    /// them.
    #[cfg(test)]
    pub(crate) fn record_launches(&self) {
        self.imp().recorded_launches.replace(Some(Vec::new()));
    }

    /// Records the programs that would run instead of running them; the
    /// drop-to-run tests run theirs, so this is opt-in.
    #[cfg(test)]
    pub(crate) fn record_runs(&self) {
        self.imp().recorded_runs.replace(Some(Vec::new()));
    }

    /// Records that the program at `uri` would run; false when runs are
    /// not being recorded.
    #[cfg(test)]
    pub(crate) fn record_run(&self, uri: &str) -> bool {
        let mut recorded = self.imp().recorded_runs.borrow_mut();
        recorded.as_mut().map(|runs| runs.push(uri.to_owned())).is_some()
    }

    /// The programs recorded since [`Self::record_runs`].
    #[cfg(test)]
    pub(crate) fn recorded_runs(&self) -> Vec<String> {
        self.imp().recorded_runs.borrow().clone().unwrap_or_default()
    }

    /// The files recorded since [`Self::record_launches`].
    #[cfg(test)]
    pub(crate) fn recorded_launches(&self) -> Vec<String> {
        self.imp().recorded_launches.borrow().clone().unwrap_or_default()
    }
}

/// The recent-files record of an opened entry (`remember_open` in
/// `v2.0.0:desktop/core.py` keeps these fields).
pub(super) fn recent_entry(entry: &Entry) -> RecentEntry {
    RecentEntry {
        uri: entry.uri.clone(),
        name: entry.name.clone(),
        type_label: entry.type_label.to_string(),
        is_dir: entry.is_dir,
        size: entry.size.unwrap_or(0),
        // `settings.json` keeps 0 for an unknown time, as core.py does.
        modified: entry.modified.unwrap_or(0),
        opened: None,
    }
}
