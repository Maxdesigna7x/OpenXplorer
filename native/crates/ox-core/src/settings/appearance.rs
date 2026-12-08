// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Optional overrides for `OpenXplorer`'s appearance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AppearanceOptions {
    /// Space between icon tiles, in pixels.
    pub icon_gap: Option<u8>,
    /// Padding inside each icon tile, in pixels.
    pub icon_padding: Option<u8>,
    /// Radius of floating windows, file selections and menus, in pixels.
    pub corner_radius: Option<u8>,
    /// Use the blue selection preset in both themes.
    pub blue_selection: bool,
    /// Light palette overrides, as 24-bit RGB values.
    pub light: BTreeMap<String, u32>,
    /// Dark palette overrides, as 24-bit RGB values.
    pub dark: BTreeMap<String, u32>,
    /// Application icon theme and independent folder color overrides.
    #[serde(skip_serializing_if = "IconOptions::is_default")]
    pub file_icons: IconOptions,
}

/// Theme used by the file views and Quick access.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IconThemeChoice {
    /// Follow the desktop setting.
    #[default]
    Desktop,
    /// Papirus Dark.
    PapirusDark,
    /// Numix.
    Numix,
    /// Flat Remix Blue.
    FlatRemix,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
/// Icon choices shared by the file views and Quick access.
pub struct IconOptions {
    /// Override the theme for icons in `OpenXplorer`.
    pub theme: IconThemeChoice,
    /// 24-bit RGB for regular folders outside Details.
    pub folder_color: Option<u32>,
    /// 24-bit RGB for folders in Details, white by default.
    pub detail_folder_color: Option<u32>,
}

impl IconOptions {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl AppearanceOptions {
    fn palette_mut(&mut self, appearance: super::Appearance) -> &mut BTreeMap<String, u32> {
        match appearance {
            super::Appearance::Light => &mut self.light,
            super::Appearance::Dark => &mut self.dark,
        }
    }

    pub(super) fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub(super) fn bounded(mut self) -> Self {
        self.icon_gap = self.icon_gap.filter(|value| *value <= 32);
        self.icon_padding = self.icon_padding.filter(|value| *value <= 32);
        self.corner_radius = self.corner_radius.filter(|value| *value <= 32);
        self.file_icons.folder_color = self.file_icons.folder_color.filter(|rgb| *rgb <= 0xff_ffff);
        self.file_icons.detail_folder_color = self
            .file_icons
            .detail_folder_color
            .filter(|rgb| *rgb <= 0xff_ffff);
        for palette in [&mut self.light, &mut self.dark] {
            palette.retain(|key, value| {
                *value <= 0xff_ffff
                    && matches!(
                        key.as_str(),
                        "bg" | "sidebar"
                            | "title"
                            | "chrome"
                            | "flyout"
                            | "field_bg"
                            | "card"
                            | "text"
                            | "muted"
                            | "border"
                            | "item_hover"
                            | "item_selected"
                    )
            });
        }
        self
    }
}

/// An individual appearance edit, applied to the latest saved preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppearanceChange {
    /// Adjust the grid's tile gap.
    Gap(Option<u8>),
    /// Adjust each tile's padding.
    Padding(Option<u8>),
    /// Adjust the radius of windows, selections and menus.
    Radius(Option<u8>),
    /// Enable or disable blue file selection.
    BlueSelection(bool),
    /// Change one color in the chosen theme.
    Color(super::Appearance, String, u32),
    /// Clear overrides in the chosen theme.
    ResetPalette(super::Appearance),
    /// Change the icon theme.
    IconTheme(IconThemeChoice),
    /// Change the regular folder color.
    FolderColor(Option<u32>),
    /// Change the folder color used in Details.
    DetailFolderColor(Option<u32>),
}

impl AppearanceChange {
    pub(super) fn apply(&self, options: &mut AppearanceOptions) {
        match self {
            Self::Gap(value) => options.icon_gap = *value,
            Self::Padding(value) => options.icon_padding = *value,
            Self::Radius(value) => options.corner_radius = *value,
            Self::BlueSelection(value) => options.blue_selection = *value,
            Self::Color(appearance, token, rgb) => {
                options.palette_mut(*appearance).insert(token.clone(), *rgb);
            }
            Self::ResetPalette(appearance) => options.palette_mut(*appearance).clear(),
            Self::IconTheme(theme) => options.file_icons.theme = *theme,
            Self::FolderColor(color) => options.file_icons.folder_color = *color,
            Self::DetailFolderColor(color) => options.file_icons.detail_folder_color = *color,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Appearance, Preferences, PreferencesUpdate};

    #[test]
    fn appearance_edits_round_trip_and_reset_one_palette_only() {
        let mut preferences = Preferences::default();
        for change in [
            AppearanceChange::Gap(Some(3)),
            AppearanceChange::IconTheme(IconThemeChoice::PapirusDark),
            AppearanceChange::FolderColor(Some(0x33_55ff)),
            AppearanceChange::DetailFolderColor(Some(0x12_4567)),
            AppearanceChange::Color(Appearance::Light, "bg".to_owned(), 0xff_eedd),
            AppearanceChange::Color(Appearance::Dark, "bg".to_owned(), 0x10_1217),
            AppearanceChange::ResetPalette(Appearance::Light),
        ] {
            preferences.apply(&PreferencesUpdate {
                appearance_change: Some(change),
                ..PreferencesUpdate::default()
            });
        }
        let json = serde_json::to_value(&preferences).unwrap();
        let mut reread = Preferences::default();
        reread.apply(&PreferencesUpdate::from_json(&json).unwrap());
        assert_eq!(reread.appearance_options, preferences.appearance_options);
        assert_eq!(reread.appearance_options.icon_gap, Some(3));
        assert_eq!(
            reread.appearance_options.file_icons,
            IconOptions {
                theme: IconThemeChoice::PapirusDark,
                folder_color: Some(0x33_55ff),
                detail_folder_color: Some(0x12_4567),
            }
        );
        assert!(reread.appearance_options.light.is_empty());
        assert_eq!(reread.appearance_options.dark.get("bg"), Some(&0x10_1217));
    }
}
