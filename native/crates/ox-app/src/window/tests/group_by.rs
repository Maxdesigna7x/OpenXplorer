// SPDX-License-Identifier: AGPL-3.0-only
//! Explorer's Group by in a real window (VIEW-022): grouping apart from
//! the sort, Explorer's name ranges and date periods, Downloads grouped by
//! date out of the box, and the Sort menu's More and Group by submenus.
//!
//! With `OX_NATIVE_CAPTURE_DIR` set, this also saves
//! `native-group-by-date.png`, `native-sort-menu.png` and
//! `native-group-by-menu.png`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use gtk::glib;
use gtk::prelude::*;
use ox_core::grouping::GroupBy;
use ox_core::location::file_uri;
use ox_core::places::FolderLocations;
use ox_core::settings::PreferencesUpdate;

use crate::folder_view::sorting::SortColumn;
use crate::test_support::harness::{
    capture, capture_popover, descendants, wait_for_frames, wait_until, Fixture, TestWindow,
};
use crate::window::command_bar::menus::sort_menu;
use crate::window::menu_popover::MenuEntry;

use super::view_styles::{ask_from_folder_options, close_folder_options, open_folder_options};

/// The headings the details view draws, top to bottom, each with its
/// group's count.
fn headings(test: &TestWindow) -> Vec<String> {
    wait_for_frames(&test.window, 3);
    let column_view = test.window.folder_pane().details().column_view().clone();
    let mut labels: Vec<(f64, String)> = descendants::<gtk::Label>(&column_view)
        .into_iter()
        .filter(|label| label.has_css_class("group-title") && label.is_mapped())
        .filter_map(|label| {
            let point = label.compute_point(&column_view, &gtk::graphene::Point::new(0.0, 0.0))?;
            Some((f64::from(point.y()), label.text().to_string()))
        })
        .collect();
    labels.sort_by(|a, b| a.0.total_cmp(&b.0));
    super::support::with_group_counts(test, labels.into_iter().map(|(_, text)| text).collect())
}

/// Sets the modification time of `path` to `age` ago.
fn age(path: &Path, age: Duration) {
    fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(SystemTime::now() - age))
        .expect("the date is set");
}

/// Three years, a date that is "A long time ago" on any day.
const LONG_AGO: Duration = Duration::from_secs(3 * 366 * 86_400);

/// A home with a Downloads folder holding a folder and a file from today
/// and a file from long ago.
struct TestHome {
    _root: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
}

impl TestHome {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("the test home has room");
        let base = fs::canonicalize(root.path()).expect("the folder resolves");
        let home = base.join("home");
        let config = base.join("config");
        let downloads = home.join("Downloads");
        fs::create_dir_all(downloads.join("Installers")).expect("a folder");
        fs::create_dir_all(&config).expect("a folder");
        fs::write(downloads.join("today.txt"), "x").expect("a file");
        let old = downloads.join("old manual.pdf");
        fs::write(&old, "x").expect("a file");
        age(&old, LONG_AGO);
        Self {
            _root: root,
            home,
            config,
        }
    }

    fn locations(&self) -> FolderLocations {
        FolderLocations::new(self.home.clone(), &self.config)
    }

    fn downloads(&self) -> String {
        file_uri(&self.home.join("Downloads"))
    }
}

/// Grouped by date modified, each period is sorted by name, as Explorer
/// does: the groups no longer follow the sort.
///
/// parity: VIEW-022
#[gtk::test]
fn grouping_by_date_keeps_the_name_sort_within_each_group() {
    let fixture = Fixture::empty();
    for name in ["zeta.txt", "alpha.txt", "beta.txt"] {
        fixture.write(name);
    }
    age(&fixture.path("beta.txt"), LONG_AGO);
    let test = TestWindow::open(&fixture.uri());
    assert_eq!(test.action_state("sort").as_deref(), Some("name"));

    test.activate("group-by", Some("modified"));

    assert_eq!(test.action_state("group-by").as_deref(), Some("modified"));
    assert_eq!(
        test.action_state("sort").as_deref(),
        Some("name"),
        "the sort stays"
    );
    assert_eq!(
        test.names(),
        ["alpha.txt", "zeta.txt", "beta.txt"],
        "today's by name, then long ago's"
    );
    assert_eq!(headings(&test), ["Today (2)", "A long time ago (1)"]);

    test.activate("direction", Some("descending"));
    assert_eq!(
        test.names(),
        ["zeta.txt", "alpha.txt", "beta.txt"],
        "the sort turns within the groups, which keep their order"
    );
}

/// Grouped by name, the names fall in Explorer's letter ranges, and the
/// selection survives regrouping; by size, folders come first.
///
/// parity: VIEW-022
#[gtk::test]
fn names_fall_in_explorers_letter_ranges() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    assert!(test.window.select_named("Notes 2.txt"));

    test.activate("group-by", Some("name"));

    assert_eq!(headings(&test), ["A – H (1)", "I – P (2)", "Q – Z (1)"]);
    assert_eq!(
        test.names(),
        ["Documents", "Notes 2.txt", "Notes 10.txt", "Résumé.txt"]
    );
    assert_eq!(
        test.selected_names(),
        ["Notes 2.txt"],
        "regrouping keeps the selection"
    );
    test.activate("group-by", Some("size"));
    assert_eq!(headings(&test), ["Folders (1)", "Tiny (0 – 16 KB) (3)"]);
    assert_eq!(test.selected_names(), ["Notes 2.txt"], "and regrouping again");
}

/// A group's count follows the files: one added or removed shows in its
/// heading at the next listing (F5), without the folder being opened
/// again. Before, "Today (2)" kept its first count.
///
/// parity: VIEW-022
#[gtk::test]
fn group_counts_follow_files_added_and_removed() {
    let home = TestHome::new();
    let downloads = home.downloads();
    let test = TestWindow::open_with_standard_folders(&downloads, home.locations(), |_| {});
    assert_eq!(headings(&test), ["Today (2)", "A long time ago (1)"]);
    let new_file = home.home.join("Downloads").join("receipt.pdf");

    fs::write(&new_file, "x").expect("a new file");
    test.activate("refresh", None);
    wait_until("the new file", || {
        test.names().contains(&"receipt.pdf".to_owned())
    });
    assert_eq!(headings(&test), ["Today (3)", "A long time ago (1)"]);

    fs::remove_file(&new_file).expect("the file goes");
    test.activate("refresh", None);
    wait_until("the file to go", || {
        !test.names().contains(&"receipt.pdf".to_owned())
    });
    assert_eq!(headings(&test), ["Today (2)", "A long time ago (1)"]);
}

