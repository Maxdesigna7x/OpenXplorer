// SPDX-License-Identifier: AGPL-3.0-only
//! What each details column says about an item, and its tooltip.
//!
//! A folder's Size shows its measured size once measured; before that it
//! says how many items the folder holds (VIEW-037), as Dolphin's
//! "Number of items" does, counted off the main thread for folders on
//! this computer ([`count_items`]) and kept with the item. Date created,
//! File extension, Owner and Permissions are the columns the header's
//! menu adds (VIEW-033).

use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gio, glib};
use ox_core::format::{self, DateStyle};
use ox_core::search::display_path;

use crate::folder_view::cells::{CellOwners, CellTooltip};
use crate::folder_view::item::FileItem;
use crate::folder_view::sorting::SortColumn;
use crate::thumbnails::Slots;

/// How many folders are counted at a time.
const COUNTING_AT_ONCE: usize = 2;

thread_local! {
    static COUNTING: Rc<Slots> = Rc::new(Slots::new(COUNTING_AT_ONCE));
}

/// The text `column` shows for `item`. A folder shows its measured size
/// once measured, else its item count once counted, else nothing; a file
/// shows whole kilobytes, as Windows Explorer's Size column does, and
/// nothing when its size is unknown (app.js wrote `prettyBytes`).
pub(crate) fn cell_text(column: SortColumn, item: &FileItem, dates: DateStyle) -> String {
    let entry = item.entry();
    match column {
        SortColumn::Name => entry.name.clone(),
        SortColumn::Modified => format::column_date_text(entry.modified, dates),
        SortColumn::Created => entry
            .meta
            .created
            .map(|created| format::column_date_text(Some(created), dates))
            .unwrap_or_default(),
        SortColumn::FolderPath => item.folder_path().text.clone(),
        SortColumn::OriginalLocation => item.original_location().text.clone(),
        SortColumn::Deleted => format::column_date_text(entry.trash_deletion_date, dates),
        SortColumn::Type => entry.type_label.to_string(),
        SortColumn::Size => match (item.folder_size(), item.item_count()) {
            (Some(measured), _) => measured.size_text(),
            (None, Some(count)) => item_count_text(count),
            (None, None) if entry.is_dir => String::new(),
            // Whole kilobytes, as Windows Explorer's Size column.
            (None, None) => format::column_size_text(item.file_size()),
        },
        SortColumn::Extension => extension_of(item).to_owned(),
        SortColumn::Owner => entry.meta.owner.as_deref().unwrap_or_default().to_owned(),
        SortColumn::Permissions => entry
            .meta
            .permissions
            .map(|bits| {
                permissions_text(
                    bits | if entry.is_dir {
                        0o040_000
                    } else if entry.is_symlink {
                        0o120_000
                    } else {
                        0o100_000
                    },
                )
            })
            .unwrap_or_default(),
    }
}

/// What `column` shows for `item` in a view whose folders say how many
/// items they hold while `counts_items`: [`cell_text`], but a count kept
/// from before shows only while they do. Turning item counts off empties
/// a counted folder's Size at once, and turning them back on shows the
/// count again without counting twice (VIEW-037).
pub(crate) fn shown_cell_text(
    column: SortColumn,
    item: &FileItem,
    dates: DateStyle,
    counts_items: bool,
) -> String {
    let hides_count = column == SortColumn::Size
        && !counts_items
        && item.folder_size().is_none()
        && item.item_count().is_some();
    if hides_count {
        String::new()
    } else {
        cell_text(column, item, dates)
    }
}

/// The tooltip of `column`'s cell for `item` in place of the row's
/// (`renderRows` in app.js): a search result's full path in Folder path,
/// how a measured folder size was counted in Size, else none.
pub(super) fn cell_tooltip(column: SortColumn) -> CellTooltip {
    match column {
        SortColumn::FolderPath => |item| Some(display_path(&item.entry().uri)),
        SortColumn::Size => |item| item.folder_size().map(|measured| measured.cell_tooltip()),
        SortColumn::OriginalLocation => |item| {
            item.entry()
                .trash_orig_path
                .as_ref()
                .map(|path| path.display().to_string())
        },
        _ => |_| None,
    }
}

/// "1 item" or "12 items".
pub(crate) fn item_count_text(count: u32) -> String {
    if count == 1 {
        "1 item".to_owned()
    } else {
        let count = ox_core::format::group_digits(u64::from(count));
        ox_core::i18n::format_message("{count} items", &[("count", &count)])
    }
}

