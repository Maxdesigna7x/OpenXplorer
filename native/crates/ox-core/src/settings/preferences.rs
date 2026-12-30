// SPDX-License-Identifier: AGPL-3.0-only
//! User preferences: their defaults, the values each one accepts, and how an
//! untrusted update is read and applied.
//!
//! Ports `update_preferences` in `v2.0.0:desktop/core.py`, including the JSON type
//! checks Python makes (`type(size) is int`, `isinstance(value, bool)`), so
//! both applications accept and ignore exactly the same values.

use std::ops::RangeInclusive;

use serde::Serialize;
use serde_json::Value;

use super::choices::{ContextMenu, StripPosition, Theme, View, ZipOpening};
use super::pane_options::DetailsPaneOptions;
use super::tree_options::FolderTreeOptions;
use super::view_options::ViewOptions;
use super::view_properties::{read_folder_views, FolderView, ViewProperties};
use super::SettingsError;
use crate::grouping::GroupBy;
use crate::location;

/// Text sizes offered in Settings, in percent.
pub const TEXT_SIZES: [u32; 8] = [80, 90, 100, 110, 125, 150, 175, 200];

/// The text size of a new installation and of "Reset text size", in percent.
pub const DEFAULT_TEXT_SIZE: u32 = 100;

/// Accepted network refresh intervals, in seconds.
pub const NETWORK_INTERVALS: [u32; 3] = [30, 60, 300];

/// The network refresh interval of a new installation, in seconds.
const DEFAULT_NETWORK_INTERVAL: u32 = 60;

/// Accepted sidebar widths, in pixels.
pub const SIDEBAR_WIDTHS: RangeInclusive<u32> = 140..=560;

/// Accepted window widths, in pixels: from the window's minimum up.
pub const WINDOW_WIDTHS: RangeInclusive<u32> = 400..=16_384;

/// Accepted window heights, in pixels: from the window's minimum up.
pub const WINDOW_HEIGHTS: RangeInclusive<u32> = 240..=16_384;

/// The size new windows open at, and whether they open maximized: the
/// last window's (TAB-054). The Python app ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowSize {
    /// The width when not maximized, in pixels.
    pub width: u32,
    /// The height when not maximized, in pixels.
    pub height: u32,
    /// Whether the window was maximized.
    pub maximized: bool,
}

impl WindowSize {
    /// Reads `{"width", "height", "maximized"}`; `None` unless both sizes
    /// are within [`WINDOW_WIDTHS`] and [`WINDOW_HEIGHTS`].
    fn from_json(value: &Value) -> Option<Self> {
        let size = |key: &str, range: RangeInclusive<u32>| {
            let pixels = value.get(key)?.as_u64()?;
            u32::try_from(pixels).ok().filter(|pixels| range.contains(pixels))
        };
        Some(Self {
            width: size("width", WINDOW_WIDTHS)?,
            height: size("height", WINDOW_HEIGHTS)?,
            maximized: value.get("maximized").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// Whether both sizes are ones a window may open at.
    fn is_valid(self) -> bool {
        WINDOW_WIDTHS.contains(&self.width) && WINDOW_HEIGHTS.contains(&self.height)
    }
}

/// A resizable column of the Details view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Column {
    /// The file name.
    Name,
    /// Date modified.
    Modified,
    /// The containing folder, shown in search results.
    ParentUri,
    /// The type description.
    Type,
    /// The size.
    Size,
    /// Date created; this and the next three are the native app's own.
    Created,
    /// The file extension.
    Extension,
    /// The owner's name.
    Owner,
    /// The permission bits.
    Permissions,
}

impl Column {
    /// Every column: the Python app's, in the order it stores them, then
    /// the native app's own.
    pub const ALL: [Column; 9] = [
        Column::Name,
        Column::Modified,
        Column::ParentUri,
        Column::Type,
        Column::Size,
        Column::Created,
        Column::Extension,
        Column::Owner,
        Column::Permissions,
    ];

    /// The key used in `columnWidths` and by the UI (`parentUri`, ...).
    pub const fn as_str(self) -> &'static str {
        match self {
            Column::Name => "name",
            Column::Modified => "modified",
            Column::ParentUri => "parentUri",
            Column::Type => "type",
            Column::Size => "size",
            Column::Created => "created",
            Column::Extension => "extension",
            Column::Owner => "owner",
            Column::Permissions => "permissions",
        }
    }

    /// The widths, in pixels, this column may be saved with.
    pub fn width_range(self) -> RangeInclusive<u32> {
        match self {
            Column::Name | Column::ParentUri => 140..=1600,
            Column::Modified | Column::Created => 100..=1000,
            Column::Type | Column::Owner | Column::Permissions => 80..=1000,
            Column::Size | Column::Extension => 70..=600,
        }
    }
}

/// The width the Details view measured for one column, before it is
/// checked against [`Column::width_range`] and rounded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColumnWidth {
    /// The column.
    pub column: Column,
    /// Its width in pixels.
    pub pixels: f64,
}

/// Saved Details-view column widths; unset columns use their default width.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnWidths {
    /// Width of [`Column::Name`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<u32>,
    /// Width of [`Column::Modified`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<u32>,
    /// Width of [`Column::ParentUri`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_uri: Option<u32>,
    /// Width of [`Column::Type`].
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub file_type: Option<u32>,
    /// Width of [`Column::Size`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u32>,
    /// Width of [`Column::Created`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<u32>,
    /// Width of [`Column::Extension`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension: Option<u32>,
    /// Width of [`Column::Owner`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<u32>,
    /// Width of [`Column::Permissions`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<u32>,
}

impl ColumnWidths {
    /// The saved width of `column`.
    pub fn get(&self, column: Column) -> Option<u32> {
        match column {
            Column::Name => self.name,
            Column::Modified => self.modified,
            Column::ParentUri => self.parent_uri,
            Column::Type => self.file_type,
            Column::Size => self.size,
            Column::Created => self.created,
            Column::Extension => self.extension,
            Column::Owner => self.owner,
            Column::Permissions => self.permissions,
        }
    }

    /// Keeps only in-range widths, rounded like Python's `round()`.
    pub fn from_values(values: &[ColumnWidth]) -> Self {
        let mut widths = Self::default();
        for requested in values {
            let column = requested.column;
            if let Some(width) = bounded_width(requested.pixels, column.width_range()) {
                *widths.width_mut(column) = Some(width);
            }
        }
        widths
    }

    /// True if no column has a saved width.
    pub fn is_empty(&self) -> bool {
        Column::ALL.iter().all(|&column| self.get(column).is_none())
    }

    fn width_mut(&mut self, column: Column) -> &mut Option<u32> {
        match column {
            Column::Name => &mut self.name,
            Column::Modified => &mut self.modified,
            Column::ParentUri => &mut self.parent_uri,
            Column::Type => &mut self.file_type,
            Column::Size => &mut self.size,
            Column::Created => &mut self.created,
            Column::Extension => &mut self.extension,
            Column::Owner => &mut self.owner,
            Column::Permissions => &mut self.permissions,
        }
    }
}

