// SPDX-License-Identifier: AGPL-3.0-only
//! The checks that walk a whole tree before it changes: protected
//! (read-only) locations anywhere in an affected tree (XFER-020), and the
//! nesting depth limit every walk of the engine and its backends obeys.
//!
//! Ports `TransferEngine._check_write_tree` and the depth limit of
//! `v2.0.0:desktop/operations.py`.

use super::cancellation::Cancellation;
use super::error::TransferError;
use super::names::child_node;
use super::node::{Node, NodeKind, WriteGuard};

/// The deepest folder nesting the engine walks. Deeper trees are refused
/// before anything is changed (preflight) or while copying, so a runaway
/// tree (or a backend that reports a loop) cannot recurse without bound.
pub const MAX_DEPTH: usize = 128;

/// The error for a tree deeper than [`MAX_DEPTH`].
pub(crate) fn nesting_error() -> TransferError {
    TransferError::failed(crate::i18n::format_message(
        "Folder nesting exceeds this build’s safety limit ({MAX_DEPTH}).",
        &[("MAX_DEPTH", &(MAX_DEPTH).to_string())],
    ))
}

/// What an operation does to its source tree, which decides whether the
/// write guard is asked about the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceChange {
    /// The source stays as it is (copy).
    Kept,
    /// The source is moved, renamed, trashed or deleted.
    Changed,
}

/// XFER-020 preflight for one top-level item: asks `guard` about every
/// affected URI before anything changes, so a protected descendant (for
/// example a `.snapshot` folder deep inside a selected folder) stops the
/// whole item.
///
/// The source tree is checked when `source_change` is
/// [`SourceChange::Changed`]; `destination` is checked in parallel with the
/// source tree (copy, move). `source_kind` is what the caller has just
/// found `source` to be, which saves asking the backend again; `None` asks.
/// Nothing is followed through symbolic links and
/// nothing is modified. Without a guard this does nothing, exactly like the
/// Python engine. The Python app also runs it before a rename (`rename_item`
/// in `v2.0.0:desktop/gio_backend.py`).
///
/// # Errors
///
/// The guard's refusal for the first protected URI, the nesting limit,
/// [`TransferError::Cancelled`], or a failure to inspect or list the tree.
pub(crate) fn check_write_tree(
    guard: Option<&WriteGuard>,
    source: &dyn Node,
    source_kind: Option<NodeKind>,
    destination: Option<&dyn Node>,
    cancel: &Cancellation,
    source_change: SourceChange,
) -> Result<(), TransferError> {
    check_write_tree_reading(
        guard,
        source,
        source_kind,
        destination,
        cancel,
        source_change,
        Unreadable::Fails,
    )
}

/// [`check_write_tree`], leaving a part of the source it cannot inspect or
/// list unwalked when `unreadable` is [`Unreadable::NotWalked`].
///
/// # Errors
///
/// As [`check_write_tree`], without the failures to read that are left
/// unwalked.
pub(crate) fn check_write_tree_reading(
    guard: Option<&WriteGuard>,
    source: &dyn Node,
    source_kind: Option<NodeKind>,
    destination: Option<&dyn Node>,
    cancel: &Cancellation,
    source_change: SourceChange,
    unreadable: Unreadable,
) -> Result<(), TransferError> {
    let Some(guard) = guard else {
        return Ok(());
    };
    let preflight = WritePreflight {
        guard,
        cancel,
        source_change,
        unreadable,
    };
    // Both are local: the same walk by path.
    let local_destination = destination.is_none_or(|destination| destination.walks_by_path().is_some());
    if let Some(path) = source.walks_by_path().filter(|_| local_destination) {
        let destination = destination.map(Node::uri);
        return crate::gio_node::check_tree(&preflight, path, source_kind, destination);
    }
    preflight.check_tree(source, source_kind, destination, 0)
}

/// What a walk does with a part of the source it cannot inspect or list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unreadable {
    /// Leaves it unwalked, where nothing is changed without reading it
    /// again: a copy writes nothing from a folder it cannot list and asks
    /// about that folder by itself, as Windows Explorer asks about an
    /// unreadable folder and copies the rest; and a paste's check of
    /// every selected item before any runs leaves an unreadable or
    /// missing item to the engine, which asks about it alone and checks
    /// it again before changing it (OPS-047).
    NotWalked,
    /// Fails with the backend's error: what is moved, renamed or deleted
    /// as a whole is never changed unchecked.
    Fails,
}

/// One preflight walk.
pub(crate) struct WritePreflight<'a> {
    pub(crate) guard: &'a WriteGuard,
    pub(crate) cancel: &'a Cancellation,
    pub(crate) source_change: SourceChange,
    unreadable: Unreadable,
}

impl WritePreflight<'_> {
    /// Checks `source` (at nesting `depth`, of `source_kind` when already
    /// known), its counterpart in the destination, and everything below
    /// them.
    fn check_tree(
        &self,
        source: &dyn Node,
        source_kind: Option<NodeKind>,
        destination: Option<&dyn Node>,
        depth: usize,
    ) -> Result<(), TransferError> {
        self.cancel.check()?;
        if depth > MAX_DEPTH {
            return Err(nesting_error());
        }
        if self.source_change == SourceChange::Changed {
            (self.guard)(&source.uri())?;
        }
        if let Some(destination) = destination {
            (self.guard)(&destination.uri())?;
        }
        // Inspected without following links: a link to a protected folder is
        // checked as the link itself, and its target is never walked.
        let kind = match source_kind {
            Some(kind) => kind,
            None => match self.readable(source.info(Some(self.cancel)))? {
                Some(info) => info.kind,
                None => return Ok(()),
            },
        };
        if kind != NodeKind::Directory {
            return Ok(());
        }
        let Some(children) = self.readable(source.planning_children(self.cancel))? else {
            return Ok(());
        };
        for child in children {
            let child_destination = match destination {
                Some(folder) => Some(child_node(folder, child.node.name())?),
                None => None,
            };
            // Copies check every destination again when placing the child.
            // Before a move or deletion everything but a listed file, which
            // has nothing below it to check, is inspected afresh.
            let kind = child.facts.map(|(kind, _)| kind);
            let known =
                kind.filter(|kind| self.source_change == SourceChange::Kept || *kind == NodeKind::File);
            self.check_tree(
                child.node.as_ref(),
                known,
                child_destination.as_deref(),
                depth + 1,
            )?;
        }
        Ok(())
    }

    /// What a query of the source read, or `None` for a failure this walk
    /// leaves unwalked; a cancellation always stops it.
    pub(crate) fn readable<T>(&self, read: Result<T, TransferError>) -> Result<Option<T>, TransferError> {
        match read {
            Ok(value) => Ok(Some(value)),
            Err(_) if self.cancel.is_cancelled() => Err(TransferError::Cancelled),
            Err(error) if self.unreadable == Unreadable::NotWalked && !error.is_cancelled() => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// parity: XFER-015
    #[test]
    fn nesting_error_names_the_limit() {
        assert_eq!(
            nesting_error(),
            TransferError::failed("Folder nesting exceeds this build’s safety limit (128).")
        );
    }
}
