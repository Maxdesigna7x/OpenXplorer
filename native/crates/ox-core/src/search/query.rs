// SPDX-License-Identifier: AGPL-3.0-only
//! Searching the cache.
//!
//! Ports `search` in `v2.0.0:desktop/search_index.py` (SRCH-007 to SRCH-011 and
//! SRCH-017).

use std::sync::Arc;
use std::time::{Duration, Instant};

use gio::prelude::*;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::{Connection, Row};

use super::error::{check_cancelled, SearchError};
use super::facets::FacetMatcher;
use super::index::SearchIndex;
use super::mounts::read_mounts;
use super::pattern::{is_wildcard, wildcard_matches, word_in_name};
use super::root::{HiddenItems, RootStatus, SearchEngine};
use super::rules::IndexRules;
use super::text::{display_path, fold, folder_prefix, is_at_or_below, local_path, whole_seconds};
use crate::entry::EntryKind;
use crate::location::{file_uri, normalise};

/// Longest search text, in characters.
pub const MAX_QUERY_CHARS: usize = 512;

/// Results returned when the caller does not choose a limit.
pub const DEFAULT_RESULT_LIMIT: usize = 500;

/// Most results one search can return.
pub const MAX_RESULT_LIMIT: usize = 50_000;

/// Most distinct words of a query that are matched.
const MAX_QUERY_WORDS: usize = 20;

/// Words this long use the trigram index; shorter ones are too short for
/// trigrams and only get the substring check.
const MIN_TRIGRAM_WORD_CHARS: usize = 3;

/// SQLite virtual machine steps between two cancellation checks (SRCH-017).
const STEPS_PER_CANCEL_CHECK: i32 = 4000;

/// What to search for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    /// Words that must all occur in an item's name or parent path.
    pub text: String,
    /// Only this folder and its subfolders; `None` for every cached folder
    /// ("All cached folders").
    pub scope: Option<String>,
    /// Most results to return, 1 to [`MAX_RESULT_LIMIT`].
    pub limit: usize,
    /// Whether hidden items are returned (the "Hidden items" setting).
    pub hidden_items: HiddenItems,
}

impl SearchQuery {
    /// A search of every cached folder for `text`, with the default limit,
    /// leaving out hidden items.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            scope: None,
            limit: DEFAULT_RESULT_LIMIT,
            hidden_items: HiddenItems::Skip,
        }
    }
}

/// A page of matches in the selected local index roots.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LocalSearchPage {
    /// Index roots on available local disks.
    pub roots: Vec<String>,
    /// Matching rows skipped before this page.
    pub offset: usize,
    /// Metadata filters applied before paging.
    pub facets: FacetMatcher,
    /// Fetch an initial batch without sorting. A normal page replaces it.
    pub preview: bool,
}

/// One cached item that matched.
///
/// Results are never virtual and can always be operated on: the index
/// holds no shares, shortcuts or links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// The item's URI.
    pub uri: String,
    /// The folder that holds it (the "Folder" column).
    pub parent_uri: String,
    /// Display name.
    pub name: String,
    /// Opens as a folder. A cached regular file never does.
    pub is_dir: bool,
    /// Size in bytes; `None` for folders.
    pub size: Option<u64>,
    /// Modification time in seconds since the epoch.
    pub modified: Option<u64>,
    /// The Type column text.
    pub type_label: String,
    /// What GIO said the item was.
    pub kind: EntryKind,
    /// Hidden by name or by the backend.
    pub is_hidden: bool,
    /// The item's display path, a UNC path for SMB.
    pub path: String,
    /// When the item was cached, in seconds since the epoch.
    pub cached_at: Option<u64>,
    /// When its root's last complete scan finished.
    pub root_updated: Option<u64>,
    /// Its root's status.
    pub root_status: RootStatus,
}

/// The matches of one search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResults {
    /// Folders first, then by name ignoring case.
    pub hits: Vec<SearchHit>,
    /// More items matched than [`SearchResults::limit`].
    pub is_truncated: bool,
    /// The limit that applied.
    pub limit: usize,
    /// How long the search took.
    pub elapsed: Duration,
}

impl SearchIndex {
    /// Searches the enabled roots (`search` in Python). Every word of the
    /// query must occur, ignoring case, in the item's name followed by its
    /// parent path; an empty query matches nothing.
    ///
    /// A running query checks `cancellable` every 4,000 SQLite steps, so a
    /// newer keystroke stops it instead of waiting behind it.
    ///
    /// # Errors
    ///
    /// [`SearchError::QueryTooLong`] for more than [`MAX_QUERY_CHARS`]
    /// characters, [`SearchError::Cancelled`], [`SearchError::Location`]
    /// for an invalid scope, and database errors.
    pub fn search(
        &self,
        query: &SearchQuery,
        cancellable: Option<&gio::Cancellable>,
    ) -> Result<SearchResults, SearchError> {
        self.search_page(query, None, None, cancellable)
    }

