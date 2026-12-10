// SPDX-License-Identifier: AGPL-3.0-only
//! Extended performance benchmarks covering blind spots beyond the core suite:
//! context menus, open Details/Preview panes, sorting & grouping, live filter &
//! recursive search, virtualized large-folder tab switching, image thumbnails,
//! FileMonitor bursts, history & address-bar completions, split view, expandable
//! Details tree & 500-dir sidebar, file operations + undo, ZIP browsing, theme
//! & text scaling, and tab-churn memory/RSS health.

use std::time::Instant;

use gtk::prelude::*;

use super::super::folder_tree::open_with_drive;
use super::super::sidebar::section_chevron;
use super::{report_samples, report_single};
use crate::folder_view::grid::IconSize;
use crate::test_support::harness::{settle, wait_for_frames, wait_until, Fixture, TestWindow};
use crate::window::folder_pane::FolderView;
use crate::window::session::PaneSide;

/// Current resident set size (RSS) in MiB on Linux, read from `/proc/self/statm`.
fn rss_mib() -> f64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/statm") else {
        return 0.0;
    };
    let pages: u64 = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    #[expect(clippy::cast_precision_loss, reason = "RSS in bytes fits comfortably in f64")]
    {
        (pages * 4096) as f64 / (1024.0 * 1024.0)
    }
}

/// Writes a valid 64x64 synthetic PNG image at `path` using `gdk_pixbuf`.
fn write_synthetic_png(path: &std::path::Path, seed: u8) {
    let pixbuf = gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 64, 64)
        .expect("synthetic pixbuf");
    let color = (u32::from(seed) << 24)
        | (u32::from(seed.wrapping_mul(37)) << 16)
        | (u32::from(seed.wrapping_mul(91)) << 8)
        | 0xff;
    pixbuf.fill(color);
    pixbuf.savev(path, "png", &[]).expect("save synthetic png");
}

/// 1. Context menu open latency: 1 selected item vs. 5,000 selected items.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_context_menu_open() {
    let fixture = Fixture::with_files(5_000);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("5000 files");
    wait_for_frames(&test.window, 1);

    let model = test.window.folder_pane().model();
    model.select_only(0);
    settle();

    let mut single_times = Vec::new();
    for _ in 0..8 {
        let t0 = Instant::now();
        test.window.open_context_menu_from_keyboard();
        settle();
        single_times.push(t0.elapsed());
        test.window.context_menu().popdown();
        settle();
    }

    test.activate("select-all", None);
    settle();
    assert_eq!(model.selected_count(), 5_000);

    let mut mass_times = Vec::new();
    for _ in 0..8 {
        let t0 = Instant::now();
        test.window.open_context_menu_from_keyboard();
        settle();
        mass_times.push(t0.elapsed());
        test.window.context_menu().popdown();
        settle();
    }

    report_samples(
        "context_menu_open_1_selected",
        &single_times,
        "context menu open with 1 file selected",
    );
    report_samples(
        "context_menu_open_5000_selected",
        &mass_times,
        "context menu open with 5000 files selected",
    );
}

/// 2. Walking selection across mixed files with Details Pane and Preview Pane open.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_details_and_preview_pane_walk() {
    let fixture = Fixture::empty();
    for i in 0..10 {
        fixture.write(&format!("doc_{i:02}.txt"));
        write_synthetic_png(
            &fixture.path(&format!("img_{i:02}.png")),
            u8::try_from(i).unwrap_or(0),
        );
    }
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("20 mixed files");
    test.open_details_pane();
    wait_for_frames(&test.window, 2);

    let model = test.window.folder_pane().model();
    let mut details_walk = Vec::new();
    for pos in 0..20u32 {
        let t0 = Instant::now();
        model.select_only(pos);
        wait_for_frames(&test.window, 1);
        details_walk.push(t0.elapsed());
    }

    test.activate("preview-pane", None);
    wait_until("preview pane visible", || test.window.details_pane().is_visible());
    wait_for_frames(&test.window, 2);

    let mut preview_walk = Vec::new();
    for pos in 0..20u32 {
        let t0 = Instant::now();
        model.select_only(pos);
        wait_for_frames(&test.window, 1);
        preview_walk.push(t0.elapsed());
    }

    report_samples(
        "arrow_walk_details_pane_open",
        &details_walk,
        "20 selection steps with Details Pane open",
    );
    report_samples(
        "arrow_walk_preview_pane_open",
        &preview_walk,
        "20 selection steps with Preview Pane open",
    );
}