/// User preferences shared by every window and by the Python app.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate saved on/off preference"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    /// Optional palette and layout overrides.
    #[serde(skip_serializing_if = "super::AppearanceOptions::is_default")]
    pub appearance_options: super::AppearanceOptions,
    /// The colour theme.
    pub theme: Theme,
    /// Details list or icon grid.
    pub view: View,
    /// Details pane visible. Off by default, as Windows 11 Explorer opens
    /// with its Details and Preview panes closed. Stored as `details`, the
    /// Python app's key, whatever its value, so a file that has it keeps
    /// the pane as it was.
    #[serde(rename = "details")]
    pub show_details_pane: bool,
    /// Hidden files shown.
    pub show_hidden: bool,
    /// Background search indexing enabled.
    pub auto_index: bool,
    /// Native search settings and index exclusion rules.
    #[serde(skip_serializing_if = "super::SearchOptions::is_default")]
    pub search_options: super::SearchOptions,
    /// Classic (Windows 10) or compact (Windows 11) context menus.
    pub context_menu: ContextMenu,
    /// Where the compact menu's strip sits; stored only when it is not
    /// the pointer's side.
    #[serde(
        rename = "menuStripPosition",
        skip_serializing_if = "StripPosition::is_pointer"
    )]
    pub strip_position: StripPosition,
    /// Shift+F10 opens the classic (Windows 10) menu instead of the
    /// right-click menu's style, which Windows 11 opens on Shift+F10.
    /// Stored only when on.
    #[serde(rename = "shiftF10Classic", skip_serializing_if = "std::ops::Not::not")]
    pub shift_f10_classic: bool,
    /// Folder item counts were turned on in this app. Files of older
    /// releases store `viewOptions.countFolderItems: true`, then the
    /// default, whenever any view option changed, so without this mark
    /// that value gives way to Explorer's empty folder Size once
    /// (`read.rs`). Stored only when set.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub item_counts_chosen: bool,
    /// The classic menu was chosen in this app. Files the Python app or an
    /// older release wrote store `"win10"`, its default, whether chosen or
    /// not, so without this mark that value gives way to the compact menu
    /// once, as Windows 11 Explorer opens it (`read.rs`). Stored only when
    /// set.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub classic_menu_chosen: bool,
    /// Seconds between network location refreshes: 30, 60 or 300.
    pub network_interval: u32,
    /// Percent: 80, 90, 100, 110, 125, 150, 175 or 200.
    pub text_size: u32,
    /// Animate changes made with the folder view's zoom gesture.
    pub animate_view_zoom: bool,
    /// Animate the folder view when the window resizes.
    pub animate_window_resize: bool,
    /// Duration shared by folder zoom and window resize, in milliseconds.
    pub view_zoom_ms: u32,
    /// Sidebar width in pixels, once the user resized it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<u32>,
    /// Details-view column widths, once the user resized or reset them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column_widths: Option<ColumnWidths>,
    /// The last window's size, once a window was resized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_size: Option<WindowSize>,
    /// The size other applications' Open and Save dialogs open at, once
    /// one was resized (INT-032), kept apart from the windows' size as
    /// Windows keeps its common file dialog's. Never maximized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog_size: Option<WindowSize>,
    /// The address bar's crumbs start at `/` instead of the closest place
    /// (Dolphin's `ShowFullPath`). Stored only when on, as are the next
    /// two, so the Python app's file keeps its layout.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub show_full_path: bool,
    /// New windows show the address as editable text instead of crumbs
    /// (Dolphin's `EditableUrl`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub editable_location: bool,
    /// Folders opened from other apps open in a new window instead of a
    /// new tab (Dolphin's `OpenExternallyCalledFolderInNewTab`, inverted).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub external_folders_in_new_window: bool,
    /// Archives the app can read open as folders in its archive browser
    /// (Dolphin's "Open archives as folder", ARC-022); off, they open in
    /// their default application. Saved only when off, like the options
    /// below.
    #[serde(skip_serializing_if = "is_true")]
    pub browse_archives: bool,
    /// How a ZIP opens when [`Self::browse_archives`] is on: in the tab
    /// like a folder, as Windows Explorer opens it, or in its own window
    /// (ARC-026). Stored only when the window is chosen.
    #[serde(skip_serializing_if = "ZipOpening::is_folder")]
    pub zip_opening: ZipOpening,
    /// The details pane's own options; saved only once changed, so the
    /// settings of a new installation stay as the Python app writes them.
    #[serde(skip_serializing_if = "DetailsPaneOptions::is_default")]
    pub details_pane_options: DetailsPaneOptions,
    /// The folder views' options: previews, item counts and the details
    /// columns; saved only once changed.
    #[serde(skip_serializing_if = "ViewOptions::is_default")]
    pub view_options: ViewOptions,
    /// The window's title is the folder's full path instead of its name
    /// (Dolphin's `ShowFullPathInTitlebar`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub full_path_in_title: bool,
    /// Ask before moving items to the Recycle Bin (Windows' "Display
    /// delete confirmation dialog"). Off by default, as in Windows 11, so
    /// stored only when on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub confirm_trash: bool,
    /// Ask before deleting items permanently; this and the next one are
    /// stored only when off.
    #[serde(skip_serializing_if = "is_true")]
    pub confirm_delete: bool,
    /// Ask before emptying the Recycle Bin.
    #[serde(skip_serializing_if = "is_true")]
    pub confirm_empty_trash: bool,
    /// Ask before closing a window with several tabs (Dolphin's
    /// `ConfirmClosingMultipleTabs`); off, as Explorer never asks.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub confirm_close_tabs: bool,
    /// Opening a program or script asks whether to run it or open it in
    /// its application (Dolphin's "Always ask"); off, it only ever opens.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ask_to_run_programs: bool,
    /// The progress window shows "More details": the speed graph, the
    /// name, the time and the items remaining. Windows keeps it as it
    /// was last left, across sessions; stored only when on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub progress_details: bool,
    /// Replace (a copy, move, paste, drag or Recycle Bin restore onto a
    /// taken name) moves the file it replaces to the Recycle Bin first,
    /// so Undo and a cancelled copy can bring it back. On by default, the
    /// owner's choice; off, the incoming file overwrites the old one, as
    /// in Windows 11, and the old file is gone. Stored as
    /// `recycleReplacedFiles`, only when off.
    #[serde(skip_serializing_if = "is_true")]
    pub recycle_replaced_files: bool,
    /// Explicitly enabled installed service actions, keyed by definition digest.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enabled_service_actions: Vec<String>,
    /// Text uses the desktop's interface font and its size instead of the
    /// Windows font stack. Stored only when on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub desktop_font: bool,
    /// The navigation pane is hidden (Dolphin's Places panel closed,
    /// Explorer's View > Show > Navigation pane off).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hide_sidebar: bool,
    /// The navigation pane's expand arrows (beside This PC and Network,
    /// and in the folder tree) show only while the pointer is over the
    /// pane or keyboard focus is in it, as in Windows Explorer. Off by
    /// default, so they always show; stored only when on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hide_expand_arrows: bool,
    /// The navigation pane adds the app's own rows to Windows 11's: a
    /// capacity bar under each drive (SIDE-018), Recent files, Recent
    /// locations and the Recycle Bin (SIDE-025, SIDE-026). On by default,
    /// as the pane was before; stored only when off, which gives Windows
    /// 11's pane (SIDE-034).
    #[serde(skip_serializing_if = "is_true")]
    pub more_navigation_pane_items: bool,
    /// A tab's menu is the app's own, with Move tab to new window, Move
    /// tab to window… and Open windows… (TAB-012). On by default; stored
    /// only when off, which gives Windows 11's tab menu (TAB-060).
    #[serde(skip_serializing_if = "is_true")]
    pub more_tab_menu_items: bool,
    /// The sidebar's icon size in pixels (16, 22, 32 or 48), or 0 for the
    /// automatic size (Dolphin's Places panel Icon Size). Stored only when
    /// chosen.
    #[serde(skip_serializing_if = "is_automatic_icon_size")]
    pub sidebar_icon_size: u32,
    /// The sidebar sections the user hid (Dolphin's "Hide Section"), by
    /// the keys the app gives them. Stored only when one is hidden.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hidden_sidebar_sections: Vec<String>,
    /// The sidebar places the user hid one by one (Dolphin's "Hide"), by
    /// location: drives, network locations, Recent files, the Recycle
    /// Bin. Hidden standard folders are `hiddenQuick`. Stored only when
    /// one is hidden.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hidden_sidebar_places: Vec<String>,
    /// Tabs opened from a folder go at the end of the strip instead of
    /// after the current tab (Dolphin's `OpenNewTabAfterLastTab`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub open_tabs_at_end: bool,
    /// Home shows Quick access and the Recent and Favorites lists, as
    /// Windows 11 File Explorer's Home does, instead of the home folder's
    /// contents (HOME-012). Off by default; stored only when on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub home_quick_access: bool,
    /// The files added to Favorites, by location, in the order they were
    /// added (HOME-014). Stored only when there is one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub favorites: Vec<String>,
    /// The sections of Home the user folded, by the keys the app gives
    /// them, so Home opens as it was left (HOME-016). Stored only when one
    /// is folded.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub home_folded: Vec<String>,
    /// A start without locations reopens the tabs of the last window
    /// closed (Dolphin's `RememberOpenedTabs`, Explorer's "Restore
    /// previous folder windows at logon"); off, as in Explorer.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub restore_session: bool,
    /// Prefer Vulkan instead of Cairo when GTK starts.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub use_vulkan: bool,
    /// Keep the desktop process ready for the next window.
    #[serde(skip_serializing_if = "is_true")]
    pub stay_ready: bool,
    /// Silently mount available local and external drives in the background on startup.
    #[serde(skip_serializing_if = "is_true")]
    pub auto_mount_drives: bool,
    /// Read one batch of the pointed folder ahead of navigation.
    #[serde(skip_serializing_if = "is_true")]
    pub preload_folders: bool,
    /// Where new windows open, as a canonical location or a landing page
    /// such as This PC. An explicit Home choice is stored as an empty string.
    #[serde(serialize_with = "serialize_startup_folder")]
    pub startup_folder: Option<String>,
    /// New windows open split in two panes (Dolphin's `SplitView`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub begin_in_split_view: bool,
    /// Tab in a folder view moves to the other pane of a split tab
    /// (Dolphin's `SwitchBetweenSplitViewsWithTabKey`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tab_switches_split_panes: bool,
    /// The folder tree's options (SIDE-028); saved only once changed.
    #[serde(skip_serializing_if = "FolderTreeOptions::is_default")]
    pub folder_tree: FolderTreeOptions,
    /// Date columns show absolute dates, as Windows Explorer does, instead
    /// of "Today at 3:00 PM" (Dolphin's `UseShortRelativeDates`, inverted).
    /// On by default; stored only when off, so a file that stored the
    /// choice of absolute dates keeps it.
    #[serde(skip_serializing_if = "is_true")]
    pub absolute_dates: bool,
    /// Each folder remembers its own display style: Windows' "Remember
    /// each folder's view settings" (Dolphin's `GlobalViewProps`,
    /// inverted). On by default, as in Windows 11; stored only when off.
    /// Before, it was off by default and stored only when on, so a file
    /// without it gets the new default.
    #[serde(skip_serializing_if = "is_true")]
    pub per_folder_views: bool,
    /// Each item has a check box that adds it to the selection or takes
    /// it out (Windows' item check boxes). Off by default, so a selected
    /// item is only highlighted; stored only when on. Before, it was on by
    /// default and stored only when off, so a file without it gets the new
    /// default.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub selection_marker: bool,
    /// The item check boxes show only while Ctrl is held, as a selection
    /// aid for Ctrl+click, rather than on every hovered item. On by
    /// default. Stored as `itemChecksOnCtrl`, only when off.
    #[serde(rename = "itemChecksOnCtrl", skip_serializing_if = "is_true")]
    pub item_checks_on_ctrl: bool,
    /// Folders in the details view expand in place (Dolphin's
    /// `ExpandableFolders`). Off by default, as Windows Explorer's details
    /// view has no such arrows; stored only when on, so a file that stored
    /// the choice to turn them off keeps it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub expandable_folders: bool,
    /// Windows 11's Compact view: the file list's and the navigation
    /// pane's rows stand closer, so more items fit. Off by default, as in
    /// Windows. Stored as `compactView`, only when on.
    #[serde(rename = "compactView", skip_serializing_if = "std::ops::Not::not")]
    pub compact_density: bool,
    /// Names show the extension of a known file type (View > Show > File
    /// name extensions). Off by default, as in Windows, where "Hide
    /// extensions for known file types" is on. Stored as `showExtensions`,
    /// only when on.
    #[serde(rename = "showExtensions", skip_serializing_if = "std::ops::Not::not")]
    pub show_extensions: bool,
    /// The pane at the right shows the selection's preview alone (View >
    /// Preview pane) rather than its details. Off by default. Stored as
    /// `previewPane`, only when on; the pane is open while this or
    /// `show_details_pane` is.
    #[serde(rename = "previewPane", skip_serializing_if = "std::ops::Not::not")]
    pub preview_pane: bool,
    /// A folder opened from the file list opens in a window of its own
    /// (Folder Options' "Open each folder in its own window"). Off by
    /// default, as in Windows. Stored only when on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub open_folders_in_own_window: bool,
    /// Items show no infotip on hover (Folder Options' "Show pop-up
    /// description for folder and desktop items" off). Stored only when
    /// on, as are the next four.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hide_infotips: bool,
    /// The status bar is hidden (Folder Options' "Show status bar" off).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hide_status_bar: bool,
    /// The Preview pane shows the item's icon rather than its contents
    /// (Folder Options' "Show preview handlers in preview pane" off).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hide_preview_handlers: bool,
    /// Text typed in the file list goes to the search box rather than
    /// selecting the item it names (Folder Options' "When typing into
    /// list view").
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub type_into_search_box: bool,
    /// Searches start with "Names and contents" rather than "File names"
    /// (Folder Options' "Always search file names and contents").
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub search_contents: bool,
    /// A search shows the search filter bar above the results, as before,
    /// in place of Windows 11's Search options and Close search in the
    /// command bar (Settings > Search > "Show the search filter bar").
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub show_search_filter_bar: bool,
    /// Paste in a folder writes a picture on the clipboard, such as a
    /// screenshot, as a new image file (CLIP-015). On by default; stored
    /// only when off, which leaves Paste unavailable for a picture, as in
    /// Windows 11 File Explorer.
    #[serde(skip_serializing_if = "is_true")]
    pub paste_pictures_as_files: bool,
    /// Copy and Cut also put the items' paths on the clipboard as plain
    /// text (CLIP-004). On by default; stored only when off, which copies
    /// only the files, as Windows 11 File Explorer does, leaving paths to
    /// Copy as path.
    #[serde(skip_serializing_if = "is_true")]
    pub copy_paths_as_text: bool,
    /// The display style of every folder without its own, once the user
    /// changed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_defaults: Option<ViewProperties>,
    /// The folders that keep their own display style, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub folder_views: Vec<FolderView>,
    /// The Group by the user chose in Downloads while folders share one
    /// style. Downloads is grouped by date modified until then, as in
    /// Windows Explorer. Stored only once chosen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloads_group_by: Option<GroupBy>,
    /// Look for a newer release once a day when the app starts (UPD-001).
    /// On by default; stored only when off.
    #[serde(skip_serializing_if = "is_true")]
    pub update_checks: bool,
    /// Ask the app to install updates automatically.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub install_updates_automatically: bool,
    /// Show the command bar's Update button while a release waits
    /// (UPD-001). On by default, as the owner chose; stored only when off.
    #[serde(skip_serializing_if = "is_true")]
    pub show_update_button: bool,
    /// When the app last looked for a release by itself, in seconds since
    /// the Unix epoch. Stored once it has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_checked_at: Option<u64>,
    /// The release whose notice was dismissed with Later; its notice does
    /// not pop up again. Stored once one was dismissed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_notice_dismissed: Option<String>,
}

