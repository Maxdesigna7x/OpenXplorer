// SPDX-License-Identifier: AGPL-3.0-only
//! Where the keyboard goes around the folder list: typing to select works
//! after the user clicks a place, a command, a crumb or the Details pane, not
//! only while the list itself has the keyboard, and no page switch or address
//! edit leaves it on a control GTK picked (such as the Details pane's close
//! button).
//!
//! GTK has no public way to synthesise input, so these tests emit the
//! `pressed` and `key-pressed` signals of the controllers a real click or key
//! reaches: the sidebar's rows, the window's own bubble-phase key handling and
//! the views' capture-phase one.

use std::path::PathBuf;

use gtk::gdk;
use gtk::glib::translate::IntoGlib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use ox_core::location::file_uri;
use ox_core::places::FolderLocations;

use crate::folder_view::grid::IconSize;

use crate::test_support::harness::{
    capture, descendants, settle, wait_for, wait_for_frames, wait_until, Fixture, TestWindow, ThemeGuard,
};
use crate::test_support::pointer::{screen_point, Button, Pointer};
use crate::window::address_bar::AddressMode;
use crate::window::tab_order::Stop;

use super::narrow_windows::resize;

/// A home with the standard folders the sidebar lists, so a row of it opens a
/// folder the test filled: the test home of the harness is the machine's
/// temporary one, whose folders the test does not set up.
struct TestHome {
    _root: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
}

impl TestHome {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("the test home has room");
        let base = std::fs::canonicalize(root.path()).expect("the folder resolves");
        let home = base.join("home");
        let config = base.join("config");
        std::fs::create_dir_all(home.join("Documents")).expect("a folder");
        std::fs::create_dir_all(&config).expect("a folder");
        std::fs::write(home.join("Documents").join("Notes 2.txt"), "x").expect("a file");
        Self {
            _root: root,
            home,
            config,
        }
    }

    fn locations(&self) -> FolderLocations {
        FolderLocations::new(self.home.clone(), &self.config)
    }

    /// The URI of `name` in the home.
    fn uri_of(&self, name: &str) -> String {
        file_uri(&self.home.join(name))
    }
}

/// The sidebar row whose name is `label`.
fn place_row(test: &TestWindow, label: &str) -> gtk::Widget {
    let rows = test.window.sidebar().realized_rows();
    rows.into_iter()
        .find(|row| {
            descendants::<gtk::Label>(row)
                .into_iter()
                .any(|text| text.text() == label)
        })
        .unwrap_or_else(|| panic!("the sidebar lists {label}"))
}

/// Presses `key` as GTK delivers it to the window's own bubble-phase key
/// handling, which runs after the focused widget had its turn. Returns true
/// when the window took the key.
fn press_after_focus(test: &TestWindow, key: gdk::Key) -> bool {
    let no_keycode = 0_u32;
    let none = gdk::ModifierType::empty();
    let controllers: Vec<gtk::EventControllerKey> = test
        .window
        .observe_controllers()
        .iter::<glib::Object>()
        .filter_map(Result::ok)
        .filter_map(|controller| controller.downcast::<gtk::EventControllerKey>().ok())
        .filter(|controller| controller.propagation_phase() == gtk::PropagationPhase::Bubble)
        .collect();
    controllers.iter().any(|controller| {
        controller.emit_by_name::<bool>("key-pressed", &[&key.into_glib(), &no_keycode, &none])
    })
}

/// The widget holding the keyboard, if any.
fn focused(test: &TestWindow) -> Option<gtk::Widget> {
    GtkWindowExt::focus(&test.window)
}

/// The Details pane's Properties button, a control of the pane that can
/// hold the keyboard.
fn details_button(test: &TestWindow) -> gtk::Button {
    descendants::<gtk::Button>(test.window.details_pane())
        .into_iter()
        .find(|button| button.action_name().as_deref() == Some("win.properties"))
        .expect("the Details pane has a Properties button")
}

/// The Back button of the navigation row.
fn back_button(test: &TestWindow) -> gtk::Button {
    descendants::<gtk::Button>(&*test.window.imp().navigation_buttons)
        .into_iter()
        .find(|button| button.action_name().as_deref() == Some("win.back"))
        .expect("the navigation row shows Back")
}

/// The Refresh button of the navigation row, which is always enabled.
fn refresh_button(test: &TestWindow) -> gtk::Button {
    descendants::<gtk::Button>(&*test.window.imp().navigation_buttons)
        .into_iter()
        .find(|button| button.action_name().as_deref() == Some("win.refresh"))
        .expect("the navigation row shows Refresh")
}

/// parity: SIDE-002, SEL-020
#[gtk::test]
fn clicking_a_place_puts_the_keyboard_in_the_folder() {
    let home = TestHome::new();
    let folders = home.locations();
    let test = TestWindow::open_with_standard_folders(&file_uri(&home.home), folders, |_| {});
    test.wait_for_listing("the home folder");
    let documents = place_row(&test, "Documents");

    documents.grab_focus();
    assert!(super::sidebar::activate_named(&test, "Documents"));
    test.wait_for_listing("the place");
    settle();

    assert_eq!(
        test.window.current_uri(),
        Some(home.uri_of("Documents")),
        "the row opened its folder"
    );
    assert!(
        test.window.folder_pane().view_has_focus(),
        "the keyboard is in the list, not on the row clicked"
    );
    test.window.type_text("n");
    assert_eq!(test.selected_names(), ["Notes 2.txt"]);
}

