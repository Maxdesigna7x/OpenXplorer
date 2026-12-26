// SPDX-License-Identifier: AGPL-3.0-only
//! File operations as the interface starts them: New, Rename, paste
//! conflicts, Delete, copy, move, Duplicate, the Recycle Bin, Undo, and
//! moving tabs between windows.
//!
//! Ports the file-operation branches of `dispatch` in
//! `v2.0.0:desktop/winspace.py` (`create`, `rename`, `templates`,
//! `createTemplate`, `transferConflicts`, `operate`, `trashSupport`), the
//! template half of `v2.0.0:desktop/file_services.py`, `create_item`,
//! `rename_item` and `trash_support` in `v2.0.0:desktop/gio_backend.py`,
//! `v2.0.0:desktop/tab_transfers.py`, and the delete confirmation, progress and
//! completion text of `v2.0.0:desktop/ui/app.js`. Copies, moves, Trash and
//! permanent deletion run on the transfer engine of [`crate::transfer`]
//! with all of its safety rules.
//!
//! Beyond the Python app, from the Dolphin baseline: Duplicate, the
//! Recycle Bin (list, restore, delete, empty), the created items of every
//! operation for selecting them, a new folder under the next free name,
//! Shift+Delete, an answer per item to name conflicts, and an undo journal
//! with Redo (see [`UndoRecord`] for what can be undone).
//!
//! Every operation that touches the filesystem is an `async fn`: its
//! blocking GIO calls run on GIO's worker threads while the caller's main
//! loop keeps running, and it stops when the [`OperationContext`]'s
//! cancellation is cancelled. Progress callbacks run on the worker thread.
//! Nothing here depends on GTK. The interface keeps the rule of one file
//! operation at a time (OPS-024) and cancels the running one through the
//! clone of its cancellation it holds, so the Python bridge's job tokens
//! (the `cancel` request) have no counterpart here.
//!
//! Wording: the place `trash:///` is the Recycle Bin in every message, as
//! [`crate::location`] names it. The Delete command, its confirmations
//! and Undo use Windows Explorer's words ("Delete", "Delete File", "Are you
//! sure you want to move this file to the Recycle Bin?", "Undo Delete";
//! OPS-015, CMD-003).
//!
//! | Module | Responsibility |
//! |---|---|
//! | `context` | The cancellation and write protection of an operation, its worker, and GIO queries that honour the cancellation |
//! | `error` | [`OpsError`] and the bridge's error codes |
//! | `create` | New folder and New file, and New folder under the next free name |
//! | `templates` | The built-in and user templates New offers |
//! | `new_from_template` | New from template, staged privately and published without overwriting, and New ▸ Text document under the next free name |
//! | `pasted_file` | A picture on the clipboard pasted as a new file, with the free-space check (CLIP-015) |
//! | `rename` | Rename, and renaming back for Undo |
//! | `batch_rename` | The "Rename items" dialog's `#` template for several items |
//! | `numbered_rename` | F2 on several items: one name with (1), (2) as in Windows Explorer |
//! | `conflicts` | The name-conflict check before a paste or drop |
//! | `delete_plan` | Trash support, and the Delete and Shift+Delete confirmations |
//! | `run_transfer` | Copy, move, Trash and permanent delete through the engine |
//! | `changed_copies` | Copies changed since their copy, before Undo trashes them |
//! | `resolved_transfer` | A copy or move with an answer per name conflict, inside merged folders too |
//! | `duplicate` | Duplicate in place |
//! | `links` | Symbolic links to dropped items, and New ▸ Link |
//! | `shortcuts` | Shortcuts named as Windows names them, for Send to ▸ Desktop and dropped links |
//! | `folder_groups` | Items grouped by folder, for per-folder runs of the engine |
//! | `results` | Adding up per-item results into one result |
//! | `progress` | Progress labels and throttling |
//! | `report` | "Operation stopped" for a request refused before it ran |
//! | `recycle_bin` | Listing, restoring, deleting and emptying `trash:///` |
//! | `recycle_bin_drag` | Recycle Bin items dragged into a folder |
//! | `undo` | What reverses each operation, and what reverses a reversal |
//! | `journal` | The Undo and Redo stacks |
//! | `undo_apply` | Carrying out an Undo or a Redo |
//! | `unfinished` | Marks of running copies, and what a crashed run left |
//! | `tab_transfer` | Moving a tab to another window |
//!
//! The tests of this service in `v2.0.0:desktop/tests` are ported to
//! `tests/ops_*.rs`, each naming the test it comes from;
//! `ops_tab_transfer.rs` names the two that the typed interface makes
//! unnecessary. Not ported here:
//! `properties`, `list_applications`, `prepare_launch` and
//! `SnapshotProvider` of `v2.0.0:desktop/file_services.py`, which belong to the
//! Properties and Open with services.

