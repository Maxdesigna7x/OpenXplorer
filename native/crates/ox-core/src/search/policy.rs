// SPDX-License-Identifier: AGPL-3.0-only
//! What may be indexed below a root, and whether a root is on the network.
//!
//! Ports `root_network`, `policy` and `allowed` from
//! `v2.0.0:desktop/index_service.py` (SRCH-030, SRCH-031).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use gio::prelude::*;

use super::error::SearchError;
use super::mounts::{mount_for_path, read_mounts, Mount};
use super::rules::IndexRules;
use super::scan::ListedItem;
use super::text::{is_at_or_below, local_path};
use crate::location::{file_uri, normalise, split_location, unquote_lossy};

/// System folders never indexed below a root.
const SYSTEM_FOLDERS: [&str; 6] = ["/proc", "/sys", "/dev", "/run", "/tmp", "/var/tmp"];

/// Folder names that hold snapshot history.
const SNAPSHOT_FOLDERS: [&str; 4] = [".snapshot", ".snapshots", "#snapshot", ".zfs"];

/// What shows that a folder with a dependency folder's name really is one.
#[derive(Debug, Clone, Copy)]
enum Marker {
    /// The name alone: a tool reserves it, and nobody names a folder of
    /// their own that way.
    Name,
    /// One of these files beside the folder, such as the `Cargo.toml`
    /// that a `target` folder is built from.
    Beside(&'static [&'static str]),
    /// One of these files inside the folder, such as a virtual
    /// environment's `pyvenv.cfg`.
    Inside(&'static [&'static str]),
}

/// Folders that hold build output and installed dependencies: they are
/// regenerated wholesale and hold no file anyone searches for, yet they
/// outnumber the user's own files many times over.
///
/// Safety rule "a user's own folder is never taken for build output": a
/// name such as `target`, `vendor` or `venv` is skipped only with the
/// project file that made it, so a `target` folder of sales plans or a
/// `vendor` folder of invoices is still indexed. `build` and `dist` are left
/// out because no project file tells their output apart from a real folder.
const DEPENDENCY_FOLDERS: [(&str, Marker); 9] = [
    ("node_modules", Marker::Beside(&["package.json"])),
    ("target", Marker::Beside(&["Cargo.toml", "pom.xml"])),
    ("__pycache__", Marker::Name),
    (".pytest_cache", Marker::Name),
    (".venv", Marker::Inside(&["pyvenv.cfg"])),
    ("venv", Marker::Inside(&["pyvenv.cfg"])),
    (
        ".gradle",
        Marker::Beside(&[
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
        ]),
    ),
    ("bower_components", Marker::Beside(&["bower.json"])),
    ("vendor", Marker::Beside(&["composer.json", "go.mod", "Gemfile"])),
];

/// Filesystem types that are checked on a timer instead of watched.
const NETWORK_FILESYSTEMS: [&str; 7] = [
    "cifs",
    "smb3",
    "nfs",
    "nfs4",
    "sshfs",
    "fuse.sshfs",
    "fuse.gvfsd-fuse",
];

/// Where a root's files are stored, which decides how changes are found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootStorage {
    /// On this computer: watched with inotify.
    Local,
    /// On SMB, NFS, sshfs or a `GVfs` FUSE mount: never push-watched, checked
    /// on a timer instead (SRCH-030).
    Network,
}

impl RootStorage {
    /// Where the files of `root` are stored now.
    pub(crate) fn current(root: &str) -> Self {
        let mounts = read_mounts().ok();
        Self::of(root, mounts.as_deref())
    }

    /// Where the files of `root` are stored, given the current `mounts`;
    /// `None` when the mount table could not be read.
    ///
    /// Only a `file:` folder on a local filesystem is local. Python looked
    /// up the path of any other location, such as `sftp://host/home/demo`,
    /// in this computer's mount table, and so watched the unrelated local
    /// folder `/home/demo`; here every location that is not a local folder
    /// is checked on a timer, as a network location is.
    pub(crate) fn of(root: &str, mounts: Option<&[Mount]>) -> Self {
        let Some(path) = local_path(root) else {
            return Self::Network;
        };
        // Safety rule "an unknown filesystem is checked on a timer": without
        // the mount table a CIFS or NFS mount cannot be recognised, and
        // inotify there would miss changes made by other computers. Timed
        // checks work on every filesystem.
        let Some(mounts) = mounts else {
            return Self::Network;
        };
        let is_network_mount = mount_for_path(&path, mounts)
            .is_some_and(|mount| NETWORK_FILESYSTEMS.contains(&mount.filesystem_type.as_str()));
        if is_network_mount {
            Self::Network
        } else {
            Self::Local
        }
    }
}

