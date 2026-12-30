// SPDX-License-Identifier: AGPL-3.0-only
//! The This PC page.
//!
//! Draws This PC as Windows 11 File Explorer does: an item view of tiles
//! under collapsible group headers, with no page heading. Devices and
//! drives come first (Local Disk, then drives, devices and volumes to
//! connect), then Network locations, the saved network locations; a group
//! with nothing in it is left out. Quick access lives in the sidebar and on
//! Home, as Windows 11 moved it there. Network is listed like a folder
//! instead ([`super::loading`]).
//!
//! A tile looks like an item of the Tiles view (VIEW-071): a 48-pixel icon
//! left of the name and, once GIO has measured the drive, a thin capacity
//! bar, red when nearly full, and "N free of M". A saved location shows
//! the art of its sidebar row, on the network bar and crossed out while it
//! is not mounted (the owner's icon mapping, 2026-09-28), and is named as
//! Windows names a mapped drive.
//!
//! Tiles are selected with a click and the arrow keys, one group at a time,
//! and opened with a double-click or Enter ([`WindowAction::GoTo`], or
//! [`WindowAction::MountVolume`] for a volume); a middle-click opens a
//! folder in a background tab. A right-click, the Menu key or Shift+F10
//! opens the drive's menu ([`super::place_menus`]), and Alt+Enter its
//! Properties. A group heading's right-click, Menu key or Shift+F10
//! opens its menu, as Explorer's: Collapse group (or Expand group),
//! Expand all groups and Collapse all groups, the commands of a folder's
//! group headings (`group_headings.rs`). Select all (Ctrl+A), Select none
//! (Escape) and Invert selection act on the tiles of both groups, as in
//! Windows 11's This PC ([`change_tile_selection`]).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use ox_core::format;
use ox_core::location::{is_smb_location, split_location, LocationContext};
use ox_core::places::{NetworkKind, SavedShare};

use crate::folder_view::icon_size::{tiles_cell, CellSize, TILES_ICON};
use crate::icons::{self, Art, ArtImage, Connection, Icon};
use crate::locations::Page;
use crate::places::Places;
use crate::text_size::TextSize;
use crate::volumes::{MountControls, VolumeKind, VolumeRow, VolumeState};

use super::context_menu::{MENU_KEY, SHIFT_F10_KEY};
use super::folder_pane::FolderView;
use super::gestures;
use super::menu_popover::{MenuPopover, MenuStyle};
use super::place_menus::{classic_or_compact, popup_place_menu, PlaceMenu};
use super::selection_keys::SelectionChange;
use super::widget_tree::remove_children;
use super::window_action::WindowAction;
use super::BrowserWindow;

/// Share of used space from which the capacity bar turns red.
const NEARLY_FULL: f64 = 0.9;

/// The file system attributes a drive tile reads.
const CAPACITY_ATTRIBUTES: &str = "filesystem::size,filesystem::free";

/// Pixels between a tile's icon and its lines, as in the Tiles view.
const TILE_ICON_GAP: i32 = 10;
/// A tile's padding and margin across (8 and 2 on each side) and down
/// (8 and 1 on each side), as `gridview.files.tiles > child` has them.
const TILE_CHROME: (i32, i32) = (20, 18);
/// The chevron of a group header.
const CHEVRON: i32 = 16;
/// Most tiles a row of a group holds; the pane's width decides.
const MOST_TILES_PER_ROW: u32 = 32;
/// The class This PC's page carries, for its tighter padding.
const THIS_PC_CLASS: &str = "this-pc";
/// The class of a mounted drive's tile, which Copy copies when selected.
const DRIVE_TILE_CLASS: &str = "drive-tile";

/// How full a file system is, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Capacity {
    /// The file system's size; never zero.
    pub(super) size: u64,
    /// The space still free; at most `size`.
    pub(super) free: u64,
}

impl Capacity {
    /// The share of the file system in use, from 0 to 1.
    pub(super) fn used_share(self) -> f64 {
        #[expect(clippy::cast_precision_loss, reason = "a bar needs no byte precision")]
        let share = (self.size - self.free) as f64 / self.size as f64;
        share
    }

    /// Whether the bar turns red (`.capacity.full`).
    pub(super) fn is_nearly_full(self) -> bool {
        self.used_share() >= NEARLY_FULL
    }

    /// "N free of M", as Windows 11 says it under a drive.
    fn text(self, desktop_units: bool) -> String {
        let bytes = |value| {
            if desktop_units {
                glib::format_size(value).to_string()
            } else {
                format::pretty_bytes(value)
            }
        };
        let free = bytes(self.free);
        let size = bytes(self.size);
        ox_core::i18n::format_message("{free} free of {size}", &[("free", &free), ("size", &size)])
    }
}

fn label(text: &str, css_class: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .css_classes([css_class])
        .build()
}

/// How long a drive's measured capacity is reused before re-querying GIO.
const CAPACITY_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

thread_local! {
    static CAPACITY_CACHE: std::cell::RefCell<std::collections::HashMap<String, (Capacity, std::time::Instant)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Returns the recently measured capacity of `uri` without querying GIO.
pub(super) fn cached_capacity(uri: &str) -> Option<Capacity> {
    CAPACITY_CACHE.with_borrow(|cache| {
        cache
            .get(uri)
            .and_then(|(cap, at)| (at.elapsed() <= CAPACITY_CACHE_TTL).then_some(*cap))
    })
}

fn append_capacity_widgets(texts: &gtk::Box, capacity: Capacity, host_root: bool, with_text: bool) {
    let bar = capacity_bar(capacity);
    texts.append(&bar);
    if with_text {
        texts.append(&label(&capacity.text(host_root), "card-sub"));
    } else {
        bar.set_tooltip_text(Some(&capacity.text(host_root)));
    }
}

/// Adds a bar under `texts` once GIO has measured the file system at
/// `uri`, and "N free of M" as a line under it `with_text`, else as the
/// bar's tooltip. Never blocks: the tile or row is drawn first, and a fresh
/// cached measurement is painted immediately without re-querying slow disks.
pub(super) fn show_capacity(texts: &gtk::Box, uri: &str, with_text: bool) {
    let host_root = uri == "file:///" && ox_core::integration::Sandbox::detect().is_flatpak();
    let cached = CAPACITY_CACHE.with_borrow(|cache| {
        cache
            .get(uri)
            .and_then(|(cap, at)| (at.elapsed() <= CAPACITY_CACHE_TTL).then_some(*cap))
    });
    if let Some(capacity) = cached {
        append_capacity_widgets(texts, capacity, host_root, with_text);
        return;
    }
    let file = gio::File::for_uri(uri);
    let uri_key = uri.to_owned();
    // Held weakly until GIO answers, so measuring never keeps a tile that
    // was replaced meanwhile.
    let texts = texts.downgrade();
    glib::spawn_future_local(async move {
        let capacity = if host_root {
            gio::spawn_blocking(host_root_capacity).await.ok().flatten()
        } else {
            measure_capacity(&file).await
        };
        let Some(capacity) = capacity else {
            return;
        };
        CAPACITY_CACHE.with_borrow_mut(|cache| {
            cache.insert(uri_key, (capacity, std::time::Instant::now()));
        });
        // A tile replaced while GIO measured shows nothing.
        let Some(texts) = texts.upgrade() else {
            return;
        };
        append_capacity_widgets(&texts, capacity, host_root, with_text);
    });
}

/// Reads the real root's filesystem through GIO on the host. The
/// Flatpak root is a temporary mount and has unrelated capacity.
fn host_root_capacity() -> Option<Capacity> {
    let output = std::process::Command::new("flatpak-spawn")
        .args([
            "--host",
            "timeout",
            "5s",
            "gio",
            "info",
            "-f",
            "-a",
            CAPACITY_ATTRIBUTES,
            "/",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let data = std::str::from_utf8(&output.stdout).ok()?;
    let number = |key: &str| {
        data.lines()
            .find_map(|line| line.trim().strip_prefix(key)?.trim().parse::<u64>().ok())
    };
    let size = number("filesystem::size:")?;
    let free = number("filesystem::free:")?.min(size);
    (size > 0).then_some(Capacity { size, free })
}

/// How full the file system of `file` is, or `None` when GIO cannot tell
/// or it has no size (`if(m.total)` in app.js).
pub(super) async fn measure_capacity(file: &gio::File) -> Option<Capacity> {
    let filesystem = file
        .query_filesystem_info_future(CAPACITY_ATTRIBUTES, glib::Priority::LOW)
        .await
        .ok()?;
    let size = filesystem.attribute_uint64("filesystem::size");
    let free = filesystem.attribute_uint64("filesystem::free").min(size);
    (size > 0).then_some(Capacity { size, free })
}

/// The bar that shows how full a drive is, red when it is nearly full.
fn capacity_bar(capacity: Capacity) -> gtk::ProgressBar {
    let bar = gtk::ProgressBar::builder()
        .fraction(capacity.used_share())
        .css_classes(["capacity"])
        .build();
    if capacity.is_nearly_full() {
        bar.add_css_class("full");
    }
    bar
}

/// Stored as an affirmative exception so an existing profile starts folded.
pub(super) const QUICK_ACCESS_EXPANDED: &str = "thisPcQuickAccessExpanded";

/// The groups of This PC, in Windows 11's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    /// Local Disk, drives, devices and volumes.
    DevicesAndDrives,
    /// Pinned folders shared with the sidebar.
    QuickAccess,
    /// The saved network locations.
    NetworkLocations,
}

impl Group {
    fn title(self) -> &'static str {
        match self {
            Group::DevicesAndDrives => ox_core::i18n::gettext_static("Devices and drives"),
            Group::QuickAccess => ox_core::i18n::gettext_static("Quick access"),
            Group::NetworkLocations => ox_core::i18n::gettext_static("Network locations"),
        }
    }

    /// The class the page carries while the group is collapsed, so a
    /// collapsed group stays collapsed when This PC is drawn again.
    fn collapsed_class(self) -> &'static str {
        match self {
            Group::DevicesAndDrives => "drives-collapsed",
            Group::QuickAccess => "quick-access-collapsed",
            Group::NetworkLocations => "network-collapsed",
        }
    }

    /// The class of the group's header, which finds it again after a
    /// redraw.
    fn header_class(self) -> &'static str {
        match self {
            Group::DevicesAndDrives => "drives-header",
            Group::QuickAccess => "quick-access-header",
            Group::NetworkLocations => "network-header",
        }
    }

    const ALL: [Group; 3] = [
        Group::DevicesAndDrives,
        Group::QuickAccess,
        Group::NetworkLocations,
    ];
}