/// Date groups follow the calendar past midnight: when the day changes,
/// today's files move to Yesterday without the folder being opened again.
///
/// parity: VIEW-022
#[gtk::test]
fn date_groups_move_on_when_the_day_changes() {
    let home = TestHome::new();
    let downloads = home.downloads();
    let test = TestWindow::open_with_standard_folders(&downloads, home.locations(), |_| {});
    assert_eq!(headings(&test), ["Today (2)", "A long time ago (1)"]);

    let tomorrow = glib::DateTime::now_local()
        .and_then(|now| now.add_days(1))
        .expect("tomorrow");
    crate::folder_view::groups::set_clock_for_tests(Some(tomorrow));
    test.window.follow_the_day();
    let shown = headings(&test);
    crate::folder_view::groups::set_clock_for_tests(None);
    assert_eq!(shown, ["Yesterday (2)", "A long time ago (1)"]);
}

/// Columns shown, hidden or moved while the groups are headed: Downloads
/// grouped, then the Recycle Bin (its own columns) and Back, then a column
/// chosen and taken away again. GTK 4.22 crashed on Back after it had
/// finalized group headers whose cells were still in them.
///
/// parity: VIEW-022
#[gtk::test]
fn columns_change_safely_while_the_groups_are_headed() {
    super::file_ops_support::require_private_trash();
    let home = TestHome::new();
    let downloads = home.downloads();
    let test = TestWindow::open_with_standard_folders(&downloads, home.locations(), |_| {});
    assert_eq!(headings(&test), ["Today (2)", "A long time ago (1)"]);

    test.window.navigate("trash:///").expect("the Recycle Bin");
    test.wait_for_listing("the Recycle Bin");
    wait_for_frames(&test.window, 4);
    test.activate("back", None);
    test.wait_for_listing("Downloads");
    wait_for_frames(&test.window, 4);
    assert_eq!(
        headings(&test),
        ["Today (2)", "A long time ago (1)"],
        "the groups are headed again"
    );

    let details = test.window.folder_pane().details();
    let before = details.chosen_columns();
    let mut more = before.clone();
    more.push(SortColumn::Created);
    details.show_chosen_columns(more);
    wait_for_frames(&test.window, 4);
    assert_eq!(headings(&test), ["Today (2)", "A long time ago (1)"]);
    details.show_chosen_columns(before);
    wait_for_frames(&test.window, 4);
    assert_eq!(headings(&test), ["Today (2)", "A long time ago (1)"]);
}

/// Downloads opens grouped by date, as in Explorer, while other folders
/// share the style without groups; choosing (None) in Downloads is
/// remembered for Downloads only.
///
/// parity: VIEW-022
#[gtk::test]
fn downloads_is_grouped_by_date_until_the_user_chooses_otherwise() {
    let home = TestHome::new();
    let downloads = home.downloads();
    let test = TestWindow::open_with_standard_folders(&downloads, home.locations(), |_| {});
    test.share_one_view();
    assert_eq!(test.action_state("group-by").as_deref(), Some("modified"));
    assert_eq!(
        test.names(),
        ["Installers", "today.txt", "old manual.pdf"],
        "newest group first, folders first within it"
    );
    assert_eq!(headings(&test), ["Today (2)", "A long time ago (1)"]);
    capture(&test.window, "native-group-by-date.png");

    test.window
        .navigate(&file_uri(&home.home))
        .expect("the home folder");
    test.wait_for_listing("the home folder");
    assert_eq!(test.action_state("group-by").as_deref(), Some("none"));
    assert!(headings(&test).is_empty(), "an ungrouped list has no heading");

    test.window.navigate(&downloads).expect("Downloads");
    test.wait_for_listing("Downloads");
    assert_eq!(test.action_state("group-by").as_deref(), Some("modified"));

    test.activate("group-by", Some("none"));
    assert!(headings(&test).is_empty());
    wait_until("the choice to be saved", || {
        test.context.settings_data().preferences.downloads_group_by == Some(GroupBy::None)
    });
    let shared = test.context.settings_data().preferences.view_defaults;
    assert!(
        shared.is_none_or(|style| style.grouping() == GroupBy::None),
        "the other folders' style is unchanged"
    );
    test.window
        .navigate(&file_uri(&home.home))
        .expect("the home folder");
    test.wait_for_listing("the home folder");
    test.window.navigate(&downloads).expect("Downloads");
    test.wait_for_listing("Downloads");
    assert_eq!(test.action_state("group-by").as_deref(), Some("none"));
}

/// With each folder keeping its own style, Downloads is grouped by date
/// until it has a style of its own, which then keeps its Group by.
///
/// parity: VIEW-022, VIEW-020
#[gtk::test]
fn downloads_keeps_its_own_group_by_when_each_folder_keeps_a_style() {
    let home = TestHome::new();
    let downloads = home.downloads();
    let test = TestWindow::open_with_standard_folders(&file_uri(&home.home), home.locations(), |_| {});
    let per_folder = PreferencesUpdate {
        per_folder_views: Some(true),
        ..PreferencesUpdate::default()
    };
    test.context
        .update_preferences(per_folder, |result| result.expect("saved"));
    wait_until("the preference", || {
        test.context.settings_data().preferences.per_folder_views
    });
    test.window.navigate(&downloads).expect("Downloads");
    test.wait_for_listing("Downloads");
    assert_eq!(test.action_state("group-by").as_deref(), Some("modified"));

    test.activate("group-by", Some("type"));
    wait_until("Downloads' own style", || {
        let preferences = test.context.settings_data().preferences;
        preferences.view_in(&downloads, Some(&downloads)).grouping() == GroupBy::Type
    });
    test.window
        .navigate(&file_uri(&home.home))
        .expect("the home folder");
    test.wait_for_listing("the home folder");
    assert_eq!(test.action_state("group-by").as_deref(), Some("none"));
    test.window.navigate(&downloads).expect("Downloads");
    test.wait_for_listing("Downloads");
    assert_eq!(test.action_state("group-by").as_deref(), Some("type"));
}

/// Folder Options > Apply to Folders and Reset Folders cover the
/// Group by kept for Downloads apart from the shared style: Apply gives
/// Downloads the applied Group by, and Reset groups it by date again.
///
/// parity: VIEW-020, VIEW-022
#[gtk::test]
fn apply_to_all_and_reset_folders_cover_the_group_by_of_downloads() {
    let home = TestHome::new();
    let downloads = home.downloads();
    let test = TestWindow::open_with_standard_folders(&downloads, home.locations(), |_| {});
    test.share_one_view();
    test.activate("group-by", Some("type"));
    wait_until("the choice to be saved", || {
        test.context.settings_data().preferences.downloads_group_by == Some(GroupBy::Type)
    });
    test.window
        .navigate(&file_uri(&home.home))
        .expect("the home folder");
    test.wait_for_listing("the home folder");
    assert_eq!(test.action_state("group-by").as_deref(), Some("none"));

    let options = open_folder_options(&test);
    ask_from_folder_options(&options, "Apply to Folders").press("Yes");
    // The shared style was saved already, with the first Group by: what
    // Apply to Folders writes is Downloads' Group by, the applied one.
    wait_until("the applied view", || {
        test.context.settings_data().preferences.downloads_group_by == Some(GroupBy::None)
    });
    close_folder_options(&test, &options, "OK");
    test.window.navigate(&downloads).expect("Downloads");
    test.wait_for_listing("Downloads");
    assert_eq!(
        test.action_state("group-by").as_deref(),
        Some("none"),
        "Downloads shows the applied view, not the Group by chosen there before"
    );

    test.activate("group-by", Some("type"));
    wait_until("the choice to be saved", || {
        test.context.settings_data().preferences.downloads_group_by == Some(GroupBy::Type)
    });
    let options = open_folder_options(&test);
    ask_from_folder_options(&options, "Reset Folders").press("Yes");
    wait_until("the default view of Downloads", || {
        test.action_state("group-by").as_deref() == Some("modified")
    });
    assert_eq!(test.context.settings_data().preferences.downloads_group_by, None);
    close_folder_options(&test, &options, "OK");
}

