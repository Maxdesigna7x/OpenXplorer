// SPDX-License-Identifier: AGPL-3.0-only
//! Non-blocking startup auto-mount for cloud volumes (such as Google Drive
//! exposed by GNOME Online Accounts).
//!
//! Schedules an asynchronous, non-interactive mount request as soon as the
//! application becomes idle after startup so the window opens immediately
//! while cloud drives connect in the background and become ready before the
//! user clicks them.

#[cfg(not(test))]
use std::cell::RefCell;
#[cfg(not(test))]
use std::collections::HashSet;
#[cfg(not(test))]
use std::rc::Rc;

#[cfg(not(test))]
use gtk::prelude::*;
#[cfg(not(test))]
use gtk::{gio, glib};

/// Returns `true` when `uri` belongs to a cloud volume that should be mounted
/// proactively in the background on startup (currently Google Drive via GOA).
pub(crate) fn is_auto_mountable_cloud_uri(uri: &str) -> bool {
    uri.len() >= "google-drive:".len() && uri[.."google-drive:".len()].eq_ignore_ascii_case("google-drive:")
}

/// Schedules non-blocking background mounting of any unmounted cloud volumes
/// once the main loop is idle (after the first window opens).
///
/// Uses a silent [`gio::MountOperation`] so expired credentials or an offline
/// network never pop up an unexpected modal dialog on startup; the drive simply
/// remains click-to-mount in the Network section.
pub(super) fn schedule_cloud_mounts() {
    #[cfg(test)]
    {
        return;
    }

    #[cfg(not(test))]
    {
        if std::env::var_os("OX_NO_AUTO_MOUNT").is_some() {
            return;
        }
        glib::idle_add_local_once(|| {
            crate::volume_monitor::when_ready(|monitor| {
                let attempted: Rc<RefCell<HashSet<String>>> = Rc::new(RefCell::new(HashSet::new()));

                for volume in monitor.volumes() {
                    try_mount_cloud_volume(&volume, &attempted);
                }

                // GOA may announce cloud volumes asynchronously shortly after the
                // volume monitor initializes; catch those once as well.
                let attempted_added = Rc::clone(&attempted);
                monitor.connect_volume_added(move |_monitor, volume| {
                    try_mount_cloud_volume(volume, &attempted_added);
                });
            })
        });
    }
}

#[cfg(not(test))]
fn try_mount_cloud_volume(volume: &gio::Volume, attempted: &Rc<RefCell<HashSet<String>>>) {
    if volume.get_mount().is_some() || !volume.can_mount() {
        return;
    }
    let Some(root) = volume.activation_root() else {
        return;
    };
    let uri = root.uri();
    if !is_auto_mountable_cloud_uri(uri.as_str()) {
        return;
    }
    let key = volume
        .uuid()
        .map(|uuid| uuid.to_string())
        .unwrap_or_else(|| uri.to_string());
    if !attempted.borrow_mut().insert(key) {
        return;
    }

    let volume = volume.clone();
    glib::spawn_future_local(async move {
        let operation = silent_mount_operation();
        let _ = volume
            .mount_future(gio::MountMountFlags::NONE, Some(&operation))
            .await;
    });
}

/// A mount operation that aborts any interactive prompt instead of blocking or
/// displaying a modal authentication dialog during background startup mount.
#[cfg(not(test))]
fn silent_mount_operation() -> gio::MountOperation {
    let operation = gio::MountOperation::new();
    operation.connect_ask_password(|op, _, _, _, _| {
        op.stop_signal_emission_by_name("ask-password");
        op.reply(gio::MountOperationResult::Aborted);
    });
    operation.connect_local("ask-question", false, |values| {
        if let Ok(op) = values[0].get::<gio::MountOperation>() {
            op.stop_signal_emission_by_name("ask-question");
            op.reply(gio::MountOperationResult::Aborted);
        }
        None
    });
    operation
}

#[cfg(test)]
mod tests {
    use super::is_auto_mountable_cloud_uri;

    #[test]
    fn recognises_google_drive_uris_only() {
        assert!(is_auto_mountable_cloud_uri("google-drive://user@example.com/"));
        assert!(is_auto_mountable_cloud_uri("GOOGLE-DRIVE://user@example.com/"));
        assert!(!is_auto_mountable_cloud_uri("smb://server/share/"));
        assert!(!is_auto_mountable_cloud_uri("file:///media/user/Disk"));
        assert!(!is_auto_mountable_cloud_uri("mtp://phone/"));
        assert!(!is_auto_mountable_cloud_uri(""));
    }
}
