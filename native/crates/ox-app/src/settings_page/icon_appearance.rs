// SPDX-License-Identifier: AGPL-3.0-only
//! Icon theme cards and clickable folder-color swatch circles.

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use ox_core::i18n::{format_message, gettext};
use ox_core::icon_packs;
use ox_core::settings::{AppearanceChange, IconOptions, IconThemeChoice, PreferencesUpdate};

use super::group::SettingsGroup;
use super::row::{ControlName, RowLayout, SettingRow};
use super::search::RowText;
use super::SettingsPage;
use crate::i18n::message_id;
use crate::icons::icon_style;

struct IconThemeCardSpec {
    choice: IconThemeChoice,
    title: &'static str,
    subtitle: &'static str,
    css_class: &'static str,
}

const THEMES: [IconThemeCardSpec; 4] = [
    IconThemeCardSpec {
        choice: IconThemeChoice::Desktop,
        title: message_id("System icon theme"),
        subtitle: message_id("Desktop default"),
        css_class: "system-icons",
    },
    IconThemeCardSpec {
        choice: IconThemeChoice::PapirusDark,
        title: "Papirus Dark",
        subtitle: message_id("Clean flat"),
        css_class: "papirus-icons",
    },
    IconThemeCardSpec {
        choice: IconThemeChoice::Numix,
        title: "Numix",
        subtitle: message_id("Warm minimal"),
        css_class: "numix-icons",
    },
    IconThemeCardSpec {
        choice: IconThemeChoice::FlatRemix,
        title: "Flat Remix Blue",
        subtitle: message_id("Modern blue"),
        css_class: "flat-remix-icons",
    },
];

const COLORS: [(&str, u32); 9] = [
    (message_id("Yellow"), 0xff_cb42),
    (message_id("Blue"), 0x2e_90fa),
    (message_id("Green"), 0x16_a34a),
    (message_id("Red"), 0xef_4444),
    (message_id("Orange"), 0xf9_7316),
    (message_id("Purple"), 0x8b_5cf6),
    (message_id("White"), 0xff_ffff),
    (message_id("Gray"), 0x6b_7280),
    (message_id("Black"), 0x27_272a),
];

const CHOSEN_CLASS: &str = "chosen";

pub(super) fn build(page: &SettingsPage) -> SettingsGroup {
    let group = SettingsGroup::new(&gettext("Icons & folders"));
    group.add_row(&icon_theme_cards_row(page));
    group.add_row(&color_swatches_row(page, false));
    group.add_row(&color_swatches_row(page, true));
    group
}

fn save(page: &SettingsPage, change: AppearanceChange) {
    page.save_preferences(PreferencesUpdate {
        appearance_change: Some(change),
        ..PreferencesUpdate::default()
    });
}

/// Visual icon-theme cards in a responsive grid.
fn icon_theme_cards_row(page: &SettingsPage) -> SettingRow {
    let row = SettingRow::new(RowText {
        title: message_id("Icon theme"),
        description: message_id(
            "Choose the icon pack used for folders and files. Extra packs are downloaded on demand.",
        ),
        keywords: "system icon theme papirus dark numix flat remix blue icons theme pack download folders",
    });

    let grid = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(4)
        .min_children_per_line(2)
        .column_spacing(12)
        .row_spacing(12)
        .homogeneous(true)
        .css_classes(["icon-theme-cards"])
        .build();

    let mut first_radio: Option<gtk::CheckButton> = None;
    for spec in &THEMES {
        let (card, radio) = build_icon_theme_card(page, spec, first_radio.as_ref());
        let child = gtk::FlowBoxChild::builder().child(&card).focusable(false).build();
        grid.append(&child);
        first_radio.get_or_insert(radio);
    }

    row.add_control(&grid, ControlName::OwnLabel);
    row.set_roomy_layout(RowLayout::ControlsBelow);
    row
}

