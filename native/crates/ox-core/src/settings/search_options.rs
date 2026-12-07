// SPDX-License-Identifier: AGPL-3.0-only
//! Preferences for the native file index and its exclusion rules.

use serde::{Deserialize, Serialize};

/// Search options shared by the window and its index service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SearchOptions {
    /// Automatically add newly mounted local disks to the native index.
    pub discover_disks: bool,
    /// Filename patterns separated by commas or semicolons.
    pub excluded_names: String,
    /// Absolute directories separated by semicolons or newlines.
    pub excluded_folders: String,
    /// Absolute directories where the minimum file size applies.
    pub small_file_folders: String,
    /// Minimum size in bytes inside the specified directories.
    pub minimum_size: u32,
    /// Absolute directories exempt from the custom rules.
    pub exception_folders: String,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            discover_disks: true,
            excluded_names: "*.tmp, *.part, *.pyc".to_owned(),
            excluded_folders: String::new(),
            small_file_folders: String::new(),
            minimum_size: 1024,
            exception_folders: String::new(),
        }
    }
}

impl SearchOptions {
    pub(super) fn bounded(mut self) -> Self {
        for field in [
            &mut self.excluded_names,
            &mut self.excluded_folders,
            &mut self.small_file_folders,
            &mut self.exception_folders,
        ] {
            *field = field.trim().chars().take(4096).collect();
        }
        self.minimum_size = self.minimum_size.min(1_048_576);
        self
    }

    pub(super) fn from_value(value: &serde_json::Value) -> Option<Self> {
        serde_json::from_value::<Self>(value.clone())
            .ok()
            .map(Self::bounded)
    }

    pub(super) fn is_default(&self) -> bool {
        self == &Self::default()
    }
}
