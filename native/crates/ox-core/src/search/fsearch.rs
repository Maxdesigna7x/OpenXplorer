// SPDX-License-Identifier: AGPL-3.0-only
//! Read-only interoperability with `FSearch`'s FSDB 6.0 snapshot format.
//! The search keeps names and metadata in memory; it never copies the database
//! to another disk or changes `FSearch`'s configuration.

use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gio::prelude::*;

use super::query::{SearchHit, SearchQuery, SearchResults, MAX_QUERY_CHARS, MAX_RESULT_LIMIT};
use super::{FacetMatcher, HiddenItems, RootStatus, SearchError};
use crate::entry::EntryKind;
use crate::location::file_uri;

const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000_000;
const NO_PARENT: u32 = u32::MAX;
const NAME_BLOCK_SIZE: usize = 256;
const SIGNATURE_WORDS: usize = 64;
type NameSignature = [u64; SIGNATURE_WORDS];

// Collisions in this filter can only cause us to read extra blocks.
// Every candidate still goes through the ordinary name matcher.
fn signature_bits(text: &[u8]) -> impl Iterator<Item = (usize, u64)> + '_ {
    text.windows(3).map(|gram| {
        let code = u32::from_le_bytes([gram[0], gram[1], gram[2], 0]);
        let hash = code.wrapping_mul(0x9e37_79b1);
        let slot = (hash >> 20) as usize;
        (slot / 64, 1 << (slot % 64))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Revision {
    device: u64,
    inode: u64,
    length: u64,
    seconds: i64,
    nanos: i64,
}

impl From<Metadata> for Revision {
    fn from(meta: Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            length: meta.len(),
            seconds: meta.mtime(),
            nanos: meta.mtime_nsec(),
        }
    }
}

#[derive(Debug, Default)]
struct Table {
    names: String,
    keys: String,
    rows: Vec<Record>,
    name_blocks: Vec<NameSignature>,
}

#[derive(Debug)]
struct Record {
    name_end: u32,
    key_end: u32,
    parent: u32,
    size: Option<std::num::NonZeroU64>,
    modified: Option<std::num::NonZeroU64>,
}

impl Table {
    fn name(&self, at: usize) -> &str {
        let start = at.checked_sub(1).map_or(0, |prev| self.rows[prev].name_end);
        &self.names[start as usize..self.rows[at].name_end as usize]
    }

    fn key(&self, at: usize) -> &str {
        let start = at.checked_sub(1).map_or(0, |prev| self.rows[prev].key_end);
        &self.keys[start as usize..self.rows[at].key_end as usize]
    }

    fn read_block(input: &mut impl Read, count: usize, flags: u64, folders: usize) -> io::Result<Self> {
        let mut table = Self {
            rows: Vec::with_capacity(count),
            ..Self::default()
        };
        let mut name = Vec::new();
        for _ in 0..count {
            let prefix = usize::from(u16::from_le_bytes(take(input)?));
            let suffix = usize::from(u16::from_le_bytes(take(input)?));
            if prefix > name.len() || prefix + suffix > 16_384 {
                return invalid();
            }
            name.resize(prefix + suffix, 0);
            input.read_exact(&mut name[prefix..])?;
            // A non-UTF-8 name is not converted into a different actionable path.
            if let Some(text) = std::str::from_utf8(&name)
                .ok()
                .filter(|name| !name.contains('\0'))
            {
                table.names.push_str(text);
                if text.is_ascii() {
                    let start = table.keys.len();
                    table.keys.push_str(text);
                    table.keys[start..].make_ascii_lowercase();
                } else {
                    table.keys.push_str(&text.to_lowercase());
                }
            }
            let size = property(input, flags & 4 != 0, true)?;
            let modified = property(input, flags & 8 != 0, false)?;
            let parent = u32::from_le_bytes(take(input)?);
            if parent != NO_PARENT && parent as usize >= folders {
                return invalid();
            }
            table.rows.push(Record {
                name_end: table.names.len().try_into().map_err(|_| invalid_error())?,
                key_end: table.keys.len().try_into().map_err(|_| invalid_error())?,
                parent,
                size,
                modified,
            });
        }
        table.build_name_blocks();
        Ok(table)
    }

    fn build_name_blocks(&mut self) {
        if self.rows.len() < NAME_BLOCK_SIZE {
            return;
        }
        self.name_blocks = (0..self.rows.len())
            .step_by(NAME_BLOCK_SIZE)
            .map(|start| {
                let mut signature = [0; SIGNATURE_WORDS];
                let end = (start + NAME_BLOCK_SIZE).min(self.rows.len());
                for row in start..end {
                    for (word, bit) in signature_bits(self.key(row).as_bytes()) {
                        signature[word] |= bit;
                    }
                }
                signature
            })
            .collect();
    }

    fn candidates<'a>(
        &'a self,
        required: &'a [(usize, u64)],
        cancellable: &'a gio::Cancellable,
    ) -> impl Iterator<Item = (usize, &'a Record)> + 'a {
        self.rows
            .chunks(NAME_BLOCK_SIZE)
            .enumerate()
            .take_while(|_| !cancellable.is_cancelled())
            .filter(move |(block, _)| {
                self.name_blocks.get(*block).is_none_or(|signature| {
                    required
                        .iter()
                        .all(|&(word, mask)| signature[word] & mask == mask)
                })
            })
            .flat_map(|(block, rows)| {
                rows.iter()
                    .enumerate()
                    .map(move |(offset, row)| (block * NAME_BLOCK_SIZE + offset, row))
            })
    }
}

fn property(
    input: &mut impl Read,
    present: bool,
    zero_valid: bool,
) -> io::Result<Option<std::num::NonZeroU64>> {
    if !present {
        return Ok(None);
    }
    let value = i64::from_le_bytes(take(input)?);
    Ok(u64::try_from(value).ok().and_then(|value| {
        if zero_valid {
            std::num::NonZeroU64::new(value + 1)
        } else {
            std::num::NonZeroU64::new(value)
        }
    }))
}

fn take<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn invalid_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Unsupported or incomplete FSearch snapshot",
    )
}

