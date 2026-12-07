// SPDX-License-Identifier: AGPL-3.0-only
//! Mounted drive folders in the navigation pane.

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use ox_core::location::file_uri;

use super::sidebar::section_chevron;
use crate::test_support::harness::{descendants, wait_until, Fixture, TestWindow};
use crate::test_support::mounted_volume;
use crate::volumes::VolumeKind;

pub(super) fn open_with_drive(fixture: &Fixture) -> TestWindow {
    let test = TestWindow::open(ox_core::location::PC_URI);
    test.window.imp().volumes.replace(vec![mounted_volume(
        "Fixture drive",
        &fixture.uri(),
        VolumeKind::Drive,
    )]);
    test.window.render_places();
    test
}

/// parity: SIDE-028
#[gtk::test]
fn drive_folders_expand_in_the_same_sidebar_list() {
    let fixture = Fixture::standard();
    std::fs::create_dir(fixture.path("Documents/Reports")).unwrap();
    std::fs::create_dir(fixture.path("Documents/ZArchive")).unwrap();
    std::fs::create_dir_all(fixture.path("Documents/ZArchive/Year")).unwrap();
    std::fs::write(fixture.path("Documents/Reports/report.txt"), b"fixture").unwrap();
    let test = open_with_drive(&fixture);
    let sidebar = test.window.sidebar();
    assert!(descendants::<gtk::Paned>(sidebar).is_empty());

    wait_until("an arrow on the drive with folders", || {
        section_chevron(&test, "Fixture drive").is_visible()
    });
    assert!(!sidebar.labels().iter().any(|label| label == "Reports"));
    section_chevron(&test, "Fixture drive").emit_clicked();
    wait_until("the drive's folders", || {
        let labels = sidebar.labels();
        labels
            .iter()
            .position(|label| label == "Fixture drive")
            .is_some_and(|drive| labels.get(drive + 1).is_some_and(|label| label == "Documents"))
    });
    let first_child = sidebar
        .labels()
        .iter()
        .position(|label| label == "Fixture drive")
        .unwrap()
        + 1;
    // Known folders may share a name with folders on the fixture drive.
    let folders = sidebar.labels();
    let next = first_child
        + folders[first_child..]
            .iter()
            .position(|label| label == "Documents")
            .unwrap();
    let documents = sidebar.row_widget_at(next).unwrap();
    assert!(documents.has_css_class("branch"));
    assert!(sidebar.activate_row_at(next));
    wait_until("navigation to Documents", || {
        test.window.current_uri().as_deref() == Some(fixture.uri_of("Documents").as_str())
    });
    wait_until("the new folder's branch", || {
        sidebar.labels().contains(&"Reports".to_owned())
    });
    wait_until("an arrow on the folder that has a subfolder", || {
        section_chevron(&test, "ZArchive").is_visible()
    });
    assert!(
        !section_chevron(&test, "Reports").is_visible(),
        "a folder with only files has no arrow"
    );
    assert!(super::sidebar::activate_named(&test, "Reports"));
    wait_until("navigation to Reports", || {
        test.window.current_uri().as_deref() == Some(file_uri(&fixture.path("Documents/Reports")).as_str())
    });

    section_chevron(&test, "Fixture drive").emit_clicked();
    assert!(!sidebar.labels().contains(&"Reports".to_owned()));
    assert_eq!(sidebar.selected_label().as_deref(), Some("Fixture drive"));
}

#[gtk::test]
fn large_branches_recycle_rows_and_keep_later_places_addressable() {
    let fixture = Fixture::empty();
    for index in 0..500 {
        std::fs::create_dir(fixture.path(&format!("Folder {index:03}"))).unwrap();
    }
    let test = open_with_drive(&fixture);
    let sidebar = test.window.sidebar();
    let expander = || section_chevron(&test, "Fixture drive");
    wait_until("the drive can expand", || expander().is_visible());
    expander().emit_clicked();
    wait_until("the branch is expanded", || {
        sidebar.labels_shown().iter().any(|label| label == "Folder 499")
    });
    crate::test_support::harness::wait_for_frames(&test.window, 2);
    assert!(sidebar.realized_rows().len() < 500);

    let last = fixture.uri_of("Folder 499");
    sidebar.select(&last);
    assert_eq!(sidebar.selected_label().as_deref(), Some("Folder 499"));
    assert!(super::sidebar::activate_named(&test, "Network"));
    wait_until("Network opens after the large branch", || {
        test.window.current_uri().as_deref() == Some(crate::locations::Page::Network.uri())
    });

    let drive = sidebar
        .labels()
        .iter()
        .position(|label| label == "Fixture drive")
        .unwrap();
    sidebar.focus_entry(drive);
    wait_until("the drive is realized", || sidebar.row_widget_at(drive).is_some());
    expander().emit_clicked();
    assert!(!sidebar.labels_shown().iter().any(|label| label == "Folder 499"));
    assert_eq!(sidebar.selected_label().as_deref(), Some("Network"));
}