/// parity: SEL-020
#[gtk::test]
fn a_typed_address_leaves_the_keyboard_in_the_folder() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");
    let path = fixture.path("Documents").display().to_string();

    test.activate("location", None);
    let entry = test.window.address_bar().entry();
    entry.set_text(&path);
    entry.emit_by_name::<()>("activate", &[]);
    wait_until("the typed folder", || {
        test.window.current_uri() == Some(fixture.uri_of("Documents"))
    });
    test.wait_for_listing("Documents");
    settle();

    assert!(
        test.window.folder_pane().view_has_focus(),
        "the keyboard followed the address into the list"
    );
}

/// parity: SEL-020
#[gtk::test]
fn ending_address_editing_moves_the_keyboard_out_of_the_entry_first() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");

    test.activate("location", None);
    assert_eq!(
        focused(&test)
            .map(|focus| focus.type_().name().to_string())
            .as_deref(),
        Some("GtkText"),
        "the address entry has the keyboard"
    );

    test.window.finish_address();

    assert_eq!(
        test.window.address_bar().mode(),
        crate::window::address_bar::AddressMode::Crumbs
    );
    assert!(
        test.window.folder_pane().view_has_focus(),
        "the entry hands the keyboard to the list, not to the next control"
    );
}

/// parity: SEL-020, SEL-030
#[gtk::test]
fn typing_on_a_command_or_the_details_pane_selects_in_the_folder() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");
    test.open_details_pane();
    let refresh = refresh_button(&test);
    let properties = details_button(&test);

    for button in [refresh, properties] {
        // The pane shows Properties only with something selected.
        test.select_named("Documents");
        wait_until("the control shown", || button.is_drawable());
        assert!(button.grab_focus(), "the control takes the keyboard");
        assert!(!test.window.folder_pane().view_has_focus());

        assert!(
            press_after_focus(&test, gdk::Key::n),
            "the window takes the typed letter"
        );

        assert_eq!(
            test.selected_names(),
            ["Notes 2.txt"],
            "the letter selected the name it starts"
        );
        assert!(
            test.window.folder_pane().view_has_focus(),
            "the keyboard moved from the control into the list"
        );
    }
}

/// parity: SEL-020
#[gtk::test]
fn a_landing_page_never_keeps_the_keyboard_on_the_hidden_list() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");

    test.window.navigate("This PC").expect("a page");
    settle();

    assert!(!test.window.folder_pane().view_has_focus());
    let focus = focused(&test).expect("a landing page card takes the keyboard");
    assert!(
        focus.is_ancestor(test.window.folder_pane().landing()),
        "the keyboard is on the page shown, not on the list it replaced"
    );
}

/// parity: NAV-002
#[gtk::test]
fn going_back_puts_the_keyboard_in_the_folder() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");
    test.window
        .navigate(&fixture.uri_of("Documents"))
        .expect("a folder");
    test.wait_for_listing("Documents");
    let back = back_button(&test);
    back.grab_focus();

    back.emit_clicked();

    wait_until("the folder left", || {
        test.window.current_uri() == Some(fixture.uri())
    });
    test.wait_for_listing("the first folder");
    settle();
    assert!(
        test.window.folder_pane().view_has_focus(),
        "Back returns the keyboard to the list"
    );
}

/// parity: SEL-020
#[gtk::test]
fn switching_views_keeps_the_keyboard_in_the_list() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");
    let notes = test.position_of("Notes 2.txt");
    test.window.folder_pane().focus_view();
    test.window.folder_model().select_only(notes);
    test.window.folder_pane().focus_item(notes);
    assert!(test.window.folder_pane().view_has_focus());

    test.activate("view", Some("large"));
    crate::test_support::harness::wait_for_frames(&test.window, 3);

    assert!(
        test.window.folder_pane().view_has_focus(),
        "the view that replaces the list takes the keyboard"
    );
    assert_eq!(test.selected_names(), ["Notes 2.txt"], "the selection stays");
}

/// parity: VIEW-027
#[gtk::test]
fn closing_the_details_pane_puts_the_keyboard_in_the_folder() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");
    test.open_details_pane();
    test.select_named("Notes 2.txt");
    let button = details_button(&test);
    wait_until("the Properties button", || button.is_drawable());
    assert!(
        button.grab_focus(),
        "the pane's Properties button takes the keyboard"
    );

    test.activate("details-pane", None);

    wait_until("the pane to hide", || !test.window.details_pane().is_visible());
    assert!(
        test.window.folder_pane().view_has_focus(),
        "the folder takes the keyboard the hidden pane had"
    );
}

/// parity: SEL-020
#[gtk::test]
fn switching_views_on_the_unavailable_page_keeps_try_again() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.activate("go-to", Some(&fixture.uri_of("Gone")));
    wait_until("the unavailable page", || {
        !test.window.is_loading()
            && test.window.folder_pane().page() == Some(crate::window::folder_pane::PanePage::Empty)
    });
    let retry = descendants::<gtk::Button>(&test.window.folder_pane().empty_area())
        .into_iter()
        .find(WidgetExt::is_visible)
        .expect("Try again shows");
    retry.grab_focus();

    test.window
        .show_view(crate::window::FolderView::Icons(IconSize::LARGE));

    assert!(
        retry.has_focus(),
        "switching the hidden list leaves the page's own control alone"
    );
}

