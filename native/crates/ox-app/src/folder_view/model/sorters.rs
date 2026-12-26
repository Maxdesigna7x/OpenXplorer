// SPDX-License-Identifier: AGPL-3.0-only
//! The sorters of the folder model: folders first, a further sort key
//! (VIEW-019), the details column, names as the tie-break, and the groups
//! (VIEW-022) the items are sorted into first.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;

use crate::folder_view::groups::{self, Group, GroupClocks, Grouping};
use crate::folder_view::item::FileItem;
use crate::folder_view::sort_roles::{extension, SortBy, SortRole};
use crate::folder_view::sorting::{self, SortColumn, SortDirection, SortKey};

/// The item a folder model hands to its filter or sorters.
pub(super) fn as_item(object: &glib::Object) -> &FileItem {
    object
        .downcast_ref::<FileItem>()
        .expect("folder models hold FileItems")
}

/// Compares two items by one column, without folders-first or tie-breaks.
/// Sizes that are not known, and folders never measured, count as 0, as
/// in app.js.
pub(super) fn compare_column(column: SortColumn, a: &FileItem, b: &FileItem) -> Ordering {
    match column {
        SortColumn::Name => a.sort_name().key.natural_cmp(b.sort_name().key),
        SortColumn::Modified => a.entry().modified.cmp(&b.entry().modified),
        SortColumn::FolderPath => a.folder_path().key.natural_cmp(&b.folder_path().key),
        SortColumn::OriginalLocation => {
            let (a, b) = (a.original_location(), b.original_location());
            a.key.natural_cmp(&b.key)
        }
        SortColumn::Deleted => a.entry().trash_deletion_date.cmp(&b.entry().trash_deletion_date),
        SortColumn::Type => a.type_sort_key().natural_cmp(b.type_sort_key()),
        SortColumn::Size => a.sort_size().cmp(&b.sort_size()),
        SortColumn::Created => SortRole::Created.compare(a, b),
        SortColumn::Extension => SortRole::Extension.compare(a, b),
        SortColumn::Owner => SortRole::Owner.compare(a, b),
        SortColumn::Permissions => SortRole::Permissions.compare(a, b),
    }
}

/// The sorter a details column uses; the column view applies the
/// direction.
pub(crate) fn column_sorter(column: SortColumn) -> gtk::CustomSorter {
    gtk::CustomSorter::new(move |a, b| {
        let order = compare_column(column, as_item(a), as_item(b));
        order.into()
    })
}

/// How the model sorts beyond the details view's column: folders first or
/// not, a further sort key (VIEW-019) and groups (VIEW-022).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SortOptions {
    pub(super) folders_first: bool,
    pub(super) role: Option<(SortRole, SortDirection)>,
    pub(super) grouping: Option<(Grouping, GroupClocks)>,
}

impl Default for SortOptions {
    fn default() -> Self {
        Self {
            folders_first: true,
            role: None,
            grouping: None,
        }
    }
}

/// Shared with the sorters' callbacks, which GTK calls with no access to
/// the model.
pub(super) type SharedOptions = Rc<Cell<SortOptions>>;

/// Lists folders before files while folders-first is on.
fn compare_folders(a: &FileItem, b: &FileItem, options: &SortOptions) -> Ordering {
    if !options.folders_first {
        return Ordering::Equal;
    }
    b.entry().is_dir.cmp(&a.entry().is_dir)
}

/// Compares two items in full: folders first, then a further sort key while
/// one is chosen, else `column_sorter`, then names ascending as a tie-break.
///
/// Used by expanded sub-folders in [`crate::folder_view::tree::FolderTree`].
pub(super) fn item_sorter(options: &SharedOptions, column_sorter: gtk::Sorter) -> gtk::CustomSorter {
    let options = Rc::clone(options);
    gtk::CustomSorter::new(move |a, b| {
        let options = options.get();
        let (item_a, item_b) = (as_item(a), as_item(b));
        let folder_order = compare_folders(item_a, item_b, &options);
        if folder_order != Ordering::Equal {
            return folder_order.into();
        }
        if let Some((role, role_direction)) = options.role {
            let role_order = role.compare(item_a, item_b);
            if role_order != Ordering::Equal {
                return directed(role_order, role_direction).into();
            }
        } else {
            let column_order = column_sorter.compare(a, b);
            if column_order != gtk::Ordering::Equal {
                return column_order;
            }
        }
        sorting::compare_names(item_a.sort_name(), item_b.sort_name()).into()
    })
}

