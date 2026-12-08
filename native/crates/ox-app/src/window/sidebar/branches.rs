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
use super::{BrowserWindow, HiddenRow, Sidebar, SidebarRowItem};

/// Maximum direct subfolders proactively pre-cached after a folder finishes listing.
const MAX_PREFETCH_SUBFOLDERS: usize = 12;
/// Quiet delay before proactive background lookahead starts.
const PREFETCH_DEBOUNCE: Duration = Duration::from_millis(200);

#[derive(Debug, Default)]
pub(super) struct Branches {
    options: FolderTreeOptions,
    pub(super) expanded: HashSet<String>,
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

    pub(super) fn drive_key(&self, entry: &SidebarEntry) -> Option<String> {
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

    pub(super) fn toggle_branch(&self, uri: &str) {
        let is_expanded = self.imp().branches.borrow().expanded.contains(uri);
        self.set_branch(uri, !is_expanded);
    }

    fn tree_cache(&self) -> Option<Arc<TreeCache>> {
        self.root()
            .and_downcast::<BrowserWindow>()
            .map(|window| window.context().tree_cache())
    }

    pub(super) fn has_children(&self, uri: &str) -> bool {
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
        let position = self.selection().selected();
        let Some(item) = self.selection().selected_item().and_downcast::<SidebarRowItem>() else {
            return;
        };
        let location = self.imp().location.borrow();
        if item.branch_expanded().is_some()
            && matches!(&item.entry().target, RowTarget::Location(uri) if Some(uri) == location.as_ref())
        {
            self.list().scroll_to(position, gtk::ListScrollFlags::NONE, None);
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
        self.set_entries_and_hidden(entries, hidden);
        self.highlight_location();
        self.start_branch_probe();
        if let Some(target) = focused {
            let index = self
                .imp()
                .entries
                .borrow()
                .iter()
                .position(|entry| entry.target == target);
            if let Some(index) = index {
                self.focus_entry(index);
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
                if let Some(item) = self
                    .visible_position_of(index)
                    .and_then(|position| self.store().item(position))
                    .and_downcast::<SidebarRowItem>()
                    .filter(|item| item.branch_expanded().is_some())
                {
                    item.set_can_expand(visible);
                    if let Some((_, row)) = self.realized_row_for_entry(index) {
                        row.set_expanded_visual(&entry.label, expanded, visible);
                    }
                }
            }
        }
    }

    pub(super) fn follow_selected_drive(&self) {
        let location = self.imp().location.borrow().clone();
        if let Some(uri) = location {
            self.follow_drive_path(&uri, true);
        }
    }

    pub(super) fn follow_drive_path(&self, uri: &str, open_drive: bool) {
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
        let drive_uri = drive.uri();
        if !open_drive && !self.imp().branches.borrow().expanded.contains(drive_uri.as_str()) {
            return;
        }
        // Follow the current path below the drive, leaving siblings alone.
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
        let updated_in_place = self.toggle_branch_in_place(uri, expand);
        if expand {
            self.load_branch(uri.to_owned());
            let location = self.imp().location.borrow().clone();
            if let Some(location) =
                location.filter(|location| gio::File::for_uri(location).has_prefix(&gio::File::for_uri(uri)))
            {
                self.follow_drive_path(&location, false);
            }
        }
        if !updated_in_place {
            self.rebuild_branches();
        } else if expand {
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
        if expand && !self.imp().branches.borrow().folders.contains_key(uri) {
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

        let start = index + 1;
        let removed = self.imp().entries.borrow()[start..]
            .iter()
            .take_while(|entry| entry.section == Section::ThisPc && entry.level.depth() > parent_depth)
            .count();
        let mut rows = Vec::new();
        if expand {
            self.imp()
                .branches
                .borrow()
                .append(&mut rows, uri, parent_depth + 1, parent_hidden);
        }

        let store = self.store();
        let position = self.visible_position_of(index);
        if let Some(item) = position
            .and_then(|position| store.item(position))
            .and_downcast::<SidebarRowItem>()
        {
            let can_expand = self.has_children(uri);
            item.set_branch_expanded(Some(expand));
            item.set_can_expand(can_expand);
            if let Some((_, row)) = self.realized_row_for_entry(index) {
                row.set_expanded_visual(&parent_label, expand, can_expand);
            }
        }

        let removed_visible = if self.is_collapsed(Section::ThisPc) {
            0
        } else {
            u32::try_from(removed).expect("visible descendants fit in the list model")
        };
        let items: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, (entry, _))| self.is_entry_visible(entry))
            .map(|(offset, (entry, hidden))| self.make_row_item(entry, *hidden, start + offset))
            .collect();
        let added = rows.len();
        let (entries, hidden): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
        self.imp()
            .entries
            .borrow_mut()
            .splice(start..start + removed, entries);
        self.imp()
            .hidden_rows
            .borrow_mut()
            .splice(start..start + removed, hidden);

        // Even a collapsed section changes the logical indices of later items.
        let splice_at = position.map_or_else(
            || {
                (0..store.n_items())
                    .find(|&pos| {
                        store
                            .item(pos)
                            .and_downcast::<SidebarRowItem>()
                            .is_some_and(|item| item.entry_index() >= start)
                    })
                    .unwrap_or_else(|| store.n_items())
            },
            |position| position + 1,
        );
        if added != removed {
            for pos in splice_at + removed_visible..store.n_items() {
                if let Some(item) = store.item(pos).and_downcast::<SidebarRowItem>() {
                    item.set_entry_index(item.entry_index() - removed + added);
                }
            }
        }
        if removed_visible > 0 || !items.is_empty() {
            store.splice(splice_at, removed_visible, &items);
        }
        self.highlight_location();
        true
    }

    /// Refreshes an expanded branch with a single model splice.
    fn replace_branch_children_in_place(&self, uri: &str) -> bool {
        let expanded = self.imp().branches.borrow().expanded.contains(uri);
        !expanded || self.toggle_branch_in_place(uri, true)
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