/// The part of the file system one root may index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexScope {
    root: String,
    rules: Option<Arc<IndexRules>>,
    include_generated: bool,
    excluded: Vec<String>,
    /// Stops a marker lookup when the scan or update is stopped.
    cancellable: gio::Cancellable,
    /// Whether each folder below the root with a dependency folder's name,
    /// by its path below the root, had its marker: every item below it
    /// asks again, and on a network share each lookup is a round trip.
    markers: RefCell<HashMap<String, bool>>,
}

impl IndexScope {
    /// The scope of `root` with the current mount table (`policy` in
    /// Python).
    ///
    /// # Errors
    ///
    /// [`SearchError::Io`] when the mount table cannot be read for a local
    /// root; see [`IndexScope::with_mount_table`].
    pub(crate) fn current(root: &str, index_directory: &Path) -> Result<Self, SearchError> {
        Self::with_mount_table(root, index_directory, read_mounts)
    }

    /// The scope of `root`, reading the mount table with `read_mounts`
    /// only for a local root, as Python's `policy` did.
    ///
    /// Safety rule "an unreadable mount table stops the scan": without it,
    /// the other filesystems below a local root cannot be excluded, and a
    /// `/` root would index every mounted volume and share. Python's
    /// `read_text` raised here and the scan failed; the error is passed on
    /// the same way, never read as "no mounts".
    fn with_mount_table(
        root: &str,
        index_directory: &Path,
        read_mounts: impl FnOnce() -> Result<Vec<Mount>, SearchError>,
    ) -> Result<Self, SearchError> {
        if local_path(root).is_none() {
            return Ok(Self::for_root(root, index_directory, &[]));
        }
        let mounts = read_mounts()?;
        Ok(Self::for_root(root, index_directory, &mounts))
    }

    /// The scope of `root` given the current `mounts`.
    ///
    /// Safety rule "index one filesystem, never system or index folders":
    /// below a local root, the system folders, every other mounted
    /// filesystem and the index's own directory are excluded. Choosing `/`
    /// means that filesystem only; a 2 TB volume mounted below `/media` is
    /// chosen separately. System folders are excluded only as descendants,
    /// so an explicitly chosen `/tmp/project` still indexes; otherwise its
    /// scan and every live update would silently find nothing.
    pub(crate) fn for_root(root: &str, index_directory: &Path, mounts: &[Mount]) -> Self {
        let mut scope = Self::for_walk(root, mounts);
        if local_path(root).is_some() {
            let index_directory =
                fs::canonicalize(index_directory).unwrap_or_else(|_| index_directory.to_path_buf());
            scope.excluded.push(file_uri(&index_directory));
        }
        scope
    }

    /// The part below `root` a live search walks given the current
    /// `mounts`: what a scan of `root` would index, apart from the index's
    /// own directory, which holds no one's files.
    pub(crate) fn for_walk(root: &str, mounts: &[Mount]) -> Self {
        let mut scope = Self {
            root: root.to_owned(),
            rules: None,
            include_generated: false,
            excluded: Vec::new(),
            cancellable: gio::Cancellable::new(),
            markers: RefCell::default(),
        };
        let Some(root_path) = local_path(root) else {
            return scope;
        };
        let root_prefix = format!("{}/", root_path.to_string_lossy().trim_end_matches('/'));
        let system_folders = SYSTEM_FOLDERS
            .iter()
            .filter(|folder| folder.starts_with(&root_prefix))
            .map(|folder| file_uri(Path::new(folder)));
        scope.excluded.extend(system_folders);
        let nested_mounts = mounts
            .iter()
            .filter(|mount| mount.path != root_path && mount.path.starts_with(&root_path))
            .map(|mount| file_uri(&mount.path));
        scope.excluded.extend(nested_mounts);
        scope
    }

    /// This scope, with its marker lookups stopped by `cancellable`.
    pub(crate) fn cancelled_by(mut self, cancellable: &gio::Cancellable) -> Self {
        self.cancellable = cancellable.clone();
        self
    }

