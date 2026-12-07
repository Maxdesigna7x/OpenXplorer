// SPDX-License-Identifier: AGPL-3.0-only
//! Folders expanded directly beneath mounted drives in the navigation pane.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};
use ox_core::entry::{Entry, EntryKind};
use ox_core::settings::FolderTreeOptions;
use ox_core::tree_cache::{
    local_dir_mtime, revalidate_subfolders_fast, scan_subfolders_fast, CachedSubfolder, CachedTreeFolder,
    TreeCache,
};

use crate::icons::{Art, Icon};
use crate::volumes::VolumeKind;
use crate::window::place_menus::PlaceMenu;

use super::entries::{RowLevel, RowTarget, Section, SidebarEntry};
use super::{row, BrowserWindow, HiddenRow, Sidebar};

/// Maximum direct subfolders proactively pre-cached after a folder finishes listing.
const MAX_PREFETCH_SUBFOLDERS: usize = 12;
/// Quiet delay before proactive background lookahead starts.
const PREFETCH_DEBOUNCE: Duration = Duration::from_millis(200);

#[derive(Debug, Default)]
pub(super) struct Branches {
    options: FolderTreeOptions,
    expanded: HashSet<String>,
    folders: HashMap<String, Vec<SidebarEntry>>,
    loading: HashMap<String, u64>,
    has_children: HashMap<String, bool>,
    probing: bool,
    rebuild_pending: bool,
    next_request: u64,
    prefetch_gen: u64,
}

impl Sidebar {
    pub(in crate::window) fn branch_options(&self) -> FolderTreeOptions {
        self.imp().branches.borrow().options
    }

    pub(in crate::window) fn set_branch_options(&self, options: FolderTreeOptions) {
        let old = self.imp().branches.borrow().options;
        self.imp().branches.borrow_mut().options = options;
        if old.show_hidden != options.show_hidden {
            self.refresh_branches();
        } else {
            self.rebuild_branches();
        }
        if !old.shown && options.shown {
            self.follow_selected_drive();
        }
    }

    fn drive_key(&self, entry: &SidebarEntry) -> Option<String> {
        if entry.section != Section::ThisPc {
            return None;
        }
        let RowTarget::Location(uri) = &entry.target else {
            return None;
        };
        if matches!(entry.level, RowLevel::Descendant(_)) {
            return Some(uri.clone());
        }
        if !matches!(
            entry.menu,
            Some(PlaceMenu::Drive {
                kind: VolumeKind::Drive,
                ..
            })
        ) {
            return None;
        }
        let uri = self.root().and_downcast::<BrowserWindow>().map_or_else(
            || uri.clone(),
            |window| window.flatpak_root_destination(uri.clone()),
        );
        Some(gio::File::for_uri(&uri).uri().to_string())
    }

    pub(super) fn build_sidebar_row(&self, entry: &SidebarEntry) -> gtk::ListBoxRow {
        let branch = self
            .branch_options()
            .shown
            .then(|| self.drive_key(entry))
            .flatten();
        let expanded = branch
            .as_ref()
            .map(|uri| self.imp().branches.borrow().expanded.contains(uri));
        let can_expand = branch.as_ref().is_some_and(|uri| self.has_children(uri));
        let row = row::sidebar_row(entry, self.row_look(), self.is_collapsed(entry.section), expanded);
        if let Some((uri, expanded)) = branch.zip(expanded) {
            if let Some(chevron) = row::chevron(&row) {
                chevron.set_visible(can_expand);
                row.update_state(&[gtk::accessible::State::Expanded(can_expand.then_some(expanded))]);
                chevron.connect_clicked(glib::clone!(
                    #[weak(rename_to = sidebar)]
                    self,
                    move |_| {
                        let is_expanded = sidebar.imp().branches.borrow().expanded.contains(&uri);
                        sidebar.set_branch(&uri, !is_expanded);
                    }
                ));
            }
        }
        row
    }

    fn tree_cache(&self) -> Option<Arc<TreeCache>> {
        self.root()
            .and_downcast::<BrowserWindow>()
            .map(|window| window.context().tree_cache())
    }

