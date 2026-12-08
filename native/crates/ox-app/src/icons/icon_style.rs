// SPDX-License-Identifier: AGPL-3.0-only
use std::cell::RefCell;

use gtk::prelude::*;
use gtk::{gdk, gio};
use ox_core::icon_packs;
use ox_core::settings::IconThemeChoice;

thread_local! {
    static ACTIVE: RefCell<Option<(IconThemeChoice, gdk::Display, gtk::IconTheme)>> = const { RefCell::new(None) };
}

pub(crate) fn available(display: &gdk::Display, choice: IconThemeChoice) -> bool {
    let Some(pack) = icon_packs::pack(choice) else {
        return true;
    };
    let desktop = gtk::IconTheme::for_display(display);
    pack.directory().join(pack.name).join("index.theme").is_file()
        || desktop
            .search_path()
            .iter()
            .any(|path| path.join(pack.name).join("index.theme").is_file())
}

pub(super) fn theme(display: &gdk::Display, choice: IconThemeChoice) -> Option<gtk::IconTheme> {
    let pack = icon_packs::pack(choice)?;
    ACTIVE.with_borrow_mut(|active| {
        if let Some((shown, on_display, theme)) = active {
            if *shown == choice && on_display == display {
                return Some(theme.clone());
            }
        }
        if !available(display, choice) {
            return None;
        }
        let desktop = gtk::IconTheme::for_display(display);
        let theme = gtk::IconTheme::new();
        theme.set_search_path(
            &desktop
                .search_path()
                .iter()
                .map(std::path::PathBuf::as_path)
                .collect::<Vec<_>>(),
        );
        theme.add_search_path(pack.directory());
        theme.set_theme_name(Some(pack.name));
        *active = Some((choice, display.clone(), theme.clone()));
        Some(theme)
    })
}

/// Looks up up to three representative icons (`folder`, `text-x-generic`,
/// `image-x-generic`) from `choice` when that icon theme is installed on
/// `display`, for the Settings visual icon theme cards.
pub(crate) fn preview_icons(
    display: &gdk::Display,
    choice: IconThemeChoice,
    size: i32,
) -> Vec<gtk::IconPaintable> {
    let icon_theme = match choice {
        IconThemeChoice::Desktop => gtk::IconTheme::for_display(display),
        _ => {
            if !available(display, choice) {
                return Vec::new();
            }
            let Some(pack) = icon_packs::pack(choice) else {
                return Vec::new();
            };
            let desktop = gtk::IconTheme::for_display(display);
            let custom = gtk::IconTheme::new();
            custom.set_search_path(
                &desktop
                    .search_path()
                    .iter()
                    .map(std::path::PathBuf::as_path)
                    .collect::<Vec<_>>(),
            );
            custom.add_search_path(pack.directory());
            custom.set_theme_name(Some(pack.name));
            custom
        }
    };
    ["folder", "text-x-generic", "image-x-generic"]
        .into_iter()
        .filter(|name| icon_theme.has_icon(name))
        .map(|name| {
            icon_theme.lookup_icon(
                name,
                &[],
                size,
                1,
                gtk::TextDirection::Ltr,
                gtk::IconLookupFlags::empty(),
            )
        })
        .collect()
}

pub(super) fn lookup(
    theme: &gtk::IconTheme,
    icon: &gio::Icon,
    widget: &impl IsA<gtk::Widget>,
    size: i32,
) -> Option<gtk::IconPaintable> {
    theme.has_gicon(icon).then(|| {
        theme.lookup_by_gicon(
            icon,
            size,
            widget.scale_factor().max(1),
            widget.direction(),
            gtk::IconLookupFlags::empty(),
        )
    })
}
