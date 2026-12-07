// SPDX-License-Identifier: AGPL-3.0-only
//! Reproducible performance benchmarks for OpenXplorer's UI and I/O pipelines.
//!
//! Each benchmark runs on synthetic temporary fixtures inside the isolated
//! Xvfb + D-Bus harness (`native/tools/bench.py`) and prints machine-parseable
//! `BENCH | ...` lines so future changes can be compared objectively.
//!
//! Run with:
//! `python3 native/tools/bench.py`

use std::time::{Duration, Instant};

use gtk::prelude::*;
use ox_core::tree_cache::{revalidate_subfolders_fast, scan_subfolders_fast, TreeCache};

use super::folder_tree::open_with_drive;
use super::sidebar::section_chevron;
use crate::folder_view::grid::IconSize;
use crate::test_support::harness::{settle, wait_for_frames, wait_until, Fixture, TestWindow};
use crate::window::folder_pane::FolderView;

#[path = "benchmarks_extended.rs"]
mod extended;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub(super) fn report_samples(name: &str, samples: &[Duration], note: &str) {
    let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(f64::total_cmp);
    let p50 = percentile(&ms, 0.50);
    let p95 = percentile(&ms, 0.95);
    let min = ms.first().copied().unwrap_or(0.0);
    let max = ms.last().copied().unwrap_or(0.0);
    println!(
        "\nBENCH | {name} | p50={p50:.2}ms | p95={p95:.2}ms | min={min:.2}ms | max={max:.2}ms | n={} | {note}",
        ms.len()
    );
}

pub(super) fn report_single(name: &str, elapsed: Duration, note: &str) {
    report_samples(name, &[elapsed], note);
}

#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_window_open_close() {
    let fixture = Fixture::standard();
    let mut open_times = Vec::new();
    let mut close_times = Vec::new();
    for _ in 0..5 {
        let start = Instant::now();
        let test = TestWindow::open(&fixture.uri());
        test.wait_for_listing("window open");
        wait_for_frames(&test.window, 1);
        open_times.push(start.elapsed());

        let close_start = Instant::now();
        test.window.close();
        settle();
        close_times.push(close_start.elapsed());
    }
    report_samples(
        "window_open_to_first_frame",
        &open_times,
        "BrowserWindow open + list + frame",
    );
    report_samples("window_close", &close_times, "BrowserWindow close + settle");
}

#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_folder_listing_cold_vs_cached() {
    for count in [1_000usize, 5_000usize] {
        let fixture = Fixture::with_files(count);
        let parent = Fixture::standard();
        let test = TestWindow::open(&parent.uri());
        test.wait_for_listing("parent");

        // Cold first visit
        let cold_start = Instant::now();
        test.window.navigate(&fixture.uri()).expect("navigate cold");
        test.wait_for_listing("cold listing");
        let cold_elapsed = cold_start.elapsed();
        assert_eq!(test.window.folder_pane().model().n_items() as usize, count);

        // Leave to parent
        test.activate("back", None);
        test.wait_for_listing("back to parent");

        // Warm revisit (stale-while-revalidate from DirectoryCache)
        let warm_start = Instant::now();
        test.window.navigate(&fixture.uri()).expect("navigate warm");
        let warm_visible = warm_start.elapsed();
        test.wait_for_listing("warm reconciled");
        let warm_settled = warm_start.elapsed();

        report_single(
            &format!("list_cold_{count}_files"),
            cold_elapsed,
            "cold enumerate + populate",
        );
        report_single(
            &format!("list_cached_visible_{count}_files"),
            warm_visible,
            "DirectoryCache immediate rows",
        );
        report_single(
            &format!("list_cached_reconcile_{count}_files"),
            warm_settled,
            "DirectoryCache + background reconcile",
        );
    }
}

