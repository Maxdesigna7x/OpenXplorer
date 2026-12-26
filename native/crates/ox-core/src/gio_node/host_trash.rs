// SPDX-License-Identifier: AGPL-3.0-only
//! Moving a local item to the host's Trash directly, as the freedesktop
//! Trash specification describes, for when the Trash portal refuses or
//! `GLib` cannot name the item's description, and for the files and links
//! `GLib` would move there the same way, only slower
//! ([`GioNode::trash_item`](super::GioNode)).
//!
//! Inside Flatpak, GIO sends every local move to the Trash through
//! xdg-desktop-portal's Trash portal. The portal releases from 1.20.4 on
//! refuse many ordinary files: those whose Trash `files` or `info` folder
//! is not mode 0700, and on some versions any file whose folder the app
//! sees through a bind mount (flatpak/xdg-desktop-portal#1972 and #2052),
//! so Delete failed with an unexplained error while the AppImage and the
//! distribution packages, which trash the item themselves, worked. The
//! Flatpak may read and write the whole host file system
//! (`--filesystem=host`), so it can do what `GLib` does outside a sandbox:
//! write the `.trashinfo` description, then rename the item into the
//! Trash's `files` folder. The host's `GVfs`, which lists the Recycle Bin,
//! sees the item like any other.
//!
//! On every package, `GLib` also fails to trash an item whose name is more
//! than 238 bytes long: it writes the description through a temporary
//! `NAME.trashinfo.XXXXXX`, which passes the 255-byte limit on a file name.
//! Here the name the item takes in the Trash is shortened instead, and the
//! description keeps its full original path.
//!
//! The rules `GLib`'s `g_local_file_trash` follows:
//!
//! - An item on the same mount as the host's home Trash
//!   (`$XDG_DATA_HOME/Trash`) goes there, described by its absolute path.
//! - Any other item goes to the Trash at the top of its own mount:
//!   `$topdir/.Trash/$uid` when `.Trash` is a real folder with the sticky
//!   bit, otherwise `$topdir/.Trash-$uid`, described by its path relative
//!   to the top. A mount the desktop hides (the system's own folders,
//!   memory and kernel filesystems, bind mounts of a folder) has no Trash,
//!   nor does one the host's `fstab` marks `x-gvfs-notrash`.
//! - The description is created exclusively first and the item renamed
//!   without replacing anything (`RENAME_NOREPLACE`), so an item does not
//!   overwrite another one in the Trash; a failed rename removes the
//!   description again. A filesystem without that flag (some FUSE drives)
//!   is checked just before a plain rename instead, which another program
//!   writing the same name in that instant could still lose.
//! - It never falls back to a permanent delete (XFER-014): where there is
//!   no Trash, the item stays where it was.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use percent_encoding::{percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, StatxFlags, CWD};
use rustix::io::Errno;

use crate::sizes::mounts::{self, Mount};
use crate::transfer::{Cancellation, TransferError};

/// The `files` and `info` folders of a Trash folder.
const FILES: &str = "files";
const INFO: &str = "info";
/// The suffix of an item's description in `info`.
const TRASHINFO: &str = ".trashinfo";
/// The longest file name most filesystems allow, in bytes.
const NAME_MAX: usize = 255;
/// How many names are tried before giving up on finding a free one.
const NAME_ATTEMPTS: u32 = 10_000;

/// What a `Path=` key escapes: everything but letters, digits, `-._~` and
/// the `/` between folders, as `GLib`'s `g_uri_escape_string (path, "/",
/// FALSE)` does.
const PATH_ESCAPES: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');

/// Mount points `GLib` counts as part of the system (`g_unix_is_mount_path_system_internal`),
/// whose items have no Trash.
const SYSTEM_MOUNT_POINTS: &[&str] = &[
    "/",
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/home",
    "/lib",
    "/lib64",
    "/libexec",
    "/live/cow",
    "/live/image",
    "/media",
    "/mnt",
    "/net",
    "/opt",
    "/proc",
    "/rescue",
    "/root",
    "/run",
    "/sbin",
    "/srv",
    "/sys",
    "/tmp",
    "/usr",
    "/usr/local",
    "/usr/src",
    "/var",
    "/var/crash",
    "/var/local",
    "/var/log",
    "/var/log/audit",
    "/var/mail",
    "/var/run",
    "/var/tmp",
];

