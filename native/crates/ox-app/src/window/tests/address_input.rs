// SPDX-License-Identifier: AGPL-3.0-only
//! Using the address bar: the crumbs' clicks, keys and wheel, editing
//! the address and submitting it, against `renderNavigation`,
//! `editAddress`, `finishAddress` and `submitAddress` in
//! `v2.0.0:desktop/ui/app.js`.
//!
//! GTK has no public way to synthesise input events, so these tests emit
//! the signals of the controllers a real click, key or wheel reaches.

use gtk::glib::translate::IntoGlib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib};

use super::archives::{archive_browser, fixture_with_zip, opening_zips_in_the_window};
use super::support::middle_click_at;
use crate::locations::Page;
use crate::test_support::harness::{application, descendants, wait_for, wait_until, Fixture, TestWindow};
use crate::window::address_bar::AddressMode;
use crate::window::menu_popover::MenuPopover;

/// The controllers of type `T` that `widget` has.
fn controllers<T: IsA<gtk::EventController> + IsA<glib::Object>>(widget: &impl IsA<gtk::Widget>) -> Vec<T> {
    widget
        .observe_controllers()
        .iter::<glib::Object>()
        .filter_map(Result::ok)
        .filter_map(|controller| controller.downcast::<T>().ok())
        .collect()
}

/// The click gesture of `widget` for mouse button `button`.
pub(super) fn click_gesture(widget: &impl IsA<gtk::Widget>, button: u32) -> gtk::GestureClick {
    controllers::<gtk::GestureClick>(widget)
        .into_iter()
        .find(|gesture| gesture.button() == button)
        .unwrap_or_else(|| panic!("the widget listens to button {button}"))
}

/// Emits `key-pressed` with `key` on the first key controller of `widget`;
/// whether a handler took the key.
pub(super) fn press_key(widget: &impl IsA<gtk::Widget>, key: gdk::Key) -> bool {
    let keys = controllers::<gtk::EventControllerKey>(widget);
    let controller = keys.first().expect("the widget has a key controller");
    let no_keycode = 0_u32;
    controller.emit_by_name::<bool>(
        "key-pressed",
        &[&key.into_glib(), &no_keycode, &gdk::ModifierType::empty()],
    )
}

/// The box that holds the crumb buttons.
fn crumb_box(test: &TestWindow) -> gtk::Widget {
    let crumbs = test.window.address_bar().crumb_buttons();
    let first = crumbs.first().expect("a location has crumbs");
    first.parent().expect("crumbs sit in their box")
}

/// A crumb's location.
fn crumb_target(crumb: &gtk::Button) -> String {
    let target = crumb
        .action_target_value()
        .and_then(|target| target.get::<String>());
    target.expect("every crumb opens a location")
}

/// Shows `uri` in the active tab's frame without listing it, as a tab on
/// a share the test cannot reach would show it.
fn show_unlisted(test: &TestWindow, uri: &str) {
    {
        let mut session = test.window.imp().session.borrow_mut();
        let tab = session.active_mut().expect("one tab");
        tab.history.push(uri);
    }
    test.window.render_navigation();
}

/// parity: NAV-017
#[gtk::test]
fn an_smb_path_has_server_share_and_folder_crumbs_with_the_uri_encoded() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());

    show_unlisted(&test, "smb://nas:1445/Team%20files/Q3%20%231");

    let crumbs = test.window.address_bar().crumb_buttons();
    let labels: Vec<String> = crumbs
        .iter()
        .filter_map(|crumb| crumb.label().map(Into::into))
        .collect();
    assert_eq!(labels[1..], ["Team files", "Q3 #1"]);
    assert!(crumb_target(&crumbs[0]).starts_with("smb://nas:1445/"));
    assert_eq!(crumb_target(&crumbs[2]), "smb://nas:1445/Team%20files/Q3%20%231");
    let dividers: Vec<gtk::Label> = descendants::<gtk::Label>(&crumb_box(&test))
        .into_iter()
        .filter(|label| label.has_css_class("crumb-divider"))
        .collect();
    assert_eq!(dividers.len(), 2, "server › share › folder");
    assert!(
        dividers.iter().all(|label| label.text().is_empty()),
        "dividers are drawn as Explorer's chevrons, not as the path's '\\'"
    );
}