/// 3. Sorting and grouping 5,000 files in Details & Tiles, plus group collapse/expand.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_sort_and_group_5000() {
    let fixture = Fixture::with_files(5_000);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("5000 files");
    wait_for_frames(&test.window, 1);

    let mut sort_times = Vec::new();
    for col in ["modified", "type", "size", "name", "modified", "name"] {
        let t0 = Instant::now();
        test.activate("sort", Some(col));
        wait_for_frames(&test.window, 1);
        sort_times.push(t0.elapsed());
    }
    report_samples(
        "sort_column_5000_files",
        &sort_times,
        "sort 5000 files across columns",
    );

    // Group by in Details
    let mut group_details = Vec::new();
    for grp in ["name", "modified", "type", "none"] {
        let t0 = Instant::now();
        test.activate("group-by", Some(grp));
        wait_for_frames(&test.window, 1);
        group_details.push(t0.elapsed());
    }
    report_samples(
        "group_by_5000_details",
        &group_details,
        "group 5000 files in Details",
    );

    // Group by in Tiles + collapse/expand all groups
    test.activate("view", Some("tiles"));
    wait_for_frames(&test.window, 1);
    let t_group_tiles = Instant::now();
    test.activate("group-by", Some("name"));
    wait_for_frames(&test.window, 1);
    report_single(
        "group_by_5000_tiles",
        t_group_tiles.elapsed(),
        "group 5000 files by name in Tiles",
    );

    let mut group_toggle = Vec::new();
    for _ in 0..4 {
        let t0 = Instant::now();
        test.activate("collapse-all-groups", None);
        wait_for_frames(&test.window, 1);
        group_toggle.push(t0.elapsed());

        let t1 = Instant::now();
        test.activate("expand-all-groups", None);
        wait_for_frames(&test.window, 1);
        group_toggle.push(t1.elapsed());
    }
    report_samples(
        "group_collapse_expand_5000_tiles",
        &group_toggle,
        "collapse/expand all groups on 5000 files",
    );
}

/// 4. Live filter keystrokes on 5,000 files and recursive search on 2,000 nested files.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_filter_and_recursive_search() {
    let fixture = Fixture::with_files(5_000);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("5000 files");
    wait_for_frames(&test.window, 1);

    let model = test.window.folder_pane().model();
    let mut filter_times = Vec::new();
    for query in ["f", "fi", "fil", "file 1", "file 12", "file 123", ""] {
        let t0 = Instant::now();
        model.set_query(query);
        wait_for_frames(&test.window, 1);
        filter_times.push(t0.elapsed());
    }
    report_samples(
        "filter_keystroke_5000",
        &filter_times,
        "incremental filter query steps on 5000 files",
    );

    // Recursive search across 20 subfolders x 100 files = 2,000 files
    let nested = Fixture::empty();
    for d in 0..20 {
        let sub = nested.path(&format!("dir_{d:02}"));
        std::fs::create_dir(&sub).expect("sub");
        for f in 0..100 {
            let name = if f == 42 {
                format!("needle_{d:02}_{f:03}.txt")
            } else {
                format!("haystack_{d:02}_{f:03}.txt")
            };
            std::fs::write(sub.join(name), b"x").expect("file");
        }
    }
    let search_test = TestWindow::open(&nested.uri());
    search_test.wait_for_listing("nested root");

    let t_search = Instant::now();
    search_test.window.search_box().entry().set_text("needle");
    search_test.window.search_box().entry().emit_activate();
    wait_until("20 recursive search hits", || {
        search_test.window.folder_pane().model().n_items() == 20
    });
    report_single(
        "recursive_search_2000_nested",
        t_search.elapsed(),
        "recursive search 2000 files -> 20 hits",
    );
}