/// The first group's heading is in sight when a grouped folder opens: no
/// row of the list hides it.
///
/// parity: VIEW-022
#[gtk::test]
fn the_first_heading_is_shown_when_a_grouped_folder_opens() {
    let home = TestHome::new();
    for number in 0..40 {
        fs::write(
            home.home.join("Downloads").join(format!("file {number}.txt")),
            "x",
        )
        .expect("a file");
    }
    let test = TestWindow::open_with_standard_folders(&file_uri(&home.home), home.locations(), |_| {});
    test.window.navigate(&home.downloads()).expect("Downloads");
    test.wait_for_listing("Downloads");
    wait_for_frames(&test.window, 5);
    let scrolled = test.window.folder_pane().details().vadjustment().value();
    assert!(scrolled < 0.5, "Downloads opens at its first heading: {scrolled}");
    assert_eq!(headings(&test).first().map(String::as_str), Some("Today (42)"));
}

/// Back to a grouped folder puts the view where it was: showing a list
/// from its top must not override a restored position.
///
/// parity: VIEW-022, NAV-008
#[gtk::test]
fn back_to_a_grouped_folder_keeps_its_scroll_position() {
    let home = TestHome::new();
    for number in 0..80 {
        fs::write(
            home.home.join("Downloads").join(format!("file {number}.txt")),
            "x",
        )
        .expect("a file");
    }
    let test = TestWindow::open_with_standard_folders(&home.downloads(), home.locations(), |_| {});
    let adjustment = test.window.folder_pane().details().vadjustment();
    wait_for_frames(&test.window, 5);
    adjustment.set_value(400.0);
    wait_for_frames(&test.window, 3);
    let scrolled = adjustment.value();
    assert!(scrolled > 300.0, "the list scrolls: {scrolled}");

    test.window
        .navigate(&file_uri(&home.home))
        .expect("the home folder");
    test.wait_for_listing("the home folder");
    test.activate("back", None);
    test.wait_for_listing("Downloads");
    wait_for_frames(&test.window, 8);

    let restored = test.window.folder_pane().details().vadjustment().value();
    assert!(
        (restored - scrolled).abs() < 1.0,
        "back to {scrolled}, not {restored}"
    );
}

/// The Sort menu's submenus: More holds Size and the further keys, and
/// Group by Explorer's choices, "Same as sort" and (None). A submenu opens
/// beside the Sort menu, as Windows 11's do, and choosing one of its items
/// closes both and groups the folder.
///
/// parity: VIEW-022
#[gtk::test]
fn the_sort_menu_has_more_and_group_by_submenus() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.window.right_click(None);
    let menu = test.window.context_menu();
    let sort = menu.open_submenu_of("Sort by");
    assert!(sort.row_labels().contains(&"Group by".to_owned()));
    capture_popover(&test.window, sort.upcast_ref(), "native-sort-menu.png");
    let sort_rows = sort.row_labels();
    // Clicking Group by opens its choices beside the Sort submenu.
    let group_by = sort.open_submenu_of("Group by");
    assert_eq!(
        group_by.row_labels(),
        [
            "Name",
            "Date modified",
            "Type",
            "Size",
            "Date created",
            "Same as sort",
            "(None)"
        ]
    );
    assert_eq!(sort.row_labels(), sort_rows, "the Sort submenu stays as it was");
    assert!(menu.is_visible() && sort.is_visible(), "the menus stay open");
    assert_eq!(open_menus(&test).len(), 3, "the menu and two submenus");
    capture_popover(&test.window, group_by.upcast_ref(), "native-group-by-menu.png");

    // Left closes only Group by, the keyboard back on its row; Right opens
    // it again, the keyboard on its first item.
    assert!(group_by.press_in_list(gtk::gdk::Key::Left));
    assert!(sort.open_submenu_menu().is_none());
    assert!(sort.is_visible());
    assert_eq!(focused_row_label(&sort).as_deref(), Some("Group by"));
    assert!(sort.press_in_list(gtk::gdk::Key::Right));
    let group_by = sort.open_submenu_menu().expect("Right opens Group by");
    assert_eq!(focused_row_label(&group_by).as_deref(), Some("Name"));
    // Escape closes only Group by too.
    assert!(group_by.press_in_list(gtk::gdk::Key::Escape));
    assert!(sort.open_submenu_menu().is_none() && sort.is_visible());

    // More holds Size and the further keys.
    let more = sort.open_submenu_of("More");
    assert_eq!(
        more.row_labels(),
        [
            "Size",
            "Date created",
            "Date accessed",
            "File extension",
            "Permissions",
            "Owner",
            "User group",
            "Link destination"
        ]
    );

    // Opening Group by closes More; choosing in it closes every menu,
    // then groups.
    let group_by = sort.open_submenu_of("Group by");
    assert!(!more.is_visible(), "one submenu open beside a menu");
    group_by.row("Date modified").emit_activate();
    assert_eq!(test.action_state("group-by").as_deref(), Some("modified"));
    wait_until("the menus to close", || !menu.is_visible());
    assert_eq!(open_menus(&test), Vec::<String>::new());
}

