// SPDX-License-Identifier: AGPL-3.0-only
//! Desktop integration: default applications, "Show in folder", other
//! applications' Open and Save dialogs, Brave's download folder, opening
//! files and Open in Terminal.
//!
//! Ports `v2.0.0:desktop/desktop_integration.py`, `v2.0.0:desktop/filemanager_bus.py`,
//! `v2.0.0:desktop/reveal_integration.py`, `v2.0.0:desktop/brave_integration.py`,
//! `v2.0.0:desktop/activation.py`, `v2.0.0:desktop/native_opening.py`
//! (`prepare_default`), `v2.0.0:desktop/terminal_integration.py`,
//! `v2.0.0:desktop/app_catalog.py` and `filemanager_request` of
//! `v2.0.0:desktop/window_state.py`. Nothing here depends on GTK.
//!
//! The rules every part keeps:
//!
//! - **Opt-in.** Nothing changes a default, writes a session file or
//!   edits Brave's preferences until the user asks; reading a status only
//!   reads (INT-010).
//! - **Compatibility contracts** (AGENTS.md). The desktop ID
//!   [`APP_ID`], the MIME types of [`MimeType`], the D-Bus names
//!   [`BUS_NAME`] and [`OBJECT_PATH`], the managed marker and the
//!   `/usr/bin/winspace` command of the session files stay byte for byte
//!   what the Python app uses, so either app recognises the other's work.
//! - **Reversible and private.** Previous handlers and preferences are
//!   recorded before they are replaced, records and backups are 0600 files
//!   written atomically, and restoring never overwrites a later choice.
//! - **Data, never commands.** Locations from other applications or the
//!   window are validated data; programs are started with argument lists
//!   and never through a shell.
//! - **Flatpak.** Inside a Flatpak sandbox ([`Sandbox`]) host files are
//!   never written directly: `xdg-mime` and the terminal run on the host
//!   through `flatpak-spawn --host`, files open through the desktop
//!   portal, "Show in folder" keeps its opt-in inside the sandbox and
//!   asks the Background portal to start the app at login, and the Brave
//!   sync, which must write host files, refuses.
//!
//! Blocking work runs on GIO worker threads: each service has a
//! `run_in_background`, `prepare_in_background` or
//! `open_terminal_in_background` that the main loop can await, and the
//! operations that query a location take a
//! [`Cancellation`](crate::transfer::Cancellation). The
//! `org.freedesktop.FileManager1` service lives on the main thread.
//!
//! | Module | Responsibility | Ports |
//! |---|---|---|
//! | `default_apps` | Default file manager and ZIP handler | `desktop_integration.py` |
//! | `reveal` | The "Show in folder" session files | `reveal_integration.py` |
//! | `background_portal` | Starting at login from inside Flatpak | (new) |
//! | `file_manager_bus` | The `org.freedesktop.FileManager1` service | `filemanager_bus.py` |
//! | `file_manager_request` | Checking FileManager1 requests | `window_state.py` |
//! | `file_chooser_bus`, `file_chooser_request` | The `FileChooser` portal backend for Open and Save dialogs | (new) |
//! | `file_dialogs` | The opt-in that prefers that backend | (new) |
//! | `launch_shortcut` | The opt-in that makes Super+E open the app on KDE Plasma | (new) |
//! | `brave` | Brave's download folder | `brave_integration.py` |
//! | `activation`, `opening` | What activating does; opening a file | `activation.py`, `native_opening.py` |
//! | `applications`, `app_catalog` | Installed applications, Open with, editors | `app_catalog.py` |
//! | `terminal` | Open in Terminal | `terminal_integration.py` |
//! | `mime_type` | The handled MIME types | `desktop_integration.py`, `activation.py` |
//! | `sandbox`, `host_command` | Flatpak detection; running host programs | (new) |
//! | `disk_tools` | Disks, the Disk Image Mounter and a disk-usage analyser | (new) |
//! | `drive_format` | Formatting a removable drive through UDisks | (new) |
//! | `email_portal` | Share: emailing files through the desktop's Email portal | (new) |
//! | `bluetooth_sender` | Send to ▸ Bluetooth device: the desktop's Bluetooth file sender | (new) |
//! | `program` | Starting a program the user chose: drops, custom commands | (new) |
//! | `private_file`, `worker` | Atomic private writes; worker threads | the Python modules' helpers |

mod activation;
mod app_catalog;
mod applications;
mod background_portal;
mod bluetooth_sender;
mod brave;
mod default_apps;
mod dialog_folders;
mod disk_tools;
mod drive_format;
mod email_portal;
mod file_chooser_bus;
mod file_chooser_request;
mod file_dialogs;
mod file_manager_bus;
mod file_manager_request;
pub(crate) mod host_command;
mod launch_shortcut;
mod mime_type;
mod opening;
mod private_file;
mod program;
mod reveal;
mod sandbox;
mod terminal;
mod worker;