/// A letter no row of an open menu takes stays with the menu: typing on the
/// window's chrome goes to the folder, typing in its menus does not.
///
/// parity: SEL-030
#[gtk::test]
fn typing_in_a_menu_leaves_the_folder_alone() {
    let fixture = Fixture::standard();
    let test = super::geometry::laid_out(&fixture.uri());
    test.wait_for_listing("the first folder");
    let view = super::command_bar::menu_of(&test, "View");
    view.popup();
    crate::test_support::harness::wait_for_frames(&test.window, 2);
    test.window.folder_pane().model().select_none();
    assert!(view.row("Terminal").grab_focus(), "a menu row takes the keyboard");

    assert!(
        !press_after_focus(&test, gdk::Key::n),
        "the window leaves the letter to the menu"
    );
    assert!(view.is_visible(), "the menu stays open");
    assert!(
        test.selected_names().is_empty(),
        "nothing was typed into the folder"
    );
    view.popdown();
}

/// A letter typed on a tab stays with the tab strip.
///
/// parity: SEL-030
#[gtk::test]
fn typing_on_a_tab_leaves_the_folder_alone() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");
    test.window.folder_pane().model().select_none();
    let tab = descendants::<gtk::Widget>(test.window.tab_strip())
        .into_iter()
        .find(|widget| widget.is_focusable() && widget.is_visible())
        .expect("a tab takes the keyboard");
    assert!(tab.grab_focus(), "the tab takes the keyboard");

    assert!(
        !press_after_focus(&test, gdk::Key::n),
        "the window leaves the letter to the tab strip"
    );
    assert!(
        test.selected_names().is_empty(),
        "nothing was typed into the folder"
    );
}

/// While "Working on it..." hides the previous folder's rows, a letter typed
/// on a command selects none of them.
///
/// parity: SEL-030
#[gtk::test]
fn typing_while_a_location_opens_selects_nothing_hidden() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");
    test.window.folder_pane().model().select_none();
    test.window.folder_pane().show_working_note(true);
    let refresh = refresh_button(&test);
    assert!(refresh.grab_focus(), "the command takes the keyboard");

    assert!(
        !press_after_focus(&test, gdk::Key::n),
        "the window leaves the letter alone"
    );
    assert!(test.selected_names().is_empty(), "no hidden row was selected");
}

/// What the window draws now, in device pixels, from its outer edge.
struct Picture {
    pixels: Vec<u8>,
    stride: usize,
    width: usize,
    height: usize,
    /// Device pixels per logical pixel.
    scale: f32,
    /// The window's outer edge in its own coordinates.
    origin: (f32, f32),
}

impl Picture {
    fn of(window: &gtk::Window) -> Self {
        let native = window.upcast_ref::<gtk::Native>();
        #[expect(clippy::cast_precision_loss, reason = "scale factors are small integers")]
        let scale = native.scale_factor() as f32;
        let paintable = gtk::WidgetPaintable::new(Some(native));
        let snapshot = gtk::Snapshot::new();
        snapshot.scale(scale, scale);
        paintable.snapshot(
            &snapshot,
            f64::from(paintable.intrinsic_width()),
            f64::from(paintable.intrinsic_height()),
        );
        let node = snapshot.to_node().expect("a shown window draws");
        let renderer = native.renderer().expect("a shown window has a renderer");
        let texture = renderer.render_texture(&node, None);
        let mut downloader = gdk::TextureDownloader::new(&texture);
        downloader.set_format(gdk::MemoryFormat::R8g8b8a8);
        let (bytes, stride) = downloader.download_bytes();
        let outer = window.compute_bounds(window).expect("a shown window has bounds");
        Self {
            pixels: bytes.to_vec(),
            stride,
            width: usize::try_from(texture.width()).expect("a width"),
            height: usize::try_from(texture.height()).expect("a height"),
            scale,
            origin: (outer.x(), outer.y()),
        }
    }

    /// How many device pixels of `widget`'s box differ between the two
    /// pictures.
    fn changed_in(&self, other: &Self, widget: &gtk::Widget, window: &gtk::Window) -> usize {
        let bounds = widget.compute_bounds(window).expect("a shown widget has bounds");
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "window measures are small and positive"
        )]
        let device = |logical: f32, origin: f32| ((logical - origin) * self.scale).max(0.0) as usize;
        let left = device(bounds.x(), self.origin.0);
        let top = device(bounds.y(), self.origin.1);
        let right = device(bounds.x() + bounds.width(), self.origin.0).min(self.width);
        let bottom = device(bounds.y() + bounds.height(), self.origin.1).min(self.height);
        (top..bottom)
            .flat_map(|y| (left..right).map(move |x| y * self.stride + x * 4))
            .filter(|at| self.pixels[*at..*at + 4] != other.pixels[*at..*at + 4])
            .count()
    }
}

/// How long a control's focus ring may take to settle after a key.
const RING_SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

/// Device pixels a focus ring changes at the least: a 2 px ring round
/// the smallest stop, a 20 px chevron, changes far more.
const RING_PIXELS: usize = 40;

