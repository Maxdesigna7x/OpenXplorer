// SPDX-License-Identifier: AGPL-3.0-only
//! Non-blocking startup auto-mount for cloud volumes (such as Google Drive
//! exposed by GNOME Online Accounts) and available local/external block
//! volumes (such as USB drives and secondary disks).
//!
//! Schedules asynchronous, non-interactive mount requests as soon as the
//! application becomes idle after startup so windows open immediately while
//! drives connect in the background and become ready before the user clicks
//! them.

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

/// Returns `true` when a volume represents a local or external block device
/// (such as a USB drive or secondary HDD/SSD partition) that can be mounted
/// silently in the background on startup.
///
/// Loopback devices (`/dev/loop*`), optical drives (`/dev/sr*`), and
/// non-local activation URIs (such as `mtp://` or `smb://`) are excluded.
pub(crate) fn is_auto_mountable_local_volume(
    unix_device: Option<&str>,
    activation_uri: Option<&str>,
) -> bool {
    let Some(device) = unix_device else {
        return false;
    };
    if !device.starts_with("/dev/") || device.starts_with("/dev/loop") || device.starts_with("/dev/sr") {
        return false;
    }
    if let Some(uri) = activation_uri {
        if !uri.starts_with("file://") {
            return false;
        }
    }
    true
}

/// Schedules non-blocking background mounting of unmounted cloud volumes and
/// (when `mount_local_drives` is `true`) unmounted local/external block
/// volumes once the main loop is idle.
///
/// Uses a silent [`gio::MountOperation`] so expired credentials, offline
/// networks, or Polkit administrator prompts never pop up an unexpected modal
/// dialog on startup; any drive that requires interaction simply remains
/// click-to-mount.
pub(super) fn schedule_startup_mounts(mount_local_drives: bool) {
    #[cfg(test)]
    {
        let _ = mount_local_drives;
        return;
    }

    #[cfg(not(test))]
    {
        if std::env::var_os("OX_NO_AUTO_MOUNT").is_some() {
            return;
        }
        glib::idle_add_local_once(move || {
            crate::volume_monitor::when_ready(move |monitor| {
                let attempted: Rc<RefCell<HashSet<String>>> = Rc::new(RefCell::new(HashSet::new()));

                for volume in monitor.volumes() {
                    try_mount_volume(&volume, mount_local_drives, &attempted);
                }

                // GOA cloud volumes and slow-spinning external drives may be
                // announced asynchronously shortly after startup; catch those
                // once as well.
                let attempted_added = Rc::clone(&attempted);
                monitor.connect_volume_added(move |_monitor, volume| {
                    try_mount_volume(volume, mount_local_drives, &attempted_added);
                });
            })
        });
    }
}

#[cfg(not(test))]
fn try_mount_volume(
    volume: &gio::Volume,
    mount_local_drives: bool,
    attempted: &Rc<RefCell<HashSet<String>>>,
) {
    if volume.get_mount().is_some() || !volume.can_mount() {
        return;
    }
    let activation_uri = volume.activation_root().map(|root| root.uri().to_string());
    let unix_device = volume
        .identifier(gio::VOLUME_IDENTIFIER_KIND_UNIX_DEVICE)
        .map(|device| device.to_string());

    let is_cloud = activation_uri
        .as_deref()
        .is_some_and(is_auto_mountable_cloud_uri);
    let is_local = mount_local_drives
        && is_auto_mountable_local_volume(unix_device.as_deref(), activation_uri.as_deref());

    if !is_cloud && !is_local {
        return;
    }

    let key = volume
        .uuid()
        .map(|uuid| uuid.to_string())
        .or(unix_device)
        .or(activation_uri)
        .unwrap_or_else(|| volume.name().to_string());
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
    use super::{is_auto_mountable_cloud_uri, is_auto_mountable_local_volume};

    #[test]
    fn recognises_google_drive_uris_only() {
        assert!(is_auto_mountable_cloud_uri("google-drive://user@example.com/"));
        assert!(is_auto_mountable_cloud_uri("GOOGLE-DRIVE://user@example.com/"));
        assert!(!is_auto_mountable_cloud_uri("smb://server/share/"));
        assert!(!is_auto_mountable_cloud_uri("file:///media/user/Disk"));
        assert!(!is_auto_mountable_cloud_uri("mtp://phone/"));
        assert!(!is_auto_mountable_cloud_uri(""));
    }

    #[test]
    fn recognises_local_and_external_block_volumes() {
        assert!(is_auto_mountable_local_volume(Some("/dev/sda1"), None));
        assert!(is_auto_mountable_local_volume(
            Some("/dev/nvme1n1p2"),
            Some("file:///run/media/user/Data")
        ));
        assert!(is_auto_mountable_local_volume(Some("/dev/mmcblk0p1"), None));
        assert!(!is_auto_mountable_local_volume(Some("/dev/loop0"), None));
        assert!(!is_auto_mountable_local_volume(Some("/dev/sr0"), None));
        assert!(!is_auto_mountable_local_volume(None, Some("smb://server/share/")));
        assert!(!is_auto_mountable_local_volume(
            Some("/dev/sdb1"),
            Some("mtp://phone/")
        ));
    }
}