    /// Searches across available local index roots with pagination.
    ///
    /// # Errors
    /// Invalid queries, cancellation, and database errors.
    pub fn search_local_disks(
        &self,
        query: &SearchQuery,
        page: &LocalSearchPage,
        cancellable: Option<&gio::Cancellable>,
    ) -> Result<SearchResults, SearchError> {
        self.search_page(query, Some(page), None, cancellable)
    }

    /// Searches the native index with the current exclusions, even while
    /// a background rebuild is replacing rows written under old rules.
    ///
    /// # Errors
    /// Invalid queries, cancellation, or database errors.
    pub fn search_with_rules(
        &self,
        query: &SearchQuery,
        page: Option<&LocalSearchPage>,
        rules: Arc<IndexRules>,
        cancellable: Option<&gio::Cancellable>,
    ) -> Result<SearchResults, SearchError> {
        self.search_page(query, page, Some(rules), cancellable)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "dispatches local compact search, remote SQLite search, and hybrid merges in one place"
    )]
    fn search_page(
        &self,
        query: &SearchQuery,
        page: Option<&LocalSearchPage>,
        rules: Option<Arc<IndexRules>>,
        cancellable: Option<&gio::Cancellable>,
    ) -> Result<SearchResults, SearchError> {
        if let Some(cancellable) = cancellable {
            check_cancelled(cancellable)?;
        }
        if query.text.chars().count() > MAX_QUERY_CHARS {
            return Err(SearchError::QueryTooLong);
        }
        let scope = query.scope.as_deref().map(normalise).transpose()?;
        let limit = query.limit.clamp(1, MAX_RESULT_LIMIT);
        let started = Instant::now();
        let words = query_words(&query.text);
        if page.map_or_else(
            || words.is_empty(),
            |page| page.roots.is_empty() || (words.is_empty() && page.facets == FacetMatcher::default()),
        ) {
            return Ok(SearchResults {
                hits: Vec::new(),
                is_truncated: false,
                limit,
                elapsed: Duration::ZERO,
            });
        }
        let nested_mounts: Vec<String> = if let Some(path) = scope.as_deref().and_then(local_path) {
            read_mounts()?
                .into_iter()
                .filter(|mount| mount.path != path && mount.path.starts_with(&path))
                .map(|mount| file_uri(&mount.path))
                .collect()
        } else {
            Vec::new()
        };
        let scope_arg = scope.as_deref().map(|uri| (uri, nested_mounts.as_slice()));
        let enabled_roots = self.roots()?;
        let has_local = enabled_roots
            .iter()
            .any(|root| root.is_enabled() && super::compact::is_local_root(&root.uri));
        let has_remote = page.is_none()
            && enabled_roots
                .iter()
                .any(|root| root.is_enabled() && !super::compact::is_local_root(&root.uri));

        if page.is_some() || (has_local && !has_remote) {
            let (hits, is_truncated) = self.compact().search(
                &enabled_roots,
                &words,
                scope_arg,
                query.hidden_items,
                page,
                rules.as_deref(),
                limit,
                cancellable,
            )?;
            return Ok(SearchResults {
                hits,
                is_truncated,
                limit,
                elapsed: started.elapsed(),
            });
        }

        let (local_hits, local_truncated) = if has_local {
            self.compact().search(
                &enabled_roots,
                &words,
                scope_arg,
                query.hidden_items,
                None,
                rules.as_deref(),
                limit,
                cancellable,
            )?
        } else {
            (Vec::new(), false)
        };

        let plan = QueryPlan::new(
            &words,
            scope_arg,
            query.hidden_items,
            self.engine(),
            limit,
            page,
            rules.is_some(),
        );
        let mut connection = self.connect()?;
        add_name_pattern_function(&connection)?;
        add_name_word_function(&connection)?;
        if let Some(page) = page.filter(|page| page.facets != FacetMatcher::default()) {
            add_page_facets_function(&connection, page.facets)?;
        }
        if let Some(rules) = rules {
            add_user_rule_function(&connection, rules)?;
        }
        let mut hits = run_cancellable(&mut connection, &plan, cancellable)?;
        let remote_truncated = hits.len() > limit;
        if local_hits.is_empty() {
            hits.truncate(limit);
            return Ok(SearchResults {
                hits,
                is_truncated: remote_truncated,
                limit,
                elapsed: started.elapsed(),
            });
        }
        hits.truncate(limit);
        hits.extend(local_hits);
        hits.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| {
                    a.name
                        .bytes()
                        .map(|byte| byte.to_ascii_lowercase())
                        .cmp(b.name.bytes().map(|byte| byte.to_ascii_lowercase()))
                })
                .then_with(|| a.uri.cmp(&b.uri))
        });
        let is_truncated = local_truncated || remote_truncated || hits.len() > limit;
        hits.truncate(limit);
        Ok(SearchResults {
            hits,
            is_truncated,
            limit,
            elapsed: started.elapsed(),
        })
    }
}

