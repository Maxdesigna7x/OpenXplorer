// SPDX-License-Identifier: AGPL-3.0-only
//! Compact visual diagrams for hover info popovers in Settings.
//!
//! Each helper builds a small, theme-aware illustration using plain GTK
//! widgets styled by `resources/skin/settings.css`, so users can see what a
//! visual toggle or layout option changes just by hovering its ⓘ button.

use gtk::prelude::*;
use ox_core::i18n::gettext;

/// Side-by-side typography specimen: Segoe UI vs the desktop interface font.
pub(super) fn desktop_font_preview(desktop_family: Option<&str>) -> gtk::Box {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .homogeneous(true)
        .css_classes(["visual-compare"])
        .build();

    let windows = specimen_card("Aa", "Segoe UI", "visual-font-windows");
    let desktop_name = desktop_family.unwrap_or("System");
    let desktop = specimen_card("Aa", desktop_name, "visual-font-desktop");
    if let Some(family) = desktop_family {
        let quoted = family.replace(['\\', '"'], "");
        let provider = gtk::CssProvider::new();
        provider.load_from_string(&format!(
            ".visual-font-desktop {{ font-family: \"{quoted}\", sans-serif; }}"
        ));
        #[allow(deprecated, reason = "Per-widget specimen preview")]
        desktop
            .style_context()
            .add_provider(&provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 10);
    }
    row.append(&windows);
    row.append(&desktop);
    row
}

fn specimen_card(sample: &str, caption: &str, font_class: &str) -> gtk::Box {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(3)
        .halign(gtk::Align::Fill)
        .css_classes(["visual-card"])
        .build();
    let glyph = gtk::Label::builder()
        .label(sample)
        .css_classes(["visual-specimen", font_class])
        .build();
    let label = gtk::Label::builder()
        .label(caption)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .css_classes(["visual-caption"])
        .build();
    card.append(&glyph);
    card.append(&label);
    card
}

/// Normal vs Compact row density comparison.
pub(super) fn compact_view_preview() -> gtk::Box {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .homogeneous(true)
        .css_classes(["visual-compare"])
        .build();
    row.append(&density_column(&gettext("Normal"), 3, "visual-rows-normal"));
    row.append(&density_column(&gettext("Compact"), 5, "visual-rows-compact"));
    row
}

fn density_column(title: &str, count: usize, class: &str) -> gtk::Box {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .css_classes(["visual-card"])
        .build();
    let list = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(if count > 3 { 2 } else { 5 })
        .css_classes([class])
        .build();
    for i in 0..count {
        let bar = gtk::Box::builder()
            .css_classes(if i == 0 {
                vec!["visual-row-bar", "accent"]
            } else {
                vec!["visual-row-bar"]
            })
            .build();
        list.append(&bar);
    }
    card.append(&list);
    card.append(
        &gtk::Label::builder()
            .label(title)
            .css_classes(["visual-caption"])
            .build(),
    );
    card
}

/// Mini sidebar showing expand arrows hidden until hovered.
pub(super) fn expand_arrows_preview() -> gtk::Box {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .homogeneous(true)
        .css_classes(["visual-compare"])
        .build();
    row.append(&sidebar_arrows_card(&gettext("Idle"), false));
    row.append(&sidebar_arrows_card(&gettext("Hovered"), true));
    row
}

fn sidebar_arrows_card(caption: &str, show_arrows: bool) -> gtk::Box {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .css_classes(["visual-card"])
        .build();
    for (i, indent) in [0, 8, 8].into_iter().enumerate() {
        let line = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(4)
            .margin_start(indent)
            .build();
        let arrow = gtk::Label::builder()
            .label(if i == 0 { "▾" } else { "▸" })
            .css_classes(if show_arrows {
                vec!["visual-arrow", "shown"]
            } else {
                vec!["visual-arrow", "hidden"]
            })
            .build();
        let bar = gtk::Box::builder()
            .hexpand(true)
            .valign(gtk::Align::Center)
            .css_classes(if i == 0 {
                vec!["visual-row-bar", "accent"]
            } else {
                vec!["visual-row-bar"]
            })
            .build();
        line.append(&arrow);
        line.append(&bar);
        card.append(&line);
    }
    card.append(
        &gtk::Label::builder()
            .label(caption)
            .css_classes(["visual-caption"])
            .build(),
    );
    card
}

/// Mini sidebar showing extra items + drive capacity meter bar.
pub(super) fn more_sidebar_items_preview() -> gtk::Box {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(5)
        .css_classes(["visual-card"])
        .build();
    for label_text in ["Recent files", "Recycle Bin"] {
        let row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .build();
        row.append(&gtk::Box::builder().css_classes(["visual-dot"]).build());
        row.append(
            &gtk::Label::builder()
                .label(label_text)
                .xalign(0.0)
                .css_classes(["visual-mini-text"])
                .build(),
        );
        card.append(&row);
    }
    let drive = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .build();
    drive.append(
        &gtk::Label::builder()
            .label("Local Disk (C:)")
            .xalign(0.0)
            .css_classes(["visual-mini-text"])
            .build(),
    );
    let track = gtk::Box::builder().css_classes(["visual-meter-track"]).build();
    let fill = gtk::Box::builder()
        .width_request(86)
        .css_classes(["visual-meter-fill"])
        .build();
    track.append(&fill);
    drive.append(&track);
    card.append(&drive);
    card
}

