// SPDX-License-Identifier: AGPL-3.0-only
//! Font sizes and row heights that follow the text size.
//!
//! In the web interface every font size is `calc(Npx * var(--text-scale))`
//! and row metrics come from `metrics()` in text-size.js. GTK 4.14 CSS has
//! no variables, so this module generates those rules for the chosen size
//! from one table of base sizes (the values in `v2.0.0:desktop/ui/style.css`).

use crate::folder_view::grid::{self, IconSize};
use crate::folder_view::icon_size::{
    compact_density_details_row, compact_density_heading_row, compact_density_line,
    compact_density_tiles_row, compact_row, content_row, group_heading_row, tiles_cell,
    COMPACT_CONTENT_HEADING_CHROME, COMPACT_TILES_CHROME, COMPACT_TILES_HEADING_CHROME, CONTENT_CHROME,
    HEADING_CHROME, TILES_CHROME,
};
use crate::text_size::{self, TextSize};

/// The stylesheet for `text_size`: every font size, the bars, rows, menus
/// and tiles whose height follows the text, one rule per line.
pub(crate) fn css_for_text_size(text_size: TextSize) -> String {
    let metrics = text_size::metrics(text_size);
    let scale = metrics.scale;
    let mut rules: Vec<String> = Vec::new();
    rules.extend(FONT_SIZES.iter().map(|font| font.rule(scale)));
    rules.push(group_title_rule(scale));
    rules.extend(SCALED_HEIGHTS.iter().map(|height| height.rule(scale)));
    rules.push(solid_frame_rule(scale));
    rules.push(details_row_rule(metrics.detail_row));
    rules.push(menu_rules(scale));
    rules.extend(IconSize::levels().map(|icon_size| tile_rule(icon_size, text_size)));
    rules.push(compact_rule(text_size));
    rules.extend(tiles_and_content_rules(text_size));
    rules.extend(compact_density_rules(scale, text_size));
    rules.extend(selection_bar_rules(scale));
    rules.join("\n") + "\n"
}

/// A selector's font size, in pixels at 100%.
#[derive(Debug)]
struct FontSize {
    selector: &'static str,
    pixels: f64,
}

impl FontSize {
    /// The rule for this font at `scale`, in whole pixels. GTK 4.22's GPU
    /// renderers (Vulkan, NGL) can cut the tops or bottoms off glyphs drawn
    /// at a fractional size, such as Segoe UI at 12.5 pixels (issue #34);
    /// Cairo and whole sizes draw them whole.
    fn rule(&self, scale: f64) -> String {
        let size = (self.pixels * scale).round();
        format!("{} {{ font-size: {size:.0}px; }}", self.selector)
    }
}

/// `selector`'s font is `pixels` high at 100%.
const fn font(selector: &'static str, pixels: f64) -> FontSize {
    FontSize { selector, pixels }
}