/// The longest release version a dismissed update notice may name.
const MAX_RELEASE_VERSION: usize = 32;

/// Whether `version` looks like a release version, digits and dots.
fn is_release_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= MAX_RELEASE_VERSION
        && version.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// The most sidebar sections that may be hidden, and the longest key.
const MAX_HIDDEN_SECTIONS: usize = 16;
const MAX_SECTION_KEY: usize = 32;

/// The most sidebar places that may be hidden one by one, and the longest
/// location.
const MAX_HIDDEN_PLACES: usize = 64;
/// The most files Favorites keeps.
const MAX_FAVORITES: usize = 500;
const MAX_PLACE_LOCATION: usize = 4096;

/// The sidebar icon sizes the user may choose, in pixels; 0 is automatic.
pub const SIDEBAR_ICON_SIZES: [u32; 5] = [0, 16, 22, 32, 48];

/// True for the automatic sidebar icon size, which is not stored.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes the field by reference"
)]
fn is_automatic_icon_size(size: &u32) -> bool {
    *size == 0
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            appearance_options: super::AppearanceOptions::default(),
            theme: Theme::default(),
            view: View::default(),
            show_details_pane: false,
            show_hidden: false,
            auto_index: true,
            search_options: super::SearchOptions::default(),
            context_menu: ContextMenu::default(),
            strip_position: StripPosition::Pointer,
            shift_f10_classic: false,
            classic_menu_chosen: false,
            item_counts_chosen: false,
            network_interval: DEFAULT_NETWORK_INTERVAL,
            text_size: DEFAULT_TEXT_SIZE,
            animate_view_zoom: true,
            animate_window_resize: false,
            view_zoom_ms: 100,
            sidebar_width: None,
            column_widths: None,
            window_size: None,
            dialog_size: None,
            show_full_path: false,
            editable_location: false,
            external_folders_in_new_window: false,
            browse_archives: true,
            zip_opening: ZipOpening::Folder,
            details_pane_options: DetailsPaneOptions::default(),
            view_options: ViewOptions::default(),
            full_path_in_title: false,
            confirm_trash: false,
            confirm_delete: true,
            confirm_empty_trash: true,
            confirm_close_tabs: false,
            ask_to_run_programs: false,
            progress_details: false,
            recycle_replaced_files: true,
            enabled_service_actions: Vec::new(),
            desktop_font: false,
            hide_sidebar: false,
            hide_expand_arrows: false,
            more_navigation_pane_items: true,
            more_tab_menu_items: true,
            sidebar_icon_size: 0,
            hidden_sidebar_sections: Vec::new(),
            hidden_sidebar_places: Vec::new(),
            open_tabs_at_end: false,
            home_quick_access: false,
            favorites: Vec::new(),
            home_folded: Vec::new(),
            restore_session: false,
            use_vulkan: false,
            stay_ready: true,
            auto_mount_drives: true,
            preload_folders: true,
            startup_folder: Some(location::PC_URI.to_owned()),
            begin_in_split_view: false,
            tab_switches_split_panes: false,
            folder_tree: FolderTreeOptions::default(),
            absolute_dates: true,
            per_folder_views: true,
            selection_marker: false,
            item_checks_on_ctrl: true,
            expandable_folders: false,
            compact_density: false,
            show_extensions: false,
            preview_pane: false,
            open_folders_in_own_window: false,
            hide_infotips: false,
            hide_status_bar: false,
            hide_preview_handlers: false,
            type_into_search_box: false,
            show_search_filter_bar: false,
            search_contents: false,
            paste_pictures_as_files: true,
            copy_paths_as_text: true,
            view_defaults: None,
            folder_views: Vec::new(),
            downloads_group_by: None,
            update_checks: true,
            install_updates_automatically: false,
            show_update_button: true,
            update_checked_at: None,
            update_notice_dismissed: None,
        }
    }
}

impl Preferences {
    fn apply_service_actions(&mut self, keys: Option<&Vec<String>>) {
        if let Some(keys) = keys.filter(|keys| {
            keys.len() <= 256
                && keys
                    .iter()
                    .all(|key| key.len() <= 4096 && !key.chars().any(char::is_control))
        }) {
            self.enabled_service_actions.clone_from(keys);
        }
    }

    /// The appearance of folder listings, their zoom, and the Preview pane.
    fn apply_names_and_panes(&mut self, update: &PreferencesUpdate) {
        replace_if_some(&mut self.compact_density, update.compact_density);
        replace_if_some(&mut self.show_extensions, update.show_extensions);
        replace_if_some(&mut self.preview_pane, update.preview_pane);
        replace_if_some(
            &mut self.text_size,
            update.text_size.filter(|size| TEXT_SIZES.contains(size)),
        );
        replace_if_some(&mut self.animate_view_zoom, update.animate_view_zoom);
        replace_if_some(&mut self.animate_window_resize, update.animate_window_resize);
        replace_if_some(
            &mut self.view_zoom_ms,
            update.view_zoom_ms.filter(|ms| (1..=500).contains(ms)),
        );
    }

    /// Folder Options' choices that only it sets: how folders open, the
    /// infotips, the status bar, the Preview pane's contents, typing in the
    /// file list and what searches look at.
    fn apply_folder_options(&mut self, update: &PreferencesUpdate) {
        replace_if_some(
            &mut self.open_folders_in_own_window,
            update.open_folders_in_own_window,
        );
        replace_if_some(&mut self.hide_infotips, update.hide_infotips);
        replace_if_some(&mut self.hide_status_bar, update.hide_status_bar);
        replace_if_some(&mut self.hide_preview_handlers, update.hide_preview_handlers);
        replace_if_some(&mut self.type_into_search_box, update.type_into_search_box);
        replace_if_some(&mut self.search_contents, update.search_contents);
        replace_if_some(&mut self.show_search_filter_bar, update.show_search_filter_bar);
    }

    /// The clipboard's extras beyond Windows, which can be turned off: a
    /// picture pasted as a file (CLIP-015) and the paths copied as text
    /// (CLIP-004).
    fn apply_clipboard_options(&mut self, update: &PreferencesUpdate) {
        replace_if_some(&mut self.paste_pictures_as_files, update.paste_pictures_as_files);
        replace_if_some(&mut self.copy_paths_as_text, update.copy_paths_as_text);
    }

    fn apply_confirmations(&mut self, update: &PreferencesUpdate) {
        replace_if_some(&mut self.confirm_trash, update.confirm_trash);
        replace_if_some(&mut self.confirm_delete, update.confirm_delete);
        replace_if_some(&mut self.confirm_empty_trash, update.confirm_empty_trash);
        replace_if_some(&mut self.recycle_replaced_files, update.recycle_replaced_files);
        replace_if_some(&mut self.confirm_close_tabs, update.confirm_close_tabs);
        replace_if_some(&mut self.ask_to_run_programs, update.ask_to_run_programs);
    }

