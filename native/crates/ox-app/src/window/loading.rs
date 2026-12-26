// SPDX-License-Identifier: AGPL-3.0-only
//! Listing a tab's folder and keeping it current.
//!
//! Ports `load` and the directory-monitor refresh in `v2.0.0:desktop/ui/app.js`
//! and `v2.0.0:desktop/winspace.py`:
//!
//! - Moving to a folder clears the rows and fills them batch by batch. The
//!   blank list shows at once, and the address bar its progress; only a
//!   listing that takes longer than a moment says "Working on it...", as
//!   Windows Explorer does. Landing pages never show it.
//! - Listing the same folder again (F5, or a change the monitor saw) keeps
//!   the rows on screen and merges the new listing in when it is complete,
//!   so scroll position, keyboard focus and selection survive.
//! - The folder watch lives as long as the tab shows the folder, so changes
//!   made while a listing runs are not lost: they list it once more after.
//! - A location that turns out to be a file opens its folder instead, and
//!   the file itself when the user asked for it.
//! - A share that is not mounted is mounted once, asking for credentials
//!   if needed, and listed again from empty rows (`retry_list` in
//!   winspace.py, NET-004), unless another application asked to show it:
//!   that tab says it is not mounted until the user asks to connect. A
//!   server being signed out is not listed
//!   (NET-023), and a listed SMB location joins the session's Network
//!   list (NET-016).
//! - Network is listed like a folder, as in Windows 11: its listing
//!   discovers the computers on the network, each pass's new ones a batch
//!   (`crate::network::discover_computers`), and records whether
//!   discovery could run, for Network's info bar.
//! - A folder that disappears while shown gives way to the nearest
//!   existing folder above it (NAV-039).
//! - A folder whose drive or share goes away drops its rows and says the
//!   drive or share was disconnected.

mod denied_folder;
mod disconnected;
mod mount_retry;
mod removed_folder;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use ox_core::entry::{Entry, EntryError};
use ox_core::integration::FOLDER_CONTENT_TYPE;
use ox_core::location::{
    is_archive_location, is_smb_location, parent_location, ArchiveLocation, RECENT_LOCATIONS_URI,
};

use crate::app_context::add_to_desktop_history;
use crate::folder_view::item::FileItem;
use crate::folder_view::{loader, reconcile, watch};
use crate::locations::Page;

use super::listing_state::{ListingEnd, ListingState, ReloadTiming};
use super::session::TabId;
use super::BrowserWindow;
use mount_retry::MountRetry;

/// Bound how many rows GTK builds and sorts in one turn of the main loop.
const DETAILS_BATCH: usize = 16_384;
const TILE_BATCH: usize = 512;

/// Whether a change to the folder of a tab waits until the tab is shown:
/// a background tab on a network share is not listed again, and so never
/// asks for a sign-in, merely because its folder changed. Local folders in
/// the background stay current, keeping their selection and scroll.
fn waits_until_shown(is_visible: bool, uri: &str) -> bool {
    !is_visible && is_smb_location(uri)
}

/// Why a tab is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadMode {
    /// The tab moved to this location: start empty, show rows as they come.
    Navigate,
    /// The same location again: keep the rows until the listing is done.
    Reload,
}

/// The start of a load: what is listed, and which load it is.
#[derive(Debug)]
struct LoadStart {
    /// The location the tab shows.
    uri: String,
    /// Results of an older generation are ignored.
    generation: u64,
    /// The previous listing of the location succeeded, so it was shown.
    was_shown: bool,
}

/// One listing of one tab.
#[derive(Debug)]
struct LoadRun {
    tab: TabId,
    /// The location listed.
    uri: String,
    /// Results of an older generation are ignored.
    generation: u64,
    mode: LoadMode,
    /// True when a `Navigate` was primed from the in-memory directory cache
    /// and should reconcile incoming rows in place once enumeration finishes.
    reconcile_cached: bool,
    /// The previous listing of the location succeeded, so it was shown.
    was_shown: bool,
    /// Whether an unmounted share may still be mounted.
    mount_retry: MountRetry,
    /// A reload's (or cached navigation's) rows, held back until the listing is complete.
    held_rows: RefCell<Vec<Entry>>,
}