mod batch_rename;
mod changed_copies;
mod conflicts;
mod context;
mod create;
mod delete_plan;
mod device_queue;
mod duplicate;
mod error;
mod folder_groups;
mod journal;
mod links;
mod new_from_template;
mod numbered_rename;
mod pasted_file;
mod progress;
mod recycle_bin;
mod recycle_bin_drag;
mod recycle_bin_storage;
mod rename;
mod report;
mod resolved_transfer;
mod restore_conflicts;
mod results;
mod run_transfer;
mod shortcuts;
mod tab_transfer;
mod templates;
mod undo;
mod undo_apply;
mod unfinished;

pub use batch_rename::{rename_batch, BatchItem, BatchRename, DEFAULT_BATCH_NAME, NUMBER_PLACEHOLDER};
pub use changed_copies::changed_copies;
pub use conflicts::{scan_name_conflicts, ConflictScan, ItemFacts, NameConflict, PlannedItem, PlannedKind};
pub use context::{
    FailureAsker, MoveByCopyingAsker, OperationContext, ReplacedFiles, UnstorableAsker, WriteProtection,
};
pub use create::{create_folder_path, create_item, create_numbered_folder, CreatedFolderPath, CreatedItem};
pub use delete_plan::{
    permanent_delete_confirmation, plan_delete, DeleteConfirmation, DeleteItem, DeletePlan, DeleteSubject,
};
pub use duplicate::duplicate_items;
pub use error::OpsError;
pub use journal::{JournalDirection, JournalEntry, UndoJournal, UNDO_LIMIT};
pub use links::{create_link, create_links, CreatedLink, LinkRequest, NewLink};
pub use new_from_template::{
    create_from_template, create_numbered_document, create_numbered_from_template, NewFromTemplate,
};
pub use numbered_rename::{rename_numbered_items, NumberedRename};
pub use pasted_file::create_pasted_file;
pub use progress::{starting_label, PROGRESS_INTERVAL};
pub use recycle_bin::{
    delete_from_recycle_bin, empty_recycle_bin, list_recycle_bin, recycle_bin_item_count,
    restore_from_recycle_bin, RecycledItem,
};
pub use recycle_bin_drag::{is_recycle_bin_item, move_out_of_recycle_bin};
pub use rename::{rename_item, RenamedItem};
pub use report::STOPPED_TITLE;
pub use resolved_transfer::{
    run_answered_items, run_free_items, run_resolved_transfer, FreeItemsDone, Resolution,
};
pub use restore_conflicts::{
    restore_answered_items, restore_free_items, restore_questions, restores_into_one_folder,
    scan_drag_out_conflicts, scan_restore_conflicts, tell_taken_items, RestoreSoFar,
};
pub use run_transfer::{run_transfer, TransferOutcome, TransferRequest};
pub use shortcuts::{
    create_named_shortcuts, create_shortcut, create_shortcut_named, create_shortcuts, shortcut_name,
    NamedShortcuts, ShortcutTarget, NO_LINKS_HERE,
};
pub use tab_transfer::{
    Acceptance, Delivery, KeptReason, TabMessage, TabMoveOutcome, TabTransferError, TabTransferToken,
    TabTransfers, WindowId, MAX_PENDING_TAB_TRANSFERS, TAB_TRANSFER_LIFETIME,
};
pub use templates::{
    list_templates, BuiltinTemplate, NewDocument, Template, TemplateId, TemplateList, MAX_TEMPLATE_BYTES,
    MAX_USER_TEMPLATES,
};
pub use undo::{MovedItem, Operation, RenamedPair, UndoRecord};
pub use undo_apply::{reverse, undo, Reversal};
pub use unfinished::{leftovers_message, UnfinishedMark, UnfinishedMarks, UNFINISHED_TITLE};