/// What opening a tile does: an action and its target.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Opening {
    action: WindowAction,
    target: String,
}

/// One tile of This PC and what it does.
struct Tile {
    child: gtk::FlowBoxChild,
    /// Double-click and Enter.
    open: Opening,
    /// The right-click menu.
    menu: PlaceMenu,
    /// The location Alt+Enter shows the Properties of, if it can.
    properties: Option<String>,
}

impl Tile {
    /// Runs `opening` from the tile.
    fn open(&self) {
        let target = self.open.target.to_variant();
        self.open.action.activate_from(&self.child, Some(&target));
    }

    /// Opens the tile's menu at `x`, `y` in the tile, in `style`.
    fn popup_menu(&self, x: f64, y: f64, style: MenuStyle) {
        popup_place_menu(&self.menu, &self.child, x, y, style);
    }

    /// The style the window's file list opens its right-click menu in,
    /// the classic one when `classic` asks for it (Shift held, or
    /// Shift+F10 with the Settings choice "Shift+F10 opens the classic
    /// menu" on).
    fn menu_style(&self, classic: bool) -> MenuStyle {
        if classic {
            return MenuStyle::Classic;
        }
        self.child
            .root()
            .and_downcast::<BrowserWindow>()
            .map_or(MenuStyle::Compact, |window| window.preferred_menu_style())
    }
}

/// An empty tile showing `icon` left of `name`, at the Tiles view's size,
/// and the box of lines beside the icon, for what the tile says under the
/// name.
///
/// The tile is named `key`, the location or volume it opens, which finds
/// it again after a redraw ([`Kept`]).
pub(super) fn tile_frame(
    icon: &impl IsA<gtk::Widget>,
    name: &str,
    key: &str,
    cell: CellSize,
) -> (gtk::FlowBoxChild, gtk::Box) {
    let lines = gtk::Box::new(gtk::Orientation::Vertical, 1);
    lines.set_valign(gtk::Align::Center);
    lines.set_hexpand(true);
    lines.add_css_class("tile-lines");
    lines.append(&label(name, "tile-name"));
    let content = gtk::Box::new(gtk::Orientation::Horizontal, TILE_ICON_GAP);
    icon.set_valign(gtk::Align::Center);
    content.append(icon);
    content.append(&lines);
    content.set_size_request(cell.width - TILE_CHROME.0, cell.height - TILE_CHROME.1);
    let child = gtk::FlowBoxChild::builder().child(&content).name(key).build();
    child.update_property(&[gtk::accessible::Property::Label(name)]);
    (child, lines)
}

/// Icon pixel size to use on This PC for a given `view`.
fn this_pc_icon_size(view: FolderView) -> i32 {
    match view {
        FolderView::Tiles => TILES_ICON,
        FolderView::Icons(size) => size.pixels().clamp(32, 144),
        FolderView::Compact | FolderView::Details => 20,
        FolderView::Content => 36,
    }
}

/// Builds a `FlowBoxChild` for a This PC item formatted according to `view`.
/// Returns `(child, extra_box)` where `extra_box` receives optional capacity
/// widgets or status subtitles (for `Tiles`, `Icons`, `Content`), or `None`
/// when `view` handles metadata via its own columns (`Details`, `Compact`).
fn item_frame(
    icon: &impl IsA<gtk::Widget>,
    name: &str,
    type_text: &str,
    subtitle: Option<&str>,
    capacity_uri: Option<&str>,
    key: &str,
    cell: CellSize,
    view: FolderView,
) -> gtk::FlowBoxChild {
    match view {
        FolderView::Tiles => {
            let (child, lines) = tile_frame(icon, name, key, cell);
            if let Some(uri) = capacity_uri {
                show_capacity(&lines, uri, true);
            } else if let Some(sub) = subtitle {
                lines.append(&label(sub, "card-sub"));
            }
            child
        }
        FolderView::Icons(size) => {
            let px = size.pixels().clamp(32, 144);
            let box_w = (px + 48).max(88);
            let content = gtk::Box::new(gtk::Orientation::Vertical, 3);
            content.set_halign(gtk::Align::Center);
            content.set_valign(gtk::Align::Start);
            content.set_size_request(box_w, -1);
            icon.set_halign(gtk::Align::Center);
            content.append(icon);
            let name_lbl = gtk::Label::builder()
                .label(name)
                .xalign(0.5)
                .justify(gtk::Justification::Center)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .lines(2)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["tile-name"])
                .build();
            content.append(&name_lbl);
            if let Some(uri) = capacity_uri {
                if px >= 48 {
                    let cap_box = gtk::Box::new(gtk::Orientation::Vertical, 1);
                    cap_box.set_hexpand(true);
                    show_capacity(&cap_box, uri, px >= 128);
                    content.append(&cap_box);
                }
            } else if let Some(sub) = subtitle.filter(|_| px >= 96) {
                let sub_lbl = label(sub, "card-sub");
                sub_lbl.set_xalign(0.5);
                content.append(&sub_lbl);
            }
            let child = gtk::FlowBoxChild::builder().child(&content).name(key).build();
            child.update_property(&[gtk::accessible::Property::Label(name)]);
            child
        }
        FolderView::Compact => {
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            content.set_size_request(200, 26);
            icon.set_valign(gtk::Align::Center);
            content.append(icon);
            let name_lbl = label(name, "tile-name");
            name_lbl.set_hexpand(true);
            name_lbl.set_valign(gtk::Align::Center);
            content.append(&name_lbl);
            let child = gtk::FlowBoxChild::builder().child(&content).name(key).build();
            child.update_property(&[gtk::accessible::Property::Label(name)]);
            child
        }
        FolderView::Details => {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_hexpand(true);

            let name_col = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            name_col.set_hexpand(true);
            name_col.set_size_request(200, -1);
            icon.set_valign(gtk::Align::Center);
            name_col.append(icon);
            let name_lbl = label(name, "tile-name");
            name_lbl.set_hexpand(true);
            name_lbl.set_valign(gtk::Align::Center);
            name_col.append(&name_lbl);
            row.append(&name_col);

            let type_lbl = label(type_text, "details-cell-muted");
            type_lbl.set_size_request(140, -1);
            type_lbl.set_valign(gtk::Align::Center);
            row.append(&type_lbl);

            let total_lbl = label("", "details-cell-muted");
            total_lbl.set_xalign(1.0);
            total_lbl.set_size_request(95, -1);
            total_lbl.set_valign(gtk::Align::Center);
            row.append(&total_lbl);

            let free_lbl = label(subtitle.unwrap_or(""), "details-cell-muted");
            free_lbl.set_xalign(1.0);
            free_lbl.set_size_request(110, -1);
            free_lbl.set_valign(gtk::Align::Center);
            row.append(&free_lbl);

            let bar_slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            bar_slot.set_size_request(88, -1);
            bar_slot.set_valign(gtk::Align::Center);
            row.append(&bar_slot);

            if let Some(uri) = capacity_uri {
                show_details_capacity(&total_lbl, &free_lbl, &bar_slot, uri);
            }

            let child = gtk::FlowBoxChild::builder().child(&row).name(key).build();
            child.update_property(&[gtk::accessible::Property::Label(name)]);
            child
        }
        FolderView::Content => {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_hexpand(true);
            icon.set_valign(gtk::Align::Center);
            row.append(icon);

            let left = gtk::Box::new(gtk::Orientation::Vertical, 2);
            left.set_hexpand(true);
            left.set_valign(gtk::Align::Center);
            left.append(&label(name, "tile-name"));
            left.append(&label(type_text, "card-sub"));
            row.append(&left);

            let right = gtk::Box::new(gtk::Orientation::Vertical, 2);
            right.set_valign(gtk::Align::Center);
            right.add_css_class("content-right");
            if let Some(uri) = capacity_uri {
                show_capacity(&right, uri, true);
            } else if let Some(sub) = subtitle {
                let sub_lbl = label(sub, "card-sub");
                sub_lbl.set_xalign(1.0);
                right.append(&sub_lbl);
            }
            row.append(&right);

            let child = gtk::FlowBoxChild::builder().child(&row).name(key).build();
            child.update_property(&[gtk::accessible::Property::Label(name)]);
            child
        }
    }
}

