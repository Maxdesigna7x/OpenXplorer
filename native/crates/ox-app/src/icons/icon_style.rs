// SPDX-License-Identifier: AGPL-3.0-only
use std::cell::RefCell;
use std::collections::HashMap;

use gtk::prelude::*;
use gtk::{gdk, gio, graphene};
use ox_core::icon_packs;
use ox_core::settings::IconThemeChoice;

type TintKey = (gtk::IconPaintable, i32, u32, bool);

thread_local! {
    static TINTED: RefCell<HashMap<TintKey, gdk::Paintable>> = RefCell::new(HashMap::new());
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

/// Recolor the existing art while preserving its alpha, including the outline.
pub(super) fn tint(icon: &gtk::IconPaintable, size: i32, rgb: u32, flat: bool) -> Option<gdk::Paintable> {
    let key = (icon.clone(), size, rgb, flat);
    if let Some(paintable) = TINTED.with_borrow(|cache| cache.get(&key).cloned()) {
        return Some(paintable);
    }
    let [_, r, g, b] = rgb.to_be_bytes();
    let [r, g, b] = [r, g, b].map(|channel| f32::from(channel) / 255.0);
    let shade = if flat { 0.0 } else { 0.4 };
    let matrix = graphene::Matrix::from_float([
        r * 0.2126 * shade,
        g * 0.2126 * shade,
        b * 0.2126 * shade,
        0.0,
        r * 0.7152 * shade,
        g * 0.7152 * shade,
        b * 0.7152 * shade,
        0.0,
        r * 0.0722 * shade,
        g * 0.0722 * shade,
        b * 0.0722 * shade,
        0.0,
        0.0,
        0.0,
        0.0,
        1.0,
    ]);
    let base = 1.0 - shade;
    let snapshot = gtk::Snapshot::new();
    snapshot.push_color_matrix(&matrix, &graphene::Vec4::new(r * base, g * base, b * base, 0.0));
    let pixels = f64::from(size);
    icon.snapshot(&snapshot, pixels, pixels);
    snapshot.pop();
    let pixels = f32::from(i16::try_from(size).ok()?);
    let paintable = snapshot.to_paintable(Some(&graphene::Size::new(pixels, pixels)))?;
    TINTED.with_borrow_mut(|cache| {
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key, paintable.clone());
    });
    Some(paintable)
}
