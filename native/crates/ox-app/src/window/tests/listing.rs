// SPDX-License-Identifier: AGPL-3.0-only
//! Listing folders: order, filters, reloads that keep the view, the folder
//! watch and failures.

use std::cell::Cell;
use std::fs;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::subclass::prelude::*;

use crate::locations::Page;
use crate::test_support::harness::{
    descendants, settle, wait_for, wait_for_frames, wait_until, Fixture, TestWindow, STANDARD_NAMES,
    WAIT_LIMIT,
};
use crate::window::folder_pane::{FolderView, PanePage};
use crate::window::listing_state::ListingState;
use crate::window::session::{Direction, TabPlacement};
use crate::window::slow_delay::APPEARANCE_DELAY;

/// A folder long enough to scroll in a 810-pixel window.
const LONG_FOLDER: usize = 300;

/// True when a scroll position moved less than one row, as GTK keeps the
/// view anchored to an item rather than to a pixel offset.
fn keeps_position(position: f64, before: f64) -> bool {
    const ROW_HEIGHT: f64 = 40.0;
    (position - before).abs() < ROW_HEIGHT
}

/// Selects and focuses the last item, scrolls it into view and returns the
/// scroll position once it settles.
fn scroll_to_the_end(test: &TestWindow) -> f64 {
    let pane = test.window.folder_pane();
    let last = pane.model().n_items() - 1;
    pane.model().select_only(last);
    pane.focus_view();
    pane.reveal(last);
    wait_until("the view to scroll", || pane.scroll_position() > 0.0);
    wait_for(Duration::from_millis(100));
    pane.scroll_position()
}

/// What the folder pane showed while a reload ran.
#[derive(Debug)]
struct ReloadObservation {
    /// The empty (or loading) page replaced the rows at some point.
    showed_empty_page: bool,
    /// The fewest items the view held.
    fewest_items: u32,
}

/// Runs the main loop until the active tab is listed, watching the pane.
fn observe_reload(test: &TestWindow) -> ReloadObservation {
    let pane = test.window.folder_pane();
    let fewest_items = Rc::new(Cell::new(pane.model().n_items()));
    let fewest = Rc::clone(&fewest_items);
    let handler = pane
        .model()
        .sorted()
        .connect_items_changed(move |model, _, _, _| {
            fewest.set(fewest.get().min(model.n_items()));
        });
    let mut showed_empty_page = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while test.window.is_loading() {
        assert!(Instant::now() < deadline, "the reload did not finish");
        settle();
        showed_empty_page |= pane.page() == Some(PanePage::Empty);
    }
    pane.model().sorted().disconnect(handler);
    ReloadObservation {
        showed_empty_page,
        fewest_items: fewest_items.get(),
    }
}

/// parity: VIEW-015
#[gtk::test]
fn folders_come_first_then_names_in_natural_order() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    assert_eq!(test.window.load_error(), None);
    assert_eq!(
        test.names(),
        STANDARD_NAMES,
        "the hidden .private file stays hidden"
    );
}

/// Rows show while the folder is still being listed, and a selection made
/// among them is kept when the listing ends.
///
/// parity: PERF-002
#[gtk::test]
fn a_selection_made_while_listing_survives_the_end_of_the_listing() {
    let fixture = Fixture::standard();
    let test = TestWindow::without_tabs();
    let selected_while_listing = Rc::new(Cell::new(false));
    let selected = Rc::clone(&selected_while_listing);
    let window = test.window.downgrade();
    let model = test.window.folder_model().sorted().clone();
    model.connect_items_changed(move |_, _, _, _| {
        let Some(window) = window.upgrade() else { return };
        let listing = window.is_loading() && window.folder_model().n_items() > 1;
        if listing && !selected.get() {
            selected.set(true);
            window.folder_model().select_only(1);
        }
    });
    test.show(&fixture.uri());
    assert!(
        selected_while_listing.get(),
        "the selection was made before the listing ended"
    );
    assert_eq!(test.selected_names(), ["Notes 2.txt"]);
}