#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_sidebar_tree_expand_collapse() {
    let fixture = Fixture::standard();
    for i in 0..100 {
        std::fs::create_dir(fixture.path(&format!("Subfolder_{i:03}"))).expect("subfolder");
    }
    let test = open_with_drive(&fixture);
    let sidebar = test.window.sidebar();
    wait_until("drive chevron ready", || {
        section_chevron(&test, "Fixture drive").is_visible()
    });

    // First expand (cold)
    let first_start = Instant::now();
    section_chevron(&test, "Fixture drive").emit_clicked();
    wait_until("100 subfolders expanded", || {
        sidebar.labels().iter().any(|l| l == "Subfolder_099")
    });
    report_single(
        "sidebar_tree_first_expand_100",
        first_start.elapsed(),
        "cold expand 100 subfolders",
    );

    // Collapse + expand 10 times repeatedly (in-place surgical toggle)
    let mut collapse_times = Vec::new();
    let mut expand_times = Vec::new();
    for _ in 0..10 {
        let t0 = Instant::now();
        section_chevron(&test, "Fixture drive").emit_clicked();
        settle();
        collapse_times.push(t0.elapsed());

        let t1 = Instant::now();
        section_chevron(&test, "Fixture drive").emit_clicked();
        settle();
        expand_times.push(t1.elapsed());
    }
    report_samples(
        "sidebar_tree_collapse_100_inplace",
        &collapse_times,
        "repeated collapse 100 subfolders",
    );
    report_samples(
        "sidebar_tree_expand_100_inplace",
        &expand_times,
        "repeated expand 100 subfolders",
    );
}

#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_view_switch_and_zoom_cycle() {
    let fixture = Fixture::with_files(500);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("500 files");
    wait_for_frames(&test.window, 1);

    let views = [
        "details",
        "small",
        "medium",
        "large",
        "extra-large",
        "compact",
        "tiles",
        "content",
        "details",
    ];
    let mut switch_times = Vec::new();
    for view in views {
        let t0 = Instant::now();
        test.activate("view", Some(view));
        wait_for_frames(&test.window, 1);
        switch_times.push(t0.elapsed());
    }
    report_samples(
        "view_switch_500_files",
        &switch_times,
        "switch across all 8 views",
    );

    // Ctrl+wheel zoom in & zoom out cycle
    test.window.show_view(FolderView::Details);
    wait_for_frames(&test.window, 1);
    let mut zoom_times = Vec::new();
    for _ in 0..4 {
        let t0 = Instant::now();
        test.window.zoom_view(1);
        wait_for_frames(&test.window, 1);
        zoom_times.push(t0.elapsed());
    }
    for _ in 0..4 {
        let t0 = Instant::now();
        test.window.zoom_view(-1);
        wait_for_frames(&test.window, 1);
        zoom_times.push(t0.elapsed());
    }
    report_samples(
        "zoom_step_500_files",
        &zoom_times,
        "zoom_view(+1/-1) to next frame",
    );
}

#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_mass_selection_and_summary() {
    let fixture = Fixture::with_files(5_000);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("5000 files");
    let model = test.window.folder_pane().model();

    let mut select_all_times = Vec::new();
    let mut summary_times = Vec::new();
    let mut count_times = Vec::new();
    let mut invert_times = Vec::new();
    let mut clear_times = Vec::new();

    for _ in 0..5 {
        let t0 = Instant::now();
        test.activate("select-all", None);
        settle();
        select_all_times.push(t0.elapsed());
        assert_eq!(model.selected_count(), 5_000);

        let t1 = Instant::now();
        let _ = model.selected_count();
        count_times.push(t1.elapsed());

        let t2 = Instant::now();
        let summary = model.summary();
        summary_times.push(t2.elapsed());
        assert_eq!(summary.count, 5_000);

        let t3 = Instant::now();
        test.activate("invert-selection", None);
        settle();
        invert_times.push(t3.elapsed());

        let t4 = Instant::now();
        test.activate("select-none", None);
        settle();
        clear_times.push(t4.elapsed());
    }

    report_samples("select_all_5000_files", &select_all_times, "Ctrl+A on 5000 files");
    report_samples("selected_count_5000_files", &count_times, "O(1) bitset.size()");
    report_samples(
        "selection_summary_5000_files",
        &summary_times,
        "BitsetIter summary()",
    );
    report_samples(
        "invert_selection_5000_files",
        &invert_times,
        "invert selection on 5000 files",
    );
    report_samples(
        "select_none_5000_files",
        &clear_times,
        "clear selection on 5000 files",
    );
}