/// Everything the folder's own items are sorted by.
#[derive(Debug, Clone, Default)]
pub(super) struct SortRules {
    pub(super) options: SharedOptions,
    /// The details view's sorted columns, the one chosen last first: GTK
    /// keeps the earlier ones to break its ties.
    pub(super) columns: Rc<RefCell<Vec<(SortColumn, SortDirection)>>>,
}

impl SortRules {
    /// The keys the items are sorted by, first to last, before their
    /// names.
    fn keys(&self) -> Vec<(SortBy, SortDirection)> {
        if let Some((role, direction)) = self.options.get().role {
            return vec![(SortBy::Role(role), direction)];
        }
        let columns = self.columns.borrow();
        columns
            .iter()
            .map(|(column, direction)| (SortBy::Column(*column), *direction))
            .collect()
    }
}

/// Compares two items as [`sort`] orders them: by their groups, folders
/// first, then the sort keys, then names ascending.
pub(super) fn compare(a: &FileItem, b: &FileItem, rules: &SortRules) -> Ordering {
    let options = rules.options.get();
    let by_group = options.grouping.map_or(Ordering::Equal, |(grouping, clocks)| {
        let a = a.group_in(grouping, &clocks);
        let b = b.group_in(grouping, &clocks);
        groups::compare_groups(grouping, &a, &b)
    });
    by_group
        .then_with(|| compare_folders(a, b, &options))
        .then_with(|| {
            let mut orders = rules.keys().into_iter().map(|(by, direction)| {
                let order = match by {
                    SortBy::Column(column) => compare_column(column, a, b),
                    SortBy::Role(role) => role.compare(a, b),
                };
                directed(order, direction)
            });
            orders
                .find(|order| *order != Ordering::Equal)
                .unwrap_or(Ordering::Equal)
        })
        .then_with(|| sorting::compare_names(a.sort_name(), b.sort_name()))
}

/// What one item sorts by, worked out once for a sort.
struct Record<'a> {
    /// Its group's place among the groups, then folders before files.
    place: (u32, bool),
    /// The first sort key, when it is a number.
    first: i128,
    name: &'a [u8],
    raw_name: &'a str,
    /// Where the item was.
    index: usize,
}

/// A sort key after the first, by where the items were.
enum Key {
    Numbers(Vec<i128>),
    Names(SortDirection),
}

/// Sorts `items` by `rules`, as [`compare`] compares them; items that
/// compare equal keep their order. Gives the first and last position whose
/// item changed, or `None` when they were in order.
pub(super) fn sort(items: &mut [FileItem], rules: &SortRules) -> Option<(usize, usize)> {
    let order = order_of(items, rules);
    let moved = |(position, from): (usize, &usize)| position != *from;
    let first = order.iter().enumerate().position(moved)?;
    let last = order.iter().enumerate().rposition(moved)?;
    // Moved by swaps, which leave the items' reference counts alone.
    for position in first..=last {
        let mut from = order[position];
        while from < position {
            from = order[from];
        }
        items.swap(position, from);
    }
    Some((first, last))
}

/// Where the items of `items` are now, in the order they sort.
fn order_of(items: &[FileItem], rules: &SortRules) -> Vec<usize> {
    let options = rules.options.get();
    let places = options
        .grouping
        .map(|(grouping, clocks)| group_places(items, grouping, &clocks));
    let mut keys: Vec<Key> = rules
        .keys()
        .into_iter()
        .map(|(by, direction)| sort_key(items, by, direction))
        .collect();
    let first = match keys.first_mut() {
        Some(Key::Numbers(numbers)) => {
            let numbers = std::mem::take(numbers);
            keys.remove(0);
            numbers
        }
        _ => Vec::new(),
    };
    let mut records: Vec<Record<'_>> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let is_file = !item.entry().is_dir;
            let name = item.sort_name();
            Record {
                place: (
                    places.as_ref().map_or(0, |places| places[index]),
                    options.folders_first && is_file,
                ),
                first: first.get(index).copied().unwrap_or_default(),
                name: name.key.as_bytes(),
                raw_name: name.name,
                index,
            }
        })
        .collect();
    records.sort_by(|a, b| {
        let by_first = a.place.cmp(&b.place).then(a.first.cmp(&b.first));
        by_first
            .then_with(|| {
                let mut orders = keys.iter().map(|key| match key {
                    Key::Numbers(numbers) => numbers[a.index].cmp(&numbers[b.index]),
                    Key::Names(direction) => directed(a.name.cmp(b.name), *direction),
                });
                orders
                    .find(|order| *order != Ordering::Equal)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| a.name.cmp(b.name).then_with(|| a.raw_name.cmp(b.raw_name)))
    });
    records.iter().map(|record| record.index).collect()
}