/// One press of Tab (Shift+Tab `backward`) on the private display's real
/// keyboard: the widget it focused, which must draw its focus.
fn tab_and_see_the_ring(test: &TestWindow, pointer: &mut Pointer, backward: bool) -> gtk::Widget {
    let window = test.window.upcast_ref::<gtk::Window>();
    let before = Picture::of(window);
    if backward {
        pointer.hold_key(gdk::Key::Shift_L);
    }
    pointer.tap_key(gdk::Key::Tab);
    if backward {
        pointer.let_go_key(gdk::Key::Shift_L);
    }
    wait_for(RING_SETTLE);
    wait_for_frames(window, 2);
    let focus = focused(test).expect("Tab leaves the keyboard on a control");
    assert!(window.gets_focus_visible(), "Tab shows where the keyboard is");
    let after = Picture::of(window);
    // The sidebar's resizer lights the pane handle beside it.
    let handle = focus
        .is::<crate::resizer_control::ResizerControl>()
        .then(|| test.window.workspace().clone().upcast::<gtk::Widget>())
        .and_then(|workspace| {
            std::iter::successors(workspace.first_child(), WidgetExt::next_sibling)
                .find(|child| child.css_name() == "separator")
        });
    let changed: usize = std::iter::once(&focus)
        .chain(handle.as_ref())
        .map(|shown| after.changed_in(&before, shown, window))
        .sum();
    assert!(
        changed >= RING_PIXELS,
        "{} with {:?} draws its focus: {changed} pixels changed",
        focus.type_().name(),
        focus.css_classes()
    );
    focus
}

/// Where the stops are, by name, for a failure and the captures.
fn stop_name(stop: Option<Stop>) -> String {
    let name = stop.map_or_else(|| "none".to_owned(), |stop| format!("{stop:?}").to_lowercase());
    name.replace('(', "-").replace(')', "")
}

/// The user's steps on Windows' order: open OX-Test > Template test >
/// Inside A in Large icons (and in Details, with the Details pane open and
/// closed), click blank space in the address bar, press Esc, then press
/// Tab. Esc leaves the keyboard on an item of the file list, which draws
/// its ring: Large icons had taken it on the list itself, which draws
/// nothing. Tab goes on from there as in Windows File Explorer: the Details
/// pane where it shows (its scrolled window, ringed, when it has no control
/// to take the keyboard), the status bar's view buttons, the tab in front
/// and its Close button, New tab, the navigation buttons, then the address
/// bar (the chevron first, each crumb, the terminal button), the search
/// box, the command bar, the navigation pane as one stop, the sidebar's
/// resizer and back to the file list. Every stop draws its focus,
/// light and dark: no key leaves the keyboard where nothing shows it. In a
/// narrow window the « takes the chevron's place as the address bar's first
/// stop. The keys are real ones on the private display, so GTK's own key
/// handling decides what each one does.
///
/// parity: ACC-016, NAV-018, NAV-023
#[gtk::test]
fn tab_after_escaping_the_address_goes_round_in_explorers_order_with_every_stop_shown() {
    let _theme = ThemeGuard::keep();
    let fixture = Fixture::empty();
    let inside = fixture.path("OX-Test").join("Template test").join("Inside A");
    std::fs::create_dir_all(&inside).expect("the test folders");
    for name in ["Plan.txt", "Notes.txt", "Budget.txt"] {
        std::fs::write(inside.join(name), "x").expect("a file");
    }
    // Large icons is where the user found the list taking the keyboard on
    // itself; the open Details pane, with no file selected, took it on its
    // scrolled window. Neither drew anything. Each theme, view and pane
    // state shows up with each value of the others once, which keeps the
    // walk short.
    for (theme, view, details_pane) in [
        ("light", "large", true),
        ("light", "details", false),
        ("dark", "large", false),
        ("dark", "details", true),
    ] {
        let test = TestWindow::open(&file_uri(&inside));
        test.activate("theme", Some(theme));
        test.activate("view", Some(view));
        test.wait_for_listing("Inside A");
        if details_pane {
            test.open_details_pane();
        }
        test.window.present();
        wait_for_frames(&test.window, 3);
        let mut pointer = Pointer::connect();
        let pane = if details_pane { "pane" } else { "nopane" };
        walk_the_tab_order(&test, &mut pointer, &format!("{theme}-{view}-{pane}"));
        // The pointer goes back to the screen's centre, where Xvfb starts
        // it: GTK 4.14 crashes in a later test that closes a popover under
        // a pointer left over the screen elsewhere.
        pointer.move_to(720, 500);
    }
}

/// A point of `address` with nothing of the crumbs under it, right of
/// them: the empty spot the user clicked. A crumb's divider is no button,
/// but a click on it does not edit the address. `None` while the crumbs
/// fill the bar, as they can for the test's own temporary path.
fn blank_spot(address: &impl IsA<gtk::Widget>) -> Option<(f64, f64)> {
    let address = address.upcast_ref::<gtk::Widget>();
    let middle = f64::from(address.height()) / 2.0;
    let on_a_button = |x: f64| {
        address
            .pick(x, middle, gtk::PickFlags::DEFAULT)
            .is_none_or(|picked| {
                picked != *address && !picked.is::<gtk::Stack>() && !picked.has_css_class("breadcrumbs")
            })
    };
    (1..address.width() / 2)
        .map(|step| f64::from(address.width() - 4 * step))
        .find(|x| !on_a_button(*x) && !on_a_button(*x - 8.0) && !on_a_button(*x + 8.0))
        .map(|x| (x, middle))
}