fn invalid<T>() -> io::Result<T> {
    Err(invalid_error())
}

fn read_string(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let bytes = u32::from_le_bytes(take(input)?) as usize;
    if bytes > 16_384 {
        return invalid();
    }
    let mut text = vec![0; bytes];
    input.read_exact(&mut text)?;
    Ok(text)
}

fn rule_count(input: &mut impl Read) -> io::Result<u32> {
    let count = u32::from_le_bytes(take(input)?);
    if count > 4096 {
        return invalid();
    }
    Ok(count)
}

#[derive(Debug)]
struct ScanRoot {
    path: PathBuf,
    one_filesystem: bool,
}

fn read_roots(input: &mut impl Read) -> io::Result<Vec<ScanRoot>> {
    let mut roots = Vec::new();
    for _ in 0..rule_count(input)? {
        let kind = u32::from_le_bytes(take(input)?);
        let path = PathBuf::from(std::ffi::OsString::from_vec(read_string(input)?));
        let [one_filesystem, active, _, _] = take(input)?;
        let last_scan = i64::from_le_bytes(take(input)?);
        let _duration_and_rescan_interval = take::<12>(input)?;
        let last_error = u32::from_le_bytes(take(input)?);
        let _counts_and_reason = take::<9>(input)?;
        if kind == 0
            && active == 1
            && last_scan > 0
            && last_error == 0
            && path.is_absolute()
            && !path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            roots.push(ScanRoot {
                path,
                one_filesystem: one_filesystem != 0,
            });
        }
    }
    Ok(roots)
}

fn read_hidden_rule(input: &mut impl Read) -> io::Result<bool> {
    for _ in 0..rule_count(input)? {
        let _kind_scope_target = take::<7>(input)?;
        read_string(input)?;
        let _active = take::<1>(input)?;
    }
    Ok(take::<1>(input)? == [1])
}