/// parity: NAV-018
#[gtk::test]
fn activating_a_focused_crumb_opens_it_not_the_selected_file() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri_of("Documents"));
    let crumbs = test.window.address_bar().crumb_buttons();
    let parent = crumbs[crumbs.len() - 2].clone();
    test.window.navigate(&fixture.uri()).expect("valid folder");
    test.wait_for_listing("the folder");
    test.window
        .folder_model()
        .select_only(test.position_of("Notes 2.txt"));

    parent.grab_focus();
    parent.activate();
    test.wait_for_listing("the crumb's folder");

    assert_eq!(test.window.current_uri(), Some(crumb_target(&parent)));
    assert!(test.context.recorded_launches().is_empty(), "no file opens");
    assert_eq!(test.window.address_bar().mode(), AddressMode::Crumbs);
}

/// parity: NAV-018
#[gtk::test]
fn a_middle_clicked_crumb_opens_in_a_background_tab() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri_of("Documents"));
    let crumbs = test.window.address_bar().crumb_buttons();
    let parent = &crumbs[crumbs.len() - 2];

    middle_click_at(parent, (1.0, 1.0));

    assert_eq!(test.window.tab_count(), 2);
    assert_eq!(test.window.current_uri(), Some(fixture.uri_of("Documents")));
}

/// parity: OPEN-021
#[gtk::test]
fn the_address_terminal_targets_the_shown_folder_only_on_folder_pages() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(ox_core::location::PC_URI);
    let terminal = descendants::<gtk::Button>(test.window.address_bar())
        .into_iter()
        .find(|button| button.has_css_class("address-terminal"))
        .expect("the terminal button");
    assert_eq!(terminal.action_name().as_deref(), Some("win.open-terminal"));
    assert!(gtk::test_accessible_has_property(
        &terminal,
        gtk::AccessibleProperty::Label
    ));
    assert!(!terminal.is_sensitive());

    test.activate("go-to", Some(&fixture.uri()));
    wait_until("the terminal is available in a folder", || {
        terminal.is_sensitive()
    });
}

/// parity: NAV-026
#[gtk::test]
fn ctrl_l_alt_d_and_blank_space_edit_the_whole_address() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    let keys = application().accels_for_action("win.location");
    assert_eq!(keys, ["<Control>l", "<Alt>d"]);
    let path = fixture.root().display().to_string();
    let tooltip = format!("{path} · Click blank space or press Ctrl+L to edit");
    assert_eq!(address.tooltip_text().as_deref(), Some(tooltip.as_str()));
    // The bar's own click, which the icon and blank space reach; the
    // buttons claim theirs.
    click_gesture(address, gdk::BUTTON_PRIMARY).emit_by_name::<()>("released", &[&1_i32, &1.0_f64, &1.0_f64]);

    assert_eq!(address.mode(), AddressMode::Entry);
    let entry = address.entry();
    assert_eq!(entry.text().as_str(), path);
    let length = i32::try_from(path.chars().count()).expect("a short path");
    assert_eq!(entry.selection_bounds(), Some((0, length)), "fully selected");
}

/// parity: NAV-026
#[gtk::test]
fn the_settings_tab_has_no_address_to_edit() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.activate("settings", None);
    wait_until("the Settings tab", || {
        test.window.current_uri().as_deref() == Some(Page::Settings.uri())
    });

    test.activate("location", None);

    assert_eq!(test.window.address_bar().mode(), AddressMode::Crumbs);
}

/// parity: NAV-028
#[gtk::test]
fn a_second_ctrl_l_returns_to_the_crumbs_unless_something_was_typed() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    test.activate("location", None);

    test.activate("location", None);

    assert_eq!(address.mode(), AddressMode::Crumbs);
    test.activate("location", None);
    address.entry().set_text("/tm");
    test.activate("location", None);
    assert_eq!(
        address.mode(),
        AddressMode::Entry,
        "after typing, editing goes on"
    );
}