/// The folded, distinct words of `text`, at most [`MAX_QUERY_WORDS`]
/// (`list(dict.fromkeys(fold(text).split()))[:20]` in Python).
fn query_words(text: &str) -> Vec<String> {
    let folded = fold(text);
    let mut words: Vec<String> = Vec::new();
    for word in folded.split(is_python_space).filter(|word| !word.is_empty()) {
        if !words.iter().any(|known| known == word) {
            words.push(word.to_owned());
        }
    }
    words.truncate(MAX_QUERY_WORDS);
    words
}

/// Whether Python's `str.split()` splits at `character`: Unicode
/// `White_Space` plus the information separators U+001C to U+001F, which
/// Rust's `split_whitespace` keeps.
fn is_python_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

/// The SQL of one search and the values bound to it.
struct QueryPlan {
    sql: String,
    values: Vec<Value>,
}

impl QueryPlan {
    /// Builds the statement. Every word and path is bound as a value, never
    /// written into the SQL.
    fn new(
        words: &[String],
        scope: Option<(&str, &[String])>,
        hidden_items: HiddenItems,
        engine: SearchEngine,
        limit: usize,
        page: Option<&LocalSearchPage>,
        applies_rules: bool,
    ) -> Self {
        let mut plan = Self {
            sql: String::new(),
            values: Vec::new(),
        };
        let mut conditions = vec!["r.enabled=1".to_owned()];
        let indexed_words = engine == SearchEngine::Trigram && plan.bind_trigrams(words);
        if indexed_words {
            conditions.push("names_fts MATCH ?".to_owned());
        }
        for word in words {
            // A wildcard word matches the whole folded name (SRCH-004), by
            // the rules the folder's filter uses.
            if is_wildcard(word) {
                conditions.push(format!("{NAME_PATTERN_FUNCTION}(?, e.name)"));
                plan.values.push(Value::Text(word.clone()));
            } else if page.is_some() {
                conditions.push("instr(e.search_text, ?)>0".to_owned());
                plan.values.push(Value::Text(word.clone()));
            } else {
                // The folder may hold the word; in the name, the word
                // must not be found only in the extension.
                conditions.push(format!(
                    "instr(e.search_text, ?)>0 AND {NAME_WORD_FUNCTION}(?, e.name, e.parent)"
                ));
                plan.values.push(Value::Text(word.clone()));
                plan.values.push(Value::Text(word.clone()));
            }
        }
        if let Some((scope, nested_mounts)) = scope {
            conditions.push(plan.scope_condition(scope));
            for mount in nested_mounts {
                conditions.push(format!("NOT {}", plan.scope_condition(mount)));
            }
        }
        if hidden_items == HiddenItems::Skip {
            conditions.push("e.hidden=0".to_owned());
        }
        if let Some(page) = page {
            let placeholders = std::iter::repeat_n("?", page.roots.len())
                .collect::<Vec<_>>()
                .join(",");
            conditions.push(format!("r.uri LIKE 'file:///%' AND e.root IN ({placeholders})"));
            plan.values.extend(page.roots.iter().cloned().map(Value::Text));
            if page.facets != FacetMatcher::default() {
                conditions.push("ox_page_facets(e.name, e.is_dir, e.size, e.modified)".to_owned());
            }
        }
        if applies_rules {
            conditions.push("ox_index_rules(e.uri, e.name, e.is_dir, e.size)".to_owned());
        }
        // One row more than the limit tells whether results were cut off.
        plan.values.push(Value::Integer(sql_integer(limit + 1)));
        plan.values
            .push(Value::Integer(sql_integer(page.map_or(0, |page| page.offset))));
        // Rows are unique within a root. Disjoint roots are also unique
        // together, so avoid building a temporary grouping table for them.
        let may_overlap = page.is_none_or(|page| {
            page.roots.iter().enumerate().any(|(i, root)| {
                page.roots[..i]
                    .iter()
                    .any(|other| is_at_or_below(root, other) || is_at_or_below(other, root))
            })
        });
        let preview = page.is_some_and(|page| page.preview);
        let (grouping, order) = if preview {
            ("", "")
        } else {
            (
                if may_overlap { "GROUP BY e.uri" } else { "" },
                "ORDER BY e.is_dir DESC, e.name COLLATE NOCASE, e.uri",
            )
        };
        // Drive trigram searches from matching FTS rows. Otherwise SQLite
        // can pick the root index first and ask FTS to test each file in it.
        let source = if indexed_words {
            "names_fts CROSS JOIN entries e ON e.id=names_fts.rowid"
        } else {
            "entries e"
        };
        plan.sql = format!(
            "SELECT e.uri, e.parent, e.name, e.is_dir, e.size, e.modified, e.type, e.kind, e.hidden, e.seen,
                    r.updated, r.status
             FROM {source} JOIN roots r ON r.uri=e.root
             WHERE {}
             {grouping}
             {order}
             LIMIT ? OFFSET ?",
            conditions.join(" AND "),
        );
        plan
    }