#[derive(Debug)]
struct Snapshot {
    folders: Table,
    files: Table,
    roots: Vec<ScanRoot>,
    hides_hidden: bool,
    known_folders: Mutex<HashMap<PathBuf, bool>>,
}

impl Snapshot {
    fn read(file: File, length: u64) -> io::Result<Self> {
        if length > MAX_SNAPSHOT_BYTES {
            return invalid();
        }
        let mut input = BufReader::with_capacity(1024 * 1024, file);
        if take::<7>(&mut input)? != *b"FSDB\x06\0\x01" {
            return invalid();
        }
        let flags = u64::from_le_bytes(take(&mut input)?);
        let _sort_flags = take::<8>(&mut input)?;
        let roots = read_roots(&mut input)?;
        let hides_hidden = read_hidden_rule(&mut input)?;
        let folders = u32::from_le_bytes(take(&mut input)?) as usize;
        let files = u32::from_le_bytes(take(&mut input)?) as usize;
        let folder_bytes = u64::from_le_bytes(take(&mut input)?);
        let file_bytes = u64::from_le_bytes(take(&mut input)?);
        let _header_checksum = take::<16>(&mut input)?;
        if folders + files > MAX_ENTRIES
            || folder_bytes.saturating_add(file_bytes) > length
            || folder_bytes / 8 < folders as u64
            || file_bytes / 8 < files as u64
        {
            return invalid();
        }
        let mut folder_block = (&mut input).take(folder_bytes);
        let folder_table = Table::read_block(&mut folder_block, folders, flags, folders)?;
        if folder_block.limit() != 0 {
            return invalid();
        }
        let mut file_block = input.take(file_bytes);
        let file_table = Table::read_block(&mut file_block, files, flags, folders)?;
        if file_block.limit() != 0 {
            return invalid();
        }
        Ok(Self {
            folders: folder_table,
            files: file_table,
            roots,
            hides_hidden,
            known_folders: Mutex::default(),
        })
    }

    fn covers(&self, path: &Path, mounts: &[PathBuf]) -> bool {
        self.roots.iter().any(|root| {
            path.starts_with(&root.path)
                && (!root.one_filesystem
                    || !mounts.iter().any(|mount| {
                        mount != &root.path && mount.starts_with(&root.path) && path.starts_with(mount)
                    }))
        })
    }

    fn has_folder(&self, path: &Path, cancellable: &gio::Cancellable) -> bool {
        if let Ok(cache) = self.known_folders.lock() {
            if let Some(found) = cache.get(path) {
                return *found;
            }
        }
        let basename = path.file_name().unwrap_or(path.as_os_str());
        let mut found = false;
        for at in 0..self.folders.rows.len() {
            if at % 1024 == 0 && cancellable.is_cancelled() {
                return false;
            }
            let name = std::ffi::OsStr::new(self.folders.name(at));
            if (name == basename || name == path.as_os_str()) && self.folder_path(at).as_deref() == Some(path)
            {
                found = true;
                break;
            }
        }
        if let Ok(mut cache) = self.known_folders.lock() {
            if cache.len() >= 1024 {
                cache.clear();
            }
            cache.insert(path.to_path_buf(), found);
        }
        found
    }

    // Parent chains can refer forward. The bound also guards against a
    // cyclic chain in a damaged or externally modified snapshot.
    fn folder_path(&self, mut at: usize) -> Option<PathBuf> {
        let mut parts = Vec::new();
        for _ in 0..256 {
            let name = self.folders.name(at);
            if name.is_empty() {
                return None;
            }
            let parent = self.folders.rows[at].parent as usize;
            if parent == at || parent == NO_PARENT as usize {
                let base = Path::new(name);
                if !base.is_absolute()
                    || base
                        .components()
                        .any(|part| part == std::path::Component::ParentDir)
                {
                    return None;
                }
                let mut path = base.to_path_buf();
                path.extend(parts.into_iter().rev());
                return Some(path);
            }
            if !is_component(name) {
                return None;
            }
            parts.push(name);
            at = parent;
        }
        None
    }
}