    pub(crate) fn with_rules(mut self, rules: Arc<IndexRules>) -> Self {
        self.rules = Some(rules);
        self
    }

    pub(crate) fn include_generated(mut self, include: bool) -> Self {
        self.include_generated = include;
        self
    }

    /// Whether `uri` may be indexed (`allowed` in Python): inside the root,
    /// not excluded, and not in snapshot history or a dependency folder.
    ///
    /// Safety rule "no snapshot history": `.snapshot`, `.snapshots`,
    /// `#snapshot` and `.zfs` folders would multiply the index by every
    /// retained version.
    ///
    /// Safety rule "no build output or installed dependencies": a root
    /// counted 123,974 `node_modules` entries and 25,845 `target` entries
    /// alone, so one root reached the entry limit before it finished
    /// scanning.
    pub(crate) fn admits(&self, uri: &str) -> bool {
        self.admits_kind(uri, true)
    }

    /// [`IndexScope::admits`] for an item known to be a file or a folder:
    /// its own name is only compared for a folder, so a plain file called
    /// `target` or `vendor` is still indexed, while the folders above it
    /// are compared for both.
    fn admits_kind(&self, uri: &str, is_dir: bool) -> bool {
        if !is_at_or_below(uri, &self.root) {
            return false;
        }
        if self.excluded.iter().any(|excluded| is_at_or_below(uri, excluded)) {
            return false;
        }
        if is_dir
            && uri != self.root
            && self
                .rules
                .as_ref()
                .is_some_and(|rules| !rules.allows(uri, "", true, None))
        {
            return false;
        }
        self.include_generated || !self.is_in_named_folder(uri, is_dir)
    }

    /// The items of `batch` that may be indexed, with canonical URIs.
    ///
    /// Safety rule "symlinks and virtual items are never followed or
    /// indexed" (`_run` in Python): they could lead outside the root.
    ///
    /// # Errors
    ///
    /// [`SearchError::Location`] when an item's URI does not normalise, for
    /// example because its name holds a control character; Python's
    /// `put_batch` refuses the batch the same way.
    pub(crate) fn admit(&self, batch: Vec<ListedItem>) -> Result<Vec<ListedItem>, SearchError> {
        let mut admitted = Vec::with_capacity(batch.len());
        for mut item in batch {
            if !item.is_indexable() {
                continue;
            }
            item.uri = normalise(&item.uri)?;
            if self.admits_kind(&item.uri, item.is_dir)
                && self
                    .rules
                    .as_ref()
                    .is_none_or(|rules| rules.allows(&item.uri, &item.name, item.is_dir, item.size))
            {
                admitted.push(item);
            }
        }
        Ok(admitted)
    }

    /// Whether a folder between the root and `uri` is snapshot history or
    /// holds build output and dependencies.
    ///
    /// Only the folders below the root are compared, so a root named
    /// `node_modules` is still admitted: whoever indexes that folder asked
    /// for it. Names are compared as whole path components, so a folder
    /// called `my-target-notes` or `node_modules-old` is still indexed, and
    /// a file never counts as the folder that holds it.
    fn is_in_named_folder(&self, uri: &str, is_dir: bool) -> bool {
        let root_path = decoded_path(&self.root);
        let path = decoded_path(uri);
        let relative = path
            .get(root_path.trim_end_matches('/').len()..)
            .unwrap_or_default();
        let components: Vec<&str> = relative
            .split('/')
            .filter(|component| !component.is_empty())
            .collect();
        let compared = if is_dir {
            components.len()
        } else {
            components.len().saturating_sub(1)
        };
        (0..compared).any(|index| {
            let component = components[index];
            SNAPSHOT_FOLDERS.contains(&component)
                || self.is_dependency_folder(&components[..index], component)
        })
    }

    /// Whether the folder `name`, reached from the root through `parents`,
    /// holds build output or installed dependencies: it has one of the
    /// names in [`DEPENDENCY_FOLDERS`] and its marker is there. Only a
    /// folder with one of those names is looked at on disk.
    fn is_dependency_folder(&self, parents: &[&str], name: &str) -> bool {
        let Some((_, marker)) = DEPENDENCY_FOLDERS.iter().find(|(folder, _)| *folder == name) else {
            return false;
        };
        let key = format!("{}/{name}", parents.join("/"));
        if let Some(&known) = self.markers.borrow().get(&key) {
            return known;
        }
        let exists =
            |folder: &gio::File, file: &str| folder.child(file).query_exists(Some(&self.cancellable));
        let parent = parents
            .iter()
            .fold(gio::File::for_uri(&self.root), |folder, child| {
                folder.child(child)
            });
        let is_marked = match marker {
            Marker::Name => true,
            Marker::Beside(files) => files.iter().any(|file| exists(&parent, file)),
            Marker::Inside(files) => {
                let folder = parent.child(name);
                files.iter().any(|file| exists(&folder, file))
            }
        };
        self.markers.borrow_mut().insert(key, is_marked);
        is_marked
    }
}