/// parity: NAV-043
#[gtk::test]
fn f4_lists_the_typed_addresses_most_recent_first_and_a_row_goes_there() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    assert_eq!(application().accels_for_action("win.address-history"), ["F4"]);
    for (folder, uri) in [("Documents", fixture.uri_of("Documents")), ("", fixture.uri())] {
        test.activate("location", None);
        address.submit_text(&fixture.path(folder).display().to_string());
        // The typed folder is looked up in the background before it opens.
        wait_until("the typed folder", || {
            test.window.current_uri() == Some(uri.clone())
        });
        test.wait_for_listing(folder);
    }

    test.activate("address-history", None);
    let typed = address.entry().text();

    assert_eq!(address.mode(), AddressMode::Entry);
    assert!(address.suggestions_shown());
    let documents = fixture.path("Documents").display().to_string();
    let root = fixture.path("").display().to_string();
    assert_eq!(address.suggestion_rows(), [root.clone(), documents.clone()]);
    let list_keys = controllers::<gtk::EventControllerKey>(&address.entry())
        .into_iter()
        .find(|keys| keys.propagation_phase() == gtk::PropagationPhase::Capture)
        .expect("the list's keys");
    for _ in 0..2 {
        let no_keycode = 0_u32;
        let down = gdk::Key::Down.into_glib();
        list_keys.emit_by_name::<bool>("key-pressed", &[&down, &no_keycode, &gdk::ModifierType::empty()]);
    }
    assert_eq!(
        address.entry().text(),
        documents,
        "Down puts the row into the address"
    );
    let press = |key: gdk::Key| {
        let no_keycode = 0_u32;
        list_keys.emit_by_name::<bool>(
            "key-pressed",
            &[&key.into_glib(), &no_keycode, &gdk::ModifierType::empty()],
        )
    };
    press(gdk::Key::Up);
    assert_eq!(address.entry().text(), root, "Up goes back a row");
    press(gdk::Key::Up);
    assert_eq!(
        address.entry().text(),
        typed,
        "Up past the first row puts back the typed text"
    );
    press(gdk::Key::Up);
    assert_eq!(
        address.entry().text(),
        documents,
        "Up from no row wraps to the last"
    );
    press(gdk::Key::Down);
    assert_eq!(
        address.entry().text(),
        typed,
        "Down past the last row puts back the typed text"
    );
    press(gdk::Key::Down);
    press(gdk::Key::Escape);
    assert_eq!(address.entry().text(), typed, "Escape puts back the typed text");
    assert!(!address.suggestions_shown(), "Escape closes the list");
    test.activate("address-history", None);
    press(gdk::Key::Down);
    press(gdk::Key::Down);
    address.entry().emit_by_name::<()>("activate", &[]);
    wait_until("the typed address", || {
        test.window.current_uri() == Some(fixture.uri_of("Documents"))
    });
    test.wait_for_listing("Documents");

    test.activate("address-history", None);
    assert_eq!(address.suggestion_rows(), [documents, root]);
    address.suggestion_row(1).activate();
    wait_until("the chosen address", || {
        test.window.current_uri() == Some(fixture.uri())
    });
}