/// Filesystems `GLib` counts as part of the system (`g_unix_is_system_fs_type`).
const SYSTEM_FILESYSTEMS: &[&str] = &[
    "autofs",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "ecryptfs",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nfsd",
    "nsfs",
    "overlay",
    "proc",
    "pstore",
    "rootfs",
    "rpc_pipefs",
    "securityfs",
    "selinuxfs",
    "sysfs",
    "tmpfs",
    "tracefs",
];

/// Where the user's files go when they are moved to the Trash: the host's
/// data folder and the user's ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HostTrash {
    /// The host's `$XDG_DATA_HOME`, holding the home Trash.
    pub(super) data_home: PathBuf,
    /// The user whose Trash folders on other drives are used.
    pub(super) uid: u32,
}

impl HostTrash {
    /// The Trash of the user running the app, on the host.
    pub(super) fn of_user() -> Self {
        Self {
            data_home: crate::integration::host_data_home(),
            uid: rustix::process::getuid().as_raw(),
        }
    }

    /// Moves the local item at `path` to the Trash.
    ///
    /// # Errors
    ///
    /// [`TransferError::Cancelled`] when `cancel` was cancelled,
    /// [`TransferError::NotSupported`] with `no_trash` where the item has
    /// no Trash, and the error of reading the item or writing the Trash
    /// otherwise. On any error the item is where it was.
    pub(super) fn trash(
        &self,
        path: &Path,
        cancel: &Cancellation,
        no_trash: impl Fn() -> TransferError,
    ) -> Result<(), TransferError> {
        cancel.check()?;
        let Some((folder, name, placed)) = place_of(path)? else {
            return Err(no_trash());
        };
        let Some((trash, original)) = self.trash_for(path, &placed)? else {
            return Err(no_trash());
        };
        self.move_into(&trash, &original, (&folder, name), cancel, no_trash)
    }

    /// Moves the local item at `path` to the user's home Trash; `false`,
    /// with the item where it was, when it is on another mount.
    ///
    /// # Errors
    ///
    /// As [`Self::trash`].
    pub(super) fn trash_at_home(&self, path: &Path, cancel: &Cancellation) -> Result<bool, TransferError> {
        cancel.check()?;
        let Some((folder, name, placed)) = place_of(path)? else {
            return Ok(false);
        };
        let Some(home) = self.home_trash_for(&placed)? else {
            return Ok(false);
        };
        let gone = || Errno::XDEV.into();
        self.move_into(&home, path, (&folder, name), cancel, gone)?;
        Ok(true)
    }