impl LoadRun {
    /// Whether incoming batches are buffered and reconciled in place at the end.
    const fn holds_rows(&self) -> bool {
        matches!(self.mode, LoadMode::Reload) || self.reconcile_cached
    }
}

impl BrowserWindow {
    /// Lists tab `id`'s location.
    pub(super) fn load_tab(&self, id: TabId, mode: LoadMode) {
        let mode = if self.leave_home_page_while_off(id) {
            LoadMode::Navigate
        } else {
            mode
        };
        let is_active = self.imp().session.borrow().is_active(id);
        if is_active {
            self.reset_typeahead();
            self.hide_message();
            if mode == LoadMode::Reload {
                self.folder_pane().model().tree().refresh_expanded();
            }
        }
        if mode == LoadMode::Navigate {
            self.sidebar().cancel_prefetch();
            if is_active {
                self.imp().preview_prefetch.borrow_mut().take();
            }
            // The user took the tab elsewhere: what an application asked
            // to show no longer holds back a mount.
            if let Some(tab) = self.imp().session.borrow_mut().tab_mut(id) {
                tab.waits_to_mount = false;
            }
            self.supersede_activations(id);
            // The tab goes elsewhere: a location it was still going to is
            // cancelled, and nothing of it lands here (VIEW-068).
            self.cancel_opening(id);
        }
        let Some(start) = self.begin_load(id, mode) else {
            return;
        };
        if Page::drawn_at(&start.uri).is_some() {
            self.finish_page(id);
            return;
        }
        let mut reconcile_cached = false;
        if mode == LoadMode::Navigate {
            self.clear_rows(id);
            if is_active {
                if !self.folder_pane().shows_rows() {
                    self.folder_pane().restore_scroll_position(0.0);
                }
                let store = self.imp().session.borrow().tab(id).map(|tab| tab.store.clone());
                if let Some(store) = store {
                    self.follow_folder_style(&store, &start.uri);
                }
            }
            self.apply_opening_layout(id, &start.uri);
            if let Some(cached) = self.imp().directory_cache.borrow_mut().get(&start.uri) {
                if let Some(store) = self.tab_store(id) {
                    let items: Vec<FileItem> = cached.into_iter().map(FileItem::new).collect();
                    self.change_model(|| store.splice(0, 0, &items));
                    reconcile_cached = true;
                    if let Some(tab) = self.imp().session.borrow_mut().tab_mut(id) {
                        tab.reloading = true;
                    }
                }
            }
        }
        let signing_out = self.context().network().sign_out_registry();
        if let Err(refusal) = signing_out.check_listing(&start.uri) {
            self.refuse_listing(id, mode, EntryError::Failed(refusal.to_string()));
            return;
        }
        self.redraw_pane(id);
        let listing = self.start_listing(id, &start, mode, reconcile_cached, MountRetry::Allowed);
        if let Some(tab) = self.imp().session.borrow_mut().tab_mut(id) {
            tab.listing = Some(listing);
        }
        if is_archive_location(&start.uri) {
            // Nothing to watch inside a ZIP; F5 reads it again.
            if let Some(tab) = self.imp().session.borrow_mut().tab_mut(id) {
                tab.watch = None;
            }
        } else {
            self.keep_watching(id, &start.uri);
        }
    }