/// parity: NAV-030
#[gtk::test]
fn typing_a_path_offers_the_matching_names() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    test.activate("location", None);

    let typed = format!("{}/No", fixture.root().display());
    address.entry().set_text(&typed);

    wait_until("the completions", || address.suggestions_shown());
    let base = fixture.root().display();
    assert_eq!(
        address.suggestion_rows(),
        [format!("{base}/Notes 2.txt"), format!("{base}/Notes 10.txt")]
    );

    // Typing on into a folder not listed yet leaves the old rows showing
    // while it is listed; Escape then puts back what was typed last, not
    // the text the rows were listed for.
    // As typed: set_text would first empty the entry, which closes the list.
    let entry = address.entry();
    entry.delete_text(
        i32::try_from(typed.chars().count()).expect("a short path") - 2,
        -1,
    );
    let mut end = -1;
    entry.insert_text("Documents/", &mut end);
    let typed_on = format!("{base}/Documents/");
    assert_eq!(entry.text(), typed_on);
    assert!(
        address.suggestions_shown(),
        "the old rows show while Documents is listed"
    );
    let list_keys = controllers::<gtk::EventControllerKey>(&address.entry())
        .into_iter()
        .find(|keys| keys.propagation_phase() == gtk::PropagationPhase::Capture)
        .expect("the list's keys");
    let no_keycode = 0_u32;
    let escape = gdk::Key::Escape.into_glib();
    list_keys.emit_by_name::<bool>(
        "key-pressed",
        &[&escape, &no_keycode, &gdk::ModifierType::empty()],
    );
    assert_eq!(
        address.entry().text(),
        typed_on,
        "Escape keeps the text typed last"
    );
    assert!(!address.suggestions_shown(), "Escape closes the list");
    address.hide_suggestions();
}

/// parity: NAV-020
#[gtk::test]
fn choosing_a_folder_from_a_crumb_menu_goes_there() {
    let fixture = Fixture::standard();
    for folder in ["Documents/Letters", "Documents/Bills"] {
        std::fs::create_dir(fixture.path(folder)).expect("fixture subfolder");
    }
    let test = TestWindow::open(&fixture.uri_of("Documents"));
    let address = test.window.address_bar();
    let target = (fixture.uri_of("Documents"), "").to_variant();

    WidgetExt::activate_action(&test.window, "win.crumb-subfolders", Some(&target)).expect("the action");

    let menu = || {
        descendants::<MenuPopover>(address)
            .into_iter()
            .find(WidgetExt::is_visible)
    };
    wait_until("the crumb menu", || menu().is_some());
    let menu = menu().expect("the menu");
    assert_eq!(menu.row_labels(), ["Bills", "Letters"]);
    menu.row("Letters").activate();
    wait_until("the chosen folder", || {
        test.window.current_uri() == Some(fixture.uri_of("Documents/Letters"))
    });
    test.wait_for_listing("Letters");
    wait_for(std::time::Duration::from_millis(100));
    assert!(descendants::<MenuPopover>(address).is_empty(), "the menu is gone");
}

/// As in Windows Explorer, the wheel over a crumb never switches to the
/// folder beside it: no crumb takes the wheel, and the crumbs never
/// scroll, as those that do not fit collapse into the « button.
#[gtk::test]
fn the_wheel_on_a_crumb_never_switches_folders() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri_of("Documents"));
    let crumbs = test.window.address_bar().crumb_buttons();

    assert!(!crumbs.is_empty());
    assert!(
        crumbs[0].ancestor(gtk::ScrolledWindow::static_type()).is_none(),
        "the crumbs never scroll"
    );
    for crumb in &crumbs {
        assert!(
            controllers::<gtk::EventControllerScroll>(crumb).is_empty(),
            "{} takes no wheel",
            crumb.label().unwrap_or_default()
        );
    }
}

/// parity: NAV-029
#[gtk::test]
fn the_address_can_stay_editable_across_folders_until_toggled_back() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();

    test.activate("editable-location", None);
    test.window
        .navigate(&fixture.uri_of("Documents"))
        .expect("valid folder");
    test.wait_for_listing("Documents");
    test.window.folder_pane().focus_view();

    assert_eq!(address.mode(), AddressMode::Entry);
    assert_eq!(
        address.entry().text(),
        fixture.path("Documents").display().to_string()
    );
    let state = test
        .window
        .lookup_action("editable-location")
        .and_then(|action| action.state());
    assert_eq!(state.and_then(|state| state.get::<bool>()), Some(true));
    test.activate("editable-location", None);
    assert_eq!(address.mode(), AddressMode::Crumbs);
}

