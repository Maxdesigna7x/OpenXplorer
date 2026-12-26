// SPDX-License-Identifier: AGPL-3.0-only
//! Searching a folder and its subfolders without the cache, by walking
//! them live.
//!
//! New in the native app, from Dolphin's search of a folder that no
//! desktop index covers (SRCH-035): the Python app filtered such a folder
//! only, and searched subfolders only in its opt-in cache. The walk reads
//! each folder once, level by level from the searched folder, and hands
//! the items whose names match over in batches as it finds them. It
//! enters what a scan of the cache would index and nothing else: never a
//! symbolic link, share or shortcut, never another mounted filesystem, a
//! system folder such as `/proc`, `/run` or `/tmp`, or snapshot history,
//! and at most 128 levels deep. A subfolder that cannot be read is left
//! out; only the searched folder itself failing is an error. A search of
//! names and contents also reads the text of the files whose names do not
//! match ([`super::contents`], SRCH-036). A folder on the network is not
//! walked, as Nautilus searches only local folders recursively by
//! default: [`walks_subfolders`] tells the caller, and a walk of one reads
//! the folder itself only, by name. The caller runs it off the main
//! thread and cancels it when the search changes.

use std::collections::{HashSet, VecDeque};
use std::mem;

use gio::prelude::*;

use super::contents::{lowercase_text, SearchIn};
use super::error::{check_cancelled, SearchError};
use super::facets::FacetMatcher;
use super::mounts::read_mounts;
use super::pattern::NamePattern;
use super::policy::{IndexScope, RootStorage};
use super::root::HiddenItems;
use super::rules::IndexRules;
use crate::entry::{entry_from_info, listing_attributes_for, Entry, EntryError};
use crate::location::normalise;

/// Deepest level walked below the searched folder (`MAX_DEPTH` of a scan).
const MAX_DEPTH: usize = 128;

/// Matches handed over at once, at most; a folder's matches are handed
/// over when it has been read, so they appear as the walk goes.
const BATCH_SIZE: usize = 128;

/// One live search.
#[derive(Debug, Clone)]
pub struct LiveSearch {
    /// The folder whose tree is searched.
    pub folder: String,
    /// What a name must match.
    pub pattern: NamePattern,
    /// Whether hidden items are searched and entered.
    pub hidden_items: HiddenItems,
    /// Most matches to find; the walk stops at one more.
    pub limit: usize,
    /// Whether the text of files is searched too.
    pub search_in: SearchIn,
    /// The search options a match must pass too, such as those typed
    /// into the box (SRCH-044), so the limit counts only items shown.
    pub filter: FacetMatcher,
    /// Whether subfolders are walked too; false reads the folder itself
    /// only, as Search options > Current folder asks (SRCH-046).
    pub subfolders: bool,
}

/// Whether `entry` matches `pattern` by its name and its text together,
/// as a search of contents finds a file: it reads the file, so call it
/// off the main thread, and only for files on this computer's own disks.
pub fn matches_by_contents(pattern: &NamePattern, entry: &Entry) -> bool {
    let name = entry.name.to_lowercase();
    lowercase_text(entry).is_some_and(|text| pattern.matches_lowercase(&name, &text))
}

/// Whether a live search of `folder` walks its subfolders: only a folder
/// on this computer's own disks is walked. A share, a network mount, or
/// any folder while the mount table cannot be read is filtered only.
pub fn walks_subfolders(folder: &str) -> bool {
    RootStorage::current(folder) == RootStorage::Local
}

/// How a walk that was not cancelled ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveSearchEnd {
    /// More items matched than the limit; the walk stopped early.
    pub is_truncated: bool,
    /// Matching items before the requested page.
    pub skipped: usize,
}

/// A folder waiting to be read, and how deep it is.
struct PendingFolder {
    uri: String,
    depth: usize,
}

/// Walks `search.folder` and calls `found` with each batch of matching
/// items, at most `search.limit` in all.
///
/// # Errors
///
/// Why the searched folder could not be read, and
/// [`SearchError::Cancelled`] once `cancellable` is cancelled.
pub fn walk_search(
    search: &LiveSearch,
    cancellable: &gio::Cancellable,
    found: &mut dyn FnMut(Vec<Entry>),
) -> Result<LiveSearchEnd, SearchError> {
    walk_search_page(search, cancellable, LiveSearchPage::default(), found)
}