fn is_component(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/')
}

fn local_path(path: &Path, mounted: &[PathBuf], network: &[PathBuf]) -> bool {
    if network.iter().any(|root| path.starts_with(root)) {
        return false;
    }
    ["/media", "/mnt", "/run/media"]
        .into_iter()
        .find(|root| path.starts_with(root))
        .is_none_or(|prefix| {
            mounted
                .iter()
                .any(|root| root.starts_with(prefix) && path.starts_with(root))
        })
}

fn within_folder(path: &Path, folder: &Path, mounts: &[PathBuf]) -> bool {
    path.starts_with(folder)
        && !mounts
            .iter()
            .any(|mount| mount != folder && mount.starts_with(folder) && path.starts_with(mount))
}

#[derive(Debug, Default)]
struct Matcher {
    terms: Vec<String>,
    wildcards: Vec<super::NamePattern>,
    paths: Vec<String>,
    extensions: Vec<String>,
    directories: Option<bool>,
}

impl Matcher {
    fn parse(text: &str) -> Self {
        let mut matcher = Self::default();
        let mut quoted = false;
        let mut term = String::new();
        for ch in text.chars().chain(std::iter::once(' ')) {
            if ch == '"' {
                quoted = !quoted;
            } else if ch.is_whitespace() && !quoted {
                matcher.add(&term);
                term.clear();
            } else {
                term.push(ch);
            }
        }
        matcher.add(term.trim_end());
        matcher
    }

    fn add(&mut self, term: &str) {
        let word = term.to_lowercase();
        match word.as_str() {
            "" => (),
            "file:" => self.directories = Some(false),
            "folder:" => self.directories = Some(true),
            _ => {
                if let Some(ext) = word.strip_prefix("ext:") {
                    self.extensions
                        .extend(ext.split(';').filter(|ext| !ext.is_empty()).map(str::to_owned));
                } else if let Some(path) = word.strip_prefix("path:") {
                    self.paths.push(path.to_owned());
                } else if word.contains('/') {
                    self.paths.push(word);
                } else if super::is_wildcard(&word) {
                    self.wildcards.push(super::NamePattern::new(&word));
                } else {
                    self.terms.push(word);
                }
            }
        }
    }

    fn required_signature(&self) -> Vec<(usize, u64)> {
        let mut signature = [0; SIGNATURE_WORDS];
        for term in &self.terms {
            for (word, bit) in signature_bits(term.as_bytes()) {
                signature[word] |= bit;
            }
        }
        signature
            .into_iter()
            .enumerate()
            .filter(|&(_, bits)| bits != 0)
            .collect()
    }

    fn matches_name(&self, name: &str) -> bool {
        self.terms.iter().all(|term| name.contains(term))
            && self.wildcards.iter().all(|word| word.matches_lowercase(name, ""))
            && (self.extensions.is_empty()
                || name
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| self.extensions.iter().any(|choice| choice == ext)))
    }
}

/// A process-wide reader of the user's `FSearch` snapshot. It reloads if `FSearch`
/// replaces the file, and shares the decoded tables between concurrent searches.
#[derive(Debug, Default)]
pub struct FsearchSnapshot {
    cached: Mutex<Option<(Revision, Option<Arc<Snapshot>>)>>,
}

/// A page from `FSearch` and the information needed to continue in another index.
pub struct FsearchPage {
    /// Matches from this snapshot.
    pub results: SearchResults,
    /// All matched URIs, including skipped hits, when this provider ran out.
    pub exhausted_uris: Option<HashSet<String>>,
    /// Mounted paths that fall under a successfully scanned `FSearch` root.
    pub covered_mounts: Vec<PathBuf>,
    /// Explicitly scanned subtrees that a fallback walk can skip.
    pub covered_folders: Vec<PathBuf>,
}