/// 5. Realistic tab switching in virtualized regime (2,000 files Details & 1,000 Large Icons).
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_tabs_large_and_icons() {
    let fixtures: Vec<Fixture> = (0..4).map(|_| Fixture::with_files(2_000)).collect();
    let test = TestWindow::open(&fixtures[0].uri());
    test.wait_for_listing("tab 0");
    for f in &fixtures[1..] {
        test.window.add_tab(&f.uri()).expect("add tab");
        test.wait_for_listing("tab");
    }
    wait_for_frames(&test.window, 1);

    let mut details_switches = Vec::new();
    for _ in 0..8 {
        let t0 = Instant::now();
        test.activate("next-tab", None);
        wait_for_frames(&test.window, 1);
        details_switches.push(t0.elapsed());
    }
    report_samples(
        "tab_switch_2000_files_details",
        &details_switches,
        "switch across 4 tabs of 2000 files (Details)",
    );

    // Switch to Large Icons and cycle tabs
    test.window.show_view(FolderView::Icons(IconSize::LARGE));
    wait_for_frames(&test.window, 2);
    let mut icon_switches = Vec::new();
    for _ in 0..8 {
        let t0 = Instant::now();
        test.activate("next-tab", None);
        wait_for_frames(&test.window, 1);
        icon_switches.push(t0.elapsed());
    }
    report_samples(
        "tab_switch_2000_files_large_icons",
        &icon_switches,
        "switch across 4 tabs of 2000 files (Large Icons)",
    );
}

/// 6. Scrolling 200 real synthetic PNG images in Large Icons (thumbnails active).
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_thumbnails_scroll_images() {
    let fixture = Fixture::empty();
    for i in 0..200u8 {
        write_synthetic_png(&fixture.path(&format!("photo_{i:03}.png")), i);
    }
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("200 pngs");
    test.window.show_view(FolderView::Icons(IconSize::LARGE));
    wait_for_frames(&test.window, 2);

    let adj = test.window.folder_pane().icon_view().scroll_adjustment();
    let mut scroll_times = Vec::new();
    for step in 1..=12 {
        let t0 = Instant::now();
        adj.set_value(f64::from(step) * 260.0);
        wait_for_frames(&test.window, 1);
        scroll_times.push(t0.elapsed());
    }
    report_samples(
        "scroll_thumbnails_200_png",
        &scroll_times,
        "12 scroll steps over 200 real PNGs in Large Icons",
    );
}

/// 7. Live FileMonitor burst: creating 100 files and deleting 100 files while folder is open.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_watcher_live_burst() {
    let fixture = Fixture::with_files(200);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("200 initial files");
    wait_for_frames(&test.window, 2);

    let t_create = Instant::now();
    for i in 0..100 {
        fixture.write(&format!("burst_{i:03}.txt"));
    }
    wait_until("watcher shows 300 files", || {
        test.window.folder_pane().model().n_items() == 300
    });
    report_single(
        "watcher_burst_100_creates",
        t_create.elapsed(),
        "live FileMonitor + reconcile 100 created files",
    );

    let t_delete = Instant::now();
    for i in 0..100 {
        let _ = std::fs::remove_file(fixture.path(&format!("burst_{i:03}.txt")));
    }
    wait_until("watcher returns to 200 files", || {
        test.window.folder_pane().model().n_items() == 200
    });
    report_single(
        "watcher_burst_100_deletes",
        t_delete.elapsed(),
        "live FileMonitor + reconcile 100 deleted files",
    );
}