/// The place of each item's group among the groups of `items`.
fn group_places(items: &[FileItem], grouping: Grouping, clocks: &GroupClocks) -> Vec<u32> {
    let of_items: Vec<Group> = items.iter().map(|item| item.group_in(grouping, clocks)).collect();
    let mut places: HashMap<&Group, u32> = HashMap::new();
    for group in &of_items {
        places.entry(group).or_default();
    }
    let mut groups: Vec<&Group> = places.keys().copied().collect();
    groups.sort_by(|a, b| groups::compare_groups(grouping, a, b));
    let mut place = 0;
    for (index, group) in groups.iter().enumerate() {
        let follows =
            index > 0 && groups::compare_groups(grouping, groups[index - 1], group) != Ordering::Equal;
        place += u32::from(follows);
        places.insert(group, place);
    }
    of_items.iter().map(|group| places[group]).collect()
}

/// What each of `items` sorts by under `by`, as numbers that order as the
/// items do in `direction`; names are compared as they are.
fn sort_key(items: &[FileItem], by: SortBy, direction: SortDirection) -> Key {
    /// `None` before every time and count.
    fn known<T: Into<i128>>(value: Option<T>) -> i128 {
        value.map_or(i128::MIN, Into::into)
    }
    let numbers = |number: &dyn Fn(&FileItem) -> i128| items.iter().map(number).collect::<Vec<i128>>();
    let by_key = |key: &dyn Fn(&FileItem) -> SortKey| ranks(&items.iter().map(key).collect::<Vec<_>>());
    let by_text = |text: &dyn for<'a> Fn(&'a FileItem) -> Option<&'a str>| {
        let texts: Vec<Option<&str>> = items.iter().map(text).collect();
        text_ranks(&texts)
    };
    let mut numbers = match by {
        SortBy::Column(SortColumn::Name) => return Key::Names(direction),
        SortBy::Column(SortColumn::Modified) => numbers(&|item| known(item.entry().modified)),
        SortBy::Column(SortColumn::Size) => numbers(&|item| item.sort_size().into()),
        SortBy::Column(SortColumn::Deleted) => numbers(&|item| known(item.entry().trash_deletion_date)),
        SortBy::Column(SortColumn::Type) => by_text(&|item| Some(&item.entry().type_label)),
        SortBy::Column(SortColumn::FolderPath) => by_key(&|item| item.folder_path().key.clone()),
        SortBy::Column(SortColumn::OriginalLocation) => by_key(&|item| item.original_location().key.clone()),
        SortBy::Column(SortColumn::Created) | SortBy::Role(SortRole::Created) => {
            numbers(&|item| known(item.entry().meta.created))
        }
        SortBy::Role(SortRole::Accessed) => numbers(&|item| known(item.entry().meta.accessed)),
        SortBy::Column(SortColumn::Permissions) | SortBy::Role(SortRole::Permissions) => {
            numbers(&|item| known(item.entry().meta.permissions))
        }
        SortBy::Column(SortColumn::Extension) | SortBy::Role(SortRole::Extension) => by_text(&|item| {
            let entry = item.entry();
            extension(&entry.name, entry.is_dir)
        }),
        SortBy::Column(SortColumn::Owner) | SortBy::Role(SortRole::Owner) => {
            by_text(&|item| item.entry().meta.owner.as_deref())
        }
        SortBy::Role(SortRole::Group) => by_text(&|item| item.entry().meta.group.as_deref()),
        SortBy::Role(SortRole::LinkTarget) => by_text(&|item| item.entry().meta.link_target.as_deref()),
    };
    if direction == SortDirection::Descending {
        for number in &mut numbers {
            *number = !*number;
        }
    }
    Key::Numbers(numbers)
}

/// The place of each value among the values, equal ones sharing one.
fn ranks<T: Ord>(values: &[T]) -> Vec<i128> {
    let mut ordered: Vec<&T> = values.iter().collect();
    ordered.sort_unstable();
    ordered.dedup();
    let rank = |value: &T| ordered.binary_search(&value).unwrap_or_default();
    values.iter().map(|value| as_number(rank(value))).collect()
}