/// A file's extension without the dot, as typed; empty for a folder, a
/// name without one, or a hidden file's leading dot.
pub(crate) fn extension_of(item: &FileItem) -> &str {
    let entry = item.entry();
    if entry.is_dir {
        return "";
    }
    match entry.name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => extension,
        _ => "",
    }
}

/// `drwxr-xr-x`, as `ls -l` and Dolphin's Permissions column write the
/// bits of `mode`.
pub(crate) fn permissions_text(mode: u32) -> String {
    let kind = match mode & 0o170_000 {
        0o040_000 => 'd',
        0o120_000 => 'l',
        _ => '-',
    };
    let bits = (0..9).rev().map(|bit| {
        let letter = ['x', 'w', 'r'][bit % 3];
        if mode & (1 << bit) != 0 {
            letter
        } else {
            '-'
        }
    });
    std::iter::once(kind).chain(bits).collect()
}

/// Counts the items of the folder `item` that `label`, a Size cell,
/// shows, when `owners` count items and it was neither counted nor
/// measured. The count shows once known, if the cell still shows the
/// folder; a cell that shows another item by the time a count could
/// start is skipped, as a row scrolled away is.
pub(super) fn request_item_count(label: &gtk::Inscription, item: &FileItem, owners: &Rc<CellOwners>) {
    let entry = item.entry();
    let wanted = owners.counts_items()
        && entry.is_dir
        && entry.uri.starts_with("file:")
        && item.folder_size().is_none()
        && item.item_count().is_none();
    if !wanted {
        return;
    }
    let (label, item, owners) = (label.downgrade(), item.clone(), Rc::downgrade(owners));
    glib::spawn_future_local(async move {
        let shows_item = || {
            let (Some(label), Some(owners)) = (label.upgrade(), owners.upgrade()) else {
                return None;
            };
            (owners.item_of(&label).as_ref() == Some(&item)).then_some(label)
        };
        let _slot = COUNTING.with(Rc::clone).take().await;
        if shows_item().is_none() {
            return;
        }
        // A cell this one replaced may have counted the folder meanwhile;
        // the count still shows here.
        if item.item_count().is_none() {
            let uri = item.entry().uri.clone();
            let Ok(Some(count)) = gio::spawn_blocking(move || count_items(&uri)).await else {
                return;
            };
            item.set_item_count(count);
        }
        let Some(owners) = owners.upgrade() else {
            return;
        };
        if let Some(label) = shows_item() {
            let counts_items = owners.counts_items();
            label.set_text(Some(&shown_cell_text(
                SortColumn::Size,
                &item,
                DateStyle::Absolute,
                counts_items,
            )));
        }
    });
}

/// How many items the local folder at `uri` holds, hidden ones left
/// out as the views leave them out by default; `None` where it is not on
/// this computer or cannot be read. Blocks: run it off the main thread.
pub(crate) fn count_items(uri: &str) -> Option<u32> {
    let path = gio::File::for_uri(uri).path()?;
    let names = std::fs::read_dir(path).ok()?;
    let shown = names
        .filter_map(Result::ok)
        .filter(|entry| !entry.file_name().as_encoded_bytes().starts_with(b"."))
        .count();
    Some(u32::try_from(shown).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder's Size says how many items it holds.
    ///
    /// parity: VIEW-037
    #[gtk::test]
    fn a_folder_size_counts_its_items() {
        let folder = tempfile::tempdir().expect("a folder");
        for name in ["a.txt", "b.txt", ".hidden"] {
            std::fs::write(folder.path().join(name), b"x").expect("a file");
        }
        let uri = gtk::gio::File::for_path(folder.path()).uri();
        let mut entry = crate::test_support::file_entry("Projects");
        entry.is_dir = true;
        let item = FileItem::new(entry);
        assert_eq!(cell_text(SortColumn::Size, &item, DateStyle::Absolute), "");

        item.set_item_count(count_items(&uri).expect("a local folder"));

        assert_eq!(cell_text(SortColumn::Size, &item, DateStyle::Absolute), "2 items");
        assert_eq!(
            shown_cell_text(SortColumn::Size, &item, DateStyle::Absolute, false),
            "",
            "a count shows only while folders count their items"
        );
        assert_eq!(
            shown_cell_text(SortColumn::Size, &item, DateStyle::Absolute, true),
            "2 items"
        );
        assert_eq!(permissions_text(0o040_755), "drwxr-xr-x");
    }
}
