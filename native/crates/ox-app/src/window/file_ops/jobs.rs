// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded concurrent transfers. Conflicting source/destination trees stay exclusive.
//! Each job is an action of the application's progress window.
use std::collections::HashSet;

use crate::window::transfer_panel::{Action, TransferKind, TransferPanel, Verb};
use crate::window::BrowserWindow;
use gtk::glib;
use gtk::subclass::prelude::*;
use ox_core::ops::OperationContext;
use ox_core::transfer::Cancellation;

pub(in crate::window) const MAX_JOBS: usize = 4;

#[derive(Debug)]
pub(super) struct Job {
    cancel: Cancellation,
    pub(super) panel: TransferPanel,
    locations: Vec<String>,
    /// Normalized folders directly affected by this job (source parents and
    /// destination folder), used to hold watcher reloads while the job runs.
    watched_folders: HashSet<String>,
    /// Normalized destination folder, if any, so subfolders merged inside it
    /// also hold watcher reloads while the job runs.
    destination_folder: Option<String>,
}

impl Job {
    /// True when `folder_uri` is a source parent, the destination folder, or
    /// a subfolder inside the destination folder of this active job.
    pub(super) fn touches_folder(&self, folder_uri: &str) -> bool {
        let norm = normalize_uri(folder_uri);
        if self.watched_folders.contains(norm) {
            return true;
        }
        self.destination_folder
            .as_deref()
            .is_some_and(|dest| norm.strip_prefix(dest).is_some_and(|rest| rest.starts_with('/')))
    }
}

fn normalize_uri(uri: &str) -> &str {
    let trimmed = uri.trim_end_matches('/');
    if trimmed.is_empty() {
        uri
    } else {
        trimmed
    }
}

fn has_ancestor_in(uri: &str, set: &HashSet<&str>) -> bool {
    let mut cur = uri;
    if set.contains(cur) {
        return true;
    }
    while let Some((parent, _)) = cur.rsplit_once('/') {
        if parent.is_empty() {
            break;
        }
        if set.contains(parent) {
            return true;
        }
        cur = parent;
    }
    false
}

fn locations_overlap(active: &[String], next: &[String]) -> bool {
    if active.is_empty() || next.is_empty() {
        return false;
    }
    // O((N + M) * path_depth) without allocating gio::File objects on the GTK main thread.
    let active_set: HashSet<&str> = active.iter().map(|u| normalize_uri(u)).collect();
    if next
        .iter()
        .any(|u| has_ancestor_in(normalize_uri(u), &active_set))
    {
        return true;
    }
    let next_set: HashSet<&str> = next.iter().map(|u| normalize_uri(u)).collect();
    active
        .iter()
        .any(|u| has_ancestor_in(normalize_uri(u), &next_set))
}

impl BrowserWindow {
    /// Admits a transfer with its own panel and cancellation token, up to
    /// `MAX_JOBS`. Exclusive writes, update locks and overlapping source or
    /// destination paths refuse new jobs.
    pub(super) fn begin_transfer(
        &self,
        label: &str,
        uris: &[String],
        destination: Option<&str>,
    ) -> Option<OperationContext> {
        if self.refuses_writes() {
            return None;
        }
        let mut operations = self.imp().file_operations.borrow_mut();
        if operations.is_busy()
            || operations.jobs.len() >= MAX_JOBS
            || (operations.jobs.is_empty() && self.transfer_panel().is_busy())
        {
            return None;
        }
        let locations: Vec<String> = uris
            .iter()
            .cloned()
            .chain(destination.map(str::to_owned))
            .collect();
        if operations
            .jobs
            .iter()
            .any(|job| locations_overlap(&job.locations, &locations))
        {
            drop(operations);
            self.show_message(ox_core::i18n::gettext_static(
                "Wait for the operation using these files or folders to finish.",
            ));
            return None;
        }
        let mut watched_folders = HashSet::new();
        let mut last_parent = "";
        for uri in uris {
            let norm = normalize_uri(uri);
            if let Some((parent, _)) = norm.rsplit_once('/') {
                if !parent.is_empty() && parent != last_parent {
                    last_parent = parent;
                    let parent_norm = if parent.ends_with("://") {
                        parent.trim_end_matches('/')
                    } else {
                        parent
                    };
                    watched_folders.insert(parent_norm.to_owned());
                }
            }
        }
        let destination_folder = destination.map(|dest| normalize_uri(dest).to_owned());
        if let Some(ref dest) = destination_folder {
            watched_folders.insert(dest.clone());
        }
        let mut context = OperationContext::new(self.context().write_protection());
        context.unstorable = Some(self.unstorable_asker());
        context.move_by_copying = Some(self.move_by_copying_asker());
        context.item_failure = Some(self.failure_asker(&context.cancel));
        context.replaced_files = self.replaced_files();
        let panel = if self.transfer_panel().is_busy() {
            TransferPanel::for_window(self)
        } else {
            self.transfer_panel().clone()
        };
        panel.start(TransferKind::Files, label, context.cancel.clone());
        operations.jobs.push(Job {
            cancel: context.cancel.clone(),
            panel,
            locations,
            watched_folders,
            destination_folder,
        });
        drop(operations);
        self.update_file_commands();
        Some(context)
    }

