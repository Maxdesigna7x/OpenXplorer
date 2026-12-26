// SPDX-License-Identifier: AGPL-3.0-only
//! Sort order of the file list: the sortable columns, the direction and
//! natural ordering of names.
//!
//! Ports the comparison in `filtered()` in `v2.0.0:desktop/ui/app.js`. Folders
//! sort first, then the chosen column. Name keys ignore case and combining
//! accents and compare ASCII digit runs by value ("file 2" before
//! "file 10"). Unlike the web interface's `Intl.Collator`, this ordering is
//! locale-independent. Ties fall back to ascending raw names.

use std::cmp::Ordering;

/// A sortable column of the details view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SortColumn {
    /// Display name in natural order.
    Name,
    /// Modification timestamp.
    Modified,
    /// The folder a search result is in, shown instead of Date modified
    /// while searching (VIEW-042).
    FolderPath,
    /// The folder a Recycle Bin item was deleted from, shown in the
    /// Recycle Bin instead of Date modified (VIEW-062).
    OriginalLocation,
    /// When a Recycle Bin item was deleted (VIEW-062).
    Deleted,
    /// Human-readable content type.
    Type,
    /// File size in bytes.
    Size,
    /// Creation timestamp; this and the next three are offered by the
    /// header's menu (VIEW-033).
    Created,
    /// The file extension.
    Extension,
    /// The owner's name.
    Owner,
    /// The permission bits.
    Permissions,
}

impl SortColumn {
    /// Every column, in display order. A folder shows Date modified, a
    /// search Folder path (`columnFields` in app.js) and the Recycle Bin
    /// Original location and Date deleted, in the same place, as Windows
    /// File Explorer and Dolphin do.
    pub(crate) const ALL: [SortColumn; 11] = [
        SortColumn::Name,
        SortColumn::Modified,
        SortColumn::FolderPath,
        SortColumn::OriginalLocation,
        SortColumn::Deleted,
        SortColumn::Type,
        SortColumn::Size,
        SortColumn::Created,
        SortColumn::Extension,
        SortColumn::Owner,
        SortColumn::Permissions,
    ];

    /// The columns the header's menu shows and hides; Name and Folder
    /// path always show where they apply.
    pub(crate) const CHOOSABLE: [SortColumn; 7] = [
        SortColumn::Modified,
        SortColumn::Created,
        SortColumn::Type,
        SortColumn::Size,
        SortColumn::Extension,
        SortColumn::Owner,
        SortColumn::Permissions,
    ];

    /// The columns the Sort menu offers, as app.js's Sort menu does; a
    /// search sorts by Folder path through its column title.
    pub(crate) const IN_SORT_MENU: [SortColumn; 4] = [
        SortColumn::Name,
        SortColumn::Modified,
        SortColumn::Type,
        SortColumn::Size,
    ];

    /// Key used in action targets (`win.sort::modified`), as in app.js.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            SortColumn::Name => "name",
            SortColumn::Modified => "modified",
            SortColumn::FolderPath => "parentUri",
            SortColumn::OriginalLocation => "originalLocation",
            SortColumn::Deleted => "deleted",
            SortColumn::Type => "type",
            SortColumn::Size => "size",
            SortColumn::Created => "created",
            SortColumn::Extension => "extension",
            SortColumn::Owner => "owner",
            SortColumn::Permissions => "permissions",
        }
    }

    /// The column for an action target key.
    pub(crate) fn from_key(key: &str) -> Option<SortColumn> {
        Self::ALL.into_iter().find(|column| column.as_str() == key)
    }

    /// Column header and Sort menu label.
    pub(crate) fn label(self) -> &'static str {
        match self {
            SortColumn::Name => ox_core::i18n::gettext_static("Name"),
            SortColumn::Modified => ox_core::i18n::gettext_static("Date modified"),
            SortColumn::FolderPath => ox_core::i18n::gettext_static("Folder path"),
            SortColumn::OriginalLocation => ox_core::i18n::gettext_static("Original location"),
            SortColumn::Deleted => ox_core::i18n::gettext_static("Date deleted"),
            SortColumn::Type => ox_core::i18n::gettext_static("Type"),
            SortColumn::Size => ox_core::i18n::gettext_static("Size"),
            SortColumn::Created => ox_core::i18n::gettext_static("Date created"),
            SortColumn::Extension => ox_core::i18n::gettext_static("File extension"),
            SortColumn::Owner => ox_core::i18n::gettext_static("Owner"),
            SortColumn::Permissions => ox_core::i18n::gettext_static("Permissions"),
        }
    }
}