    /// The trigram prefilter for the words long enough to have trigrams;
    /// Returns false when there are none.
    ///
    /// Safety rule "a filename is never query syntax" (SRCH-010): each word
    /// is quoted as an FTS5 string, doubling its quotes, and the whole
    /// expression is bound as a value.
    fn bind_trigrams(&mut self, words: &[String]) -> bool {
        let quoted: Vec<String> = words
            .iter()
            .filter(|word| !is_wildcard(word) && word.chars().count() >= MIN_TRIGRAM_WORD_CHARS)
            .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
            .collect();
        if quoted.is_empty() {
            return false;
        }
        self.values.push(Value::Text(quoted.join(" AND ")));
        true
    }

    /// Limits results to `scope` and everything below it.
    fn scope_condition(&mut self, scope: &str) -> String {
        let prefix = folder_prefix(scope);
        // SQLite's substr counts characters, not bytes.
        let prefix_chars = sql_integer(prefix.chars().count());
        self.values.push(Value::Text(scope.to_owned()));
        self.values.push(Value::Integer(prefix_chars));
        self.values.push(Value::Text(prefix));
        "(e.uri=? OR substr(e.uri, 1, ?)=?)".to_owned()
    }
}

/// The SQL function that tells whether a name matches a wildcard word.
const NAME_PATTERN_FUNCTION: &str = "ox_name_matches";

/// Adds [`NAME_PATTERN_FUNCTION`] to `connection`: whether the folded
/// name matches the folded wildcard word, as the folder's filter decides.
/// `SQLite`'s own `lower()` and `GLOB` fold ASCII only and read an unclosed
/// `[` differently, so `über*` would miss `Überblick.pdf`.
fn add_name_pattern_function(connection: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    connection.create_scalar_function(NAME_PATTERN_FUNCTION, 2, flags, |context| {
        let word = context.get_raw(0).as_str().unwrap_or_default();
        let name = context.get_raw(1).as_str().unwrap_or_default();
        Ok(wildcard_matches(word, &fold(name)))
    })
}

/// The SQL function that tells whether a plain word is in a name, by the
/// folder's filter rules, or in the folder that holds it (SRCH-008).
const NAME_WORD_FUNCTION: &str = "ox_word_matches";

/// Adds [`NAME_WORD_FUNCTION`] to `connection`: whether the folded word is
/// in the folded name, not only in its extension, or in the folded path of
/// the parent folder, as `search_text` holds it.
fn add_name_word_function(connection: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    connection.create_scalar_function(NAME_WORD_FUNCTION, 3, flags, |context| {
        let word = context.get_raw(0).as_str().unwrap_or_default();
        let name = context.get_raw(1).as_str().unwrap_or_default();
        let parent = context.get_raw(2).as_str().unwrap_or_default();
        Ok(word_in_name(word, &fold(name)) || fold(&display_path(parent)).contains(word))
    })
}

/// Applies metadata options before the page boundary.
fn add_page_facets_function(connection: &Connection, facets: FacetMatcher) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    connection.create_scalar_function("ox_page_facets", 4, flags, move |context| {
        let name = context.get_raw(0).as_str().unwrap_or_default();
        let is_dir: bool = context.get(1)?;
        let size: Option<i64> = context.get(2)?;
        let modified: f64 = context.get(3)?;
        Ok(facets.matches_metadata(
            name,
            is_dir,
            size.and_then(|value| u64::try_from(value).ok()),
            whole_seconds(modified),
            None,
        ))
    })
}

fn add_user_rule_function(connection: &Connection, rules: Arc<IndexRules>) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    connection.create_scalar_function("ox_index_rules", 4, flags, move |context| {
        let uri = context.get_raw(0).as_str()?;
        let name = context.get_raw(1).as_str()?;
        let is_dir = context.get(2)?;
        let size: Option<i64> = context.get(3)?;
        Ok(rules.allows(uri, name, is_dir, size.and_then(|size| u64::try_from(size).ok())))
    })
}

/// Runs the search, stopping when cancelled.
fn run_cancellable(
    connection: &mut Connection,
    plan: &QueryPlan,
    cancellable: Option<&gio::Cancellable>,
) -> Result<Vec<SearchHit>, SearchError> {
    if let Some(cancellable) = cancellable {
        let cancellable = cancellable.clone();
        connection.progress_handler(STEPS_PER_CANCEL_CHECK, Some(move || cancellable.is_cancelled()))?;
    }
    let hits = read_hits(connection, plan);
    if cancellable.is_some() {
        // The cache pools its connections, so the handler must not outlive
        // the query: it holds this search's `Cancellable`, and the next
        // operation that borrows the connection would be interrupted once
        // that search was cancelled.
        connection.progress_handler(0, None::<fn() -> bool>)?;
    }
    match (hits, cancellable) {
        // SQLite reports the interruption as its own error; the caller
        // needs to know it was a cancellation.
        (Err(_), Some(cancellable)) if cancellable.is_cancelled() => Err(SearchError::Cancelled),
        (hits, _) => Ok(hits?),
    }
}