    fn has_children(&self, uri: &str) -> bool {
        let show_hidden = self.branch_options().show_hidden;
        let branches = self.imp().branches.borrow();
        if let Some(children) = branches.folders.get(uri) {
            return !children.is_empty();
        }
        if let Some(&known) = branches.has_children.get(uri) {
            return known;
        }
        drop(branches);
        self.tree_cache()
            .and_then(|cache| cache.get(uri))
            .is_some_and(|folder| folder.has_children(show_hidden))
    }

    fn queue_branch_redraw(&self) {
        if self.imp().branches.borrow().rebuild_pending {
            return;
        }
        self.imp().branches.borrow_mut().rebuild_pending = true;
        glib::idle_add_local_once(glib::clone!(
            #[weak(rename_to = sidebar)]
            self,
            move || {
                sidebar.imp().branches.borrow_mut().rebuild_pending = false;
                sidebar.rebuild_branches();
                sidebar.scroll_to_active_row();
            }
        ));
    }

    fn scroll_to_active_row(&self) {
        if !self.branch_options().auto_scroll {
            return;
        }
        let Some(row) = self
            .list()
            .selected_row()
            .filter(|row| row.has_css_class("branch"))
        else {
            return;
        };
        let exact = {
            let entries = self.imp().entries.borrow();
            let location = self.imp().location.borrow();
            usize::try_from(row.index()).ok().and_then(|index| entries.get(index))
                .is_some_and(|entry| matches!(&entry.target, RowTarget::Location(uri) if Some(uri) == location.as_ref()))
        };
        if exact && row.is_mapped() {
            row.add_tick_callback(|row, _| {
                if row.is_selected() && row.height() > 0 {
                    if let Some(viewport) = row
                        .ancestor(gtk::Viewport::static_type())
                        .and_downcast::<gtk::Viewport>()
                    {
                        if let Some(bounds) = row.compute_bounds(&viewport) {
                            let Some(adjustment) = viewport.vadjustment() else {
                                return glib::ControlFlow::Break;
                            };
                            let top = f64::from(bounds.y()) + adjustment.value();
                            adjustment.clamp_page(top, top + f64::from(bounds.height()));
                        }
                    }
                }
                glib::ControlFlow::Break
            });
        }
    }

    pub(super) fn rebuild_branches(&self) {
        let focused = self.focused_entry().map(|entry| entry.target);
        let mut rows = Vec::new();
        {
            let branches = self.imp().branches.borrow();
            for (entry, hidden) in self.imp().base_rows.borrow().iter() {
                rows.push((entry.clone(), *hidden));
                if branches.options.shown {
                    if let Some(uri) = self.drive_key(entry) {
                        branches.append(&mut rows, &uri, 2, *hidden);
                    }
                }
            }
        }
        let (entries, hidden) = rows.into_iter().unzip();
        self.set_entries(entries);
        self.mark_hidden(hidden);
        self.highlight_location();
        self.start_branch_probe();
        if let Some(target) = focused {
            let index = self
                .imp()
                .entries
                .borrow()
                .iter()
                .position(|entry| entry.target == target);
            if let Some(row) = index.and_then(|index| self.list().row_at_index(i32::try_from(index).ok()?)) {
                if row.is_visible() {
                    row.grab_focus();
                    self.highlight_location();
                }
            }
        }
    }