/// Resting the pointer on Group by opens it after Windows' menu show delay,
/// 400 ms, and not before; resting on another row as long closes it. The
/// keyboard stays in the Sort menu.
///
/// parity: VIEW-022
#[gtk::test]
fn a_submenu_opens_when_the_pointer_rests_on_its_row() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let sort = sort_button(&test);
    let menu = sort
        .popover()
        .and_downcast::<crate::window::menu_popover::MenuPopover>()
        .expect("an app menu");
    sort.popup();
    wait_until("the Sort menu", || menu.is_visible());
    assert_eq!(
        crate::window::menu_popover::SUBMENU_DELAY,
        Duration::from_millis(400),
        "Windows' MenuShowDelay"
    );
    let rested = Instant::now();
    menu.hover_row(Some("Group by"));
    // Without waiting for frames, which a slow machine may take long
    // enough to draw that the delay passes.
    let waited = std::rc::Rc::new(std::cell::Cell::new(false));
    let done = std::rc::Rc::clone(&waited);
    glib::timeout_add_local_once(Duration::from_millis(250), move || done.set(true));
    wait_until("a moment", || waited.get());
    if rested.elapsed() < crate::window::menu_popover::SUBMENU_DELAY {
        assert!(menu.open_submenu_menu().is_none(), "not before the delay");
    }
    wait_until("Group by to open", || menu.open_submenu_menu().is_some());
    assert!(rested.elapsed() >= Duration::from_millis(400));
    let group_by = menu.open_submenu_menu().expect("Group by");
    assert!(group_by.row_labels().contains(&"Same as sort".to_owned()));
    let focus = gtk::prelude::GtkWindowExt::focus(&test.window);
    assert!(
        focus.is_none_or(|focus| !focus.is_ancestor(&group_by)),
        "the pointer opening a submenu leaves the keyboard where it was"
    );

    // Resting on Name closes it once the delay passes.
    menu.hover_row(Some("Name"));
    assert!(menu.open_submenu_menu().is_some(), "not at once");
    wait_until("Group by to close", || menu.open_submenu_menu().is_none());
    assert!(!group_by.is_visible());
    assert!(menu.is_visible(), "the Sort menu stays open");
}

/// The keyboard moving on before the pointer has rested on Group by for
/// the delay takes over, as in Windows: Group by does not open beside the
/// row the keyboard went to. Once the pointer has opened it, the keyboard
/// leaving its row closes it.
///
/// parity: VIEW-022
#[gtk::test]
fn the_keyboard_takes_over_from_a_resting_pointer() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let sort = sort_button(&test);
    let menu = sort
        .popover()
        .and_downcast::<crate::window::menu_popover::MenuPopover>()
        .expect("an app menu");
    sort.popup();
    wait_until("the Sort menu", || menu.is_mapped());
    let row = menu.row("Group by");
    let focus = || gtk::prelude::GtkWindowExt::focus(&test.window);
    let down = |count: i32| {
        menu.row_list()
            .emit_move_cursor(gtk::MovementStep::DisplayLines, count, false, false);
    };
    menu.hover_row(Some("Group by"));
    assert_eq!(
        focus(),
        Some(row.clone().upcast()),
        "the pointer puts the keyboard there"
    );
    down(1);
    assert!(focus().is_some_and(|focus| focus != row), "Down moves on");
    wait_past_the_submenu_delay(&test);
    assert!(menu.open_submenu_menu().is_none(), "Group by stays closed");

    // The pointer comes back and opens it; Up leaves its row and closes it.
    menu.hover_row(None);
    menu.hover_row(Some("Group by"));
    wait_until("Group by to open", || menu.open_submenu_menu().is_some());
    let group_by = menu.open_submenu_menu().expect("Group by");
    down(-1);
    assert!(focus().is_some_and(|focus| focus != row), "Up moves on");
    assert!(menu.open_submenu_menu().is_none(), "it closes at once");
    assert!(!group_by.is_visible());
    assert!(menu.is_visible(), "the Sort menu stays open");
}

/// Moving the pointer diagonally from Group by towards its open submenu
/// crosses other rows of the Sort menu; the submenu stays open, as on
/// Windows, once the pointer reaches it before the delay passes. Leaving
/// the menus keeps it open too.
///
/// parity: VIEW-022
#[gtk::test]
fn moving_towards_an_open_submenu_keeps_it_open() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let sort = sort_button(&test);
    let menu = sort
        .popover()
        .and_downcast::<crate::window::menu_popover::MenuPopover>()
        .expect("an app menu");
    sort.popup();
    wait_until("the Sort menu", || menu.is_visible());
    let group_by = menu.open_submenu_of("Group by");
    // On the way, the pointer crosses Folders first, below Group by.
    // It reaches the submenu well within the delay.
    menu.hover_row(Some("Folders first"));
    group_by.pointer_enters();
    group_by.hover_row(Some("Type"));
    wait_past_the_submenu_delay(&test);
    assert_eq!(menu.open_submenu_menu().as_ref(), Some(&group_by), "still open");
    assert!(group_by.is_visible());
    // The pointer leaves both menus.
    group_by.hover_row(None);
    menu.hover_row(None);
    wait_past_the_submenu_delay(&test);
    assert!(group_by.is_visible(), "leaving the menus closes nothing");
}

/// A menu closed with a submenu open closes the submenu first, and opens
/// again without it.
///
/// parity: VIEW-022
#[gtk::test]
fn a_menu_closed_with_a_submenu_open_reopens_without_it() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let sort = sort_button(&test);
    let menu = sort
        .popover()
        .and_downcast::<crate::window::menu_popover::MenuPopover>()
        .expect("an app menu");
    sort.popup();
    wait_until("the Sort menu", || menu.is_visible());
    let sort_rows = menu.row_labels();
    let group_by = menu.open_submenu_of("Group by");
    // Which popup leaves the screen first.
    let order: std::rc::Rc<std::cell::RefCell<Vec<&str>>> = std::rc::Rc::default();
    for (popover, name) in [(&group_by, "Group by"), (&menu, "Sort")] {
        let surface = gtk::prelude::NativeExt::surface(popover).expect("on screen");
        let order = std::rc::Rc::clone(&order);
        surface.connect_mapped_notify(move |surface| {
            if !surface.is_mapped() {
                order.borrow_mut().push(name);
            }
        });
    }
    menu.popdown();
    wait_until("the menu to close", || !menu.is_visible());
    assert_eq!(*order.borrow(), ["Group by", "Sort"], "a submenu closes first");
    assert!(menu.open_submenu_menu().is_none());
    sort.popup();
    wait_until("the Sort menu again", || menu.is_visible());
    assert_eq!(menu.row_labels(), sort_rows);
    assert!(menu.open_submenu_menu().is_none(), "no submenu opens with it");
}