/// Runs `plan` and reads every row.
fn read_hits(connection: &Connection, plan: &QueryPlan) -> rusqlite::Result<Vec<SearchHit>> {
    let mut statement = connection.prepare(&plan.sql)?;
    let parameters = rusqlite::params_from_iter(plan.values.iter());
    let hits = statement.query_map(parameters, hit_from_row)?;
    hits.collect()
}

/// Reads one result row.
fn hit_from_row(row: &Row<'_>) -> rusqlite::Result<SearchHit> {
    let uri: String = row.get("uri")?;
    let kind = entry_kind_from_stored(&row.get::<_, String>("kind")?);
    let size: Option<i64> = row.get("size")?;
    Ok(SearchHit {
        path: display_path(&uri),
        is_dir: opens_as_folder(kind, row.get("is_dir")?),
        uri,
        parent_uri: row.get("parent")?,
        name: row.get("name")?,
        size: size.and_then(|size| u64::try_from(size).ok()),
        modified: whole_seconds(row.get("modified")?),
        type_label: row.get("type")?,
        kind,
        is_hidden: row.get("hidden")?,
        cached_at: whole_seconds(row.get("seen")?),
        root_updated: whole_seconds(row.get("updated")?),
        root_status: RootStatus::from_stored(&row.get::<_, String>("status")?),
    })
}

/// Whether a cached item opens as a folder. The stored kind decides: a
/// regular file, device node or link never does, even if an older row
/// says it is a folder (SRCH-009).
fn opens_as_folder(kind: EntryKind, stored_is_dir: bool) -> bool {
    match kind {
        EntryKind::Directory => true,
        EntryKind::File | EntryKind::Special | EntryKind::Symlink => false,
        EntryKind::Mountable | EntryKind::Shortcut | EntryKind::Unknown => stored_is_dir,
    }
}

/// The kind a stored word names; unknown words are [`EntryKind::Unknown`].
fn entry_kind_from_stored(word: &str) -> EntryKind {
    EntryKind::ALL
        .into_iter()
        .find(|kind| kind.as_str() == word)
        .unwrap_or(EntryKind::Unknown)
}

