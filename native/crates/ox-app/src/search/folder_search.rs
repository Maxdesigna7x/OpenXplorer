// SPDX-License-Identifier: AGPL-3.0-only
//! The search one window runs from its search box: what was typed, where
//! it looks, and which run's results may still be shown.
//!
//! Ports the search state of `v2.0.0:desktop/ui/app.js` (`state.query`,
//! `searchScope`, `searchGeneration`, `searchToken`, `searchResults`,
//! `searchBusy`, `searchError`) and the bookkeeping of `queueSearch`,
//! `resetSearch` and `runSearch` (SRCH-002, SRCH-017, SAFE-013). Each edit
//! cancels the running search and starts a new generation; a result that
//! comes back for an older generation is dropped, so a slow search never
//! replaces a newer one.

use gtk::gio;
use gtk::prelude::*;
use ox_core::search::{walks_subfolders, IndexRoot, SearchFacets, SearchIn, TypedQuery};

use super::report::{SearchProgress, SearchReport};
use super::source::{SearchScope, SearchSource};

/// One run of a search that asks the cache.
#[derive(Debug, Clone)]
pub(crate) struct SearchRun {
    /// Only the latest run may show its results.
    generation: u64,
    /// The folder searched.
    pub folder: String,
    /// The words searched for, without surrounding blanks or the options
    /// typed with them.
    pub text: String,
    /// The options typed into the box (SRCH-044).
    pub typed: SearchFacets,
    /// The folder's scope, or every cached folder.
    pub scope: SearchScope,
    /// Where it looks.
    pub source: SearchSource,
    /// Where the cache covers the folder, which a search of contents
    /// does not use but the strip's offer to cache it follows.
    pub coverage: SearchSource,
    /// Whether the text of files is searched too (SRCH-036).
    pub search_in: SearchIn,
    /// Search the disk directly, including names excluded from the index.
    pub include_omitted: bool,
    /// Whether a walk of the folder enters its subfolders; not for
    /// Search options > Current folder (SRCH-046).
    pub subfolders: bool,
    /// Whether the run only brings the shown rows up to date after the
    /// cache or the listing changed, so it keeps them, their selection and
    /// the strip as they are rather than starting over.
    pub refreshes: bool,
    /// First result position in the local disk search.
    pub offset: usize,
    /// Metadata filters selected for the run.
    pub facets: SearchFacets,
    /// Cancelled when a newer edit replaces the run.
    pub cancellable: gio::Cancellable,
}

/// What a change in the cache or the listing asks of the shown search.
#[derive(Debug)]
pub(crate) enum Rerun {
    /// Nothing: the search does not read the cache, as a walk of the
    /// folder does not.
    Keep,
    /// Ask the cache again quietly and update the shown rows in place.
    Refresh(SearchRun),
    /// The search would now look elsewhere; run it again from the start.
    Restart,
}

/// A window's search.
#[derive(Debug, Default)]
pub(crate) struct FolderSearch {
    /// The search box's text.
    query: String,
    /// `query` read as words and typed options (SRCH-044).
    typed: TypedQuery,
    /// The scope the strip shows.
    scope: SearchScope,
    /// Only the folder itself is searched, not its subfolders (Search
    /// options > Current folder, SRCH-046).
    current_folder_only: bool,
    /// Whether names or names and contents are searched (SRCH-036); kept
    /// when the search ends, as Dolphin remembers it.
    search_in: SearchIn,
    include_omitted: bool,
    /// The search options that narrow what is shown (SRCH-037).
    facets: SearchFacets,
    /// Counts edits and runs; see [`SearchRun`].
    generation: u64,
    /// The run asking the cache now.
    running: Option<gio::Cancellable>,
    /// What the window reports; `None` while nothing is searched.
    report: Option<SearchReport>,
    /// The rows of the last cached search, shown in place of the listing.
    results: Option<crate::folder_view::file_store::FileStore>,
    /// First result position in the local disk search.
    offset: usize,
}