/// parity: NAV-027
#[gtk::test]
fn escape_keeps_the_folder_and_the_selection_and_switching_tabs_ends_editing() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    test.window
        .folder_model()
        .select_only(test.position_of("Notes 2.txt"));
    test.activate("location", None);
    address.entry().set_text("/tmp");

    assert!(press_key(&address.entry(), gdk::Key::Escape));

    assert_eq!(address.mode(), AddressMode::Crumbs);
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));
    assert_eq!(test.selected_names(), ["Notes 2.txt"]);
    test.window
        .add_tab(&fixture.uri_of("Documents"))
        .expect("valid folder");
    test.wait_for_listing("the second tab");
    test.activate("location", None);
    test.activate("previous-tab", None);
    assert_eq!(address.mode(), AddressMode::Crumbs);
}

/// Enter on "Recycle Bin", "Recent" or "Recent locations", or on their
/// addresses, opens that place, so they stay reachable while the
/// navigation pane does not list them (SIDE-034); a folder of that name
/// in the current folder still comes first.
///
/// parity: SIDE-034, NAV-033
#[gtk::test]
fn the_recycle_bin_and_recent_open_from_the_typed_address() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let opens = |typed: &str, expected: &str| {
        test.window.navigate(&fixture.uri()).expect("the fixture");
        test.wait_for_listing("the fixture");
        test.activate("location", None);
        test.window.submit_address(typed);
        wait_until(typed, || test.window.current_uri().as_deref() == Some(expected));
    };

    opens("Recycle Bin", "trash:///");
    opens("trash:///", "trash:///");
    opens("Recent", "recent:///");
    opens("recent:///", "recent:///");
    opens("Recent locations", "ox:recent-locations");
    opens("ox:recent-locations", "ox:recent-locations");
    std::fs::create_dir(fixture.path("Recent")).expect("a folder called Recent");
    opens("Recent", &fixture.uri_of("Recent"));
    assert_eq!(test.window.tab_count(), 1);
}

/// parity: NAV-033
#[gtk::test]
fn a_typed_relative_name_or_tilde_opens_in_the_same_tab() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.activate("location", None);

    test.window.submit_address("Documents");

    wait_until("the typed folder", || {
        test.window.current_uri() == Some(fixture.uri_of("Documents"))
    });
    assert_eq!(test.window.address_bar().mode(), AddressMode::Crumbs);
    test.window.submit_address("~");
    let home = ox_core::location::file_uri(&glib::home_dir());
    wait_until("the home folder", || {
        test.window.current_uri() == Some(home.clone())
    });
    assert_eq!(test.window.tab_count(), 1);
}

/// As in Windows 11 File Explorer, typing "Recycle Bin" or "This PC"
/// into the address bar and pressing Enter opens that place, ignoring
/// case and surrounding spaces, from any folder; Back returns to the
/// folder and Forward to the place.
///
/// parity: NAV-033, OPS-040
#[gtk::test]
fn typing_recycle_bin_or_this_pc_opens_it() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the fixture");
    for typed in ["Recycle Bin", "recycle bin", "  Recycle Bin  ", "RECYCLE BIN"] {
        test.activate("location", None);
        test.window.submit_address(typed);
        wait_until("the Recycle Bin", || {
            test.window.current_uri().as_deref() == Some(ox_core::location::TRASH_URI)
        });
        assert_eq!(
            test.window.shown_message().as_str(),
            "",
            "{typed:?} is not refused"
        );
        assert_eq!(test.window.address_bar().mode(), AddressMode::Crumbs);
        test.activate("back", None);
        wait_until("the folder again", || {
            test.window.current_uri() == Some(fixture.uri())
        });
    }
    test.activate("forward", None);
    wait_until("the Recycle Bin again", || {
        test.window.current_uri().as_deref() == Some(ox_core::location::TRASH_URI)
    });
    for typed in ["This PC", "  this pc  "] {
        test.activate("location", None);
        test.window.submit_address(typed);
        wait_until("This PC", || {
            test.window.current_uri().as_deref() == Some(Page::ThisPc.uri())
        });
        test.activate("back", None);
        wait_until("the Recycle Bin again", || {
            test.window.current_uri().as_deref() == Some(ox_core::location::TRASH_URI)
        });
    }
    assert_eq!(test.window.tab_count(), 1);
}