    fn apply_opening_layout(&self, id: TabId, uri: &str) {
        let (side, picked) = {
            let mut session = self.imp().session.borrow_mut();
            let shown = session.is_active(id) || session.beside_active() == Some(id);
            let Some(tab) = session.tab_mut(id) else { return };
            (shown.then_some(tab.side), tab.opening_layout.take())
        };
        let (Some(side), Some((target, view))) = (side, picked) else {
            return;
        };
        if ox_core::location::same_location(&target, uri) {
            let pane = self.pane_on(side);
            pane.show_view(view);
            self.update_expandability_for(pane);
            if self.is_active_pane(pane) {
                self.show_layout_state();
            }
            self.remember_pane_layout(pane);
        }
    }

    /// Ends tab `id`'s listing with `error` before anything was read; a
    /// cancelled one ends without a message.
    fn refuse_listing(&self, id: TabId, mode: LoadMode, error: EntryError) {
        if error != EntryError::Cancelled {
            self.fail_load(id, mode, error);
        }
        let end = self.imp().session.borrow_mut().end_listing(id);
        if end != ListingEnd::TabClosed {
            self.redraw_pane(id);
        }
    }

    /// Starts a load of tab `id`, or `None` once the tab has closed.
    /// Has tab `id` show the home folder instead of the Home page while
    /// "Open Quick access on Home" is off (NAV-038); whether it did. The
    /// Home page is reached through history, a restored session or a
    /// tab left on it when the setting was turned off, none of which
    /// pass through `resolve_address`.
    fn leave_home_page_while_off(&self, id: TabId) -> bool {
        if self.context().settings_data().preferences.home_quick_access {
            return false;
        }
        let home_folder = self.imp().locations.borrow().home_uri();
        {
            let mut session = self.imp().session.borrow_mut();
            let Some(tab) = session.tab_mut(id) else {
                return false;
            };
            if !crate::locations::is_home_alias(tab.uri()) {
                return false;
            }
            tab.history.replace_current(&home_folder);
        }
        if self.imp().session.borrow().is_active(id) {
            self.render_navigation();
        }
        true
    }

    fn begin_load(&self, id: TabId, mode: LoadMode) -> Option<LoadStart> {
        self.imp().file_operations.borrow_mut().clear_deferred_reload(id);
        let mut session = self.imp().session.borrow_mut();
        let tab = session.tab_mut(id)?;
        let was_shown = tab.error.is_none();
        let generation = tab.begin_load();
        tab.reloading = mode == LoadMode::Reload;
        let uri = tab.uri().to_owned();
        Some(LoadStart {
            uri,
            generation,
            was_shown,
        })
    }

    /// A landing page needs no listing and no watch: it is listed as soon
    /// as it is shown.
    fn finish_page(&self, id: TabId) {
        if let Some(tab) = self.imp().session.borrow_mut().tab_mut(id) {
            tab.listing_state = ListingState::Listed;
            tab.watch = None;
        }
        if !self.imp().session.borrow().is_active(id) {
            self.redraw_pane(id);
            return;
        }
        self.render_landing();
        self.update_content();
    }

    fn clear_rows(&self, id: TabId) {
        let Some(store) = self.tab_store(id) else { return };
        // Another folder, or a failed reload: its groups start expanded.
        for pane in self.folder_panes() {
            pane.model().expand_groups_of(&store);
        }
        self.change_model(|| store.remove_all());
    }