/// The decoded path of a location.
fn decoded_path(uri: &str) -> String {
    split_location(uri)
        .map(|parts| unquote_lossy(&parts.path))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use rustix::io::Errno;
    use std::path::PathBuf;

    use super::*;

    /// Python's `IndexPolicyTests` use a cache directory that need not exist.
    const INDEX_DIRECTORY: &str = "/home/test/.cache/winspace";

    fn scope(root: &str, mounts: &[Mount]) -> IndexScope {
        IndexScope::for_root(root, Path::new(INDEX_DIRECTORY), mounts)
    }

    /// Ported from `v2.0.0:desktop/tests/test_release.py::IndexPolicyTests::test_whole_disk_still_excludes_tmp`
    /// parity: SRCH-031
    #[test]
    fn whole_disk_still_excludes_tmp() {
        assert!(!scope("file:///", &[]).admits("file:///tmp/private"));
    }

    /// Ported from `v2.0.0:desktop/tests/test_release.py::IndexPolicyTests::test_explicit_tmp_subtree_is_indexable`
    /// parity: SRCH-031
    #[test]
    fn explicit_tmp_subtree_is_indexable() {
        let root = "file:///tmp/my-project";
        assert!(scope(root, &[]).admits("file:///tmp/my-project/notes.txt"));
    }

    /// Ported from `v2.0.0:desktop/tests/test_release.py::IndexPolicyTests::test_selected_var_excludes_its_tmp_child`
    /// parity: SRCH-031
    #[test]
    fn selected_var_excludes_its_tmp_child() {
        assert!(!scope("file:///var", &[]).admits("file:///var/tmp/file"));
    }

    /// Ported from `v2.0.0:desktop/tests/test_release.py::IndexPolicyTests::test_index_database_remains_excluded`
    /// parity: SRCH-031
    #[test]
    fn index_database_remains_excluded() {
        let home = scope("file:///home/test", &[]);
        assert!(!home.admits("file:///home/test/.cache/winspace/search.sqlite3"));
        assert!(home.admits("file:///home/test/.cache/other"));
    }

    /// Ported from `v2.0.0:desktop/tests/test_release.py::IndexPolicyTests::test_nested_mounts_remain_excluded`
    /// parity: SRCH-031
    #[test]
    fn nested_mounts_remain_excluded() {
        let mounts = [Mount::new("/mnt/data/other-volume", "ext4")];
        assert!(!scope("file:///mnt/data", &mounts).admits("file:///mnt/data/other-volume/file"));
    }

    /// A folder tree below a fresh temporary folder: each path ending in
    /// `/` is a folder, every other one an empty file.
    fn tree(paths: &[&str]) -> (tempfile::TempDir, String) {
        let base = tempfile::tempdir().unwrap();
        for path in paths {
            let full = base.path().join(path);
            if path.ends_with('/') {
                fs::create_dir_all(&full).unwrap();
            } else {
                fs::create_dir_all(full.parent().unwrap()).unwrap();
                fs::write(&full, "").unwrap();
            }
        }
        let root = file_uri(base.path());
        (base, root)
    }

    /// A dependency folder beside or holding the project file that made it
    /// is refused, so a crawl neither stores its files nor descends into
    /// it.
    ///
    /// parity: SRCH-031
    #[test]
    fn dependency_folders_below_a_root_are_refused() {
        let (_base, root) = tree(&[
            "web/package.json",
            "web/node_modules/left-pad/index.js",
            "native/Cargo.toml",
            "native/target/debug/ox",
            "app/__pycache__/views.pyc",
            "app/.venv/pyvenv.cfg",
            "app/.venv/lib/python3.13/site-packages/",
            "php/composer.json",
            "php/vendor/acme/src/Client.php",
            "src/main.rs",
        ]);
        let project = scope(&root, &[]);
        let uri = |path: &str| format!("{root}/{path}");

        assert!(!project.admits(&uri("web/node_modules")));
        assert!(!project.admits(&uri("web/node_modules/left-pad/index.js")));
        assert!(!project.admits(&uri("native/target/debug/ox")));
        assert!(!project.admits(&uri("app/__pycache__/views.pyc")));
        assert!(!project.admits(&uri("app/.venv/lib/python3.13/site-packages")));
        assert!(!project.admits(&uri("php/vendor/acme/src/Client.php")));
        assert!(project.admits(&uri("web/package.json")));
        assert!(project.admits(&uri("src/main.rs")));
    }

    /// Safety rule "a user's own folder is never taken for build output":
    /// without the project file that makes a dependency folder, a folder
    /// with its name is the user's and is indexed.
    ///
    /// parity: SRCH-031
    #[test]
    fn folders_named_like_dependency_folders_without_their_project_file_are_admitted() {
        let (_base, root) = tree(&[
            "Sales/target/2027 plan.odt",
            "Accounts/vendor/invoice-0042.pdf",
            "Course/venv/notes.txt",
            "Course/node_modules/notes.txt",
            "Garden/.gradle/beds.txt",
            "Garden/bower_components/list.txt",
        ]);
        let home = scope(&root, &[]);
        let uri = |path: &str| format!("{root}/{path}");

        assert!(home.admits(&uri("Sales/target")));
        assert!(home.admits(&uri("Sales/target/2027%20plan.odt")));
        assert!(home.admits(&uri("Accounts/vendor/invoice-0042.pdf")));
        assert!(home.admits(&uri("Course/venv/notes.txt")));
        assert!(home.admits(&uri("Course/node_modules/notes.txt")));
        assert!(home.admits(&uri("Garden/.gradle/beds.txt")));
        assert!(home.admits(&uri("Garden/bower_components/list.txt")));
    }

    /// Names are compared as whole path components: a folder or file that
    /// only looks like one of the excluded names is still indexed.
    ///
    /// parity: SRCH-031
    #[test]
    fn names_that_only_look_like_dependency_folders_are_admitted() {
        let project = scope("file:///home/test/project", &[]);
        assert!(project.admits("file:///home/test/project/node_modules-old/index.js"));
        assert!(project.admits("file:///home/test/project/my-target/notes.txt"));
        assert!(project.admits("file:///home/test/project/my-target-notes.txt"));
        assert!(project.admits("file:///home/test/project/vendors/acme.txt"));
        assert!(project.admits("file:///home/test/project/targets.md"));
        // `build` and `dist` are too common to be excluded.
        assert!(project.admits("file:///home/test/project/build/output.o"));
        assert!(project.admits("file:///home/test/project/dist/app.js"));
    }

    /// A folder's marker is looked up once per scope: every item below it
    /// asks again, and on a network share each lookup is a round trip.
    ///
    /// parity: SRCH-031
    #[test]
    fn a_folders_marker_is_looked_up_once() {
        let (base, root) = tree(&["Sales/target/plan.odt"]);
        let home = scope(&root, &[]);
        let uri = |path: &str| format!("{root}/{path}");
        assert!(home.admits(&uri("Sales/target/plan.odt")));

        fs::write(base.path().join("Sales/Cargo.toml"), "").unwrap();

        assert!(home.admits(&uri("Sales/target/budget.odt")));
        assert!(!scope(&root, &[]).admits(&uri("Sales/target/budget.odt")));
    }

    /// A file is never taken for the folder that holds it: only a folder
    /// named `target` or `vendor` is build output or installed dependencies,
    /// so a file with that name is still indexed.
    ///
    /// parity: SRCH-031
    #[test]
    fn a_file_named_like_a_dependency_folder_is_admitted() {
        let (_base, root) = tree(&["Cargo.toml", "composer.json", "target/debug/notes.txt", "vendor"]);
        let project = scope(&root, &[]);
        let uri = |path: &str| format!("{root}/{path}");

        assert!(project.admits_kind(&uri("target"), false));
        assert!(project.admits_kind(&uri("vendor"), false));
        assert!(!project.admits_kind(&uri("target"), true));
        // The folders above the file are compared for a file too.
        assert!(!project.admits_kind(&uri("target/debug/notes.txt"), false));
    }

    /// Safety rule "the user's choice wins": a root named like a dependency
    /// folder is indexed, since the exclusion is for the folders below a
    /// root and never for the root itself.
    ///
    /// parity: SRCH-031
    #[test]
    fn a_root_named_like_a_dependency_folder_is_admitted() {
        let modules = "file:///home/test/project/node_modules";
        let root = scope(modules, &[]);
        assert!(root.admits(modules));
        assert!(root.admits("file:///home/test/project/node_modules/left-pad/index.js"));
        let cache = scope("file:///home/test/project/.venv", &[]);
        assert!(cache.admits("file:///home/test/project/.venv/bin/python"));
    }

    /// Ported from `v2.0.0:desktop/tests/test_v05.py::LiveTests::test_root_exclusions`
    /// parity: SRCH-031
    #[test]
    fn root_exclusions() {
        assert!(!scope("file:///", &[]).admits("file:///proc/1"));
        let without_exclusions = IndexScope {
            excluded: Vec::new(),
            ..scope("file:///", &[])
        };
        assert!(!without_exclusions.admits("file:///.snapshots/1"));
        assert!(!without_exclusions.admits("file:///.zfs/snapshot"));
    }

    /// The root's own mount is not "another filesystem", and a volume
    /// mounted below `/` is (SRCH-031).
    #[test]
    fn choosing_the_disk_leaves_out_other_mounted_volumes() {
        let mounts = [Mount::new("/", "ext4"), Mount::new("/media/demo/Backup", "ext4")];
        let disk = scope("file:///", &mounts);
        assert!(disk.admits("file:///home/demo/a.txt"));
        assert!(!disk.admits("file:///media/demo/Backup/a.txt"));
        assert!(scope("file:///media/demo/Backup", &mounts).admits("file:///media/demo/Backup/a.txt"));
    }

    #[test]
    fn items_outside_the_root_are_never_admitted() {
        let root = scope("file:///data", &[]);
        assert!(!root.admits("file:///data2/a"));
        assert!(!root.admits("smb://nas/share/a"));
    }

    /// parity: SRCH-030
    #[test]
    fn smb_and_network_mounts_are_network_roots() {
        let mounts = [
            Mount::new("/", "ext4"),
            Mount::new(PathBuf::from("/mnt/nas"), "nfs4"),
            Mount::new("/mnt/usb", "vfat"),
        ];
        let mounts = Some(mounts.as_slice());
        assert_eq!(RootStorage::of("smb://nas/share", mounts), RootStorage::Network);
        assert_eq!(
            RootStorage::of("file:///mnt/nas/projects", mounts),
            RootStorage::Network
        );
        assert_eq!(RootStorage::of("file:///mnt/usb", mounts), RootStorage::Local);
        assert_eq!(RootStorage::of("file:///home/demo", mounts), RootStorage::Local);
    }

    /// A remote location that is not SMB is never watched as if it were
    /// the local folder with the same path.
    ///
    /// parity: SRCH-030
    #[test]
    fn other_remote_locations_are_network_roots() {
        let mounts = [Mount::new("/", "ext4")];
        assert_eq!(
            RootStorage::of("sftp://host/home/demo", Some(&mounts)),
            RootStorage::Network
        );
        assert_eq!(
            RootStorage::of("dav://host/files", Some(&mounts)),
            RootStorage::Network
        );
    }

    /// Safety rule "an unknown filesystem is checked on a timer".
    ///
    /// parity: SRCH-030
    #[test]
    fn a_local_root_counts_as_network_without_the_mount_table() {
        assert_eq!(RootStorage::of("file:///home/demo", None), RootStorage::Network);
    }

    /// Safety rule "an unreadable mount table stops the scan": a local
    /// root fails, and a share, which needs no mount table, does not.
    ///
    /// parity: SRCH-031
    #[test]
    fn an_unreadable_mount_table_fails_only_local_scopes() {
        let unreadable = || {
            Err(SearchError::Io {
                path: PathBuf::from("/proc/self/mountinfo"),
                error: std::io::Error::from(Errno::ACCESS),
            })
        };
        let directory = Path::new(INDEX_DIRECTORY);

        let local = IndexScope::with_mount_table("file:///", directory, unreadable);
        let share = IndexScope::with_mount_table("smb://nas/share", directory, unreadable);

        assert!(matches!(local, Err(SearchError::Io { .. })));
        assert!(share.is_ok_and(|scope| scope.admits("smb://nas/share/a.pdf")));
    }
}