/// Every font size in the skin, as style.css sets them at 100%.
const FONT_SIZES: &[FontSize] = &[
    font("window.ox", 13.0),
    font(".ox-titlebar .tab label", 12.0),
    font(".address", 13.0),
    font(".address button.crumb", 12.0),
    font(".address entry", 13.0),
    font(".search-wrap entry", 12.0),
    font(".commandbar .text-command", 12.0),
    font(".sidebar listview.places > row", 12.0),
    font("columnview.files", 12.0),
    font("columnview.files > header > button", 12.0),
    font("gridview.files", 12.0),
    // A group's title, as Windows 11 draws it: a quarter larger than the
    // items' names (VIEW-022).
    font("columnview.files .group-slot .group-title", 15.0),
    font("gridview.files .group-slot .group-title", 15.0),
    font(".details .detail-name", 14.0),
    font(".details button.detail-button", 12.0),
    font(".details .detail-section", 13.0),
    font(".details .detail-key", 12.0),
    font(".details .detail-value", 12.0),
    font(".statusbar", 11.0),
    font(".statusbar .status-mode", 10.0),
    font(".toast", 12.0),
    font(".landing .card-sub", 11.0),
    font(".landing .quiet", 12.0),
    font(".landing .notice", 12.0),
    font(".landing .primary", 12.0),
    // This PC's tiles and group headers, as the folder views draw theirs.
    font(".landing .group-header", 12.0),
    font(".landing flowbox.drive-tiles", 12.0),
    font(".landing .drive-tiles .card-sub", 12.0),
    // The network dialogs (`.modal` and `.auth-*` in style.css; the title
    // at the dialog title's size of ui-spec.md T10).
    font(".ox-dialog .dialog-title", 20.0),
    font(".ox-dialog .dialog-message", 12.0),
    font(".ox-dialog .field-label", 12.0),
    font(".ox-dialog entry", 13.0),
    font(".ox-dialog checkbutton", 12.0),
    font(".ox-dialog .dialog-note", 11.0),
    font(".ox-dialog .dialog-error", 12.0),
    font(".ox-dialog .dialog-actions button", 12.0),
    font(".sign-in-dialog .sign-in-caption", 12.0),
    font(".sign-in-dialog .sign-in-target", 12.0),
    font(".sign-in-dialog .sign-in-note", 10.0),
    font(".sign-in-dialog button.sign-in-guest", 12.0),
    font(".sign-in-dialog .sign-in-choices button", 12.0),
    font(".empty-state .empty-title", 16.0),
    font(".empty-state", 12.0),
    font("popover.ox-menu list > row", 12.0),
    font("popover.ox-menu .shortcut", 10.0),
    font("popover.menu.ox-menu modelbutton", 12.0),
    font("popover.menu.ox-menu accelerator", 10.0),
    font("tooltip", 12.0),
    // The Settings page, at the settings mockup's sizes.
    font(".settings-heading", 28.0),
    font(".settings-subtitle", 13.0),
    font("entry.settings-search", 13.0),
    font(".settings-match-count", 12.0),
    font("list.settings-categories > row", 13.0),
    font(".settings .page-title", 24.0),
    font(".settings .page-lead", 14.0),
    font(".settings .group-title", 13.0),
    font(".settings .setting-title", 14.0),
    font(".settings .setting-description", 12.0),
    font(".settings .setting-notice", 12.0),
    font(".settings .setting-value", 12.0),
    font(".settings .status-title", 15.0),
    font(".settings .status-text", 12.0),
    font(".settings .note-text", 12.0),
    font(".settings .settings-paragraph", 13.0),
    font(".settings .settings-no-matches", 13.0),
    font("popover.choice-list list > row", 13.0),
    // Properties windows (properties.css) and their dialogs: Windows 11's
    // 9-point dialog text, 12 pixels at 100 %. This selector outranks
    // `window.ox`, whose 13 pixels the bare `.ox-properties` below cannot
    // override. Folder Options, built on the same window, keeps its own
    // size.
    font("window.ox.ox-properties:not(.ox-folder-options)", 12.0),
    // Dialogs, the snapshot banner and the size-scan bar
    // (in-window-dialogs.css), at ui-spec.md's 12 px minimum (T04, T10).
    font(".ox-dialog", 12.0),
    // Properties windows (properties.css): Windows' 9-point dialog text.
    font(".ox-properties", 12.0),
    // Folder Options (properties.css) at Windows' 380 pixels: a pixel
    // under Windows' 9-point dialog text, as Noto Sans and the other
    // fonts the app falls back to are wider than Segoe UI, so each option
    // fits on one line as in Windows. The selector outranks `window.ox`,
    // whose 13 pixels a bare class cannot override.
    font("window.ox.ox-folder-options", 11.0),
    font(".snapshot-banner", 12.0),
    font(".snapshot-tab-badge", 12.0),
    font(".size-scan", 12.0),
];

/// A bar height that grows with the text, as the
/// `min-height: max(floor, calc(N * var(--text-scale) + M))` rules at the
/// end of `v2.0.0:desktop/ui/style.css`. The web heights are border boxes and
/// GTK's `min-height` is the content box; the two agree because these bars
/// have no vertical border or padding.
#[derive(Debug)]
struct ScaledHeight {
    selector: &'static str,
    /// The height at small text sizes.
    floor: i32,
    /// Pixels added per unit of text scale.
    per_scale: f64,
    /// Pixels added regardless of the text scale.
    fixed: f64,
}

impl ScaledHeight {
    /// The height at `scale`.
    fn height(&self, scale: f64) -> i32 {
        let grown = text_size::ceil_pixels(self.per_scale * scale + self.fixed);
        grown.max(self.floor)
    }