impl FolderSearch {
    /// The search box's text changed to `text` in `folder`, whose indexed
    /// folders are `roots`: the running search stops, its results go, and
    /// the listing is filtered by `text` until the search runs after the
    /// typing pause (`queueSearch`).
    pub(crate) fn edit(&mut self, text: &str, folder: &str, roots: &[IndexRoot]) {
        self.cancel();
        self.results = None;
        self.offset = 0;
        text.clone_into(&mut self.query);
        self.typed = TypedQuery::parse(text);
        if !self.is_active() {
            // Clearing the box ends the search: its kind and date go.
            self.facets = SearchFacets::default();
        }
        self.report = self.is_active().then(|| self.searching_report(roots, folder));
    }

    /// The report of a search of `folder` that has not answered yet.
    fn searching_report(&self, roots: &[IndexRoot], folder: &str) -> SearchReport {
        SearchReport {
            source: self.source(roots, folder),
            coverage: SearchSource::choose(roots, folder, self.scope),
            progress: SearchProgress::Searching,
        }
    }

    /// Stops the search and forgets it, as leaving the folder does
    /// (`resetSearch`, and `searchScope='folder'` in `navigate`).
    pub(crate) fn end(&mut self) {
        self.cancel();
        self.results = None;
        self.query.clear();
        self.offset = 0;
        self.typed = TypedQuery::default();
        self.scope = SearchScope::default();
        self.current_folder_only = false;
        self.include_omitted = false;
        self.facets = SearchFacets::default();
        self.report = None;
    }

    /// Where a search of `folder` looks: a search of contents walks the
    /// folder, because the cache holds names only, and a folder on the
    /// network is only filtered.
    fn source(&self, roots: &[IndexRoot], folder: &str) -> SearchSource {
        let source = SearchSource::choose(roots, folder, self.scope);
        if source == SearchSource::LocalDisks {
            return source;
        }
        let reads_contents = self.search_in == SearchIn::NamesAndContents;
        // The cache finds names by their words: options typed alone, as
        // `kind:folder`, are looked for by walking the folder.
        let options_only = self.typed.words.is_empty();
        let walks = reads_contents || options_only || self.include_omitted;
        let source = if walks && self.scope == SearchScope::ThisFolder {
            SearchSource::CurrentFolder
        } else {
            source
        };
        if self.current_folder_only && self.scope == SearchScope::ThisFolder {
            // Names are found in the listing; the files' text only by
            // reading them, which a walk of the folder alone does.
            return if (reads_contents || self.include_omitted) && walks_subfolders(folder) {
                SearchSource::CurrentFolder
            } else {
                SearchSource::CurrentFolderOnly
            };
        }
        match source {
            SearchSource::CurrentFolder if !walks_subfolders(folder) => SearchSource::CurrentFolderOnly,
            SearchSource::CurrentFolderAndCachedSubfolders if walks_subfolders(folder) => {
                SearchSource::CurrentFolder
            }
            _ => source,
        }
    }