/// The Sort menu's submenus hold what Explorer's do.
///
/// parity: VIEW-022
#[gtk::test]
fn the_sort_menu_s_submenus_hold_explorer_s_choices() {
    let submenu = |label: &str| -> Vec<String> {
        sort_menu()
            .into_iter()
            .find_map(|entry| match entry {
                MenuEntry::Item(item) if item.label == label => Some(item.submenu),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the Sort menu has {label}"))
            .into_iter()
            .map(|entry| match entry {
                MenuEntry::Item(item) => item.label,
                MenuEntry::Divider => "-".to_owned(),
            })
            .collect()
    };
    assert_eq!(
        submenu("More"),
        [
            "Size",
            "Date created",
            "Date accessed",
            "File extension",
            "Permissions",
            "Owner",
            "User group",
            "Link destination"
        ]
    );
    assert_eq!(
        submenu("Group by"),
        [
            "Name",
            "Date modified",
            "Type",
            "Size",
            "Date created",
            "Same as sort",
            "(None)"
        ]
    );
}

/// The label of the row with the keyboard focus.
fn focused_row_label(menu: &crate::window::menu_popover::MenuPopover) -> Option<String> {
    let row = menu.row_list().focus_child().and_downcast::<gtk::ListBoxRow>()?;
    let labels = menu.row_labels();
    let labels: Vec<&String> = labels.iter().filter(|label| *label != "-").collect();
    labels
        .get(usize::try_from(row.index()).ok()?)
        .map(|label| (*label).clone())
}

/// A folder of many more files than fit on screen, with one subfolder,
/// shown in Details and scrolled to the middle.
fn long_folder_scrolled_to_the_middle(fixture: &Fixture) -> TestWindow {
    long_folder_of(fixture, 400)
}

/// A folder of `files` files spread over many groups and one subfolder,
/// shown in Details and scrolled to the middle.
fn long_folder_of(fixture: &Fixture, files: usize) -> TestWindow {
    fs::create_dir(fixture.path("Archive")).expect("a subfolder");
    for number in 0..40 {
        fs::write(fixture.path(&format!("Archive/old {number:02}.txt")), b"x").expect("a file");
    }
    // Spread over many groups, so headings fall all through the list:
    // names from A to Z, dates from today to long ago, several sizes.
    let days = [0_u64, 1, 3, 9, 40, 200, 1200];
    for number in 0..files {
        let letter = char::from(b'a' + u8::try_from(number % 26).expect("a letter"));
        let name = format!("{letter} file {number:04}.txt");
        fs::write(fixture.path(&name), vec![b'x'; (number % 5) * 40_000]).expect("a file");
        age(
            &fixture.path(&name),
            Duration::from_secs(days[number % days.len()] * 86_400 + 60),
        );
    }
    // Shown and laid out: GTK makes rows and headings only for a list on
    // screen.
    let test = super::geometry::laid_out(&fixture.uri());
    // The same size on every machine, so about as many rows show.
    test.window.set_default_size(1100, 760);
    wait_until("the test window's size", || {
        (test.window.width() - 1100).abs() <= 8 && (test.window.height() - 760).abs() <= 8
    });
    test.activate("view", Some("details"));
    test.wait_for_listing("the folder");
    scroll_to_the_middle(&test);
    test
}

/// Scrolls the details view halfway down and lets it draw.
fn scroll_to_the_middle(test: &TestWindow) {
    let adjustment = test.window.folder_pane().details().vadjustment();
    wait_until("a list longer than the view", || {
        adjustment.upper() > adjustment.page_size() * 4.0
    });
    adjustment.set_value((adjustment.upper() - adjustment.page_size()) / 2.0);
    wait_for_frames(&test.window, 3);
}

/// Scrolls the grouped details view so that a group's heading near the
/// middle of the list is in the middle of the screen, then waits until
/// headings are drawn. Found from
/// the list's own groups, so it does not depend on the window's size, the
/// row height or how many rows a group has.
fn scroll_to_a_heading_in_the_middle(test: &TestWindow, by: &str) {
    let details = test.window.folder_pane().details();
    let layout = details
        .grouped()
        .and_then(|grouped| grouped.layout())
        .expect("a grouped list has headings");
    let middle = layout.len() / 2;
    let group_start = (0..layout.groups().len())
        .filter_map(|index| layout.heading_slot(index))
        .find(|slot| *slot >= middle)
        .or_else(|| layout.heading_slot(0))
        .expect("a heading");
    details.scroll_to_row(group_start, gtk::ListScrollFlags::NONE, None);
    wait_for_frames(&test.window, 3);
    // Then up by half a view, so the heading sits in the middle of the
    // screen between rows of two groups.
    let adjustment = test.window.folder_pane().details().vadjustment();
    adjustment.set_value((adjustment.value() - adjustment.page_size() / 2.0).max(0.0));
    wait_until(&format!("headings in the middle, by {by}"), || {
        !headings(test).is_empty()
    });
}

/// Groups by each of `choices` and turns the groups off again, three times
/// over, scrolled to the middle of a long list each time: the headings
/// come and go, the list is whole again and "none" is saved.
fn turn_groups_on_and_off(test: &TestWindow, choices: &[&str]) {
    // At least the folder's own items: 400 files and the subfolder.
    let listed = 401;
    for round in 0..3 {
        for by in choices {
            test.activate("group-by", Some(by));
            // Headings on screen in the middle of the list: what GTK 4.22
            // needs to abort when the groups are turned off.
            scroll_to_a_heading_in_the_middle(test, by);
            let details = test.window.folder_pane().details();
            assert!(details.heads_groups(), "round {round}: grouped by {by}");
            assert_eq!(test.action_state("group-by").as_deref(), Some(*by));

            test.activate("group-by", Some("none"));
            wait_for_frames(&test.window, 3);
            assert!(headings(test).is_empty(), "round {round}: {by} turned off");
            assert!(!details.heads_groups(), "round {round}: no headings");
            let shown = test.names().len();
            assert!(
                shown >= listed,
                "round {round}: the list is whole again ({shown} items)"
            );
            assert_eq!(test.action_state("group-by").as_deref(), Some("none"));
            let folder = test.window.current_uri().expect("a folder");
            wait_until("groups off to be saved", || {
                let saved = test.context.settings_data().preferences.view_for(&folder);
                saved.grouping() == GroupBy::None
            });
            scroll_to_the_middle(test);
        }
    }
}

/// Turning groups off in a long Details list scrolled to its middle no
/// longer aborts GTK (in `gtk_list_item_manager_ensure_items`), so the choice is saved and the groups go away. The
/// list used to keep its group headings while it went back to the
/// ungrouped tree.
///
/// parity: VIEW-022
#[gtk::test]
fn groups_turn_off_in_a_long_details_list() {
    let fixture = Fixture::empty();
    let test = long_folder_scrolled_to_the_middle(&fixture);

    turn_groups_on_and_off(&test, &["sort", "modified", "name", "size"]);
}

/// The same with a subfolder expanded in the tree before grouping.
///
/// parity: VIEW-022
#[gtk::test]
fn groups_turn_off_in_a_long_details_list_with_a_folder_expanded() {
    let fixture = Fixture::empty();
    let test = long_folder_scrolled_to_the_middle(&fixture);
    let model = test.window.folder_pane().model();
    model.set_expandable(true);
    let archive = model.tree().row(0).expect("Archive comes first");
    model.tree().set_expanded(&archive, true);
    wait_until("the subfolder to list", || test.names().len() > 401);
    scroll_to_the_middle(&test);

    turn_groups_on_and_off(&test, &["sort", "modified"]);
}

/// A long folder that opens already grouped, as Downloads opens grouped
/// by date, turns its groups off, and every other choice turns on and off
/// again after it.
///
/// parity: VIEW-022
#[gtk::test]
fn a_long_folder_opened_grouped_turns_its_groups_off() {
    let fixture = Fixture::empty();
    let test = long_folder_of(&fixture, 1500);
    test.activate("group-by", Some("modified"));
    scroll_to_a_heading_in_the_middle(&test, "modified");
    test.window.navigate(&fixture.uri_of("Archive")).expect("Archive");
    test.wait_for_listing("Archive");
    test.activate("back", None);
    test.wait_for_listing("the long folder again");
    assert_eq!(
        test.action_state("group-by").as_deref(),
        Some("modified"),
        "it opens grouped"
    );
    scroll_to_a_heading_in_the_middle(&test, "modified");

    test.activate("group-by", Some("none"));
    wait_for_frames(&test.window, 3);

    assert!(headings(&test).is_empty());
    assert_eq!(test.action_state("group-by").as_deref(), Some("none"));
    turn_groups_on_and_off(&test, &["sort", "size", "type"]);
}

/// The command bar's Sort button.
fn sort_button(test: &TestWindow) -> gtk::MenuButton {
    descendants::<gtk::MenuButton>(&test.window)
        .into_iter()
        .find(|button| {
            button
                .popover()
                .and_downcast::<crate::window::menu_popover::MenuPopover>()
                .is_some_and(|menu| menu.items_labels().contains(&"Group by".to_owned()))
        })
        .expect("the command bar has Sort")
}

/// Waits longer than a submenu takes to open or close on its timer,
/// letting the window draw.
fn wait_past_the_submenu_delay(test: &TestWindow) {
    wait_for(
        test,
        crate::window::menu_popover::SUBMENU_DELAY + Duration::from_millis(300),
    );
}

/// Waits `pause`, letting the window draw.
fn wait_for(test: &TestWindow, pause: Duration) {
    let waited = std::rc::Rc::new(std::cell::Cell::new(false));
    let done = std::rc::Rc::clone(&waited);
    glib::timeout_add_local_once(pause, move || done.set(true));
    wait_until("the time to pass", || waited.get());
    wait_for_frames(&test.window, 3);
}

/// The menus of the window that are on screen.
fn open_menus(test: &TestWindow) -> Vec<String> {
    descendants::<crate::window::menu_popover::MenuPopover>(&test.window)
        .into_iter()
        .filter(|menu| menu.is_visible() || menu.is_mapped())
        .map(|menu| menu.items_labels().join(", "))
        .collect()
}

/// Choosing Group by › Date modified in the command bar's Sort menu
/// closes the menu, and no menu opens again afterwards.
///
/// parity: VIEW-022
#[gtk::test]
fn choosing_in_the_group_by_submenu_of_the_sort_button_closes_every_menu() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let sort = sort_button(&test);
    let menu = sort
        .popover()
        .and_downcast::<crate::window::menu_popover::MenuPopover>()
        .expect("an app menu");
    sort.popup();
    wait_until("the Sort menu", || menu.is_visible());
    let group_by = menu.open_submenu_of("Group by");
    assert_eq!(open_menus(&test).len(), 2, "the menu and Group by");

    group_by.row("Date modified").emit_activate();

    assert_eq!(test.action_state("group-by").as_deref(), Some("modified"));
    wait_past_the_submenu_delay(&test);
    assert!(!menu.is_visible(), "the Sort menu closed");
    assert!(!sort.is_active(), "the Sort button is up");
    assert_eq!(open_menus(&test), Vec::<String>::new(), "no menu is open");
}

/// A press anywhere in the window but on a menu closes the Sort menu,
/// even inside Group by and even if it did not close itself, as on KDE
/// Plasma, where a press in the app's own window is the app's to handle.
/// A press on the menu closes nothing.
///
/// parity: VIEW-022
#[gtk::test]
fn a_press_in_the_window_closes_every_menu_and_a_press_on_a_menu_none() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let sort = sort_button(&test);
    let menu = sort
        .popover()
        .and_downcast::<crate::window::menu_popover::MenuPopover>()
        .expect("an app menu");
    sort.popup();
    wait_until("the Sort menu", || menu.is_visible());
    let group_by = menu.open_submenu_of("Group by");
    let window: &gtk::Widget = test.window.upcast_ref();

    let surface = gtk::prelude::NativeExt::surface(&menu);
    crate::window::menu_popover::close_menus_in(window, surface.as_ref(), None);
    assert!(menu.is_visible(), "a press on the menu");
    let surface = gtk::prelude::NativeExt::surface(&group_by);
    crate::window::menu_popover::close_menus_in(window, surface.as_ref(), None);
    assert!(
        menu.is_visible() && group_by.is_visible(),
        "a press on the submenu"
    );

    let window_surface = gtk::prelude::NativeExt::surface(&test.window);
    crate::window::menu_popover::close_menus_in(window, window_surface.as_ref(), None);
    assert!(!menu.is_visible(), "the Sort menu closed");
    assert!(!sort.is_active(), "the Sort button is up");
    wait_past_the_submenu_delay(&test);
    assert_eq!(open_menus(&test), Vec::<String>::new(), "no menu opens again");
}