/// Local path boundaries for a search of this snapshot.
pub struct FsearchScope<'a> {
    /// All mounted local disks, including the system disk.
    pub mounted: &'a [PathBuf],
    /// Network mounts to leave out.
    pub network: &'a [PathBuf],
    /// A physical folder whose descendants alone may match.
    pub folder: Option<&'a Path>,
}

impl FsearchSnapshot {
    /// Searches the current snapshot. Missing or incompatible snapshots and
    /// folders outside its scan roots return no source.
    ///
    /// # Errors
    /// An invalid or cancelled query.
    pub fn search(
        &self,
        file: &Path,
        query: &SearchQuery,
        offset: usize,
        facets: FacetMatcher,
        scope: FsearchScope<'_>,
        cancellable: &gio::Cancellable,
    ) -> Result<Option<FsearchPage>, SearchError> {
        if query.text.chars().count() > MAX_QUERY_CHARS {
            return Err(SearchError::QueryTooLong);
        }
        if cancellable.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let started = Instant::now();
        let Some(snapshot) = self.load(file) else {
            return Ok(None);
        };
        if cancellable.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let covers_hidden = query.hidden_items == HiddenItems::Skip || !snapshot.hides_hidden;
        if scope.folder.is_some_and(|folder| {
            !covers_hidden
                || !local_path(folder, scope.mounted, scope.network)
                || !snapshot.covers(folder, scope.mounted)
                || !snapshot.has_folder(folder, cancellable)
        }) {
            return Ok(None);
        }
        if cancellable.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let context = Selection {
            matcher: Matcher::parse(&query.text),
            facets,
            scope,
            hidden: query.hidden_items == HiddenItems::Include,
            offset,
            limit: query.limit.clamp(1, MAX_RESULT_LIMIT),
        };
        let (mut hits, exhausted_uris) = snapshot.find(&context, cancellable)?;
        let is_truncated = exhausted_uris.is_none();
        hits.truncate(context.limit);
        let mut covered_mounts = Vec::new();
        let mut covered_folders = Vec::new();
        if covers_hidden && exhausted_uris.is_some() && context.scope.folder.is_none() {
            for mount in context.scope.mounted {
                if snapshot.covers(mount, context.scope.mounted) && snapshot.has_folder(mount, cancellable) {
                    covered_mounts.push(mount.clone());
                }
            }
            covered_folders.extend(snapshot.roots.iter().map(|root| root.path.clone()));
        }
        if cancellable.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        Ok(Some(FsearchPage {
            results: SearchResults {
                hits,
                limit: context.limit,
                is_truncated,
                elapsed: started.elapsed(),
            },
            exhausted_uris,
            covered_mounts,
            covered_folders,
        }))
    }

    fn load(&self, path: &Path) -> Option<Arc<Snapshot>> {
        if !std::fs::symlink_metadata(path).ok()?.is_file() {
            return None;
        }
        let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(i32::try_from(flags).ok()?)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let revision = Revision::from(meta);
        let mut cached = self.cached.lock().ok()?;
        if let Some((_, snapshot)) = cached.as_ref().filter(|(seen, _)| *seen == revision) {
            return snapshot.clone();
        }
        let snapshot = Snapshot::read(file, revision.length).ok().map(Arc::new);
        *cached = Some((revision, snapshot.clone()));
        snapshot
    }
}

struct Selection<'a> {
    matcher: Matcher,
    facets: FacetMatcher,
    scope: FsearchScope<'a>,
    hidden: bool,
    offset: usize,
    limit: usize,
}