    /// The rule for this bar at `scale`.
    fn rule(&self, scale: f64) -> String {
        let height = self.height(scale);
        format!("{} {{ min-height: {height}px; }}", self.selector)
    }
}

/// The title bar (`.titlebar`).
const TITLE_BAR: ScaledHeight = ScaledHeight {
    selector: ".ox-titlebar",
    floor: 42,
    per_scale: 25.0,
    fixed: 12.0,
};

/// A tab (`.tab`).
const TAB: ScaledHeight = ScaledHeight {
    selector: ".tab",
    floor: 35,
    per_scale: 25.0,
    fixed: 7.0,
};

/// A height that grows with the text from the skin's own height at small
/// sizes, as the `min-height` rules of style.css do (ACC-012).
const fn grows(selector: &'static str, floor: i32, per_scale: f64, fixed: f64) -> ScaledHeight {
    ScaledHeight {
        selector,
        floor,
        per_scale,
        fixed,
    }
}

/// A sidebar row (`.side-entry`): 31 pixels at 100%, 32 apart with the
/// 1-pixel gap, as Windows 11's navigation pane rows are (owner decision
/// 2026-11-06; the web's were 35).
const SIDEBAR_ROW: ScaledHeight = grows(".sidebar listview.places > row", 31, 20.0, 11.0);

/// A sidebar row in Compact view: 23 pixels at 100% instead of 31, 24
/// apart with the 1-pixel gap, as Windows 11's Compact view packs them,
/// growing with the text as the usual rows do. A separator keeps its 24
/// pixels, one row's room, as in Windows.
const COMPACT_SIDEBAR_ROW: ScaledHeight = grows(
    "window.compact-density .sidebar listview.places > row",
    23,
    20.0,
    3.0,
);

/// The column titles in Compact view: 25 pixels at 100% instead of 31,
/// so with the header's line the header is 26 tall, as Windows 11's
/// Compact view draws its column header, growing with the text as the
/// usual titles do.
const COMPACT_COLUMN_TITLES: ScaledHeight = grows(
    "window.compact-density columnview.files > header > button",
    25,
    24.0,
    1.0,
);

/// A group heading's title (VIEW-022): its 15-pixel text on a line 20
/// pixels tall at 100%, growing with the text, whatever the font's and
/// GTK's own line height (21 pixels with Noto Sans on GTK 4.14, 20 on
/// 4.18, 17 with the distribution checks' fallback font). The line
/// overhangs the title's allocation above and below by its difference
/// from the items' 16-pixel line, so a heading's row keeps the height the
/// items' text sets, with the title centred on it.
fn group_title_rule(scale: f64) -> String {
    let line = text_size::ceil_pixels(20.0 * scale);
    let overhang = (line - text_size::ceil_pixels(16.0 * scale)) / 2;
    format!(
        "columnview.files .group-slot .group-title, gridview.files .group-slot .group-title \
         {{ line-height: {line}px; margin: -{overhang}px 0; }}"
    )
}

/// Every bar and control height that follows the text size: the title
/// bar and tabs, the sidebar rows (`.side-entry`), the command bar and its
/// commands, the column titles (`#column-head`), the status bar and the
/// fields and buttons of every dialog, in-window and network ones too
/// (`.modal input`, `.modal-actions button`).
/// The floors are the skin's heights at 100%, so only larger text changes
/// them.
const SCALED_HEIGHTS: &[ScaledHeight] = &[
    TITLE_BAR,
    TAB,
    SIDEBAR_ROW,
    // 47 pixels and its line, as Windows 11's command bar (owner
    // decision 2026-11-06; the web's was 54).
    grows(".commandbar", 47, 30.0, 12.0),
    grows(
        ".commandbar button.command, .commandbar menubutton.command > button",
        34,
        24.0,
        6.0,
    ),
    // 31 pixels and the header's line, as Windows 11's column header
    // (owner decision 2026-11-06; the web's was 37).
    grows("columnview.files > header > button", 31, 24.0, 7.0),
    grows(".statusbar", 29, 15.0, 9.0),
    grows("window.ox.ox-dialog entry", 33, 24.0, 8.0),
    grows("window.ox.ox-dialog button.dialog-button", 30, 24.0, 6.0),
    grows(
        "window.ox.ox-dialog .dialog-actions button, window.ox.ox-dialog .sign-in-choices button",
        20,
        24.0,
        -4.0,
    ),
    grows("ox-dialog-layer .ox-dialog entry", 33, 24.0, 8.0),
    grows(
        "window.ox ox-dialog-layer .ox-dialog .dialog-actions button",
        30,
        24.0,
        6.0,
    ),
    // A message box (DialogFrame::make_message_box) draws its buttons and
    // caption alike in a window of its own and on a dialog layer, whose
    // own rules above differ: a 32-pixel button (30 and its border) and
    // a 32-pixel caption at 100%, as Windows' message box title bar.
    grows(
        "window.ox ox-dialog-frame.message-box .dialog-actions > button.message-box-button",
        30,
        24.0,
        6.0,
    ),
    grows(
        "window.ox ox-dialog-frame.message-box .message-box-caption",
        32,
        25.0,
        2.0,
    ),
];

