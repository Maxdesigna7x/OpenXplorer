# OpenXplorer Native — Performance Roadmap & Benchmark Findings

Baseline commit: `8080e7f` (`native/docs/benchmark-baseline.json`, 59 isolated release metrics on Xvfb + D-Bus).

### Implemented Optimizations (Post-`8080e7f`)

| Optimization | Benchmark | Before p50 | After p50 | Delta |
| --- | --- | ---: | ---: | ---: |
| Local `file://` watcher debounce (100 ms vs 350 ms remote) | `watcher_burst_100_creates` / `deletes` | 449.35 / 494.64 ms | **215.44 / 316.63 ms** | **-52.1% / -36.0%** |
| Context menu `selected_count()` + 30s `menu_applications` cache + skip disabled `service_selection()` | `context_menu_open_5000_selected` | 87.40 ms | **52.87–66.21 ms** | **-24% to -39.5%** |
| `MoreStrict`/`LessStrict` filter notifications in `FilterState::set_query_change` | `filter_keystroke_5000` | 50.57 ms | **37.75–43.79 ms** | **-13.4% to -25.4%** |
| Short-circuit `FolderModel::set_store`, skip preview capture in `leave_pane`, skip redundant `select_uris`/`restore_scroll_position` | `split_view_focus_switch_1000` | 83.36 ms | **70.51–78.29 ms** | **-6.1% to -15.4%** |
| Cache `FileItem::group_in` per `(Grouping, GroupClocks)` | `group_by_5000_tiles` / `collapse_expand` | 102.43 / 71.88 ms | **94.77 / 67.76 ms** | **-2.6% to -7.5%** |
| LRU `PanePool` (8 start `FolderPane`s in `GtkStack`) | `tab_switch_2000_files_details` / `large_icons` / `8_tabs` / `tab_close` | 344.67 / 317.61 / 258.47 / 284.10 ms | **136.04 / 133.04 / 121.58 / 153.20 ms** | **-60.5% / -58.1% / -53.0% / -46.1%** |

Run the full suite or a subset at any time with:

```bash
python3 native/tools/bench.py --compare native/docs/benchmark-baseline.json
python3 native/tools/bench.py --filter extended --compare native/docs/benchmark-baseline.json
```

---

## Tier 1 — High Impact, Low Risk (Surgical Fixes)

### 1. Split View Focus Switch (`split_view_focus_switch_1000`: 83.36 ms → target <15 ms)
- **Root cause:** [`BrowserWindow::activate_pane`](../crates/ox-app/src/window/split_view.rs) calls `show_tab_with(id, FocusOnShow::Keep)` when clicking the already-populated inactive pane, which calls `FolderModel::set_store(Some(&view.store))` and `show_beside_pane()` even though both panes already hold their exact `gio::ListStore`s.
- **Solution:** Short-circuit `FolderModel::set_store` when `store` is already mounted on `filter_model` (preserving existing sort/filter/view rows), and skip redundant `show_beside_pane()` / `select_uris()` work when switching focus between already-bound split panes.

### 2. Live Filter Keystrokes (`filter_keystroke_5000`: p50 50.57 ms, p95 189.71 ms → target <20 ms)
- **Root cause:** `FolderModel::set_query` always notifies `gtk::FilterChange::Different` (re-evaluating all 5,000 items on every keystroke) instead of `MoreStrict` / `LessStrict` when extending or shortening the query string.
- **Solution:** Classify query transitions into `MoreStrict` (query extends previous query, only re-testing currently matched items), `LessStrict` (query is a substring of previous query), or `Different`. Also avoid redundant `set_query` notifications when the normalized query did not change.

### 3. Context Menu Open (`context_menu_open_1_selected`: 70.59 ms, `5000_selected`: 87.40 ms → target <20 ms)
- **Root cause:** Opening the right-click / Shift+F10 menu synchronously queries `gio::AppInfo::recommended_for_type` (and app icons), `send_to_targets()`, and calls `command_facts()` multiple times on the GTK main thread before showing the popover.
- **Solution:**
  - Compute `CommandFacts` once when building the context menu.
  - Cache `AppInfo` lookups per content type in a short-TTL thread-local cache.
  - Defer heavy submenu population (`Send to`, `Open with`) or avoid redundant per-item `selected_items()` clones when building menu entries.

### 4. Live FileMonitor Burst (`watcher_burst_100_creates`: 449.35 ms, `deletes`: 494.64 ms → target ~160–220 ms)
- **Root cause:** [`CHANGE_DEBOUNCE`](../crates/ox-app/src/folder_view/watch.rs) is hardcoded to `350 ms` (ported from legacy Python `winspace.py`) for all locations, including fast local `file://` directories.
- **Solution:** Use a shorter debounce (`100 ms`) for local `file://` folders while keeping `350 ms` for remote/GVfs/MTP backends where change bursts arrive slowly over D-Bus/network.

---

## Tier 2 — High Impact, Medium Effort

### 5. Grouping 5,000 Files (`group_by_5000_details`: 162.97 ms, `group_by_5000_tiles`: 102.43 ms, `group_collapse_expand_5000_tiles`: 71.88 ms)
- **Root cause:** `group_sorter` calls `groups::group_in(...)` (recomputing date buckets and titles) on every $O(N \log N)$ comparison, and collapsing/expanding groups rebuilds all `GroupSlot`s.
- **Solution:** Cache the computed group key per `FileItem` for the active `(Grouping, GroupClocks)` pair (avoiding repeated date/string work during sort), and avoid redundant regrouping passes.