/// Clicks blank space in the address bar and presses Esc, as the user
/// did: the keyboard is then on an item of the file list, which shows it.
fn escape_the_address(test: &TestWindow, pointer: &mut Pointer, name: &str) {
    let window = test.window.upcast_ref::<gtk::Window>();
    let address = test.window.address_bar();
    // Where the crumbs fill the bar, a narrower window collapses one more
    // of them behind the «, which leaves room.
    let mut width = test.window.width();
    let spot = loop {
        if let Some(spot) = blank_spot(address) {
            break spot;
        }
        assert!(width > 1000, "the address bar has blank space");
        width -= 24;
        resize(test, width);
    };
    let (x, y) = screen_point(pointer, address, spot, (400, 70));
    pointer.move_to(x, y);
    // The window settles under the pointer before the click.
    wait_for(RING_SETTLE);
    pointer.press(Button::Primary);
    pointer.release(Button::Primary);
    pointer.press(Button::Primary);
    pointer.release(Button::Primary);
    wait_until("the address to be edited", || {
        address.mode() == AddressMode::Entry
    });
    // The pointer rests on the status bar's count, away from every stop.
    let count = (12.0, f64::from(test.window.status_bar().height()) / 2.0);
    let (x, y) = screen_point(pointer, test.window.status_bar(), count, (40, 780));
    pointer.move_to(x, y);
    wait_for(RING_SETTLE);
    let editing = Picture::of(window);
    pointer.tap_key(gdk::Key::Escape);
    wait_until("the crumbs back", || address.mode() == AddressMode::Crumbs);
    wait_for(RING_SETTLE);
    wait_for_frames(window, 2);
    assert_eq!(
        test.window.focused_stop(),
        Some(Stop::Pane(test.window.active_side())),
        "Esc leaves the keyboard in the file list"
    );
    let item = focused(test).expect("Esc leaves the keyboard on a control");
    assert!(
        test.window.folder_pane().focused_position().is_some(),
        "the keyboard is on an item, not on the list itself: {}",
        item.type_().name()
    );
    assert!(window.gets_focus_visible(), "Esc is a key: the ring shows");
    let changed = Picture::of(window).changed_in(&editing, &item, window);
    assert!(
        changed >= RING_PIXELS,
        "the item draws its ring after Esc: {changed} pixels changed"
    );
    capture(&test.window, &format!("address-tab-order-{name}-00-escape.png"));
}

fn walk_the_tab_order(test: &TestWindow, pointer: &mut Pointer, theme: &str) {
    escape_the_address(test, pointer, theme);
    let start = Stop::Pane(test.window.active_side());

    let mut visited: Vec<(Stop, gtk::Widget)> = Vec::new();
    for press in 1..=60 {
        let focus = tab_and_see_the_ring(test, pointer, false);
        let stop = test.window.focused_stop();
        capture(
            &test.window,
            &format!("address-tab-order-{theme}-{press:02}-{}.png", stop_name(stop)),
        );
        if stop == Some(start) {
            break;
        }
        visited.push((stop.unwrap_or_else(|| panic!("{focus:?} is in no stop")), focus));
    }
    let mut stops: Vec<Stop> = visited.iter().map(|(stop, _)| *stop).collect();
    let presses: Vec<(Stop, usize)> = {
        let mut counted = Vec::new();
        for stop in &stops {
            match counted.last_mut() {
                Some((last, count)) if last == stop => *count += 1,
                _ => counted.push((*stop, 1)),
            }
        }
        counted
    };
    stops.dedup();
    assert_eq!(
        stops,
        test.window
            .details_pane()
            .is_mapped()
            .then_some(Stop::Details)
            .into_iter()
            .chain([
                Stop::Status,
                Stop::Tabs,
                Stop::NewTab,
                Stop::Navigation,
                Stop::Address,
                Stop::Search,
                Stop::Commands,
                Stop::Places,
            ])
            .chain([Stop::SidebarResizer])
            .collect::<Vec<_>>(),
        "Windows' order from the file list round to it"
    );
    assert!(
        presses.contains(&(Stop::Places, 1)),
        "the navigation pane is one stop: {presses:?}"
    );

    let first_in_tabs = visited.iter().find(|(stop, _)| *stop == Stop::Tabs);
    assert!(
        first_in_tabs.is_some_and(|(_, widget)| widget.has_css_class("tab")),
        "the tab in front is the strip's stop, before its Close button"
    );

    address_stops_follow_the_crumbs(test, &visited);
    the_shift_tab_and_the_overflow_stops(test, pointer, theme);
}

/// The address bar's first stop: the chevron, or the « shown in its place
/// while the first crumbs are collapsed (how many fit depends on how long
/// the test's own path is).
fn first_address_stop(test: &TestWindow) -> gtk::Widget {
    let (chevron, overflow) = test.window.address_bar().strip_buttons();
    if overflow.is_mapped() {
        overflow.upcast()
    } else {
        chevron.upcast()
    }
}