/// parity: NAV-033, NAV-035
#[gtk::test]
fn a_refused_address_is_explained_and_the_field_stays_open() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.activate("location", None);

    test.window.submit_address("C:\\Windows");

    assert_eq!(
        test.window.shown_message().as_str(),
        "Windows drive letters are not Linux paths. Use /home/… or \\\\server\\share."
    );
    assert_eq!(test.window.address_bar().mode(), AddressMode::Entry);
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));
}

/// parity: NAV-036
#[gtk::test]
fn a_typed_web_address_opens_in_the_browser_and_other_schemes_are_refused() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.activate("location", None);

    test.window.submit_address(" https://example.org/docs ");

    assert_eq!(test.context.recorded_launches(), ["https://example.org/docs"]);
    let notice = test.window.shown_message();
    assert_eq!(
        notice.as_str(),
        "Opening https://example.org/docs in your web browser."
    );
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));
    test.activate("location", None);
    test.window.submit_address("gopher://example.org/");
    assert_eq!(
        test.window.shown_message().as_str(),
        "Only local paths, smb:// locations and connected devices are supported in this build."
    );
    assert_eq!(test.context.recorded_launches().len(), 1);
}

/// parity: NAV-031
#[gtk::test]
fn the_address_menu_copies_the_address_and_pastes_one_to_go_to() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri_of("Documents"));

    test.activate("copy-address", None);
    let clipboard = test.window.clipboard();
    let copied = glib::MainContext::default().block_on(clipboard.read_text_future());
    let copied = copied.ok().flatten().map(String::from);
    assert_eq!(copied, Some(fixture.path("Documents").display().to_string()));
    clipboard.set_text(&fixture.root().display().to_string());
    test.activate("paste-address", None);
    wait_until("the pasted address", || {
        test.window.current_uri() == Some(fixture.uri())
    });
}

/// parity: NAV-032
#[gtk::test]
fn a_middle_click_on_blank_address_space_opens_the_selected_text() {
    let fixture = Fixture::standard();
    fixture.write("Documents/Letter.txt");
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    let primary = WidgetExt::display(address).primary_clipboard();
    primary.set_text("Documents");

    middle_click_at(address, (1.0, 1.0));

    wait_until("the selected folder", || {
        test.window.current_uri() == Some(fixture.uri_of("Documents"))
    });
    test.wait_for_listing("Documents");
    test.window.navigate(&fixture.uri()).expect("valid folder");
    test.wait_for_listing("the fixture");
    primary.set_text(&fixture.path("Documents/Letter.txt").display().to_string());
    middle_click_at(address, (1.0, 1.0));
    wait_until("the file selected in its folder", || {
        test.window.folder_pane().model().selected_uris() == [fixture.uri_of("Documents/Letter.txt")]
    });
    assert_eq!(test.window.current_uri(), Some(fixture.uri_of("Documents")));
    test.activate("address-history", None);
    assert!(
        address.suggestion_rows().is_empty(),
        "pasted text is not typed history"
    );
}

/// parity: NAV-033
#[gtk::test]
fn a_typed_zip_opens_the_archive_browser() {
    let fixture = fixture_with_zip();
    let test = opening_zips_in_the_window(&fixture);
    test.activate("location", None);

    test.window
        .submit_address(fixture.path("Bundle.zip").to_str().expect("UTF-8 fixture"));

    archive_browser(&test);
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));
}

/// The key controller of the address entry that moves through the list.
fn list_keys(address: &crate::window::address_bar::AddressBar) -> gtk::EventControllerKey {
    controllers::<gtk::EventControllerKey>(&address.entry())
        .into_iter()
        .find(|keys| keys.propagation_phase() == gtk::PropagationPhase::Capture)
        .expect("the list's keys")
}