/// Boundaries for the live portion of a search that has already consulted indexes.
#[derive(Default)]
pub struct LiveSearchPage<'a> {
    /// Subtrees already covered by an index. The folder itself can still match.
    pub covered_folders: Option<&'a HashSet<String>>,
    /// Matches supplied by a preceding source, including those before the page.
    pub indexed_hits: Option<&'a HashSet<String>>,
    /// Current custom exclusions. These are bypassed for an explicit omitted-files search.
    pub rules: Option<&'a IndexRules>,
    /// Also walk generated folders when explicitly requested.
    pub include_generated: bool,
    /// New matches to skip before reporting the page.
    pub offset: usize,
}

/// Walks a folder, applying index coverage and an offset before emitting matches.
///
/// # Errors
/// The folder could not be opened or the search was cancelled.
pub fn walk_search_page(
    search: &LiveSearch,
    cancellable: &gio::Cancellable,
    page: LiveSearchPage<'_>,
    found: &mut dyn FnMut(Vec<Entry>),
) -> Result<LiveSearchEnd, SearchError> {
    let folder = normalise(&search.folder)?;
    let mounts = read_mounts()?;
    let is_local = RootStorage::of(&folder, Some(&mounts)) == RootStorage::Local;
    let mut walk = Walk {
        search,
        scope: IndexScope::for_walk(&folder, &mounts)
            .cancelled_by(cancellable)
            .include_generated(page.include_generated),
        page,
        is_local,
        cancellable,
        found,
        batch: Vec::new(),
        matched: 0,
    };
    let mut pending = VecDeque::from([PendingFolder {
        uri: folder,
        depth: 0,
    }]);
    let mut is_first = true;
    while let Some(folder) = pending.pop_front() {
        check_cancelled(cancellable)?;
        match walk.read(&folder) {
            Ok(Some(subfolders)) => pending.extend(subfolders),
            Ok(None) => return Ok(walk.end(true)),
            Err(error) if is_first || matches!(error, SearchError::Cancelled) => return Err(error),
            // A subfolder that cannot be read is left out.
            Err(_) => {}
        }
        walk.hand_over();
        is_first = false;
    }
    Ok(walk.end(false))
}

/// The state of one walk.
struct Walk<'a> {
    search: &'a LiveSearch,
    page: LiveSearchPage<'a>,
    /// What a scan of the searched folder would index.
    scope: IndexScope,
    /// Whether the searched folder is on this computer's own disks; only
    /// then are subfolders entered and files read.
    is_local: bool,
    cancellable: &'a gio::Cancellable,
    found: &'a mut dyn FnMut(Vec<Entry>),
    batch: Vec<Entry>,
    matched: usize,
}

