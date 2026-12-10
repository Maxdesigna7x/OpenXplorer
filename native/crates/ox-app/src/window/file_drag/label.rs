// SPDX-License-Identifier: AGPL-3.0-only
//! The label under the drag icon that says what releasing the drag would
//! do, as Windows 11 File Explorer's drop description does (DND-028):
//! "→ Move to Documents", "+ Copy to Documents" or "Create link in
//! Documents", with the arrow, plus or link glyph before the text.
//!
//! Only a drag of this process carries the label, so only this app's drop
//! targets can show it, in any of its windows: they say what a release
//! would do with [`show_drag_label`], and hide it where nothing takes the
//! drop or what the drop does is not one of the three. The label is part
//! of the drag icon, so it follows the pointer outside the windows too,
//! hidden there.

use std::cell::RefCell;

#[cfg(test)]
use crate::icons::Icon;

/// What a release would do with the dragged items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DragVerb {
    /// Moves them into the place.
    Move,
    /// Copies them into the place.
    Copy,
    /// Makes links to them in the place.
    Link,
}

/// What the label says: what a release would do, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DragLabel {
    /// What a release would do.
    pub(crate) verb: DragVerb,
    /// The name of the folder or drive the items would go into.
    pub(crate) place: String,
}

#[cfg(test)]
impl DragLabel {
    /// The label's text, in Windows' words.
    pub(crate) fn text(&self) -> String {
        let place = [("place", self.place.as_str())];
        match self.verb {
            DragVerb::Move => ox_core::i18n::format_message("Move to {place}", &place),
            DragVerb::Copy => ox_core::i18n::format_message("Copy to {place}", &place),
            DragVerb::Link => ox_core::i18n::format_message("Create link in {place}", &place),
        }
    }

    /// The glyph before the text: Windows' arrow, plus or link.
    fn glyph(&self) -> Icon {
        match self.verb {
            DragVerb::Move => Icon::ArrowRight,
            DragVerb::Copy => Icon::Add,
            DragVerb::Link => Icon::Link,
        }
    }
}

thread_local! {
    /// The hovered drop description of this process's file drag, kept in
    /// memory without rendering a label on the drag icon.
    static SHOWN: RefCell<Option<DragLabel>> = const { RefCell::new(None) };
}

/// Records what a release would do, or clears it with `None`, without
/// showing a label widget on the drag icon.
pub(crate) fn show_drag_label(label: Option<&DragLabel>) {
    SHOWN.with(|shown| {
        shown.replace(label.cloned());
    });
}

/// Forgets the label of a drag that ended.
pub(super) fn forget_drag_label() {
    SHOWN.with(|shown| shown.replace(None));
}

/// The label's text while it is active, for tests.
#[cfg(test)]
pub(crate) fn shown_drag_label() -> Option<String> {
    SHOWN.with(|shown| shown.borrow().as_ref().map(DragLabel::text))
}

/// The label's glyph while it is active, for tests.
#[cfg(test)]
pub(crate) fn shown_drag_glyph() -> Option<String> {
    SHOWN.with(|shown| {
        shown
            .borrow()
            .as_ref()
            .map(|label| label.glyph().name().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// parity: DND-028
    #[test]
    fn the_label_names_the_operation_and_the_place_in_windows_words() {
        let label = |verb| DragLabel {
            verb,
            place: "Documents".to_owned(),
        };
        assert_eq!(label(DragVerb::Move).text(), "Move to Documents");
        assert_eq!(label(DragVerb::Copy).text(), "Copy to Documents");
        assert_eq!(label(DragVerb::Link).text(), "Create link in Documents");
        assert_eq!(label(DragVerb::Move).glyph(), Icon::ArrowRight);
        assert_eq!(label(DragVerb::Copy).glyph(), Icon::Add);
        assert_eq!(label(DragVerb::Link).glyph(), Icon::Link);
    }
}
