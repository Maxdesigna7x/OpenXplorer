# Slow-Disk Fluidity & View Decoupling

This document summarizes the architectural improvements implemented on branch `feat/slow-disk-fluidity` to keep OpenXplorer responsive on slow disks (spinning HDDs, USB drives, NTFS/FUSE mounts, and slow network shares), inspired by non-blocking file manager designs such as RustyFiles.

## 1. Decoupled Folder Layout Switching During Opening & Listing

- **Problem:** Opening a folder on a slow disk kept the tab in the `opening` lookup phase and hid the view container while *"Working on it..."* was shown. Changing the view (`Details`, `Icons`, `Compact`, `Tiles`, `Content`, or `Ctrl+wheel` zoom) before rows arrived either failed to show immediately, lost column headers, or was overwritten by `follow_folder_style` when enumeration started.
- **Solution:**
  - `FolderPane::hide_rows` detaches the model instead of hiding the view widget, keeping Details column headers and the chosen layout visible and interactive while preserving the previous folder's scroll position (`hidden_scroll`).
  - `Tab::opening_layout`, `BrowserWindow::choose_opening_layout`, `FolderPane::show_opening_layout`, and `BrowserWindow::apply_opening_layout` allow immediate per-folder layout preview during `opening` and apply/persist the choice to the destination folder once `load_tab` begins. Cancelling via `Stop` cleanly restores the previous folder's layout and rows.
  - Layout changes persist via `remember_layout()` without triggering `places-changed` sidebar redraws.
- **Files:** `window/actions.rs`, `window/folder_pane.rs`, `window/loading.rs`, `window/pane_content.rs`, `window/session.rs`, `window/slow_location.rs`, `window/split_view.rs`, `window/tab_moves.rs`, `window/view_style.rs`, `window/view_zoom.rs`.

## 2. Fast Local Listing Attributes & Smaller Initial Batch (`ox-core`)

- **Problem:** Requesting `standard::content-type` and `standard::icon` in GIO's `enumerate_children` triggers per-file content sniffing (`open()` + `read()`) on local/FUSE filesystems, which severely stalls slow disks. Additionally, `ATTRIBUTES` contained duplicate keys and waited for 64 items before delivering the first batch.
- **Solution:**
  - Deduplicated `ATTRIBUTES` and introduced `LOCAL_LISTING_ATTRIBUTES` for `file://` URIs using `standard::fast-content-type` (classification by name/stat without opening files), omitting `standard::icon` and `trash::*`.
  - Updated `entry::info::build_entry` to fall back to `standard::fast-content-type` and derive `serialized_icon` in memory via `gio::content_type_get_icon` when `standard::icon` was omitted.
  - Reduced `FIRST_BATCH_SIZE` from `64` to `32` and `MERGE_WINDOW` from `250 ms` to `150 ms` in `ox-core/src/entry/enumerate.rs` so the first visible rows appear sooner on slow disks.
- **Files:** `ox-core/src/entry.rs`, `ox-core/src/entry/info.rs`, `ox-core/src/entry/enumerate.rs`.

## 3. Bounded In-Memory LRU Directory Cache (Stale-While-Revalidate)

- **Problem:** Navigating back/forward or revisiting a recently opened folder on a slow disk cleared all rows and forced the user to wait for a full re-enumeration from scratch.
- **Solution:**
  - Added `window::directory_cache::DirectoryCache` (per-window bounded LRU: up to 32 `file://` folders, 10,000 total entries, 4,000 entries/folder cap, 120 s TTL).
  - On `LoadMode::Navigate`, if a fresh snapshot exists, `load_tab` primes the tab's `ListStore` immediately (0 ms) and runs the live enumeration in the background as a reconciliation pass (`reconcile::update_in_place`).
  - Cache entries are automatically invalidated on watcher events (`folder_changed`) and listing errors (`NotFound`, `PermissionDenied`, etc.), and refreshed on every successful listing.
- **Files:** `window/directory_cache.rs`, `window.rs`, `window/imp.rs`, `window/loading.rs`, `window/loading/mount_retry.rs`.

## 4. Listing I/O Priority, Smaller UI Chunks & Silent Sort/Group Saves

- **Problem:** Starting the `GFileMonitor` thread before dispatching `enumerate_children_future` caused secondary monitor I/O to compete with initial directory listing on slow disks. Large 512-row UI turns widened main-loop frame pauses, and changing Sort/Direction/Group emitted `places-changed` and redrew unrelated sidebar controls.
- **Solution:**
  - Dispatched `start_listing` before `keep_watching` in `load_tab` so enumeration gets I/O priority.
  - Lowered `ROWS_PER_TURN` from `512` to `256` for smoother main-loop frame pacing during streaming inserts.
  - Switched `sort_by_key`, `sort_in_direction`, and `group_by_key` to `remember_layout()` (silent persistence).
- **Files:** `window/loading.rs`, `window/view_style.rs`.

## 5. Persistent SQLite WAL Folder Tree Cache & Proactive Lookahead (`ox-core` + Sidebar)

- **Problem:** The navigation pane's drive tree probed each visible folder serially with GIO `enumerate_children` just to compute a boolean chevron, discarding the children and re-reading the same folder when expanded. State lived only in per-window RAM, so every app restart or new `Ctrl+E` window re-scanned slow drives from scratch.
- **Solution:**
  - Added [`ox-core/src/tree_cache.rs`](../crates/ox-core/src/tree_cache.rs): a shared in-memory (`RwLock`) + bounded SQLite WAL cache (`~/.cache/winspace/tree-cache.sqlite`, capped at 10,000 folders ≈ 1–2 MB) loaded asynchronously at startup and flushed in batched transactions by a background writer thread so the UI thread never blocks on SQLite.
  - Replaced GIO enumeration for local `file://` tree scans with zero-stat `std::fs::read_dir` (`d_type` from `getdents64`) and single-`stat()` `mtime` revalidation (`revalidate_subfolders_fast`), caching full subfolder lists during probes to eliminate double reads.
  - Connected the main folder pane (`loading.rs`) to seed the sidebar and `TreeCache` (`seed_branch_folders`) whenever a folder finishes listing.
  - Added a debounced (200 ms), cancellable, one-at-a-time low-priority lookahead prefetcher (`prefetch_subfolders`) that warms up to 12 direct subfolders of the active folder or the currently selected folder without competing with active navigation.
- **Files:** `ox-core/src/tree_cache.rs`, `ox-core/src/lib.rs`, `ox-app/src/app_context.rs`, `ox-app/src/window/sidebar/branches.rs`, `ox-app/src/window/loading.rs`, `ox-app/src/window/selection.rs`.

## Verification

All checks ran in an isolated Xvfb/D-Bus test session with temporary fixtures:
- `cargo fmt --manifest-path native/Cargo.toml --all --check` — passed
- `git diff --check` — passed
- `python3 native/parity/check.py` — passed
- `python3 native/tools/i18n.py check` — passed
- `ox-core` unit tests (`entry` + `tree_cache`) — **86 passed, 0 failed**
- `ox-app` isolated GTK tests (`directory_cache`, `slow_locations`, `folder_pane::zoom`, `folder_view::loader`, `folder_tree`) — **36 passed, 0 failed**