/// Showing or hiding a column in a grouped list at its top keeps the
/// list at its top: the headings come off and go back on around the
/// change, with no change of the rows, and GTK kept the first row at the
/// top edge with its heading above it, out of sight.
///
/// parity: VIEW-022
#[gtk::test]
fn a_column_shown_in_a_grouped_list_keeps_its_first_heading() {
    let home = TestHome::new();
    for number in 0..40 {
        fs::write(
            home.home.join("Downloads").join(format!("file {number}.txt")),
            "x",
        )
        .expect("a file");
    }
    let test = TestWindow::open_with_standard_folders(&home.downloads(), home.locations(), |_| {});
    let details = test.window.folder_pane().details();
    let adjustment = details.vadjustment();
    wait_until("a list longer than the view", || {
        adjustment.upper() > adjustment.page_size() + 1.0
    });
    wait_for_frames(&test.window, 4);
    assert!(adjustment.value() < 0.5, "Downloads opens at its top");
    let before = details.chosen_columns();
    let mut more = before.clone();
    more.push(SortColumn::Created);
    for columns in [more, before] {
        details.show_chosen_columns(columns);
        // Laid out again later, as a compositor or a row measured again
        // makes GTK do.
        wait_for_frames(&test.window, 4);
        for list in descendants::<gtk::ListView>(details.column_view()) {
            list.queue_allocate();
        }
        wait_for_frames(&test.window, 4);
        assert!(adjustment.value() < 0.5, "at its top, not {}", adjustment.value());
        assert_eq!(headings(&test).first().map(String::as_str), Some("Today (42)"));
    }
}

/// How a test leaves Downloads and comes back to it.
#[derive(Debug, Clone, Copy)]
enum Return {
    /// Back to the folder before, then Forward.
    BackThenForward,
    /// Back to the folder before, then Downloads in the sidebar.
    BackThenSidebar,
}