pub use activation::{choose_application, Activation, OpenError};
pub use app_catalog::{editor_shortcuts, unique_applications, EditorShortcut};
pub use applications::{ApplicationDatabase, ApplicationInfo, InstalledApplications};
pub use background_portal::{
    request_autostart, AutostartRequest, BackgroundError, DESKTOP_PORTAL_NAME, DESKTOP_PORTAL_PATH,
};
pub use bluetooth_sender::BluetoothSender;
pub use brave::{
    BraveActivity, BraveChannel, BraveError, BraveIntegration, BravePaths, BraveProfile, BraveReach,
    BraveStatus, Confirmation, DownloadPreference, DownloadPrompt, ProcessTable, ProfileFailure,
    RestoredSettings, SandboxedBrave, SyncOutcome, MANUAL_SETTINGS_URL,
};
pub use default_apps::{
    DefaultApps, DefaultAppsError, DefaultsStatus, DesktopId, MimeDefaults, RestoreScope, XdgMime,
    ZipAssociation, APP_ID, RESTORE_NOTE,
};
pub use dialog_folders::{
    caller_bus_name, caller_key, folder_uri, program_of, remembered_location, start_folders, AppFolders,
    DialogFolders, StartFolder, DIALOG_FOLDERS_FILE, MAX_APPS,
};
pub use disk_tools::{is_disk_image, DiskTool};
pub use drive_format::{
    available_file_systems, default_file_system, drive_facts, format_drive, DriveFacts, FileSystem,
    FormatError, FormatRequest, Formatted, UDISKS_NAME,
};
pub use email_portal::{
    compose_email, email_portal_version, open_attachments, EmailError, ATTACHMENTS_VERSION, EMAIL_INTERFACE,
    MAX_ATTACHMENTS,
};
pub use file_chooser_bus::{
    ChooserCall, ChooserNotShown, ChooserRegistrationFailed, ChooserReply, FileChooserBus,
    PORTAL_BACKEND_PATH,
};
pub use file_chooser_request::{
    checked_name, glob_matches, options_from_entries, path_variant, Choice, ChooserAnswer, ChooserMethod,
    ChooserMode, ChooserRequest, ChooserRequestError, FileFilter, FilterPattern, FILE_CHOOSER_INTERFACE,
    MAX_LIST_ITEMS, RESPONSE_CANCELLED, RESPONSE_OTHER, RESPONSE_SUCCESS,
};
pub use file_dialogs::{
    desktops_from, preferred_value, with_preference, without_preference, DisabledFileDialogs,
    FileDialogError, FileDialogPaths, FileDialogRegistration, PortalDir, PortalRestart, SystemdSession,
    FILE_CHOOSER_KEY, GRAPHICAL_SESSION_TARGET, GTK_PORTAL_VARIABLE, KDE_PORTAL_VARIABLE,
    PORTAL_DIR_VARIABLE, PORTAL_SERVICE,
};
pub use file_manager_bus::{
    BusStatus, FileManagerBus, RegistrationFailed, RequestNotOpened, BUS_NAME, OBJECT_PATH,
};
pub use file_manager_request::{
    FileManagerMethod, FileManagerRequest, FileManagerRequestError, MAX_REQUEST_LOCATIONS,
};
pub use launch_shortcut::{
    GlobalShortcuts, KdeShortcuts, KeySequence, LaunchShortcut, LaunchShortcutStatus, RestoredShortcut,
    ShortcutAction, ShortcutError, NEW_WINDOW_ACTION, SHORTCUT_SERVICE, SUPER_E,
};
pub use mime_type::MimeType;
pub use opening::{
    DefaultOpener, Launcher, OpenTarget, PreparedOpen, FOLDER_CONTENT_TYPE, UNKNOWN_CONTENT_TYPE,
};
pub use program::spawn_program;
pub use reveal::{
    DisabledReveal, RevealError, RevealPaths, RevealRegistration, AUTOSTART_FILE, FLATPAK_OPT_IN_FILE,
    MANAGED_MARKER, SERVICE_FILE,
};
pub(crate) use sandbox::host_data_home;
pub use sandbox::Sandbox;
pub use terminal::{
    checked_directory, command_in_terminal, find_terminal, launch_terminal, open_terminal_in_background,
    prepare_directory, terminal_arguments, DirectoryChecks, ExecutableSearch, LaunchedTerminal,
    PreparedDirectory, Terminal, TerminalError, TerminalKind, HOLD_SCRIPT, SYSTEM_PATH,
};