/// Presses `key` on the list's keys.
fn press_list_key(keys: &gtk::EventControllerKey, key: gdk::Key) {
    let no_keycode = 0_u32;
    keys.emit_by_name::<bool>(
        "key-pressed",
        &[&key.into_glib(), &no_keycode, &gdk::ModifierType::empty()],
    );
}

/// Escape right after an edit keeps the edit while the edited folder's
/// names are still being listed: only the stale list closes.
///
/// parity: NAV-030
#[gtk::test]
fn escape_keeps_an_edit_whose_folder_is_still_being_listed() {
    let fixture = Fixture::standard();
    fixture.write("Documents/Report.txt");
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    test.activate("location", None);
    address
        .entry()
        .set_text(&format!("{}/No", fixture.root().display()));
    wait_until("the completions", || address.suggestions_shown());

    // Typed as keys change the text: "No" goes, then the rest comes,
    // each a single change.
    let entry = address.entry();
    let root_end = i32::try_from(fixture.root().display().to_string().chars().count() + 1).expect("short");
    entry.delete_text(root_end, -1);
    let mut position = root_end;
    entry.insert_text("Documents/R", &mut position);
    let edited = format!("{}/Documents/R", fixture.root().display());
    assert_eq!(entry.text(), edited);
    assert!(
        address.suggestions_shown(),
        "the old list still shows while Documents is listed"
    );
    press_list_key(&list_keys(address), gdk::Key::Escape);

    assert_eq!(address.entry().text(), edited, "the edit stays");
    assert!(!address.suggestions_shown(), "the stale list closes");
    // Documents' names arrive after Escape; "Report.txt" matches, but the
    // list Escape closed stays closed until the next edit.
    wait_for(std::time::Duration::from_millis(500));
    assert!(!address.suggestions_shown(), "late completions stay closed");
    assert_eq!(address.entry().text(), edited);
    let mut position = -1;
    entry.insert_text("e", &mut position);
    wait_until("the completions of the next edit", || address.suggestions_shown());
    assert_eq!(
        address.suggestion_rows(),
        [format!("{}/Documents/Report.txt", fixture.root().display())]
    );
    address.hide_suggestions();
}

/// A list taller than its room scrolls, and the arrow keys bring the
/// selected row into view, as Windows' address bar drop-down does.
///
/// parity: NAV-030
#[gtk::test]
fn a_list_taller_than_its_room_scrolls_to_the_selected_row() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    test.activate("location", None);
    let rows: Vec<String> = (0..12).map(|number| format!("/srv/folder {number:02}")).collect();
    let typed = address.typed_text();
    address.show_completions(&typed, &rows);
    assert!(address.suggestions_shown());
    let scroller = address.suggestion_scroller();
    let limit = scroller.max_content_height();
    let display = gdk::Display::default().expect("a display");
    let monitor = display
        .monitor_at_surface(
            &address
                .native()
                .and_then(|native| native.surface())
                .expect("a surface"),
        )
        .expect("a monitor");
    assert!(
        limit > 0 && limit <= monitor.geometry().height() / 2,
        "the list is held to half the monitor"
    );

    scroller.set_max_content_height(100);
    wait_until("the list cut to its room", || {
        scroller.height() <= 100 && scroller.vadjustment().upper() > 200.0
    });
    let keys = list_keys(address);
    for _ in 0..12 {
        press_list_key(&keys, gdk::Key::Down);
    }

    let last = address.suggestion_row(11);
    assert_eq!(address.entry().text(), rows[11]);
    let parent = last.parent().expect("the list");
    let bounds = last.compute_bounds(&parent).expect("the row is laid out");
    let adjustment = scroller.vadjustment();
    assert!(adjustment.value() > 0.0, "the list scrolled");
    assert!(
        f64::from(bounds.y() + bounds.height()) <= adjustment.value() + adjustment.page_size() + 0.5,
        "the selected row shows whole"
    );
    press_list_key(&keys, gdk::Key::Down);
    press_list_key(&keys, gdk::Key::Down);
    assert!(adjustment.value().abs() < 0.5, "the first row again, at the top");
    address.hide_suggestions();
}