/// 8. History Back/Forward/Up navigation and Address bar autocomplete on 500 subfolders.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_history_and_address_completions() {
    let parent = Fixture::with_files(1_000);
    let child_dir = parent.path("Subfolder_A");
    std::fs::create_dir(&child_dir).expect("child dir");
    for i in 0..1_000 {
        std::fs::write(child_dir.join(format!("child_{i:04}.txt")), b"x").expect("child file");
    }
    let child_uri = gtk::gio::File::for_path(&child_dir).uri().to_string();

    let test = TestWindow::open(&parent.uri());
    test.wait_for_listing("parent 1000");
    test.window.navigate(&child_uri).expect("into child");
    test.wait_for_listing("child 1000");

    let mut history_times = Vec::new();
    for _ in 0..4 {
        let t_back = Instant::now();
        test.activate("back", None);
        test.wait_for_listing("back");
        history_times.push(t_back.elapsed());

        let t_fwd = Instant::now();
        test.activate("forward", None);
        test.wait_for_listing("forward");
        history_times.push(t_fwd.elapsed());
    }
    report_samples(
        "history_back_forward_1000",
        &history_times,
        "Back/Forward between cached 1000-file folders",
    );

    // Address bar completions on 500 subfolders
    let many_dirs = Fixture::empty();
    for i in 0..500 {
        std::fs::create_dir(many_dirs.path(&format!("Project_{i:03}"))).expect("dir");
    }
    let dir_test = TestWindow::open(&many_dirs.uri());
    dir_test.wait_for_listing("500 dirs");
    let prefix = format!("{}/Proj", many_dirs.root().display());
    dir_test.activate("location", None);
    settle();

    let mut comp_times = Vec::new();
    for suffix in ["", "e", "ec", "ect_1", "ect_12"] {
        let t0 = Instant::now();
        dir_test
            .window
            .address_bar()
            .entry()
            .set_text(&format!("{prefix}{suffix}"));
        settle();
        comp_times.push(t0.elapsed());
    }
    report_samples(
        "address_bar_completions_500_dirs",
        &comp_times,
        "Ctrl+L address bar typing over 500 subdirs",
    );
}

/// 9. Split View open, focus switch between panes, and close with 1,000 files.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_split_view_toggle_and_focus() {
    let fixture = Fixture::with_files(1_000);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("1000 files");
    wait_for_frames(&test.window, 1);

    let t_open = Instant::now();
    test.activate("split-view", None);
    wait_for_frames(&test.window, 2);
    report_single(
        "split_view_open_1000",
        t_open.elapsed(),
        "enable split view on 1000-file folder",
    );

    let mut focus_times = Vec::new();
    for i in 0..8 {
        let side = if i % 2 == 0 {
            PaneSide::End
        } else {
            PaneSide::Start
        };
        let t0 = Instant::now();
        test.window.activate_pane(side);
        wait_for_frames(&test.window, 1);
        focus_times.push(t0.elapsed());
    }
    report_samples(
        "split_view_focus_switch_1000",
        &focus_times,
        "switch active pane in split view (1000 files)",
    );

    let t_close = Instant::now();
    test.activate("split-view", None);
    wait_for_frames(&test.window, 1);
    report_single(
        "split_view_close_1000",
        t_close.elapsed(),
        "disable split view on 1000-file folder",
    );
}