impl Snapshot {
    fn find(
        &self,
        selection: &Selection<'_>,
        cancellable: &gio::Cancellable,
    ) -> Result<(Vec<SearchHit>, Option<HashSet<String>>), SearchError> {
        let mut seen = HashSet::new();
        let mut hits = Vec::new();
        let required = selection.matcher.required_signature();
        let parent_terms: Vec<_> = selection
            .matcher
            .paths
            .iter()
            .filter_map(|path| {
                let (parent, _) = path.rsplit_once('/')?;
                (!parent.is_empty()).then_some(parent)
            })
            .collect();
        let mut viable_parents = if parent_terms.is_empty() && selection.scope.folder.is_none() {
            Vec::new()
        } else {
            vec![None; self.folders.rows.len()]
        };
        for (table, dir) in [(&self.folders, true), (&self.files, false)] {
            if selection.matcher.directories.is_some_and(|only| only != dir) {
                continue;
            }
            for (at, row) in table.candidates(&required, cancellable) {
                if !selection.matcher.matches_name(table.key(at)) {
                    continue;
                }
                if !dir && !viable_parents.is_empty() && row.parent != NO_PARENT {
                    let parent = row.parent as usize;
                    if !*viable_parents[parent].get_or_insert_with(|| {
                        self.folder_path(parent).is_some_and(|path| {
                            if selection
                                .scope
                                .folder
                                .is_some_and(|folder| !within_folder(&path, folder, selection.scope.mounted))
                            {
                                return false;
                            }
                            if parent_terms.is_empty() {
                                return true;
                            }
                            let key = path.to_string_lossy().to_lowercase();
                            parent_terms.iter().all(|part| key.contains(part))
                        })
                    }) {
                        continue;
                    }
                }
                let name = table.name(at);
                let size = row.size.map(|size| size.get() - 1).filter(|_| !dir);
                let modified = row.modified.map(std::num::NonZeroU64::get);
                if !selection.facets.matches_metadata(name, dir, size, modified, None) {
                    continue;
                }
                let path = if dir {
                    self.folder_path(at)
                } else if is_component(name) && row.parent != NO_PARENT {
                    self.folder_path(row.parent as usize)
                        .map(|parent| parent.join(name))
                } else {
                    None
                };
                let Some(path) = path else { continue };
                let hidden = path
                    .components()
                    .any(|part| part.as_os_str().as_encoded_bytes().first() == Some(&b'.'));
                if (!selection.hidden && hidden)
                    || !local_path(&path, selection.scope.mounted, selection.scope.network)
                    || selection.scope.folder.is_some_and(|folder| {
                        path == folder || !within_folder(&path, folder, selection.scope.mounted)
                    })
                {
                    continue;
                }
                if !selection.matcher.paths.is_empty() {
                    let key = path.to_string_lossy().to_lowercase();
                    if !selection.matcher.paths.iter().all(|part| key.contains(part)) {
                        continue;
                    }
                }
                if path.file_name().is_none()
                    || !seen.insert(file_uri(&path))
                    || seen.len() <= selection.offset
                {
                    continue;
                }
                if let Some(hit) = snapshot_hit(&path, name, dir, size, modified, hidden) {
                    hits.push(hit);
                }
                if hits.len() > selection.limit {
                    return Ok((hits, None));
                }
            }
        }
        if cancellable.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        Ok((hits, Some(seen)))
    }
}