    /// Describes the item `name` in `folder`, which was at `original`, in
    /// the Trash folder `trash` and renames it into it.
    fn move_into(
        &self,
        trash: &Path,
        original: &Path,
        (folder, name): (&OwnedFd, &OsStr),
        cancel: &Cancellation,
        no_trash: impl Fn() -> TransferError,
    ) -> Result<(), TransferError> {
        let info = open_own_folder(&trash.join(INFO), self.uid)?;
        let files = open_own_folder(&trash.join(FILES), self.uid)?;
        let description = describe(original);
        for attempt in 0..NAME_ATTEMPTS {
            cancel.check()?;
            let trash_name = unique_name(name, attempt);
            let mut info_name = trash_name.clone();
            info_name.push(TRASHINFO);
            match write_description(&info, &info_name, &description) {
                Ok(()) => {}
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
            match rename_without_replacing(folder, name, &files, &trash_name) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    let _ = rustix::fs::unlinkat(&info, &info_name, AtFlags::empty());
                    match error {
                        Errno::EXIST => {}
                        Errno::XDEV => return Err(no_trash()),
                        error => return Err(error.into()),
                    }
                }
            }
        }
        Err(Errno::EXIST.into())
    }

    /// The home Trash, made when missing, for an item on its mount.
    fn home_trash_for(&self, item: &Placed) -> Result<Option<PathBuf>, TransferError> {
        let home = self.data_home.join("Trash");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&home)?;
        let home_status = rustix::fs::statx(CWD, &home, AtFlags::empty(), StatxFlags::MNT_ID)?;
        Ok(Placed::of(&home_status).is_same_mount(item).then_some(home))
    }

    /// The Trash folder for the item at `path`, placed as `item`, and the
    /// path its description names; `None` where the item has no Trash.
    fn trash_for(&self, path: &Path, item: &Placed) -> Result<Option<(PathBuf, PathBuf)>, TransferError> {
        if let Some(home) = self.home_trash_for(item)? {
            return Ok(Some((home, path.to_path_buf())));
        }
        let Some(mount_id) = item.mount else {
            return Ok(None);
        };
        let mounts = mounts::read_mounts()?;
        // A mount listed later on the same point is on top; IDs are unique.
        let Some(mount) = mounts.iter().find(|mount| mount.id == mount_id) else {
            return Ok(None);
        };
        if is_system_mount(mount) || refuses_trash(&mount.point) {
            return Ok(None);
        }
        // The folder may be reached through a link (`~/USB` for
        // `/run/media/demo/USB`); its real path lies under the mount point.
        let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
            return Ok(None);
        };
        let resolved = std::fs::canonicalize(folder)?.join(name);
        let Ok(relative) = resolved.strip_prefix(&mount.point) else {
            return Ok(None);
        };
        let Some(trash) = self.top_trash(&mount.point) else {
            return Ok(None);
        };
        Ok(Some((trash, relative.to_path_buf())))
    }

    /// The user's Trash folder at the top of the mount at `top`:
    /// `.Trash/$uid` under a shared `.Trash` with the sticky bit, otherwise
    /// `.Trash-$uid`, made when missing. Neither may be a link or belong
    /// to anyone else.
    fn top_trash(&self, top: &Path) -> Option<PathBuf> {
        let uid = self.uid.to_string();
        let shared = top.join(".Trash");
        let is_shared = std::fs::symlink_metadata(&shared).is_ok_and(|status| {
            status.file_type().is_dir() && status.permissions().mode() & Mode::SVTX.bits() != 0
        });
        if is_shared {
            let trash = shared.join(&uid);
            if make_own_folder(&trash, self.uid) {
                return Some(trash);
            }
        }
        let trash = top.join(format!(".Trash-{uid}"));
        make_own_folder(&trash, self.uid).then_some(trash)
    }
}

/// The folder that holds the item at `path`, opened, the item's name and
/// where it is; `None` for a root.
fn place_of(path: &Path) -> Result<Option<(OwnedFd, &OsStr, Placed)>, TransferError> {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(None);
    };
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let folder = rustix::fs::open(folder, flags, Mode::empty())?;
    let item = rustix::fs::statx(&folder, name, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::MNT_ID)?;
    Ok(Some((folder, name, Placed::of(&item))))
}

/// Which filesystem, and through which mount, an item is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Placed {
    device: (u32, u32),
    mount: Option<u64>,
}

impl Placed {
    fn of(status: &rustix::fs::Statx) -> Self {
        let has_mount = status.stx_mask & StatxFlags::MNT_ID.bits() != 0;
        Self {
            device: (status.stx_dev_major, status.stx_dev_minor),
            mount: has_mount.then_some(status.stx_mnt_id),
        }
    }

    /// Whether a rename can move an item between the two places: the same
    /// filesystem through the same mount, where the kernel says which.
    fn is_same_mount(&self, other: &Placed) -> bool {
        let same_mount = match (self.mount, other.mount) {
            (Some(own), Some(theirs)) => own == theirs,
            _ => true,
        };
        self.device == other.device && same_mount
    }
}