/// parity: NAV-013, NAV-014, SEL-015
#[gtk::test]
fn refresh_keeps_the_rows_scroll_position_focus_and_selection() {
    let fixture = Fixture::with_files(LONG_FOLDER);
    let test = TestWindow::open(&fixture.uri());
    let scrolled = scroll_to_the_end(&test);
    let selected = test.selected_names();
    let focused_item = test.window.folder_model().selected_items()[0].clone();
    test.window.refresh();
    let reload = observe_reload(&test);
    let pane = test.window.folder_pane();
    assert!(
        !reload.showed_empty_page,
        "the rows stay on screen while reloading"
    );
    assert_eq!(
        reload.fewest_items,
        u32::try_from(LONG_FOLDER).expect("small count")
    );
    assert!(
        keeps_position(pane.scroll_position(), scrolled),
        "the view keeps its scroll position"
    );
    assert_eq!(test.selected_names(), selected);
    let item_after = test.window.folder_model().selected_items()[0].clone();
    assert_eq!(item_after, focused_item, "unchanged rows keep their item objects");
    assert!(pane.view_has_focus(), "keyboard focus stays in the folder view");
}

/// parity: NAV-014
#[gtk::test]
fn a_reload_keeps_the_selected_items_that_still_exist() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let selected = [fixture.uri_of("Notes 2.txt"), fixture.uri_of("Résumé.txt")];
    test.window.folder_model().select_uris(&selected);
    fs::remove_file(fixture.path("Notes 2.txt")).expect("fixture file");

    test.window.refresh();
    test.wait_for_listing("the reload");

    assert_eq!(test.selected_names(), ["Résumé.txt"]);
}

/// parity: VIEW-055
#[gtk::test]
fn a_change_on_disk_is_listed_and_keeps_the_scroll_position() {
    let fixture = Fixture::with_files(LONG_FOLDER);
    let test = TestWindow::open(&fixture.uri());
    let scrolled = scroll_to_the_end(&test);
    fixture.write("new download.txt");
    wait_until("the folder watch to list the new file", || {
        test.names().contains(&"new download.txt".to_owned())
    });
    let pane = test.window.folder_pane();
    assert!(
        keeps_position(pane.scroll_position(), scrolled),
        "the view keeps its scroll position"
    );
    assert_eq!(test.selected_names(), ["file 0299.txt"]);
}

/// Navigating starts a folder at the top without a selection; Back and
/// Forward return to where the view was, as in Dolphin.
///
/// parity: NAV-015, NAV-008, SEL-015
#[gtk::test]
fn navigating_starts_at_the_top_and_back_returns_to_where_the_view_was() {
    let fixture = Fixture::with_files(LONG_FOLDER);
    let other = Fixture::with_files(LONG_FOLDER);
    let test = TestWindow::open(&fixture.uri());
    let scrolled = scroll_to_the_end(&test);
    let pane = test.window.folder_pane();
    test.window.navigate(&other.uri()).expect("valid folder");
    test.wait_for_listing("another long folder");
    assert!(pane.scroll_position() < 1.0);
    assert!(test.selected_names().is_empty());

    test.window.go_history(Direction::Backward);
    test.wait_for_listing("the first folder again");

    wait_until("the scroll position of the first visit", || {
        keeps_position(pane.scroll_position(), scrolled)
    });
    assert_eq!(test.selected_names(), ["file 0299.txt"]);
}

#[gtk::test]
fn the_folder_watch_survives_a_reload() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let watch_id = |test: &TestWindow| {
        let session = test.window.imp().session.borrow();
        let tab = session.active().expect("one tab");
        tab.watch.as_ref().map(crate::folder_view::watch::Watch::id)
    };
    let before = watch_id(&test);
    assert!(before.is_some(), "the folder is watched");
    test.window.refresh();
    assert!(test.window.is_loading(), "the reload is still running");
    assert_eq!(watch_id(&test), before, "a reload keeps the same watch");
    test.wait_for_listing("the reload");
    assert_eq!(watch_id(&test), before);
}

/// parity: VIEW-055
#[gtk::test]
fn a_change_seen_while_listing_lists_the_folder_once_more() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let id = test.active_tab().expect("one tab");
    test.window.refresh();
    fixture.write("late change.txt");
    test.window.folder_changed(id);
    let pending = test
        .window
        .imp()
        .session
        .borrow()
        .tab(id)
        .is_some_and(|tab| tab.listing_state.has_pending_reload());
    assert!(pending, "a change during a listing waits for it to finish");
    wait_until("the second listing", || {
        test.names().contains(&"late change.txt".to_owned()) && !test.window.is_loading()
    });
}