fn build_icon_theme_card(
    page: &SettingsPage,
    spec: &IconThemeCardSpec,
    first: Option<&gtk::CheckButton>,
) -> (gtk::Box, gtk::CheckButton) {
    let choice = spec.choice;
    let pack = icon_packs::pack(choice);

    let card = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .css_classes(["icon-theme-card", spec.css_class])
        .build();

    let preview_stage = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .halign(gtk::Align::Fill)
        .valign(gtk::Align::Center)
        .css_classes(["icon-theme-preview"])
        .build();
    populate_preview_stage(&preview_stage, choice);
    card.append(&preview_stage);

    let radio = gtk::CheckButton::builder()
        .label(gettext(spec.title))
        .accessible_role(gtk::AccessibleRole::Radio)
        .css_classes(["theme-radio", "icon-theme-radio"])
        .build();
    radio.set_group(first);

    let subtitle = gtk::Label::builder()
        .label(gettext(spec.subtitle))
        .xalign(0.0)
        .css_classes(["icon-theme-subtitle"])
        .build();

    let footer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .css_classes(["icon-theme-footer"])
        .build();
    footer.append(&radio);
    footer.append(&subtitle);
    card.append(&footer);

    // Clicking anywhere on the preview selects the card when available.
    let click = gtk::GestureClick::new();
    click.connect_released(glib::clone!(
        #[weak]
        radio,
        move |_, _, _, _| {
            if radio.is_sensitive() {
                radio.activate();
            }
        }
    ));
    preview_stage.add_controller(click);

    radio.connect_toggled(glib::clone!(
        #[weak]
        page,
        #[weak]
        card,
        move |radio| {
            if radio.is_active() {
                card.add_css_class(CHOSEN_CLASS);
            } else {
                card.remove_css_class(CHOSEN_CLASS);
            }
            if radio.is_active() && page.is_user_change() {
                save(&page, AppearanceChange::IconTheme(choice));
            }
        }
    ));

    if let Some(pack) = pack {
        add_card_download_controls(page, &footer, &preview_stage, &radio, choice, pack);
    }

    page.follow_preferences(glib::clone!(
        #[weak]
        radio,
        #[weak]
        card,
        move |preferences| {
            let active = preferences.appearance_options.file_icons.theme == choice;
            radio.set_active(active);
            if active {
                card.add_css_class(CHOSEN_CLASS);
            } else {
                card.remove_css_class(CHOSEN_CLASS);
            }
        }
    ));

    (card, radio)
}

/// Renders real icons from the theme when installed, or a signature stylized
/// folder + file preview when the pack has not been downloaded yet.
fn populate_preview_stage(stage: &gtk::Box, choice: IconThemeChoice) {
    while let Some(child) = stage.first_child() {
        stage.remove(&child);
    }
    let icons_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk::Align::Center)
        .hexpand(true)
        .build();

    let display = stage.display();
    let real_icons = icon_style::preview_icons(&display, choice, 32);
    if !real_icons.is_empty() {
        for paintable in real_icons {
            let img = gtk::Image::builder()
                .paintable(&paintable)
                .pixel_size(32)
                .css_classes(["icon-theme-sample"])
                .build();
            icons_box.append(&img);
        }
    } else {
        // Stylized reference preview for downloadable packs before install.
        let folder = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .css_classes(["mock-folder"])
            .build();
        let tab = gtk::Box::builder()
            .halign(gtk::Align::Start)
            .css_classes(["mock-folder-tab"])
            .build();
        let body = gtk::Box::builder().css_classes(["mock-folder-body"]).build();
        folder.append(&tab);
        folder.append(&body);

        let doc = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(3)
            .valign(gtk::Align::Center)
            .css_classes(["mock-doc"])
            .build();
        doc.append(
            &gtk::Box::builder()
                .css_classes(["mock-doc-line", "accent"])
                .build(),
        );
        doc.append(&gtk::Box::builder().css_classes(["mock-doc-line"]).build());
        doc.append(
            &gtk::Box::builder()
                .css_classes(["mock-doc-line", "short"])
                .build(),
        );

        let pic = gtk::Box::builder()
            .valign(gtk::Align::Center)
            .css_classes(["mock-pic"])
            .build();

        icons_box.append(&folder);
        icons_box.append(&doc);
        icons_box.append(&pic);
    }
    stage.append(&icons_box);
}