#[gtk::test]
fn address_clipboard_keeps_focus_with_real_ctrl_keys() {
    use crate::test_support::harness::settle;
    use crate::test_support::pointer::{screen_point, Button, Pointer};

    let mut pointer = Pointer::connect();
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    let (x, y) = screen_point(
        &mut pointer,
        address,
        (f64::from(address.width() - 44), f64::from(address.height()) / 2.0),
        (720, 500),
    );
    pointer.move_to(x, y);
    pointer.press(Button::Primary);
    pointer.release(Button::Primary);
    wait_until("the clicked address has text focus", || {
        address.edits_whole_address()
    });
    let original = address.entry().text();

    pointer.hold_key(gdk::Key::Control_L);
    settle();
    assert!(!test.window.has_css_class("ctrl-held"));
    assert!(address.edits_whole_address());
    pointer.tap_key(gdk::Key::c);
    pointer.let_go_key(gdk::Key::Control_L);
    settle();
    assert!(
        address.edits_whole_address(),
        "releasing Ctrl keeps the selection"
    );
    let clipboard = test.window.clipboard();
    let copied = std::rc::Rc::new(std::cell::RefCell::new(None));
    let received = copied.clone();
    clipboard.read_text_async(gtk::gio::Cancellable::NONE, move |result| {
        *received.borrow_mut() = result.ok().flatten();
    });
    wait_until("the path was copied from the text field", || {
        copied.borrow().as_deref() == Some(original.as_str())
    });

    let pasted = fixture.path("Documents").display().to_string();
    clipboard.set_text(&pasted);
    pointer.hold_key(gdk::Key::Control_R);
    pointer.tap_key(gdk::Key::v);
    pointer.let_go_key(gdk::Key::Control_R);
    wait_until("Ctrl+V replaced the selected path", || {
        address.entry().text() == pasted
    });
    assert!(test.window.focus_is_in_address_bar());
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));

    test.window.finish_address();
    assert!(address.crumb_buttons().last().expect("a crumb").grab_focus());
    pointer.hold_key(gdk::Key::Control_L);
    pointer.tap_key(gdk::Key::v);
    pointer.let_go_key(gdk::Key::Control_L);
    wait_until("breadcrumb paste opened the editor", || {
        address.mode() == AddressMode::Entry && address.entry().text() == pasted
    });
    assert!(test.window.focus_is_in_address_bar());
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));
}

#[gtk::test]
fn the_address_keeps_its_selection_when_x11_temporarily_takes_focus() {
    use crate::test_support::pointer::Pointer;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};

    let _pointer = Pointer::connect(); // Requires the private display.
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    let address = test.window.address_bar();
    test.activate("location", None);
    wait_until("the window and address to have focus", || {
        test.window.is_active() && address.edits_whole_address()
    });
    let before = address.entry().selection_bounds();

    let (x11, screen) = x11rb::connect(None).expect("private X11 display");
    let previous = x11.get_input_focus().unwrap().reply().unwrap();
    let root = x11.setup().roots[screen].root;
    assert_ne!(previous.focus, root);
    x11.set_input_focus(InputFocus::PARENT, root, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(x11.get_input_focus().unwrap().reply().unwrap().focus, root);
    wait_for(std::time::Duration::from_millis(50));
    let while_unfocused = address.mode();
    x11.set_input_focus(previous.revert_to, previous.focus, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(
        x11.get_input_focus().unwrap().reply().unwrap().focus,
        previous.focus
    );
    wait_for(std::time::Duration::from_millis(50));

    assert_eq!(while_unfocused, AddressMode::Entry);
    assert_eq!(address.mode(), AddressMode::Entry);
    assert_eq!(address.entry().selection_bounds(), before);
    assert!(test.window.focus_is_in_address_bar());
}