    /// Whether something is searched: the box holds more than blanks.
    pub(crate) fn is_active(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// Whether the search waits for the typing pause or for the cache.
    pub(crate) fn is_running(&self) -> bool {
        let progress = self.report.as_ref().map(|report| &report.progress);
        progress == Some(&SearchProgress::Searching)
    }

    /// Whether the shown search asked the cache, so asking it again is
    /// quick.
    pub(crate) fn uses_cache(&self) -> bool {
        self.report
            .as_ref()
            .is_some_and(|report| report.source.uses_cache())
    }

    /// Whether the shown rows are those of a finished walk of the folder.
    pub(crate) fn is_walk_shown(&self) -> bool {
        self.report.as_ref().is_some_and(|report| {
            (report.source == SearchSource::CurrentFolder
                || (report.source == SearchSource::CurrentFolderOnly && self.results.is_some()))
                && matches!(report.progress, SearchProgress::Shown { .. })
        })
    }

    /// The search box's text.
    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    /// The words searched for, without the options typed with them.
    pub(crate) fn words(&self) -> &str {
        &self.typed.words
    }

    /// The options typed into the box (SRCH-044).
    pub(crate) fn typed_facets(&self) -> SearchFacets {
        self.typed.facets
    }

    /// The scope the strip shows.
    pub(crate) fn scope(&self) -> SearchScope {
        self.scope
    }

    /// Chooses the scope; the caller runs the search again.
    pub(crate) fn set_scope(&mut self, scope: SearchScope) {
        self.scope = scope;
    }

    /// Whether only the folder itself is searched, not its subfolders.
    pub(crate) fn is_current_folder_only(&self) -> bool {
        self.current_folder_only
    }

    /// Searches the folder alone, or with its subfolders; the caller runs
    /// the search again.
    pub(crate) fn set_current_folder_only(&mut self, only: bool) {
        self.current_folder_only = only;
    }

    /// Whether names or names and contents are searched.
    pub(crate) fn search_in(&self) -> SearchIn {
        self.search_in
    }

    /// Chooses what is searched; the caller runs the search again.
    pub(crate) fn set_search_in(&mut self, search_in: SearchIn) {
        self.search_in = search_in;
    }

    pub(crate) fn includes_omitted(&self) -> bool {
        self.include_omitted
    }

    pub(crate) fn set_include_omitted(&mut self, include: bool) {
        self.include_omitted = include;
        self.offset = 0;
        if include {
            self.scope = SearchScope::ThisFolder;
        }
    }

    /// The search options that narrow what is shown.
    pub(crate) fn facets(&self) -> SearchFacets {
        self.facets
    }

    /// Chooses the search options; the caller filters the rows again.
    pub(crate) fn set_facets(&mut self, facets: SearchFacets) {
        self.facets = facets;
        self.offset = 0;
    }

    /// Paging state for This PC, if that search is active.
    pub(crate) fn local_page(&self) -> Option<(usize, bool, bool)> {
        use super::report::{SearchProgress, LOCAL_RESULT_LIMIT};
        let report = self.report.as_ref()?;
        (report.source == SearchSource::LocalDisks).then(|| {
            let loading = report.progress == SearchProgress::Searching;
            let more = matches!(report.progress, SearchProgress::Shown { is_truncated: true });
            (self.offset / LOCAL_RESULT_LIMIT, more, loading)
        })
    }

    /// Moves one page while the current page is available.
    pub(crate) fn turn_local_page(&mut self, forward: bool) -> bool {
        use super::report::LOCAL_RESULT_LIMIT;
        let Some((page, more, false)) = self.local_page() else {
            return false;
        };
        if (forward && !more) || (!forward && page == 0) {
            return false;
        }
        self.offset = if forward {
            self.offset.saturating_add(LOCAL_RESULT_LIMIT)
        } else {
            self.offset.saturating_sub(LOCAL_RESULT_LIMIT)
        };
        true
    }

    /// Starts the search of `folder`, with the indexed folders `roots`.
    /// Returns the run that asks the cache, or walks the folder's tree
    /// when no indexed folder is related ([`SearchSource::CurrentFolder`]);
    /// `None` while nothing is searched. Earlier cached results stay until
    /// the run replaces them, so a search that runs again after the cache
    /// changed does not flicker.
    pub(crate) fn begin(&mut self, folder: &str, roots: &[IndexRoot]) -> Option<SearchRun> {
        self.cancel();
        if !self.is_active() {
            self.results = None;
            self.report = None;
            return None;
        }
        let mut report = self.searching_report(roots, folder);
        let (source, coverage) = (report.source, report.coverage);
        if !source.uses_cache() {
            self.results = None;
        }
        if source == SearchSource::CurrentFolderOnly && !walks_subfolders(folder) {
            // On a remote folder the filtered listing is the whole search.
            report.progress = SearchProgress::Shown { is_truncated: false };
            self.report = Some(report);
            return None;
        }
        self.report = Some(report);
        Some(self.start_run(folder, source, coverage, false))
    }

    /// Follows a change in the cache, or in the listing a cached search
    /// merges in, with the indexed folders now `roots`. A search that still
    /// looks where it did is not started over: a walk of the folder does
    /// not read the cache, so it goes on, and a cached search asks the
    /// cache again without saying "Searching…" or replacing its rows.
    /// Starting over every few seconds while a folder is indexed reset the
    /// rows under the pointer and dropped the selection.
    pub(crate) fn rerun(&mut self, folder: &str, roots: &[IndexRoot]) -> Rerun {
        let Some(shown) = self.report.as_ref() else {
            return Rerun::Restart;
        };
        let next = self.searching_report(roots, folder);
        if (shown.source, shown.coverage) != (next.source, next.coverage) {
            return Rerun::Restart;
        }
        if !next.source.uses_cache() {
            return Rerun::Keep;
        }
        self.cancel();
        Rerun::Refresh(self.start_run(folder, next.source, next.coverage, true))
    }

    /// Makes the run that may show its results next.
    fn start_run(
        &mut self,
        folder: &str,
        source: SearchSource,
        coverage: SearchSource,
        refreshes: bool,
    ) -> SearchRun {
        let cancellable = gio::Cancellable::new();
        self.running = Some(cancellable.clone());
        SearchRun {
            generation: self.generation,
            folder: folder.to_owned(),
            text: self.typed.words.clone(),
            typed: self.typed.facets,
            scope: self.scope,
            source,
            coverage,
            search_in: self.search_in,
            include_omitted: self.include_omitted,
            subfolders: !self.current_folder_only,
            refreshes,
            offset: self.offset,
            facets: self.facets,
            cancellable,
        }
    }

    /// Whether `run` is still the latest run, whose results may be shown.
    pub(crate) fn is_current(&self, run: &SearchRun) -> bool {
        run.generation == self.generation && self.running.is_some()
    }

    /// Shows the rows `run` has found so far, which it keeps adding to,
    /// while it goes on.
    pub(crate) fn show_found(&mut self, run: &SearchRun, rows: crate::folder_view::file_store::FileStore) {
        if self.is_current(run) {
            self.results = Some(rows);
        }
    }

    /// Shows `results` of `run`.
    pub(crate) fn finish(&mut self, run: &SearchRun, results: crate::folder_view::file_store::FileStore, is_truncated: bool) {
        self.running = None;
        self.results = Some(results);
        self.report = Some(SearchReport {
            source: run.source,
            coverage: run.coverage,
            progress: SearchProgress::Shown { is_truncated },
        });
    }

    /// Ends `run`, which found nothing past the folder's own matches: the
    /// listing, filtered by the words, stays shown in place of results.
    pub(crate) fn finish_on_listing(&mut self, run: &SearchRun) {
        self.running = None;
        self.results = None;
        self.report = Some(SearchReport {
            source: run.source,
            coverage: run.coverage,
            progress: SearchProgress::Shown { is_truncated: false },
        });
    }

    /// Reports that `run` failed with `message`, showing no rows.
    pub(crate) fn fail(&mut self, run: &SearchRun, message: String) {
        self.running = None;
        self.results = Some(crate::folder_view::file_store::FileStore::new());
        self.report = Some(SearchReport {
            source: run.source,
            coverage: run.coverage,
            progress: SearchProgress::Failed(message),
        });
    }

    /// What the window reports, while something is searched.
    pub(crate) fn report(&self) -> Option<&SearchReport> {
        self.report.as_ref()
    }

    /// The rows of the last cached search; `None` while the listing is
    /// shown, filtered.
    pub(crate) fn results(&self) -> Option<&crate::folder_view::file_store::FileStore> {
        self.results.as_ref()
    }

    /// Cancels the running search and starts a new generation, so its
    /// results are dropped when they arrive.
    fn cancel(&mut self) {
        if let Some(running) = self.running.take() {
            running.cancel();
        }
        self.generation = self.generation.wrapping_add(1);
    }
}

impl Drop for FolderSearch {
    /// Stops the running search when its window goes, so a walk does not
    /// go on reading files for no one.
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder_view::item::FileItem;
    use crate::search::test_roots::enabled_root;