/// The address bar's stops among `visited`: the chevron or «, each crumb
/// shown, then the terminal button.
fn address_stops_follow_the_crumbs(test: &TestWindow, visited: &[(Stop, gtk::Widget)]) {
    let address = test.window.address_bar();
    let in_address: Vec<gtk::Widget> = visited
        .iter()
        .filter(|(stop, _)| *stop == Stop::Address)
        .map(|(_, widget)| widget.clone())
        .collect();
    let hidden = address.hidden_crumbs();
    let crumbs: Vec<gtk::Widget> = address
        .crumb_buttons()
        .into_iter()
        .filter(|crumb| !hidden.contains(crumb))
        .map(Cast::upcast)
        .collect();
    assert_eq!(
        in_address.first(),
        Some(&first_address_stop(test)),
        "the chevron or « is the first stop"
    );
    assert_eq!(
        &in_address[1..=crumbs.len()],
        crumbs.as_slice(),
        "then every crumb shown"
    );
    assert!(
        in_address
            .last()
            .is_some_and(|last| last.has_css_class("address-terminal")),
        "then the terminal button"
    );
}

/// Shift+Tab from the chevron goes back to the navigation buttons; in a
/// narrow window the « is the address bar's first stop, and shows it.
fn the_shift_tab_and_the_overflow_stops(test: &TestWindow, pointer: &mut Pointer, theme: &str) {
    let address = test.window.address_bar();
    // Shift+Tab goes back: from the chevron to the navigation buttons.
    while test.window.focused_stop() != Some(Stop::Address) {
        tab_and_see_the_ring(test, pointer, false);
    }
    assert_eq!(focused(test), Some(first_address_stop(test)));
    tab_and_see_the_ring(test, pointer, true);
    assert_eq!(test.window.focused_stop(), Some(Stop::Navigation));

    // Narrow, the « is the first stop of the address bar, and shows it.
    resize(test, 760);
    let (_, overflow) = address.strip_buttons();
    wait_until("the first crumbs to collapse", || {
        overflow.is_mapped() && !address.hidden_crumbs().is_empty()
    });
    let focus = tab_and_see_the_ring(test, pointer, false);
    assert_eq!(
        focus,
        overflow.clone().upcast::<gtk::Widget>(),
        "the « is the first stop"
    );
    capture(
        &test.window,
        &format!("address-tab-order-{theme}-narrow-overflow.png"),
    );
    let next = tab_and_see_the_ring(test, pointer, false);
    let first_shown = address.crumb_buttons()[address.hidden_crumbs().len()].clone();
    assert_eq!(
        next,
        first_shown.upcast::<gtk::Widget>(),
        "then the first crumb shown"
    );
}

/// After Esc in an empty folder the keyboard rests on the empty list,
/// which has no item to ring: "This folder is empty." takes the items'
/// ring instead, for the keyboard only.
///
/// parity: ACC-016, ACC-009
#[gtk::test]
fn the_keyboard_on_an_empty_list_rings_its_note() {
    let fixture = Fixture::empty();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the empty folder");
    let pane = test.window.folder_pane();
    let ringed = || {
        pane.parts_overlay()
            .is_some_and(|overlay| overlay.has_css_class("keyboard-on-empty-list"))
    };
    assert!(pane.shows_empty_note());

    test.window.set_focus_visible(false);
    pane.focus_view();
    settle();
    assert!(pane.view_has_focus());
    assert!(!ringed(), "a click shows no ring");

    test.window.set_focus_visible(true);
    settle();
    assert!(ringed(), "the keyboard rings the note");
    let _theme = ThemeGuard::keep();
    for theme in ["light", "dark"] {
        test.activate("theme", Some(theme));
        capture(&test.window, &format!("address-tab-order-{theme}-empty-list.png"));
    }

    test.window
        .address_bar()
        .child_focus(gtk::DirectionType::TabForward);
    settle();
    assert!(!ringed(), "the ring goes with the keyboard");
}

/// With two tabs open, Tab goes from the tab in front to its Close button
/// and on to New tab, and Shift+Tab comes back the same way, the tab
/// included, before it leaves the strip: the tab behind and its Close
/// button are no stops.
///
/// parity: ACC-016, ACC-008
#[gtk::test]
fn tab_visits_the_front_tab_then_its_close_button_both_ways() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.activate("new-tab", None);
    test.wait_for_listing("the new tab");
    let window = &test.window;
    let front = descendants::<gtk::Widget>(window.tab_strip())
        .into_iter()
        .find(|widget| widget.has_css_class("tab") && widget.has_css_class("active"))
        .expect("a tab in front");
    let close: gtk::Widget = descendants::<gtk::Button>(&front)
        .into_iter()
        .find(|button| button.has_css_class("tab-close"))
        .expect("the tab in front has its Close button")
        .upcast();
    assert!(front.grab_focus());
    settle();

    let press = |backward: bool| {
        assert!(window.tab_to_next_stop(backward), "Tab finds a control");
        settle();
        focused(&test)
    };
    assert_eq!(
        press(false),
        Some(close.clone()),
        "the tab, then its Close button"
    );
    press(false);
    assert_eq!(window.focused_stop(), Some(Stop::NewTab), "then New tab");
    assert_eq!(press(true), Some(close), "Shift+Tab comes back to Close");
    assert_eq!(press(true), Some(front), "then to the tab itself");
    press(true);
    assert_ne!(window.focused_stop(), Some(Stop::Tabs), "then leaves the strip");
}