/// Populates Total size, Free space, and a compact bar in This PC Details view.
fn show_details_capacity(
    total_lbl: &gtk::Label,
    free_lbl: &gtk::Label,
    bar_slot: &gtk::Box,
    uri: &str,
) {
    let apply = |total_lbl: &gtk::Label,
                 free_lbl: &gtk::Label,
                 bar_slot: &gtk::Box,
                 capacity: Capacity,
                 host_root: bool| {
        let fmt = |v| {
            if host_root {
                glib::format_size(v).to_string()
            } else {
                format::pretty_bytes(v)
            }
        };
        total_lbl.set_text(&fmt(capacity.size));
        free_lbl.set_text(&fmt(capacity.free));
        let bar = capacity_bar(capacity);
        bar.set_hexpand(true);
        bar_slot.append(&bar);
    };
    let host_root = uri == "file:///" && ox_core::integration::Sandbox::detect().is_flatpak();
    if let Some(capacity) = cached_capacity(uri) {
        apply(total_lbl, free_lbl, bar_slot, capacity, host_root);
        return;
    }
    let file = gio::File::for_uri(uri);
    let uri_key = uri.to_owned();
    let total_w = total_lbl.downgrade();
    let free_w = free_lbl.downgrade();
    let bar_w = bar_slot.downgrade();
    glib::spawn_future_local(async move {
        let capacity = if host_root {
            gio::spawn_blocking(host_root_capacity).await.ok().flatten()
        } else {
            measure_capacity(&file).await
        };
        let Some(capacity) = capacity else { return };
        CAPACITY_CACHE.with_borrow_mut(|cache| {
            cache.insert(uri_key, (capacity, std::time::Instant::now()));
        });
        if let (Some(t), Some(f), Some(b)) = (total_w.upgrade(), free_w.upgrade(), bar_w.upgrade()) {
            apply(&t, &f, &b, capacity, host_root);
        }
    });
}

/// Column header bar shown at the top of This PC in Details view.
fn details_column_header() -> gtk::Box {
    let hdr = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    hdr.add_css_class("this-pc-details-header");

    let name = label(ox_core::i18n::gettext_static("Name"), "details-col");
    name.set_hexpand(true);
    name.set_size_request(200, -1);
    hdr.append(&name);

    let kind = label(ox_core::i18n::gettext_static("Type"), "details-col");
    kind.set_size_request(140, -1);
    hdr.append(&kind);

    let total = label(ox_core::i18n::gettext_static("Total size"), "details-col");
    total.set_xalign(1.0);
    total.set_size_request(95, -1);
    hdr.append(&total);

    let free = label(ox_core::i18n::gettext_static("Free space"), "details-col");
    free.set_xalign(1.0);
    free.set_size_request(110, -1);
    hdr.append(&free);

    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_size_request(88, -1);
    hdr.append(&spacer);

    hdr
}

/// A drive's tile: Local Disk, a drive, a device, or a volume to connect.
fn drive_tile(row: &VolumeRow, cell: CellSize, view: FolderView) -> Tile {
    let (glyph, type_text) = match row.kind {
        VolumeKind::Device => (Icon::Phone, ox_core::i18n::gettext_static("Device")),
        VolumeKind::Cloud => (Icon::Organization, ox_core::i18n::gettext_static("Cloud drive")),
        VolumeKind::Drive => (Icon::HardDrive, ox_core::i18n::gettext_static("Local Disk")),
    };
    let key = match &row.state {
        VolumeState::Mounted { uri, .. } => uri,
        VolumeState::Mountable { id } => id,
    };
    let icon_px = this_pc_icon_size(view);
    match &row.state {
        VolumeState::Mounted { uri, controls } => {
            let child = item_frame(
                &icons::image(glyph, icon_px),
                &row.label,
                type_text,
                None,
                Some(uri),
                key,
                cell,
                view,
            );
            gestures::open_folder_on_middle_click(&child, uri);
            // What Copy copies while the tile is selected, and what a drag
            // of it carries ([`drive_tile_at`]): a shortcut to the drive,
            // never its contents ([`super::drive_shortcuts`]).
            child.add_css_class(DRIVE_TILE_CLASS);
            Tile {
                child,
                open: Opening {
                    action: WindowAction::GoTo,
                    target: uri.clone(),
                },
                menu: PlaceMenu::Drive {
                    uri: uri.clone(),
                    kind: row.kind,
                    controls: *controls,
                },
                properties: Some(uri.clone()),
            }
        }
        VolumeState::Mountable { id } => {
            let child = item_frame(
                &icons::image(glyph, icon_px),
                &row.label,
                type_text,
                Some(ox_core::i18n::gettext_static("Click to connect")),
                None,
                key,
                cell,
                view,
            );
            Tile {
                child,
                open: Opening {
                    action: WindowAction::MountVolume,
                    target: id.clone(),
                },
                menu: PlaceMenu::Volume { id: id.clone() },
                properties: None,
            }
        }
    }
}

fn local_disk() -> VolumeRow {
    VolumeRow {
        label: ox_core::i18n::gettext_static("Local Disk").to_owned(),
        kind: VolumeKind::Drive,
        state: VolumeState::Mounted {
            uri: "file:///".to_owned(),
            controls: MountControls::FIXED,
        },
    }
}

/// A saved share's tile, as Windows 11 draws a mapped drive in This PC:
/// its name with its server and letter, and, while it is connected, how
/// full it is, else that it connects on open. Its address is its tooltip.
fn share_tile(share: &SavedShare, locations: &LocationContext, cell: CellSize, view: FolderView) -> Tile {
    let uri = &share.bookmark.uri;
    let art = ArtImage::new(saved_share_art(share), this_pc_icon_size(view));
    let name = share_card_name(&share.bookmark.label, uri);
    let child = item_frame(
        &art,
        &name,
        ox_core::i18n::gettext_static("Network Location"),
        (!share.is_connected).then_some(ox_core::i18n::gettext_static("Connect on open")),
        share.is_connected.then_some(uri.as_str()),
        uri,
        cell,
        view,
    );
    child.set_tooltip_text(Some(&locations.display_location(uri)));
    gestures::open_folder_on_middle_click(&child, uri);
    Tile {
        child,
        open: Opening {
            action: WindowAction::GoTo,
            target: uri.clone(),
        },
        menu: PlaceMenu::SavedShare { uri: uri.clone() },
        properties: share.is_connected.then(|| uri.clone()),
    }
}

/// A saved share's art: the share, or the drive its label maps it to, on
/// the network bar, crossed out while it is not mounted. The Network list
/// counts every saved location as a share, so the tile and the sidebar row
/// show the same.
fn saved_share_art(share: &SavedShare) -> Art {
    let connection = Connection::from_mounted(share.is_connected);
    Art::for_network_location(NetworkKind::Share, &share.bookmark.label, connection)
}