    const FOLDER: &str = "file:///home/demo/Work";

    fn searching(text: &str) -> FolderSearch {
        let mut search = FolderSearch::default();
        search.edit(text, FOLDER, &[]);
        search
    }

    fn empty_results() -> crate::folder_view::file_store::FileStore {
        crate::folder_view::file_store::FileStore::new()
    }

    /// parity: SRCH-002, SRCH-017, SAFE-013
    #[test]
    fn an_edit_cancels_the_running_search_and_drops_its_results() {
        let mut search = searching("report");
        let run = search
            .begin(FOLDER, &[enabled_root(FOLDER)])
            .expect("an indexed folder asks the cache");

        search.edit("reports", FOLDER, &[enabled_root(FOLDER)]);

        assert!(run.cancellable.is_cancelled());
        assert!(!search.is_current(&run), "a late answer is dropped");
        assert_eq!(search.report().map(SearchReport::caption), Some("Searching…"));
    }

    /// parity: SRCH-003, SRCH-035
    #[test]
    fn a_folder_nobody_indexed_is_filtered_then_walked() {
        let mut search = searching("report");

        let run = search.begin(FOLDER, &[]).expect("the folder's tree is walked");

        assert_eq!(run.source, SearchSource::CurrentFolder);
        assert!(search.results().is_none(), "the listing is shown, filtered");
        search.show_found(&run, empty_results());
        assert!(search.results().is_some(), "the walk's rows replace it");
        search.finish(&run, empty_results(), false);
        let report = search.report().expect("a search is reported");
        assert_eq!(report.caption(), "Current folder + subfolders");
    }

