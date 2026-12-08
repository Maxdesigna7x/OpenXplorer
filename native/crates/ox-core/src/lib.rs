// SPDX-License-Identifier: AGPL-3.0-only
//! Toolkit-independent core of the native Rust + GTK4 app.
//!
//! Nothing in this crate depends on GTK. Filesystem access goes through GIO,
//! so local folders, SMB shares, phones (MTP) and the Trash behave the same
//! way they do in the Python application. The Python modules under
//! `v2.0.0:desktop/` are the behavioural specification; each module names the
//! files it ports:
//!
//! | Module | Responsibility | Ports |
//! |---|---|---|
//! | [`location`] | Parse, validate and display locations | `core.py`, `ui/app.js` |
//! | [`settings`] | The settings file shared with the Python app | `core.py`, `private_storage.py` |
//! | [`entry`] | Folder listings, single items and Quick access pins | `entry_model.py`, `gio_backend.py` |
//! | [`places`] | The Quick access and Network sidebar sections | `winspace.py`, `network_locations.py` |
//! | [`network`] | SMB sign-in, credentials, mounts, sign-out and discovery | `session_credentials.py`, `auth_bridge.py`, `mount_support.py`, `winspace.py` |
//! | [`clipboard`] | File clipboard formats shared with GNOME and KDE | `file_clipboard.py` |
//! | [`format`](mod@format) | Size and date text | `ui/app.js` |
//! | [`grouping`] | Explorer's Group by: the choice, and the groups of names and dates | (new, after Windows Explorer) |
//! | [`folder_locations`] | Moving a standard folder safely | `folder_locations.py` |
//! | [`transfer`] | Copy, move, Trash and permanent delete | `operations.py` |
//! | [`gio_node`] | The transfer engine's GIO and GVfs adapter | `gio_backend.py` |
//! | [`admin_copy`] | Whether a copy or move may finish under `admin://`, and where | (new) |
//! | [`admin_delete`] | Permanent deletion of a whole folder under `admin://`, through a privileged helper | (new) |
//! | [`i18n`] | The interface's translations: gettext catalogues in the desktop's language | (new, after Dolphin) |
//! | [`search`] | The metadata-only filename search cache and its index service | `search_index.py`, `index_service.py`, `local_watch.py` |
//! | [`archive`] | ZIP browsing, opening a member as a private copy, extraction and compression | `archives.py`, `zip_extraction.py`, `native_opening.py`, `winspace.py` |
//! | [`versions`] | Previous versions and the read-only rule for snapshots | `previous_versions.py`, `file_services.py`, `ui/snapshot-meta.js` |
//! | [`sizes`] | On-demand folder sizes | `folder_sizes.py`, `mount_support.py` |
//! | [`checksums`] | File checksums for Properties | (new, after Dolphin) |
//! | [`permissions`] | Editing POSIX permissions from Properties | (new, after Dolphin) |
//! | [`integration`] | Default apps, Show in folder, Brave's download folder, opening files, Open in Terminal | `desktop_integration.py`, `reveal_integration.py`, `filemanager_bus.py`, `brave_integration.py`, `activation.py`, `native_opening.py`, `terminal_integration.py`, `app_catalog.py` |
//! | [`update`] | Update checks, installation, restart and the running-instance guard | `updater.py`, `runtime_guard.py`, `winspace.py` |
//! | [`session`] | Tab handoff state and `FileManager1` request validation | `window_state.py` |
//! | [`ops`] | File operations as the interface starts them: New, Rename, paste conflicts, the Delete plan, copy and move, Duplicate, the Recycle Bin, Undo and tab moves | `winspace.py`, `file_services.py`, `gio_backend.py`, `tab_transfers.py`, `ui/app.js` |

pub mod admin_copy;
pub mod admin_delete;
pub mod archive;
pub mod checksums;
pub mod clipboard;
pub mod drive;
pub mod entry;
pub mod folder_locations;
pub mod format;
pub mod gio_node;
pub mod grouping;
pub mod i18n;
pub mod icon_packs;
pub mod integration;
pub mod location;
pub mod network;
pub mod ops;
pub mod permissions;
pub mod places;
pub(crate) mod safe_walk;
pub mod search;
pub mod service_actions;
pub mod session;
pub mod settings;
pub mod sizes;
pub mod transfer;
pub mod tree_cache;
pub mod update;
pub mod versions;

mod private_storage;
mod random;
#[cfg(test)]
mod test_support;

/// The `GLib` log domain of every warning the native app logs, from either
/// crate, so one journal filter (`GLIB_DOMAIN=openxplorer`) shows them all.
pub const LOG_DOMAIN: &str = "openxplorer";