/// parity: NAV-016
#[gtk::test]
fn a_superseded_listing_cannot_fill_the_tab() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.window
        .navigate(&fixture.uri_of("Documents"))
        .expect("valid folder");
    test.window.navigate(&fixture.uri()).expect("valid folder");
    test.wait_for_listing("the latest navigation");
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));
    assert_eq!(test.names(), STANDARD_NAMES);
}

/// parity: NAV-039
#[gtk::test]
fn a_folder_removed_while_shown_gives_way_to_the_nearest_existing_folder() {
    let fixture = Fixture::standard();
    fs::create_dir_all(fixture.path("Documents/Letters/2026")).expect("fixture subfolders");
    let test = TestWindow::open(&fixture.uri_of("Documents/Letters/2026"));

    fs::remove_dir_all(fixture.path("Documents/Letters")).expect("the fixture folder is removable");
    test.activate("refresh", None);

    wait_until("the nearest existing folder", || {
        test.window.current_uri() == Some(fixture.uri_of("Documents")) && !test.window.is_loading()
    });
    let removed = fixture.path("Documents/Letters/2026").display().to_string();
    let warning = format!("Current location changed, {removed} is no longer accessible.");
    assert_eq!(test.window.shown_message().as_str(), warning);
    assert_eq!(test.window.load_error(), None);
}

/// parity: NAV-035, VIEW-047
#[gtk::test]
fn a_missing_folder_says_it_is_unavailable_and_offers_try_again() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    assert!(test.window.navigate("https://example.invalid").is_err());
    assert_eq!(
        test.window.current_uri(),
        Some(fixture.uri()),
        "a refused address changes nothing"
    );
    let missing = fixture.path("Missing folder");
    test.window
        .navigate(missing.to_str().expect("fixture paths are UTF-8"))
        .expect("a missing folder is still a valid address");
    test.wait_for_listing("the failed listing");
    assert!(test.window.load_error().is_some());
    let pane = test.window.folder_pane();
    assert_eq!(pane.page(), Some(PanePage::Empty));
    assert_eq!(pane.empty_page().title(), "This location is unavailable");
    assert!(
        pane.empty_page().offers_try_again(),
        "a visible Try again button runs win.refresh"
    );
    fs::create_dir(&missing).expect("the folder appears");
    test.activate("refresh", None);
    test.wait_for_listing("the retried listing");
    assert_eq!(test.window.load_error(), None);
    assert_eq!(
        pane.page(),
        Some(PanePage::Listing),
        "an empty folder keeps its list"
    );
    assert!(pane.shows_empty_note());
}

/// Whether the app's settings hold `shown` for hidden files, which every
/// window takes up after each save.
fn holds_hidden(test: &TestWindow, shown: bool) -> bool {
    test.context.settings_data().preferences.show_hidden == shown
}

/// parity: SRCH-003, VIEW-023
#[gtk::test]
fn the_filter_and_hidden_files_change_what_is_listed_until_the_folder_changes() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.activate("hidden", None);
    assert!(test.names().contains(&".private".to_owned()));
    // Every finished save has the windows take up the saved preferences,
    // so the first toggle's save, finishing after the second toggle, would
    // show hidden files again for a moment. Once each choice is held, no
    // earlier save is left to finish.
    wait_until("hidden files to be held", || holds_hidden(&test, true));
    test.activate("hidden", None);
    wait_until("hidden files to be held off", || holds_hidden(&test, false));
    let search = test.window.search_box().entry();
    search.set_text("notes 10");
    wait_until("the name filter", || test.names() == ["Notes 10.txt"]);
    test.window
        .navigate(&fixture.uri_of("Documents"))
        .expect("valid folder");
    test.wait_for_listing("the empty subfolder");
    assert!(test.names().is_empty());
    test.window.go_history(Direction::Backward);
    test.wait_for_listing("history back");
    assert_eq!(test.names(), STANDARD_NAMES);
    assert_eq!(
        search.text().as_str(),
        "",
        "moving to another folder clears the filter"
    );
}