fn add_card_download_controls(
    page: &SettingsPage,
    footer: &gtk::Box,
    preview_stage: &gtk::Box,
    radio: &gtk::CheckButton,
    choice: IconThemeChoice,
    pack: &'static icon_packs::IconPack,
) {
    let download = gtk::Button::builder()
        .label(gettext("Download"))
        .halign(gtk::Align::Start)
        .css_classes(["bordered", "icon-theme-download"])
        .build();
    let status = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .visible(false)
        .css_classes(["icon-theme-status"])
        .build();
    footer.append(&download);
    footer.append(&status);

    page.follow_preferences(glib::clone!(
        #[weak]
        radio,
        #[weak]
        download,
        move |_| {
            let available = icon_style::available(&radio.display(), choice);
            radio.set_sensitive(available);
            download.set_visible(!available);
        }
    ));

    download.connect_clicked(glib::clone!(
        #[weak]
        page,
        #[weak]
        radio,
        #[weak]
        preview_stage,
        #[weak]
        status,
        move |download| {
            download.set_sensitive(false);
            status.set_label(&gettext("Downloading…"));
            status.set_visible(true);
            let page = page.downgrade();
            let radio = radio.downgrade();
            let preview_stage = preview_stage.downgrade();
            let download = download.downgrade();
            let status = status.downgrade();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || pack.install()).await;
                if let (Some(download), Some(status), Some(radio), Some(preview_stage), Some(page)) = (
                    download.upgrade(),
                    status.upgrade(),
                    radio.upgrade(),
                    preview_stage.upgrade(),
                    page.upgrade(),
                ) {
                    match result {
                        Ok(Ok(())) => {
                            status.set_visible(false);
                            download.set_visible(false);
                            radio.set_sensitive(true);
                            populate_preview_stage(&preview_stage, choice);
                            if radio.is_active() {
                                save(&page, AppearanceChange::IconTheme(choice));
                            } else {
                                radio.set_active(true);
                            }
                        }
                        error => {
                            let error = match error {
                                Ok(Err(error)) => error.to_string(),
                                _ => gettext("The icon download stopped unexpectedly."),
                            };
                            status.set_label(&format_message(
                                "Could not download icons: {error}",
                                &[("error", &error)],
                            ));
                            download.set_sensitive(true);
                        }
                    }
                }
            });
        }
    ));
}

/// Clickable circular color swatches ("bolitas") for folder icons.
fn color_swatches_row(page: &SettingsPage, details: bool) -> SettingRow {
    let row = SettingRow::new(RowText {
        title: if details {
            message_id("Folder color in Details")
        } else {
            message_id("Folder color")
        },
        description: if details {
            message_id("Choose a separate color for folders in the Details view.")
        } else {
            message_id("Color regular folders in the other views and Quick access.")
        },
        keywords: "folder icons color colour custom palette swatches",
    });

    let default_name = gettext(if details {
        "White (default)"
    } else {
        "Theme default"
    });

    let container = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .valign(gtk::Align::Center)
        .css_classes(["color-swatch-row"])
        .build();

    let dots = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk::Align::Center)
        .build();

    let active_label = gtk::Label::builder()
        .xalign(1.0)
        .valign(gtk::Align::Center)
        .css_classes(["color-swatch-name"])
        .build();

    // 1. Default swatch circle
    let default_btn = make_swatch_button(
        &default_name,
        if details { Some(0xff_ffff) } else { None },
        details,
        true,
    );
    default_btn.connect_clicked(glib::clone!(
        #[weak]
        page,
        move |_| save(&page, color_change(details, None))
    ));
    dots.append(&default_btn);

    // 2. Preset color circles
    let mut preset_buttons: Vec<(u32, &'static str, gtk::Button)> = Vec::with_capacity(COLORS.len());
    for &(label, rgb) in &COLORS {
        let translated = gettext(label);
        let btn = make_swatch_button(&translated, Some(rgb), false, false);
        btn.connect_clicked(glib::clone!(
            #[weak]
            page,
            move |_| save(&page, color_change(details, Some(rgb)))
        ));
        dots.append(&btn);
        preset_buttons.push((rgb, label, btn));
    }

    // 3. Custom color circle (+)
    let custom_btn = gtk::Button::builder()
        .tooltip_text(gettext("Custom color…"))
        .valign(gtk::Align::Center)
        .css_classes(["color-dot", "color-dot-custom"])
        .build();
    custom_btn.update_property(&[gtk::accessible::Property::Label(&gettext("Custom color…"))]);
    let custom_glyph = gtk::Label::builder()
        .label("+")
        .css_classes(["color-dot-mark"])
        .build();
    custom_btn.set_child(Some(&custom_glyph));
    let custom_css = gtk::CssProvider::new();
    #[allow(deprecated, reason = "Per-swatch dynamic color styling")]
    custom_btn
        .style_context()
        .add_provider(&custom_css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 10);
    connect_custom_color(page, &custom_btn, details);
    dots.append(&custom_btn);

    container.append(&dots);
    container.append(&active_label);

    // Sync highlighted circle with current preference
    page.follow_preferences(glib::clone!(
        #[weak]
        default_btn,
        #[weak]
        custom_btn,
        #[weak]
        custom_glyph,
        #[weak]
        active_label,
        move |preferences| {
            let color = selected_color(details, preferences.appearance_options.file_icons);
            let is_default = color.is_none();
            set_swatch_selected(
                &default_btn,
                is_default,
                if details { Some(0xff_ffff) } else { None },
            );

            let mut matched_preset: Option<&'static str> = None;
            for &(rgb, label, ref btn) in &preset_buttons {
                let selected = color == Some(rgb);
                set_swatch_selected(btn, selected, Some(rgb));
                if selected {
                    matched_preset = Some(label);
                }
            }

            if let (Some(rgb), None) = (color, matched_preset) {
                custom_css.load_from_string(&format!(
                    "button.color-dot-custom {{ background-image: none; background-color: #{rgb:06X}; }}"
                ));
                custom_btn.add_css_class(CHOSEN_CLASS);
                set_mark_contrast(&custom_glyph, rgb);
                custom_glyph.set_label("✓");
                active_label.set_text(&format!("#{rgb:06X}"));
            } else {
                custom_css.load_from_string("");
                custom_btn.remove_css_class(CHOSEN_CLASS);
                custom_glyph.remove_css_class("dark-mark");
                custom_glyph.remove_css_class("light-mark");
                custom_glyph.set_label("+");
                if let Some(label) = matched_preset {
                    active_label.set_text(&gettext(label));
                } else {
                    active_label.set_text(&default_name);
                }
            }
        }
    ));

    row.add_control(&container, ControlName::RowTitle);
    row
}