/// Whether the desktop hides `mount` as part of the system, as `GLib`'s
/// `g_unix_mount_is_system_internal` does, so its items have no Trash.
fn is_system_mount(mount: &Mount) -> bool {
    let point = mount.point.as_os_str().as_bytes();
    SYSTEM_FILESYSTEMS.contains(&mount.filesystem.as_str())
        || SYSTEM_MOUNT_POINTS.iter().any(|system| system.as_bytes() == point)
        || [b"/dev/".as_slice(), b"/proc/", b"/sys/"]
            .iter()
            .any(|prefix| point.starts_with(prefix))
        || point.ends_with(b"/.gvfs")
        // A bind mount of a folder rather than a whole filesystem.
        || mount.root.as_os_str() != "/"
}

/// The host's table of mounts, which `--filesystem=host` shows under
/// `/run/host`.
const HOST_FSTAB: &str = "/run/host/etc/fstab";

/// Whether the host's `fstab` gives the mount at `point` the
/// `x-gvfs-notrash` option, which tells `GLib` and `GVfs` to give its items
/// no Trash.
fn refuses_trash(point: &Path) -> bool {
    std::fs::read(HOST_FSTAB).is_ok_and(|table| fstab_refuses_trash(&table, point))
}

/// [`refuses_trash`] for the `fstab` contents `table`.
fn fstab_refuses_trash(table: &[u8], point: &Path) -> bool {
    table.split(|&byte| byte == b'\n').any(|line| {
        let mut fields = line
            .split(u8::is_ascii_whitespace)
            .filter(|field| !field.is_empty());
        let (Some(source), Some(mount_point), Some(_), Some(options)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        !source.starts_with(b"#")
            && mounts::unescape_octal(mount_point) == point.as_os_str().as_bytes()
            && options
                .split(|&byte| byte == b',')
                .any(|option| option == b"x-gvfs-notrash")
    })
}

/// Makes the folder `path` (mode 0700) unless it exists, and says whether
/// it is now a real folder, not a link, that belongs to `uid`.
fn make_own_folder(path: &Path, uid: u32) -> bool {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return false,
    }
    std::fs::symlink_metadata(path).is_ok_and(|status| status.file_type().is_dir() && status.uid() == uid)
}