/// The rows the details view has built for its items.
fn built_rows(test: &TestWindow) -> usize {
    let view = test.window.folder_pane().details().column_view().clone();
    let widgets = descendants::<gtk::Widget>(&view);
    widgets.iter().filter(|widget| widget.css_name() == "row").count()
}

/// Most rows the details view may build for any folder: GTK keeps about
/// 200 recycled rows around the visible part of a list.
const MOST_BUILT_ROWS: usize = 300;

/// A folder of 10,001 files builds rows only around what is on screen, at
/// the top and after scrolling to the end, as the web list kept a bounded
/// number of DOM rows.
///
/// parity: PERF-001
#[gtk::test]
fn a_huge_folder_builds_rows_only_for_the_visible_part() {
    let fixture = Fixture::with_files(10_001);
    let test = TestWindow::open(&fixture.uri());
    assert_eq!(test.window.folder_model().n_items(), 10_001);
    wait_for_frames(&test.window, 2);
    let at_top = built_rows(&test);
    scroll_to_the_end(&test);
    wait_for_frames(&test.window, 2);
    let at_end = built_rows(&test);
    assert!(
        at_top > 0 && at_top < MOST_BUILT_ROWS,
        "{at_top} rows built at the top"
    );
    assert!(at_end < MOST_BUILT_ROWS, "{at_end} rows built at the end");
}

#[gtk::test]
fn only_the_visible_view_holds_the_model() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let pane = test.window.folder_pane();
    assert!(pane.details().column_view().model().is_some());
    assert!(
        pane.icon_view().grid().model().is_none(),
        "the hidden icon view builds no tiles"
    );
    test.activate("view", Some("large"));
    assert_eq!(
        pane.view(),
        FolderView::Icons(crate::folder_view::grid::IconSize::LARGE)
    );
    assert!(
        pane.details().column_view().model().is_none(),
        "the hidden details view builds no rows"
    );
    assert!(pane.icon_view().grid().model().is_some());
    assert!(
        pane.icon_view().grid().max_columns() < 64,
        "the tile budget follows the width"
    );
    test.activate("view", Some("details"));
    assert!(pane.details().column_view().model().is_some());
    assert!(
        pane.icon_view().grid().model().is_none(),
        "switching back detaches the icon view"
    );
}

