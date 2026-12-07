// SPDX-License-Identifier: AGPL-3.0-only
//! Searches local disks using the native index and a cancellable
//! walk of the parts neither index covers. The sources share one page.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use ox_core::entry::Entry;
use ox_core::location::file_uri;
use ox_core::search::{
    walk_search_page, FacetMatcher, HiddenItems, IndexRules, LiveSearch, LiveSearchPage, LocalSearchPage,
    NamePattern, RootStatus, SearchError, SearchIn, SearchIndex, SearchQuery, SearchResults, MAX_QUERY_CHARS,
    MAX_RESULT_LIMIT,
};

use super::super::error::CacheError;
use super::SearchCache;

pub(crate) struct LocalSearch {
    pub query: SearchQuery,
    pub offset: usize,
    pub facets: FacetMatcher,
    pub mounted: Vec<PathBuf>,
    pub network: Vec<PathBuf>,
    pub rules: Arc<IndexRules>,
    pub include_omitted: bool,
    pub cancellable: gio::Cancellable,
}

impl LocalSearch {
    /// Add physical mounts from the kernel table, including drives hidden
    /// from the desktop volume monitor. Run off GTK's main thread.
    fn discover_mounted_paths(&mut self) {
        // Search tests supply disposable volumes rather than scanning the host.
        if cfg!(test) {
            return;
        }
        if let Ok(table) = ox_core::network::read_mount_table() {
            for mount in table {
                let path = PathBuf::from(mount.path);
                if ox_core::location::is_network_filesystem(&mount.filesystem) {
                    self.network.push(path);
                } else if (mount.source.starts_with("/dev/") || mount.filesystem == "zfs")
                    && !mount.source.starts_with("/dev/loop")
                    && (mount.root == "/" || mount.filesystem == "btrfs" || mount.filesystem == "zfs")
                    && !["/dev", "/proc", "/sys", "/run/host"]
                        .iter()
                        .any(|prefix| path.starts_with(prefix))
                {
                    self.mounted.push(path);
                }
            }
        }
        self.mounted
            .retain(|mount| !self.network.iter().any(|remote| mount.starts_with(remote)));
        self.mounted.sort_unstable();
        self.mounted.dedup();
    }
}

pub(crate) struct LocalMatches {
    pub indexed: SearchResults,
    pub walked: Vec<Entry>,
}

pub(crate) enum LocalProgress {
    Indexed(SearchResults),
    Walked(Vec<Entry>),
}

impl SearchCache {
    pub(crate) async fn search_local_disks(
        &self,
        mut search: LocalSearch,
        progress: async_channel::Sender<LocalProgress>,
    ) -> Result<LocalMatches, CacheError> {
        self.run(move |service| {
            if search.cancellable.is_cancelled() {
                return Err(SearchError::Cancelled);
            }
            if search.query.text.chars().count() > MAX_QUERY_CHARS {
                return Err(SearchError::QueryTooLong);
            }
            search.discover_mounted_paths();
            local_page(service.index(), &search, |batch| {
                let _ = progress.send_blocking(batch);
            })
        })
        .await
    }
}