fn snapshot_hit(
    path: &Path,
    name: &str,
    dir: bool,
    size: Option<u64>,
    modified: Option<u64>,
    hidden: bool,
) -> Option<SearchHit> {
    let parent = path.parent()?;
    let base = path.file_name()?;
    let type_label = if dir {
        crate::i18n::gettext("Folder")
    } else {
        let (kind, _) = gio::content_type_guess(Some(name), None);
        gio::content_type_get_description(&kind).into()
    };
    Some(SearchHit {
        uri: file_uri(path),
        parent_uri: file_uri(parent),
        name: base.to_string_lossy().into_owned(),
        is_dir: dir,
        size,
        modified,
        type_label,
        kind: if dir {
            EntryKind::Directory
        } else {
            EntryKind::File
        },
        is_hidden: hidden,
        path: path.to_string_lossy().into_owned(),
        cached_at: None,
        root_updated: None,
        root_status: RootStatus::Ready,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(items: &[(&str, u32)]) -> Vec<u8> {
        let mut data = Vec::new();
        for (name, parent) in items {
            data.extend(0_u16.to_le_bytes());
            data.extend(u16::try_from(name.len()).unwrap().to_le_bytes());
            data.extend(name.as_bytes());
            data.extend(42_i64.to_le_bytes());
            data.extend(100_i64.to_le_bytes());
            data.extend(parent.to_le_bytes());
        }
        data
    }

    fn fixture(path: &Path, files: &[(&str, u32)]) {
        let folders = block(&[
            ("/media/demo/disk", 0),
            ("/mnt/missing", 1),
            (".hidden", 0),
            ("Reports", 0),
            ("Reports-old", 0),
            ("NestedDisk", 3),
        ]);
        let names = block(files);
        let mut data = b"FSDB\x06\0\x01".to_vec();
        data.extend(15_u64.to_le_bytes());
        data.extend(0_u64.to_le_bytes());
        data.extend(1_u32.to_le_bytes());
        data.extend(0_u32.to_le_bytes());
        let root = b"/media/demo/disk";
        data.extend(u32::try_from(root.len()).unwrap().to_le_bytes());
        data.extend(root);
        data.extend([1, 1, 0, 0]);
        data.extend(1_730_000_000_i64.to_le_bytes());
        data.extend([0; 25]);
        data.extend([0; 5]);
        data.extend(6_u32.to_le_bytes());
        data.extend(u32::try_from(files.len()).unwrap().to_le_bytes());
        data.extend((folders.len() as u64).to_le_bytes());
        data.extend((names.len() as u64).to_le_bytes());
        data.extend([0; 16]);
        data.extend(folders);
        data.extend(names);
        std::fs::write(path, data).unwrap();
    }

    #[test]
    fn reads_a_snapshot_filters_unmounted_and_hidden_paths_and_reloads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fsearch.db");
        fixture(
            &path,
            &[
                ("Alpha.PDF", 0),
                ("Alpha.PDF", 0),
                ("Beta.pdf", 0),
                ("Hidden.pdf", 2),
                ("Offline.pdf", 1),
            ],
        );
        let reader = FsearchSnapshot::default();
        let mounted = [PathBuf::from("/"), PathBuf::from("/media/demo/disk")];
        let cancellable = gio::Cancellable::new();
        let mut query = SearchQuery::new("file: ext:pdf");
        query.limit = 1;
        let search = |offset| {
            reader
                .search(
                    &path,
                    &query,
                    offset,
                    FacetMatcher::default(),
                    FsearchScope {
                        mounted: &mounted,
                        network: &[],
                        folder: None,
                    },
                    &cancellable,
                )
                .unwrap()
                .unwrap()
                .results
        };
        let first = search(0);
        assert!(first.is_truncated);
        assert_eq!(first.hits[0].name, "Alpha.PDF");
        assert_eq!(first.hits[0].size, Some(42));
        assert_eq!(first.hits[0].modified, Some(100));
        let last = search(1);
        assert!(!last.is_truncated);
        assert_eq!(last.hits[0].name, "Beta.pdf");
        let replacement = path.with_extension("new");
        fixture(&replacement, &[("Replaced.pdf", 0)]);
        std::fs::rename(replacement, &path).unwrap();
        assert_eq!(search(0).hits[0].name, "Replaced.pdf");
        assert!(search(1).hits.is_empty());

        std::fs::write(&path, b"FSDB").unwrap();
        assert!(reader
            .search(
                &path,
                &query,
                0,
                FacetMatcher::default(),
                FsearchScope {
                    mounted: &mounted,
                    network: &[],
                    folder: None
                },
                &cancellable,
            )
            .unwrap()
            .is_none());
    }

    #[test]
    fn scopes_a_snapshot_to_a_real_indexed_folder_without_crossing_mounts_or_prefixes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fsearch.db");
        fixture(&path, &[("Report.pdf", 3), ("Other.pdf", 4), ("Nested.pdf", 5)]);
        let reader = FsearchSnapshot::default();
        let mounted = [
            PathBuf::from("/media/demo/disk"),
            PathBuf::from("/media/demo/disk/Reports/NestedDisk"),
        ];
        let cancellable = gio::Cancellable::new();
        let search = |folder| {
            reader
                .search(
                    &path,
                    &SearchQuery::new("pdf"),
                    0,
                    FacetMatcher::default(),
                    FsearchScope {
                        mounted: &mounted,
                        network: &[],
                        folder: Some(folder),
                    },
                    &cancellable,
                )
                .unwrap()
        };
        let page = search(Path::new("/media/demo/disk/Reports")).unwrap();
        assert!(!page.results.is_truncated);
        assert_eq!(page.results.hits.len(), 1);
        assert_eq!(page.results.hits[0].name, "Report.pdf");
        assert_eq!(
            page.exhausted_uris.unwrap(),
            HashSet::from(["file:///media/demo/disk/Reports/Report.pdf".to_owned(),])
        );
        assert!(search(Path::new("/media/demo/disk/Unavailable")).is_none());
        assert!(
            search(&mounted[1]).is_none(),
            "the scan is limited to one filesystem"
        );
    }

    #[test]
    #[ignore = "synthetic timing sample with ten million names"]
    fn benchmark_warm_snapshot_with_ten_million_names() {
        use std::fmt::Write;

        const FILES: u32 = 10_000_000;
        const NAME_BYTES: usize = "document-0000000.pdf".len();
        let mut files = Table {
            names: String::with_capacity(FILES as usize * NAME_BYTES),
            keys: String::with_capacity(FILES as usize * NAME_BYTES),
            rows: Vec::with_capacity(FILES as usize),
            name_blocks: Vec::new(),
        };
        for number in 0..FILES {
            write!(&mut files.names, "document-{number:07}.pdf").unwrap();
            let end = u32::try_from(files.names.len()).unwrap();
            files.rows.push(Record {
                name_end: end,
                key_end: end,
                parent: 0,
                size: None,
                modified: None,
            });
        }
        files.keys.push_str(&files.names);
        let mut snapshot = Snapshot {
            folders: Table {
                names: "/benchmark".to_owned(),
                keys: "/benchmark".to_owned(),
                rows: vec![Record {
                    name_end: 10,
                    key_end: 10,
                    parent: 0,
                    size: None,
                    modified: None,
                }],
                name_blocks: Vec::new(),
            },
            files,
            roots: Vec::new(),
            hides_hidden: false,
            known_folders: Mutex::default(),
        };
        for engine in ["full scan", "block filter"] {
            if engine == "block filter" {
                let started = Instant::now();
                snapshot.files.build_name_blocks();
                println!(
                    "Built {} name blocks in {:?}",
                    snapshot.files.name_blocks.len(),
                    started.elapsed()
                );
            }
            for (text, expected) in [("do", 51), ("document-9999999", 1), ("missing", 0)] {
                let selection = Selection {
                    matcher: Matcher::parse(text),
                    facets: FacetMatcher::default(),
                    scope: FsearchScope {
                        mounted: &[],
                        network: &[],
                        folder: None,
                    },
                    hidden: false,
                    offset: 0,
                    limit: 50,
                };
                let mut timings = Vec::new();
                for _ in 0..5 {
                    let started = Instant::now();
                    let (hits, _) = snapshot.find(&selection, &gio::Cancellable::new()).unwrap();
                    timings.push(started.elapsed());
                    assert_eq!(hits.len(), expected);
                }
                timings.sort_unstable();
                println!(
                    "10,000,000 names / {engine} / {text}: median {:?}, max {:?}",
                    timings[2], timings[4]
                );
            }
        }
    }
}