/// Which way the chosen column sorts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SortDirection {
    /// A to Z, oldest first, smallest first.
    Ascending,
    /// Z to A, newest first, largest first.
    Descending,
}

impl SortDirection {
    /// Both directions, ascending first.
    pub(crate) const ALL: [SortDirection; 2] = [SortDirection::Ascending, SortDirection::Descending];

    /// Key used in action targets (`win.direction::descending`).
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            SortDirection::Ascending => "ascending",
            SortDirection::Descending => "descending",
        }
    }

    /// The direction for an action target key.
    pub(crate) fn from_key(key: &str) -> Option<SortDirection> {
        Self::ALL.into_iter().find(|direction| direction.as_str() == key)
    }

    /// CSS class of the column title sorted this way, from which
    /// `resources/skin/folder-views.css` draws its chevron, up for
    /// ascending.
    pub(crate) const fn css_class(self) -> &'static str {
        match self {
            SortDirection::Ascending => "sort-ascending",
            SortDirection::Descending => "sort-descending",
        }
    }

    /// GTK's sort type for this direction.
    pub(crate) fn to_sort_type(self) -> gtk::SortType {
        match self {
            SortDirection::Ascending => gtk::SortType::Ascending,
            SortDirection::Descending => gtk::SortType::Descending,
        }
    }

    /// The direction of GTK's sort type. GTK's enum is open, so anything
    /// but descending counts as ascending.
    pub(crate) fn from_sort_type(sort_type: gtk::SortType) -> SortDirection {
        match sort_type {
            gtk::SortType::Descending => SortDirection::Descending,
            _ => SortDirection::Ascending,
        }
    }
}

/// What the details view sorts by: a column and the way it sorts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SortOrder {
    /// The column whose values order the items.
    pub column: SortColumn,
    /// Which way that column orders them.
    pub direction: SortDirection,
}

impl SortOrder {
    /// Name ascending: how a new window sorts, and what an unsorted view
    /// reports.
    pub(crate) const DEFAULT: SortOrder = SortOrder {
        column: SortColumn::Name,
        direction: SortDirection::Ascending,
    };
}

/// A name or type label folded for natural ordering: decomposed, with
/// combining accents removed and lower-cased, then written so that its
/// bytes order as its text does.
///
/// Items compute their keys once, so sorting a large folder does not fold
/// every name on every comparison, and comparing two keys is comparing
/// their bytes. In natural order runs of ASCII digits compare by numeric
/// value, punctuation sorts before digits and digits before letters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct SortKey(Box<[u8]>);

impl SortKey {
    /// The key of `text`.
    pub(crate) fn new(text: &str) -> Self {
        // A few bytes more for the length of each run of digits.
        let mut key = Vec::with_capacity(text.len() + 8);
        // ASCII is already decomposed and has no combining marks.
        if text.is_ascii() {
            write_ordered_ascii(text.as_bytes(), &mut key);
        } else {
            write_ordered(&folded(text), &mut key);
        }
        Self(key.into_boxed_slice())
    }

    /// Compares two keys in natural order.
    pub(crate) fn natural_cmp(&self, other: &SortKey) -> Ordering {
        self.0.cmp(&other.0)
    }

    /// The bytes that order as the text does.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// `text` decomposed, without combining accents and in lower case.
fn folded(text: &str) -> String {
    let decomposed = glib::normalize(text, glib::NormalizeMode::Default);
    decomposed
        .chars()
        .filter(|character| !is_combining_mark(*character))
        .flat_map(char::to_lowercase)
        .collect()
}

/// A display name with its [`SortKey`], borrowed from an item.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SortName<'a> {
    /// The folded name.
    pub key: &'a SortKey,
    /// The name as shown.
    pub name: &'a str,
}