#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_scroll_and_window_resize() {
    let fixture = Fixture::with_files(1_000);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("1000 files");
    wait_for_frames(&test.window, 1);

    // Scroll in Details view
    let mut details_scroll = Vec::new();
    let vadj = test.window.folder_pane().details().vadjustment();
    for step in 1..=20 {
        let t0 = Instant::now();
        vadj.set_value(f64::from(step) * 250.0);
        wait_for_frames(&test.window, 1);
        details_scroll.push(t0.elapsed());
    }
    report_samples(
        "scroll_step_details_1000",
        &details_scroll,
        "20 scroll steps in Details",
    );

    // Scroll in Large Icons view
    test.window.show_view(FolderView::Icons(IconSize::LARGE));
    wait_for_frames(&test.window, 2);
    let mut grid_scroll = Vec::new();
    let gadj = test.window.folder_pane().icon_view().scroll_adjustment();
    for step in 1..=20 {
        let t0 = Instant::now();
        gadj.set_value(f64::from(step) * 300.0);
        wait_for_frames(&test.window, 1);
        grid_scroll.push(t0.elapsed());
    }
    report_samples(
        "scroll_step_large_icons_1000",
        &grid_scroll,
        "20 scroll steps in Large Icons",
    );

    // Window resize reflow
    let mut resize_times = Vec::new();
    for (w, h) in [(720, 600), (1280, 800), (520, 500), (1280, 800)] {
        let t0 = Instant::now();
        test.window.set_default_size(w, h);
        wait_for_frames(&test.window, 2);
        resize_times.push(t0.elapsed());
    }
    report_samples(
        "window_resize_reflow_1000",
        &resize_times,
        "resize reflow in Large Icons",
    );
}

#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_tab_open_switch_close() {
    let fixtures: Vec<Fixture> = (0..8).map(|_| Fixture::with_files(200)).collect();
    let test = TestWindow::open(&fixtures[0].uri());
    test.wait_for_listing("tab 0");

    let mut open_tab_times = Vec::new();
    for f in &fixtures[1..] {
        let t0 = Instant::now();
        test.window.add_tab(&f.uri()).expect("add tab");
        test.wait_for_listing("new tab");
        open_tab_times.push(t0.elapsed());
    }
    report_samples("tab_open_200_files", &open_tab_times, "open 7 additional tabs");

    let mut switch_times = Vec::new();
    for _ in 0..16 {
        let t0 = Instant::now();
        test.activate("next-tab", None);
        wait_for_frames(&test.window, 1);
        switch_times.push(t0.elapsed());
    }
    report_samples(
        "tab_switch_8_tabs",
        &switch_times,
        "cycle across 8 populated tabs",
    );

    let mut close_times = Vec::new();
    for _ in 0..7 {
        let t0 = Instant::now();
        test.activate("close-tab", None);
        settle();
        close_times.push(t0.elapsed());
    }
    report_samples("tab_close", &close_times, "close 7 tabs");
}

#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_tree_cache_sqlite_scan_and_reopen() {
    let dir = tempfile::tempdir().expect("temp dir");
    for i in 0..300 {
        std::fs::create_dir(dir.path().join(format!("Folder_{i:03}"))).expect("subdir");
    }
    for i in 0..300 {
        std::fs::write(dir.path().join(format!("file_{i:03}.txt")), b"x").expect("file");
    }
    let uri = gtk::gio::File::for_path(dir.path()).uri().to_string();

    // 1. Fast d_type scan
    let mut scan_times = Vec::new();
    let mut last_scanned = None;
    for _ in 0..10 {
        let t0 = Instant::now();
        last_scanned = scan_subfolders_fast(&uri);
        scan_times.push(t0.elapsed());
    }
    let scanned = last_scanned.expect("scanned");
    assert_eq!(scanned.children.len(), 300);
    report_samples(
        "tree_scan_fast_300_dirs_300_files",
        &scan_times,
        "d_type zero-stat scan",
    );

    // 2. Single-stat mtime revalidation
    let mut reval_times = Vec::new();
    for _ in 0..20 {
        let t0 = Instant::now();
        let res = revalidate_subfolders_fast(&uri, scanned.parent_mtime);
        reval_times.push(t0.elapsed());
        assert_eq!(res, Ok(None));
    }
    report_samples(
        "tree_revalidate_unchanged_mtime",
        &reval_times,
        "1-stat mtime check",
    );

    // 3. SQLite WAL persist + reopen warm load
    let db_dir = tempfile::tempdir().expect("db dir");
    let db_path = db_dir.path().join("tree-cache.sqlite");
    {
        let cache = TreeCache::open(db_path.clone());
        cache.put(&uri, scanned.clone());
        std::thread::sleep(Duration::from_millis(60));
    }
    let t_open = Instant::now();
    let reopened = TreeCache::open(db_path);
    while reopened.get(&uri).is_none() {
        std::thread::sleep(Duration::from_millis(1));
    }
    report_single(
        "tree_cache_sqlite_reopen_300_dirs",
        t_open.elapsed(),
        "SQLite WAL async warm load",
    );
}