    /// The sidebar sections and places hidden: up to 16 short ASCII keys
    /// and up to 64 locations, else ignored.
    fn apply_hidden_sidebar_items(&mut self, update: &PreferencesUpdate) {
        let sections = update.hidden_sidebar_sections.as_ref().filter(|sections| {
            sections.len() <= MAX_HIDDEN_SECTIONS
                && sections.iter().all(|key| {
                    !key.is_empty()
                        && key.len() <= MAX_SECTION_KEY
                        && key.chars().all(|c| c.is_ascii_alphanumeric())
                })
        });
        if let Some(sections) = sections {
            self.hidden_sidebar_sections.clone_from(sections);
        }
        let places = update.hidden_sidebar_places.as_ref().filter(|places| {
            places.len() <= MAX_HIDDEN_PLACES
                && places.iter().all(|uri| {
                    !uri.is_empty() && uri.len() <= MAX_PLACE_LOCATION && !uri.contains(char::is_control)
                })
        });
        if let Some(places) = places {
            self.hidden_sidebar_places.clone_from(places);
        }
        if let Some(favorites) = &update.favorites {
            self.favorites = canonical_favorites(favorites);
        }
        let folded = update.home_folded.as_ref().filter(|keys| {
            keys.len() <= MAX_HIDDEN_SECTIONS
                && keys.iter().all(|key| {
                    !key.is_empty()
                        && key.len() <= MAX_SECTION_KEY
                        && key.chars().all(|c| c.is_ascii_alphanumeric())
                })
        });
        if let Some(folded) = folded {
            self.home_folded.clone_from(folded);
        }
    }

    /// Whether `uri` is among the Favorites, compared by its canonical
    /// form ([`favorite_key`]), as it may come from GIO (HOME-014).
    pub fn is_favorite(&self, uri: &str) -> bool {
        favorite_key(uri).is_some_and(|key| self.favorites.contains(&key))
    }

    /// The daily update check: whether it runs, when it last did, whether
    /// the command bar shows Update, and the
    /// release whose notice was dismissed (UPD-001).
    fn apply_update_checks(&mut self, update: &PreferencesUpdate) {
        replace_if_some(&mut self.update_checks, update.update_checks);
        replace_if_some(
            &mut self.install_updates_automatically,
            update.install_updates_automatically,
        );
        replace_if_some(&mut self.show_update_button, update.show_update_button);
        if let Some(checked_at) = update.update_checked_at {
            self.update_checked_at = Some(checked_at);
        }
        if let Some(version) = update
            .update_notice_dismissed
            .as_deref()
            .filter(|version| is_release_version(version))
        {
            self.update_notice_dismissed = Some(version.to_owned());
        }
    }

    fn apply_index_preferences(&mut self, update: &PreferencesUpdate) {
        replace_if_some(&mut self.auto_index, update.auto_index);
        if let Some(options) = &update.search_options {
            self.search_options = options.clone().bounded();
        }
        let interval = update
            .network_interval
            .filter(|interval| NETWORK_INTERVALS.contains(interval));
        replace_if_some(&mut self.network_interval, interval);
    }

    /// Applies every valid value in `update` and silently ignores the rest,
    /// exactly like `update_preferences` in the Python app. A present
    /// `column_widths` replaces all saved column widths.
    pub fn apply(&mut self, update: &PreferencesUpdate) {
        let sidebar_width = update
            .sidebar_width
            .and_then(|width| bounded_width(width, SIDEBAR_WIDTHS));
        let column_widths = update.column_widths.as_deref().map(ColumnWidths::from_values);

        if let Some(appearance) = &update.appearance_options {
            self.appearance_options = appearance.clone().bounded();
        }
        if let Some(change) = &update.appearance_change {
            let mut appearance = std::mem::take(&mut self.appearance_options);
            change.apply(&mut appearance);
            self.appearance_options = appearance.bounded();
        }
        replace_if_some(&mut self.theme, update.theme);
        replace_if_some(&mut self.view, update.view);
        replace_if_some(&mut self.show_details_pane, update.show_details_pane);
        replace_if_some(&mut self.show_hidden, update.show_hidden);
        self.apply_index_preferences(update);
        replace_if_some(&mut self.context_menu, update.context_menu);
        if let Some(menu) = update.context_menu {
            self.classic_menu_chosen = menu == ContextMenu::Win10;
        }
        replace_if_some(&mut self.show_full_path, update.show_full_path);
        replace_if_some(&mut self.editable_location, update.editable_location);
        replace_if_some(
            &mut self.external_folders_in_new_window,
            update.external_folders_in_new_window,
        );
        replace_if_some(&mut self.full_path_in_title, update.full_path_in_title);
        self.apply_confirmations(update);
        self.apply_service_actions(update.enabled_service_actions.as_ref());
        replace_if_some(&mut self.desktop_font, update.desktop_font);
        replace_if_some(&mut self.shift_f10_classic, update.shift_f10_classic);
        replace_if_some(&mut self.progress_details, update.progress_details);
        replace_if_some(&mut self.hide_sidebar, update.hide_sidebar);
        replace_if_some(&mut self.hide_expand_arrows, update.hide_expand_arrows);
        replace_if_some(
            &mut self.more_navigation_pane_items,
            update.more_navigation_pane_items,
        );
        replace_if_some(&mut self.more_tab_menu_items, update.more_tab_menu_items);
        let icon_size = update
            .sidebar_icon_size
            .filter(|size| SIDEBAR_ICON_SIZES.contains(size));
        replace_if_some(&mut self.sidebar_icon_size, icon_size);
        self.apply_hidden_sidebar_items(update);
        if let Some(width) = sidebar_width {
            self.sidebar_width = Some(width);
        }
        if let Some(widths) = column_widths {
            self.column_widths = Some(widths);
        }
        if let Some(size) = update.window_size.filter(|size| size.is_valid()) {
            self.window_size = Some(size);
        }
        if let Some(size) = update.dialog_size.filter(|size| size.is_valid()) {
            self.dialog_size = Some(WindowSize {
                maximized: false,
                ..size
            });
        }
        replace_if_some(&mut self.browse_archives, update.browse_archives);
        replace_if_some(&mut self.zip_opening, update.zip_opening);
        replace_if_some(&mut self.strip_position, update.strip_position);
        if let Some(options) = &update.details_pane_options {
            self.details_pane_options = options.clone();
        }
        let columns_changed = self.apply_view_options(update);
        replace_if_some(&mut self.open_tabs_at_end, update.open_tabs_at_end);
        replace_if_some(&mut self.home_quick_access, update.home_quick_access);
        replace_if_some(&mut self.restore_session, update.restore_session);
        replace_if_some(&mut self.use_vulkan, update.use_vulkan);
        replace_if_some(&mut self.stay_ready, update.stay_ready);
        replace_if_some(&mut self.auto_mount_drives, update.auto_mount_drives);
        replace_if_some(&mut self.preload_folders, update.preload_folders);
        replace_if_some(&mut self.begin_in_split_view, update.begin_in_split_view);
        replace_if_some(
            &mut self.tab_switches_split_panes,
            update.tab_switches_split_panes,
        );
        if let Some(folder) = &update.startup_folder {
            if folder.is_empty() {
                self.startup_folder = None;
            } else if let Ok(uri) = location::normalise_navigation(folder, None, &glib::home_dir()) {
                self.startup_folder = Some(location::without_user(&uri));
            }
        }
        replace_if_some(&mut self.folder_tree, update.folder_tree);
        replace_if_some(&mut self.absolute_dates, update.absolute_dates);
        replace_if_some(&mut self.per_folder_views, update.per_folder_views);
        replace_if_some(&mut self.selection_marker, update.selection_marker);
        replace_if_some(&mut self.item_checks_on_ctrl, update.item_checks_on_ctrl);
        replace_if_some(&mut self.expandable_folders, update.expandable_folders);
        self.apply_names_and_panes(update);
        self.apply_folder_options(update);
        self.apply_clipboard_options(update);
        if let Some(defaults) = &update.view_defaults {
            self.view_defaults = Some(defaults.clone());
        }
        if let Some(folder_views) = &update.folder_views {
            self.folder_views.clone_from(folder_views);
        }
        self.downloads_group_by = update.downloads_group_by.or(self.downloads_group_by);
        self.apply_update_checks(update);
        self.sync_style_defaults(update, columns_changed);
    }

    /// Takes the view options of `update`; true when their details columns
    /// changed. Only such a change reaches the shared style: a thumbnail
    /// toggle sends the whole view options too.
    fn apply_view_options(&mut self, update: &PreferencesUpdate) -> bool {
        let Some(options) = &update.view_options else {
            return false;
        };
        let columns_changed = options.details_columns != self.view_options.details_columns;
        self.view_options = options.clone();
        self.item_counts_chosen = options.count_folder_items;
        columns_changed
    }

    /// Global Settings changes also update the shared display style: the
    /// column widths, and the details columns when `columns_changed`.
    fn sync_style_defaults(&mut self, update: &PreferencesUpdate, columns_changed: bool) {
        let Some(defaults) = self.view_defaults.as_mut() else {
            return;
        };
        if update.column_widths.is_some() {
            defaults.column_widths.clone_from(&self.column_widths);
        }
        if columns_changed {
            defaults.details_columns = Some(self.view_options.details_columns.clone());
        }
    }

    /// The display style `uri` is shown in, where `downloads` is the
    /// Downloads folder: as [`Self::view_for`], except that Downloads is
    /// grouped by date modified, as in Windows Explorer, until the user
    /// chooses another Group by there (VIEW-022). That choice is kept in
    /// Downloads' own style when each folder keeps one, else apart from
    /// the shared style.
    pub fn view_in(&self, uri: &str, downloads: Option<&str>) -> ViewProperties {
        let mut style = self.view_for(uri);
        let in_downloads = downloads.is_some_and(|downloads| location::same_location(downloads, uri));
        let own_style = self.per_folder_views
            && super::view_properties::saved_style_for(&self.folder_views, uri).is_some();
        if in_downloads && !own_style {
            style.set_grouping(self.downloads_group_by.unwrap_or(GroupBy::Modified));
        }
        style
    }

    /// The display style `uri` is shown in: its own when each folder
    /// keeps one, else the shared style (VIEW-020).
    pub fn view_for(&self, uri: &str) -> ViewProperties {
        // Before a style was saved, the Python app's view.
        let defaults = self.view_defaults.clone().unwrap_or_else(|| ViewProperties {
            mode: match self.view {
                View::Details => "details",
                View::Grid => "icons",
            }
            .to_owned(),
            ..ViewProperties::default()
        });
        let mut style = if self.per_folder_views {
            super::view_properties::style_for(&self.folder_views, &defaults, uri)
        } else {
            defaults
        };
        style
            .details_columns
            .get_or_insert_with(|| self.view_options.details_columns.clone());
        if style.column_widths.is_none() {
            style.column_widths.clone_from(&self.column_widths);
        }
        style
    }
}