    /// Watches `uri` for tab `id`, keeping the existing watch when the tab
    /// already watches it. Watching starts before the listing, so changes
    /// made during a first listing are seen too.
    fn keep_watching(&self, id: TabId, uri: &str) {
        // Recent locations and Network are no folders to watch; F5 lists
        // them again. Network drops the watch of the folder the tab left,
        // whose changes would otherwise list Network again.
        if Page::from_uri(uri) == Some(Page::Network) {
            if let Some(tab) = self.imp().session.borrow_mut().tab_mut(id) {
                tab.watch = None;
            }
            return;
        }
        if uri == RECENT_LOCATIONS_URI {
            return;
        }
        let watched = self
            .imp()
            .session
            .borrow()
            .tab(id)
            .and_then(|tab| tab.watch.as_ref().map(|watch| watch.uri().to_owned()));
        if watched.as_deref() == Some(uri) {
            return;
        }
        let watch = watch::watch_folder(
            uri,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move || window.folder_changed(id)
            ),
        );
        self.follow_watch_health(&watch);
        watch.when_gone(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move || window.folder_unmounted(id)
        ));
        if let Some(tab) = self.imp().session.borrow_mut().tab_mut(id) {
            tab.watch = Some(watch);
        }
    }

    /// The watched folder changed: list it again, or once more after the
    /// listing that is running now. A network folder in a background tab
    /// waits until the tab is shown (TAB-056).
    pub(super) fn folder_changed(&self, id: TabId) {
        let changed_uri = {
            let mut session = self.imp().session.borrow_mut();
            let is_visible = session.is_active(id) || session.beside_active() == Some(id);
            let Some(tab) = session.tab_mut(id) else { return };
            let uri = tab.uri().to_owned();
            if waits_until_shown(is_visible, &uri) {
                tab.changed_while_hidden = true;
                return;
            }
            uri
        };
        self.imp().directory_cache.borrow_mut().invalidate(&changed_uri);
        self.context().tree_cache().invalidate(&changed_uri);
        {
            let mut operations = self.imp().file_operations.borrow_mut();
            if operations.touches_folder(&changed_uri) {
                operations.defer_reload(id);
                return;
            }
        }
        let timing = {
            let mut session = self.imp().session.borrow_mut();
            let Some(tab) = session.tab_mut(id) else { return };
            tab.listing_state.schedule_reload()
        };
        if timing == ReloadTiming::AfterRunningListing {
            return;
        }
        if self.imp().session.borrow().is_active(id) {
            self.save_selection();
        }
        self.load_tab(id, LoadMode::Reload);
    }

    /// Re-runs folder-monitor reloads that were held back while an active
    /// transfer job was writing to their folder (e.g. a split-view pane or
    /// background tab not reloaded by `conclude_operation_in`).
    pub(super) fn flush_deferred_reloads(&self) {
        let candidates = self.imp().file_operations.borrow_mut().take_deferred_reloads();
        for id in candidates {
            let uri = self
                .imp()
                .session
                .borrow()
                .tab(id)
                .map(|tab| tab.uri().to_owned());
            let Some(uri) = uri else { continue };
            {
                let mut operations = self.imp().file_operations.borrow_mut();
                if operations.touches_folder(&uri) {
                    operations.defer_reload(id);
                    continue;
                }
            }
            self.folder_changed(id);
        }
    }

    fn start_listing(
        &self,
        id: TabId,
        start: &LoadStart,
        mode: LoadMode,
        reconcile_cached: bool,
        mount_retry: MountRetry,
    ) -> loader::Listing {
        let run = Rc::new(LoadRun {
            tab: id,
            uri: start.uri.clone(),
            generation: start.generation,
            was_shown: start.was_shown,
            mode,
            reconcile_cached,
            mount_retry,
            held_rows: RefCell::default(),
        });
        let batch_run = Rc::clone(&run);
        if Page::from_uri(&start.uri) == Some(Page::Network) {
            return loader::list_network(
                self.context().network().discoverer(),
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    move |entries| window.receive_batch(&batch_run, entries)
                ),
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    move |problem| window.finish_network_listing(&run, problem)
                ),
            );
        }
        if let Some(inside) = ArchiveLocation::from_uri(&start.uri) {
            return loader::list_archive_folder(
                &inside,
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    move |entries| window.receive_batch(&batch_run, entries)
                ),
                glib::clone!(
                    #[weak(rename_to = window)]
                    self,
                    move |result: Result<String, EntryError>| {
                        let notice = result.as_ref().ok().cloned().unwrap_or_default();
                        window.finish_load(&run, result.map(|_| ()));
                        window.show_listing_notice(&run, &notice);
                    }
                ),
            );
        }
        let window = self.downgrade();
        self.list_prepared(
            id,
            &start.uri,
            mode == LoadMode::Navigate && mount_retry == MountRetry::Allowed,
            async move |entries| {
                let mut remaining = entries.into_iter();
                // Always offer a chance to switch tabs after the first
                // screenful. Only a foreground Details view benefits from
                // sorting large runs. Keep tile and background work small.
                let mut first = true;
                while remaining.len() > TILE_BATCH && !batch_run.holds_rows() {
                    let Some(window) = window.upgrade() else { return };
                    let limit = if !first
                        && window.imp().session.borrow().is_active(batch_run.tab)
                        && window.folder_pane().view() == super::folder_pane::FolderView::Details
                    {
                        DETAILS_BATCH
                    } else {
                        TILE_BATCH
                    };
                    first = false;
                    if remaining.len() <= limit {
                        break;
                    }
                    if !window.append_listing_rows(&batch_run, remaining.by_ref().take(limit)) {
                        return;
                    }
                    drop(window);
                    // Input and drawing sources get a turn before more model work.
                    glib::timeout_future_with_priority(glib::Priority::DEFAULT_IDLE, Duration::ZERO).await;
                }
                if let Some(window) = window.upgrade() {
                    window.receive_batch(&batch_run, remaining.collect());
                }
            },
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |result| window.finish_load(&run, result)
            ),
        )
    }

    fn receive_batch(&self, run: &LoadRun, entries: Vec<Entry>) {
        if run.holds_rows() {
            if self.imp().session.borrow().accepts(run.tab, run.generation) {
                run.held_rows.borrow_mut().extend(entries);
            }
            return;
        }
        if self.append_listing_rows(run, entries) {
            self.redraw_pane(run.tab);
        }
    }

    fn append_listing_rows(&self, run: &LoadRun, entries: impl IntoIterator<Item = Entry>) -> bool {
        if !self.imp().session.borrow().accepts(run.tab, run.generation) {
            return false;
        }
        let Some(store) = self.tab_store(run.tab) else {
            return false;
        };
        let mut items: Vec<FileItem> = entries.into_iter().map(FileItem::new).collect();
        // Give GTK a sorted run for the default order. The actual column,
        // grouping and per-folder options stay with the existing sorter.
        if items.len() >= 1024 {
            items.sort_by(|a, b| {
                b.entry()
                    .is_dir
                    .cmp(&a.entry().is_dir)
                    .then_with(|| a.sort_name().key.natural_cmp(b.sort_name().key))
            });
        }
        store.splice(store.n_items(), 0, &items);
        true
    }

    fn finish_load(&self, run: &LoadRun, result: Result<(), EntryError>) {
        let id = run.tab;
        if !self.imp().session.borrow().accepts(id, run.generation) {
            return;
        }
        let is_listed = result.is_ok();
        let waits_to_mount = self
            .imp()
            .session
            .borrow()
            .tab(id)
            .is_some_and(|tab| tab.waits_to_mount);
        let may_mount = run.mount_retry == MountRetry::Allowed && !waits_to_mount;
        match result {
            Ok(()) if run.holds_rows() => self.merge_rows(id, run.held_rows.take()),
            Ok(()) | Err(EntryError::Cancelled) => {}
            Err(EntryError::NotDirectory(_)) => {
                self.imp().directory_cache.borrow_mut().invalidate(&run.uri);
                self.open_folder_of_file(id, run.mode);
                return;
            }
            Err(error @ EntryError::NotFound(_)) if run.mode == LoadMode::Reload && run.was_shown => {
                self.imp().directory_cache.borrow_mut().invalidate(&run.uri);
                self.leave_removed_folder(run, error);
                return;
            }
            Err(error) if error.needs_mount() && may_mount => {
                self.imp().directory_cache.borrow_mut().invalidate(&run.uri);
                self.mount_and_list_again(run);
                return;
            }
            Err(error @ EntryError::PermissionDenied(_)) if self.may_leave_denied_folder(run) => {
                self.imp().directory_cache.borrow_mut().invalidate(&run.uri);
                self.leave_denied_folder(run, &error);
                return;
            }
            Err(error) => {
                self.imp().directory_cache.borrow_mut().invalidate(&run.uri);
                let fail_mode = if run.reconcile_cached {
                    LoadMode::Reload
                } else {
                    run.mode
                };
                self.fail_load(id, fail_mode, error);
            }
        }
        if is_listed {
            self.cache_listed_store(id, &run.uri);
            // NET-016: a listed share joins Network for the session only.
            self.context().remember_network(&run.uri);
            // OPEN-025: a folder on disk or on a share that was visited and
            // listed joins the desktop's recent list; the landing pages and
            // the Recycle Bin are not places to reopen.
            let is_folder = run.uri.starts_with("file://") || run.uri.starts_with("smb://");
            let remembers = self.context().recent_policy().remember;
            if run.mode == LoadMode::Navigate && is_folder && remembers {
                add_to_desktop_history(&run.uri, FOLDER_CONTENT_TYPE);
            }
            // SRCH-041: a folder the user went to and that listed counts
            // towards indexing frequently opened folders; a refresh, or a
            // listing that failed or was superseded, does not. The cache
            // ignores it while that switch is off.
            if run.mode == LoadMode::Navigate && self.imp().session.borrow().is_active(id) {
                self.context().search_cache().folder_opened(&run.uri);
            }
        }
        let end = self.imp().session.borrow_mut().end_listing(id);
        if end == ListingEnd::TabClosed {
            return;
        }
        self.apply_measured_folder_sizes(id);
        if self.imp().session.borrow().is_active(id) {
            self.restore_selection(id);
            self.update_content();
            self.update_details_pane();
            self.focus_new_file_list();
            self.restore_scroll_after_listing(id);
            self.restore_expanded_after_listing(id);
            self.reveal_located_item(id);
            self.ensure_selected_item_focus();
            if is_listed {
                // Searches keep a separate result store. A cache refresh
                // may have merged the old listing while this reload was
                // running; show the completed listing's matches now.
                self.refresh_search_after_listing();
                self.prefetch_folder_previews(&run.uri);
            }
        } else {
            self.finish_beside_listing(id);
        }
        if end == ListingEnd::ListAgain {
            self.folder_changed(id);
        }
    }

    /// When the folder view already holds keyboard focus and has a restored
    /// selection (for instance after going Back), ensure GTK hands focus to
    /// the realized item widget once layout completes rather than leaving
    /// focus on the list/grid container.
    fn ensure_selected_item_focus(&self) {
        let pane = self.folder_pane();
        if !pane.lists_items() || !pane.shows_rows() || !pane.view_has_focus() {
            return;
        }
        if pane.focused_position().is_some() || pane.model().first_selected().is_none() {
            return;
        }
        glib::idle_add_local_once(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move || {
                let pane = window.folder_pane();
                if pane.lists_items()
                    && pane.shows_rows()
                    && pane.view_has_focus()
                    && pane.focused_position().is_none()
                {
                    if let Some(selected) = pane.model().first_selected() {
                        pane.focus_item(selected);
                    }
                }
            }
        ));
    }

    /// Schedules low-priority background pre-caching of previews for all
    /// eligible items in the active folder so scrolling reveals thumbnails
    /// immediately without waiting for cells to bind.
    pub(super) fn prefetch_folder_previews(&self, uri: &str) {
        self.imp().preview_prefetch.borrow_mut().take();
        let pane = self.folder_pane();
        if !pane.lists_items() || !pane.shows_rows() {
            return;
        }
        let options = self.context().settings_data().preferences.view_options;
        let is_remote = self.is_remote_folder(uri);
        let policy = crate::thumbnails::PreviewPolicy::for_folder(&options, is_remote);
        if !policy.shown {
            return;
        }
        let scale = pane.scale_factor().max(1);
        let logical = match pane.view() {
            super::folder_pane::FolderView::Icons(size) => size.pixels(),
            super::folder_pane::FolderView::Tiles | super::folder_pane::FolderView::Content => 64,
            super::folder_pane::FolderView::Details | super::folder_pane::FolderView::Compact => 48,
        };
        let pixels = (logical * scale).clamp(
            ox_core::entry::ThumbnailFlavor::Normal.pixels(),
            ox_core::entry::ThumbnailFlavor::Large.pixels(),
        );
        let model = pane.model();
        let count = model.n_items();
        let mut requests = Vec::new();
        for pos in 0..count {
            let Some(item) = model.item(pos) else { continue };
            if let Some(request) = policy.request(item.entry(), pixels) {
                requests.push(request);
            }
        }
        let prefetch = crate::thumbnails::prefetch_folder(requests);
        self.imp().preview_prefetch.replace(prefetch);
    }

    /// Ends a listing of Network: `problem` says why discovery could not
    /// run, which the info bar shows while Network is in front, or is
    /// `None` when it ran. The listing itself succeeded, with what it
    /// found.
    fn finish_network_listing(&self, run: &LoadRun, problem: Option<String>) {
        if !self.imp().session.borrow().accepts(run.tab, run.generation) {
            return;
        }
        self.network().set_discovery_problem(problem);
        self.finish_load(run, Ok(()));
        self.show_network_info_bar();
    }

    /// Shows `notice`, what a ZIP's listing left out, in the message line
    /// while the tab that listed it is in front, as the "Compressed
    /// folder" window shows it under its list (ARC-004, ARC-026).
    fn show_listing_notice(&self, run: &LoadRun, notice: &str) {
        let session = self.imp().session.borrow();
        let is_shown = session.is_active(run.tab) && session.accepts(run.tab, run.generation);
        drop(session);
        if is_shown && !notice.is_empty() {
            self.show_message(notice);
        }
    }

    /// Merges a completed reload into the rows, keeping unchanged items.
    fn merge_rows(&self, id: TabId, entries: Vec<Entry>) {
        let Some(store) = self.tab_store(id) else { return };
        self.change_model(|| reconcile::update_in_place(&store, entries));
    }

    /// Snapshots tab `id`'s listed rows into the window's bounded directory cache,
    /// seeds the sidebar's persistent folder tree cache, and schedules low-priority
    /// one-level lookahead prefetching for the active local folder.
    fn cache_listed_store(&self, id: TabId, uri: &str) {
        let Some(store) = self.tab_store(id) else { return };
        let entries: Vec<Entry> = store
            .iter::<FileItem>()
            .filter_map(Result::ok)
            .map(|item| item.entry().clone())
            .collect();
        self.sidebar().seed_branch_folders(uri, &entries);
        let is_active = self.imp().session.borrow().is_active(id);
        if is_active && uri.starts_with("file://") {
            let show_hidden = self.sidebar().branch_options().show_hidden;
            let subfolders: Vec<String> = entries
                .iter()
                .filter(|entry| {
                    entry.kind == ox_core::entry::EntryKind::Directory
                        && !entry.is_symlink
                        && (show_hidden || !entry.is_hidden)
                })
                .map(|entry| entry.uri.clone())
                .collect();
            self.sidebar().prefetch_subfolders(subfolders);
        }
        self.imp().directory_cache.borrow_mut().put(uri, entries);
    }

    /// Records why a listing failed and stops watching a folder that cannot
    /// be read. A failed reload shows the error instead of stale rows; a
    /// first listing keeps the rows that arrived, with the error above them.
    fn fail_load(&self, id: TabId, mode: LoadMode, error: EntryError) {
        if mode == LoadMode::Reload {
            self.clear_rows(id);
        }
        if let Some(tab) = self.imp().session.borrow_mut().tab_mut(id) {
            tab.error = Some(error);
            tab.watch = None;
        }
    }

    /// Selects the tab's saved selection again, and scrolls to its first
    /// item when a Show in folder request asked for that, or starts
    /// renaming it when Tab moved a rename on to it (OPS-012).
    fn restore_selection(&self, id: TabId) {
        let (selected, reveals, renames) = {
            let mut session = self.imp().session.borrow_mut();
            let Some(tab) = session.tab_mut(id) else { return };
            // A share left unmounted for another application has no rows:
            // what it asked to select waits for the listing after Try again.
            if tab.waits_to_mount && tab.error.is_some() {
                return;
            }
            (
                tab.selected.clone(),
                std::mem::take(&mut tab.reveals_selection),
                std::mem::take(&mut tab.renames_selection),
            )
        };
        self.change_model(|| self.folder_pane().model().select_uris(&selected));
        let model = self.folder_pane().model();
        let selected_count = model.selected_count();
        if reveals || renames {
            match (selected_count, model.first_selected()) {
                // One item, such as the one after a deletion, also becomes the
                // range anchor.
                (1, Some(only)) => self.change_model(|| self.folder_pane().select_and_reveal(only)),
                (count, Some(first)) if count > 1 => self.folder_pane().reveal(first),
                _ => {}
            }
        }
        if renames && selected_count > 0 {
            self.continue_renaming();
        }
    }

    /// Puts the view back where a moved tab (TAB-039) or Back and Forward
    /// (NAV-008) left it, now that its items are listed: the scroll
    /// position, and, while the list has keyboard focus, the first
    /// selected item as the current one.
    fn restore_scroll_after_listing(&self, id: TabId) {
        let scroll = {
            let mut session = self.imp().session.borrow_mut();
            session
                .tab_mut(id)
                .and_then(|tab| tab.scroll_after_listing.take())
        };
        let Some(scroll) = scroll else { return };
        let pane = self.folder_pane();
        if let (true, Some(current)) = (pane.view_has_focus(), pane.model().first_selected()) {
            pane.focus_item(current);
        }
        pane.restore_scroll_position(scroll);
    }

    /// The tab's location is a file: show its folder (or home) in place of
    /// the file, and open the file when the user navigated to it. A reload
    /// never opens anything, so a folder replaced by a file cannot start an
    /// application by itself (`load()` in app.js, `not-directory`).
    fn open_folder_of_file(&self, id: TabId, mode: LoadMode) {
        let home = self.imp().locations.borrow().home_uri();
        let file = {
            let mut session = self.imp().session.borrow_mut();
            let Some(tab) = session.tab_mut(id) else { return };
            let file = tab.uri().to_owned();
            let folder = parent_location(&file).unwrap_or(home);
            tab.history.replace_current(&folder);
            tab.listing_state.stop();
            tab.watch = None;
            file
        };
        if self.imp().session.borrow().is_active(id) {
            self.render_navigation();
        }
        // A file inside a ZIP is selected in its folder, not opened
        // (ARC-026).
        if let Some(inside) = ArchiveLocation::from_uri(&file) {
            // A path typed through the ZIP names the file like a folder
            // (`Docs/a.txt/`); the row is the file's own location.
            let item = inside.member(inside.member.trim_end_matches('/')).uri();
            if let Some(tab) = self.imp().session.borrow_mut().tab_mut(id) {
                tab.selected = vec![item];
                tab.reveals_selection = true;
            }
            self.load_tab(id, LoadMode::Navigate);
            return;
        }
        self.load_tab(id, LoadMode::Navigate);
        if mode == LoadMode::Navigate {
            self.open_file_location(id, &file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// parity: TAB-056
    #[test]
    fn only_a_background_network_tab_waits_to_be_shown() {
        assert!(waits_until_shown(false, "smb://nas/media"));
        assert!(!waits_until_shown(true, "smb://nas/media"));
        assert!(!waits_until_shown(false, "file:///home/demo"));
    }
}