fn local_page(
    index: &SearchIndex,
    search: &LocalSearch,
    mut progress: impl FnMut(LocalProgress),
) -> Result<LocalMatches, SearchError> {
    let started = Instant::now();
    let limit = search.query.limit.clamp(1, MAX_RESULT_LIMIT);
    let mut indexed = SearchResults {
        hits: Vec::new(),
        is_truncated: false,
        limit,
        elapsed: started.elapsed(),
    };
    let mut covered_mounts = Vec::new();
    let mut covered_folders = HashSet::new();
    let mut all_indexed = HashSet::new();
    let mut offset = search.offset;
    let mut native = LocalSearchPage {
        offset,
        facets: search.facets,
        ..LocalSearchPage::default()
    };
    let mut indexed_count = 0_u64;
    for root in if search.include_omitted {
        Vec::new()
    } else {
        index.roots()?
    } {
        if search.cancellable.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        if !root.is_enabled() {
            continue;
        }
        let Ok((path, host)) = glib::filename_from_uri(&root.uri) else {
            continue;
        };
        if host.is_some_and(|host| !host.is_empty() && !host.eq_ignore_ascii_case("localhost"))
            || (root.origin == ox_core::search::RootOrigin::Disk && !search.mounted.contains(&path))
            || !local_root_available(&path, search)
        {
            continue;
        }
        let complete = root.status == RootStatus::Ready
            || (root.status == RootStatus::Indexing && root.updated.is_some());
        if complete
            && (search.query.hidden_items == HiddenItems::Skip || root.hidden_items == HiddenItems::Include)
        {
            covered_mounts.push(path);
            covered_folders.insert(root.uri.clone());
        }
        indexed_count = indexed_count.saturating_add(root.entry_count);
        native.roots.push(root.uri);
    }
    let walk_roots: Vec<_> = search
        .mounted
        .iter()
        .filter(|mount| !covered_mounts.contains(mount))
        .collect();
    if !native.roots.is_empty() {
        let mut query = search.query.clone();
        if search.offset == 0 && indexed_count >= 25_000 {
            let preview = LocalSearchPage {
                preview: true,
                ..native.clone()
            };
            query.limit = limit.min(50);
            let first = index.search_with_rules(
                &query,
                Some(&preview),
                Arc::clone(&search.rules),
                Some(&search.cancellable),
            )?;
            if !first.hits.is_empty() {
                progress(LocalProgress::Indexed(first));
            }
        }
        let room = limit - indexed.hits.len();
        query.limit = room.max(1);
        let page = index.search_with_rules(
            &query,
            Some(&native),
            Arc::clone(&search.rules),
            Some(&search.cancellable),
        )?;
        indexed.is_truncated = page.is_truncated || page.hits.len() > room;
        indexed.hits.extend(page.hits.into_iter().take(room));
        if indexed.is_truncated || walk_roots.is_empty() {
            indexed.elapsed = started.elapsed();
            return Ok(LocalMatches {
                indexed,
                walked: Vec::new(),
            });
        }
        // A deep page may already have consumed matches from both indexes.
        // Collect that native prefix only if a live walk follows, so the
        // walk can skip the same URIs and count its offset independently.
        let mut prefix = Vec::new();
        while native.offset > prefix.len() {
            let mut before = native.clone();
            before.offset = prefix.len();
            query.limit = (native.offset - prefix.len()).min(MAX_RESULT_LIMIT);
            let page = index.search_with_rules(
                &query,
                Some(&before),
                Arc::clone(&search.rules),
                Some(&search.cancellable),
            )?;
            prefix.extend(page.hits.into_iter().map(|hit| hit.uri));
            if !page.is_truncated {
                break;
            }
        }
        offset -= prefix.len();
        all_indexed.extend(prefix);
        all_indexed.extend(indexed.hits.iter().map(|hit| hit.uri.clone()));
    }

    covered_folders.extend(search.mounted.iter().map(|path| file_uri(path)));
    let walked = walk_local_page(
        search,
        walk_roots,
        &covered_folders,
        &all_indexed,
        &mut indexed,
        offset,
        &mut progress,
    )?;
    indexed.elapsed = started.elapsed();
    Ok(LocalMatches { indexed, walked })
}

fn walk_local_page(
    search: &LocalSearch,
    walk_roots: Vec<&PathBuf>,
    covered_folders: &HashSet<String>,
    all_indexed: &HashSet<String>,
    indexed: &mut SearchResults,
    mut offset: usize,
    progress: &mut impl FnMut(LocalProgress),
) -> Result<Vec<Entry>, SearchError> {
    let mut walked = Vec::new();
    if !walk_roots.is_empty() && !indexed.hits.is_empty() {
        progress(LocalProgress::Indexed(indexed.clone()));
    }
    for root in walk_roots {
        let live = LiveSearch {
            folder: file_uri(root),
            pattern: NamePattern::new(&search.query.text),
            hidden_items: search.query.hidden_items,
            limit: indexed.limit - indexed.hits.len() - walked.len(),
            search_in: SearchIn::Names,
            filter: search.facets,
            subfolders: true,
        };
        let page = LiveSearchPage {
            covered_folders: Some(covered_folders),
            indexed_hits: Some(all_indexed),
            rules: (!search.include_omitted).then_some(search.rules.as_ref()),
            include_generated: search.include_omitted,
            offset,
        };
        let result = walk_search_page(&live, &search.cancellable, page, &mut |entries| {
            walked.extend(entries.iter().cloned());
            progress(LocalProgress::Walked(entries));
        });
        match result {
            Ok(end) => {
                offset -= end.skipped;
                indexed.is_truncated = end.is_truncated;
                if end.is_truncated {
                    break;
                }
            }
            Err(SearchError::Cancelled) => return Err(SearchError::Cancelled),
            // A disk can disappear while the search is running. Keep the
            // other disks' results available.
            Err(_) => {}
        }
    }
    Ok(walked)
}

fn local_root_available(path: &Path, search: &LocalSearch) -> bool {
    if search.network.iter().any(|mount| path.starts_with(mount)) {
        return false;
    }
    let offline = ["/media", "/run/media", "/mnt"]
        .into_iter()
        .find(|prefix| path.starts_with(prefix))
        .is_some_and(|prefix| {
            !search
                .mounted
                .iter()
                .any(|mount| mount.starts_with(prefix) && path.starts_with(mount))
        });
    if offline || !path.is_dir() {
        return false;
    }
    gio::File::for_path(path)
        .query_filesystem_info("filesystem::remote,filesystem::type", Some(&search.cancellable))
        .is_ok_and(|info| {
            !info.boolean("filesystem::remote")
                && !info
                    .attribute_string("filesystem::type")
                    .is_some_and(|kind| ox_core::location::is_network_filesystem(kind.as_str()))
        })
}