/// Every control the window shows while it searches Network's folders is
/// in a stop of the Tab order, so Tab reaches it, and Tab goes on from it
/// to the next stop rather than back to the address bar: the sidebar's
/// resizer, Network's info bar, the search strip's controls and the update
/// notice. The caption buttons alone are no stops. Real Tab keys go from
/// the navigation pane through them into the file list, each drawing its
/// focus.
///
/// parity: ACC-016
#[gtk::test]
fn every_control_the_window_shows_is_a_tab_stop_that_draws_its_focus() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.start_search_cache();
    // The search filter bar's controls are stops too while it shows
    // (SRCH-046); Windows 11's Search options are command bar buttons.
    test.show_search_filter_bar(true);
    test.search_for("notes");
    wait_until("the search strip", || test.window.search_strip().is_mapped());
    // Network's info bar shows while Network found no computers.
    test.window.network_info_bar().set_visible(true);
    test.window.present();
    wait_for_frames(&test.window, 3);

    let window = test.window.upcast_ref::<gtk::Window>();
    let outside: Vec<String> = descendants::<gtk::Widget>(window)
        .into_iter()
        .filter(|widget| widget.is_focusable() && widget.can_focus() && widget.is_mapped())
        .filter(WidgetExt::is_sensitive)
        .filter(|widget| widget.ancestor(gtk::Popover::static_type()).is_none())
        // GTK's paned turns its own focus off while Tab moves through it,
        // so Tab never stops on it (its handle takes F8), and a scrolled
        // window takes the keyboard itself only while it holds nothing
        // that can.
        .filter(|widget| !widget.is::<gtk::Paned>())
        .filter(|widget| {
            !widget.is::<gtk::ScrolledWindow>()
                || !descendants::<gtk::Widget>(widget)
                    .iter()
                    .any(|inside| inside.is_focusable() && inside.is_mapped())
        })
        .filter(|widget| {
            !std::iter::successors(Some(widget.clone()), WidgetExt::parent)
                .any(|widget| widget.has_css_class("caption-buttons"))
        })
        .filter(|widget| {
            widget.grab_focus();
            test.window.focused_stop().is_none()
        })
        .map(|widget| {
            let path: Vec<String> = std::iter::successors(Some(widget.clone()), WidgetExt::parent)
                .take(6)
                .map(|widget| format!("{}{:?}", widget.type_().name(), widget.css_classes()))
                .collect();
            path.join(" < ")
        })
        .collect();
    assert_eq!(outside, Vec::<String>::new(), "controls in no stop");

    let mut pointer = Pointer::connect();
    let places = test.window.sidebar().list().clone();
    places.child_focus(gtk::DirectionType::TabForward);
    assert_eq!(test.window.focused_stop(), Some(Stop::Places));
    test.window.set_focus_visible(true);
    wait_for_frames(&test.window, 3);
    let mut stops = Vec::new();
    while test.window.focused_stop() != Some(Stop::Pane(test.window.active_side())) {
        assert!(stops.len() < 30, "Tab reaches the file list: {stops:?}");
        tab_and_see_the_ring(&test, &mut pointer, false);
        stops.push(test.window.focused_stop().expect("every control is in a stop"));
    }
    stops.dedup();
    assert_eq!(
        stops,
        [
            Stop::SidebarResizer,
            Stop::NetworkInfoBar,
            Stop::SearchStrip,
            Stop::Pane(test.window.active_side()),
        ]
    );

    // A control of the strip the keyboard was put on (as a click does)
    // goes on to the next stop, not back to the address bar.
    let clear = descendants::<gtk::Button>(test.window.search_strip())
        .into_iter()
        .find(|button| button.has_css_class("search-clear") && !button.is::<gtk::ToggleButton>())
        .expect("the strip's Clear button");
    test.window
        .address_bar()
        .child_focus(gtk::DirectionType::TabForward);
    assert!(clear.grab_focus(), "the Clear button takes the keyboard");
    assert_eq!(test.window.focused_stop(), Some(Stop::SearchStrip));
    wait_for_frames(&test.window, 2);
    tab_and_see_the_ring(&test, &mut pointer, false);
    assert_eq!(
        test.window.focused_stop(),
        Some(Stop::Pane(test.window.active_side())),
        "Tab from the strip's last control goes into the file list, not to the address bar"
    );
}

/// While "Working on it..." hides the rows of a slow location, the list
/// keeps the keyboard with no item to ring, so the note shows where the
/// keyboard is, as "This folder is empty." does.
///
/// parity: ACC-016, VIEW-068
#[gtk::test]
fn the_keyboard_on_a_list_that_is_opening_rings_its_note() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the folder");
    let pane = test.window.folder_pane();
    let ringed = || {
        pane.parts_overlay()
            .is_some_and(|overlay| overlay.has_css_class("keyboard-on-empty-list"))
    };
    test.window.set_focus_visible(true);
    pane.focus_view();
    settle();
    assert!(!ringed(), "the item draws the ring while the rows show");

    pane.show_working_note(true);
    settle();
    assert!(pane.view_has_focus(), "the list keeps the keyboard");
    assert!(ringed(), "the note shows where the keyboard is");

    pane.show_empty_note(false);
    pane.hide_rows(false);
    settle();
    assert!(!ringed(), "the ring goes with the note");
}