/// A saved share's name, as Windows 11 names a mapped drive in This PC:
/// its label, then its server, before the drive letter the label ends
/// with, if any, such as `Backup (\\fileserver) (S:)`. An SMB server is
/// written `\\server`, any other by its host name; a label that already
/// names the server is kept as it is.
pub(super) fn share_card_name(label: &str, uri: &str) -> String {
    let Some(host) = split_location(uri).ok().and_then(|parts| parts.hostname()) else {
        return label.to_owned();
    };
    let server = if is_smb_location(uri) {
        format!("\\\\{host}")
    } else {
        host
    };
    if label.contains(&format!("({server})")) {
        return label.to_owned();
    }
    let letter = label
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .filter(|(_, letter)| is_drive_letter(letter));
    match letter {
        Some((name, letter)) => format!("{name} ({server}) ({letter})"),
        None => format!("{label} ({server})"),
    }
}

/// Whether `text` is a drive letter as a label writes it, such as `S:`.
fn is_drive_letter(text: &str) -> bool {
    let mut characters = text.chars();
    matches!(
        (characters.next(), characters.next(), characters.next()),
        (Some(letter), Some(':'), None) if letter.is_ascii_alphabetic()
    )
}

/// "Devices and drives (3)": a group's title and how many tiles it holds,
/// as the details view heads its groups.
fn header_text(title: &str, count: usize) -> String {
    ox_core::i18n::format_message(
        "{title} ({count})",
        &[
            ("title", title),
            (
                "count",
                &format::group_digits(u64::try_from(count).unwrap_or(u64::MAX)),
            ),
        ],
    )
}

/// A group's header: a chevron, the title and count, and a line to the
/// right edge. Clicking it, Enter or Space collapses or expands `tiles`;
/// with the keyboard on it, Left collapses them and Right expands them, as
/// in Explorer ([`connect_header_keys`]).
fn group_header(page: &gtk::Box, group: Group, count: usize, tiles: &gtk::FlowBox) -> gtk::Button {
    let collapsed = page.has_css_class(group.collapsed_class());
    let chevron_of = |collapsed: bool| {
        if collapsed {
            Icon::ChevronRight16
        } else {
            Icon::ChevronDown16
        }
    };
    let chevron = icons::image(chevron_of(collapsed), CHEVRON);
    let title = gtk::Label::builder()
        .label(header_text(group.title(), count))
        .xalign(0.0)
        .css_classes(["group-title"])
        .build();
    let line = gtk::Separator::builder()
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.append(&chevron);
    row.append(&title);
    row.append(&line);
    // Not a Tab stop while its group is expanded, as in Explorer: Tab goes
    // to the tiles, and the arrows reach the header from its group's first
    // row ([`focus_header`]). A collapsed group's header is one, so the
    // keyboard can always come back to a page whose groups are collapsed.
    let header = gtk::Button::builder()
        .child(&row)
        .focusable(collapsed)
        .css_classes(["group-header", group.header_class()])
        .build();
    header.update_state(&[gtk::accessible::State::Expanded(Some(!collapsed))]);
    tiles.set_visible(!collapsed);
    header.connect_clicked(glib::clone!(
        #[weak]
        page,
        #[weak]
        tiles,
        move |header| {
            let collapse = tiles.is_visible();
            tiles.set_visible(!collapse);
            if collapse {
                page.add_css_class(group.collapsed_class());
            } else {
                page.remove_css_class(group.collapsed_class());
            }
            icons::set_icon(&chevron, chevron_of(collapse), CHEVRON);
            if collapse {
                header.set_focusable(true);
            } else if !header.has_focus() {
                header.set_focusable(false);
            }
            header.update_state(&[gtk::accessible::State::Expanded(Some(!collapse))]);
            if group == Group::QuickAccess {
                if let Some(window) = page.root().and_downcast::<BrowserWindow>() {
                    window.context().remember_change(Box::new(move |settings| {
                        settings
                            .set_home_folded(QUICK_ACCESS_EXPANDED, !collapse)
                            .map(|_| ())
                    }));
                }
            }
        }
    ));
    connect_header_keys(&header, tiles);
    connect_header_menu(&header, group, page);
    header
}

/// Opens a heading's menu for `group` of This PC drawn in `page`, at
/// `point` in `page`, in the right-click menu's style, or the classic one
/// when `classic` asks for it. It reads the group's state from `page`,
/// and hangs from the folder pane, both of which outlive a redraw of This
/// PC: a press in the other pane of a split tab makes that pane active,
/// which draws This PC again before the heading sees the press.
fn popup_heading_menu(page: &gtk::Box, group: Group, point: gtk::graphene::Point, classic: bool) {
    let style = if classic {
        MenuStyle::Classic
    } else {
        page.root()
            .and_downcast::<BrowserWindow>()
            .map_or(MenuStyle::Compact, |window| window.preferred_menu_style())
    };
    let owner = page
        .ancestor(super::folder_pane::FolderPane::static_type())
        .unwrap_or_else(|| page.clone().upcast());
    let point = page.compute_point(&owner, &point).unwrap_or(point);
    let collapsed = page.has_css_class(group.collapsed_class());
    if let Some(window) = page.root().and_downcast::<BrowserWindow>() {
        window.set_this_pc_menu_group(group.header_class());
    }
    // The folder view's heading menu, as Windows 11 words both
    // (`group_headings.rs`), with nothing below it.
    let entries = super::group_headings::this_pc_heading_entries(collapsed);
    let popover = MenuPopover::new(classic_or_compact(entries, style));
    popover.set_style_and_strip(style, Vec::new());
    popover.set_offset(0, 0);
    popover.set_position(gtk::PositionType::Bottom);
    popover.set_parent(&owner);
    #[expect(clippy::cast_possible_truncation, reason = "pointer positions are small")]
    let pointing_to = gtk::gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1);
    popover.set_pointing_to(Some(&pointing_to));
    popover.connect_closed(|popover| {
        let closed = popover.clone();
        glib::idle_add_local_once(move || closed.unparent());
    });
    popover.popup();
}

/// Where `gesture`'s press on `group`'s heading landed, in `page`: from
/// the heading it pressed
/// while that is still drawn there, else from the press's place in the
/// window, as This PC was drawn again under it.
fn press_point_in(
    page: &gtk::Box,
    group: Group,
    gesture: &gtk::GestureClick,
    x: f64,
    y: f64,
) -> Option<gtk::graphene::Point> {
    #[expect(clippy::cast_possible_truncation, reason = "pointer positions are small")]
    let at = gtk::graphene::Point::new(x as f32, y as f32);
    if let Some(header) = gesture.widget().filter(|header| header.is_ancestor(page)) {
        return header.compute_point(page, &at);
    }
    let native = page.native()?;
    if let Some((surface_x, surface_y)) = gesture.current_event().and_then(|event| event.position()) {
        let (offset_x, offset_y) = native.surface_transform();
        #[expect(clippy::cast_possible_truncation, reason = "pointer positions are small")]
        let in_native =
            gtk::graphene::Point::new((surface_x - offset_x) as f32, (surface_y - offset_y) as f32);
        return native.compute_point(page, &in_native);
    }
    // No event to read, as when a test emits the press: the group's
    // heading as drawn now, at the same place in it.
    let header =
        super::widget_tree::children(page).find(|child| child.has_css_class(group.header_class()))?;
    header.compute_point(page, &at)
}

/// Gives `header`, drawn in `page`, its menu: a right-click (Shift for the
/// classic style), opened on the press as a tile's menu is, the Menu key
/// and Shift+F10.
fn connect_header_menu(header: &gtk::Button, group: Group, page: &gtk::Box) {
    let right_click = gtk::GestureClick::new();
    right_click.set_button(gtk::gdk::BUTTON_SECONDARY);
    right_click.connect_pressed(glib::clone!(
        #[weak]
        page,
        move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let shift = gesture
                .current_event_state()
                .contains(gtk::gdk::ModifierType::SHIFT_MASK);
            if let Some(point) = press_point_in(&page, group, gesture, x, y) {
                popup_heading_menu(&page, group, point, shift);
            }
        }
    ));
    header.add_controller(right_click);
    let shortcuts = gtk::ShortcutController::new();
    for (key, shift_f10) in [(MENU_KEY, false), (SHIFT_F10_KEY, true)] {
        let action = gtk::CallbackAction::new(glib::clone!(
            #[weak]
            page,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |header, _| {
                #[expect(clippy::cast_precision_loss, reason = "a heading is a few pixels high")]
                let below = gtk::graphene::Point::new(24.0, header.height() as f32);
                let Some(point) = header.compute_point(&page, &below) else {
                    return glib::Propagation::Proceed;
                };
                let classic = shift_f10 && shift_f10_opens_classic(&page);
                popup_heading_menu(&page, group, point, classic);
                glib::Propagation::Stop
            }
        ));
        shortcuts.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string(key),
            Some(action),
        ));
    }
    header.add_controller(shortcuts);
}