    pub(super) fn start_branch_probe(&self) {
        let mut branches = self.imp().branches.borrow_mut();
        if branches.probing || !branches.options.shown {
            return;
        }
        branches.probing = true;
        drop(branches);
        let sidebar = self.downgrade();
        glib::spawn_future_local(async move {
            while let Some(sidebar) = sidebar.upgrade() {
                let Some(uri) = sidebar.next_probe() else {
                    sidebar.imp().branches.borrow_mut().probing = false;
                    break;
                };
                let hidden = sidebar.branch_options().show_hidden;
                let cache = sidebar.tree_cache();
                if let Some(cached) = cache.as_ref().and_then(|cache| cache.get(&uri)) {
                    let has_any = cached.has_children(hidden);
                    let entries = sidebar_entries_from_cached(&cached, hidden);
                    {
                        let mut branches = sidebar.imp().branches.borrow_mut();
                        branches.has_children.insert(uri.clone(), has_any);
                        branches.folders.entry(uri.clone()).or_insert(entries);
                    }
                    sidebar.update_branch_chevrons(&uri);
                    continue;
                }
                let weak = sidebar.downgrade();
                drop(sidebar);
                let scanned = if uri.starts_with("file://") {
                    let scan_uri = uri.clone();
                    gio::spawn_blocking(move || scan_subfolders_fast(&scan_uri))
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let result = if let Some(folder) = scanned {
                    let has_any = folder.has_children(hidden);
                    if let Some(cache) = cache {
                        cache.put(&uri, folder.clone());
                    }
                    let Some(sidebar) = weak.upgrade() else { break };
                    if sidebar.branch_options().show_hidden != hidden {
                        continue;
                    }
                    let entries = sidebar_entries_from_cached(&folder, hidden);
                    {
                        let mut branches = sidebar.imp().branches.borrow_mut();
                        branches.has_children.insert(uri.clone(), has_any);
                        branches.folders.entry(uri.clone()).or_insert(entries);
                    }
                    sidebar.update_branch_chevrons(&uri);
                    continue;
                } else {
                    probe_folders(&uri, hidden).await
                };
                let Some(sidebar) = weak.upgrade() else { break };
                if sidebar.branch_options().show_hidden != hidden {
                    continue;
                }
                sidebar
                    .imp()
                    .branches
                    .borrow_mut()
                    .has_children
                    .insert(uri.clone(), result);
                sidebar.update_branch_chevrons(&uri);
            }
        });
    }

    fn next_probe(&self) -> Option<String> {
        let branches = self.imp().branches.borrow();
        if !branches.options.shown || self.is_collapsed(Section::ThisPc) {
            return None;
        }
        self.imp()
            .entries
            .borrow()
            .iter()
            .filter_map(|entry| self.drive_key(entry))
            .find(|uri| {
                !branches.folders.contains_key(uri)
                    && !branches.has_children.contains_key(uri)
                    && !branches.loading.contains_key(uri)
            })
    }

    fn update_branch_chevrons(&self, uri: &str) {
        let visible = self.has_children(uri);
        let expanded = self.imp().branches.borrow().expanded.contains(uri);
        for (index, entry) in self.imp().entries.borrow().iter().enumerate() {
            if self.drive_key(entry).as_deref() == Some(uri) {
                if let Some(row) = i32::try_from(index)
                    .ok()
                    .and_then(|index| self.list().row_at_index(index))
                {
                    if let Some(chevron) = row::chevron(&row) {
                        chevron.set_visible(visible);
                        row.update_state(&[gtk::accessible::State::Expanded(visible.then_some(expanded))]);
                    }
                }
            }
        }
    }

    pub(super) fn follow_selected_drive(&self) {
        let location = self.imp().location.borrow().clone();
        if let Some(uri) = location {
            self.follow_drive_path(&uri);
        }
    }

    pub(super) fn follow_drive_path(&self, uri: &str) {
        if !self.branch_options().shown || self.is_collapsed(Section::ThisPc) {
            return;
        }
        let target = gio::File::for_uri(uri);
        let drive = self
            .imp()
            .base_rows
            .borrow()
            .iter()
            .filter_map(|(entry, _)| self.drive_key(entry))
            .map(|uri| gio::File::for_uri(&uri))
            .filter(|drive| target.equal(drive) || target.has_prefix(drive))
            .max_by_key(|drive| drive.uri().len());
        let Some(drive) = drive else { return };
        if target.equal(&drive) {
            return;
        }
        // Only the ancestors of the current folder, and the folder itself,
        // are opened. Sibling drives and folders wait for their chevron.
        let mut path = Vec::new();
        let mut folder = target;
        loop {
            path.push(folder.uri().to_string());
            if folder.equal(&drive) {
                break;
            }
            let Some(parent) = folder.parent() else { return };
            folder = parent;
        }
        path.reverse();
        {
            let mut branches = self.imp().branches.borrow_mut();
            for pair in path.windows(2) {
                let parent = &pair[0];
                let child = &pair[1];
                let stale = branches.folders.get(parent).is_some_and(|folders| {
                    !folders
                        .iter()
                        .any(|entry| matches!(&entry.target, RowTarget::Location(uri) if uri == child))
                });
                if stale {
                    branches.folders.remove(parent);
                }
            }
        }
        let mut changed = false;
        for uri in path {
            changed |= self.imp().branches.borrow_mut().expanded.insert(uri.clone());
            self.load_branch(uri);
        }
        if changed {
            self.queue_branch_redraw();
        }
    }

    pub(in crate::window) fn refresh_branches(&self) {
        let expanded = {
            let mut branches = self.imp().branches.borrow_mut();
            branches.folders.clear();
            branches.loading.clear();
            branches.has_children.clear();
            branches.expanded.clone()
        };
        if self.branch_options().shown {
            for uri in expanded {
                self.load_branch(uri);
            }
        }
        self.rebuild_branches();
    }

    pub(super) fn set_focused_branch(&self, expand: bool) -> bool {
        let Some(uri) = self.focused_entry().and_then(|entry| self.drive_key(&entry)) else {
            return false;
        };
        self.branch_options().shown && (!expand || self.has_children(&uri)) && self.set_branch(&uri, expand)
    }

    pub(super) fn open_all_below_focused(&self) -> bool {
        let Some(root) = self
            .focused_entry()
            .and_then(|entry| self.drive_key(&entry))
            .filter(|_| self.branch_options().shown)
        else {
            return false;
        };
        let sidebar = self.downgrade();
        glib::spawn_future_local(async move {
            let mut pending = vec![(root, 0)];
            let mut count = 0;
            while let Some((uri, depth)) = pending.pop() {
                let Some(sidebar) = sidebar.upgrade() else { return };
                let options = sidebar.branch_options();
                if !options.shown || count == 1_000 {
                    break;
                }
                count += 1;
                let known = sidebar.imp().branches.borrow().folders.get(&uri).cloned();
                let children = match known {
                    Some(children) => Some(children),
                    None => read_folders(&uri, options.show_hidden).await,
                };
                let Some(children) = children else { continue };
                if depth < 32 {
                    pending.extend(
                        children
                            .iter()
                            .rev()
                            .filter_map(|entry| match &entry.target {
                                RowTarget::Location(uri) => Some((uri.clone(), depth + 1)),
                                _ => None,
                            })
                            .take(1_000 - count),
                    );
                }
                let mut branches = sidebar.imp().branches.borrow_mut();
                branches.expanded.insert(uri.clone());
                branches.folders.insert(uri, children);
            }
            if let Some(sidebar) = sidebar.upgrade() {
                sidebar.rebuild_branches();
            }
        });
        true
    }

    fn set_branch(&self, uri: &str, expand: bool) -> bool {
        let changed = {
            let mut branches = self.imp().branches.borrow_mut();
            if expand {
                branches.expanded.insert(uri.to_owned())
            } else {
                branches.expanded.remove(uri)
            }
        };
        if !changed {
            return false;
        }
        if !self.toggle_branch_in_place(uri, expand) {
            if expand {
                self.load_branch(uri.to_owned());
            }
            self.rebuild_branches();
            return true;
        }
        if expand {
            self.load_branch(uri.to_owned());
            self.start_branch_probe();
        }
        true
    }

    /// Expands or collapses `uri` surgically in place without destroying or
    /// rebuilding unrelated sidebar rows (or re-querying drive capacity bars).
    /// Returns `false` if `uri` is not currently rendered in the list.
    fn toggle_branch_in_place(&self, uri: &str, expand: bool) -> bool {
        let target_info = {
            let entries = self.imp().entries.borrow();
            let hidden = self.imp().hidden_rows.borrow();
            entries.iter().enumerate().find_map(|(index, entry)| {
                (self.drive_key(entry).as_deref() == Some(uri)).then(|| {
                    (
                        index,
                        entry.label.clone(),
                        entry.level.depth(),
                        hidden.get(index).copied().unwrap_or(HiddenRow::Shown),
                    )
                })
            })
        };
        let Some((index, parent_label, parent_depth, parent_hidden)) = target_info else {
            return false;
        };
        let Ok(parent_pos) = i32::try_from(index) else {
            return false;
        };
        let Some(parent_row) = self.list().row_at_index(parent_pos) else {
            return false;
        };
        if let Some(chevron) = row::chevron(&parent_row) {
            row::draw_named_chevron(&chevron, &parent_label, expand);
            parent_row.update_state(&[gtk::accessible::State::Expanded(Some(expand))]);
        }

        if !expand {
            let descendant_count = {
                let entries = self.imp().entries.borrow();
                entries[index + 1..]
                    .iter()
                    .take_while(|entry| {
                        entry.section == Section::ThisPc && entry.level.depth() > parent_depth
                    })
                    .count()
            };
            if descendant_count > 0 {
                let list = self.list();
                let mut next = parent_row.next_sibling();
                for _ in 0..descendant_count {
                    let Some(widget) = next else { break };
                    next = widget.next_sibling();
                    list.remove(&widget);
                }
                self.imp()
                    .entries
                    .borrow_mut()
                    .drain(index + 1..index + 1 + descendant_count);
                let mut hidden_rows = self.imp().hidden_rows.borrow_mut();
                let end = (index + 1 + descendant_count).min(hidden_rows.len());
                if index + 1 < end {
                    hidden_rows.drain(index + 1..end);
                }
            }
            self.highlight_location();
            return true;
        }

        // Prime from persistent TreeCache into branches.folders if needed so
        // cached folders expand in 0 ms without waiting for a rebuild.
        let needs_prime = !self.imp().branches.borrow().folders.contains_key(uri);
        if needs_prime {
            let hidden = self.branch_options().show_hidden;
            if let Some(folder) = self.tree_cache().and_then(|cache| cache.get(uri)) {
                let entries = sidebar_entries_from_cached(&folder, hidden);
                let mut branches = self.imp().branches.borrow_mut();
                branches
                    .has_children
                    .insert(uri.to_owned(), folder.has_children(hidden));
                branches.folders.insert(uri.to_owned(), entries);
            }
        }

        let mut new_rows = Vec::new();
        {
            let branches = self.imp().branches.borrow();
            branches.append(&mut new_rows, uri, parent_depth + 1, parent_hidden);
        }
        if new_rows.is_empty() {
            return true;
        }
        let (new_entries, new_hidden): (Vec<_>, Vec<_>) = new_rows.into_iter().unzip();
        let built: Vec<gtk::ListBoxRow> = new_entries
            .iter()
            .zip(new_hidden.iter())
            .map(|(entry, state)| {
                let row = self.build_sidebar_row(entry);
                if *state != HiddenRow::Shown {
                    row.add_css_class(super::HIDDEN_ROW_CLASS);
                }
                row
            })
            .collect();
        // Update backing vectors before inserting so GTK's header_func sees the new entries.
        self.imp()
            .entries
            .borrow_mut()
            .splice(index + 1..index + 1, new_entries);
        {
            let mut hidden_rows = self.imp().hidden_rows.borrow_mut();
            let pos = (index + 1).min(hidden_rows.len());
            hidden_rows.splice(pos..pos, new_hidden);
        }
        let list = self.list();
        for (offset, row) in built.iter().enumerate() {
            if let Ok(insert_at) = i32::try_from(index + 1 + offset) {
                list.insert(row, insert_at);
            }
        }
        self.highlight_location();
        true
    }

    /// Refreshes the rendered children of an already-expanded branch in place
    /// without rebuilding the rest of the sidebar.
    fn replace_branch_children_in_place(&self, uri: &str) -> bool {
        if !self.imp().branches.borrow().expanded.contains(uri) {
            return true;
        }
        if !self.toggle_branch_in_place(uri, false) {
            return false;
        }
        self.toggle_branch_in_place(uri, true)
    }

    fn load_branch(&self, uri: String) {
        let cache = self.tree_cache();
        let cached = cache.as_ref().and_then(|cache| cache.get(&uri));
        let (request, hidden, cached_mtime) = {
            let mut branches = self.imp().branches.borrow_mut();
            if branches.loading.contains_key(&uri) || branches.folders.contains_key(&uri) {
                return;
            }
            let hidden = branches.options.show_hidden;
            if let Some(folder) = cached.as_ref() {
                let entries = sidebar_entries_from_cached(folder, hidden);
                branches
                    .has_children
                    .insert(uri.clone(), folder.has_children(hidden));
                branches.folders.insert(uri.clone(), entries);
            }
            branches.next_request += 1;
            let request = branches.next_request;
            branches.loading.insert(uri.clone(), request);
            (request, hidden, cached.as_ref().and_then(|f| f.parent_mtime))
        };
        if cached.is_some() {
            self.queue_branch_redraw();
        }
        let sidebar = self.downgrade();
        glib::spawn_future_local(async move {
            let fresh_folder = if uri.starts_with("file://") {
                let scan_uri = uri.clone();
                if cached.is_some() {
                    match gio::spawn_blocking(move || revalidate_subfolders_fast(&scan_uri, cached_mtime))
                        .await
                    {
                        Ok(Ok(Some(fresh))) => Some(Some(fresh)),
                        Ok(Ok(None)) => None, // Unchanged on disk (single stat).
                        _ => Some(None),
                    }
                } else {
                    Some(
                        gio::spawn_blocking(move || scan_subfolders_fast(&scan_uri))
                            .await
                            .ok()
                            .flatten(),
                    )
                }
            } else {
                None
            };
            let Some(sidebar) = sidebar.upgrade() else { return };
            match fresh_folder {
                Some(Some(folder)) => {
                    if let Some(cache) = cache {
                        cache.put(&uri, folder.clone());
                    }
                    let entries = sidebar_entries_from_cached(&folder, hidden);
                    let mut changed = false;
                    {
                        let mut branches = sidebar.imp().branches.borrow_mut();
                        if branches.loading.get(&uri) != Some(&request) {
                            return;
                        }
                        branches.loading.remove(&uri);
                        branches
                            .has_children
                            .insert(uri.clone(), folder.has_children(hidden));
                        if branches.folders.get(&uri) != Some(&entries) {
                            branches.folders.insert(uri.clone(), entries);
                            changed = true;
                        }
                    }
                    if changed {
                        if !sidebar.replace_branch_children_in_place(&uri) {
                            sidebar.queue_branch_redraw();
                        }
                    }
                }
                None if uri.starts_with("file://") => {
                    let mut branches = sidebar.imp().branches.borrow_mut();
                    if branches.loading.get(&uri) == Some(&request) {
                        branches.loading.remove(&uri);
                    }
                }
                _ => {
                    let folders = read_folders(&uri, hidden).await;
                    let mut branches = sidebar.imp().branches.borrow_mut();
                    if branches.loading.get(&uri) != Some(&request) {
                        return;
                    }
                    branches.loading.remove(&uri);
                    if let Some(folders) = folders {
                        branches.folders.insert(uri.clone(), folders);
                        drop(branches);
                        if !sidebar.replace_branch_children_in_place(&uri) {
                            sidebar.queue_branch_redraw();
                        }
                    }
                }
            }
        });
    }

    /// Seeds the sidebar tree and persistent `TreeCache` from entries already
    /// listed by the main folder pane, avoiding duplicate disk reads.
    pub(in crate::window) fn seed_branch_folders(&self, parent_uri: &str, entries: &[Entry]) {
        if !parent_uri.starts_with("file://") {
            return;
        }
        let key = gio::File::for_uri(parent_uri).uri().to_string();
        let mut children: Vec<CachedSubfolder> = entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Directory && !entry.is_symlink)
            .map(|entry| CachedSubfolder {
                name: entry.name.clone(),
                uri: gio::File::for_uri(&entry.uri).uri().to_string(),
                is_hidden: entry.is_hidden,
            })
            .collect();
        children.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        let show_hidden = self.branch_options().show_hidden;
        let cached = CachedTreeFolder {
            parent_mtime: None,
            children,
        };
        let sidebar_entries = sidebar_entries_from_cached(&cached, show_hidden);
        let has_any = cached.has_children(show_hidden);
        let mut redraw = false;
        {
            let mut branches = self.imp().branches.borrow_mut();
            branches.has_children.insert(key.clone(), has_any);
            if branches.expanded.contains(&key) && branches.folders.get(&key) != Some(&sidebar_entries) {
                redraw = true;
            }
            branches.folders.insert(key.clone(), sidebar_entries);
        }
        self.update_branch_chevrons(&key);
        if redraw {
            self.queue_branch_redraw();
        }
        if let Some(cache) = self.tree_cache() {
            let mtime_uri = key.clone();
            let children_for_cache = cached.children;
            glib::spawn_future_local(async move {
                let mtime = gio::spawn_blocking(move || local_dir_mtime(&mtime_uri))
                    .await
                    .ok()
                    .flatten();
                cache.put(
                    &key,
                    CachedTreeFolder {
                        parent_mtime: mtime,
                        children: children_for_cache,
                    },
                );
            });
        }
    }

