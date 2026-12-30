// SPDX-License-Identifier: AGPL-3.0-only
//! The skin's stylesheets: the rules and the two palettes.
//!
//! Ports `v2.0.0:desktop/ui/style.css` as `native/docs/ui-spec.md` refines it.
//! The rules live in `resources/skin/`, one file per region of the
//! window, and refer to colours only by `@ox_*` tokens (or `transparent`).
//! `light.css` and `dark.css` define every token, one palette per
//! appearance, so switching appearance swaps one small provider and never
//! touches the rules.

use super::Appearance;

/// Core window rules parsed immediately at startup so the first frame paints
/// without parsing styles for dialogs, Settings, or Properties.
pub(super) const CORE_RULES: &str = concat!(
    include_str!("../../resources/skin/base.css"),
    include_str!("../../resources/skin/icons.css"),
    include_str!("../../resources/skin/title-bar.css"),
    include_str!("../../resources/skin/navigation.css"),
    include_str!("../../resources/skin/command-bar.css"),
    include_str!("../../resources/skin/sidebar.css"),
    include_str!("../../resources/skin/folder-views.css"),
    include_str!("../../resources/skin/search.css"),
    include_str!("../../resources/skin/details-pane.css"),
    include_str!("../../resources/skin/status-bar.css"),
    include_str!("../../resources/skin/landing.css"),
    include_str!("../../resources/skin/menus.css"),
    include_str!("../../resources/skin/in-window-dialogs.css"),
);

/// Secondary UI rules (Settings, Properties, Picker, and modal dialogs),
/// loaded lazily on first idle or when any secondary UI opens.
pub(super) const SECONDARY_RULES: &str = concat!(
    include_str!("../../resources/skin/picker.css"),
    include_str!("../../resources/skin/dialogs.css"),
    include_str!("../../resources/skin/integration-dialogs.css"),
    include_str!("../../resources/skin/settings.css"),
    include_str!("../../resources/skin/network-dialogs.css"),
    include_str!("../../resources/skin/properties.css"),
);

/// Narrow-window breakpoint rules, kept last in the `Rules` cascade.
pub(super) const BREAKPOINTS_RULES: &str = include_str!("../../resources/skin/breakpoints.css");

/// All rules concatenated, kept for stylesheet token verification tests.
#[cfg(test)]
pub(super) const RULES: &str = concat!(
    include_str!("../../resources/skin/base.css"),
    include_str!("../../resources/skin/icons.css"),
    include_str!("../../resources/skin/title-bar.css"),
    include_str!("../../resources/skin/navigation.css"),
    include_str!("../../resources/skin/command-bar.css"),
    include_str!("../../resources/skin/sidebar.css"),
    include_str!("../../resources/skin/folder-views.css"),
    include_str!("../../resources/skin/search.css"),
    include_str!("../../resources/skin/details-pane.css"),
    include_str!("../../resources/skin/status-bar.css"),
    include_str!("../../resources/skin/picker.css"),
    include_str!("../../resources/skin/landing.css"),
    include_str!("../../resources/skin/menus.css"),
    include_str!("../../resources/skin/dialogs.css"),
    include_str!("../../resources/skin/integration-dialogs.css"),
    include_str!("../../resources/skin/settings.css"),
    include_str!("../../resources/skin/network-dialogs.css"),
    include_str!("../../resources/skin/in-window-dialogs.css"),
    include_str!("../../resources/skin/properties.css"),
    include_str!("../../resources/skin/breakpoints.css"),
);

/// Rules added while the desktop asks for high contrast
/// ([`super::contrast`]).
pub(super) const HIGH_CONTRAST_RULES: &str = include_str!("../../resources/skin/high-contrast.css");

/// The colour tokens of [`Appearance::Light`].
const LIGHT_PALETTE: &str = include_str!("../../resources/light.css");

/// The colour tokens of [`Appearance::Dark`].
const DARK_PALETTE: &str = include_str!("../../resources/dark.css");