/// Collapses or expands the groups of This PC drawn in `body`: the one
/// whose header carries the class `header`, or every one without it;
/// toggled, or as `collapse` says.
pub(super) fn collapse_groups(body: &gtk::Box, header: Option<&str>, collapse: Option<bool>) {
    let headers = super::widget_tree::children(body)
        .filter_map(|child| child.downcast::<gtk::Button>().ok())
        .filter(|child| child.has_css_class("group-header"))
        .filter(|child| header.is_none_or(|class| child.has_css_class(class)));
    for button in headers {
        let tiles = button.next_sibling().and_downcast::<gtk::FlowBox>();
        let expanded = tiles.is_some_and(|tiles| tiles.is_visible());
        if collapse.is_none_or(|collapse| collapse == expanded) {
            button.emit_clicked();
        }
    }
}

/// Gives `header` the keyboard. An expanded group's header is no Tab
/// stop, so it takes focus only while it has it.
fn focus_header(header: &gtk::Button) {
    header.set_focusable(true);
    header.grab_focus();
}

/// Selects `child` and gives it the keyboard, as the arrows do. The box
/// moves its own cursor, which the arrows and Enter start from, only when
/// the tile takes focus through its focus chain; a plain `grab_focus`
/// would leave the cursor behind.
fn focus_tile(child: &gtk::FlowBoxChild) {
    child.child_focus(gtk::DirectionType::TabForward);
}

/// The first or last tile of `flow`.
fn end_tile(flow: &gtk::FlowBox, last: bool) -> Option<gtk::FlowBoxChild> {
    let count = super::widget_tree::children(flow).count();
    let index = if last { count.checked_sub(1)? } else { 0 };
    flow.child_at_index(i32::try_from(index).ok()?)
}

/// The header after `flow`, of the next group.
fn next_header(flow: &gtk::FlowBox) -> Option<gtk::Button> {
    flow.next_sibling().and_downcast::<gtk::Button>()
}

/// Left collapses the group and Right expands it; Down goes to its first
/// tile, or past a collapsed group to the next header; Up goes to the
/// previous group's last tile, or its header while it is collapsed.
fn connect_header_keys(header: &gtk::Button, tiles: &gtk::FlowBox) {
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak]
        header,
        #[weak]
        tiles,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, modifiers| {
            if !modifiers.is_empty() {
                return glib::Propagation::Proceed;
            }
            let expanded = tiles.is_visible();
            match key {
                gtk::gdk::Key::Left if expanded => header.emit_clicked(),
                gtk::gdk::Key::Right if !expanded => header.emit_clicked(),
                gtk::gdk::Key::Left | gtk::gdk::Key::Right => {}
                gtk::gdk::Key::Down => {
                    if let Some(first) = end_tile(&tiles, false).filter(|_| expanded) {
                        focus_tile(&first);
                    } else if let Some(next) = next_header(&tiles) {
                        focus_header(&next);
                    }
                }
                gtk::gdk::Key::Up => {
                    let previous = header.prev_sibling().and_downcast::<gtk::FlowBox>();
                    if let Some(previous) = previous {
                        match end_tile(&previous, true).filter(|_| previous.is_visible()) {
                            Some(last) => focus_tile(&last),
                            None => {
                                if let Some(above) = previous.prev_sibling().and_downcast::<gtk::Button>() {
                                    focus_header(&above);
                                }
                            }
                        }
                    }
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        }
    ));
    header.add_controller(keys);
    // Out of the Tab order again once the keyboard leaves it, unless its
    // group is collapsed.
    let focus = gtk::EventControllerFocus::new();
    focus.connect_leave(glib::clone!(
        #[weak]
        tiles,
        move |focus| {
            if let Some(header) = focus.widget() {
                header.set_focusable(!tiles.is_visible());
            }
        }
    ));
    header.add_controller(focus);
}

/// Up from a group's first row goes to its header and Down from its last
/// row to the next group's header, as in Explorer; the box moves the
/// keyboard everywhere else.
fn connect_edge_keys(flow: &gtk::FlowBox) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(glib::clone!(
        #[weak]
        flow,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, modifiers| {
            let up = match key {
                gtk::gdk::Key::Up => true,
                gtk::gdk::Key::Down => false,
                _ => return glib::Propagation::Proceed,
            };
            if !modifiers.is_empty() {
                return glib::Propagation::Proceed;
            }
            let Some(focused) = flow.focus_child() else {
                return glib::Propagation::Proceed;
            };
            let Some(end) = end_tile(&flow, !up) else {
                return glib::Propagation::Proceed;
            };
            let row_of = |tile: &gtk::Widget| tile.compute_bounds(&flow).map(|bounds| bounds.y());
            if row_of(&focused) != row_of(end.upcast_ref()) {
                return glib::Propagation::Proceed;
            }
            let header = if up {
                flow.prev_sibling().and_downcast::<gtk::Button>()
            } else {
                next_header(&flow)
            };
            match header {
                Some(header) => {
                    focus_header(&header);
                    glib::Propagation::Stop
                }
                None => glib::Propagation::Proceed,
            }
        }
    ));
    flow.add_controller(keys);
}

/// The tile `child` is, among `tiles`.
fn tile_of<'a>(tiles: &'a [Tile], child: &gtk::FlowBoxChild) -> Option<&'a Tile> {
    tiles.iter().find(|tile| tile.child == *child)
}

/// The selected tile of `flow`, among `tiles`.
fn selected_tile<'a>(flow: &gtk::FlowBox, tiles: &'a [Tile]) -> Option<&'a Tile> {
    let child = flow.selected_children().into_iter().next()?;
    tile_of(tiles, &child)
}

/// Gives every tile its right-click menu, which selects it first, as
/// Explorer does.
fn connect_menus(flow: &gtk::FlowBox, tiles: &Rc<Vec<Tile>>) {
    for tile in tiles.iter() {
        let right_click = gtk::GestureClick::new();
        right_click.set_button(gtk::gdk::BUTTON_SECONDARY);
        right_click.connect_pressed(glib::clone!(
            #[weak]
            flow,
            #[weak]
            tiles,
            move |gesture, _, x, y| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                let Some(child) = gesture.widget().and_downcast::<gtk::FlowBoxChild>() else {
                    return;
                };
                // A tile already selected keeps the selection it is part
                // of, as in Explorer.
                if !child.is_selected() {
                    flow.unselect_all();
                    flow.select_child(&child);
                }
                focus_tile(&child);
                if let Some(tile) = tile_of(&tiles, &child) {
                    let shift = gesture
                        .current_event_state()
                        .contains(gtk::gdk::ModifierType::SHIFT_MASK);
                    tile.popup_menu(x, y, tile.menu_style(shift));
                }
            }
        ));
        tile.child.add_controller(right_click);
    }
}

/// Whether Shift+F10 opens the classic menu in the window `widget` is
/// in: the Settings choice "Shift+F10 opens the classic menu"; otherwise
/// it opens the right-click menu's style, as the Menu key does.
fn shift_f10_opens_classic(widget: &impl IsA<gtk::Widget>) -> bool {
    widget
        .root()
        .and_downcast::<BrowserWindow>()
        .is_some_and(|window| window.shift_f10_menu_style() == MenuStyle::Classic)
}