/// Orders two names: natural order of their keys, then the raw names so the
/// order is total and stable.
pub(crate) fn compare_names(a: SortName<'_>, b: SortName<'_>) -> Ordering {
    a.key.natural_cmp(b.key).then_with(|| a.name.cmp(b.name))
}

/// True for the combining accents that [`SortKey::new`] drops once a name
/// is decomposed.
fn is_combining_mark(character: char) -> bool {
    matches!(
        u32::from(character),
        0x0300..=0x036f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff | 0xfe20..=0xfe2f
    )
}

/// Starts punctuation that is not ASCII in a [`SortKey`]; ASCII
/// punctuation takes the 66 bytes below, and ASCII letters their own.
const ORDERED_PUNCTUATION: u8 = 0x42;
/// Starts a run of ASCII digits.
const ORDERED_NUMBER: u8 = 0x43;
/// Starts a numeric character that is not an ASCII digit.
const ORDERED_DIGIT: u8 = 0x44;
/// Starts a letter that is not ASCII.
const ORDERED_LETTER: u8 = 0x7b;

/// Appends `text`, folded, to `key` so that keys order by their bytes as
/// the texts do character by character: by [`CharClass`], then by code
/// point, with each run of ASCII digits as one number.
fn write_ordered(text: &str, key: &mut Vec<u8>) {
    let mut rest = text;
    while let Some(character) = rest.chars().next() {
        if character.is_ascii_digit() {
            write_number(take_digits(&mut rest).as_bytes(), key);
            continue;
        }
        rest = &rest[character.len_utf8()..];
        let start = match (CharClass::of(character), u8::try_from(character)) {
            (_, Ok(byte @ b'a'..=b'z')) => {
                key.push(byte);
                continue;
            }
            (_, Ok(byte)) if byte.is_ascii() => {
                key.push(ordered_punctuation(byte));
                continue;
            }
            (CharClass::Punctuation, _) => ORDERED_PUNCTUATION,
            (CharClass::Digit, _) => ORDERED_DIGIT,
            (CharClass::Letter, _) => ORDERED_LETTER,
        };
        key.push(start);
        // UTF-8 orders as the code points it encodes.
        key.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
    }
}

/// [`write_ordered`] for ASCII `text`, folding it on the way: most names
/// are ASCII, and every name of a folder is written when it is listed.
fn write_ordered_ascii(text: &[u8], key: &mut Vec<u8>) {
    let mut rest = text;
    while let [byte, after @ ..] = rest {
        match byte {
            b'0'..=b'9' => {
                let end = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
                write_number(&rest[..end], key);
                rest = &rest[end..];
                continue;
            }
            b'a'..=b'z' => key.push(*byte),
            b'A'..=b'Z' => key.push(byte.to_ascii_lowercase()),
            _ => key.push(ordered_punctuation(*byte)),
        }
        rest = after;
    }
}

/// The place of an ASCII character that is neither a digit nor a lower
/// case letter among those that are not: below [`ORDERED_PUNCTUATION`].
fn ordered_punctuation(byte: u8) -> u8 {
    match byte {
        0..=b'/' => byte,
        // Without the ten digits, and the upper case letters a folded text
        // never holds.
        b':'..=b'Z' => byte - 10,
        b'['..=b'`' => byte - 10 - 26,
        _ => byte - 10 - 26 - 26,
    }
}

/// Appends the number `digits` writes: how many digits it has without
/// leading zeros, then those digits, so a longer number orders after a
/// shorter one.
fn write_number(digits: &[u8], key: &mut Vec<u8>) {
    let zeros = digits.iter().take_while(|digit| **digit == b'0').count();
    let digits = &digits[zeros..];
    key.push(ORDERED_NUMBER);
    let mut length = digits.len();
    while length >= usize::from(u8::MAX) {
        key.push(u8::MAX);
        length -= usize::from(u8::MAX);
    }
    key.push(u8::try_from(length).unwrap_or(u8::MAX));
    key.extend_from_slice(digits);
}