/// The palette that draws `appearance`.
pub(super) const fn palette(appearance: Appearance) -> &'static str {
    match appearance {
        Appearance::Light => LIGHT_PALETTE,
        Appearance::Dark => DARK_PALETTE,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::rc::Rc;

    use super::super::fonts::css_for_text_size;
    use super::*;
    use crate::text_size::TextSize;

    /// `css` without its comments, which mention tokens in prose.
    fn without_comments(css: &str) -> String {
        let mut code = String::new();
        let mut rest = css;
        while let Some(start) = rest.find("/*") {
            code.push_str(&rest[..start]);
            let comment_end = rest[start..].find("*/").map_or(rest.len(), |end| start + end + 2);
            rest = &rest[comment_end..];
        }
        code.push_str(rest);
        code
    }

    /// The `@ox_*` tokens that `css` refers to, including the ones a
    /// palette uses to define others.
    fn referenced_tokens(css: &str) -> BTreeSet<String> {
        let code = without_comments(css);
        code.match_indices("@ox_")
            .map(|(start, _)| token_at(&code, start + 1).to_owned())
            .collect()
    }

    /// The tokens `palette` defines with `@define-color`.
    fn defined_tokens(palette: &str) -> BTreeSet<String> {
        palette
            .lines()
            .filter_map(|line| line.strip_prefix("@define-color "))
            .map(|definition| token_at(definition, 0).to_owned())
            .collect()
    }

    /// The token name that starts at `start` in `css`.
    fn token_at(css: &str, start: usize) -> &str {
        let rest = &css[start..];
        let end = rest
            .find(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
            .unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn both_palettes_define_the_same_tokens() {
        let light = defined_tokens(palette(Appearance::Light));
        let dark = defined_tokens(palette(Appearance::Dark));
        assert!(light.len() > 40, "the palette defines the spec's tokens");
        assert_eq!(light, dark);
    }

    /// GTK drops a rule whose colour names an undefined token, so a typo
    /// would silently leave a control unstyled in one appearance.
    #[test]
    fn every_token_the_skin_uses_is_defined_in_both_palettes() {
        let rules_use: BTreeSet<_> = referenced_tokens(RULES)
            .union(&referenced_tokens(HIGH_CONTRAST_RULES))
            .cloned()
            .collect();
        assert!(rules_use.contains("ox_accent"), "the scan finds tokens");
        for appearance in [Appearance::Light, Appearance::Dark] {
            let defined = defined_tokens(palette(appearance));
            let palette_uses = referenced_tokens(palette(appearance));
            let missing: Vec<_> = rules_use
                .union(&palette_uses)
                .filter(|token| !defined.contains(*token))
                .collect();
            assert!(missing.is_empty(), "{appearance:?} lacks {missing:?}");
        }
    }

    /// The "…" menu's blue is Windows 11's: the accent blue #0078d4 in the
    /// light theme and its dark-theme accent fill #60cdff in the dark one,
    /// as Windows draws its command glyphs (CMD-007).
    ///
    /// parity: CMD-007
    #[test]
    fn the_command_blue_is_windows_in_each_theme() {
        let defined = |appearance| {
            palette(appearance)
                .lines()
                .find_map(|line| line.trim().strip_prefix("@define-color ox_command_blue "))
                .map(|value| value.trim_end_matches(';').trim().to_lowercase())
        };
        assert_eq!(defined(Appearance::Light).as_deref(), Some("#0078d4"));
        assert_eq!(defined(Appearance::Dark).as_deref(), Some("#60cdff"));
    }

    /// A colour written into a rule would not follow the appearance.
    #[test]
    fn the_rules_name_colours_only_by_token() {
        for rules in [RULES, HIGH_CONTRAST_RULES] {
            let code = without_comments(rules);
            let raw = raw_colours(&code);
            assert!(raw.is_empty(), "raw colours in the skin: {raw:?}");
        }
        let written = raw_colours("a { color: alpha(white, .7); background: #c42b1c; }");
        assert_eq!(written, ["white", "#c42b1c"], "the scan finds raw colours");
    }

    /// The colour keywords and hex colours `code` writes out instead of
    /// naming a token.
    fn raw_colours(code: &str) -> Vec<&str> {
        let words = code.split(|character: char| {
            !(character.is_ascii_alphanumeric() || character == '#' || character == '_')
        });
        words
            .filter(|word| is_colour_keyword(word) || is_hex_colour(word))
            .collect()
    }

    /// `black`, `white` or a CSS function that spells a colour out.
    fn is_colour_keyword(word: &str) -> bool {
        matches!(word, "black" | "white" | "rgb" | "rgba" | "hsl" | "hsla")
    }

    /// `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa`.
    fn is_hex_colour(word: &str) -> bool {
        let Some(digits) = word.strip_prefix('#') else {
            return false;
        };
        let is_colour_length = matches!(digits.len(), 3 | 4 | 6 | 8);
        is_colour_length && digits.chars().all(|digit| digit.is_ascii_hexdigit())
    }

    #[test]
    fn every_palette_token_is_used() {
        let light = palette(Appearance::Light);
        let used: BTreeSet<_> = referenced_tokens(RULES)
            .union(&referenced_tokens(light))
            .cloned()
            .collect();
        let unused: Vec<_> = defined_tokens(light)
            .into_iter()
            .filter(|token| !used.contains(token))
            .collect();
        assert!(unused.is_empty(), "nothing uses {unused:?}");
    }

    #[test]
    fn the_palettes_keep_the_content_and_tint_the_strip_as_mica_alt() {
        assert!(palette(Appearance::Light).contains("@define-color ox_bg #ffffff;"));
        assert!(palette(Appearance::Dark).contains("@define-color ox_bg #202020;"));
        assert!(palette(Appearance::Light).contains("@define-color ox_title #f3f3f3;"));
        assert!(palette(Appearance::Dark).contains("@define-color ox_title #202020;"));
    }

    /// Loads `css` into a provider and returns GTK's parsing errors.
    fn parsing_errors(css: &str) -> Vec<String> {
        let provider = gtk::CssProvider::new();
        let errors = Rc::new(RefCell::new(Vec::new()));
        let collected = Rc::clone(&errors);
        provider.connect_parsing_error(move |_, section, error| {
            collected.borrow_mut().push(format!("{section}: {error}"));
        });
        provider.load_from_string(css);
        errors.take()
    }

    /// Focused controls draw a 2px ring inside them; the file list draws
    /// none around itself. The focused row, tile or navigation pane entry
    /// draws Windows 11's two-tone ring instead, 2px dark outside 1px
    /// light, apart from the selection's fill, and the file list's focused
    /// row or tile a 1px outline after a click, as Windows 11's Details
    /// view does while the list has the keyboard.
    ///
    /// parity: ACC-009
    #[test]
    fn focus_rings_sit_on_controls_and_items_not_around_the_file_list() {
        let code = without_comments(RULES);
        let item_ring = "{\n  outline: 2px solid @ox_item_focus_outer;\n  outline-offset: -2px;\n  \
                         box-shadow: inset 0 0 0 3px @ox_item_focus_inner;\n}";
        let item_rings = [
            "columnview.files > listview > row",
            "gridview.files > child",
            ".sidebar listview.places > row",
            ".folder-tree listview > row",
        ]
        .map(|item| format!("{item}:focus-visible {item_ring}"));
        let item_outlines = [
            "columnview.files.keyboard-in > listview > row",
            "gridview.files.keyboard-in > child",
        ]
        .map(|item| {
            format!("{item}:focus:not(:focus-visible):not(.file-drop-active) {{ outline: 1px solid @ox_item_focus_outer; outline-offset: -1px; }}")
        });
        let control_rings = [
            "window.ox button:focus-visible { outline: 2px solid @ox_focus_outer; outline-offset: -2px; }",
            ".tab:focus-visible { outline: 2px solid @ox_focus_outer; outline-offset: -2px; }",
            "paned.workspace > separator.keyboard-focus",
        ]
        .map(str::to_owned);
        for rule in item_rings.iter().chain(&item_outlines).chain(&control_rings) {
            assert!(code.contains(rule.as_str()), "{rule}");
        }
        assert!(
            !code.contains("columnview.files:focus"),
            "no ring around the list"
        );
        assert!(!code.contains("gridview.files:focus"), "no ring around the tiles");
    }

    /// parity: ACC-011, SIDE-003
    #[test]
    fn higher_contrast_thickens_drop_outlines_and_outlines_the_open_place() {
        let code = without_comments(HIGH_CONTRAST_RULES);
        for rule in [
            ".sidebar listview.places > row:selected { outline: 1px solid @ox_accent; outline-offset: -1px; }",
            ".sidebar listview.places > row.file-drop-active { box-shadow: inset 0 0 0 3px @ox_accent; }",
            ".sidebar listview.places > row.drop-before { box-shadow: inset 0 3px @ox_accent; }",
            ".tab.file-drop-active { outline-width: 3px; outline-offset: -3px; }",
            "box-shadow: inset 0 0 0 2px @ox_focus_outer; }",
            "outline: 2px solid @ox_text;\n  outline-offset: -2px;\n  box-shadow: inset 0 0 0 3px @ox_bg;",
            "gridview.files.keyboard-in > child:focus:not(:focus-visible):not(.file-drop-active) { outline: 2px solid @ox_text; outline-offset: -2px; }",
        ] {
            assert!(code.contains(rule), "{rule}");
        }
    }

    /// High contrast rings a focused tile or Content row once, on its
    /// cell: the high-contrast provider outranks the base rule that clears
    /// the ring of the grid's slot around the cell, so it clears it too,
    /// after the ring it gives every slot.
    ///
    /// parity: ACC-011, VIEW-071
    #[test]
    fn high_contrast_rings_a_tile_or_content_row_once() {
        let code = without_comments(HIGH_CONTRAST_RULES);
        let generic = code
            .find("gridview.files > child:focus-visible,")
            .expect("every slot gets the high-contrast ring");
        let cleared = code
            .find("gridview.files.tiles > child:focus-visible,\ngridview.files.content > child:focus-visible { outline: none; box-shadow: none; }")
            .expect("Tiles and Content clear the slot's ring");
        assert!(cleared > generic, "the clearing rule comes after the ring");
        assert!(code.contains("gridview.files.tiles > child:focus-visible > .item-cell:not(.group-slot)"));
    }

    #[gtk::test]
    fn every_stylesheet_parses_without_errors() {
        let text_sizes = TextSize::all().map(css_for_text_size);
        let sheets = [RULES, HIGH_CONTRAST_RULES, LIGHT_PALETTE, DARK_PALETTE]
            .into_iter()
            .map(str::to_owned)
            .chain(text_sizes);
        for sheet in sheets {
            let errors = parsing_errors(&sheet);
            assert!(errors.is_empty(), "{errors:#?}");
        }
    }

    /// The rule in `code` that starts with `selector`, up to its closing
    /// brace.
    fn rule_starting<'a>(code: &'a str, selector: &str) -> &'a str {
        let start = code
            .find(selector)
            .unwrap_or_else(|| panic!("a rule for {selector}"));
        let end = code[start..].find('}').expect("the rule ends");
        &code[start..start + end]
    }

    /// "Hide expand arrows" (SIDE-032) hides the navigation pane's arrows,
    /// the chevrons of This PC and Network and the folder tree's, until
    /// the pointer is over the pane or keyboard focus is in it, as Windows
    /// does. The file list's arrows are the Expandable folders switch's.
    ///
    /// parity: SIDE-032
    #[test]
    fn the_skin_hides_the_navigation_panes_expand_arrows() {
        let code = without_comments(RULES);
        let hidden = rule_starting(&code, "window.hide-expand-arrows .sidebar .side-expander,");
        assert!(hidden.contains("window.hide-expand-arrows .sidebar .folder-tree treeexpander expander {"));
        assert!(hidden.contains("opacity: 0;"));
        let revealed = rule_starting(&code, "window.hide-expand-arrows .sidebar:hover .side-expander,");
        for selector in [
            "window.hide-expand-arrows .sidebar:hover .folder-tree treeexpander expander,",
            "window.hide-expand-arrows .sidebar:focus-within .side-expander,",
            "window.hide-expand-arrows .sidebar:focus-within .folder-tree treeexpander expander {",
        ] {
            assert!(revealed.contains(selector), "{selector}");
        }
        assert!(revealed.contains("opacity: 1;"));
        assert!(
            !code.contains("window.hide-expand-arrows columnview"),
            "the file list keeps its arrows"
        );
    }

    /// The chevrons of This PC and Network have their own highlight, a
    /// step past the row's (SIDE-033).
    ///
    /// parity: SIDE-033
    #[test]
    fn the_section_chevrons_have_their_own_highlight() {
        let code = without_comments(RULES);
        let hover = rule_starting(&code, "window.ox .sidebar button.side-expander:hover {");
        assert!(hover.contains("background-color: @ox_pressed;"));
    }
}
