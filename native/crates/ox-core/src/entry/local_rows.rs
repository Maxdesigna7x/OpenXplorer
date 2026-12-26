// SPDX-License-Identifier: AGPL-3.0-only
//! The rows of a large folder on this computer, read by several threads.
//!
//! GIO's enumerator reads a folder on one thread and asks its attribute
//! tables, which every thread of the process shares behind a lock, some
//! fifty times a row, so 100,000 local files took about two seconds. Once
//! the first screenful came from the enumerator, [`LocalRows`] reads the
//! folder's names in one go and shares them between threads. An ordinary
//! file or folder is read with `statx` straight into an [`Entry`]; GIO
//! still says what its type, icon and owner are, and is asked about the
//! whole item whenever anything is unusual: a link, a device, a name that
//! is not UTF-8, `lost+found` or one of the user's own folders.
//!
//! The rows are those the enumerator gives. That is checked for each
//! folder on the rows it already gave ([`LocalRows::open`]); a GIO that
//! lists differently reads the whole folder itself, as before.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::fd::OwnedFd;
use std::os::unix::fs::DirEntryExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gio::prelude::*;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, StatxFlags};

use super::classify::{classify_entry, ItemMetadata, FOLDER_MIME_TYPE};
use super::type_label::type_label;
use super::{entry_from_info, Entry, EntryKind, EntryMeta, LOCAL_LISTING_ATTRIBUTES};

/// Names each thread takes at a time.
const NAMES_AT_ONCE: usize = 128;
/// The most threads reading one folder.
const MOST_READERS: usize = 8;
/// Rows of the enumerator read again to check that both readers agree.
const ROWS_CHECKED: usize = 16;
/// Names put in the order of their inodes at a time, as GIO's enumerator
/// does, so a disk with moving heads reads them in one sweep.
const NAMES_IN_INODE_ORDER: usize = 1000;
/// The permission bits of a mode, without the file type.
const PERMISSION_BITS: u32 = 0o7777;
/// What GIO works out from the folder rather than the item, so it is the
/// same for every item of a folder without the sticky bit.
const FOLDER_WIDE: [&str; 3] = ["access::can-rename", "access::can-trash", "access::can-delete"];

/// A folder on this computer whose rows several threads read.
#[derive(Debug)]
pub(super) struct LocalRows {
    folder: gio::File,
    /// The folder's own path, open for looking items up in it.
    handle: OwnedFd,
    path: PathBuf,
    /// [`LOCAL_LISTING_ATTRIBUTES`] without the [`FOLDER_WIDE`] ones.
    attributes: String,
    can_rename: Option<bool>,
    can_trash: Option<bool>,
    can_delete: Option<bool>,
    /// The home folder and the user's Documents, Pictures and so on,
    /// which have icons of their own.
    own_folders: Vec<PathBuf>,
    /// The names the enumerator has not listed.
    names: Vec<OsString>,
}

/// What one thread learned from GIO, kept for its next rows.
#[derive(Debug, Default)]
struct Learned {
    /// The user's and the group's name by their ids.
    owners: HashMap<(u32, u32), (Option<String>, Option<String>)>,
    /// The icon of each content type.
    icons: HashMap<String, Option<glib::Variant>>,
}