fn make_swatch_button(
    tooltip: &str,
    rgb: Option<u32>,
    is_white_default: bool,
    is_default: bool,
) -> gtk::Button {
    let mut classes = vec!["color-dot"];
    if is_default && !is_white_default {
        classes.push("color-dot-default");
    }
    let btn = gtk::Button::builder()
        .tooltip_text(tooltip)
        .valign(gtk::Align::Center)
        .css_classes(classes)
        .build();
    btn.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    let mark = gtk::Label::builder()
        .label("")
        .css_classes(["color-dot-mark"])
        .build();
    btn.set_child(Some(&mark));
    if let Some(rgb) = rgb {
        let provider = gtk::CssProvider::new();
        provider.load_from_string(&format!("button.color-dot {{ background-color: #{rgb:06X}; }}"));
        #[allow(deprecated, reason = "Per-swatch dynamic color styling")]
        btn.style_context()
            .add_provider(&provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 10);
    }
    btn
}

fn set_swatch_selected(btn: &gtk::Button, selected: bool, rgb: Option<u32>) {
    if selected {
        btn.add_css_class(CHOSEN_CLASS);
    } else {
        btn.remove_css_class(CHOSEN_CLASS);
    }
    if let Some(mark) = btn.child().and_downcast::<gtk::Label>() {
        if selected {
            mark.set_label("✓");
            if let Some(rgb) = rgb {
                set_mark_contrast(&mark, rgb);
            } else {
                mark.remove_css_class("dark-mark");
                mark.add_css_class("light-mark");
            }
        } else {
            mark.set_label("");
        }
    }
}

fn set_mark_contrast(label: &gtk::Label, rgb: u32) {
    let [_, r, g, b] = rgb.to_be_bytes();
    let luma = 0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b);
    if luma > 155.0 {
        label.remove_css_class("light-mark");
        label.add_css_class("dark-mark");
    } else {
        label.remove_css_class("dark-mark");
        label.add_css_class("light-mark");
    }
}

fn selected_color(details: bool, options: IconOptions) -> Option<u32> {
    if details {
        options.detail_folder_color
    } else {
        options.folder_color
    }
}

fn color_change(details: bool, color: Option<u32>) -> AppearanceChange {
    if details {
        AppearanceChange::DetailFolderColor(color)
    } else {
        AppearanceChange::FolderColor(color)
    }
}

fn connect_custom_color(page: &SettingsPage, custom: &gtk::Button, details: bool) {
    custom.connect_clicked(glib::clone!(
        #[weak]
        page,
        move |_| {
            let Some(parent) = page.root().and_downcast::<gtk::Window>() else {
                return;
            };
            let initial = selected_color(
                details,
                page.context()
                    .settings_data()
                    .preferences
                    .appearance_options
                    .file_icons,
            )
            .unwrap_or(if details { 0xff_ffff } else { COLORS[0].1 });
            let [_, red, green, blue] = initial.to_be_bytes();
            let initial = gdk::RGBA::new(
                f32::from(red) / 255.0,
                f32::from(green) / 255.0,
                f32::from(blue) / 255.0,
                1.0,
            );
            let dialog = gtk::ColorDialog::builder()
                .title(gettext("Custom folder color"))
                .with_alpha(false)
                .build();
            let page = page.downgrade();
            glib::spawn_future_local(async move {
                if let (Ok(color), Some(page)) = (
                    dialog.choose_rgba_future(Some(&parent), Some(&initial)).await,
                    page.upgrade(),
                ) {
                    save(
                        &page,
                        color_change(details, Some(super::custom_appearance::packed_color(&color))),
                    );
                }
            });
        }
    ));
}
