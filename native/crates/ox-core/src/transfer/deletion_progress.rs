// SPDX-License-Identifier: AGPL-3.0-only
//! Progress through a permanent delete, counted in the items it removes
//! (OPS-021).
//!
//! Windows 11's File Explorer discovers the items inside a folder before it
//! deletes them, then counts them down: "Items remaining: 7,123". A folder
//! selected alone would otherwise be one item, and the progress window
//! would stand at 0% until the whole tree was gone, which on a share of
//! thousands of files takes minutes. The backend counts the tree first
//! ([`Node::count_tree`]: one listing per folder, never a question per
//! file), and every item the deletion reaches is reported as it goes. The
//! deletion asks the write guard about each item just before removing it,
//! so a guard that also counts sees every item without the backends
//! reporting anything themselves.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::cancellation::Cancellation;
use super::error::TransferError;
use super::node::{Node, NodeInfo, NodeKind, WriteGuard};

/// How often the deletion reports how far it is: often enough to look
/// smooth, rarely enough not to flood the progress window.
const REPORT_INTERVAL: Duration = Duration::from_millis(100);

/// Reports how far a deletion is: the items reached so far, the selected
/// one included, and the items counted inside it.
pub(crate) type DeletionReport = Box<dyn FnMut(u64, u64) + Send>;

/// What a counted deletion has reached.
struct Deletion {
    /// The items the deletion has reached, the selected one included.
    removed: u64,
    /// When the last report went out.
    reported: Option<Instant>,
    report: DeletionReport,
}

/// Permanently deletes the item `source`, which `selected` described when
/// the user selected it, as [`Node::delete_selected_tree`] does, and calls
/// `report(done, below)` as it goes: `done` items of the selected item and
/// the `below` items counted inside it. Returns `below`,
/// 0 for anything but a folder or where the backend does not count,
/// alongside the deletion's outcome. `report` is dropped before this
/// returns.
pub(crate) fn delete_counting(
    source: &dyn Node,
    selected: &NodeInfo,
    cancel: &Cancellation,
    guard: Option<Arc<WriteGuard>>,
    mut report: DeletionReport,
) -> (u64, Result<(), TransferError>) {
    let below = if selected.kind == NodeKind::Directory {
        source.count_tree(cancel).unwrap_or(0)
    } else {
        0
    };
    if below == 0 {
        return (0, source.delete_selected_tree(selected, cancel, guard.as_deref()));
    }
    report(0, below);
    let reached = Mutex::new(Deletion {
        removed: 0,
        reported: None,
        report,
    });
    let counting = move |uri: &str| -> Result<(), TransferError> {
        if let Some(guard) = &guard {
            guard(uri)?;
        }
        let mut reached = reached.lock().unwrap_or_else(PoisonError::into_inner);
        reached.removed = reached.removed.saturating_add(1);
        let now = Instant::now();
        let due = reached
            .reported
            .is_none_or(|last| now.duration_since(last) >= REPORT_INTERVAL);
        if due {
            reached.reported = Some(now);
            // An item is done once the deletion has moved on to the next:
            // the last one is left to the run's own final report, so the
            // count never says all are gone while one is still going, not
            // even for items that appeared after the count.
            let done = (reached.removed - 1).min(below);
            (reached.report)(done, below);
        }
        Ok(())
    };
    let result = source.delete_selected_tree(selected, cancel, Some(&counting));
    (below, result)
}