/// The Menu key and Shift+F10 open the selected tile's menu under it;
/// Alt+Enter opens its Properties.
fn connect_keys(flow: &gtk::FlowBox, tiles: &Rc<Vec<Tile>>) {
    let shortcuts = gtk::ShortcutController::new();
    for (key, shift_f10) in [(MENU_KEY, false), (SHIFT_F10_KEY, true)] {
        let menu = gtk::CallbackAction::new(glib::clone!(
            #[strong]
            tiles,
            move |flow, _| {
                let Some(flow) = flow.downcast_ref::<gtk::FlowBox>() else {
                    return glib::Propagation::Proceed;
                };
                let Some(tile) = selected_tile(flow, &tiles) else {
                    return glib::Propagation::Proceed;
                };
                let width = f64::from(tile.child.width());
                let height = f64::from(tile.child.height());
                let classic = shift_f10 && shift_f10_opens_classic(flow);
                tile.popup_menu(width / 2.0, height / 2.0, tile.menu_style(classic));
                glib::Propagation::Stop
            }
        ));
        let trigger = gtk::ShortcutTrigger::parse_string(key);
        shortcuts.add_shortcut(gtk::Shortcut::new(trigger, Some(menu)));
    }
    let properties = gtk::CallbackAction::new(glib::clone!(
        #[strong]
        tiles,
        move |flow, _| {
            let Some(flow) = flow.downcast_ref::<gtk::FlowBox>() else {
                return glib::Propagation::Proceed;
            };
            let Some((tile, uri)) =
                selected_tile(flow, &tiles).and_then(|tile| Some((tile, tile.properties.as_ref()?)))
            else {
                return glib::Propagation::Proceed;
            };
            WindowAction::PropertiesOf.activate_from(&tile.child, Some(&uri.to_variant()));
            glib::Propagation::Stop
        }
    ));
    for key in ["<Alt>Return", "<Alt>KP_Enter"] {
        let trigger = gtk::ShortcutTrigger::parse_string(key);
        shortcuts.add_shortcut(gtk::Shortcut::new(trigger, Some(properties.clone())));
    }
    flow.add_controller(shortcuts);
}

/// Adds `group`'s header and its `tiles` to `page`; a group without tiles
/// is left out, as Windows 11 leaves out an empty group.
fn tile_group(page: &gtk::Box, group: Group, tiles: Vec<Tile>, view: FolderView) {
    if tiles.is_empty() {
        return;
    }
    let single_column = matches!(view, FolderView::Details | FolderView::Content);
    let flow = gtk::FlowBox::builder()
        // Several tiles, for Select all and Invert selection; a click or
        // an arrow still selects one.
        .selection_mode(gtk::SelectionMode::Multiple)
        .activate_on_single_click(false)
        .homogeneous(!single_column)
        .min_children_per_line(1)
        .max_children_per_line(if single_column { 1 } else { MOST_TILES_PER_ROW })
        .column_spacing(0)
        .row_spacing(0)
        .valign(gtk::Align::Start)
        .css_classes(["drive-tiles"])
        .build();
    match view {
        FolderView::Tiles => {}
        FolderView::Icons(_) => flow.add_css_class("this-pc-icons"),
        FolderView::Compact => flow.add_css_class("this-pc-list"),
        FolderView::Details => flow.add_css_class("this-pc-details"),
        FolderView::Content => flow.add_css_class("this-pc-content"),
    }
    flow.update_property(&[gtk::accessible::Property::Label(group.title())]);
    page.append(&group_header(page, group, tiles.len(), &flow));
    page.append(&flow);
    for tile in &tiles {
        flow.append(&tile.child);
    }
    let tiles = Rc::new(tiles);
    // The tiles are held by the box's own handlers; their gestures hold
    // them weakly, so no tile keeps itself alive.
    flow.connect_child_activated(glib::clone!(
        #[strong]
        tiles,
        move |_, child| {
            if let Some(tile) = tile_of(&tiles, child) {
                tile.open();
            }
        }
    ));
    connect_menus(&flow, &tiles);
    connect_keys(&flow, &tiles);
    connect_edge_keys(&flow);
}

/// The tile boxes `page` shows, one per group.
fn tile_boxes(page: &gtk::Box) -> impl Iterator<Item = gtk::FlowBox> {
    super::widget_tree::children(page).filter_map(|child| child.downcast::<gtk::FlowBox>().ok())
}

/// The class This PC's page carries once its drive tiles can be dragged.
const DRIVE_DRAG_CLASS: &str = "drive-tiles-drag";

/// The class This PC's page carries once its rubber-band selection gesture is attached.
const RUBBER_BAND_CLASS: &str = "this-pc-rubber-band";

/// How far the pointer moves before a press on blank space on This PC becomes
/// a rubber-band selection rectangle.
const BAND_THRESHOLD: f64 = 4.0;

/// Active rubber-band drag state on This PC.
#[derive(Debug)]
struct LandingBand {
    start: (f64, f64),
    initial: std::collections::HashSet<String>,
    mode: super::rubber_band::BandMode,
    active: bool,
}

/// True when `(x, y)` on `page` is blank space (neither on a tile nor on a
/// group heading button), so dragging there starts a rubber-band selection.
fn is_landing_blank_space(page: &gtk::Box, x: f64, y: f64) -> bool {
    let Some(picked) = page.pick(x, y, gtk::PickFlags::DEFAULT) else {
        return true;
    };
    !std::iter::successors(Some(picked), WidgetExt::parent)
        .take_while(|widget| widget != page.upcast_ref::<gtk::Widget>())
        .any(|widget| {
            widget.is::<gtk::FlowBoxChild>()
                || (widget.is::<gtk::Button>() && widget.has_css_class("group-header"))
        })
}

/// Applies the rubber-band rectangle `rect` (in `page` coordinates) to every
/// visible tile across all This PC groups.
fn apply_landing_band(page: &gtk::Box, band: &LandingBand, rect: &gtk::graphene::Rect) {
    across_groups(|| {
        for flow in tile_boxes(page) {
            if !flow.is_visible() {
                continue;
            }
            for child in tiles_in(&flow) {
                if !child.is_visible() {
                    continue;
                }
                let touched = child
                    .compute_bounds(page)
                    .is_some_and(|bounds| bounds.intersection(rect).is_some());
                let key = child.widget_name();
                let was_selected = band.initial.contains(key.as_str());
                let should_select = match band.mode {
                    super::rubber_band::BandMode::Replace => touched,
                    super::rubber_band::BandMode::Add => was_selected || touched,
                    super::rubber_band::BandMode::Toggle => was_selected ^ touched,
                };
                if should_select != child.is_selected() {
                    if should_select {
                        flow.select_child(&child);
                    } else {
                        flow.unselect_child(&child);
                    }
                }
            }
        }
    });
}

/// Shows or hides the folder pane's rubber-band overlay for `rect` (in `page`
/// coordinates).
fn show_landing_band(page: &gtk::Box, rect: Option<&gtk::graphene::Rect>) {
    let Some(pane) = page
        .ancestor(super::folder_pane::FolderPane::static_type())
        .and_downcast::<super::folder_pane::FolderPane>()
    else {
        return;
    };
    let Some(rect) = rect else {
        pane.show_rubber_band(page.upcast_ref(), None);
        return;
    };
    if let Some(scroller) = page.ancestor(gtk::ScrolledWindow::static_type()) {
        if let Some(origin) = page.compute_point(&scroller, &rect.top_left()) {
            let mapped = gtk::graphene::Rect::new(origin.x(), origin.y(), rect.width(), rect.height());
            pane.show_rubber_band(&scroller, Some(&mapped));
            return;
        }
    }
    pane.show_rubber_band(page.upcast_ref(), Some(rect));
}