impl LocalRows {
    /// The rest of `folder`, whose first rows, `listed`, the enumerator
    /// gave; `None` when the enumerator must read the rest: the folder is
    /// not on this computer's file systems, has a `.hidden` list or the
    /// sticky bit, whose rows depend on more than the item, or a row reads
    /// differently here than from the enumerator.
    pub(super) fn open(folder: &gio::File, listed: &[Entry]) -> Option<Self> {
        if !folder.is_native() || !folder.has_uri_scheme("file") {
            return None;
        }
        let first = listed.first()?;
        let path = folder.path()?;
        let handle = rustix::fs::open(
            &path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let mode = rustix::fs::fstat(&handle).ok()?.st_mode;
        if Mode::from_raw_mode(mode).contains(Mode::SVTX) {
            return None;
        }
        let attributes: Vec<&str> = LOCAL_LISTING_ATTRIBUTES
            .split(',')
            .filter(|attribute| !FOLDER_WIDE.contains(attribute))
            .collect();
        let mut rows = Self {
            folder: folder.clone(),
            handle,
            path,
            attributes: attributes.join(","),
            can_rename: first.can_rename,
            can_trash: first.can_trash,
            can_delete: first.can_delete,
            own_folders: own_folders(),
            names: Vec::new(),
        };
        let mut learned = Learned::default();
        let agrees = listed.iter().take(ROWS_CHECKED).all(|row| {
            let name = gio::File::for_uri(&row.uri).basename();
            let read = name.and_then(|name| rows.read(name.as_os_str(), &mut learned).ok().flatten());
            read.as_ref() == Some(row)
        });
        if !agrees {
            return None;
        }
        rows.names = rows.unlisted_names(listed)?;
        Some(rows)
    }

    /// The names in the folder that `listed` does not hold; `None` when
    /// they cannot be read or the folder has a `.hidden` list.
    fn unlisted_names(&self, listed: &[Entry]) -> Option<Vec<OsString>> {
        let listed: HashSet<OsString> = listed
            .iter()
            .filter_map(|row| gio::File::for_uri(&row.uri).basename())
            .map(PathBuf::into_os_string)
            .collect();
        let mut names = Vec::new();
        for item in std::fs::read_dir(&self.path).ok()? {
            let item = item.ok()?;
            names.push((item.ino(), item.file_name()));
        }
        for part in names.chunks_mut(NAMES_IN_INODE_ORDER) {
            part.sort_unstable_by_key(|(inode, _)| *inode);
        }
        if names.iter().any(|(_, name)| name == ".hidden") {
            return None;
        }
        let unlisted = names.into_iter().map(|(_, name)| name);
        Some(unlisted.filter(|name| !listed.contains(name)).collect())
    }

    /// Reads the rows, giving them to `deliver` from several threads, a
    /// part at a time and in no order, until it returns false or
    /// `cancellable` is cancelled.
    ///
    /// # Errors
    ///
    /// The first failure to read an item other than one deleted meanwhile,
    /// which is left out, as GIO's enumerator does.
    pub(super) fn read_all(
        &self,
        cancellable: &gio::Cancellable,
        deliver: impl Fn(Vec<Entry>) -> bool + Sync,
    ) -> Result<(), glib::Error> {
        let parts = self.names.len().div_ceil(NAMES_AT_ONCE);
        let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let readers = threads.min(MOST_READERS).min(parts);
        let next = AtomicUsize::new(0);
        let stopped = AtomicBool::new(false);
        let read_parts = || {
            let mut learned = Learned::default();
            while !stopped.load(Ordering::Relaxed) {
                let start = next.fetch_add(NAMES_AT_ONCE, Ordering::Relaxed);
                if start >= self.names.len() {
                    break;
                }
                let names = &self.names[start..self.names.len().min(start + NAMES_AT_ONCE)];
                let mut rows = Vec::with_capacity(names.len());
                for name in names {
                    match self.read(name, &mut learned) {
                        Ok(row) => rows.extend(row),
                        Err(error) => {
                            stopped.store(true, Ordering::Relaxed);
                            return Err(error);
                        }
                    }
                }
                if cancellable.is_cancelled() || !deliver(rows) {
                    stopped.store(true, Ordering::Relaxed);
                }
            }
            Ok(())
        };
        let outcome = std::thread::scope(|scope| {
            let helpers: Vec<_> = (1..readers)
                .map_while(|_| {
                    std::thread::Builder::new()
                        .name("ox-list-rows".into())
                        .spawn_scoped(scope, read_parts)
                        .ok()
                })
                .collect();
            let mut outcome = read_parts();
            for helper in helpers {
                match helper.join() {
                    Ok(read) => outcome = outcome.and(read),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            outcome
        });
        outcome?;
        cancellable.set_error_if_cancelled()
    }

    /// The row of the item called `name`; `None` once it is gone.
    fn read(&self, name: &OsStr, learned: &mut Learned) -> Result<Option<Entry>, glib::Error> {
        let child = self.folder.child(name);
        let row = match self.read_ordinary(name, &child, learned) {
            Some(row) => row,
            None => match self.read_with_gio(&child) {
                Ok(row) => row,
                Err(error) if error.matches(gio::IOErrorEnum::NotFound) => return Ok(None),
                Err(error) => return Err(error),
            },
        };
        Ok(Some(row))
    }

    /// Whether the folder called `name` may be one GIO gives an icon of its
    /// own: any folder in the home folder is asked about, as newer GIOs
    /// know more of them than this one can name.
    fn may_be_own_folder(&self, name: &OsStr) -> bool {
        self.path == glib::home_dir() || self.own_folders.contains(&self.path.join(name))
    }

    /// The row of `child` as GIO describes it.
    fn read_with_gio(&self, child: &gio::File) -> Result<Entry, glib::Error> {
        let info = child.query_info(
            &self.attributes,
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )?;
        let mut row = entry_from_info(child, &info);
        row.can_rename = self.can_rename;
        row.can_trash = self.can_trash;
        row.can_delete = self.can_delete;
        Ok(row)
    }

    /// The row of `child`, called `name`, when it is an ordinary file or
    /// folder; `None` leaves it to GIO.
    fn read_ordinary(&self, name: &OsStr, child: &gio::File, learned: &mut Learned) -> Option<Entry> {
        let shown = name.to_str()?;
        // GIO marks a name with this character as wrongly encoded.
        if shown.ends_with('~')
            || shown.ends_with(".desktop")
            || shown.ends_with(".lnk")
            || shown.chars().any(char::is_control)
            || shown.contains(char::REPLACEMENT_CHARACTER)
            || shown == "lost+found"
        {
            return None;
        }
        let facts = rustix::fs::statx(
            &self.handle,
            name,
            AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
            StatxFlags::BASIC_STATS | StatxFlags::BTIME,
        )
        .ok()?;
        let has = |field: StatxFlags| facts.stx_mask & field.bits() == field.bits();
        if !has(StatxFlags::BASIC_STATS) || facts.stx_mtime.tv_sec < 0 || facts.stx_atime.tv_sec < 0 {
            return None;
        }
        let stamp = |s: i64| u64::try_from(s).ok().filter(|t| *t != 0);
        let mode = u32::from(facts.stx_mode);
        let (kind, sniffed) = match FileType::from_raw_mode(mode) {
            FileType::Directory if !self.may_be_own_folder(name) => {
                (EntryKind::Directory, FOLDER_MIME_TYPE.to_owned())
            }
            FileType::RegularFile if facts.stx_size == 0 => {
                (EntryKind::File, "application/x-zerosize".to_owned())
            }
            FileType::RegularFile => (
                EntryKind::File,
                gio::content_type_guess(Some(name), None::<&[u8]>).0.to_string(),
            ),
            _ => return None,
        };
        let serialized_icon = learned.icon(&sniffed);
        let (owner, group) = learned.owner(facts.stx_uid, facts.stx_gid, child)?;
        let can_write =
            rustix::fs::accessat(&self.handle, name, rustix::fs::Access::WRITE_OK, AtFlags::empty()).is_ok();
        let content_type = sniffed;
        let uri = child.uri();
        let classification = classify_entry(&ItemMetadata {
            kind,
            uri: &uri,
            content_type: Some(&content_type),
            target_uri: None,
            has_virtual_flag: false,
        });
        let is_dir = classification.is_dir();
        Some(Entry {
            uri: uri.into(),
            name: shown.to_owned(),
            kind,
            is_dir,
            is_virtual: classification.is_virtual,
            can_operate: classification.can_operate,
            target_uri: classification.target_uri,
            size: (!is_dir).then_some(facts.stx_size),
            type_label: type_label(classification.folder_type, Some(&content_type), shown),
            content_type: Some(content_type),
            modified: stamp(facts.stx_mtime.tv_sec),
            is_hidden: shown.starts_with('.'),
            is_symlink: false,
            trash_orig_path: None,
            trash_deletion_date: None,
            can_rename: self.can_rename,
            can_trash: self.can_trash,
            can_delete: self.can_delete,
            can_write: Some(can_write),
            serialized_icon,
            meta: Box::new(EntryMeta {
                created: has(StatxFlags::BTIME)
                    .then(|| stamp(facts.stx_btime.tv_sec))
                    .flatten(),
                accessed: stamp(facts.stx_atime.tv_sec),
                owner,
                group,
                permissions: Some(mode & PERMISSION_BITS),
                ..EntryMeta::default()
            }),
        })
    }
}

/// The folders GIO gives icons of their own.
fn own_folders() -> Vec<PathBuf> {
    use glib::UserDirectory;

    let special = [
        UserDirectory::Desktop,
        UserDirectory::Documents,
        UserDirectory::Downloads,
        UserDirectory::Music,
        UserDirectory::Pictures,
        UserDirectory::PublicShare,
        UserDirectory::Templates,
        UserDirectory::Videos,
    ];
    let special = special.into_iter().filter_map(glib::user_special_dir);
    special.chain([glib::home_dir()]).collect()
}

impl Learned {
    /// The icon of `content_type`, as [`Entry::serialized_icon`] keeps it.
    fn icon(&mut self, content_type: &str) -> Option<glib::Variant> {
        if let Some(icon) = self.icons.get(content_type) {
            return icon.clone();
        }
        let icon = gio::content_type_get_icon(content_type).serialize();
        if let Some(icon) = &icon {
            // Laid out now, as `info::serialized_icon` does.
            let _ = icon.data();
        }
        self.icons.insert(content_type.to_owned(), icon.clone());
        icon
    }

    /// The names of the user and the group that own `child`, `None` for
    /// one GIO does not know; `None` when GIO cannot be asked.
    fn owner(
        &mut self,
        user: u32,
        group: u32,
        child: &gio::File,
    ) -> Option<(Option<String>, Option<String>)> {
        if let Some(owner) = self.owners.get(&(user, group)) {
            return Some(owner.clone());
        }
        let info = child
            .query_info(
                "owner::user,owner::group",
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                gio::Cancellable::NONE,
            )
            .ok()?;
        let name = |attribute: &str| super::attributes::string_attribute(&info, attribute);
        let owner = (name("owner::user"), name("owner::group"));
        self.owners.insert((user, group), owner.clone());
        Some(owner)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Mutex;

    use super::*;

    /// Every row of `folder` as GIO's enumerator gives it, by address.
    fn listed_by_gio(folder: &gio::File) -> Vec<Entry> {
        let enumerator = folder
            .enumerate_children(
                LOCAL_LISTING_ATTRIBUTES,
                gio::FileQueryInfoFlags::NONE,
                gio::Cancellable::NONE,
            )
            .expect("the folder opens");
        let mut rows = Vec::new();
        while let Some(info) = enumerator
            .next_file(gio::Cancellable::NONE)
            .expect("the folder lists")
        {
            let child = enumerator.child(&info);
            let row = entry_from_info(&child, &info);
            rows.push(row);
        }
        rows.sort_by(|a, b| a.uri.cmp(&b.uri));
        rows
    }

    /// Files and folders of many kinds, links, odd names and contents.
    fn varied_folder() -> tempfile::TempDir {
        let folder = tempfile::tempdir().expect("temporary folder");
        let path = folder.path();
        let files: [(&str, &[u8]); 14] = [
            ("notes.txt", b"text"),
            ("empty.txt", b""),
            ("empty", b""),
            ("README", b"plain words"),
            ("picture", b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
            ("data.bin", b"\0\x01\x02\xff"),
            ("photo.JPG", b"\xff\xd8\xff\xe0"),
            ("archive.tar.gz", b"\x1f\x8b"),
            ("part.STEP", b"ISO-10303-21;"),
            (".profile", b"export A=1"),
            ("R\u{e9}sum\u{e9} (1) + #2 50%.docx", b"PK\x03\x04"),
            ("marked \u{fffd}.txt", b"text"),
            ("script.py", b"#!/usr/bin/env python3\n"),
            ("backup.txt~", b"text"),
        ];
        for (name, contents) in files {
            fs::write(path.join(name), contents).expect("fixture file");
        }
        fs::write(path.join(OsStr::from_bytes(b"caf\xe9.txt")), b"text").expect("fixture file");
        fs::create_dir(path.join("Projects")).expect("fixture folder");
        fs::create_dir(path.join("lost+found")).expect("fixture folder");
        let read_only = path.join("read-only.txt");
        fs::write(&read_only, b"text").expect("fixture file");
        fs::set_permissions(&read_only, std::os::unix::fs::PermissionsExt::from_mode(0o444))
            .expect("permissions");
        let old = std::time::UNIX_EPOCH - std::time::Duration::from_hours(24);
        fs::File::options()
            .write(true)
            .open(path.join("notes.txt"))
            .and_then(|file| file.set_modified(old))
            .expect("a time before 1970");
        for (target, name) in [
            ("notes.txt", "Notes - Shortcut"),
            ("Projects", "Projects - Shortcut"),
            ("photo.JPG", "link.jpg"),
            ("gone", "Gone - Shortcut"),
        ] {
            std::os::unix::fs::symlink(path.join(target), path.join(name)).expect("link");
        }
        drop(std::os::unix::net::UnixListener::bind(path.join("socket")).expect("socket"));
        folder
    }

    /// Both readers give the same rows, whatever the items are.
    ///
    #[test]
    fn the_rows_are_those_gio_lists() {
        let folder = varied_folder();
        let file = gio::File::for_path(folder.path());
        let listed = listed_by_gio(&file);
        let rows = LocalRows::open(&file, &listed[..1]).expect("both readers agree");
        assert_eq!(rows.names.len(), listed.len() - 1);

        let read = Mutex::new(listed[..1].to_vec());
        rows.read_all(&gio::Cancellable::new(), |part| {
            read.lock().expect("no panic").extend(part);
            true
        })
        .expect("the folder reads");
        let mut read = read.into_inner().expect("no panic");
        read.sort_by(|a, b| a.uri.cmp(&b.uri));
        assert_eq!(read, listed);
    }

    /// Rows that depend on more than the item stay GIO's to read.
    ///
    #[test]
    fn a_hidden_list_and_a_sticky_folder_are_left_to_gio() {
        let folder = varied_folder();
        let file = gio::File::for_path(folder.path());
        let listed = listed_by_gio(&file);
        let mut differs = listed[0].clone();
        differs.type_label.push('x');
        assert!(LocalRows::open(&file, &[differs]).is_none(), "a row differs");

        let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        fs::set_permissions(folder.path(), mode(0o1755)).expect("permissions");
        assert!(LocalRows::open(&file, &listed[..1]).is_none(), "sticky");
        fs::set_permissions(folder.path(), mode(0o755)).expect("permissions");
        fs::write(folder.path().join(".hidden"), "notes.txt\n").expect("hidden list");
        assert!(LocalRows::open(&file, &listed[..1]).is_none(), "hidden list");
    }

    /// Reading stops once the listing no longer wants the rows.
    #[test]
    fn reading_stops_when_cancelled_or_not_wanted() {
        let folder = varied_folder();
        let file = gio::File::for_path(folder.path());
        let listed = listed_by_gio(&file);
        let rows = LocalRows::open(&file, &listed[..1]).expect("both readers agree");
        assert!(rows.read_all(&gio::Cancellable::new(), |_| false).is_ok());

        let cancelled = gio::Cancellable::new();
        cancelled.cancel();
        let error = RefCell::new(None);
        if let Err(cancelled) = rows.read_all(&cancelled, |_| true) {
            error.replace(Some(cancelled));
        }
        let error = error.into_inner().expect("cancelled");
        assert!(error.matches(gio::IOErrorEnum::Cancelled));
    }
}