/// Checks, until the active tab's listing ends, that the pane never says
/// "Loading": a listing keeps the page `listing_page`, and "Working on
/// it..." and the status bar's "Loading…" wait for a slow listing.
fn assert_no_loading_state(test: &TestWindow, what: &str, listing_page: PanePage) {
    let pane = test.window.folder_pane();
    let started = Instant::now();
    loop {
        settle();
        let fast = started.elapsed() < APPEARANCE_DELAY;
        let (count, _) = test.window.status_bar().texts();
        if fast {
            assert!(
                !count.contains("Loading"),
                "the status bar said {count:?} for {what}"
            );
            assert_ne!(
                pane.shown_note_text().as_deref(),
                Some("Working on it..."),
                "a fast listing said it was working"
            );
        }
        if !test.window.is_loading() {
            return;
        }
        assert_eq!(pane.page(), Some(listing_page), "{what} swapped the page");
        assert!(started.elapsed() < WAIT_LIMIT, "timed out listing {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Moving between folders and landing pages never says "Loading": a fast
/// listing keeps the blank list with no page swap, no "Working on it..."
/// and no "Loading…" in the status bar, and listing an empty folder again
/// keeps its note (see `slow_delay.rs`), as Windows Explorer and Dolphin
/// do.
///
/// parity: VIEW-047
#[gtk::test]
fn switching_pages_never_flashes_a_loading_state() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let pane = test.window.folder_pane();
    let empty = Fixture::empty();
    let stops = [
        Page::ThisPc.uri().to_owned(),
        fixture.uri(),
        Page::Network.uri().to_owned(),
        empty.uri(),
        Page::Settings.uri().to_owned(),
        fixture.uri(),
    ];
    for stop in stops {
        test.window
            .navigate(&stop)
            .expect("every stop is a valid address");
        assert_no_loading_state(&test, &stop, PanePage::Listing);
    }
    test.window.navigate(&empty.uri()).expect("a folder");
    test.wait_for_listing("the empty folder");
    assert_eq!(
        pane.page(),
        Some(PanePage::Listing),
        "an empty folder keeps its list"
    );
    assert!(pane.shows_empty_note());
    test.window.refresh();
    assert!(test.window.is_loading(), "F5 lists the folder again");
    assert!(pane.shows_empty_note(), "the note stays while it is listed again");
    assert_no_loading_state(&test, "F5 in the empty folder", PanePage::Listing);
    assert_eq!(pane.page(), Some(PanePage::Listing));
    assert!(pane.shows_empty_note());
}

/// A tab whose reload is still running shows its own rows when it comes
/// back to the front, not the empty page of the tab shown meanwhile.
///
/// parity: VIEW-047
#[gtk::test]
fn a_reloading_tab_shows_its_rows_after_an_empty_tab() {
    let fixture = Fixture::standard();
    let empty = Fixture::empty();
    let test = TestWindow::open(&fixture.uri());
    let pane = test.window.folder_pane();
    let rows_tab = test.active_tab().expect("one tab");
    test.window
        .open_tab(&empty.uri(), TabPlacement::Background)
        .expect("a tab on the empty folder");
    let empty_tab = {
        let session = test.window.imp().session.borrow();
        session.tabs().last().expect("two tabs").id
    };
    // A reload that never ends, as on a slow share after F5.
    set_active_listing(
        &test,
        ListingState::Listing {
            listed_before: true,
            reload_pending: false,
        },
    );
    test.window
        .imp()
        .session
        .borrow_mut()
        .active_mut()
        .expect("a tab")
        .reloading = true;

    test.activate_tab(empty_tab);
    test.wait_for_listing("the empty folder");
    let empty_note = pane.shows_empty_note();
    test.activate_tab(rows_tab);

    assert!(empty_note, "the empty tab says it is empty");
    assert_eq!(pane.page(), Some(PanePage::Listing));
    assert!(!pane.shows_empty_note(), "the tab with rows does not");
    assert_eq!(test.names(), STANDARD_NAMES);
}

/// A listing that runs past the delay says "Loading…" in the status bar
/// until it ends; the address bar shows its progress all along, and
/// nothing runs over the items (VIEW-068).
///
/// parity: VIEW-047, VIEW-050
#[gtk::test]
fn a_slow_listing_says_loading() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    // A listing that never ends: the tab stays in its listing state.
    set_active_listing(
        &test,
        ListingState::Listing {
            listed_before: true,
            reload_pending: false,
        },
    );
    test.window.update_content();
    let started = Instant::now();
    assert!(test.window.address_bar().has_css_class("loading"));
    wait_until("Loading…", || {
        test.window.status_bar().texts().0.ends_with(" · Loading…")
    });
    assert!(
        started.elapsed() >= APPEARANCE_DELAY,
        "Loading… waited for the delay"
    );

    set_active_listing(&test, ListingState::Listed);
    test.window.update_content();
    assert!(!test.window.address_bar().has_css_class("loading"));
    let (count, _) = test.window.status_bar().texts();
    assert!(!count.contains("Loading"), "the status bar said {count:?}");
}

/// Puts the active tab of `test` in `state`.
fn set_active_listing(test: &TestWindow, state: ListingState) {
    let mut session = test.window.imp().session.borrow_mut();
    session.active_mut().expect("an active tab").listing_state = state;
}

/// A folder on this computer that may not be read keeps the tab where it
/// was, as Windows 11 does: "Location is not available" says "<path> is
/// not accessible. Access is denied.", the system's error stays under
/// Details, and the folder is not in the history. Tests run as a normal
/// user: root reads the folder anyway.
///
/// parity: VIEW-047
#[gtk::test]
fn a_folder_that_may_not_be_read_keeps_the_tab_where_it_was() {
    use std::os::unix::fs::PermissionsExt;

    /// Gives the folder its permissions back, also when the test fails, so
    /// the fixture can be removed.
    struct Unlock(std::path::PathBuf);
    impl Drop for Unlock {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let fixture = Fixture::standard();
    fs::create_dir(fixture.path("Private")).expect("a folder");
    let _unlock = Unlock(fixture.path("Private"));
    fs::set_permissions(fixture.path("Private"), fs::Permissions::from_mode(0o000)).expect("mode");
    if fs::read_dir(fixture.path("Private")).is_ok() {
        return; // Running as root, which reads anything.
    }
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the fixture");

    test.window
        .navigate(&fixture.uri_of("Private"))
        .expect("a folder");

    let dialog = super::file_ops_support::open_dialog(&test);
    assert_eq!(dialog.title_text(), "Location is not available");
    assert!(
        dialog
            .message_text()
            .ends_with("Private is not accessible.\n\nAccess is denied."),
        "{}",
        dialog.message_text()
    );
    assert!(
        descendants::<gtk::Expander>(&dialog).len() == 1,
        "the system's error under Details"
    );
    dialog.press("OK");
    super::file_ops_support::wait_for_no_dialog(&test);
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));
    wait_until("the folder's items", || {
        test.names().iter().any(|name| name == "Notes 2.txt")
    });
    let session = test.window.imp().session.borrow();
    let tab = session.active().expect("a tab");
    assert!(!tab.history.can_go_forward(), "the folder is not in the history");
    assert!(tab.error.is_none(), "no unavailable page");
}