/// Opens the home folder, then Downloads, then leaves Downloads and comes
/// back as `how` says, checking that Downloads shows its date groups each
/// time it is shown.
fn downloads_stays_grouped_across(test: &TestWindow, home: &TestHome, how: Return) {
    let downloads = home.downloads();
    test.window.navigate(&downloads).expect("Downloads");
    test.wait_for_listing("Downloads");
    assert_eq!(test.action_state("group-by").as_deref(), Some("modified"));
    assert_eq!(headings(test), ["Today (2)", "A long time ago (1)"]);

    test.activate("back", None);
    test.wait_for_listing("the home folder");
    assert_eq!(test.window.current_uri(), Some(file_uri(&home.home)));
    match how {
        Return::BackThenForward => test.activate("forward", None),
        Return::BackThenSidebar => {
            assert!(super::sidebar::row_named(test, "Downloads").activate());
        }
    }
    test.wait_for_listing("Downloads again");
    assert_eq!(test.window.current_uri(), Some(downloads), "{how:?}");
    assert_eq!(
        test.action_state("group-by").as_deref(),
        Some("modified"),
        "{how:?} keeps Downloads grouped"
    );
    assert_eq!(
        headings(test),
        ["Today (2)", "A long time ago (1)"],
        "{how:?} shows Downloads' groups"
    );
}

/// Back from Downloads and Forward to it again, or Back and Downloads in
/// the sidebar, leave it grouped by date, as Windows keeps a folder's
/// grouping until the user changes it: with each folder keeping its own
/// style, the default.
///
/// parity: VIEW-022, VIEW-020, NAV-008
#[gtk::test]
fn downloads_stays_grouped_after_back_and_forward_or_the_sidebar() {
    for how in [Return::BackThenForward, Return::BackThenSidebar] {
        let home = TestHome::new();
        let test = TestWindow::open_with_standard_folders(&file_uri(&home.home), home.locations(), |_| {});
        downloads_stays_grouped_across(&test, &home, how);
    }
}

/// The same with one style for every folder.
///
/// parity: VIEW-022, VIEW-020, NAV-008
#[gtk::test]
fn downloads_stays_grouped_after_back_and_forward_with_one_style() {
    for how in [Return::BackThenForward, Return::BackThenSidebar] {
        let home = TestHome::new();
        let test = TestWindow::open_with_standard_folders(&file_uri(&home.home), home.locations(), |_| {});
        test.share_one_view();
        downloads_stays_grouped_across(&test, &home, how);
    }
}

/// The same once the user grouped Downloads by date and sorted it
/// themselves, so it keeps a style of its own.
///
/// parity: VIEW-022, VIEW-020, NAV-008
#[gtk::test]
fn downloads_grouped_by_the_user_stays_grouped_after_back_and_forward() {
    for how in [Return::BackThenForward, Return::BackThenSidebar] {
        let home = TestHome::new();
        let downloads = home.downloads();
        let test = TestWindow::open_with_standard_folders(&downloads, home.locations(), |_| {});
        test.activate("group-by", Some("modified"));
        test.activate("sort", Some("modified"));
        test.activate("sort", Some("name"));
        wait_until("Downloads' own style", || {
            let preferences = test.context.settings_data().preferences;
            ox_core::settings::saved_style_for(&preferences.folder_views, &downloads).is_some()
        });
        test.window
            .navigate(&file_uri(&home.home))
            .expect("the home folder");
        test.wait_for_listing("the home folder");
        downloads_stays_grouped_across(&test, &home, how);
    }
}

/// Downloads beside the active pane of a split tab keeps its date groups:
/// when the split opens, when the other pane goes elsewhere or becomes
/// active, and when the tab is shown again after another tab. The pane
/// beside was shown in the style of every other folder, so Downloads
/// there lost its groups.
///
/// parity: VIEW-022, VIEW-059
#[gtk::test]
fn downloads_beside_the_active_pane_stays_grouped() {
    use gtk::subclass::prelude::*;

    use crate::window::session::PaneSide;

    for shared in [false, true] {
        let home = TestHome::new();
        let downloads = home.downloads();
        let test = TestWindow::open_with_standard_folders(&downloads, home.locations(), |_| {});
        if shared {
            test.share_one_view();
        }
        let grouping_on = |side: PaneSide| {
            test.window
                .pane_on(side)
                .model()
                .grouping()
                .map(|grouping| grouping.by)
        };
        test.activate("split-view", None);
        test.wait_for_listing("the second pane");
        assert_eq!(test.window.active_side(), PaneSide::End);
        assert_eq!(
            grouping_on(PaneSide::Start),
            Some(GroupBy::Modified),
            "Downloads beside the new pane, one style for all: {shared}"
        );

        test.window
            .navigate(&file_uri(&home.home))
            .expect("the home folder");
        test.wait_for_listing("the home folder");
        assert_eq!(grouping_on(PaneSide::End), None, "the home folder is not grouped");
        assert_eq!(
            grouping_on(PaneSide::Start),
            Some(GroupBy::Modified),
            "Downloads beside the home folder, one style for all: {shared}"
        );

        let split = test
            .window
            .imp()
            .session
            .borrow()
            .active_id()
            .expect("the split tab");
        test.window
            .add_tab(&file_uri(&home.home))
            .expect("a local folder");
        test.wait_for_listing("the new tab");
        test.window.switch_tab(split);
        assert_eq!(
            grouping_on(PaneSide::Start),
            Some(GroupBy::Modified),
            "Downloads beside, after another tab, one style for all: {shared}"
        );

        // Downloads becomes active, then the home folder again.
        test.window.activate_pane(PaneSide::Start);
        assert_eq!(test.action_state("group-by").as_deref(), Some("modified"));
        assert_eq!(headings(&test), ["Today (2)", "A long time ago (1)"]);
        test.window.activate_pane(PaneSide::End);
        assert_eq!(grouping_on(PaneSide::End), None, "the home folder is not grouped");
        assert_eq!(
            grouping_on(PaneSide::Start),
            Some(GroupBy::Modified),
            "Downloads beside the active home folder, one style for all: {shared}"
        );
    }
}

/// Another application saving into a grouped Downloads, as a Save As
/// does, leaves it grouped with the same file selected: a file written
/// under a temporary name and renamed into place, and one written in
/// several steps. The folder follows both by itself, without F5.
///
/// parity: VIEW-022
#[gtk::test]
fn downloads_stays_grouped_while_another_app_saves_into_it() {
    use std::io::Write;

    use crate::test_support::harness::wait_for;

    let home = TestHome::new();
    let folder = home.home.join("Downloads");
    for number in 0..30 {
        fs::write(folder.join(format!("scan {number:02}.png")), "x").expect("a file");
    }
    let test = TestWindow::open_with_standard_folders(&home.downloads(), home.locations(), |_| {});
    assert!(test.window.select_named("scan 10.png"));
    assert_eq!(headings(&test).first().map(String::as_str), Some("Today (32)"));

    let temporary = folder.join(".scan 30.png.tmp");
    fs::write(&temporary, "x").expect("a temporary file");
    wait_for(Duration::from_millis(300));
    fs::rename(&temporary, folder.join("scan 30.png")).expect("the file is renamed into place");
    let mut written = fs::File::create(folder.join("scan 31.pdf")).expect("a new file");
    for _ in 0..5 {
        written.write_all(&[0; 4096]).expect("the file grows");
        written.flush().expect("the file grows");
        wait_for(Duration::from_millis(150));
    }
    wait_until("both files", || {
        let names = test.names();
        names.contains(&"scan 30.png".to_owned()) && names.contains(&"scan 31.pdf".to_owned())
    });
    wait_for(Duration::from_millis(500));

    assert_eq!(test.action_state("group-by").as_deref(), Some("modified"));
    assert_eq!(headings(&test).first().map(String::as_str), Some("Today (34)"));
    assert!(!test.names().contains(&".scan 30.png.tmp".to_owned()));
    assert_eq!(
        test.selected_names(),
        ["scan 10.png"],
        "the selection stays on its file"
    );
}