/// A count as an SQLite integer.
fn sql_integer(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::fixtures::{found_names, listed_file, listed_folder, search, ScannedShare, SHARE};
    use crate::search::scan::ListedItem;

    #[test]
    fn local_disk_pages_filter_before_paging_and_deduplicate_overlapping_roots() {
        use crate::search::{Caching, KindFacet, SearchFacets};
        let share = ScannedShare::new();
        share.store(&[listed_file(SHARE, "07-report.jpg")]);
        let roots = [
            (
                "file:///example/one",
                vec!["01-report.txt", "03-report.jpg", "05-report.jpg"],
            ),
            (
                "file:///example/two",
                vec!["02-report.txt", "04-report.jpg", "06-report.jpg"],
            ),
            ("file:///example/offline", vec!["00-report.jpg"]),
        ];
        for (root, names) in roots {
            share
                .index
                .configure(root, Caching::Enabled, "", HiddenItems::Skip)
                .unwrap();
            let generation = share.index.begin_scan(root).unwrap();
            let entries: Vec<_> = names.iter().map(|name| listed_file(root, name)).collect();
            share.index.store_scanned(root, &generation, &entries).unwrap();
        }
        let overlap = "file:///example";
        share
            .index
            .configure(overlap, Caching::Enabled, "", HiddenItems::Skip)
            .unwrap();
        let generation = share.index.begin_scan(overlap).unwrap();
        share
            .index
            .store_scanned(
                overlap,
                &generation,
                &[listed_file("file:///example/one", "03-report.jpg")],
            )
            .unwrap();

        let mut query = SearchQuery::new("jpg");
        query.limit = 2;
        let mut page = LocalSearchPage {
            roots: ["file:///example/one", "file:///example/two", overlap, SHARE]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            ..LocalSearchPage::default()
        };
        let first = share.index.search_local_disks(&query, &page, None).unwrap();
        assert!(first.is_truncated);
        assert_eq!(
            first.hits.iter().map(|hit| hit.name.as_str()).collect::<Vec<_>>(),
            ["03-report.jpg", "04-report.jpg"]
        );

        query.text.clear();
        page.offset = 2;
        page.facets = SearchFacets {
            kind: KindFacet::Images,
            ..SearchFacets::default()
        }
        .matcher(&glib::DateTime::now_local().unwrap());
        let second = share.index.search_local_disks(&query, &page, None).unwrap();
        assert!(!second.is_truncated);
        assert_eq!(
            second
                .hits
                .iter()
                .map(|hit| hit.name.as_str())
                .collect::<Vec<_>>(),
            ["05-report.jpg", "06-report.jpg"]
        );
    }

    /// A search of every cached folder for `text`, returning at most
    /// `limit` hits.
    #[test]
    #[ignore = "timing sample with a synthetic persistent index"]
    fn benchmark_native_queries_with_one_hundred_thousand_names() {
        use crate::search::Caching;
        use crate::settings::SearchOptions;

        let cache = ScannedShare::new();
        let root = "file:///example/disk";
        cache
            .index
            .configure(root, Caching::Enabled, "", HiddenItems::Skip)
            .unwrap();
        let generation = cache.index.begin_scan(root).unwrap();
        let started = Instant::now();
        for start in (0..100_000).step_by(512) {
            let batch: Vec<_> = (start..(start + 512).min(100_000))
                .map(|number| listed_file(root, &format!("document-{number:05}.pdf")))
                .collect();
            cache.index.store_scanned(root, &generation, &batch).unwrap();
        }
        println!("100,000 synthetic names written in {:?}", started.elapsed());
        let rules = Arc::new(IndexRules::new(&SearchOptions::default()));
        let page = LocalSearchPage {
            roots: vec![root.into()],
            ..LocalSearchPage::default()
        };
        for (phase, preview) in [("first batch", true), ("sorted page", false)] {
            let page = LocalSearchPage {
                preview,
                ..page.clone()
            };
            for (word, count) in [("doc", 50), ("document-99999", 1), ("missing", 0), ("do", 50)] {
                let query = limited(word, 50);
                let mut runs = Vec::new();
                for _ in 0..5 {
                    let start = Instant::now();
                    let result = cache
                        .index
                        .search_with_rules(&query, Some(&page), Arc::clone(&rules), None)
                        .unwrap();
                    runs.push(start.elapsed());
                    assert_eq!(result.hits.len(), count);
                }
                runs.sort_unstable();
                println!(
                    "native / {phase} / {word}: median {:?}, max {:?}",
                    runs[2], runs[4]
                );
            }
        }
    }

    fn limited(text: &str, limit: usize) -> SearchQuery {
        SearchQuery {
            limit,
            ..SearchQuery::new(text)
        }
    }

    /// A search for `text` below `scope`.
    fn scoped(text: &str, scope: &str) -> SearchQuery {
        SearchQuery {
            scope: Some(scope.to_owned()),
            ..SearchQuery::new(text)
        }
    }

    /// The kind words of both apps read back as the kind that wrote them;
    /// a word neither app writes reads as [`EntryKind::Unknown`].
    #[test]
    fn stored_kind_words_read_back_as_the_same_kind() {
        for kind in EntryKind::ALL {
            assert_eq!(entry_kind_from_stored(kind.as_str()), kind);
        }
        assert_eq!(entry_kind_from_stored("fifo"), EntryKind::Unknown);
    }

    /// parity: SRCH-008
    #[test]
    fn query_words_are_folded_distinct_and_limited() {
        assert_eq!(query_words("Bank  bank BANK Report"), ["bank", "report"]);
        assert_eq!(query_words("a\u{1f}b"), ["a", "b"]);
        let many: Vec<String> = (0..30).map(|number| format!("w{number}")).collect();
        assert_eq!(query_words(&many.join(" ")).len(), MAX_QUERY_WORDS);
    }

    /// parity: SRCH-008
    #[test]
    fn every_word_must_occur_in_the_name_or_parent_path() {
        let share = ScannedShare::new();
        let reports = format!("{SHARE}/Reports");
        share.store(&[
            listed_file(&reports, "q3-bank.pdf"),
            listed_file(SHARE, "bank.pdf"),
        ]);

        let in_reports = share.found_names("REPORTS bank");
        let everywhere = share.found_names("Bank");

        assert_eq!(in_reports, ["q3-bank.pdf"]);
        assert_eq!(everywhere, ["bank.pdf", "q3-bank.pdf"]);
    }

    /// parity: SRCH-004
    #[test]
    fn a_wildcard_word_matches_the_whole_cached_name() {
        let share = ScannedShare::new();
        let reports = format!("{SHARE}/Reports");
        share.store(&[
            listed_file(&reports, "Q3-bank.PDF"),
            listed_file(SHARE, "bank.pdf.txt"),
            listed_file(SHARE, "draft.pdf"),
            listed_file(SHARE, "Überblick.pdf"),
            listed_file(SHARE, "straße.txt"),
            listed_file(SHARE, "[draft.txt"),
        ]);

        assert_eq!(
            share.found_names("*.pdf"),
            ["draft.pdf", "Q3-bank.PDF", "Überblick.pdf"]
        );
        assert_eq!(share.found_names("reports [!d]*.pdf"), ["Q3-bank.PDF"]);
        assert_eq!(share.found_names("über*"), ["Überblick.pdf"]);
        assert_eq!(share.found_names("straße*"), ["straße.txt"]);
        assert_eq!(share.found_names("[draft*"), ["[draft.txt"]);
    }

    /// parity: SRCH-008
    #[test]
    fn a_query_longer_than_512_characters_is_refused() {
        let share = ScannedShare::new();
        let longest = "é".repeat(MAX_QUERY_CHARS);
        let too_long = "é".repeat(MAX_QUERY_CHARS + 1);

        let accepted = share.index.search(&SearchQuery::new(longest), None);
        let refused = share.index.search(&SearchQuery::new(too_long), None);

        assert!(accepted.is_ok());
        let error = refused.expect_err("513 characters are too many");
        assert_eq!(error.to_string(), "Search must be at most 512 characters.");
    }

    /// parity: SRCH-008
    #[test]
    fn an_empty_query_finds_nothing() {
        let share = ScannedShare::new();
        share.store(&[listed_file(SHARE, "bank.pdf")]);

        let results = share.index.search(&SearchQuery::new(" \t "), None).unwrap();

        assert!(results.hits.is_empty());
        assert!(!results.is_truncated);
        assert_eq!(results.elapsed, Duration::ZERO);
    }

    /// parity: SRCH-009
    #[test]
    fn folders_come_first_then_names_ignoring_case() {
        let share = ScannedShare::new();
        share.store(&[
            listed_file(SHARE, "item b.txt"),
            listed_file(SHARE, "Item a.txt"),
            listed_folder(SHARE, "item z"),
        ]);

        assert_eq!(share.found_names("item"), ["item z", "Item a.txt", "item b.txt"]);
    }

    /// parity: SRCH-009
    #[test]
    fn results_beyond_the_limit_are_cut_off_and_flagged() {
        let share = ScannedShare::new();
        let items: Vec<ListedItem> = ["a", "b", "c"]
            .into_iter()
            .map(|name| listed_file(SHARE, &format!("{name}-report.txt")))
            .collect();
        share.store(&items);

        let cut_off = share.index.search(&limited("report", 2), None).unwrap();
        let complete = share.index.search(&limited("report", 3), None).unwrap();

        assert_eq!(cut_off.hits.len(), 2);
        assert!(cut_off.is_truncated);
        assert_eq!(complete.hits.len(), 3);
        assert!(!complete.is_truncated);
    }

    /// parity: SRCH-009
    #[test]
    fn the_limit_stays_between_1_and_2000() {
        let share = ScannedShare::new();

        let smallest = share.index.search(&limited("report", 0), None).unwrap();
        let largest = share
            .index
            .search(&limited("report", MAX_RESULT_LIMIT + 1000), None)
            .unwrap();

        assert_eq!(smallest.limit, 1);
        assert_eq!(largest.limit, MAX_RESULT_LIMIT);
        assert_eq!(SearchQuery::new("report").limit, DEFAULT_RESULT_LIMIT);
    }

    /// A hit carries what the search results show: size, time, type and
    /// kind, when it was cached, and its root's state.
    ///
    /// parity: SRCH-009
    #[test]
    fn a_hit_carries_its_metadata_and_root_state() {
        let share = ScannedShare::new();
        share.store(&[listed_file(SHARE, "bank.pdf")]);

        let hit = &search(&share.index, "bank")[0];

        assert_eq!(hit.uri, "smb://nas/share/bank.pdf");
        assert_eq!(hit.size, Some(12));
        assert_eq!(hit.modified, Some(1));
        assert_eq!(hit.type_label, "File");
        assert_eq!(hit.kind, EntryKind::File);
        assert!(!hit.is_hidden);
        assert!(hit.cached_at.is_some());
        assert!(hit.root_updated.is_some());
        assert_eq!(hit.root_status, RootStatus::Ready);
    }

    /// The scope is the folder and its subfolders; a sibling whose name
    /// starts the same is outside it. Without a scope every cached folder
    /// is searched ("All cached folders").
    ///
    /// parity: SRCH-007, SRCH-011
    #[test]
    fn a_scope_limits_results_to_its_folder_and_subfolders() {
        let share = ScannedShare::new();
        let folder = format!("{SHARE}/a");
        let sibling = format!("{SHARE}/ab");
        share.store(&[
            listed_file(&folder, "one.txt"),
            listed_file(&format!("{folder}/deep"), "two.txt"),
            listed_file(&sibling, "three.txt"),
        ]);

        let in_scope = share.index.search(&scoped("txt", &folder), None).unwrap();
        let names: Vec<&str> = in_scope.hits.iter().map(|hit| hit.name.as_str()).collect();

        assert_eq!(names, ["one.txt", "two.txt"]);
        assert_eq!(share.found_names("txt").len(), 3);
    }

    /// parity: SRCH-007
    #[test]
    fn hidden_items_are_found_only_when_shown() {
        let share = ScannedShare::new();
        let mut hidden = listed_file(SHARE, ".bank.pdf");
        hidden.is_hidden = true;
        share.store(&[hidden]);
        let shown = SearchQuery {
            hidden_items: HiddenItems::Include,
            ..SearchQuery::new("bank")
        };

        let with_hidden = share.index.search(&shown, None).unwrap();

        assert!(share.found_names("bank").is_empty());
        assert_eq!(with_hidden.hits[0].name, ".bank.pdf");
        assert!(with_hidden.hits[0].is_hidden);
    }

    /// parity: SRCH-010
    #[test]
    fn the_engine_is_the_trigram_index() {
        let share = ScannedShare::new();

        assert_eq!(share.index.engine(), SearchEngine::Trigram);
        assert_eq!(SearchEngine::Trigram.label(), "SQLite FTS5 trigram");
        assert_eq!(
            SearchEngine::SubstringFallback.label(),
            "SQLite substring fallback"
        );
    }

    /// Words of one or two characters have no trigrams and are matched as
    /// substrings; longer words go through the trigram index first.
    ///
    /// parity: SRCH-010
    #[test]
    fn short_and_long_words_both_match_inside_names() {
        let share = ScannedShare::new();
        share.store(&[listed_file(SHARE, "xy-report.pdf")]);

        assert_eq!(share.found_names("y"), ["xy-report.pdf"]);
        assert_eq!(share.found_names("y-r"), ["xy-report.pdf"]);
        assert_eq!(share.found_names("port.p"), ["xy-report.pdf"]);
    }

    /// A word found only in a name's extension does not find it, as in the
    /// folder's filter; the folder that holds it still may.
    ///
    /// parity: SRCH-004, SRCH-008
    #[test]
    fn a_word_inside_the_extension_alone_finds_nothing() {
        let share = ScannedShare::new();
        share.store(&[
            listed_file(SHARE, "PD - M5753RA - 66873.pdf"),
            listed_file(SHARE, "WO - TM - M5753 - 66873.pdf"),
        ]);

        assert_eq!(share.found_names("pd - m5753"), ["PD - M5753RA - 66873.pdf"]);
        assert_eq!(share.found_names("pdf m5753").len(), 2);
        assert_eq!(share.found_names("df"), Vec::<String>::new());
    }

    /// parity: SRCH-017
    #[test]
    fn a_cancelled_search_does_not_run() {
        let share = ScannedShare::new();
        let cancellable = gio::Cancellable::new();
        cancellable.cancel();

        let result = share.index.search(&SearchQuery::new("bank"), Some(&cancellable));

        assert!(matches!(result, Err(SearchError::Cancelled)));
    }

    /// A query that is already running stops at its next check, every
    /// 4,000 SQLite steps, instead of reading every row first.
    ///
    /// parity: SRCH-017
    #[test]
    fn a_running_search_stops_when_cancelled() {
        let share = ScannedShare::new();
        let items: Vec<ListedItem> = (0..3000)
            .map(|number| listed_file(SHARE, &format!("{number}.pdf")))
            .collect();
        share.store(&items);
        let words = vec!["pd".to_owned()];
        let plan = QueryPlan::new(
            &words,
            None,
            HiddenItems::Skip,
            SearchEngine::Trigram,
            2000,
            None,
            false,
        );
        let mut connection = share.index.connect().unwrap();
        let cancellable = gio::Cancellable::new();

        cancellable.cancel();
        let result = run_cancellable(&mut connection, &plan, Some(&cancellable));

        assert!(matches!(result, Err(SearchError::Cancelled)));
        assert_eq!(found_names(&share.index, "2999.pdf"), ["2999.pdf"]);
    }

    /// parity: SRCH-010
    #[test]
    fn short_words_skip_the_trigram_prefilter() {
        let words = vec!["ab".to_owned(), "a\"b\"c".to_owned()];

        let plan = QueryPlan::new(
            &words,
            None,
            HiddenItems::Skip,
            SearchEngine::Trigram,
            10,
            None,
            false,
        );

        assert_eq!(plan.values[0], Value::Text("\"a\"\"b\"\"c\"".to_owned()));
        assert_eq!(plan.sql.matches("MATCH ?").count(), 1);
    }

    /// parity: SRCH-010
    #[test]
    fn the_substring_fallback_never_uses_the_full_text_table() {
        let words = vec!["report".to_owned()];

        let plan = QueryPlan::new(
            &words,
            None,
            HiddenItems::Include,
            SearchEngine::SubstringFallback,
            10,
            None,
            false,
        );

        assert!(!plan.sql.contains("names_fts"));
        assert!(!plan.sql.contains("e.hidden=0"));
    }

    /// parity: SRCH-009
    #[test]
    fn only_real_folders_open_as_folders() {
        assert!(opens_as_folder(EntryKind::Directory, false));
        assert!(!opens_as_folder(EntryKind::File, true));
        assert!(!opens_as_folder(EntryKind::Special, true));
        assert!(opens_as_folder(EntryKind::Mountable, true));
    }
}