    pub(super) fn panel_for_operation(&self, cancel: &Cancellation) -> TransferPanel {
        self.imp()
            .file_operations
            .borrow()
            .jobs
            .iter()
            .find(|job| job.cancel.cancellable() == cancel.cancellable())
            .map_or_else(|| self.transfer_panel().clone(), |job| job.panel.clone())
    }

    pub(super) fn end_transfer(&self, cancel: &Cancellation) {
        let mut operations = self.imp().file_operations.borrow_mut();
        if let Some(index) = operations
            .jobs
            .iter()
            .position(|job| job.cancel.cancellable() == cancel.cancellable())
        {
            let job = operations.jobs.remove(index);
            job.panel.finish();
        }
        let has_deferred = operations.has_deferred_reloads();
        drop(operations);
        self.update_file_commands();
        if has_deferred {
            glib::idle_add_local_once(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || window.flush_deferred_reloads()
            ));
        }
    }

    /// Says what the operation that `cancel` stops does, in its action.
    pub(in crate::window) fn describe_operation(&self, cancel: &Cancellation, action: Option<Action>) {
        if let Some(action) = action {
            self.panel_for_operation(cancel).describe(action);
        }
    }

    /// Says that the operation `cancel` stops extracts `request`'s
    /// archive into its folder.
    pub(in crate::window) fn describe_extraction(
        &self,
        cancel: &Cancellation,
        request: &ox_core::archive::ExtractionRequest,
    ) {
        let archive = [request.archive_uri.clone()];
        let action = Action::of(Verb::Extracting, &archive, Some(&request.destination_uri));
        self.describe_operation(cancel, action);
    }

    /// Says that the operation `cancel` stops compresses `request`'s
    /// items.
    pub(in crate::window) fn describe_compression(
        &self,
        cancel: &Cancellation,
        request: &ox_core::archive::CompressionRequest,
    ) {
        let action = Action::of(Verb::Compressing, &request.uris, Some(&request.destination_uri));
        self.describe_operation(cancel, action);
    }

    /// Ends the window's actions in the progress window when it goes:
    /// their operations are cancelled, and closing asked first while they
    /// ran (TAB-049).
    pub(in crate::window) fn end_progress_actions(&self) {
        let jobs: Vec<TransferPanel> = self
            .imp()
            .file_operations
            .borrow()
            .jobs
            .iter()
            .map(|job| job.panel.clone())
            .collect();
        let primary = self.imp().transfer_panel.get().cloned();
        for panel in jobs.into_iter().chain(primary) {
            panel.cancel();
            panel.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::harness::TestWindow;
    /// parity: OPS-025, OPS-033
    #[gtk::test]
    fn separate_jobs_have_independent_cancel_and_release_their_slots() {
        let test = TestWindow::without_tabs();
        let first = test
            .window
            .begin_transfer("Copying", &["file:///tmp/one".into()], Some("file:///tmp/first"))
            .unwrap();
        let second = test
            .window
            .begin_transfer("Moving", &["file:///tmp/two".into()], Some("file:///tmp/second"))
            .unwrap();
        assert!(test
            .window
            .begin_transfer("Copying", &["file:///tmp/one/child".into()], None)
            .is_none());
        test.window.panel_for_operation(&first.cancel).cancel();
        assert!(first.cancel.is_cancelled());
        assert!(!second.cancel.is_cancelled());
        let third = test
            .window
            .begin_transfer("Copying", &["file:///tmp/three".into()], None)
            .unwrap();
        let fourth = test
            .window
            .begin_transfer("Copying", &["file:///tmp/four".into()], None)
            .unwrap();
        assert!(test
            .window
            .begin_transfer("Copying", &["file:///tmp/five".into()], None)
            .is_none());
        test.window.end_transfer(&third.cancel);
        test.window.end_transfer(&fourth.cancel);
        test.window.end_transfer(&first.cancel);
        assert!(test.window.is_writing_files());
        assert!(test.window.begin_operation("Exclusive archive").is_none());
        test.window.end_transfer(&second.cancel);
        assert!(!test.window.is_writing_files());
    }

    #[gtk::test]
    fn active_jobs_hold_watcher_reloads_for_touched_folders_only() {
        use gtk::subclass::prelude::*;
        let test = TestWindow::without_tabs();
        let job = test
            .window
            .begin_transfer(
                "Moving",
                &["file:///tmp/src/a.txt".into(), "file:///tmp/src/b.txt".into()],
                Some("file:///tmp/dst"),
            )
            .unwrap();
        {
            let ops = test.window.imp().file_operations.borrow();
            assert!(ops.touches_folder("file:///tmp/src"));
            assert!(ops.touches_folder("file:///tmp/src/"));
            assert!(ops.touches_folder("file:///tmp/dst"));
            assert!(ops.touches_folder("file:///tmp/dst/sub"));
            assert!(!ops.touches_folder("file:///tmp/other"));
            assert!(!ops.touches_folder("file:///tmp/src_other"));
        }
        test.window.end_transfer(&job.cancel);
        assert!(!test
            .window
            .imp()
            .file_operations
            .borrow()
            .touches_folder("file:///tmp/src"));
    }
}