/// Borrows the leading ASCII digit run and advances `text` past it.
fn take_digits<'a>(text: &mut &'a str) -> &'a str {
    let end = text.bytes().take_while(u8::is_ascii_digit).count();
    let (digits, remaining) = text.split_at(end);
    *text = remaining;
    digits
}

/// The classes natural order ranks characters by, first to last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CharClass {
    /// Punctuation, spaces and every other character that is neither a
    /// digit nor a letter.
    Punctuation,
    /// Numeric characters, including those outside ASCII.
    Digit,
    /// Alphabetic characters.
    Letter,
}

impl CharClass {
    /// The class of `character`.
    fn of(character: char) -> CharClass {
        if character.is_numeric() {
            CharClass::Digit
        } else if character.is_alphabetic() {
            CharClass::Letter
        } else {
            CharClass::Punctuation
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `names` in the order the Name column sorts them ascending.
    fn sorted(names: &[&str]) -> Vec<String> {
        let mut keyed: Vec<(SortKey, &str)> = names.iter().map(|name| (SortKey::new(name), *name)).collect();
        keyed.sort_by(|(a_key, a_name), (b_key, b_name)| {
            let a = SortName {
                key: a_key,
                name: a_name,
            };
            let b = SortName {
                key: b_key,
                name: b_name,
            };
            compare_names(a, b)
        });
        keyed.into_iter().map(|(_, name)| name.to_owned()).collect()
    }

    /// parity: VIEW-015
    #[test]
    fn digit_runs_compare_by_value() {
        assert_eq!(
            sorted(&["file 10.txt", "file 2.txt", "file 1.txt"]),
            ["file 1.txt", "file 2.txt", "file 10.txt"]
        );
    }

    /// parity: VIEW-015
    #[test]
    fn case_is_ignored() {
        assert_eq!(
            sorted(&["cherry", "Banana", "apple"]),
            ["apple", "Banana", "cherry"]
        );
    }

    /// parity: VIEW-015
    #[test]
    fn accents_are_ignored() {
        assert_eq!(sorted(&["ezra", "école", "eagle"]), ["eagle", "école", "ezra"]);
    }

    /// parity: VIEW-015
    #[test]
    fn punctuation_sorts_before_digits_and_letters() {
        assert_eq!(
            sorted(&["abc", "0 notes", "_scripts"]),
            ["_scripts", "0 notes", "abc"]
        );
    }

    /// parity: VIEW-015
    #[test]
    fn long_numbers_do_not_overflow() {
        let big = "photo 123456789012345678901234567890.jpg";
        assert_eq!(sorted(&[big, "photo 9.jpg"]), ["photo 9.jpg", big]);
    }

    /// parity: VIEW-015
    #[test]
    fn equal_keys_fall_back_to_the_raw_name() {
        assert_eq!(sorted(&["a1", "a01"]), ["a01", "a1"]);
        assert_eq!(sorted(&["Report", "report"]), ["Report", "report"]);
    }

    #[test]
    fn numeric_runs_preserve_unicode_boundaries_and_following_text() {
        assert_eq!(
            sorted(&["a1β10", "a2β1", "a1β02", "a10β1", "a01β2", "a1β3"]),
            ["a01β2", "a1β02", "a1β3", "a1β10", "a2β1", "a10β1"]
        );
        assert_eq!(
            sorted(&["a00β", "a0", "a000", "a00"]),
            ["a0", "a00", "a000", "a00β"]
        );
        assert_eq!(sorted(&["é2", "é10", "é", "é1"]), ["é", "é1", "é2", "é10"]);
    }

    #[test]
    fn columns_round_trip_through_their_keys() {
        for column in SortColumn::ALL {
            assert_eq!(SortColumn::from_key(column.as_str()), Some(column));
        }
        assert_eq!(SortColumn::from_key("colour"), None);
    }

    #[test]
    fn directions_round_trip_through_their_keys() {
        for direction in SortDirection::ALL {
            assert_eq!(SortDirection::from_key(direction.as_str()), Some(direction));
            let sort_type = direction.to_sort_type();
            assert_eq!(SortDirection::from_sort_type(sort_type), direction);
        }
        assert_eq!(SortDirection::from_key("sideways"), None);
    }
}