/// The place of each text among the texts in natural order; `None` before
/// all of them. A folder has few owners, types and extensions, so each
/// text's key is worked out once.
fn text_ranks(texts: &[Option<&str>]) -> Vec<i128> {
    let mut places: HashMap<Option<&str>, i128> = HashMap::new();
    for text in texts {
        places.entry(*text).or_default();
    }
    let distinct: Vec<Option<&str>> = places.keys().copied().collect();
    let keys: Vec<Option<SortKey>> = distinct.iter().map(|text| text.map(SortKey::new)).collect();
    for (text, rank) in distinct.into_iter().zip(ranks(&keys)) {
        places.insert(text, rank);
    }
    texts.iter().map(|text| places[text]).collect()
}

fn as_number(place: usize) -> i128 {
    i128::try_from(place).unwrap_or(i128::MAX)
}

/// `order` for an ascending sort, reversed for a descending one.
fn directed(order: Ordering, direction: SortDirection) -> Ordering {
    match direction {
        SortDirection::Ascending => order,
        SortDirection::Descending => order.reverse(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::file_entry;

    /// Sizes sort by value; folders never measured and files of unknown
    /// size count as 0.
    ///
    /// parity: VIEW-015
    #[gtk::test]
    fn unmeasured_folders_and_unknown_sizes_sort_as_nothing() {
        let mut big = file_entry("big.bin");
        big.size = Some(10);
        let big = FileItem::new(big);
        let folder = FileItem::new(crate::test_support::folder_entry("Photos"));
        let unknown = FileItem::new(file_entry("unknown.bin"));
        assert_eq!(compare_column(SortColumn::Size, &folder, &big), Ordering::Less);
        assert_eq!(compare_column(SortColumn::Size, &unknown, &big), Ordering::Less);
        assert_eq!(
            compare_column(SortColumn::Size, &folder, &unknown),
            Ordering::Equal
        );
    }

    /// Sorting what the items sort by gives the order comparing the items
    /// gives, whatever they are sorted and grouped by.
    ///
    /// parity: VIEW-015, VIEW-019, VIEW-022
    #[gtk::test]
    fn items_sort_as_they_compare() {
        use ox_core::grouping::GroupBy;

        let clocks = GroupClocks::now().expect("a clock");
        let items: Vec<FileItem> = (0..120_u64)
            .map(|number| {
                let kind = ["txt", "PNG", "pdf", "tar.gz", ""][usize::try_from(number % 5).unwrap()];
                let name = format!(
                    "{} {}.{kind}",
                    ["file", "File", "é", "_a"][usize::try_from(number % 4).unwrap()],
                    number % 13
                );
                let mut entry = if number % 7 == 0 {
                    crate::test_support::folder_entry(&name)
                } else {
                    file_entry(&name)
                };
                entry.uri = format!("file:///tmp/{}/{number}", number % 3);
                entry.modified = (number % 6 != 0).then_some(1_700_000_000 - (number % 9) * 5_000_000);
                entry.size = (number % 8 != 0).then_some((number % 10) * 100_000);
                entry.meta.created = (number % 4 != 0).then_some(1_600_000_000 + (number % 11) * 1000);
                entry.meta.owner = (number % 5 != 0).then(|| format!("user {}", number % 12));
                entry.meta.permissions = Some(0o600 + u32::try_from(number % 3).unwrap());
                FileItem::new(entry)
            })
            .collect();
        let rules = SortRules::default();
        let check = |what: &str| {
            let mut sorted = items.clone();
            sort(&mut sorted, &rules);
            let mut expected = items.clone();
            expected.sort_by(|a, b| compare(a, b, &rules));
            assert!(sorted == expected, "{what}");
        };
        let directions = [SortDirection::Ascending, SortDirection::Descending];
        for direction in directions {
            for column in SortColumn::ALL {
                for (other, folders_first) in [(SortColumn::Name, true), (SortColumn::Size, false)] {
                    rules
                        .columns
                        .replace(vec![(column, direction), (other, directions[1])]);
                    rules.options.set(SortOptions {
                        folders_first,
                        ..SortOptions::default()
                    });
                    check(column.as_str());
                }
            }
            for role in SortRole::ALL {
                rules.options.set(SortOptions {
                    role: Some((role, direction)),
                    ..SortOptions::default()
                });
                check(role.as_str());
            }
            let sort = crate::folder_view::sort_roles::SortState {
                by: SortBy::Column(SortColumn::Size),
                direction,
            };
            for by in [
                GroupBy::SortKey,
                GroupBy::Name,
                GroupBy::Type,
                GroupBy::Modified,
                GroupBy::Size,
            ] {
                rules.options.set(SortOptions {
                    grouping: Grouping::of(by, sort).map(|grouping| (grouping, clocks)),
                    ..SortOptions::default()
                });
                check(by.as_str());
            }
        }
    }
}
