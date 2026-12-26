// SPDX-License-Identifier: AGPL-3.0-only
//! Answering questions about many items on an SMB share from one listing.
//!
//! `GVfs` serves one request at a time per share, and a question about one
//! path costs it up to three round trips to the server, while a listing
//! tells the name, kind and size of hundreds of items in one. So a run of
//! [`MANY_ITEMS`] or more items lists a folder once instead of asking about
//! each item in it.
//!
//! A listing is older than the step it answers for, so it only ever saves
//! a question another check repeats: a name it calls free is still never
//! overwritten, as publishing and moving refuse a taken one, and an item it
//! calls a file is inspected again by whatever moves, copies or deletes it.
//! Whatever a listing leaves in doubt is asked about as before.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::sync::{Mutex, PoisonError};

use super::cancellation::Cancellation;
use super::node::{ListedChild, Node, NodeKind};

/// The fewest items that make listing their folder cheaper than asking
/// about each, also when the folder holds many more.
const MANY_ITEMS: usize = 32;

/// The names of a folder on a share that are free, as far as one listing
/// tells.
#[derive(Debug, Default)]
pub(crate) struct FreeNames {
    /// The folded names in the folder; `None` when it was not listed.
    taken: Option<HashSet<String>>,
    /// The folded names given out by [`Self::claim`].
    claimed: Mutex<HashSet<String>>,
}

impl FreeNames {
    /// Lists `folder` when it is on a share and `items` items go into it.
    /// A folder that cannot be listed leaves every name in doubt.
    pub(crate) fn of(folder: &dyn Node, items: usize, cancel: &Cancellation) -> Self {
        let listed = (items >= MANY_ITEMS && folder.is_on_share())
            .then(|| folder.planning_children(cancel).ok())
            .flatten();
        Self {
            taken: listed.map(|children| {
                let names = children.iter().map(|child| child.node.name());
                names.flat_map(|name| foldings(&name)).collect()
            }),
            claimed: Mutex::default(),
        }
    }

    /// True when the listing proves that `name` was free. False says
    /// nothing: the folder has to be asked.
    pub(crate) fn is_free(&self, name: &OsStr) -> bool {
        let Some(taken) = &self.taken else {
            return false;
        };
        plain_name(name).is_some_and(|name| !taken.contains(&name))
    }

    /// [`Self::is_free`], once per name: an item given it may have taken
    /// it since, so the next one has to ask.
    pub(crate) fn claim(&self, name: &OsStr) -> bool {
        self.is_free(name)
            && plain_name(name).is_some_and(|name| {
                let mut claimed = self.claimed.lock().unwrap_or_else(PoisonError::into_inner);
                claimed.insert(name)
            })
    }
}

/// The folded form of a name whose comparison every server agrees on:
/// printable ASCII, without what Windows forbids or drops, and without the
/// `~` of the short names a server also answers to. `None` for any other.
fn plain_name(name: &OsStr) -> Option<String> {
    let name = name.to_str()?;
    let is_plain = |byte: u8| (b' '..0x7f).contains(&byte) && !b"~\"*:<>?\\|/".contains(&byte);
    let plain = name.bytes().all(is_plain) && !name.ends_with(['.', ' ']) && !name.starts_with(' ');
    plain.then(|| name.to_ascii_lowercase())
}

/// Every plain name a server that ignores case may take `name` for: both
/// foldings, as the dotless `ı` is an `I` in upper case only.
fn foldings(name: &OsStr) -> [String; 2] {
    let name = name.to_string_lossy();
    [
        glib::casefold(&name).to_string(),
        glib::casefold(name.to_uppercase()).to_string(),
    ]
}

/// The selected items on shares that a listing of their folders calls
/// regular files, with their sizes.
#[derive(Debug, Default)]
pub(crate) struct ListedFiles(HashMap<String, u64>);

impl ListedFiles {
    /// Lists each folder on a share that holds [`MANY_ITEMS`] or more of
    /// `items`.
    pub(crate) fn of<'a>(items: impl Iterator<Item = &'a dyn Node>, cancel: &Cancellation) -> Self {
        let mut folders: HashMap<String, (Box<dyn Node>, HashSet<String>)> = HashMap::new();
        for item in items.filter(|item| item.is_on_share()) {
            let Some(parent) = item.parent() else {
                continue;
            };
            let folder = folders
                .entry(parent.uri())
                .or_insert_with(|| (parent, HashSet::new()));
            folder.1.insert(item.uri());
        }
        let mut files = HashMap::new();
        for (folder, wanted) in folders
            .into_values()
            .filter(|(_, items)| items.len() >= MANY_ITEMS)
        {
            for ListedChild { node, facts } in folder.planning_children(cancel).unwrap_or_default() {
                let Some((NodeKind::File, size)) = facts else {
                    continue;
                };
                let uri = node.uri();
                if wanted.contains(&uri) {
                    files.insert(uri, size);
                }
            }
        }
        Self(files)
    }

    /// The size of the file `item`, or `None` when it was not listed as
    /// one and has to be asked about.
    pub(crate) fn size(&self, item: &dyn Node) -> Option<u64> {
        if self.0.is_empty() {
            return None;
        }
        self.0.get(&item.uri()).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(names: &[&str]) -> FreeNames {
        FreeNames {
            taken: Some(names.iter().flat_map(|name| foldings(OsStr::new(name))).collect()),
            claimed: Mutex::default(),
        }
    }

    #[test]
    fn only_names_every_server_compares_alike_are_proven_free() {
        let names = listing(&["Report.TXT", "ın.txt", "Straße"]);
        let is_free = |name: &str| names.is_free(OsStr::new(name));
        assert!(is_free("other.txt") && is_free("My file (2).jpg") && is_free(".hidden"));
        for taken in ["report.txt", "REPORT.txt", "in.txt", "strasse"] {
            assert!(!is_free(taken), "{taken}");
        }
        for doubtful in [
            "REPORT~1.TXT",
            "été.txt",
            "a:b",
            "why?",
            "notes.",
            "draft ",
            "tab\t",
        ] {
            assert!(!is_free(doubtful), "{doubtful}");
        }
        assert!(
            !FreeNames::default().is_free(OsStr::new("other.txt")),
            "not listed"
        );
    }

    #[test]
    fn a_free_name_is_given_out_once() {
        let names = listing(&[]);
        assert!(names.claim(OsStr::new("a.txt")));
        assert!(
            !names.claim(OsStr::new("A.txt")),
            "the first item may have taken it"
        );
        assert!(names.is_free(OsStr::new("a.txt")));
    }
}
