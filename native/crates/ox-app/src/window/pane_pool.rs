// SPDX-License-Identifier: AGPL-3.0-only
//! LRU pool of `FolderPane`s hosted inside a `gtk::Stack` for instant tab
//! switching.
//!
//! Slot 0 is always the template's `folder_pane` (zero extra widgets on single-
//! tab window startup). Additional slots `1..POOL_CAPACITY` are created lazily
//! on demand as tabs are opened and wired with the same window controllers and
//! signals via [`BrowserWindow::wire_pooled_pane`]. Switching back to a tab
//! already in the pool is an O(1) `gtk::Stack::set_visible_child` flip without
//! tearing down or re-sorting its `FolderModel` or `GtkColumnView`/`GtkGridView`.

use std::collections::{HashMap, VecDeque};

use gtk::prelude::*;
use gtk::subclass::prelude::*;

use super::folder_pane::FolderPane;
use super::session::{PaneSide, TabId};
use super::BrowserWindow;

/// Total `FolderPane` slots kept for the start pane (slot 0 = template pane,
/// slots `1..POOL_CAPACITY` = lazily allocated extra panes).
pub(super) const POOL_CAPACITY: usize = 8;

/// Number of extra lazy slots beyond the template `folder_pane`.
pub(super) const EXTRA_POOL_SLOTS: usize = POOL_CAPACITY - 1;

/// How long after a tab took its pane the next spare pane is made while idle.
const SPARE_PANE_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// Bookkeeping for the start-pane LRU pool.
#[derive(Debug)]
pub(super) struct PanePool {
    /// Stack inside `start_pane_column` hosting all allocated start panes.
    stack: Option<gtk::Stack>,
    /// Currently visible slot index in `0..POOL_CAPACITY`.
    active_slot: usize,
    /// Map from `TabId` to its assigned slot index.
    tab_slots: HashMap<TabId, usize>,
    /// Reverse map from slot index to the `TabId` currently owning it.
    slot_tabs: [Option<TabId>; POOL_CAPACITY],
    /// Recency order of allocated slots (front = most recently used).
    lru: VecDeque<usize>,
    /// How many slots have been allocated so far (`1..=POOL_CAPACITY`).
    allocated: usize,
    /// Whether an idle timer is already scheduled to pre-allocate a spare pane.
    spare_scheduled: bool,
}

impl Default for PanePool {
    fn default() -> Self {
        let mut lru = VecDeque::with_capacity(POOL_CAPACITY);
        lru.push_front(0);
        Self {
            stack: None,
            active_slot: 0,
            tab_slots: HashMap::new(),
            slot_tabs: [None; POOL_CAPACITY],
            lru,
            allocated: 1,
            spare_scheduled: false,
        }
    }
}

impl PanePool {
    fn touch(&mut self, slot: usize) {
        self.lru.retain(|&s| s != slot);
        self.lru.push_front(slot);
    }

    fn assign(&mut self, slot: usize, id: TabId) {
        if let Some(old_id) = self.slot_tabs[slot].take() {
            self.tab_slots.remove(&old_id);
        }
        if let Some(old_slot) = self.tab_slots.insert(id, slot) {
            if old_slot != slot {
                self.slot_tabs[old_slot] = None;
            }
        }
        self.slot_tabs[slot] = Some(id);
        self.active_slot = slot;
        self.touch(slot);
    }
}

impl BrowserWindow {
    /// Wraps the template's `folder_pane` inside a zero-transition `gtk::Stack`
    /// in `start_pane_column` so additional pooled panes can be switched in O(1).
    pub(super) fn install_pane_pool(&self) {
        let imp = self.imp();
        let column = &*imp.start_pane_column;
        let initial: FolderPane = imp.folder_pane.get();
        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::None)
            .hhomogeneous(false)
            .vhomogeneous(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        column.remove(&initial);
        stack.add_child(&initial);
        stack.set_visible_child(&initial);
        column.append(&stack);
        imp.pane_pool.borrow_mut().stack = Some(stack);
    }