#[gtk::test]
fn folded_drives_stay_folded_until_explicitly_opened() {
    let fixture = Fixture::empty();
    std::fs::create_dir_all(fixture.path("Projects/Reports/Archive")).unwrap();
    let test = open_with_drive(&fixture);
    let sidebar = test.window.sidebar();
    wait_until("drive chevron", || {
        section_chevron(&test, "Fixture drive").is_visible()
    });

    test.window.navigate(&fixture.uri_of("Projects/Reports")).unwrap();
    test.wait_for_listing("Reports opens in the file view");
    assert!(!sidebar.labels_shown().contains(&"Reports".to_owned()));
    assert_eq!(sidebar.selected_label().as_deref(), Some("Fixture drive"));

    section_chevron(&test, "Fixture drive").emit_clicked();
    wait_until("the drive reveals Reports", || {
        sidebar.selected_label().as_deref() == Some("Reports")
    });
    assert_eq!(
        test.window.current_uri(),
        Some(fixture.uri_of("Projects/Reports"))
    );

    section_chevron(&test, "Fixture drive").emit_clicked();
    test.window
        .navigate(&fixture.uri_of("Projects/Reports/Archive"))
        .unwrap();
    test.wait_for_listing("Archive opens in the file view");
    assert!(!sidebar.labels_shown().contains(&"Archive".to_owned()));
    assert_eq!(sidebar.selected_label().as_deref(), Some("Fixture drive"));
}

#[gtk::test]
fn reopening_this_pc_reveals_the_current_drive_path() {
    let fixture = Fixture::empty();
    std::fs::create_dir_all(fixture.path("Projects/Reports")).unwrap();
    let test = open_with_drive(&fixture);
    let sidebar = test.window.sidebar();
    section_chevron(&test, "This PC").emit_clicked();

    test.window.navigate(&fixture.uri_of("Projects/Reports")).unwrap();
    test.wait_for_listing("Reports opens while This PC is folded");
    assert!(!sidebar.labels_shown().contains(&"Fixture drive".to_owned()));
    assert_eq!(sidebar.selected_label().as_deref(), Some("This PC"));

    section_chevron(&test, "This PC").emit_clicked();
    wait_until("This PC reveals Reports", || {
        sidebar.selected_label().as_deref() == Some("Reports")
    });
    assert_eq!(
        test.window.current_uri(),
        Some(fixture.uri_of("Projects/Reports"))
    );
}

#[gtk::test]
fn alternating_tabs_on_two_drives_keeps_the_window_and_folder_branches() {
    let first = Fixture::standard();
    let second = Fixture::standard();
    std::fs::create_dir_all(first.path("Documents/First folder/Inside first")).unwrap();
    std::fs::create_dir_all(second.path("Documents/Second folder/Inside second")).unwrap();
    let test = open_with_drive(&first);
    let window = &test.window;
    window
        .imp()
        .volumes
        .borrow_mut()
        .push(mounted_volume("Second drive", &second.uri(), VolumeKind::Drive));
    window.render_places();
    let first_uri = file_uri(&first.path("Documents/First folder"));
    let second_uri = file_uri(&second.path("Documents/Second folder"));
    wait_until("first and second drive chevrons", || {
        section_chevron(&test, "Fixture drive").is_visible()
            && section_chevron(&test, "Second drive").is_visible()
    });
    section_chevron(&test, "Fixture drive").emit_clicked();
    window.navigate(&first_uri).unwrap();
    test.wait_for_listing("first drive folder");
    window.add_tab(&second_uri).unwrap();
    test.wait_for_listing("second drive folder");
    assert!(!window
        .sidebar()
        .labels_shown()
        .contains(&"Second folder".to_owned()));
    section_chevron(&test, "Second drive").emit_clicked();
    for _ in 0..30 {
        test.activate("previous-tab", None);
        assert_eq!(window.current_uri().as_deref(), Some(first_uri.as_str()));
        test.activate("next-tab", None);
        assert_eq!(window.current_uri().as_deref(), Some(second_uri.as_str()));
        crate::test_support::harness::settle();
    }
    wait_until("the paths in both drives", || {
        let labels = window.sidebar().labels();
        labels.iter().any(|label| label == "Inside first")
            && labels.iter().any(|label| label == "Inside second")
    });
    assert!(window.is_mapped());
}

#[gtk::test]
fn opening_a_drive_root_keeps_it_folded() {
    let fixture = Fixture::standard();
    let test = open_with_drive(&fixture);
    test.window.navigate(&fixture.uri()).expect("drive root");
    wait_until("drive chevron", || {
        section_chevron(&test, "Fixture drive").is_visible()
    });
    assert_eq!(
        section_chevron(&test, "Fixture drive").tooltip_text().as_deref(),
        Some("Expand Fixture drive")
    );
}