/// A partial preferences change; `None` leaves a preference unchanged and
/// out-of-range numbers are ignored when applied.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PreferencesUpdate {
    /// Replaces the appearance overrides.
    pub appearance_options: Option<super::AppearanceOptions>,
    /// Changes one part of the latest saved appearance.
    pub appearance_change: Option<super::AppearanceChange>,
    /// New theme.
    pub theme: Option<Theme>,
    /// New view.
    pub view: Option<View>,
    /// Show or hide the details pane.
    pub show_details_pane: Option<bool>,
    /// Show or hide hidden files.
    pub show_hidden: Option<bool>,
    /// Enable or disable background indexing.
    pub auto_index: Option<bool>,
    /// Replace the native index rules and disk discovery preference.
    pub search_options: Option<super::SearchOptions>,
    /// New text size in percent.
    pub text_size: Option<u32>,
    /// Enable or disable the folder view's zoom animation.
    pub animate_view_zoom: Option<bool>,
    /// Enable or disable animation when the window resizes.
    pub animate_window_resize: Option<bool>,
    /// New folder animation duration in milliseconds (1–500).
    pub view_zoom_ms: Option<u32>,
    /// New sidebar width in pixels; rounded when saved.
    pub sidebar_width: Option<f64>,
    /// Replaces all column widths; an empty list resets them.
    pub column_widths: Option<Vec<ColumnWidth>>,
    /// New context menu style.
    pub context_menu: Option<ContextMenu>,
    /// Where the compact menu's strip sits.
    pub strip_position: Option<StripPosition>,
    /// Whether Shift+F10 opens the classic menu.
    pub shift_f10_classic: Option<bool>,
    /// New network refresh interval in seconds.
    pub network_interval: Option<u32>,
    /// The size new windows open at.
    pub window_size: Option<WindowSize>,
    /// The size Open and Save dialogs open at.
    pub dialog_size: Option<WindowSize>,
    /// Show the full path in the address bar, or start at the closest place.
    pub show_full_path: Option<bool>,
    /// Open new windows with an editable address.
    pub editable_location: Option<bool>,
    /// Open folders from other apps in a new window, or in a new tab.
    pub external_folders_in_new_window: Option<bool>,
    /// Open archives as folders, or in their default application.
    pub browse_archives: Option<bool>,
    /// Open ZIPs in the tab or in their own window.
    pub zip_opening: Option<ZipOpening>,
    /// Replaces the details pane's options.
    pub details_pane_options: Option<DetailsPaneOptions>,
    /// Replaces the folder views' options.
    pub view_options: Option<ViewOptions>,
    /// Show the folder's full path in the window title.
    pub full_path_in_title: Option<bool>,
    /// Ask before moving items to the Trash.
    pub confirm_trash: Option<bool>,
    /// Ask before deleting items permanently.
    pub confirm_delete: Option<bool>,
    /// Ask before emptying the Recycle Bin.
    pub confirm_empty_trash: Option<bool>,
    /// See [`Preferences::recycle_replaced_files`].
    pub recycle_replaced_files: Option<bool>,
    /// Ask before closing a window with several tabs.
    pub confirm_close_tabs: Option<bool>,
    /// Ask whether to run a program or script that is opened.
    pub ask_to_run_programs: Option<bool>,
    /// Show the progress window's details.
    pub progress_details: Option<bool>,
    /// Replaces the allowlist of installed service actions.
    pub enabled_service_actions: Option<Vec<String>>,
    /// Use the desktop's font, or the Windows font stack.
    pub desktop_font: Option<bool>,
    /// Hide or show the navigation pane.
    pub hide_sidebar: Option<bool>,
    /// Hide the navigation pane's expand arrows until it is pointed at, or
    /// always show them.
    pub hide_expand_arrows: Option<bool>,
    /// Keep the app's own rows in the navigation pane, or show Windows'.
    pub more_navigation_pane_items: Option<bool>,
    /// Keep the app's own tab menu, or show Windows'.
    pub more_tab_menu_items: Option<bool>,
    /// New sidebar icon size; one of [`SIDEBAR_ICON_SIZES`] or ignored.
    pub sidebar_icon_size: Option<u32>,
    /// Replaces the hidden sidebar sections; up to 16 short ASCII keys,
    /// else ignored.
    pub hidden_sidebar_sections: Option<Vec<String>>,
    /// Replaces the sidebar places hidden one by one; up to 64 locations,
    /// else ignored.
    pub hidden_sidebar_places: Option<Vec<String>>,
    /// Open tabs from a folder at the end, or after the current tab.
    pub open_tabs_at_end: Option<bool>,
    /// Open Quick access on Home.
    pub home_quick_access: Option<bool>,
    /// Replaces the Favorites; up to 500 locations, else ignored.
    pub favorites: Option<Vec<String>>,
    /// Replaces Home's folded sections; up to 16 short ASCII keys, else
    /// ignored.
    pub home_folded: Option<Vec<String>>,
    /// Reopen the last window's tabs on a start without locations.
    pub restore_session: Option<bool>,
    /// See [`Preferences::use_vulkan`].
    pub use_vulkan: Option<bool>,
    /// See [`Preferences::stay_ready`].
    pub stay_ready: Option<bool>,
    /// See [`Preferences::auto_mount_drives`].
    pub auto_mount_drives: Option<bool>,
    /// See [`Preferences::preload_folders`].
    pub preload_folders: Option<bool>,
    /// Where new windows open; empty for Home. A location the location
    /// rules refuse is ignored.
    pub startup_folder: Option<String>,
    /// Open new windows split.
    pub begin_in_split_view: Option<bool>,
    /// Let Tab move between the panes of a split tab.
    pub tab_switches_split_panes: Option<bool>,
    /// Replaces the folder tree's options.
    pub folder_tree: Option<FolderTreeOptions>,
    /// Show absolute dates instead of relative ones.
    pub absolute_dates: Option<bool>,
    /// Remember a display style for each folder.
    pub per_folder_views: Option<bool>,
    /// Show the hover selection marker.
    pub selection_marker: Option<bool>,
    /// Show the item check boxes only while Ctrl is held.
    pub item_checks_on_ctrl: Option<bool>,
    /// Let folders expand in place in the details view.
    pub expandable_folders: Option<bool>,
    /// Turn Compact view on or off.
    pub compact_density: Option<bool>,
    /// See [`Preferences::show_extensions`].
    pub show_extensions: Option<bool>,
    /// See [`Preferences::preview_pane`].
    pub preview_pane: Option<bool>,
    /// See [`Preferences::open_folders_in_own_window`].
    pub open_folders_in_own_window: Option<bool>,
    /// See [`Preferences::hide_infotips`].
    pub hide_infotips: Option<bool>,
    /// See [`Preferences::hide_status_bar`].
    pub hide_status_bar: Option<bool>,
    /// See [`Preferences::hide_preview_handlers`].
    pub hide_preview_handlers: Option<bool>,
    /// See [`Preferences::type_into_search_box`].
    pub type_into_search_box: Option<bool>,
    /// See [`Preferences::search_contents`].
    pub search_contents: Option<bool>,
    /// See [`Preferences::show_search_filter_bar`].
    pub show_search_filter_bar: Option<bool>,
    /// See [`Preferences::paste_pictures_as_files`].
    pub paste_pictures_as_files: Option<bool>,
    /// See [`Preferences::copy_paths_as_text`].
    pub copy_paths_as_text: Option<bool>,
    /// Replaces the shared display style.
    pub view_defaults: Option<ViewProperties>,
    /// Replaces the folders' own styles; read from the file only, as
    /// windows change one folder at a time with
    /// [`Settings::remember_view`](super::Settings::remember_view).
    pub folder_views: Option<Vec<FolderView>>,
    /// The Group by chosen in Downloads while folders share one style.
    pub downloads_group_by: Option<GroupBy>,
    /// Look for a newer release once a day when the app starts.
    pub update_checks: Option<bool>,
    /// Install updates automatically.
    pub install_updates_automatically: Option<bool>,
    /// Show the command bar's Update button while a release waits.
    pub show_update_button: Option<bool>,
    /// When the app last looked for a release by itself.
    pub update_checked_at: Option<u64>,
    /// The release whose update notice was dismissed; a value that is not
    /// a release version is ignored.
    pub update_notice_dismissed: Option<String>,
}

#[allow(
    clippy::ref_option,
    reason = "Serde passes a field reference to its serializer"
)]
fn serialize_startup_folder<S>(folder: &Option<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(folder.as_deref().unwrap_or_default())
}