/// The padding of the solid window frame GTK draws without a compositor
/// (`window.ox.solid-csd` in `resources/skin/base.css`).
const SOLID_FRAME_PADDING: i32 = 3;

/// The solid window frame's title-colour band, which ends where the title
/// bar does: the frame's padding plus the title bar at `scale`. Dialogs
/// have no title bar, so they have no band
/// (`resources/skin/network-dialogs.css`).
fn solid_frame_rule(scale: f64) -> String {
    let band = SOLID_FRAME_PADDING + TITLE_BAR.height(scale);
    format!(
        "window.ox.solid-csd:not(.ox-dialog) {{ box-shadow: inset 0 {band}px @ox_title, inset 0 0 0 3px \
         @ox_border; }}"
    )
}

/// The details view's rows: `detail_row` pixels apart, less the 1-pixel
/// margin above and below each row (`.file-row` in style.css). A group's
/// heading box is as tall, below its gap (`skin/folder-views.css`).
fn details_row_rule(detail_row: i32) -> String {
    let row = detail_row - 2;
    format!(
        "columnview.files > listview > row {{ min-height: {row}px; }}\n\
         columnview.files > listview > row > cell > .group-slot, \
         columnview.files > listview > row > cell > .group-rule {{ min-height: {row}px; }}"
    )
}

/// Compact view (`window.compact-density`, set by
/// `window/compact_density.rs`, VIEW-067), spaced as Windows 11's Compact
/// view at 100%: Details rows 21 pixels apart (19 less the 1-pixel margin
/// above and below each), a group heading's box 8 pixels taller than a
/// row, so its title has room inside its hover box, with 2 pixels above
/// it and 1 below, so its larger title's capitals stand 26 pixels under
/// the row before and 27 over the row after; the column header 26 tall with
/// its line, the first heading's title 14 under it; the sidebar's rows 24
/// apart; rows of Tiles 57 apart, a heading 26 tall; Content's items as
/// usual (Windows 11 spaces them 48 apart in both views) under a heading
/// 32 tall, their lines 18 apart. Tiles' and Content's lines are each
/// [`compact_density_line`] tall, so those distances hold whatever the
/// font's own line height. The window class makes these rules win
/// over the usual ones. The folder tree's rows are in `skin/sidebar.css`,
/// as their usual height is.
fn compact_density_rules(scale: f64, text_size: TextSize) -> Vec<String> {
    let row = compact_density_details_row(text_size) - 2;
    // A heading's box: 8 pixels taller than a row, taken from the room
    // above and below it, so its title has room inside its hover box and
    // stands where it would in a row's box.
    let box_height = row + 8;
    let tile = compact_density_tiles_row(text_size) - COMPACT_TILES_CHROME;
    let tiles_heading = compact_density_heading_row(text_size, false) - COMPACT_TILES_HEADING_CHROME;
    let content_heading = compact_density_heading_row(text_size, true) - COMPACT_CONTENT_HEADING_CHROME;
    let line = compact_density_line(text_size);
    vec![
        format!("window.compact-density columnview.files > listview > row {{ min-height: {row}px; }}"),
        format!(
            "window.compact-density columnview.files > listview > row > cell > .group-slot, \
             window.compact-density columnview.files > listview > row > cell > .group-rule \
             {{ min-height: {box_height}px; margin-top: 2px; padding-bottom: 1px; }}"
        ),
        COMPACT_COLUMN_TITLES.rule(scale),
        // The first heading's title 14 pixels under the header, as in
        // Windows (the usual list starts 1 pixel down).
        "window.compact-density columnview.files.grouped > listview { padding-top: 4px; }".to_owned(),
        COMPACT_SIDEBAR_ROW.rule(scale),
        format!(
            "window.compact-density gridview.files.tiles > child > .item-cell:not(.group-slot) \
             {{ min-height: {tile}px; padding-top: 4px; padding-bottom: 4px; margin: 0 4px 1px 4px; }}"
        ),
        // The tiles' lines 16 pixels apart, each as tall whatever the
        // font's own line height.
        format!(
            "window.compact-density gridview.files.tiles > child .item-lines {{ border-spacing: 0; }}\n\
             window.compact-density gridview.files.tiles > child .item-lines label {{ line-height: {line}px; }}"
        ),
        format!(
            "window.compact-density gridview.files.tiles > child > .item-cell.group-slot.heading-row \
             {{ min-height: {tiles_heading}px; margin-top: 0; margin-bottom: 1px; padding: 4px 0; }}"
        ),
        // Content's lines 18 pixels apart, the name's and the date's and
        // size's, as in Windows 11's Compact view.
        format!(
            "window.compact-density gridview.files.content > child .item-lines, \
             window.compact-density gridview.files.content > child .item-properties {{ border-spacing: 2px; }}\n\
             window.compact-density gridview.files.content > child .item-lines label, \
             window.compact-density gridview.files.content > child .item-properties label \
             {{ line-height: {line}px; }}"
        ),
        format!(
            "window.compact-density gridview.files.content > child > .item-cell.group-slot.heading-row \
             {{ min-height: {content_heading}px; margin: 2px 0 3px 0; padding: 5px 0; }}"
        ),
    ]
}