    /// Returns the `FolderPane` for `slot` (`0` = template `folder_pane`,
    /// `1..POOL_CAPACITY` = extra `OnceCell` slots).
    fn pane_at_slot(&self, slot: usize) -> &FolderPane {
        let imp = self.imp();
        if slot == 0 {
            return &imp.folder_pane;
        }
        imp.pooled_panes[slot - 1]
            .get()
            .expect("allocated pool slot must be initialized")
    }

    /// The currently active start-side `FolderPane`.
    pub(super) fn active_start_pane(&self) -> &FolderPane {
        let slot = self.imp().active_start_slot.get();
        self.pane_at_slot(slot)
    }

    /// Every allocated `FolderPane` in this window (all pooled start panes plus
    /// the split pane), used when propagating window-wide preferences.
    pub(super) fn all_folder_panes(&self) -> Vec<&FolderPane> {
        let imp = self.imp();
        let mut panes = Vec::with_capacity(POOL_CAPACITY + 1);
        panes.push(&*imp.folder_pane);
        for slot in &imp.pooled_panes {
            if let Some(pane) = slot.get() {
                panes.push(pane);
            }
        }
        if let Some(split) = imp.split_pane.get() {
            panes.push(split);
        }
        panes
    }

    /// Activates (or lazily allocates / LRU-recycles) a start-side `FolderPane`
    /// for tab `id`, flipping the `gtk::Stack` to make it visible in O(1).
    pub(super) fn select_start_pane_for_tab(&self, id: TabId) {
        let imp = self.imp();
        let (slot, needs_init, stack) = {
            let mut pool = imp.pane_pool.borrow_mut();
            let Some(stack) = pool.stack.clone() else {
                return;
            };
            if let Some(&existing) = pool.tab_slots.get(&id) {
                pool.active_slot = existing;
                pool.touch(existing);
                (existing, false, stack)
            } else if let Some(free) = (0..pool.allocated).find(|&s| pool.slot_tabs[s].is_none()) {
                pool.assign(free, id);
                (free, false, stack)
            } else if pool.allocated < POOL_CAPACITY {
                let fresh = pool.allocated;
                pool.allocated += 1;
                pool.assign(fresh, id);
                (fresh, true, stack)
            } else {
                let victim = pool
                    .lru
                    .iter()
                    .rev()
                    .copied()
                    .find(|&s| s != pool.active_slot)
                    .unwrap_or(0);
                pool.assign(victim, id);
                (victim, false, stack)
            }
        };

        if needs_init {
            let pane = FolderPane::new();
            pane.set_visible(false);
            stack.add_child(&pane);
            let _ = imp.pooled_panes[slot - 1].set(pane);
            let pane_ref = self.pane_at_slot(slot);
            self.wire_pooled_pane(pane_ref);
        }

        let previous_slot = imp.active_start_slot.replace(slot);
        let pane = self.pane_at_slot(slot);
        if !pane.is_visible() {
            pane.set_visible(true);
        }
        if stack.visible_child().as_ref() != Some(pane.upcast_ref::<gtk::Widget>()) {
            stack.set_visible_child(pane);
        }
        if previous_slot != slot {
            self.pane_at_slot(previous_slot).set_visible(false);
        }
        self.prepare_spare_pane();
    }