impl PreferencesUpdate {
    /// Reads a preferences object from untrusted JSON (the file, or a
    /// request from another window). Values of the wrong JSON type and
    /// unknown choices are dropped here; numeric ranges are checked in
    /// [`Preferences::apply`].
    ///
    /// # Errors
    ///
    /// [`SettingsError::Invalid`] if `value` is not an object.
    pub fn from_json(value: &Value) -> Result<Self, SettingsError> {
        let Some(values) = value.as_object() else {
            return Err(SettingsError::invalid(crate::i18n::gettext(
                "Preferences must be an object.",
            )));
        };
        let text = |key: &str| values.get(key).and_then(Value::as_str);
        let flag = |key: &str| values.get(key).and_then(Value::as_bool);
        Ok(Self {
            appearance_change: None,
            appearance_options: values
                .get("appearanceOptions")
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
            theme: text("theme").and_then(Theme::from_key),
            view: text("view").and_then(View::from_key),
            show_details_pane: flag("details"),
            show_hidden: flag("showHidden"),
            auto_index: flag("autoIndex"),
            search_options: values
                .get("searchOptions")
                .and_then(super::SearchOptions::from_value),
            text_size: values.get("textSize").and_then(read_text_size),
            animate_view_zoom: flag("animateViewZoom"),
            animate_window_resize: flag("animateWindowResize"),
            view_zoom_ms: values
                .get("viewZoomMs")
                .and_then(Value::as_u64)
                .and_then(|ms| u32::try_from(ms).ok()),
            sidebar_width: values.get("sidebarWidth").and_then(Value::as_f64),
            column_widths: values.get("columnWidths").and_then(read_column_widths),
            context_menu: text("contextMenu").and_then(ContextMenu::from_key),
            strip_position: text("menuStripPosition").and_then(StripPosition::from_key),
            shift_f10_classic: flag("shiftF10Classic"),
            network_interval: values.get("networkInterval").and_then(read_network_interval),
            window_size: values.get("windowSize").and_then(WindowSize::from_json),
            dialog_size: values.get("dialogSize").and_then(WindowSize::from_json),
            show_full_path: flag("showFullPath"),
            editable_location: flag("editableLocation"),
            external_folders_in_new_window: flag("externalFoldersInNewWindow"),
            browse_archives: flag("browseArchives"),
            zip_opening: text("zipOpening").and_then(ZipOpening::from_key),
            details_pane_options: values
                .get("detailsPaneOptions")
                .and_then(DetailsPaneOptions::from_json),
            view_options: values.get("viewOptions").and_then(ViewOptions::from_json),
            full_path_in_title: flag("fullPathInTitle"),
            confirm_trash: flag("confirmTrash"),
            confirm_delete: flag("confirmDelete"),
            confirm_empty_trash: flag("confirmEmptyTrash"),
            recycle_replaced_files: flag("recycleReplacedFiles"),
            confirm_close_tabs: flag("confirmCloseTabs"),
            ask_to_run_programs: flag("askToRunPrograms"),
            progress_details: flag("progressDetails"),
            enabled_service_actions: values.get("enabledServiceActions").and_then(read_keys),
            desktop_font: flag("desktopFont"),
            hide_sidebar: flag("hideSidebar"),
            hide_expand_arrows: flag("hideExpandArrows"),
            more_navigation_pane_items: flag("moreNavigationPaneItems"),
            more_tab_menu_items: flag("moreTabMenuItems"),
            sidebar_icon_size: values
                .get("sidebarIconSize")
                .and_then(Value::as_u64)
                .and_then(|size| u32::try_from(size).ok()),
            hidden_sidebar_sections: values.get("hiddenSidebarSections").and_then(read_keys),
            hidden_sidebar_places: values.get("hiddenSidebarPlaces").and_then(read_keys),
            open_tabs_at_end: flag("openTabsAtEnd"),
            home_quick_access: flag("homeQuickAccess"),
            favorites: values.get("favorites").and_then(read_keys),
            home_folded: values.get("homeFolded").and_then(read_keys),
            restore_session: flag("restoreSession"),
            use_vulkan: flag("useVulkan"),
            stay_ready: flag("stayReady"),
            auto_mount_drives: flag("autoMountDrives"),
            preload_folders: flag("preloadFolders"),
            startup_folder: text("startupFolder").map(str::to_owned),
            begin_in_split_view: flag("beginInSplitView"),
            tab_switches_split_panes: flag("tabSwitchesSplitPanes"),
            folder_tree: values.get("folderTree").and_then(FolderTreeOptions::from_json),
            absolute_dates: flag("absoluteDates"),
            per_folder_views: flag("perFolderViews"),
            selection_marker: flag("selectionMarker"),
            item_checks_on_ctrl: flag("itemChecksOnCtrl"),
            expandable_folders: flag("expandableFolders"),
            compact_density: flag("compactView"),
            show_extensions: flag("showExtensions"),
            preview_pane: flag("previewPane"),
            open_folders_in_own_window: flag("openFoldersInOwnWindow"),
            hide_infotips: flag("hideInfotips"),
            hide_status_bar: flag("hideStatusBar"),
            hide_preview_handlers: flag("hidePreviewHandlers"),
            type_into_search_box: flag("typeIntoSearchBox"),
            show_search_filter_bar: flag("showSearchFilterBar"),
            search_contents: flag("searchContents"),
            paste_pictures_as_files: flag("pastePicturesAsFiles"),
            copy_paths_as_text: flag("copyPathsAsText"),
            view_defaults: values.get("viewDefaults").and_then(ViewProperties::from_json),
            folder_views: values.get("folderViews").and_then(read_folder_views),
            downloads_group_by: values
                .get("downloadsGroupBy")
                .and_then(Value::as_str)
                .and_then(GroupBy::from_key),
            update_checks: flag("updateChecks"),
            install_updates_automatically: flag("installUpdatesAutomatically"),
            show_update_button: flag("showUpdateButton"),
            update_checked_at: values.get("updateCheckedAt").and_then(Value::as_u64),
            update_notice_dismissed: text("updateNoticeDismissed").map(str::to_owned),
        })
    }
}

/// A list of strings, or `None` when `value` is not one.
fn read_keys(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|key| key.as_str().map(str::to_owned))
        .collect()
}

/// The favorites of `favorites` that name a location the app can open,
/// in their canonical form, each once, at most [`MAX_FAVORITES`]: a local
/// path, a share, a remote folder (without its user name) or a connected
/// device, never one with a password, of another scheme, a relative path
/// or a virtual place. The file may have been edited by
/// hand, and Home hands each favorite to GIO.
fn canonical_favorites(favorites: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for location in favorites.iter().filter_map(|uri| favorite_key(uri)) {
        if kept.contains(&location) {
            continue;
        }
        kept.push(location);
        if kept.len() == MAX_FAVORITES {
            break;
        }
    }
    kept
}

/// The form Favorites keeps `uri` in, and compares it by: an address with
/// its scheme (never a path read against the current folder), normalised,
/// a remote one without its user name, as settings.json holds none
/// (SAFE-010). `None` for what cannot be a favorite: empty, too long,
/// with control characters or a password, of a scheme the app does not
/// open, or a virtual place. The address GIO gives a file (with `(`, `!`
/// or a user name) has the same key as the favorite it adds (HOME-014).
pub fn favorite_key(uri: &str) -> Option<String> {
    if uri.is_empty() || uri.len() > MAX_PLACE_LOCATION || uri.contains(char::is_control) {
        return None;
    }
    crate::location::scheme(uri)?;
    let location = crate::location::normalise(uri)
        .map(|uri| crate::location::without_user(&uri))
        .ok()?;
    (!crate::location::is_virtual_location(&location)).then_some(location)
}

/// A text size given as a true integer. Python checks `type(size) is int`,
/// so 150.0 and "150" are ignored.
fn read_text_size(value: &Value) -> Option<u32> {
    let size = value.as_u64()?;
    u32::try_from(size).ok()
}

/// One of the offered network intervals. Python compares with
/// `in (30, 60, 300)`, so 60.0 matches as well.
#[expect(
    clippy::float_cmp,
    reason = "Python's `in` compares with ==, so only exact values match"
)]
fn read_network_interval(value: &Value) -> Option<u32> {
    let seconds = value.as_f64()?;
    NETWORK_INTERVALS
        .into_iter()
        .find(|&choice| f64::from(choice) == seconds)
}

/// The numeric widths of the known columns in a `columnWidths` object;
/// `None` if it is not an object. Out-of-range widths are dropped when
/// applied.
pub(super) fn read_column_widths(value: &Value) -> Option<Vec<ColumnWidth>> {
    let columns = value.as_object()?;
    let numeric_width = |column: Column| {
        let pixels = columns.get(column.as_str())?.as_f64()?;
        Some(ColumnWidth { column, pixels })
    };
    Some(Column::ALL.into_iter().filter_map(numeric_width).collect())
}

/// Rounds `value` half-to-even (Python's `round()`) if it lies in `range`.
/// The range is checked before rounding, so 139.6 is rejected for 140..=560.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value lies within a u32 range, so the cast is exact after rounding"
)]
fn bounded_width(value: f64, range: RangeInclusive<u32>) -> Option<u32> {
    let low = f64::from(*range.start());
    let high = f64::from(*range.end());
    let in_range = value >= low && value <= high;
    in_range.then(|| value.round_ties_even() as u32)
}

/// Whether `value` is true, for preferences saved only when turned off.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes the field by reference"
)]
fn is_true(value: &bool) -> bool {
    *value
}