    /// Cancels any pending or in-flight proactive lookahead prefetch so it
    /// never competes with an active user navigation.
    pub(in crate::window) fn cancel_prefetch(&self) {
        let mut branches = self.imp().branches.borrow_mut();
        branches.prefetch_gen = branches.prefetch_gen.wrapping_add(1);
    }

    /// Proactively pre-caches direct subfolders (one level inward) in the
    /// background at low priority after a brief debounce, one folder at a time.
    pub(in crate::window) fn prefetch_subfolders(&self, uris: Vec<String>) {
        let targets: Vec<String> = uris
            .into_iter()
            .filter(|uri| uri.starts_with("file://"))
            .take(MAX_PREFETCH_SUBFOLDERS)
            .collect();
        if targets.is_empty() {
            return;
        }
        let gen = {
            let mut branches = self.imp().branches.borrow_mut();
            branches.prefetch_gen = branches.prefetch_gen.wrapping_add(1);
            branches.prefetch_gen
        };
        let weak_sidebar = self.downgrade();
        glib::spawn_future_local(async move {
            glib::timeout_future(PREFETCH_DEBOUNCE).await;
            for uri in targets {
                let Some(sidebar) = weak_sidebar.upgrade() else {
                    return;
                };
                if sidebar.imp().branches.borrow().prefetch_gen != gen {
                    return;
                }
                let Some(cache) = sidebar.tree_cache() else { return };
                let key = gio::File::for_uri(&uri).uri().to_string();
                let cached_mtime = cache.get(&key).and_then(|f| f.parent_mtime);
                let hidden = sidebar.branch_options().show_hidden;
                drop(sidebar);

                let scan_uri = key.clone();
                let fresh = if cached_mtime.is_some() {
                    gio::spawn_blocking(move || revalidate_subfolders_fast(&scan_uri, cached_mtime))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .flatten()
                } else {
                    gio::spawn_blocking(move || scan_subfolders_fast(&scan_uri))
                        .await
                        .ok()
                        .flatten()
                };

                if let Some(folder) = fresh {
                    cache.put(&key, folder.clone());
                    let Some(sidebar) = weak_sidebar.upgrade() else {
                        return;
                    };
                    if sidebar.imp().branches.borrow().prefetch_gen != gen {
                        return;
                    }
                    let has_any = folder.has_children(hidden);
                    let entries = sidebar_entries_from_cached(&folder, hidden);
                    {
                        let mut branches = sidebar.imp().branches.borrow_mut();
                        branches.has_children.insert(key.clone(), has_any);
                        branches.folders.entry(key.clone()).or_insert(entries);
                    }
                    sidebar.update_branch_chevrons(&key);
                }
                // Yield between prefetched folders so UI events stay responsive.
                glib::timeout_future_with_priority(glib::Priority::LOW, Duration::from_millis(15)).await;
            }
        });
    }
}