    /// Pre-allocates one hidden spare pane while the window is idle when every
    /// allocated slot is occupied, so opening the next tab finds a pane ready.
    fn prepare_spare_pane(&self) {
        let should_schedule = {
            let mut pool = self.imp().pane_pool.borrow_mut();
            let all_used =
                pool.allocated < POOL_CAPACITY && (0..pool.allocated).all(|s| pool.slot_tabs[s].is_some());
            if all_used && !pool.spare_scheduled {
                pool.spare_scheduled = true;
                true
            } else {
                false
            }
        };
        if !should_schedule {
            return;
        }
        gtk::glib::timeout_add_local_full(
            SPARE_PANE_DELAY,
            gtk::glib::Priority::LOW,
            gtk::glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or]
                gtk::glib::ControlFlow::Break,
                move || {
                    let imp = window.imp();
                    let next = {
                        let mut pool = imp.pane_pool.borrow_mut();
                        pool.spare_scheduled = false;
                        let all_used = pool.allocated < POOL_CAPACITY
                            && (0..pool.allocated).all(|s| pool.slot_tabs[s].is_some());
                        if all_used {
                            let fresh = pool.allocated;
                            pool.allocated += 1;
                            pool.lru.push_back(fresh);
                            pool.stack.clone().map(|stack| (fresh, stack))
                        } else {
                            None
                        }
                    };
                    if let Some((fresh, stack)) = next {
                        let pane = FolderPane::new();
                        pane.set_visible(false);
                        stack.add_child(&pane);
                        let _ = imp.pooled_panes[fresh - 1].set(pane);
                        let pane_ref = window.pane_at_slot(fresh);
                        window.wire_pooled_pane(pane_ref);
                    }
                    gtk::glib::ControlFlow::Break
                }
            ),
        );
    }

    /// Detaches a closed tab from its pooled `FolderPane` and clears its
    /// `ListStore` on idle so closing a tab does not block the UI thread.
    pub(super) fn release_pooled_pane(&self, id: TabId) {
        let slot = {
            let mut pool = self.imp().pane_pool.borrow_mut();
            let Some(slot) = pool.tab_slots.remove(&id) else {
                return;
            };
            pool.slot_tabs[slot] = None;
            slot
        };
        gtk::glib::idle_add_local_once(gtk::glib::clone!(
            #[weak(rename_to = window)]
            self,
            move || {
                let still_free = {
                    let pool = window.imp().pane_pool.borrow();
                    pool.slot_tabs[slot].is_none() && pool.active_slot != slot
                };
                if still_free {
                    window.pane_at_slot(slot).model().set_store(None);
                }
            }
        ));
    }

    /// Connects all per-pane window controllers, signals, and current
    /// preferences to a newly allocated `FolderPane` (pooled or split).
    pub(super) fn wire_pooled_pane(&self, pane: &FolderPane) {
        self.wire_pane_input(pane);
        self.zoom_with_wheel(pane);
        self.follow_selection_of(pane);
        self.follow_slow_click_rename_of(pane);
        self.follow_header_sorting_of(pane);
        self.wire_column_menu_of(pane);
        self.apply_pane_preferences(pane);
        // Sync current check-box, extension, spacing, infotip, expandability,
        // text size, and breakpoint column state onto the new pane immediately.
        let preferences = self.context().settings_data().preferences;
        pane.model().set_show_hidden(preferences.show_hidden);
        pane.owners().set_item_checks(preferences.selection_marker);
        pane.owners()
            .set_icon_options(preferences.appearance_options.file_icons);
        pane.details().show_select_all(preferences.selection_marker);
        pane.owners()
            .set_item_checks_take_clicks(!preferences.item_checks_on_ctrl);
        pane.owners().set_extensions(self.file_name_extensions());
        pane.owners().set_hides_infotips(preferences.hide_infotips);
        pane.icon_view().set_tile_spacing(
            preferences.appearance_options.icon_gap,
            preferences.appearance_options.icon_padding,
        );
        pane.details()
            .set_date_style(super::view_style::date_style(&preferences));
        self.update_expandability_for(pane);
        pane.set_text_size(self.skin().drawn_text_size());
        let details_columns = if self.window_width().is_compact() {
            crate::folder_view::details::DetailsColumns::NameAndSize
        } else {
            crate::folder_view::details::DetailsColumns::All
        };
        pane.details().show_columns(details_columns);
    }

    /// Whether `side` is the start side (backed by the pane pool).
    #[inline]
    pub(super) fn uses_start_pool(side: PaneSide) -> bool {
        side == PaneSide::Start
    }
}