/// Stores `value` in `slot` if there is one.
fn replace_if_some<T>(slot: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *slot = value;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Favorites from a damaged or hand-edited file keep only locations
    /// the app can open, in their canonical form, each once: a name with
    /// credentials, another URI scheme, a virtual place or a relative path
    /// is left out, and a remote one loses its user name, so nothing
    /// else is handed to GIO by Home (HOME-014).
    #[test]
    fn favorites_keep_only_canonical_locations() {
        let update = PreferencesUpdate::from_json(&json!({
            "favorites": [
                "file:///home/ana/Notes%201.txt",
                "file:///home/ana/./Notes 1.txt",
                "smb://NAS/Team/plan.odt",
                "smb://ana:secret@nas/Team/plan.odt",
                "sftp://ana@host/plan.txt",
                "http://example.com/x",
                "javascript:alert(1)",
                "trash:///old.txt",
                "relative/path.txt",
                ""
            ]
        }))
        .expect("an object");
        let mut preferences = Preferences::default();
        preferences.apply(&update);
        assert_eq!(
            preferences.favorites,
            [
                "file:///home/ana/Notes%201.txt",
                "smb://nas/Team/plan.odt",
                "sftp://host/plan.txt"
            ]
        );
    }

    /// Downloads is grouped by date modified until the user chooses
    /// another Group by there, kept apart from the shared style, or in its
    /// own style when each folder keeps one; other folders are unchanged.
    ///
    /// parity: VIEW-022
    #[test]
    fn downloads_is_grouped_by_date_until_chosen_otherwise() {
        const DOWNLOADS: &str = "file:///home/ana/Downloads";
        const DOCUMENTS: &str = "file:///home/ana/Documents";
        let mut preferences = Preferences::default();
        let downloads = Some(DOWNLOADS);
        assert_eq!(
            preferences.view_in(DOWNLOADS, downloads).grouping(),
            GroupBy::Modified
        );
        assert_eq!(
            preferences.view_in(DOCUMENTS, downloads).grouping(),
            GroupBy::None
        );
        assert_eq!(
            preferences.view_in(DOWNLOADS, None).grouping(),
            GroupBy::None,
            "no Downloads"
        );
        assert!(serde_json::to_value(&preferences)
            .expect("preferences")
            .get("downloadsGroupBy")
            .is_none());

        preferences.apply(&PreferencesUpdate {
            downloads_group_by: Some(GroupBy::None),
            ..PreferencesUpdate::default()
        });
        assert_eq!(
            preferences.view_in(DOWNLOADS, downloads).grouping(),
            GroupBy::None
        );
        let saved = serde_json::to_value(&preferences).expect("preferences");
        assert_eq!(saved["downloadsGroupBy"], json!("none"));
        let read = PreferencesUpdate::from_json(&saved).expect("read");
        assert_eq!(read.downloads_group_by, Some(GroupBy::None));

        let mut own = ViewProperties::default();
        own.set_grouping(GroupBy::Type);
        let mut per_folder = Preferences {
            per_folder_views: true,
            ..Preferences::default()
        };
        assert_eq!(
            per_folder.view_in(DOWNLOADS, downloads).grouping(),
            GroupBy::Modified
        );
        per_folder.folder_views.push(FolderView {
            uri: DOWNLOADS.to_owned(),
            properties: own,
            subfolders: None,
            template: None,
        });
        assert_eq!(per_folder.view_in(DOWNLOADS, downloads).grouping(), GroupBy::Type);
    }

    /// parity: SET-016
    #[test]
    fn defaults_match_the_python_app() {
        let preferences = Preferences::default();
        assert_eq!(preferences.theme, Theme::System);
        assert_eq!(preferences.view, View::Details);
        // Windows 11's compact menu, where the Python app had the classic one.
        assert_eq!(preferences.context_menu, ContextMenu::Win11);
        assert_eq!(preferences.network_interval, 60);
        assert_eq!(preferences.text_size, 100);
        assert!(preferences.auto_index);
        // Closed, as Windows 11 Explorer opens, where the Python app had
        // it open.
        assert!(!preferences.show_details_pane);
        assert!(!preferences.show_hidden);
    }

    /// The layout of `Settings.data['preferences']` in `v2.0.0:desktop/core.py`,
    /// with Windows 11's compact menu where the Python app stored "win10"
    /// and its closed details pane where the Python app had it open.
    /// parity: SET-016
    #[test]
    fn default_preferences_keep_the_python_app_keys() {
        let stored = serde_json::to_value(Preferences::default()).unwrap();
        let expected = json!({
            "theme": "system", "view": "details", "details": false, "showHidden": false,
            "autoIndex": true, "contextMenu": "win11", "networkInterval": 60, "textSize": 100,
            "startupFolder": location::PC_URI, "viewZoomMs": 100, "animateViewZoom": true, "animateWindowResize": false
        });
        assert_eq!(stored, expected);
    }

    #[test]
    fn an_explicit_home_startup_survives_saving_and_reopening() {
        let mut chosen = Preferences::default();
        assert_eq!(chosen.startup_folder.as_deref(), Some(location::PC_URI));
        chosen.apply(&PreferencesUpdate {
            startup_folder: Some(String::new()),
            ..PreferencesUpdate::default()
        });
        let json = serde_json::to_value(&chosen).expect("save preferences");
        let mut reopened = Preferences::default();
        reopened.apply(&PreferencesUpdate::from_json(&json).expect("read preferences"));
        assert_eq!(reopened.startup_folder, None);
    }

    /// The same validation handles both changed preferences and older
    /// settings files that already contain an account in the startup path.
    ///
    /// parity: SAFE-010, TAB-055
    #[test]
    fn the_startup_folder_does_not_keep_a_remote_account() {
        for address in ["sftp://demo@server/docs", "davs://demo@server/docs"] {
            let update =
                PreferencesUpdate::from_json(&json!({"startupFolder": address})).expect("a valid preference");
            let mut preferences = Preferences::default();
            preferences.apply(&update);
            let stored = serde_json::to_value(&preferences).expect("serializable preferences");
            assert_eq!(stored["startupFolder"], location::without_user(address));
        }
    }

    /// parity: SET-016, VIEW-045
    #[test]
    fn text_size_accepts_only_the_offered_sizes() {
        let mut preferences = Preferences::default();
        for size in TEXT_SIZES {
            preferences.apply(&PreferencesUpdate {
                text_size: Some(size),
                ..PreferencesUpdate::default()
            });
            assert_eq!(preferences.text_size, size);
        }
        let kept = preferences.text_size;
        for size in [0, 101, 201, 10_000] {
            preferences.apply(&PreferencesUpdate {
                text_size: Some(size),
                ..PreferencesUpdate::default()
            });
            assert_eq!(preferences.text_size, kept, "{size} is not offered");
        }
    }

    /// parity: SIDE-023, VIEW-028
    #[test]
    fn widths_are_bounded_before_rounding_half_to_even() {
        assert_eq!(bounded_width(280.4, SIDEBAR_WIDTHS), Some(280));
        assert_eq!(bounded_width(140.5, SIDEBAR_WIDTHS), Some(140));
        assert_eq!(bounded_width(141.5, SIDEBAR_WIDTHS), Some(142));
        assert_eq!(bounded_width(139.6, SIDEBAR_WIDTHS), None);
        assert_eq!(bounded_width(f64::NAN, SIDEBAR_WIDTHS), None);
        assert_eq!(bounded_width(f64::INFINITY, SIDEBAR_WIDTHS), None);
    }

    /// parity: TAB-054, INT-032
    #[test]
    fn the_window_size_is_kept_only_within_the_window_limits() {
        let read = |value| PreferencesUpdate::from_json(&json!({ "windowSize": value })).unwrap();
        let saved = read(json!({"width": 1000, "height": 700, "maximized": true}));
        let mut preferences = Preferences::default();
        preferences.apply(&saved);
        let stored = serde_json::to_value(&preferences).unwrap();

        assert_eq!(
            preferences.window_size,
            Some(WindowSize {
                width: 1000,
                height: 700,
                maximized: true
            })
        );
        assert_eq!(
            stored["windowSize"],
            json!({"width": 1000, "height": 700, "maximized": true})
        );
        assert_eq!(
            read(json!({"width": 300, "height": 700})).window_size,
            None,
            "below the minimum"
        );
        assert_eq!(read(json!({"width": 1000.5, "height": 700})).window_size, None);
        assert_eq!(read(json!("big")).window_size, None);

        // An Open or Save dialog's size is kept apart, the same way, and
        // never maximized (INT-032).
        let dialog = PreferencesUpdate::from_json(&json!({
            "dialogSize": {"width": 1100, "height": 720, "maximized": true}
        }))
        .unwrap();
        preferences.apply(&dialog);
        let stored = serde_json::to_value(&preferences).unwrap();
        assert_eq!(
            stored["dialogSize"],
            json!({"width": 1100, "height": 720, "maximized": false})
        );
        assert_eq!(
            preferences.window_size.map(|size| size.width),
            Some(1000),
            "the windows' own"
        );
        let small =
            PreferencesUpdate::from_json(&json!({"dialogSize": {"width": 300, "height": 200}})).unwrap();
        assert_eq!(small.dialog_size, None, "below the minimum");
    }

    /// parity: VIEW-028
    #[test]
    fn column_widths_keep_only_known_in_range_columns() {
        let widths = ColumnWidths::from_values(&[
            ColumnWidth {
                column: Column::Name,
                pixels: 150.0,
            },
            ColumnWidth {
                column: Column::Size,
                pixels: 99_999.0,
            },
        ]);
        assert_eq!(widths.get(Column::Name), Some(150));
        assert_eq!(widths.get(Column::Size), None);
        let json = serde_json::to_value(&widths).unwrap();
        assert_eq!(json, json!({"name": 150}));
    }

    /// parity: SET-016
    #[test]
    fn network_intervals_outside_the_whitelist_are_ignored() {
        let mut preferences = Preferences::default();
        preferences.apply(&PreferencesUpdate {
            network_interval: Some(1),
            ..PreferencesUpdate::default()
        });
        assert_eq!(preferences.network_interval, 60);
        preferences.apply(&PreferencesUpdate {
            network_interval: Some(300),
            ..PreferencesUpdate::default()
        });
        assert_eq!(preferences.network_interval, 300);
    }

    /// parity: SET-016
    #[test]
    fn choices_outside_the_whitelist_are_ignored() {
        let values = json!({
            "theme": "dark", "view": "bogus", "contextMenu": "win11", "networkInterval": 1
        });
        let mut preferences = Preferences::default();
        preferences.apply(&PreferencesUpdate::from_json(&values).unwrap());
        assert_eq!(preferences.theme, Theme::Dark);
        assert_eq!(preferences.view, View::Details);
        assert_eq!(preferences.context_menu, ContextMenu::Win11);
        assert_eq!(preferences.network_interval, 60);
    }

    #[test]
    fn address_bar_and_external_folder_options_are_stored_only_when_on() {
        let values =
            json!({"showFullPath": true, "editableLocation": "yes", "externalFoldersInNewWindow": true});
        let mut preferences = Preferences::default();

        preferences.apply(&PreferencesUpdate::from_json(&values).unwrap());

        assert!(preferences.show_full_path && preferences.external_folders_in_new_window);
        assert!(!preferences.editable_location, "only a JSON boolean counts");
        let stored = serde_json::to_value(&preferences).unwrap();
        assert_eq!(stored["showFullPath"], json!(true));
        assert!(stored.get("editableLocation").is_none());
    }

    /// parity: SET-010
    #[test]
    fn the_confirmations_ask_as_windows_does_by_default_and_are_stored_only_when_changed() {
        let mut preferences = Preferences::default();
        assert!(!preferences.confirm_trash, "Windows 11 recycles without asking");
        assert!(preferences.confirm_delete && preferences.confirm_empty_trash);
        assert!(!preferences.confirm_close_tabs);
        assert!(serde_json::to_value(&preferences)
            .unwrap()
            .get("confirmTrash")
            .is_none());
        let values = json!({"confirmTrash": true, "confirmCloseTabs": true, "confirmDelete": 0});

        preferences.apply(&PreferencesUpdate::from_json(&values).unwrap());

        assert!(preferences.confirm_trash && preferences.confirm_close_tabs);
        assert!(preferences.confirm_delete, "only a JSON boolean counts");
        let stored = serde_json::to_value(&preferences).unwrap();
        assert_eq!(stored["confirmTrash"], json!(true));
        assert_eq!(stored["confirmCloseTabs"], json!(true));
        assert!(stored.get("confirmDelete").is_none() && stored.get("fullPathInTitle").is_none());
    }

    /// The progress window's "More details" stays as it was last left,
    /// across sessions, as in Windows; stored only when open.
    ///
    /// parity: OPS-021
    #[test]
    fn the_progress_windows_details_are_remembered_and_stored_only_when_open() {
        let mut preferences = Preferences::default();
        assert!(!preferences.progress_details);

        preferences.apply(&PreferencesUpdate::from_json(&json!({"progressDetails": "yes"})).unwrap());
        assert!(!preferences.progress_details, "only a JSON boolean counts");
        assert!(serde_json::to_value(&preferences)
            .unwrap()
            .get("progressDetails")
            .is_none());

        preferences.apply(&PreferencesUpdate::from_json(&json!({"progressDetails": true})).unwrap());
        assert!(preferences.progress_details);
        let stored = serde_json::to_value(&preferences).unwrap();
        assert_eq!(stored["progressDetails"], json!(true));
        let mut read = Preferences::default();
        read.apply(&PreferencesUpdate::from_json(&stored).unwrap());
        assert!(read.progress_details, "read back from the stored settings");
    }

    /// parity: SET-016
    #[test]
    fn choices_are_case_sensitive_and_must_be_strings() {
        let values = json!({"theme": "Dark", "view": ["grid"], "contextMenu": 11});
        let update = PreferencesUpdate::from_json(&values).unwrap();
        assert_eq!(
            (update.theme, update.view, update.context_menu),
            (None, None, None)
        );
    }

    /// Compact view is off by default and not stored then; once on it is
    /// saved as `compactView` and read back, and turning it off again
    /// takes the key away.
    ///
    /// parity: VIEW-067
    #[test]
    fn compact_view_is_off_by_default_and_stored_only_when_on() {
        let mut preferences = Preferences::default();
        assert!(!preferences.compact_density);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert!(stored.get("compactView").is_none(), "not stored while off");

        let on = PreferencesUpdate::from_json(&json!({ "compactView": true })).expect("a valid preference");
        preferences.apply(&on);
        assert!(preferences.compact_density);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert_eq!(stored["compactView"], json!(true));
        let read = PreferencesUpdate::from_json(&stored).expect("read back");
        assert_eq!(read.compact_density, Some(true));

        preferences.apply(&PreferencesUpdate {
            compact_density: Some(false),
            ..PreferencesUpdate::default()
        });
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert!(stored.get("compactView").is_none(), "off again, not stored");
    }

    /// The search filter bar is off by default, so a search shows Windows
    /// 11's Search options and Close search in the command bar; turned on
    /// it is saved as `showSearchFilterBar`, and turned off it leaves the
    /// file again.
    ///
    /// parity: SRCH-046
    #[test]
    fn the_search_filter_bar_is_off_by_default_and_stored_only_when_on() {
        let mut preferences = Preferences::default();
        assert!(!preferences.show_search_filter_bar);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert!(
            stored.get("showSearchFilterBar").is_none(),
            "not stored while off"
        );

        let on = PreferencesUpdate::from_json(&json!({ "showSearchFilterBar": true }))
            .expect("a valid preference");
        preferences.apply(&on);
        assert!(preferences.show_search_filter_bar);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert_eq!(stored["showSearchFilterBar"], json!(true));

        preferences.apply(&PreferencesUpdate {
            show_search_filter_bar: Some(false),
            ..PreferencesUpdate::default()
        });
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert!(
            stored.get("showSearchFilterBar").is_none(),
            "off again, not stored"
        );
    }

    /// File name extensions are hidden by default for known types, as in
    /// Windows, and not stored then; once shown they are saved as
    /// `showExtensions` and read back, and hiding them again takes the key
    /// away.
    ///
    /// parity: VIEW-069
    #[test]
    fn file_name_extensions_are_hidden_by_default_and_stored_only_when_shown() {
        let mut preferences = Preferences::default();
        assert!(!preferences.show_extensions, "hidden by default, as in Windows");
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert!(stored.get("showExtensions").is_none(), "not stored while hidden");

        let shown =
            PreferencesUpdate::from_json(&json!({ "showExtensions": true })).expect("a valid preference");
        preferences.apply(&shown);
        assert!(preferences.show_extensions);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert_eq!(stored["showExtensions"], json!(true));
        let read = PreferencesUpdate::from_json(&stored).expect("read back");
        assert_eq!(read.show_extensions, Some(true));

        preferences.apply(&PreferencesUpdate {
            show_extensions: Some(false),
            ..PreferencesUpdate::default()
        });
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert!(stored.get("showExtensions").is_none(), "hidden again, not stored");
    }

    /// Folder Options' own choices start as Windows' defaults and are not
    /// stored then; each one changed is saved under its key and read
    /// back, and set back to the default it leaves the file again.
    ///
    /// parity: VIEW-020
    #[test]
    fn folder_options_choices_are_stored_only_when_changed() {
        let keys = [
            "openFoldersInOwnWindow",
            "hideInfotips",
            "hideStatusBar",
            "hidePreviewHandlers",
            "typeIntoSearchBox",
            "searchContents",
        ];
        let mut preferences = Preferences::default();
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        for key in keys {
            assert!(stored.get(key).is_none(), "{key} is not stored by default");
        }
        let all = |on: bool| {
            let values = keys.iter().map(|key| ((*key).to_owned(), json!(on))).collect();
            PreferencesUpdate::from_json(&Value::Object(values)).expect("valid preferences")
        };
        preferences.apply(&all(true));
        assert!(preferences.open_folders_in_own_window && preferences.hide_infotips);
        assert!(preferences.hide_status_bar && preferences.hide_preview_handlers);
        assert!(preferences.type_into_search_box && preferences.search_contents);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        for key in keys {
            assert_eq!(stored[key], json!(true), "{key} is stored once on");
        }
        let mut read = Preferences::default();
        read.apply(&PreferencesUpdate::from_json(&stored).expect("read back"));
        assert_eq!(read, preferences, "read back as saved");
        preferences.apply(&all(false));
        assert_eq!(preferences, Preferences::default());
    }

    /// The item check boxes wait for Ctrl by default and the choice is not
    /// stored then; showing them on hover is saved as `itemChecksOnCtrl`
    /// off and read back.
    #[test]
    fn item_checks_wait_for_ctrl_by_default_and_are_stored_only_when_not() {
        let mut preferences = Preferences::default();
        assert!(preferences.item_checks_on_ctrl);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert!(stored.get("itemChecksOnCtrl").is_none(), "not stored while on");

        let off =
            PreferencesUpdate::from_json(&json!({ "itemChecksOnCtrl": false })).expect("a valid preference");
        preferences.apply(&off);
        assert!(!preferences.item_checks_on_ctrl);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert_eq!(stored["itemChecksOnCtrl"], json!(false));
        let read = PreferencesUpdate::from_json(&stored).expect("read back");
        assert_eq!(read.item_checks_on_ctrl, Some(false));
    }

    /// The expand arrows are shown by default and the choice is not
    /// stored then; hiding them is saved as `hideExpandArrows` and read
    /// back.
    ///
    /// parity: SIDE-032
    #[test]
    fn expand_arrows_are_shown_by_default_and_hiding_them_is_stored() {
        let mut preferences = Preferences::default();
        assert!(!preferences.hide_expand_arrows);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert!(stored.get("hideExpandArrows").is_none(), "not stored while shown");

        let hide =
            PreferencesUpdate::from_json(&json!({ "hideExpandArrows": true })).expect("a valid preference");
        preferences.apply(&hide);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        assert_eq!(stored["hideExpandArrows"], json!(true));
        let read = PreferencesUpdate::from_json(&stored).expect("read back");
        assert_eq!(read.hide_expand_arrows, Some(true));
    }

    /// The app's extras beyond Windows 11's tab menu and navigation pane
    /// start on, as both were before they could be turned off, and are not
    /// stored then; each one turned off, for Windows' layout, is saved and
    /// read back, and turned on again leaves the file.
    ///
    /// parity: TAB-060, SIDE-034
    #[test]
    fn tab_menu_and_navigation_pane_extras_start_on_and_are_stored_when_off() {
        let keys = ["moreTabMenuItems", "moreNavigationPaneItems"];
        let mut preferences = Preferences::default();
        assert!(preferences.more_tab_menu_items && preferences.more_navigation_pane_items);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        for key in keys {
            assert!(stored.get(key).is_none(), "{key} is not stored by default");
        }
        let all = |on: bool| {
            let values = keys.iter().map(|key| ((*key).to_owned(), json!(on))).collect();
            PreferencesUpdate::from_json(&Value::Object(values)).expect("valid preferences")
        };
        preferences.apply(&all(false));
        assert!(!preferences.more_tab_menu_items && !preferences.more_navigation_pane_items);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        for key in keys {
            assert_eq!(stored[key], json!(false), "{key} is stored once off");
        }
        let mut read = Preferences::default();
        read.apply(&PreferencesUpdate::from_json(&stored).expect("read back"));
        assert_eq!(read, preferences, "read back as saved");
        preferences.apply(&all(true));
        assert_eq!(preferences, Preferences::default());
    }

    /// The clipboard's extras beyond Windows start on, as they were before
    /// they could be turned off, and are not stored then; each one turned
    /// off, as Windows 11 File Explorer behaves, is saved under its key and
    /// read back, and turned on again leaves the file.
    ///
    /// parity: CLIP-004, CLIP-015
    #[test]
    fn clipboard_extras_are_on_by_default_and_stored_only_when_off() {
        let keys = ["pastePicturesAsFiles", "copyPathsAsText"];
        let mut preferences = Preferences::default();
        assert!(preferences.paste_pictures_as_files && preferences.copy_paths_as_text);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        for key in keys {
            assert!(stored.get(key).is_none(), "{key} is not stored by default");
        }
        let all = |on: bool| {
            let values = keys.iter().map(|key| ((*key).to_owned(), json!(on))).collect();
            PreferencesUpdate::from_json(&Value::Object(values)).expect("valid preferences")
        };
        preferences.apply(&all(false));
        assert!(!preferences.paste_pictures_as_files && !preferences.copy_paths_as_text);
        let stored = serde_json::to_value(&preferences).expect("serializable preferences");
        for key in keys {
            assert_eq!(stored[key], json!(false), "{key} is stored once off");
        }
        let mut read = Preferences::default();
        read.apply(&PreferencesUpdate::from_json(&stored).expect("read back"));
        assert_eq!(read, preferences, "read back as saved");
        preferences.apply(&all(true));
        assert_eq!(preferences, Preferences::default());
    }
}