    /// A share nobody indexed is filtered only, not walked over the
    /// network.
    ///
    /// parity: SRCH-003, SRCH-035
    #[test]
    fn a_share_nobody_indexed_is_only_filtered() {
        let share = "smb://server/share/Work";
        let mut search = FolderSearch::default();
        search.edit("report", share, &[]);

        assert!(search.begin(share, &[]).is_none(), "nothing is walked");

        let report = search.report().expect("a search is reported");
        assert_eq!(report.caption(), "Current folder only");
        assert!(report.offers_to_cache_folder());
    }

    /// A change in the cache while a folder nobody indexed is walked, as
    /// indexing another folder makes every few seconds, leaves the walk and
    /// its rows alone.
    ///
    /// parity: SRCH-018, SRCH-035
    #[test]
    fn a_cache_change_leaves_a_walk_of_the_folder_alone() {
        let mut search = searching("report");
        let walk = search.begin(FOLDER, &[]).expect("the folder's tree is walked");
        search.show_found(&walk, empty_results());

        let elsewhere = enabled_root("file:///home/demo/Elsewhere");
        let rerun = search.rerun(FOLDER, std::slice::from_ref(&elsewhere));

        assert!(matches!(rerun, Rerun::Keep), "{rerun:?}");
        assert!(!walk.cancellable.is_cancelled(), "the walk goes on");
        assert!(search.is_current(&walk), "its rows may still be shown");
        search.finish(&walk, empty_results(), false);
        assert!(matches!(search.rerun(FOLDER, &[elsewhere]), Rerun::Keep));
    }