/// The height of the accent bar that marks the selected sidebar row
/// (`.pill` in `resources/skin/sidebar.css`).
const SELECTION_BAR_HEIGHT: i32 = 16;

/// The accent bar's place on the selected sidebar row, in the usual rows
/// and in Compact view's: centred on the row, the odd pixel above it, so
/// 8 pixels down a 31-pixel row.
fn selection_bar_rules(scale: f64) -> [String; 2] {
    let rule = |selector: &str, row: &ScaledHeight| {
        let margin = (row.height(scale) - SELECTION_BAR_HEIGHT + 1) / 2;
        format!("{selector} {{ margin-top: {margin}px; }}")
    };
    [
        rule(".sidebar .pill", &SIDEBAR_ROW),
        rule("window.compact-density .sidebar .pill", &COMPACT_SIDEBAR_ROW),
    ]
}

/// Menu rows and width (`.menu.win10{width:max(264px, calc(235px * s))}`).
/// The rows are Windows 11's 32 pixels at 100% text, as its classic menu
/// spaces them (ui-spec.md §4.9; the web app's
/// `.menu button{min-height:calc(22px * s + 11px)}` drew 33). The width
/// rule sets the contents box, inside 3px of padding and a 1px border.
/// The Windows 11 style (`.menu.win11{width:max(276px, calc(235px * s))}`)
/// has no side padding, and its rows keep the web app's 33-pixel pitch
/// with a 2px margin above and below. The address bar's suggestion rows
/// are Windows 11's 40-pixel list rows at 100% text, as its address bar
/// drop-down spaces them.
fn menu_rules(scale: f64) -> String {
    let row = 22.0 * scale + 10.0;
    let suggestion_row = 22.0 * scale + 18.0;
    let width = (235.0 * scale).max(264.0) - 8.0;
    let compact_row = 22.0 * scale + 7.0;
    let compact_width = (235.0 * scale).max(276.0) - 2.0;
    format!(
        "popover.ox-menu list > row, popover.menu.ox-menu modelbutton {{ min-height: {row:.0}px; }}\n\
         popover.ox-menu > contents, popover.menu.ox-menu > contents {{ min-width: {width:.0}px; }}\n\
         popover.ox-menu.compact list > row {{ min-height: {compact_row:.0}px; }}\n\
         popover.ox-menu.compact > contents {{ min-width: {compact_width:.0}px; }}\n\
         popover.ox-menu list.address-suggestions > row {{ min-height: {suggestion_row:.0}px; }}"
    )
}