impl Branches {
    fn append(&self, rows: &mut Vec<(SidebarEntry, HiddenRow)>, uri: &str, depth: u16, hidden: HiddenRow) {
        if !self.expanded.contains(uri) {
            return;
        }
        if let Some(children) = self.folders.get(uri) {
            for entry in children {
                let mut entry = entry.clone();
                entry.level = RowLevel::Descendant(depth);
                let RowTarget::Location(uri) = entry.target.clone() else {
                    continue;
                };
                rows.push((entry, hidden));
                self.append(rows, &uri, depth + 1, hidden);
            }
        }
    }
}

async fn probe_folders(uri: &str, show_hidden: bool) -> bool {
    let file = gio::File::for_uri(uri);
    let Ok(enumerator) = file
        .enumerate_children_future(
            "standard::type,standard::is-hidden",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            glib::Priority::LOW,
        )
        .await
    else {
        return false;
    };
    while let Ok(infos) = enumerator.next_files_future(32, glib::Priority::LOW).await {
        if infos.is_empty() {
            break;
        }
        if infos
            .iter()
            .any(|info| info.file_type() == gio::FileType::Directory && (show_hidden || !info.is_hidden()))
        {
            return true;
        }
    }
    false
}

async fn read_folders(uri: &str, show_hidden: bool) -> Option<Vec<SidebarEntry>> {
    let file = gio::File::for_uri(uri);
    let enumerator = file
        .enumerate_children_future(
            "standard::name,standard::display-name,standard::type,standard::is-hidden",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            glib::Priority::DEFAULT,
        )
        .await
        .ok()?;
    let mut folders = Vec::new();
    loop {
        let infos = enumerator
            .next_files_future(128, glib::Priority::DEFAULT)
            .await
            .ok()?;
        if infos.is_empty() {
            break;
        }
        for info in infos {
            if info.file_type() != gio::FileType::Directory || (!show_hidden && info.is_hidden()) {
                continue;
            }
            let child = file.child(info.name());
            folders.push(SidebarEntry {
                section: Section::ThisPc,
                level: RowLevel::Descendant(2),
                label: info.display_name().to_string(),
                icon: Art::Glyph(Icon::Folder),
                target: RowTarget::Location(child.uri().to_string()),
                tooltip: child.parse_name().to_string(),
                pinned: false,
                menu: None,
                eject: None,
            });
        }
    }
    let mut keyed: Vec<_> = folders
        .into_iter()
        .map(|entry| (crate::folder_view::sorting::SortKey::new(&entry.label), entry))
        .collect();
    keyed.sort_by(|(left, a), (right, b)| left.natural_cmp(right).then_with(|| a.label.cmp(&b.label)));
    Some(keyed.into_iter().map(|(_, entry)| entry).collect())
}

fn sidebar_entries_from_cached(folder: &CachedTreeFolder, show_hidden: bool) -> Vec<SidebarEntry> {
    let mut keyed: Vec<_> = folder
        .children
        .iter()
        .filter(|child| show_hidden || !child.is_hidden)
        .map(|child| {
            let file = gio::File::for_uri(&child.uri);
            let entry = SidebarEntry {
                section: Section::ThisPc,
                level: RowLevel::Descendant(2),
                label: child.name.clone(),
                icon: Art::Glyph(Icon::Folder),
                target: RowTarget::Location(child.uri.clone()),
                tooltip: file.parse_name().to_string(),
                pinned: false,
                menu: None,
                eject: None,
            };
            (crate::folder_view::sorting::SortKey::new(&entry.label), entry)
        })
        .collect();
    keyed.sort_by(|(left, a), (right, b)| left.natural_cmp(right).then_with(|| a.label.cmp(&b.label)));
    keyed.into_iter().map(|(_, entry)| entry).collect()
}