/// 10. Expandable folders inside DetailsView (200 children) and 500-dir sidebar expand.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_details_tree_and_sidebar_500() {
    let fixture = Fixture::empty();
    let sub = fixture.path("Expanded_200");
    std::fs::create_dir(&sub).expect("sub");
    for i in 0..200 {
        std::fs::write(sub.join(format!("nested_{i:03}.txt")), b"x").expect("nested");
    }
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("root");
    test.window.folder_pane().model().tree().set_expandable(true);
    settle();

    let tree = test.window.folder_pane().model().tree().clone();
    let row = tree.row(0).expect("folder row 0");
    let t_exp = Instant::now();
    tree.set_expanded(&row, true);
    wait_until("200 nested items expanded in details", || {
        test.window.folder_pane().model().n_items() == 201
    });
    report_single(
        "details_tree_expand_200",
        t_exp.elapsed(),
        "expand 200-file subfolder in DetailsView",
    );

    let t_col = Instant::now();
    tree.set_expanded(&row, false);
    wait_until("details tree collapsed", || {
        test.window.folder_pane().model().n_items() == 1
    });
    report_single(
        "details_tree_collapse_200",
        t_col.elapsed(),
        "collapse 200-file subfolder in DetailsView",
    );

    // Sidebar 500 subfolders cold + inplace
    let big_drive = Fixture::empty();
    for i in 0..500 {
        std::fs::create_dir(big_drive.path(&format!("Dir_{i:03}"))).expect("dir");
    }
    let sb_test = open_with_drive(&big_drive);
    let sidebar = sb_test.window.sidebar();
    wait_until("drive chevron ready", || {
        section_chevron(&sb_test, "Fixture drive").is_visible()
    });

    let t_sb_cold = Instant::now();
    section_chevron(&sb_test, "Fixture drive").emit_clicked();
    wait_until("500 subfolders expanded", || {
        sidebar.labels().iter().any(|l| l == "Dir_499")
    });
    report_single(
        "sidebar_tree_first_expand_500",
        t_sb_cold.elapsed(),
        "cold expand 500 subfolders in sidebar",
    );

    let mut sb_collapse = Vec::new();
    let mut sb_expand = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        section_chevron(&sb_test, "Fixture drive").emit_clicked();
        settle();
        sb_collapse.push(t0.elapsed());

        let t1 = Instant::now();
        section_chevron(&sb_test, "Fixture drive").emit_clicked();
        settle();
        sb_expand.push(t1.elapsed());
    }
    report_samples(
        "sidebar_tree_collapse_500_inplace",
        &sb_collapse,
        "repeated collapse 500 subfolders",
    );
    report_samples(
        "sidebar_tree_expand_500_inplace",
        &sb_expand,
        "repeated expand 500 subfolders",
    );
}

/// 11. Local file operations: copy/paste 200 files, trash 200 files, and undo.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_file_ops_copy_trash_undo() {
    let src = Fixture::with_files(200);
    let dst = Fixture::empty();
    let test = TestWindow::open(&src.uri());
    test.wait_for_listing("src 200");

    test.activate("select-all", None);
    settle();
    test.activate("copy", None);
    settle();

    test.window.navigate(&dst.uri()).expect("navigate dst");
    test.wait_for_listing("dst empty");

    let t_paste = Instant::now();
    test.activate("paste", None);
    wait_until("200 files pasted", || {
        test.window.folder_pane().model().n_items() == 200
    });
    report_single(
        "file_op_copy_paste_200",
        t_paste.elapsed(),
        "copy+paste 200 files and reconcile",
    );

    test.activate("select-all", None);
    settle();
    let t_trash = Instant::now();
    test.activate("trash", None);
    wait_until("200 files trashed", || {
        test.window.folder_pane().model().n_items() == 0
    });
    report_single(
        "file_op_trash_200",
        t_trash.elapsed(),
        "trash 200 files and reconcile",
    );

    let t_undo = Instant::now();
    test.activate("undo", None);
    wait_until("200 files restored by undo", || {
        test.window.folder_pane().model().n_items() == 200
    });
    report_single(
        "file_op_undo_trash_200",
        t_undo.elapsed(),
        "undo trash of 200 files and reconcile",
    );
}

/// 12. Opening and listing a synthetic ZIP archive with 1,000 entries as a folder.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_archive_zip_1000_entries() {
    let fixture = Fixture::empty();
    let zip_path = fixture.path("archive_1000.zip");
    let status = std::process::Command::new("python3")
        .arg("-c")
        .arg(
            "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1], 'w', zipfile.ZIP_STORED) as z:\n    for i in range(1000):\n        z.writestr(f'entry_{i:04d}.txt', b'hello')\n",
        )
        .arg(&zip_path)
        .status()
        .expect("python3 zipfile");
    assert!(status.success(), "create synthetic zip");

    let zip_uri = gtk::gio::File::for_path(&zip_path).uri().to_string();
    let archive_uri = ox_core::location::ArchiveLocation::root(&zip_uri).uri();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("zip parent");

    let t0 = Instant::now();
    test.window.navigate(&archive_uri).expect("open zip");
    test.wait_for_listing("zip 1000 entries");
    let elapsed = t0.elapsed();
    assert_eq!(test.window.folder_pane().model().n_items(), 1_000);
    report_single(
        "archive_zip_open_1000_entries",
        elapsed,
        "open and list 1000-entry ZIP archive",
    );
}

