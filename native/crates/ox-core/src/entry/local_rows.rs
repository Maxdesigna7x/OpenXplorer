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
use std::sync::Arc;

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
    /// Precomputed `file:///.../` URI prefix so ordinary rows avoid allocating a `GLocalFile`.
    folder_uri_prefix: String,
    /// Effective user ID for fast `can_write` check from `statx` without an extra `accessat` syscall.
    euid: u32,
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
    own_folders: Vec<OsString>,
    is_home: bool,
    /// The names the enumerator has not listed.
    names: Vec<OsString>,
}

/// What one thread learned from GIO, kept for its next rows.
#[derive(Debug, Default)]
struct Learned {
    /// The user's and the group's name by their ids.
    owners: HashMap<(u32, u32), (Option<Arc<str>>, Option<Arc<str>>)>,
    /// The icon of each content type.
    icons: HashMap<String, Option<glib::Variant>>,
    /// Content type guessed per simple lowercase extension (avoids global GLib lock per row).
    content_types: HashMap<String, Arc<str>>,
    /// Human-readable type label cached per `(content_type, lowercase_ext)`.
    type_labels: HashMap<(String, String), Arc<str>>,
    /// Deduplicated `Arc<EntryMeta>` for files sharing identical timestamps/owner/mode.
    metas: HashMap<(Option<u64>, Option<u64>, u32, u32, Option<u32>), Arc<EntryMeta>>,
    /// Cached static MIME strings shared across all rows.
    folder_mime: Option<Arc<str>>,
    zerosize_mime: Option<Arc<str>>,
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
        let mut folder_uri_prefix = folder.uri().to_string();
        if !folder_uri_prefix.ends_with('/') {
            folder_uri_prefix.push('/');
        }
        let euid = rustix::process::geteuid().as_raw();
        let mut rows = Self {
            folder: folder.clone(),
            folder_uri_prefix,
            euid,
            handle,
            is_home: path == glib::home_dir(),
            own_folders: own_folders()
                .into_iter()
                .filter(|dir| dir.parent() == Some(path.as_path()))
                .filter_map(|dir| dir.file_name().map(OsStr::to_owned))
                .collect(),
            path,
            attributes: attributes.join(","),
            can_rename: first.can_rename,
            can_trash: first.can_trash,
            can_delete: first.can_delete,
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

    /// Reads every remaining row across worker threads into a single preallocated `Vec`
    /// without per-batch mutex contention, freeing `self.names` before combining chunks.
    pub(super) fn read_all_vec(mut self, cancellable: &gio::Cancellable) -> Result<Vec<Entry>, glib::Error> {
        let total = self.names.len();
        if total == 0 {
            return Ok(Vec::new());
        }
        let parts = total.div_ceil(NAMES_AT_ONCE);
        let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let readers = threads.min(MOST_READERS).min(parts).max(1);
        let next = AtomicUsize::new(0);
        let stopped = AtomicBool::new(false);
        let per_thread_cap = total / readers + NAMES_AT_ONCE;
        let read_worker = || -> Result<Vec<Entry>, glib::Error> {
            let mut learned = Learned::default();
            let mut local = Vec::with_capacity(per_thread_cap);
            while !stopped.load(Ordering::Relaxed) {
                if cancellable.is_cancelled() {
                    stopped.store(true, Ordering::Relaxed);
                    break;
                }
                let start = next.fetch_add(NAMES_AT_ONCE, Ordering::Relaxed);
                if start >= total {
                    break;
                }
                let names = &self.names[start..total.min(start + NAMES_AT_ONCE)];
                for name in names {
                    match self.read(name, &mut learned) {
                        Ok(Some(row)) => local.push(row),
                        Ok(None) => {}
                        Err(error) => {
                            stopped.store(true, Ordering::Relaxed);
                            return Err(error);
                        }
                    }
                }
            }
            Ok(local)
        };
        let chunks: Result<Vec<Vec<Entry>>, glib::Error> = std::thread::scope(|scope| {
            let helpers: Vec<_> = (1..readers)
                .map_while(|_| {
                    std::thread::Builder::new()
                        .name("ox-list-rows".into())
                        .spawn_scoped(scope, read_worker)
                        .ok()
                })
                .collect();
            let mut out = Vec::with_capacity(readers);
            out.push(read_worker()?);
            for helper in helpers {
                match helper.join() {
                    Ok(res) => out.push(res?),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            Ok(out)
        });
        let chunks = chunks?;
        // Free the 100k OsString list before combining chunks to cut peak RAM.
        self.names = Vec::new();
        cancellable.set_error_if_cancelled()?;
        let total_rows: usize = chunks.iter().map(Vec::len).sum();
        let mut iter = chunks.into_iter();
        let mut combined = iter.next().unwrap_or_default();
        // Reserve a small slack (256) so FileStore::extend_entries can absorb the
        // first GIO batch in-place without reallocating the whole 100k Vec.
        combined.reserve_exact(total_rows.saturating_sub(combined.len()) + 256);
        for chunk in iter {
            combined.extend(chunk);
        }
        Ok(combined)
    }

    /// Reads the rows, giving them to `deliver` from several threads, a
    /// part at a time and in no order, until it returns false or
    /// `cancellable` is cancelled.
    ///
    /// # Errors
    ///
    /// The first failure to read an item other than one deleted meanwhile,
    /// which is left out, as GIO's enumerator does.
    #[cfg(test)]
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
        let row = match self.read_ordinary(name, learned) {
            Some(row) => row,
            None => {
                let child = self.folder.child(name);
                match self.read_with_gio(&child) {
                    Ok(row) => row,
                    Err(error) if error.matches(gio::IOErrorEnum::NotFound) => return Ok(None),
                    Err(error) => return Err(error),
                }
            }
        };
        Ok(Some(row))
    }

    /// Whether the folder called `name` may be one GIO gives an icon of its
    /// own: any folder in the home folder is asked about, as newer GIOs
    /// know more of them than this one can name.
    fn may_be_own_folder(&self, name: &OsStr) -> bool {
        self.is_home || self.own_folders.iter().any(|own| own == name)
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

    /// The row of the item called `name`, when it is an ordinary file or
    /// folder; `None` leaves it to GIO.
    fn read_ordinary(&self, name: &OsStr, learned: &mut Learned) -> Option<Entry> {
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
            FileType::Directory if !self.may_be_own_folder(name) => (
                EntryKind::Directory,
                learned
                    .folder_mime
                    .get_or_insert_with(|| Arc::from(FOLDER_MIME_TYPE))
                    .clone(),
            ),
            FileType::RegularFile if facts.stx_size == 0 => (
                EntryKind::File,
                learned
                    .zerosize_mime
                    .get_or_insert_with(|| Arc::from("application/x-zerosize"))
                    .clone(),
            ),
            FileType::RegularFile => (EntryKind::File, learned.content_type(shown, name)),
            _ => return None,
        };
        let serialized_icon = learned.icon(&sniffed);
        let (owner, group) = learned.owner_lazy(facts.stx_uid, facts.stx_gid, || self.folder.child(name))?;
        let can_write = if self.euid != 0 && facts.stx_uid == self.euid {
            (mode & 0o200) != 0
        } else {
            rustix::fs::accessat(&self.handle, name, rustix::fs::Access::WRITE_OK, AtFlags::empty()).is_ok()
        };
        let content_type = sniffed;
        let uri = child_uri(&self.folder_uri_prefix, shown);
        let classification = classify_entry(&ItemMetadata {
            kind,
            uri: &uri,
            content_type: Some(&content_type),
            target_uri: None,
            has_virtual_flag: false,
        });
        let is_dir = classification.is_dir();
        let label = learned.cached_type_label(classification.folder_type, &content_type, shown);
        let created = has(StatxFlags::BTIME)
            .then(|| stamp(facts.stx_btime.tv_sec))
            .flatten();
        let accessed = stamp(facts.stx_atime.tv_sec);
        let permissions = Some(mode & PERMISSION_BITS);
        let meta = learned.intern_meta(
            created,
            accessed,
            facts.stx_uid,
            facts.stx_gid,
            owner,
            group,
            permissions,
        );
        Some(Entry {
            uri,
            name: shown.to_owned(),
            kind,
            is_dir,
            is_virtual: classification.is_virtual,
            can_operate: classification.can_operate,
            target_uri: classification.target_uri,
            size: (!is_dir).then_some(facts.stx_size),
            type_label: label,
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
            meta,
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

/// Percent-encode a single UTF-8 filename component onto `prefix` matching `gio::File::uri()`.
fn child_uri(prefix: &str, name: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(prefix.len() + name.len());
    out.push_str(prefix);
    for b in name.bytes() {
        // RFC 3986 unreserved + GIO's unescaped path characters (matches g_filename_to_uri).
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
            )
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

impl Learned {
    /// Cached content-type guess for simple single-extension filenames.
    fn content_type(&mut self, shown: &str, name: &OsStr) -> Arc<str> {
        if let Some(dot) = shown.rfind('.') {
            let ext = &shown[dot + 1..];
            if dot > 0
                && !ext.is_empty()
                && ext.len() <= 8
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                && !shown[..dot].contains('.')
            {
                let key = ext.to_ascii_lowercase();
                if let Some(found) = self.content_types.get(&key) {
                    return found.clone();
                }
                let guessed: Arc<str> =
                    Arc::from(gio::content_type_guess(Some(name), None::<&[u8]>).0.as_str());
                self.content_types.insert(key, guessed.clone());
                return guessed;
            }
        }
        Arc::from(gio::content_type_guess(Some(name), None::<&[u8]>).0.as_str())
    }

    /// Cached human-readable type label when `folder_type` is `None`, keyed by `(content_type, ext)`.
    fn cached_type_label(
        &mut self,
        folder_type: Option<super::classify::FolderType>,
        content_type: &str,
        shown: &str,
    ) -> Arc<str> {
        if folder_type.is_none() {
            let ext = shown
                .rsplit_once('.')
                .filter(|(stem, e)| !stem.is_empty() && e.len() <= 12)
                .map(|(_, e)| e.to_ascii_lowercase())
                .unwrap_or_default();
            let key = (content_type.to_owned(), ext);
            if let Some(found) = self.type_labels.get(&key) {
                return found.clone();
            }
            let label: Arc<str> = Arc::from(type_label(folder_type, Some(content_type), shown));
            self.type_labels.insert(key, label.clone());
            return label;
        }
        Arc::from(type_label(folder_type, Some(content_type), shown))
    }

    /// Deduplicates `Arc<EntryMeta>` across rows sharing identical timestamps, owner and permissions.
    #[expect(clippy::too_many_arguments)]
    fn intern_meta(
        &mut self,
        created: Option<u64>,
        accessed: Option<u64>,
        uid: u32,
        gid: u32,
        owner: Option<Arc<str>>,
        group: Option<Arc<str>>,
        permissions: Option<u32>,
    ) -> Arc<EntryMeta> {
        let key = (created, accessed, uid, gid, permissions);
        if let Some(existing) = self.metas.get(&key) {
            return existing.clone();
        }
        let meta = Arc::new(EntryMeta {
            created,
            accessed,
            owner,
            group,
            permissions,
            ..EntryMeta::default()
        });
        if self.metas.len() < 4096 {
            self.metas.insert(key, meta.clone());
        }
        meta
    }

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

    /// The names of the user and the group that own the item, constructing `gio::File`
    /// only on the first cache miss per `(uid, gid)`.
    fn owner_lazy(
        &mut self,
        user: u32,
        group: u32,
        make_child: impl FnOnce() -> gio::File,
    ) -> Option<(Option<Arc<str>>, Option<Arc<str>>)> {
        if let Some(owner) = self.owners.get(&(user, group)) {
            return Some(owner.clone());
        }
        let child = make_child();
        let info = child
            .query_info(
                "owner::user,owner::group",
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                gio::Cancellable::NONE,
            )
            .ok()?;
        let name = |attribute: &str| super::attributes::string_attribute(&info, attribute).map(Arc::from);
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
        differs.type_label = format!("{}x", differs.type_label).into();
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