impl Walk<'_> {
    /// Reads `folder`, keeping its matches. Returns its subfolders to walk,
    /// or `None` once more than the limit matched.
    fn read(&mut self, folder: &PendingFolder) -> Result<Option<Vec<PendingFolder>>, SearchError> {
        let file = gio::File::for_uri(&folder.uri);
        let details = listing_attributes_for(&folder.uri);
        // On a slow disk, asking for times, sizes and permissions on every
        // entry needlessly reads metadata for the overwhelming majority of
        // names. Read it for the matches that can actually be displayed.
        let prefilter =
            self.is_local && self.search.search_in == SearchIn::Names && !self.search.pattern.is_empty();
        if prefilter {
            if let Some(names) = self.local_candidates(&file)? {
                return self.read_candidates(folder, &file, names);
            }
        }
        let attributes = if prefilter {
            "standard::name,standard::display-name,standard::type,standard::is-hidden,standard::is-symlink,standard::is-virtual"
        } else {
            details
        };
        let flags = if prefilter {
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS
        } else {
            gio::FileQueryInfoFlags::NONE
        };
        let enumerator = file
            .enumerate_children(attributes, flags, Some(self.cancellable))
            .map_err(EntryError::from)?;
        let mut subfolders = Vec::new();
        let outcome = loop {
            let info = match enumerator.next_file(Some(self.cancellable)) {
                Ok(Some(info)) => info,
                Ok(None) => break Ok(Some(())),
                Err(error) => break Err(SearchError::from(EntryError::from(error))),
            };
            // Read as an attribute, which a share may leave out (see
            // `reader.rs`).
            if self.search.hidden_items == HiddenItems::Skip && info.boolean("standard::is-hidden") {
                continue;
            }
            let child = enumerator.child(&info);
            if self.search.subfolders
                && folder.depth < MAX_DEPTH
                && self.is_local
                && info.file_type() == gio::FileType::Directory
                && !info.is_symlink()
                && !info.boolean("standard::is-virtual")
            {
                let uri = child.uri();
                if self.enters(&uri) {
                    subfolders.push(PendingFolder {
                        uri: uri.into(),
                        depth: folder.depth + 1,
                    });
                }
            }
            let info = if prefilter {
                if !self
                    .search
                    .pattern
                    .matches_lowercase(&info.display_name().to_lowercase(), "")
                {
                    continue;
                }
                match child.query_info(details, gio::FileQueryInfoFlags::NONE, Some(self.cancellable)) {
                    Ok(info) => info,
                    Err(_) if self.cancellable.is_cancelled() => break Err(SearchError::Cancelled),
                    Err(_) => continue,
                }
            } else {
                info
            };
            let entry = entry_from_info(&child, &info);
            if self.matches(&entry) && !self.keep(entry) {
                break Ok(None);
            }
        };
        // Closing only releases the enumerator.
        let _ = enumerator.close(gio::Cancellable::NONE);
        Ok(outcome?.map(|()| subfolders))
    }

    /// Filter plain local names before asking GIO for metadata. If the
    /// desktop could supply different names or visibility, hand the whole
    /// directory back to the normal reader before returning any hits.
    fn local_candidates(
        &self,
        folder: &gio::File,
    ) -> Result<Option<Vec<(std::ffi::OsString, bool)>>, SearchError> {
        let Some(path) = folder.path() else {
            return Ok(None);
        };
        let Ok(items) = std::fs::read_dir(path) else {
            return Ok(None);
        };
        let mut names = Vec::new();
        for item in items {
            check_cancelled(self.cancellable)?;
            let Ok(item) = item else { return Ok(None) };
            let name = item.file_name();
            let Some(text) = name.to_str() else {
                return Ok(None);
            };
            if text == ".hidden"
                || text.contains(char::REPLACEMENT_CHARACTER)
                || text.chars().any(char::is_control)
            {
                return Ok(None);
            }
            if self.search.hidden_items == HiddenItems::Skip && text.starts_with('.') {
                continue;
            }
            let Ok(kind) = item.file_type() else {
                return Ok(None);
            };
            let matches = self.search.pattern.matches_lowercase(&text.to_lowercase(), "");
            if matches || (kind.is_dir() && self.search.subfolders) {
                names.push((name, matches));
            }
            // Bound speculative memory for broad searches.
            if names.len() > 16_384 {
                return Ok(None);
            }
        }
        Ok(Some(names))
    }

    fn read_candidates(
        &mut self,
        folder: &PendingFolder,
        file: &gio::File,
        names: Vec<(std::ffi::OsString, bool)>,
    ) -> Result<Option<Vec<PendingFolder>>, SearchError> {
        let mut subfolders = Vec::new();
        for (name, matched) in names {
            check_cancelled(self.cancellable)?;
            let child = file.child(name);
            let Ok(info) = child.query_info(
                listing_attributes_for(&folder.uri),
                gio::FileQueryInfoFlags::NONE,
                Some(self.cancellable),
            ) else {
                check_cancelled(self.cancellable)?;
                continue;
            };
            let entry = entry_from_info(&child, &info);
            if self.search.hidden_items == HiddenItems::Skip && entry.is_hidden {
                continue;
            }
            if self.search.subfolders
                && folder.depth < MAX_DEPTH
                && entry.is_dir
                && !entry.is_symlink
                && !entry.is_virtual
                && self.enters(&entry.uri)
            {
                subfolders.push(PendingFolder {
                    uri: entry.uri.clone(),
                    depth: folder.depth + 1,
                });
            }
            if matched && self.matches(&entry) && !self.keep(entry) {
                return Ok(None);
            }
        }
        Ok(Some(subfolders))
    }

    /// Whether an actual directory lies inside the part of the disk being walked.
    fn enters(&self, uri: &str) -> bool {
        self.page
            .rules
            .is_none_or(|rules| rules.allows(uri, "", true, None))
            && !self
                .page
                .covered_folders
                .is_some_and(|folders| folders.contains(uri))
            && self.scope.admits(uri)
    }

    /// Whether `entry` matches: by name, or, in a search of contents, by
    /// its name and its text together. Only local files are read.
    fn matches(&self, entry: &Entry) -> bool {
        let search = self.search;
        if self
            .page
            .rules
            .is_some_and(|rules| !rules.allows(&entry.uri, &entry.name, entry.is_dir, entry.size))
            || self
                .page
                .indexed_hits
                .is_some_and(|hits| hits.contains(&entry.uri))
            || !search.filter.matches(entry)
        {
            return false;
        }
        let name = entry.name.to_lowercase();
        if search.pattern.matches_lowercase(&name, "") {
            return true;
        }
        let reads_contents = self.is_local && search.search_in == SearchIn::NamesAndContents;
        reads_contents && matches_by_contents(&search.pattern, entry)
    }

    /// Keeps a match; false once more than the limit matched.
    fn keep(&mut self, entry: Entry) -> bool {
        self.matched += 1;
        let position = self.matched.saturating_sub(self.page.offset);
        if position == 0 {
            return true;
        }
        if position > self.search.limit {
            return false;
        }
        self.batch.push(entry);
        if self.batch.len() >= BATCH_SIZE {
            self.hand_over();
        }
        true
    }

    /// Hands the matches kept so far over.
    fn hand_over(&mut self) {
        if !self.batch.is_empty() {
            (self.found)(mem::take(&mut self.batch));
        }
    }

    /// Hands the last matches over and says how the walk ended.
    fn end(mut self, is_truncated: bool) -> LiveSearchEnd {
        self.hand_over();
        LiveSearchEnd {
            is_truncated,
            skipped: self.matched.min(self.page.offset),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    fn search_of(folder: &std::path::Path, text: &str, limit: usize) -> LiveSearch {
        LiveSearch {
            folder: gio::File::for_path(folder).uri().into(),
            pattern: NamePattern::new(text),
            hidden_items: HiddenItems::Skip,
            limit,
            search_in: SearchIn::Names,
            filter: FacetMatcher::default(),
            subfolders: true,
        }
    }

    fn names_found(search: &LiveSearch) -> (Vec<String>, LiveSearchEnd) {
        let mut names = Vec::new();
        let end = walk_search(search, &gio::Cancellable::new(), &mut |batch| {
            names.extend(batch.into_iter().map(|entry| entry.name));
        })
        .expect("the folder can be walked");
        names.sort();
        (names, end)
    }

    /// parity: SRCH-035
    #[test]
    fn subfolders_are_searched_without_following_links_or_hidden_folders() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path();
        fs::create_dir_all(root.join("Work/2026")).unwrap();
        fs::create_dir_all(root.join(".cache/report")).unwrap();
        fs::create_dir_all(root.join("#snapshot/daily")).unwrap();
        fs::write(root.join("#snapshot/daily/report.txt"), "x").unwrap();
        fs::write(root.join("report.txt"), "x").unwrap();
        fs::write(root.join("Work/2026/Report Q1.PDF"), "x").unwrap();
        fs::write(root.join("Work/notes.txt"), "x").unwrap();
        symlink(root.join("Work"), root.join("report link")).unwrap();

        let (names, end) = names_found(&search_of(root, "report", 500));
        let (pdfs, _) = names_found(&search_of(root, "*.pdf", 500));

        assert_eq!(
            names,
            ["Report Q1.PDF", "report link", "report.txt"],
            "snapshot history is not entered"
        );
        assert_eq!(pdfs, ["Report Q1.PDF"]);
        assert!(!end.is_truncated);
        assert!(walks_subfolders(&gio::File::for_path(root).uri()));
        assert!(!walks_subfolders("smb://server/share/Work"));
    }

    /// parity: SRCH-036
    #[test]
    fn a_search_of_contents_finds_files_by_their_text_too() {
        let base = tempfile::tempdir().unwrap();
        fs::create_dir(base.path().join("Work")).unwrap();
        fs::write(base.path().join("Work/minutes.txt"), "The BUDGET was approved").unwrap();
        fs::write(base.path().join("budget.ods"), b"PK\0\0binary").unwrap();
        fs::write(base.path().join("notes.txt"), "nothing here").unwrap();
        let mut search = search_of(base.path(), "budget", 500);

        let (by_name, _) = names_found(&search);
        search.search_in = SearchIn::NamesAndContents;
        let (by_contents, _) = names_found(&search);
        search.pattern = NamePattern::new("*.ods approved");
        let (with_wildcard, _) = names_found(&search);

        assert_eq!(by_name, ["budget.ods"]);
        assert_eq!(by_contents, ["budget.ods", "minutes.txt"]);
        assert!(with_wildcard.is_empty(), "a wildcard word still matches the name");
    }

    #[test]
    fn the_walk_stops_after_the_limit() {
        let base = tempfile::tempdir().unwrap();
        for number in 0..5 {
            fs::write(base.path().join(format!("file {number}.txt")), "x").unwrap();
        }

        let (names, end) = names_found(&search_of(base.path(), "file", 3));

        assert_eq!(names.len(), 3);
        assert!(end.is_truncated);
    }

    #[test]
    fn a_missing_folder_is_an_error_and_a_cancelled_walk_stops() {
        let base = tempfile::tempdir().unwrap();
        let missing = search_of(&base.path().join("gone"), "x", 10);
        assert!(walk_search(&missing, &gio::Cancellable::new(), &mut |_| {}).is_err());

        let cancelled = gio::Cancellable::new();
        cancelled.cancel();
        let outcome = walk_search(&search_of(base.path(), "x", 10), &cancelled, &mut |_| {});
        assert!(matches!(outcome, Err(SearchError::Cancelled)));
    }
}