/// 13. Theme switching (Light/Dark) and text-size scaling on 500 visible files.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_theme_and_text_scale() {
    let fixture = Fixture::with_files(500);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("500 files");
    wait_for_frames(&test.window, 1);

    let mut theme_times = Vec::new();
    for theme in ["dark", "light", "dark", "light"] {
        let t0 = Instant::now();
        test.activate("theme", Some(theme));
        wait_for_frames(&test.window, 1);
        theme_times.push(t0.elapsed());
    }
    report_samples(
        "theme_switch_500_files",
        &theme_times,
        "switch Light/Dark theme on 500 files",
    );

    let mut text_times = Vec::new();
    for action in [
        "text-larger",
        "text-larger",
        "text-smaller",
        "text-smaller",
        "text-reset",
    ] {
        let t0 = Instant::now();
        test.activate(action, None);
        wait_for_frames(&test.window, 1);
        text_times.push(t0.elapsed());
    }
    report_samples(
        "text_scale_step_500_files",
        &text_times,
        "Ctrl++ / Ctrl+- / Ctrl+0 text scaling on 500 files",
    );
}

/// 14. Memory & leak health: open, populate (1,000 files), and close 20 tabs in a loop.
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_memory_tab_churn() {
    let fixture = Fixture::with_files(1_000);
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("base tab");
    wait_for_frames(&test.window, 2);

    // Warm up one cycle before measuring baseline RSS
    test.window.add_tab(&fixture.uri()).expect("warmup tab");
    test.wait_for_listing("warmup");
    test.activate("close-tab", None);
    settle();

    let rss_before = rss_mib();
    let mut cycle_times = Vec::new();
    for _ in 0..20 {
        let t0 = Instant::now();
        test.window.add_tab(&fixture.uri()).expect("churn add tab");
        test.wait_for_listing("churn listed");
        test.activate("close-tab", None);
        settle();
        cycle_times.push(t0.elapsed());
    }
    wait_for_frames(&test.window, 2);
    let rss_after = rss_mib();
    let delta_mib = rss_after - rss_before;
    let note = format!(
        "20x open+list(1000)+close tab; RSS {rss_before:.1}->{rss_after:.1} MiB (delta {delta_mib:+.1} MiB)"
    );
    report_samples("memory_tab_churn_20_x_1000", &cycle_times, &note);
    // Sanity guard against catastrophic leaks (>100 MiB for 20x 1000-file tabs)
    assert!(
        delta_mib < 100.0,
        "excessive RSS growth during tab churn: {delta_mib:+.1} MiB"
    );
}

/// Measures GTK main-loop responsiveness while a bulk file operation runs by
/// firing a 16 ms heartbeat timer on the default main context and recording
/// every gap between ticks. A responsive UI keeps gaps near 16 ms; any main-
/// thread stall shows up directly in `max_stall_ms` and `p95_gap_ms`.
struct UiResponsivenessProbe {
    source: Option<gtk::glib::SourceId>,
    gaps: std::rc::Rc<std::cell::RefCell<Vec<std::time::Duration>>>,
}

