// SPDX-License-Identifier: AGPL-3.0-only
//! Compiled index exclusions. Directory boundaries use canonical file URIs.

use std::path::Path;

use super::pattern::{is_wildcard, wildcard_matches};
use super::text::is_at_or_below;
use crate::location::{file_uri, normalise};
use crate::settings::SearchOptions;

/// Rules applied to local filenames before indexing or returning them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexRules {
    suffixes: Vec<String>,
    patterns: Vec<String>,
    excluded: Vec<String>,
    minimum_in: Vec<String>,
    exceptions: Vec<String>,
    minimum_size: u64,
}

impl IndexRules {
    /// Compiles the user's preferences. An empty rule set includes all names.
    pub fn new(options: &SearchOptions) -> Self {
        let mut rules = Self {
            excluded: folders(&options.excluded_folders),
            minimum_in: folders(&options.small_file_folders),
            exceptions: folders(&options.exception_folders),
            minimum_size: u64::from(options.minimum_size),
            ..Self::default()
        };
        for name in options
            .excluded_names
            .split([',', ';', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(128)
        {
            let name = name.to_lowercase();
            if let Some(suffix) = name
                .strip_prefix('*')
                .filter(|suffix| suffix.starts_with('.') && !is_wildcard(suffix))
            {
                rules.suffixes.push(suffix.to_owned());
            } else {
                rules.patterns.push(name);
            }
        }
        rules
    }

    /// Whether the name may be indexed and returned. The ancestor of an
    /// exception is kept traversable, while its other branches stay excluded.
    pub fn allows(&self, uri: &str, name: &str, is_dir: bool, size: Option<u64>) -> bool {
        if !uri.starts_with("file:///") {
            return true;
        }
        if self
            .exceptions
            .iter()
            .any(|folder| is_at_or_below(uri, folder) || (is_dir && is_at_or_below(folder, uri)))
        {
            return true;
        }
        if self.excluded.iter().any(|folder| is_at_or_below(uri, folder)) {
            return false;
        }
        if is_dir {
            return true;
        }
        if size.is_some_and(|size| size < self.minimum_size)
            && self.minimum_in.iter().any(|folder| is_at_or_below(uri, folder))
        {
            return false;
        }
        // The usual case (ASCII suffix rules) does not fold or allocate a name.
        let simple_suffix = self.suffixes.iter().any(|suffix| {
            name.len()
                .checked_sub(suffix.len())
                .and_then(|start| name.get(start..))
                .is_some_and(|end| end.eq_ignore_ascii_case(suffix))
        });
        if simple_suffix {
            return false;
        }
        if !self.patterns.is_empty() || (!name.is_ascii() && self.suffixes.iter().any(|s| !s.is_ascii())) {
            let folded = name.to_lowercase();
            return !self.suffixes.iter().any(|suffix| folded.ends_with(suffix))
                && !self
                    .patterns
                    .iter()
                    .any(|pattern| wildcard_matches(pattern, &folded));
        }
        true
    }
}

fn folders(value: &str) -> Vec<String> {
    value
        .split([';', '\n'])
        .map(str::trim)
        .take(128)
        .filter_map(|value| {
            let path = Path::new(value);
            if !path.is_absolute()
                || path
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
            {
                return None;
            }
            normalise(&file_uri(path)).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omits_generated_names_and_small_files_only_where_configured() {
        let rules = IndexRules::new(&SearchOptions {
            excluded_folders: "/data/cache".into(),
            small_file_folders: "/data/staging".into(),
            exception_folders: "/data/cache/keep".into(),
            ..SearchOptions::default()
        });
        assert!(!rules.allows("file:///data/a.PYC", "a.PYC", false, Some(100)));
        assert!(rules.allows("file:///data/.env", ".env", false, Some(12)));
        assert!(rules.allows("file:///data/a.odd", "a.odd", false, Some(12)));
        assert!(rules.allows("file:///data/cache", "cache", true, None));
        assert!(!rules.allows("file:///data/cache/no", "no", true, None));
        assert!(rules.allows("file:///data/cache/keep/a.tmp", "a.tmp", false, Some(12)));
        assert!(!rules.allows("file:///data/staging/a.odd", "a.odd", false, Some(12)));
        assert!(rules.allows("file:///data/staging/a.odd", "a.odd", false, Some(1024)));
        assert!(rules.allows("file:///data/staging-next/a.odd", "a.odd", false, Some(12)));
    }
}