    /// A shown cached search asks the cache again without saying
    /// "Searching…" or dropping the rows on screen.
    ///
    /// parity: SRCH-018
    #[test]
    fn a_cache_change_refreshes_a_cached_search_in_place() {
        let roots = [enabled_root(FOLDER)];
        let mut search = searching("report");
        let first = search.begin(FOLDER, &roots).expect("a cached search");
        let rows = empty_results();
        search.finish(&first, rows.clone(), false);
        let shown = search.report().cloned();

        let Rerun::Refresh(refresh) = search.rerun(FOLDER, &roots) else {
            panic!("a cached search asks the cache again");
        };

        assert!(refresh.refreshes);
        assert!(search.is_current(&refresh));
        assert_eq!(search.report(), shown.as_ref(), "the strip and status stay");
        assert_eq!(search.results(), Some(&rows), "the shown rows stay");

        let Rerun::Refresh(newer) = search.rerun(FOLDER, &roots) else {
            panic!("a second change asks again");
        };
        assert!(refresh.cancellable.is_cancelled());
        assert!(!search.is_current(&refresh), "only the newest answer is shown");
        assert!(search.is_current(&newer));
    }

    /// A folder that became indexed is searched in the cache from the
    /// start.
    ///
    /// parity: SRCH-018, SRCH-020
    #[test]
    fn a_folder_that_became_indexed_is_searched_again() {
        let mut search = searching("report");
        let walk = search.begin(FOLDER, &[]).expect("the folder's tree is walked");

        let rerun = search.rerun(FOLDER, &[enabled_root(FOLDER)]);

        assert!(matches!(rerun, Rerun::Restart), "{rerun:?}");
        let run = search.begin(FOLDER, &[enabled_root(FOLDER)]).expect("a search");
        assert!(walk.cancellable.is_cancelled());
        assert!(run.source.uses_cache());
        assert!(!run.refreshes);
    }

    /// parity: SRCH-007
    #[test]
    fn the_latest_run_shows_its_results() {
        let mut search = searching("report");
        let run = search
            .begin(FOLDER, &[enabled_root(FOLDER)])
            .expect("a cached search");

        search.finish(&run, empty_results(), true);

        assert!(search.results().is_some());
        let report = search.report().expect("a search is reported");
        assert_eq!(
            report.freshness_note(),
            Some("First 500 results · narrow your search")
        );
        assert!(!search.is_current(&run), "a run finishes once");
    }

    /// parity: SRCH-002
    #[test]
    fn blanks_search_nothing() {
        let mut search = searching("   ");

        assert!(!search.is_active());
        assert!(search.report().is_none());
        assert!(search.begin(FOLDER, &[enabled_root(FOLDER)]).is_none());
    }

    /// parity: SRCH-036
    #[test]
    fn a_search_of_contents_walks_the_folder_even_where_it_is_cached() {
        let mut search = searching("budget");
        search.set_search_in(SearchIn::NamesAndContents);

        let run = search.begin(FOLDER, &[enabled_root(FOLDER)]).expect("a search");

        assert_eq!(run.source, SearchSource::CurrentFolder);
        assert_eq!(run.search_in, SearchIn::NamesAndContents);
        let report = search.report().expect("a search is reported");
        assert!(
            !report.offers_to_cache_folder(),
            "the folder is cached already; the button would switch it off"
        );
        search.end();
        assert_eq!(
            search.search_in(),
            SearchIn::NamesAndContents,
            "the choice is kept"
        );
    }

    #[test]
    fn ending_the_search_forgets_the_scope_and_the_text() {
        let mut search = searching("report");
        search.set_scope(SearchScope::AllCachedFolders);

        search.end();

        assert_eq!(search.query(), "");
        assert_eq!(search.scope(), SearchScope::ThisFolder);
        assert!(search.report().is_none());
    }

    #[test]
    fn a_failed_search_shows_no_rows_and_says_why() {
        let mut search = searching("report");
        let run = search
            .begin(FOLDER, &[enabled_root(FOLDER)])
            .expect("a cached search");

        search.fail(&run, "The search cache is not running.".to_owned());

        let rows = search.results().map(ListModelExt::n_items);
        assert_eq!(rows, Some(0));
        let report = search.report().expect("a search is reported");
        assert_eq!(report.caption(), "The search cache is not running.");
    }
}