/// Vertical pixels of a tile's cell outside its content box: 12 pixels
/// of padding above and below (`.file-tile`) and the 2-pixel gap to the
/// next row, a 1-pixel margin on each side (style.css).
const TILE_VERTICAL_CHROME: i32 = 12 + 12 + 1 + 1;

/// A tile's size for icons of `icon_size` at `text_size`. Its height fills
/// the cell less the padding and the gap. Its width comes from the column
/// the window sets (`CellSize::columns_in` in `folder_view/grid.rs`), so the
/// minimum is only the icon, which lets GTK use every column the window
/// asks for.
fn tile_rule(icon_size: IconSize, text_size: TextSize) -> String {
    let cell = grid::cell_size(icon_size, text_size);
    let height = cell.height - TILE_VERTICAL_CHROME;
    let width = icon_size.pixels();
    let class = icon_size.css_class();
    format!("gridview.files.{class} > child {{ min-width: {width}px; min-height: {height}px; }}")
}

/// The height of the List layout's items at `text_size`
/// ([`compact_row`]), less the 1-pixel gap below each.
fn compact_rule(text_size: TextSize) -> String {
    let height = compact_row(text_size) - 1;
    format!("gridview.files.compact > child {{ min-height: {height}px; }}")
}

/// The heights of Tiles' tiles and Content's rows at `text_size`
/// ([`tiles_cell`], [`content_row`]), less what lies outside their content
/// box ([`TILES_CHROME`], [`CONTENT_CHROME`]). Both views size and draw an
/// item on its cell, not on the grid's slot, which a group's heading has
/// too (VIEW-071).
fn tiles_and_content_rules(text_size: TextSize) -> [String; 3] {
    let tile = tiles_cell(text_size).height - TILES_CHROME;
    let row = content_row(text_size) - CONTENT_CHROME;
    // A heading's row is as tall as Page Up and Page Down count it.
    let heading = group_heading_row(text_size) - HEADING_CHROME;
    [
        format!("gridview.files.tiles > child > .item-cell:not(.group-slot) {{ min-height: {tile}px; }}"),
        format!("gridview.files.content > child > .item-cell:not(.group-slot) {{ min-height: {row}px; }}"),
        format!("gridview.files > child > .item-cell.group-slot.heading-row {{ min-height: {heading}px; }}"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stylesheet at `percent`, one of the levels.
    fn css_at(percent: u32) -> String {
        css_for_text_size(TextSize::from_percent(percent))
    }

    /// Compact view spaces Details rows 21 pixels apart at 100% (19 and
    /// the margins), a heading's box 27 tall with 2 pixels above and 1
    /// below, the column titles 25 tall (26 with the header's line) and
    /// the sidebar's rows 24 apart
    /// (23 and the gap), as Windows 11's Compact view; Tiles' rows 57
    /// apart and their headings and Content's closer too. Everything still
    /// grows with larger text.
    ///
    /// parity: VIEW-067
    #[test]
    fn compact_view_spaces_rows_as_windows_and_grows_with_the_text() {
        let css = css_at(100);
        for rule in [
            "window.compact-density columnview.files > listview > row { min-height: 19px; }",
            "window.compact-density columnview.files > listview > row > cell > .group-slot, \
             window.compact-density columnview.files > listview > row > cell > .group-rule \
             { min-height: 27px; margin-top: 2px; padding-bottom: 1px; }",
            "window.compact-density columnview.files > header > button { min-height: 25px; }",
            "window.compact-density columnview.files.grouped > listview { padding-top: 4px; }",
            "window.compact-density .sidebar listview.places > row { min-height: 23px; }",
            "window.compact-density gridview.files.tiles > child > .item-cell:not(.group-slot) \
             { min-height: 48px; padding-top: 4px; padding-bottom: 4px; margin: 0 4px 1px 4px; }",
            "window.compact-density gridview.files.tiles > child > .item-cell.group-slot.heading-row \
             { min-height: 17px; margin-top: 0; margin-bottom: 1px; padding: 4px 0; }",
            "window.compact-density gridview.files.content > child > .item-cell.group-slot.heading-row \
             { min-height: 17px; margin: 2px 0 3px 0; padding: 5px 0; }",
            "window.compact-density gridview.files.tiles > child .item-lines label { line-height: 16px; }",
            "window.compact-density gridview.files.content > child .item-properties label { line-height: 16px; }",
        ] {
            assert!(css.contains(rule), "{rule}");
        }
        let larger = css_at(150);
        for rule in [
            "window.compact-density columnview.files > listview > row { min-height: 31px; }",
            "window.compact-density columnview.files > header > button { min-height: 37px; }",
            "window.compact-density .sidebar listview.places > row { min-height: 33px; }",
            ".sidebar listview.places > row { min-height: 41px; }",
            "columnview.files > listview > row { min-height: 42px; }",
        ] {
            assert!(larger.contains(rule), "{rule}");
        }
        assert!(larger.contains(
            "window.compact-density gridview.files.tiles > child > .item-cell:not(.group-slot) { min-height: 72px;"
        ));
        assert!(larger.contains(
            "window.compact-density gridview.files.tiles > child .item-lines label { line-height: 24px; }"
        ));
    }

    /// The usual view's spacing does not change with Compact view: its
    /// rows, headings, column titles, sidebar rows, tiles and Content rows
    /// keep their heights.
    ///
    /// parity: VIEW-067
    #[test]
    fn the_usual_view_keeps_its_heights() {
        let css = css_at(100);
        for rule in [
            "columnview.files > listview > row { min-height: 30px; }",
            "columnview.files > listview > row > cell > .group-slot, \
             columnview.files > listview > row > cell > .group-rule { min-height: 30px; }",
            "columnview.files > header > button { min-height: 31px; }",
            ".sidebar listview.places > row { min-height: 31px; }",
            ".sidebar .pill { margin-top: 8px; }",
            "gridview.files.tiles > child > .item-cell:not(.group-slot) { min-height: 53px; }",
            "gridview.files.content > child > .item-cell:not(.group-slot) { min-height: 35px; }",
            "gridview.files > child > .item-cell.group-slot.heading-row { min-height: 17px; }",
            "columnview.files .group-slot .group-title, gridview.files .group-slot .group-title \
             { line-height: 20px; margin: -2px 0; }",
        ] {
            assert!(css.contains(rule), "{rule}");
        }
    }

    /// The selected sidebar row's 16-pixel accent bar stays centred on the
    /// row, 8 pixels down a 31-pixel row, 4 down Compact view's 23-pixel
    /// one, and further down the taller rows of larger text.
    ///
    /// parity: LOOK-014, VIEW-067
    #[test]
    fn the_selection_bar_stays_centred_on_the_sidebar_row() {
        let css = css_at(100);
        assert!(css.contains(".sidebar .pill { margin-top: 8px; }"));
        assert!(css.contains("window.compact-density .sidebar .pill { margin-top: 4px; }"));
        let larger = css_at(150);
        assert!(larger.contains(".sidebar .pill { margin-top: 13px; }"));
        assert!(larger.contains("window.compact-density .sidebar .pill { margin-top: 9px; }"));
    }

    /// parity: VIEW-044
    #[test]
    fn the_default_text_size_draws_13_pixel_text_and_30_pixel_rows() {
        let css = css_at(100);
        assert!(css.contains("window.ox { font-size: 13px; }"));
        assert!(css.contains(".statusbar { font-size: 11px; }"));
        assert!(css.contains("columnview.files > listview > row { min-height: 30px; }"));
        assert!(css.contains("gridview.files.icons-large > child { min-width: 96px; min-height: 144px; }"));
        assert!(css.contains("gridview.files.icons-56 > child { min-width: 56px; min-height: 104px; }"));
        assert!(
            css.contains("gridview.files.tiles > child > .item-cell:not(.group-slot) { min-height: 53px; }")
        );
        assert!(css
            .contains("gridview.files.content > child > .item-cell:not(.group-slot) { min-height: 35px; }"));
        assert!(
            css.contains("gridview.files > child > .item-cell.group-slot.heading-row { min-height: 17px; }")
        );
        assert!(css
            .contains("popover.ox-menu list > row, popover.menu.ox-menu modelbutton { min-height: 32px; }"));
        assert!(
            css.contains("popover.ox-menu > contents, popover.menu.ox-menu > contents { min-width: 256px; }")
        );
        assert!(css.contains("popover.ox-menu.compact list > row { min-height: 29px; }"));
        assert!(css.contains("popover.ox-menu.compact > contents { min-width: 274px; }"));
        assert!(css.contains("popover.ox-menu list.address-suggestions > row { min-height: 40px; }"));
    }

    /// Properties windows draw Windows 11's 9-point dialog text, 12 pixels
    /// at 100 % and growing with the text, under a selector that outranks
    /// the browser window's 13 pixels (`window.ox`); Folder Options keeps
    /// its own size.
    ///
    /// parity: PROP-001
    #[test]
    fn properties_windows_draw_windows_dialog_text() {
        let rule = "window.ox.ox-properties:not(.ox-folder-options)";
        assert!(css_at(100).contains(&format!("{rule} {{ font-size: 12px; }}")));
        assert!(css_at(200).contains(&format!("{rule} {{ font-size: 24px; }}")));
    }

    /// Every font size is a whole number of pixels at every text size: GTK
    /// 4.22's GPU renderers can cut Segoe UI's glyphs drawn at 12.5 pixels
    /// (issue #34). Settings' small grey text is 12 pixels and its titles
    /// 14 at 100%.
    ///
    /// parity: VIEW-044
    #[test]
    fn every_font_size_is_a_whole_pixel_at_every_text_size() {
        for percent in ox_core::settings::TEXT_SIZES {
            let css = css_at(percent);
            for rule in css.lines().filter(|rule| rule.contains("font-size:")) {
                let size = rule
                    .split("font-size: ")
                    .nth(1)
                    .and_then(|rest| rest.split("px").next())
                    .unwrap_or_else(|| panic!("a size in pixels: {rule}"));
                assert!(size.parse::<u32>().is_ok(), "{percent}%: {rule}");
            }
        }
        let css = css_at(100);
        assert!(css.contains(".settings .setting-description { font-size: 12px; }"));
        assert!(css.contains(".settings .setting-title { font-size: 14px; }"));
    }

    /// parity: VIEW-044
    #[test]
    fn larger_text_scales_fonts_and_rows() {
        let css = css_at(200);
        assert!(css.contains("window.ox { font-size: 26px; }"));
        assert!(css.contains("columnview.files > listview > row { min-height: 54px; }"));
    }

    /// The skin's heights stay at 100% and grow with larger text, as the
    /// `min-height` rules of style.css.
    ///
    /// parity: ACC-012
    #[test]
    fn controls_keep_their_heights_at_100_percent_and_grow_with_the_text() {
        let normal = css_at(100);
        let large = css_at(200);
        for (selector, at_100, at_200) in [
            (".sidebar listview.places > row", 31, 51),
            (".commandbar", 47, 72),
            ("columnview.files > header > button", 31, 55),
            (".statusbar", 29, 39),
            ("window.ox.ox-dialog entry", 33, 56),
            ("window.ox.ox-dialog button.dialog-button", 30, 54),
            (
                "window.ox.ox-dialog .dialog-actions button, window.ox.ox-dialog .sign-in-choices button",
                20,
                44,
            ),
            ("ox-dialog-layer .ox-dialog entry", 33, 56),
            (
                "window.ox ox-dialog-layer .ox-dialog .dialog-actions button",
                30,
                54,
            ),
            (
                "window.ox ox-dialog-frame.message-box .dialog-actions > button.message-box-button",
                30,
                54,
            ),
            (
                "window.ox ox-dialog-frame.message-box .message-box-caption",
                32,
                52,
            ),
        ] {
            assert!(
                normal.contains(&format!("{selector} {{ min-height: {at_100}px; }}")),
                "{selector}"
            );
            assert!(
                large.contains(&format!("{selector} {{ min-height: {at_200}px; }}")),
                "{selector}"
            );
        }
    }

    /// parity: VIEW-044
    #[test]
    fn the_title_bar_and_the_frame_band_grow_together() {
        let css = css_at(200);
        assert!(css.contains(".ox-titlebar { min-height: 62px; }"));
        assert!(css.contains("box-shadow: inset 0 65px @ox_title"));
    }

    #[test]
    fn every_rule_is_well_formed() {
        let css = css_at(125);
        for line in css.lines() {
            assert!(line.ends_with('}'), "{line}");
            assert_eq!(line.matches('{').count(), 1, "{line}");
        }
    }
}