/// A Details heading's chevron, title and line span the whole row, over
/// the other columns, as Windows 11 draws them whatever Name's width: the
/// title is never cut to the Name column, and it never widens Name.
///
/// parity: VIEW-022
#[gtk::test]
fn a_details_heading_spans_its_row_over_the_columns() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.activate("group-by", Some("type"));
    wait_until("the headings", || !headings(&test).is_empty());
    let details = test.window.folder_pane().details().clone();
    let column_view = details.column_view().clone();
    let name = details.column(SortColumn::Name).expect("a Name column");
    let boxes: Vec<gtk::Widget> = descendants::<gtk::Box>(&column_view)
        .into_iter()
        .filter(|heading| heading.has_css_class("group-header") && heading.is_mapped())
        .map(Cast::upcast)
        .collect();
    assert!(!boxes.is_empty(), "headings on screen");
    for heading in &boxes {
        let row = std::iter::successors(heading.parent(), WidgetExt::parent)
            .find(|widget| widget.css_name() == "row")
            .expect("the heading's row");
        let bounds = heading.compute_bounds(&row).expect("the heading is laid out");
        assert!(bounds.x().abs() < 0.5, "the heading starts at the row's edge");
        #[expect(clippy::cast_precision_loss, reason = "row widths are small")]
        let row_width = row.width() as f32;
        assert!(
            (bounds.width() - row_width).abs() < 0.5,
            "the heading spans the row: {} of {row_width}",
            bounds.width()
        );
    }
    // Name at its least width: each title still shows whole, laid out
    // across the row rather than in Name's cell.
    let titles: Vec<gtk::Label> = descendants::<gtk::Label>(&column_view)
        .into_iter()
        .filter(|label| label.has_css_class("group-title") && label.is_mapped())
        .collect();
    let widest = titles
        .iter()
        .map(|title| title.measure(gtk::Orientation::Horizontal, -1).1)
        .max()
        .expect("titles");
    name.set_fixed_width(1);
    wait_for_frames(&test.window, 4);
    let name_width = details
        .column_view()
        .first_child()
        .and_then(|header| header.first_child())
        .map_or(0, |title| title.width());
    for title in &titles {
        let (_, natural, _, _) = title.measure(gtk::Orientation::Horizontal, -1);
        assert!(
            title.width() >= natural,
            "{:?} shows whole ({} of {natural}) with Name {name_width} wide, widest title {widest}",
            title.text(),
            title.width()
        );
    }
}

/// A Group by chosen in one pane of a split tab stays, before the choice
/// is saved, when the other pane becomes active at once, when its own pane
/// becomes active again and when the other pane closes: the pane keeps
/// what it shows rather than the style saved before. That holds for the
/// pane the split opened from and for the new one, both with one style for
/// all folders and with each folder keeping its own.
///
/// parity: VIEW-022, VIEW-059
#[gtk::test]
fn a_group_by_not_saved_yet_stays_in_the_pane_just_left() {
    use crate::window::session::PaneSide;

    for shared in [false, true] {
        for chosen in [PaneSide::End, PaneSide::Start] {
            let case = format!("one style for all folders: {shared}, chosen in {chosen:?}");
            let home = TestHome::new();
            let test =
                TestWindow::open_with_standard_folders(&file_uri(&home.home), home.locations(), |_| {});
            if shared {
                test.share_one_view();
            }
            test.activate("split-view", None);
            test.wait_for_listing("the second pane");
            assert_eq!(test.window.active_side(), PaneSide::End);
            test.window.activate_pane(chosen);
            // Chosen and shown, and not saved yet: the settings still hold
            // the earlier style.
            test.window.show_group_by(GroupBy::Type);
            let grouping_on = |side: PaneSide| {
                test.window
                    .pane_on(side)
                    .model()
                    .grouping()
                    .map(|grouping| grouping.by)
            };

            test.window.activate_pane(chosen.other());
            assert_eq!(
                grouping_on(chosen),
                Some(GroupBy::Type),
                "the pane just left, {case}"
            );

            test.window.activate_pane(chosen);
            assert_eq!(grouping_on(chosen), Some(GroupBy::Type), "active again, {case}");
            assert_eq!(test.action_state("group-by").as_deref(), Some("type"), "{case}");

            // The other pane closes; the chosen one stays, in the left
            // folder pane.
            test.window.activate_pane(chosen.other());
            test.activate("split-view", None);
            assert_eq!(test.window.beside_uri(), None, "the split closed, {case}");
            assert_eq!(test.window.active_side(), PaneSide::Start, "{case}");
            assert_eq!(
                grouping_on(PaneSide::Start),
                Some(GroupBy::Type),
                "the pane that stays, {case}"
            );
            assert_eq!(test.action_state("group-by").as_deref(), Some("type"), "{case}");
        }
    }
}

/// The pane beside the active one, moved to another folder by an open
/// that resolves after the user went to the other pane, shows that
/// folder's style, not the one it showed before: Downloads there is
/// grouped by date although the folder it left was not.
///
/// parity: VIEW-022, VIEW-059
#[gtk::test]
fn the_pane_beside_moved_to_downloads_shows_its_groups() {
    use gtk::subclass::prelude::*;

    use crate::window::session::PaneSide;

    for shared in [false, true] {
        let home = TestHome::new();
        let test = TestWindow::open_with_standard_folders(&file_uri(&home.home), home.locations(), |_| {});
        if shared {
            test.share_one_view();
        }
        test.activate("split-view", None);
        test.wait_for_listing("the second pane");
        test.window.activate_pane(PaneSide::Start);
        let beside = test
            .window
            .imp()
            .session
            .borrow()
            .beside_active()
            .expect("the pane beside");

        test.window.navigate_background_tab(beside, &home.downloads());
        wait_until("Downloads listed beside", || {
            test.window.beside_uri() == Some(home.downloads())
                && test.window.pane_on(PaneSide::End).model().n_items() == 3
        });

        let grouping = test
            .window
            .pane_on(PaneSide::End)
            .model()
            .grouping()
            .map(|grouping| grouping.by);
        assert_eq!(
            grouping,
            Some(GroupBy::Modified),
            "one style for all folders: {shared}"
        );
    }
}