/// Lets dragging from blank space on This PC draw a rubber-band rectangle that
/// selects tiles across groups (and clicking blank space clear selection).
fn allow_rubber_band(page: &gtk::Box) {
    if page.has_css_class(RUBBER_BAND_CLASS) {
        return;
    }
    page.add_css_class(RUBBER_BAND_CLASS);
    let state: Rc<RefCell<Option<LandingBand>>> = Rc::default();
    let drag = gtk::GestureDrag::new();
    drag.set_button(gtk::gdk::BUTTON_PRIMARY);
    drag.set_propagation_phase(gtk::PropagationPhase::Capture);

    let begin_state = Rc::clone(&state);
    drag.connect_drag_begin(glib::clone!(
        #[weak]
        page,
        move |drag, x, y| {
            if !page.has_css_class(THIS_PC_CLASS) || !is_landing_blank_space(&page, x, y) {
                drag.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            let modifiers = drag.current_event_state();
            let mode = super::rubber_band::BandMode::from_modifiers(modifiers);
            let initial = tile_boxes(&page)
                .flat_map(|flow| flow.selected_children())
                .map(|child| child.widget_name().to_string())
                .collect();
            begin_state.replace(Some(LandingBand {
                start: (x, y),
                initial,
                mode,
                active: false,
            }));
        }
    ));

    let update_state = Rc::clone(&state);
    drag.connect_drag_update(glib::clone!(
        #[weak]
        page,
        move |drag, dx, dy| {
            let mut slot = update_state.borrow_mut();
            let Some(band) = slot.as_mut() else { return };
            if !band.active {
                if dx.hypot(dy) < BAND_THRESHOLD {
                    return;
                }
                band.active = true;
                drag.set_state(gtk::EventSequenceState::Claimed);
            }
            let (sx, sy) = band.start;
            let (ex, ey) = (sx + dx, sy + dy);
            #[expect(clippy::cast_possible_truncation, reason = "pixel coordinates")]
            let rect = gtk::graphene::Rect::new(
                sx.min(ex) as f32,
                sy.min(ey) as f32,
                (sx - ex).abs() as f32,
                (sy - ey).abs() as f32,
            );
            show_landing_band(&page, Some(&rect));
            apply_landing_band(&page, band, &rect);
        }
    ));

    let end_state = Rc::clone(&state);
    drag.connect_drag_end(glib::clone!(
        #[weak]
        page,
        move |_, _, _| {
            let ended = end_state.take();
            show_landing_band(&page, None);
            if let Some(band) = ended {
                if !band.active && band.mode == super::rubber_band::BandMode::Replace {
                    change_tile_selection(&page, SelectionChange::Clear);
                }
            }
        }
    ));

    let cancel_state = Rc::clone(&state);
    drag.connect_cancel(glib::clone!(
        #[weak]
        page,
        move |_, _| {
            cancel_state.take();
            show_landing_band(&page, None);
        }
    ));

    page.add_controller(drag);
}

/// The drive whose tile is at `x`, `y` of `page`, for a drag of it.
fn drive_tile_at(page: &gtk::Box, x: f64, y: f64) -> Option<String> {
    let picked = page.pick(x, y, gtk::PickFlags::DEFAULT)?;
    let tile = std::iter::successors(Some(picked), WidgetExt::parent)
        .take_while(|widget| widget != page.upcast_ref::<gtk::Widget>())
        .find(|widget| widget.has_css_class(DRIVE_TILE_CLASS))?;
    Some(tile.widget_name().to_string())
}

/// Lets `page`'s drive tiles be dragged, once for the page, which is
/// drawn again whenever a drive comes or goes.
fn allow_drive_drags(page: &gtk::Box) {
    if page.has_css_class(DRIVE_DRAG_CLASS) {
        return;
    }
    page.add_css_class(DRIVE_DRAG_CLASS);
    super::file_drag::attach_drive_tile_drag(page, drive_tile_at);
}

/// The drives whose tiles are selected on `page`, in order: what Copy
/// copies on This PC, for a paste to make a shortcut to each.
pub(super) fn selected_drives(page: &gtk::Box) -> Vec<String> {
    tile_boxes(page)
        .flat_map(|flow| flow.selected_children())
        .filter(|child| child.has_css_class(DRIVE_TILE_CLASS))
        .map(|child| child.widget_name().to_string())
        .collect()
}

/// The tiles of `flow`.
fn tiles_in(flow: &gtk::FlowBox) -> impl Iterator<Item = gtk::FlowBoxChild> {
    super::widget_tree::children(flow).filter_map(|child| child.downcast::<gtk::FlowBoxChild>().ok())
}

thread_local! {
    /// Set while a command selects tiles in more than one group at once.
    static ACROSS_GROUPS: Cell<bool> = const { Cell::new(false) };
}

/// Runs `select`, which selects tiles in more than one group, without one
/// group's selection clearing the others ([`select_one_group`]).
fn across_groups(select: impl FnOnce()) {
    ACROSS_GROUPS.set(true);
    select();
    ACROSS_GROUPS.set(false);
}

/// Selects every tile of This PC in `page`, none, or every tile that was
/// not selected, in both groups, as Windows 11's This PC does with Select
/// all, Select none and Invert selection. A collapsed group's tiles count
/// too. Whether `page` shows This PC.
pub(super) fn change_tile_selection(page: &gtk::Box, change: SelectionChange) -> bool {
    if !page.has_css_class(THIS_PC_CLASS) {
        return false;
    }
    across_groups(|| {
        for flow in tile_boxes(page) {
            match change {
                SelectionChange::All => flow.select_all(),
                SelectionChange::Clear => flow.unselect_all(),
                SelectionChange::Invert => {
                    for child in tiles_in(&flow) {
                        if child.is_selected() {
                            flow.unselect_child(&child);
                        } else {
                            flow.select_child(&child);
                        }
                    }
                }
            }
        }
    });
    true
}

/// A click or an arrow selects in one group at a time, as in one item
/// view: selecting a tile in one group clears the others. The window's
/// commands follow the selection, as Copy copies the selected drives.
fn select_one_group(page: &gtk::Box) {
    for flow in tile_boxes(page) {
        flow.connect_selected_children_changed(glib::clone!(
            #[weak]
            page,
            move |flow| {
                if let Some(window) = page.root().and_downcast::<BrowserWindow>() {
                    window.update_file_commands();
                    window.update_details_pane();
                }
                if ACROSS_GROUPS.get() || flow.selected_children().is_empty() {
                    return;
                }
                for other in tile_boxes(&page).filter(|other| other != flow) {
                    other.unselect_all();
                }
            }
        ));
    }
}

/// Where the keyboard was on This PC.
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeptFocus {
    /// On the tile with this key.
    Tile(String),
    /// On a group's header.
    Header(Group),
}

/// The selected tiles and the keyboard's place on This PC, read before it
/// is drawn again, as a drive coming or going does, and given back
/// afterwards.
#[derive(Debug, Default)]
struct Kept {
    selected: Vec<String>,
    focus: Option<KeptFocus>,
}

impl Kept {
    fn read(page: &gtk::Box) -> Self {
        let selected = tile_boxes(page)
            .flat_map(|flow| flow.selected_children())
            .map(|child| child.widget_name().to_string())
            .collect();
        let focused = page
            .root()
            .and_then(|root| root.focus())
            .filter(|focused| focused.is_ancestor(page));
        let focus = focused.and_then(|focused| {
            if let Some(tile) = focused.ancestor(gtk::FlowBoxChild::static_type()) {
                return Some(KeptFocus::Tile(tile.widget_name().to_string()));
            }
            let header = std::iter::successors(Some(focused), WidgetExt::parent)
                .find(|widget| widget.has_css_class("group-header"))?;
            let group = Group::ALL
                .into_iter()
                .find(|group| header.has_css_class(group.header_class()))?;
            Some(KeptFocus::Header(group))
        });
        Self { selected, focus }
    }

    /// The tile named `key` and its box, if the page still shows it.
    fn tile(page: &gtk::Box, key: &str) -> Option<(gtk::FlowBox, gtk::FlowBoxChild)> {
        tile_boxes(page).find_map(|flow| {
            let child = tiles_in(&flow).find(|child| child.widget_name() == key)?;
            Some((flow, child))
        })
    }

    fn restore(&self, page: &gtk::Box) {
        match &self.focus {
            Some(KeptFocus::Tile(key)) => {
                if let Some((_, child)) = Self::tile(page, key) {
                    focus_tile(&child);
                }
            }
            Some(KeptFocus::Header(group)) => {
                let header = super::widget_tree::children(page)
                    .find(|child| child.has_css_class(group.header_class()))
                    .and_downcast::<gtk::Button>();
                if let Some(header) = header {
                    focus_header(&header);
                }
            }
            None => {}
        }
        // Focusing a tile selects it alone, so the selection comes back
        // after the keyboard.
        across_groups(|| {
            for flow in tile_boxes(page) {
                flow.unselect_all();
            }
            for (flow, child) in self.selected.iter().filter_map(|key| Self::tile(page, key)) {
                flow.select_child(&child);
            }
        });
    }
}

fn this_pc(
    page: &gtk::Box,
    places: &Places,
    locations: &LocationContext,
    text_size: TextSize,
    icon_options: ox_core::settings::IconOptions,
    view: FolderView,
) {
    if view == FolderView::Details {
        page.append(&details_column_header());
    }
    let cell = tiles_cell(text_size);
    let icon_px = this_pc_icon_size(view);
    let pins = places
        .quick_access
        .iter()
        .map(|place| {
            let entry = super::sidebar::entries::place_entry(place, locations);
            let uri = &place.uri;
            let icon = ArtImage::new_for_pin(entry.icon, icon_px, uri, icon_options);
            let key = format!("pin:{uri}");
            let child = item_frame(
                &icon,
                &place.label,
                ox_core::i18n::gettext_static("File folder"),
                None,
                None,
                &key,
                cell,
                view,
            );
            child.set_tooltip_text(Some(&entry.tooltip));
            gestures::open_folder_on_middle_click(&child, uri);
            Tile {
                child,
                open: Opening {
                    action: WindowAction::GoTo,
                    target: uri.clone(),
                },
                menu: PlaceMenu::PinnedFolder { uri: uri.clone() },
                properties: Some(uri.clone()),
            }
        })
        .collect();
    tile_group(page, Group::QuickAccess, pins, view);
    let drives = std::iter::once(local_disk()).chain(places.drives.iter().cloned());
    let drive_tiles = drives.map(|row| drive_tile(&row, cell, view)).collect();
    tile_group(page, Group::DevicesAndDrives, drive_tiles, view);

    let share_tiles = places
        .saved_shares
        .iter()
        .map(|share| share_tile(share, locations, cell, view))
        .chain(
            places
                .cloud_volumes
                .iter()
                .map(|row| drive_tile(row, cell, view)),
        )
        .collect();
    tile_group(page, Group::NetworkLocations, share_tiles, view);
}

/// Draws `page` into `body`, replacing what it showed.
#[expect(clippy::too_many_arguments)]
pub(super) fn render(
    body: &gtk::Box,
    page: Page,
    places: &Places,
    locations: &LocationContext,
    text_size: TextSize,
    quick_access_expanded: bool,
    icon_options: ox_core::settings::IconOptions,
    view: FolderView,
) {
    // A redraw keeps the selected tile and the keyboard's place.
    let kept = Kept::read(body);
    remove_children(body);
    match page {
        Page::ThisPc => {
            body.add_css_class(THIS_PC_CLASS);
            allow_drive_drags(body);
            allow_rubber_band(body);
            if !body.has_css_class("quick-access-initialized") {
                body.add_css_class("quick-access-initialized");
                if !quick_access_expanded {
                    body.add_css_class(Group::QuickAccess.collapsed_class());
                }
            }
            this_pc(body, places, locations, text_size, icon_options, view);
            select_one_group(body);
            kept.restore(body);
        }
        // Network is listed like a folder; the Settings page replaces the
        // whole browsing area, landing pages included
        // (`super::settings_tab`). Neither draws anything here.
        // Home draws itself (`super::home_page`).
        Page::Home | Page::Network | Page::Settings => body.remove_css_class(THIS_PC_CLASS),
    }
}

/// The group titles `body` shows, without their counts, for tests.
#[cfg(test)]
pub(super) fn section_titles(body: &gtk::Box) -> Vec<String> {
    group_headers(body)
        .iter()
        .filter_map(|header| {
            let row = header.child()?;
            let title = row.first_child()?.next_sibling().and_downcast::<gtk::Label>()?;
            let text = title.text();
            let (title, _count) = text.rsplit_once(" (")?;
            Some(title.to_owned())
        })
        .collect()
}

/// The group headers `body` shows, for tests.
#[cfg(test)]
pub(super) fn group_headers(body: &gtk::Box) -> Vec<gtk::Button> {
    super::widget_tree::children(body)
        .filter_map(|child| child.downcast::<gtk::Button>().ok())
        .filter(|child| child.has_css_class("group-header"))
        .collect()
}

/// The tiles of each group `body` shows, for tests.
#[cfg(test)]
pub(super) fn tile_groups(body: &gtk::Box) -> Vec<(gtk::FlowBox, Vec<gtk::FlowBoxChild>)> {
    tile_boxes(body)
        .map(|flow| {
            let tiles = tiles_in(&flow).collect();
            (flow, tiles)
        })
        .collect()
}

#[cfg(test)]
mod rubber_band_tests {
    use super::*;
    use crate::test_support::harness::{wait_for_frames, Fixture, TestWindow};

    #[gtk::test]
    fn rubber_band_selects_and_toggles_tiles_on_this_pc() {
        let fixture = Fixture::standard();
        let test = TestWindow::open(&fixture.uri());
        test.window.navigate(Page::ThisPc.uri()).expect("This PC");
        wait_for_frames(&test.window, 3);
        let page = test.window.folder_pane().landing();
        assert!(page.has_css_class(RUBBER_BAND_CLASS));
        let groups = tile_groups(page);
        let (flow, tiles) = groups
            .iter()
            .find(|(flow, tiles)| flow.is_visible() && !tiles.is_empty())
            .expect("This PC has at least one visible tile group");
        let first = &tiles[0];
        let bounds = first.compute_bounds(page).expect("tile bounds");
        assert!(
            !is_landing_blank_space(
                page,
                f64::from(bounds.x() + bounds.width() / 2.0),
                f64::from(bounds.y() + bounds.height() / 2.0),
            ),
            "dragging from a tile itself is not blank space"
        );
        let band = LandingBand {
            start: (0.0, 0.0),
            initial: std::collections::HashSet::new(),
            mode: super::super::rubber_band::BandMode::Replace,
            active: true,
        };
        apply_landing_band(page, &band, &bounds);
        assert!(first.is_selected(), "rubber band selects touched tile");
        assert_eq!(flow.selected_children().len(), 1);

        // Add mode keeps initial selection even when the band no longer touches it.
        let far = gtk::graphene::Rect::new(0.0, 0.0, 1.0, 1.0);
        let add = LandingBand {
            start: (0.0, 0.0),
            initial: [first.widget_name().to_string()].into_iter().collect(),
            mode: super::super::rubber_band::BandMode::Add,
            active: true,
        };
        apply_landing_band(page, &add, &far);
        assert!(
            first.is_selected(),
            "Shift rubber band preserves initial selection"
        );

        // Toggle mode unselects the already-selected tile.
        let toggle = LandingBand {
            start: (0.0, 0.0),
            initial: [first.widget_name().to_string()].into_iter().collect(),
            mode: super::super::rubber_band::BandMode::Toggle,
            active: true,
        };
        apply_landing_band(page, &toggle, &bounds);
        assert!(!first.is_selected(), "Ctrl rubber band toggles selection");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::harness::descendants;
    use crate::test_support::mounted_volume;

    /// The texts of `widget`, in order.
    fn texts_of(widget: &impl IsA<gtk::Widget>) -> Vec<String> {
        let labels = descendants::<gtk::Label>(widget);
        labels.iter().map(|label| label.text().to_string()).collect()
    }

    /// Local Disk comes first, then each drive and device by name; a
    /// volume says "Click to connect" and mounts when opened.
    ///
    /// parity: HOME-003
    #[gtk::test]
    fn drive_tiles_name_each_drive_and_a_volume_connects_when_opened() {
        let volume = VolumeRow {
            label: "Backup".into(),
            kind: VolumeKind::Drive,
            state: VolumeState::Mountable { id: "uuid-1".into() },
        };
        let rows = [
            local_disk(),
            mounted_volume("USB", "file:///media/u/USB", VolumeKind::Drive),
            mounted_volume("Pixel 7", "mtp://[usb:001,010]/", VolumeKind::Device),
            volume,
        ];
        let cell = tiles_cell(TextSize::from_percent(100));
        let tiles: Vec<Tile> = rows
            .iter()
            .map(|row| drive_tile(row, cell, FolderView::Tiles))
            .collect();

        let first_lines: Vec<Vec<String>> = tiles.iter().map(|tile| texts_of(&tile.child)).collect();
        assert_eq!(
            first_lines,
            [
                vec!["Local Disk"],
                vec!["USB"],
                vec!["Pixel 7"],
                vec!["Backup", "Click to connect"],
            ]
        );
        let mount = tiles.last().expect("the volume's tile");
        assert_eq!(
            mount.open,
            Opening {
                action: WindowAction::MountVolume,
                target: "uuid-1".into()
            }
        );
        assert_eq!(mount.properties, None);
    }

    #[test]
    fn the_capacity_bar_turns_red_from_ninety_percent_used() {
        let nearly_full = Capacity { size: 100, free: 10 };
        let roomy = Capacity { size: 100, free: 11 };
        assert!(nearly_full.is_nearly_full());
        assert!(!roomy.is_nearly_full());
        assert!((roomy.used_share() - 0.89).abs() < f64::EPSILON);
    }

    #[test]
    fn the_capacity_line_says_how_much_is_free_of_the_size() {
        let capacity = Capacity {
            size: 2048,
            free: 1024,
        };
        let free = format::pretty_bytes(1024);
        let size = format::pretty_bytes(2048);
        assert_eq!(capacity.text(false), format!("{free} free of {size}"));
    }
}