/// In a folder scrolled down with nothing selected, the keyboard entering
/// the icon view lands on a tile in view, which draws its ring, not on
/// the first tile out of view; a selected tile out of view is scrolled
/// into view.
///
/// parity: ACC-016
#[gtk::test]
fn the_keyboard_entering_a_scrolled_list_lands_on_an_item_in_view() {
    let fixture = Fixture::with_files(300);
    let test = TestWindow::open(&fixture.uri());
    test.activate("view", Some("large"));
    test.wait_for_listing("the folder");
    test.window.present();
    wait_for_frames(&test.window, 3);
    let pane = test.window.folder_pane();
    let grid = pane.icon_view().grid().clone();
    let scroller = grid
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_downcast::<gtk::ScrolledWindow>()
        .expect("the tiles scroll");
    let adjustment = scroller.vadjustment();
    adjustment.set_value(adjustment.upper() / 2.0);
    wait_for_frames(&test.window, 3);
    let shown = pane.positions_shown();
    assert!(!shown.contains(&0), "the first tile is out of view: {shown:?}");

    test.window.set_focus_visible(true);
    grid.grab_focus();
    pane.focus_an_item();
    settle();
    let focused_at = pane.focused_position().expect("a tile has the keyboard");
    assert!(
        pane.positions_shown().contains(&focused_at),
        "tile {focused_at} is in view"
    );

    test.window
        .address_bar()
        .child_focus(gtk::DirectionType::TabForward);
    test.window.folder_model().select_only(0);
    // No tile had the keyboard in a new view of the same items.
    test.activate("view", Some("details"));
    test.activate("view", Some("large"));
    wait_for_frames(&test.window, 3);
    adjustment.set_value(adjustment.upper() / 2.0);
    wait_for_frames(&test.window, 3);
    pane.icon_view().grid().grab_focus();
    pane.focus_an_item();
    wait_for_frames(&test.window, 3);
    assert_eq!(
        pane.focused_position(),
        Some(0),
        "the selected tile has the keyboard"
    );
    assert!(pane.positions_shown().contains(&0), "and is scrolled into view");
}

#[gtk::test]
fn backspace_goes_back_from_chrome_and_landing_pages_but_not_text_fields() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");
    test.window
        .navigate(&fixture.uri_of("Documents"))
        .expect("subfolder");
    test.wait_for_listing("Documents");

    // In a text field (search box), Backspace belongs to the entry, not history.
    test.window.search_box().entry().grab_focus();
    assert!(!press_after_focus(&test, gdk::Key::BackSpace));
    assert_eq!(test.window.current_uri(), Some(fixture.uri_of("Documents")));

    // On a chrome control (Refresh button), Backspace goes back.
    let refresh = refresh_button(&test);
    assert!(refresh.grab_focus());
    assert!(press_after_focus(&test, gdk::Key::BackSpace));
    test.wait_for_listing("back to root");
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));

    // On a landing page (This PC) with no folder view focused, Backspace goes back.
    test.window.navigate("This PC").expect("This PC");
    settle();
    assert!(press_after_focus(&test, gdk::Key::BackSpace));
    test.wait_for_listing("back from This PC");
    assert_eq!(test.window.current_uri(), Some(fixture.uri()));
}

#[gtk::test]
fn enter_and_arrows_work_when_focus_is_on_the_list_container() {
    let fixture = Fixture::standard();
    let test = TestWindow::open(&fixture.uri());
    test.wait_for_listing("the first folder");
    test.activate("view", Some("large"));
    wait_for_frames(&test.window, 2);

    let pane = test.window.folder_pane();
    let grid = pane.icon_view().grid().clone();
    // Focus the grid container itself (no item selected or focused).
    pane.model().select_none();
    grid.grab_focus();
    settle();

    // Send Down through the view's capture-phase key controller.
    let send_key = |widget: &gtk::Widget, key: gdk::Key| -> bool {
        let no_keycode = 0_u32;
        let none = gdk::ModifierType::empty();
        let controllers: Vec<gtk::EventControllerKey> = widget
            .observe_controllers()
            .iter::<glib::Object>()
            .filter_map(Result::ok)
            .filter_map(|c| c.downcast::<gtk::EventControllerKey>().ok())
            .filter(|c| c.propagation_phase() == gtk::PropagationPhase::Capture)
            .collect();
        controllers
            .iter()
            .any(|c| c.emit_by_name::<bool>("key-pressed", &[&key.into_glib(), &no_keycode, &none]))
    };

    assert!(send_key(grid.upcast_ref(), gdk::Key::Down));
    settle();
    assert_eq!(
        pane.model().first_selected(),
        Some(0),
        "Down from an unfocused container selects the first item"
    );

    // Select the Documents folder, leave focus on the container, and press Return.
    test.select_named("Documents");
    grid.grab_focus();
    settle();
    assert!(send_key(grid.upcast_ref(), gdk::Key::Return));
    wait_until("Documents opened via Return", || {
        test.window.current_uri() == Some(fixture.uri_of("Documents"))
    });
}