/// Mini context menu comparing Windows 10 classic list vs Windows 11 action strip.
pub(super) fn context_menu_preview() -> gtk::Box {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .homogeneous(true)
        .css_classes(["visual-compare"])
        .build();

    let win10 = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .css_classes(["visual-card"])
        .build();
    for i in 0..4 {
        win10.append(
            &gtk::Box::builder()
                .css_classes(if i == 1 {
                    vec!["visual-row-bar", "accent"]
                } else {
                    vec!["visual-row-bar"]
                })
                .build(),
        );
    }
    win10.append(
        &gtk::Label::builder()
            .label("Win 10")
            .css_classes(["visual-caption"])
            .build(),
    );

    let win11 = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .css_classes(["visual-card"])
        .build();
    let strip = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .homogeneous(true)
        .build();
    for _ in 0..4 {
        strip.append(&gtk::Box::builder().css_classes(["visual-action-chip"]).build());
    }
    win11.append(&strip);
    for _ in 0..2 {
        win11.append(&gtk::Box::builder().css_classes(["visual-row-bar"]).build());
    }
    win11.append(
        &gtk::Label::builder()
            .label("Win 11")
            .css_classes(["visual-caption"])
            .build(),
    );

    row.append(&win10);
    row.append(&win11);
    row
}

/// Mini split-view dual pane diagram.
pub(super) fn split_view_preview() -> gtk::Box {
    let frame = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .homogeneous(true)
        .css_classes(["visual-card"])
        .build();
    for active in [true, false] {
        let pane = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .css_classes(if active {
                vec!["visual-pane", "active"]
            } else {
                vec!["visual-pane"]
            })
            .build();
        for _ in 0..3 {
            pane.append(&gtk::Box::builder().css_classes(["visual-row-bar"]).build());
        }
        frame.append(&pane);
    }
    frame
}

/// Mini address bar diagram: breadcrumbs vs full path text.
pub(super) fn address_bar_preview(full_path: bool) -> gtk::Box {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .css_classes(["visual-card", "visual-address"])
        .build();
    if full_path {
        card.append(
            &gtk::Label::builder()
                .label("/home/user/Documents")
                .xalign(0.0)
                .css_classes(["visual-mini-text", "mono"])
                .build(),
        );
    } else {
        for (i, crumb) in ["Home", "›", "Documents"].into_iter().enumerate() {
            card.append(
                &gtk::Label::builder()
                    .label(crumb)
                    .css_classes(if i % 2 == 0 {
                        vec!["visual-crumb"]
                    } else {
                        vec!["visual-arrow", "shown"]
                    })
                    .build(),
            );
        }
    }
    card
}

/// Mini item checkbox preview.
pub(super) fn item_checkbox_preview() -> gtk::Box {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::Center)
        .css_classes(["visual-card"])
        .build();
    for checked in [true, false, true] {
        let tile = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(3)
            .css_classes(if checked {
                vec!["visual-mini-tile", "selected"]
            } else {
                vec!["visual-mini-tile"]
            })
            .build();
        let check = gtk::Label::builder()
            .label(if checked { "✓" } else { "" })
            .halign(gtk::Align::Start)
            .css_classes(if checked {
                vec!["visual-check", "checked"]
            } else {
                vec!["visual-check"]
            })
            .build();
        let icon = gtk::Box::builder()
            .halign(gtk::Align::Center)
            .css_classes(["visual-folder-glyph"])
            .build();
        tile.append(&check);
        tile.append(&icon);
        row.append(&tile);
    }
    row
}

/// Mini expandable folders in Details view diagram.
pub(super) fn expandable_folders_preview() -> gtk::Box {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .css_classes(["visual-card"])
        .build();
    for (indent, text) in [(0, "▾ Projects"), (14, "▸ App"), (14, "  README.md")] {
        card.append(
            &gtk::Label::builder()
                .label(text)
                .xalign(0.0)
                .margin_start(indent)
                .css_classes(["visual-mini-text"])
                .build(),
        );
    }
    card
}

/// Mini search filter bar diagram.
pub(super) fn search_filter_bar_preview() -> gtk::Box {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(5)
        .css_classes(["visual-card"])
        .build();
    let chips = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .build();
    for chip in ["Kind ▾", "Date ▾", "Size ▾"] {
        chips.append(
            &gtk::Label::builder()
                .label(chip)
                .css_classes(["visual-crumb"])
                .build(),
        );
    }
    card.append(&chips);
    card.append(&gtk::Box::builder().css_classes(["visual-row-bar"]).build());
    card
}

/// Mini Home Quick Access vs Home folder diagram.
pub(super) fn home_quick_access_preview() -> gtk::Box {
    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(5)
        .css_classes(["visual-card"])
        .build();
    let tiles = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(5)
        .homogeneous(true)
        .build();
    for _ in 0..3 {
        tiles.append(&gtk::Box::builder().css_classes(["visual-action-chip"]).build());
    }
    card.append(&tiles);
    card.append(
        &gtk::Box::builder()
            .css_classes(["visual-row-bar", "accent"])
            .build(),
    );
    card.append(&gtk::Box::builder().css_classes(["visual-row-bar"]).build());
    card
}