### 6. Details Pane Arrow Walk (`arrow_walk_details_pane_open` p95: 70.58 ms) & Text Scale (`text_scale_step_500_files`: 98.64 ms)
- **Root cause:** Rapid selection changes with Details Pane open immediately decode/rebuild image previews on every step; text scaling triggers immediate disk preference saves and full column/grid recalculation per step.
- **Solution:** Coalesce/debounce heavy Details Pane image preview loads during rapid arrow navigation and reuse widgets where possible.

### 7. Sidebar Tree 500-Dir Expand (`sidebar_tree_expand_500_inplace`: 193.50 ms, `collapse_500`: 39.62 ms)
- **Root cause:** `Sidebar` uses `gtk::ListBox` (non-virtualized). Collapsing destroys all 500 `ListBoxRow` widgets and re-expanding recreates 500 rows × 5 child widgets (2,500 widgets) from scratch.
- **Solution:** Short-term: hide/show already-built child rows (`set_visible(false/true)`) on collapse/expand when a branch's children haven't changed, avoiding 2,500 widget allocations on repeated toggles. Long-term: migrate `Sidebar` to virtualized `GtkListView`.

---

## Tier 3 — Architectural Improvements

### 8. LRU Pool of `FolderPane`s in `GtkStack` (`tab_switch_2000_files_details`: 344.67 ms → target `<15 ms`)
- **Root cause:** All tabs share a single `FolderPane` and `FolderModel` (`start_pane_column` holds one template `FolderPane`). Switching tabs swaps the `gio::ListStore` inside `GtkFilterListModel`, forcing a full re-filter, re-sort, `GtkTreeListModel` rebuild, and `GtkColumnView`/`GtkGridView` teardown/rebind + relayout on every tab switch.
- **Architectural design:**
  1. **Host container:** Replace the single `folder_pane` child in `start_pane_column` with a `gtk::Stack` (`transition_type = None`, `vexpand = true`, `hexpand = true`) managed by a dedicated `PanePool` (`window/pane_pool.rs`), initialized with the template's `folder_pane` as slot 0 (zero extra startup cost for single-tab windows).
  2. **Unified wiring (`wire_folder_pane`):** Extract every per-pane controller and signal installed in `BrowserWindow::constructed()` (`install_view_zoom`, `follow_selection`, `attach_context_menu`, `install_file_drag`, `install_file_drop`, `install_rubber_band`, `install_view_keys`, `install_grid_keys`, `install_selection_keys`, `install_type_to_select`, `install_inline_rename`, `install_activation`, `install_details_hover`, `install_group_headings`, `install_split_focus`) into a single `wire_folder_pane(&self, pane: &FolderPane)` invoked once per pane created by the pool.
  3. **LRU allocation (max 8 panes):** On `show_tab_with(id, ...)`, `PanePool::activate(id)` either reveals the tab's existing `FolderPane` in `GtkStack` (O(1) visibility flip, skipping `set_store`/`select_uris`/`restore_scroll_position` because `pane.model().shows_store(&view.store)` is already true), allocates a new wired `FolderPane` if `pool.len() < 8`, or recycles the least-recently-used inactive pane.
  4. **Memory hygiene:** On `remove_tab(id)`, detach the closed tab's `TabId` from its pooled pane and call `pane.model().set_store(None)` so closed tab stores are immediately freed (preserving +0.2 MiB RSS in `memory_tab_churn_20_x_1000`).
  5. **Global preference propagation:** Operations that update all panes (theme, text size, hidden files, compact density, column widths, cut/dragged URI dimming, item check boxes) iterate `self.all_folder_panes()` (pool + `split_pane`).

### 9. Virtualized `Sidebar` (`GtkListBox` → `GtkListView` + `gio::ListStore`) (`sidebar_tree_expand_500_inplace`: 193.50 ms → target `<15 ms`)
- **Root cause:** `Sidebar` uses `gtk::ListBox` (non-virtualized). Expanding a drive with 500 subfolders inserts 500 `ListBoxRow` widgets (2,500 child widgets) into the DOM, paying full GTK CSS resolution and layout for all 500 rows even though only ~25 fit in the viewport. Benchmarking confirmed that neither row caching nor suspending `header_func` bypasses `GtkListBox`'s O(N) layout cost.
- **Architectural design:**
  1. **Model object:** Introduce `SidebarRowItem` (a lightweight `glib::Object` wrapping `SidebarEntry`, `HiddenRow`, `section_starts_group: bool`, `expanded: Option<bool>`, `can_expand: bool`) stored in a `gio::ListStore` wrapped by `gtk::SingleSelection`.
  2. **Virtualized view:** Replace `gtk::ListBox` with `gtk::ListView` + `gtk::SignalListItemFactory` that recycles ~30 row widgets regardless of tree size.
  3. **Surgical branch updates:** `toggle_branch_in_place` becomes a single `store.splice(index + 1, removed, &added)` call — O(1) widget work for the visible viewport.
  4. **Compatibility layer:** Preserve `Sidebar`'s public API (`set_rows`, `select`, `labels`, `set_branch`, `seed_branch_folders`, `prefetch_subfolders`, context menus, drag-and-drop, keyboard collapse/expand) so existing `sidebar` and `folder_tree` GTK tests continue to pass.

---

## Verified Healthy Areas (Do Not Regress)
- **Memory / Leak Health (`memory_tab_churn_20_x_1000`):** +0.2 MiB RSS across 20 cycles of open + list(1,000) + close.
- **Sorting (`sort_column_5000_files`):** 17.52 ms p50.
- **Address Bar Autocomplete (`address_bar_completions_500_dirs`):** 0.39 ms p50.
- **Preview Pane Arrow Walk (`arrow_walk_preview_pane_open`):** 18.55 ms p50 (p95 19.38 ms).
- **Thumbnail Scroll (`scroll_thumbnails_200_png`):** 34.34 ms p50 (p95 47.59 ms).