impl UiResponsivenessProbe {
    fn start() -> Self {
        let gaps: std::rc::Rc<std::cell::RefCell<Vec<std::time::Duration>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let gaps_cb = std::rc::Rc::clone(&gaps);
        let last = std::cell::Cell::new(Instant::now());
        let source = gtk::glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
            let now = Instant::now();
            gaps_cb.borrow_mut().push(now.duration_since(last.replace(now)));
            gtk::glib::ControlFlow::Continue
        });
        Self {
            source: Some(source),
            gaps,
        }
    }

    fn finish(mut self) -> (usize, f64, f64) {
        if let Some(id) = self.source.take() {
            id.remove();
        }
        let mut ms: Vec<f64> = self
            .gaps
            .borrow()
            .iter()
            .map(|d| d.as_secs_f64() * 1000.0)
            .collect();
        ms.sort_by(f64::total_cmp);
        let ticks = ms.len();
        let max_stall = ms.last().copied().unwrap_or(0.0);
        let p95_gap = if ms.is_empty() {
            0.0
        } else {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let idx = ((ms.len() - 1) as f64 * 0.95).round() as usize;
            ms[idx.min(ms.len() - 1)]
        };
        (ticks, p95_gap, max_stall)
    }
}

/// Creates `folders` subdirectories, each containing `files_per_folder` small files.
fn create_nested_tree(fixture: &Fixture, folders: usize, files_per_folder: usize) {
    for dir_idx in 0..folders {
        let dir_path = fixture.path(&format!("Dir_{dir_idx:03}"));
        std::fs::create_dir(&dir_path).expect("nested dir");
        for file_idx in 0..files_per_folder {
            std::fs::write(
                dir_path.join(format!("item_{file_idx:03}.txt")),
                b"synthetic payload for bulk op benchmark",
            )
            .expect("nested file");
        }
    }
}

/// Confirms the permanent-delete dialog once it appears over `test.window`.
fn confirm_permanent_delete_dialog(test: &TestWindow) {
    let dialog = super::super::file_ops_support::open_dialog(test);
    dialog.press("Yes");
    super::super::file_ops_support::wait_for_no_dialog(test);
}

