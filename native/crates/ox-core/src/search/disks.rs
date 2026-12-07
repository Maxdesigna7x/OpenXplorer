// SPDX-License-Identifier: AGPL-3.0-only
//! Discovery and lifecycle of the native index's local disk roots.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::error::SearchError;
use super::index::{begin_immediate, SearchIndex};
use super::service::IndexService;
use super::text::display_path;
use crate::location::{file_uri, is_network_filesystem};
use crate::network::{read_mount_table, MountEntry};

/// Local disk paths and network mount boundaries in the current namespace.
///
/// # Errors
/// The mount table could not be read.
pub fn search_disk_paths() -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    Ok(classify_mounts(&read_mount_table()?))
}

fn classify_mounts(mounts: &[MountEntry]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut local = vec![PathBuf::from("/")];
    let mut network = Vec::new();
    for mount in mounts {
        let path = Path::new(&mount.path);
        if is_network_filesystem(&mount.filesystem) {
            network.push(path.to_path_buf());
        } else if (mount.source.starts_with("/dev/") || mount.filesystem == "zfs")
            && !mount.source.starts_with("/dev/loop")
            && (mount.root == "/" || matches!(mount.filesystem.as_str(), "btrfs" | "zfs"))
            && !["/dev", "/proc", "/sys", "/run/host"]
                .iter()
                .any(|prefix| path.starts_with(prefix))
        {
            local.push(path.to_path_buf());
        }
    }
    local.sort_unstable();
    local.dedup();
    (local, network)
}

impl IndexService {
    /// Registers mounted disks as searchable roots and suspends detached
    /// ones. A root already configured by the user keeps its own settings.
    ///
    /// # Errors
    /// Could not register the roots in the native database.
    pub fn sync_local_disks(&self, paths: &[PathBuf], discover: bool) -> Result<(), SearchError> {
        if !self.is_owner() {
            return Ok(());
        }
        let mounted: HashSet<_> = paths.iter().map(|path| file_uri(path)).collect();
        {
            let state = self.shared.state();
            if state.mounted_disks.as_ref() == Some(&mounted) && state.discover_disks == discover {
                return Ok(());
            }
        }
        let added = discover && self.index().register_disks(&mounted)?;
        let mut state = self.shared.state();
        let previous = state.mounted_disks.replace(mounted.clone()).unwrap_or_default();
        state.discover_disks = discover;
        for removed in previous.difference(&mounted) {
            state.cancel_root(removed);
            state.started.remove(removed);
            if let Some(watch) = &state.watch {
                watch.remove_root(removed);
            }
        }
        drop(state);
        if added || previous != mounted {
            self.shared.notify();
        }
        Ok(())
    }
}

impl SearchIndex {
    fn register_disks(&self, disks: &HashSet<String>) -> Result<bool, SearchError> {
        let mut connection = self.connect()?;
        let transaction = begin_immediate(&mut connection)?;
        let mut added = false;
        {
            let mut insert = transaction
                .prepare("INSERT OR IGNORE INTO roots(uri, label, auto_disk_added) VALUES(?1, ?2, 1)")?;
            for uri in disks {
                added |= insert.execute((uri, display_path(uri)))? != 0;
            }
        }
        transaction.commit()?;
        Ok(added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_mounts_include_hidden_desktop_disks_but_leave_network_and_package_mounts_out() {
        let table = crate::network::parse_mount_table(concat!(
            "20 1 8:1 / / rw - ext4 /dev/sda1 rw\n",
            "21 20 8:2 / /data rw - ext4 /dev/sda2 rw\n",
            "22 20 8:2 /folder /duplicate rw - ext4 /dev/sda2 rw\n",
            "23 20 7:1 / /snap/app rw - squashfs /dev/loop1 rw\n",
            "24 20 0:44 / /mnt/share rw - cifs //server/share rw\n",
        ));
        let (local, network) = classify_mounts(&table);
        assert_eq!(local, [PathBuf::from("/"), PathBuf::from("/data")]);
        assert_eq!(network, [PathBuf::from("/mnt/share")]);
    }

    #[test]
    fn discovered_disks_persist_without_overriding_a_users_opt_out() {
        use crate::search::{Caching, GioFolderReader, HiddenItems, RootOrigin};

        let directory = tempfile::tempdir().unwrap();
        let disk = directory.path().join("disk");
        std::fs::create_dir(&disk).unwrap();
        let index = SearchIndex::open(&directory.path().join("cache")).unwrap();
        let service = IndexService::start(index.clone(), GioFolderReader, || {}).unwrap();
        let uri = file_uri(&disk);
        service
            .sync_local_disks(std::slice::from_ref(&disk), true)
            .unwrap();
        let roots = index.roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].uri, uri);
        assert_eq!(roots[0].origin, RootOrigin::Disk);

        service.sync_local_disks(&[], true).unwrap();
        service.refresh(&uri).unwrap();
        assert_eq!(
            index.roots().unwrap()[0].status,
            super::super::root::RootStatus::NotIndexed
        );
        service
            .configure(&uri, Caching::Disabled, "", HiddenItems::Skip)
            .unwrap();
        service.sync_local_disks(&[disk], true).unwrap();
        let roots = index.roots().unwrap();
        assert_eq!(roots.len(), 1);
        assert!(!roots[0].is_enabled());
        assert_eq!(roots[0].origin, RootOrigin::User);
    }
}