/// Opens the folder `path` of a Trash folder, made with mode 0700 when
/// missing; a link or someone else's folder is refused.
fn open_own_folder(path: &Path, uid: u32) -> Result<OwnedFd, TransferError> {
    if !make_own_folder(path, uid) {
        return Err(Errno::ACCESS.into());
    }
    Ok(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// Creates `name` in `info` exclusively and writes `description` to it.
fn write_description(info: &impl AsFd, name: &OsStr, description: &str) -> Result<(), Errno> {
    let file = rustix::fs::openat(
        info,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?;
    let mut file = std::fs::File::from(file);
    if let Err(error) = file.write_all(description.as_bytes()) {
        let _ = rustix::fs::unlinkat(info, name, AtFlags::empty());
        return Err(Errno::from_io_error(&error).unwrap_or(Errno::IO));
    }
    Ok(())
}

/// Renames `name` in `from` to `to_name` in `to` without replacing an item
/// already there. A filesystem that cannot promise that is checked first,
/// which leaves a moment in which another program could create the name.
fn rename_without_replacing(
    from: &impl AsFd,
    name: &OsStr,
    to: &impl AsFd,
    to_name: &OsStr,
) -> Result<(), Errno> {
    match rustix::fs::renameat_with(from, name, to, to_name, RenameFlags::NOREPLACE) {
        Err(Errno::INVAL | Errno::NOSYS) => {}
        result => return result,
    }
    match rustix::fs::statat(to, to_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Err(Errno::EXIST),
        Err(Errno::NOENT) => rustix::fs::renameat(from, name, to, to_name),
        Err(error) => Err(error),
    }
}

/// The `.trashinfo` description of an item that was at `original`, moved
/// to the Trash now.
fn describe(original: &Path) -> String {
    let path = percent_encode(original.as_os_str().as_bytes(), PATH_ESCAPES);
    let deleted = glib::DateTime::now_local()
        .and_then(|now| now.format("%Y-%m-%dT%H:%M:%S"))
        .map_or_else(|_| "9999-12-31T23:59:59".to_owned(), |text| text.to_string());
    format!("[Trash Info]\nPath={path}\nDeletionDate={deleted}\n")
}

/// The name the item `name` takes in the Trash on try `attempt`: its own
/// name first, then a number before its extension (`notes.2.txt`), as
/// `GLib` names them, shortened so that its description's name fits.
fn unique_name(name: &OsStr, attempt: u32) -> OsString {
    let bytes = name.as_bytes();
    let (stem, extension) = match bytes.iter().skip(1).position(|&byte| byte == b'.') {
        Some(dot) => bytes.split_at(dot + 1),
        None => (bytes, &[][..]),
    };
    let number = if attempt == 0 {
        String::new()
    } else {
        format!(".{}", attempt + 1)
    };
    let longest = NAME_MAX - TRASHINFO.len();
    let mut stem = stem;
    let mut extension = extension;
    if stem.len() + number.len() + extension.len() > longest {
        extension = &extension[..extension.len().min(longest / 2)];
        stem = &stem[..fitting(stem, longest - number.len() - extension.len())];
    }
    let mut unique = stem.to_vec();
    unique.extend_from_slice(number.as_bytes());
    unique.extend_from_slice(extension);
    OsString::from_vec(unique)
}

/// How many bytes of `text` fit in `limit` without splitting a UTF-8
/// character, when `text` is UTF-8.
fn fitting(text: &[u8], limit: usize) -> usize {
    let mut end = limit.min(text.len());
    if let Ok(text) = std::str::from_utf8(text) {
        while !text.is_char_boundary(end) {
            end -= 1;
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn no_trash() -> TransferError {
        TransferError::NotSupported("no Trash".into())
    }

    /// A Trash in a temporary data folder, for the user running the test.
    fn trash_in(data_home: &Path) -> HostTrash {
        HostTrash {
            data_home: data_home.to_path_buf(),
            uid: rustix::process::getuid().as_raw(),
        }
    }

    /// parity: XFER-014
    #[test]
    fn an_item_on_the_home_drive_goes_to_the_home_trash_with_its_description() {
        let root = tempfile::tempdir().unwrap();
        let item = root.path().join("Downloads/x y.exe");
        fs::create_dir_all(item.parent().unwrap()).unwrap();
        fs::write(&item, b"demo").unwrap();
        let data_home = root.path().join("share");

        trash_in(&data_home)
            .trash(&item, &Cancellation::new(), no_trash)
            .unwrap();

        assert!(!item.exists());
        let trash = data_home.join("Trash");
        assert_eq!(fs::read(trash.join("files/x y.exe")).unwrap(), b"demo");
        let info = fs::read_to_string(trash.join("info/x y.exe.trashinfo")).unwrap();
        let escaped = percent_encode(item.as_os_str().as_bytes(), PATH_ESCAPES).to_string();
        assert!(info.starts_with(&format!("[Trash Info]\nPath={escaped}\nDeletionDate=")));
        assert!(escaped.ends_with("/x%20y.exe"));
        let mode = fs::metadata(trash.join(FILES)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_name_already_in_the_trash_is_never_replaced() {
        let root = tempfile::tempdir().unwrap();
        let data_home = root.path().join("share");
        let trash = trash_in(&data_home);
        let item = root.path().join("notes.txt");
        fs::write(&item, b"first").unwrap();
        trash.trash(&item, &Cancellation::new(), no_trash).unwrap();
        // An item without a description, which the description check alone misses.
        fs::write(data_home.join("Trash/files/notes.2.txt"), b"stray").unwrap();
        fs::write(&item, b"second").unwrap();

        trash.trash(&item, &Cancellation::new(), no_trash).unwrap();

        let files = data_home.join("Trash/files");
        assert_eq!(fs::read(files.join("notes.txt")).unwrap(), b"first");
        assert_eq!(fs::read(files.join("notes.2.txt")).unwrap(), b"stray");
        assert_eq!(fs::read(files.join("notes.3.txt")).unwrap(), b"second");
        assert!(data_home.join("Trash/info/notes.3.txt.trashinfo").exists());
        assert!(!data_home.join("Trash/info/notes.2.txt.trashinfo").exists());
    }

    #[test]
    fn a_cancelled_move_leaves_the_item_in_place() {
        let root = tempfile::tempdir().unwrap();
        let item = root.path().join("kept.txt");
        fs::write(&item, b"demo").unwrap();
        let cancel = Cancellation::new();
        cancel.cancel();

        let result = trash_in(&root.path().join("share")).trash(&item, &cancel, no_trash);

        assert_eq!(result, Err(TransferError::Cancelled));
        assert!(item.exists());
    }

    #[test]
    fn trash_names_count_before_the_extension_and_fit_the_description() {
        assert_eq!(unique_name(OsStr::new("a.tar.gz"), 0), "a.tar.gz");
        assert_eq!(unique_name(OsStr::new("a.tar.gz"), 1), "a.2.tar.gz");
        assert_eq!(unique_name(OsStr::new(".bashrc"), 2), ".bashrc.3");
        let long = "é".repeat(127);
        let name = unique_name(OsStr::new(&long), 9);
        assert!(name.len() + TRASHINFO.len() <= NAME_MAX);
        assert!(name.to_str().is_some_and(|name| name.ends_with(".10")));
    }

    /// parity: XFER-014
    #[test]
    fn a_name_too_long_for_its_description_is_shortened_in_the_trash_only() {
        let root = tempfile::tempdir().unwrap();
        let data_home = root.path().join("share");
        // A browser download named up to the 255-byte limit: 250 bytes,
        // which `GLib` cannot trash.
        let name = format!(
            "{}, Monthly and weekly report a.xlsx",
            "Quarterly totals 2026-Q1".repeat(9)
        );
        assert_eq!(name.len(), 250);
        let item = root.path().join("Downloads").join(&name);
        fs::create_dir_all(item.parent().unwrap()).unwrap();
        fs::write(&item, b"demo").unwrap();

        trash_in(&data_home)
            .trash(&item, &Cancellation::new(), no_trash)
            .unwrap();

        assert!(!item.exists());
        let trash = data_home.join("Trash");
        let stored: Vec<_> = fs::read_dir(trash.join(FILES))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        let [stored] = stored.as_slice() else {
            panic!("one item in the Trash, found {stored:?}");
        };
        assert_eq!(stored.len() + TRASHINFO.len(), NAME_MAX);
        assert!(stored.as_bytes().ends_with(b".xlsx"));
        assert_eq!(fs::read(trash.join(FILES).join(stored)).unwrap(), b"demo");
        let mut info_name = stored.clone();
        info_name.push(TRASHINFO);
        let info = fs::read_to_string(trash.join(INFO).join(info_name)).unwrap();
        let escaped = percent_encode(item.as_os_str().as_bytes(), PATH_ESCAPES).to_string();
        assert!(info.contains(&format!("\nPath={escaped}\n")));
    }

    #[test]
    fn system_mounts_and_bind_mounts_of_a_folder_have_no_trash() {
        let mount = |point: &str, filesystem: &str, root: &str| Mount {
            id: 1,
            device: (8, 1),
            root: PathBuf::from(root),
            point: PathBuf::from(point),
            filesystem: filesystem.into(),
            source: b"/dev/sda1".to_vec(),
            options: "rw".into(),
        };

        assert!(is_system_mount(&mount("/", "ext4", "/")));
        assert!(is_system_mount(&mount("/var", "btrfs", "/")));
        assert!(is_system_mount(&mount("/tmp/demo", "tmpfs", "/")));
        assert!(is_system_mount(&mount("/data", "ext4", "/data")));
        assert!(!is_system_mount(&mount("/run/media/demo/USB", "exfat", "/")));
    }

    #[test]
    fn a_mount_the_hosts_fstab_marks_notrash_has_no_trash() {
        let table = b"# /data ext4 x-gvfs-notrash\n\
UUID=1 /data ext4 defaults 0 2\n\
UUID=2 /mnt/Game\\040Disk ext4 defaults,x-gvfs-notrash 0 2\n";

        assert!(!fstab_refuses_trash(table, Path::new("/data")));
        assert!(fstab_refuses_trash(table, Path::new("/mnt/Game Disk")));
        assert!(!fstab_refuses_trash(table, Path::new("/srv")));
    }
}