/// 15. Bulk permanent delete, bulk trash, and bulk move (files & nested folders)
/// across multiple scales, measuring both wall-clock throughput and GTK main-loop
/// responsiveness (max stall / p95 tick gap).
#[gtk::test]
#[ignore = "performance benchmark; run via native/tools/bench.py"]
fn bench_ext_bulk_delete_and_move_responsiveness() {
    // --- A. Bulk Permanent Delete (flat files) ---
    for count in [100usize, 1_000, 3_000] {
        let fixture = Fixture::with_files(count);
        let test = TestWindow::open(&fixture.uri());
        test.wait_for_listing("bulk delete flat");
        test.activate("select-all", None);
        settle();

        test.activate("delete-permanently", None);
        let probe = UiResponsivenessProbe::start();
        let t0 = Instant::now();
        confirm_permanent_delete_dialog(&test);
        wait_until("bulk permanent delete done", || {
            test.window.folder_pane().model().n_items() == 0
        });
        let elapsed = t0.elapsed();
        let (ticks, p95_gap, max_stall) = probe.finish();
        #[expect(clippy::cast_precision_loss)]
        let rate = count as f64 / elapsed.as_secs_f64().max(1e-6);
        report_single(
            &format!("bulk_perm_delete_flat_{count}"),
            elapsed,
            &format!(
                "{count} files | {rate:.0} items/s | ui_ticks={ticks} | ui_p95_gap={p95_gap:.1}ms | ui_max_stall={max_stall:.1}ms"
            ),
        );
    }

    // --- B. Bulk Permanent Delete (nested folders: 50 dirs x 20 files = 1,000 files) ---
    {
        let fixture = Fixture::empty();
        create_nested_tree(&fixture, 50, 20);
        let test = TestWindow::open(&fixture.uri());
        test.wait_for_listing("bulk delete nested");
        test.activate("select-all", None);
        settle();

        test.activate("delete-permanently", None);
        let probe = UiResponsivenessProbe::start();
        let t0 = Instant::now();
        confirm_permanent_delete_dialog(&test);
        wait_until("bulk nested delete done", || {
            test.window.folder_pane().model().n_items() == 0
        });
        let elapsed = t0.elapsed();
        let (ticks, p95_gap, max_stall) = probe.finish();
        let rate = 1000.0 / elapsed.as_secs_f64().max(1e-6);
        report_single(
            "bulk_perm_delete_nested_50x20",
            elapsed,
            &format!(
                "50 dirs x 20 files (1000 files) | {rate:.0} files/s | ui_ticks={ticks} | ui_p95_gap={p95_gap:.1}ms | ui_max_stall={max_stall:.1}ms"
            ),
        );
    }

    // --- C. Bulk Trash (flat files) ---
    for count in [100usize, 1_000] {
        let fixture = Fixture::with_files(count);
        let test = TestWindow::open(&fixture.uri());
        test.wait_for_listing("bulk trash flat");
        test.activate("select-all", None);
        settle();

        let probe = UiResponsivenessProbe::start();
        let t0 = Instant::now();
        test.activate("trash", None);
        wait_until("bulk trash done", || {
            test.window.folder_pane().model().n_items() == 0
        });
        let elapsed = t0.elapsed();
        let (ticks, p95_gap, max_stall) = probe.finish();
        #[expect(clippy::cast_precision_loss)]
        let rate = count as f64 / elapsed.as_secs_f64().max(1e-6);
        report_single(
            &format!("bulk_trash_flat_{count}"),
            elapsed,
            &format!(
                "{count} files | {rate:.0} items/s | ui_ticks={ticks} | ui_p95_gap={p95_gap:.1}ms | ui_max_stall={max_stall:.1}ms"
            ),
        );
    }

    // --- D. Bulk Move (same filesystem: flat files) ---
    for count in [100usize, 1_000, 3_000] {
        let src = Fixture::with_files(count);
        let dst = Fixture::empty();
        let test = TestWindow::open(&src.uri());
        test.wait_for_listing("bulk move src");
        test.activate("select-all", None);
        settle();
        test.activate("cut", None);
        settle();

        test.window.navigate(&dst.uri()).expect("navigate dst");
        test.wait_for_listing("bulk move dst");

        let probe = UiResponsivenessProbe::start();
        let t0 = Instant::now();
        test.activate("paste", None);
        wait_until("bulk move done", || {
            test.window.folder_pane().model().n_items() as usize == count
        });
        let elapsed = t0.elapsed();
        let (ticks, p95_gap, max_stall) = probe.finish();
        #[expect(clippy::cast_precision_loss)]
        let rate = count as f64 / elapsed.as_secs_f64().max(1e-6);
        report_single(
            &format!("bulk_move_flat_{count}"),
            elapsed,
            &format!(
                "{count} files | {rate:.0} items/s | ui_ticks={ticks} | ui_p95_gap={p95_gap:.1}ms | ui_max_stall={max_stall:.1}ms"
            ),
        );
    }

    // --- E. Bulk Move (same filesystem: nested folders 50 dirs x 20 files = 1,000 files) ---
    {
        let src = Fixture::empty();
        create_nested_tree(&src, 50, 20);
        let dst = Fixture::empty();
        let test = TestWindow::open(&src.uri());
        test.wait_for_listing("bulk move nested src");
        test.activate("select-all", None);
        settle();
        test.activate("cut", None);
        settle();

        test.window.navigate(&dst.uri()).expect("navigate dst");
        test.wait_for_listing("bulk move nested dst");

        let probe = UiResponsivenessProbe::start();
        let t0 = Instant::now();
        test.activate("paste", None);
        wait_until("bulk move nested done", || {
            test.window.folder_pane().model().n_items() == 50
        });
        let elapsed = t0.elapsed();
        let (ticks, p95_gap, max_stall) = probe.finish();
        let rate = 1000.0 / elapsed.as_secs_f64().max(1e-6);
        report_single(
            "bulk_move_nested_50x20",
            elapsed,
            &format!(
                "50 dirs x 20 files (1000 files) | {rate:.0} files/s | ui_ticks={ticks} | ui_p95_gap={p95_gap:.1}ms | ui_max_stall={max_stall:.1}ms"
            ),
        );
    }
}