#[gtk::test]
fn a_large_listing_yields_before_all_rows_are_published() {
    use crate::test_support::harness::wait_until;
    use gtk::glib;

    const FILE_COUNT: u32 = 6_000;
    let small = Fixture::standard();
    let large = Fixture::empty();
    let image = gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 16, 12)
        .expect("a synthetic image");
    image.fill(0x4070_baff);
    let png = image.save_to_bufferv("png", &[]).expect("a synthetic PNG");
    for number in 0..FILE_COUNT {
        fs::write(large.path(&format!("sample {number:04}.png")), &png).expect("a temporary image");
    }
    let test = TestWindow::open(&small.uri());
    test.activate("view", Some("large"));
    let large_tab = test.active_tab().expect("the first tab");
    test.window
        .open_tab(&small.uri(), TabPlacement::Background)
        .expect("a second tab");
    let other_tab = test
        .window
        .imp()
        .session
        .borrow()
        .tabs()
        .last()
        .expect("two tabs")
        .id;
    test.window.navigate(&large.uri()).expect("the large folder");
    let store = test
        .window
        .imp()
        .session
        .borrow()
        .active()
        .expect("the first tab")
        .store
        .clone();
    let largest = Rc::new(Cell::new(0));
    let switched_at = Rc::new(Cell::new(None));
    let scheduled = Cell::new(false);
    let largest_seen = largest.clone();
    let switched = switched_at.clone();
    let window = test.window.downgrade();
    let handler = store.connect_items_changed(move |store, _, _, added| {
        largest_seen.set(largest_seen.get().max(added));
        if added > 64 && !scheduled.replace(true) {
            let window = window.clone();
            let store = store.downgrade();
            let switched = switched.clone();
            glib::timeout_add_local_once(Duration::ZERO, move || {
                let window = window.upgrade().expect("the test window");
                let store = store.upgrade().expect("the large tab's model");
                window.switch_tab(other_tab);
                switched.set(Some(store.n_items()));
            });
        }
    });
    let started = Instant::now();
    wait_until("the tab switch and every file", || {
        switched_at.get().is_some() && store.n_items() == FILE_COUNT
    });
    store.disconnect(handler);
    assert_eq!(test.active_tab(), Some(other_tab));
    let count_at_switch = switched_at.get().expect("switched during loading");
    assert!(
        count_at_switch < FILE_COUNT,
        "the switch ran before the final row"
    );
    assert!(largest.get() <= 512, "largest update had {} rows", largest.get());
    test.activate_tab(large_tab);
    test.wait_for_listing("the completed large listing");
    assert_eq!(test.window.folder_model().n_items(), FILE_COUNT);
    eprintln!(
        "large folder: tab switched after {count_at_switch}/{FILE_COUNT} rows, listing and switch took {:?}",
        started.elapsed()
    );
}
