// SPDX-License-Identifier: AGPL-3.0-only
//! Where a drop on the sidebar goes, and the highlight that shows it
//! (DND-009, DND-014).
//!
//! Ports the sidebar half of `publishFileDragLayout` and the pin half of
//! `showFileDropHint` in `v2.0.0:desktop/ui/app.js`, changed to Windows
//! Explorer's navigation pane: a drop on a pinned folder goes into it, and
//! only a drop between pins pins: on the top or bottom quarter of a
//! pinned row, with an accent line above it or under the last pin, or on
//! the "Pin to Quick access" row of an empty Quick access. The Python app
//! pinned anywhere in Quick access, even over a pinned folder, so a drop
//! could not go into one; pinning between pins keeps that behaviour. Any
//! other row that opens a location is that folder; the window decides
//! whether the folder takes drops. A drive that still has to be mounted
//! is mounted first (DEV-010).

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use ox_core::location::RECENT_URI;

use super::entries::{RowTarget, Section};
use super::Sidebar;

/// The share of a Quick access row's height, at its top and at its
/// bottom, where a drop pins between pins instead of going into the
/// folder.
const PIN_EDGE: f64 = 0.25;

/// The CSS class of the row whose folder a drop would go into.
const FOLDER_DROP_CLASS: &str = "file-drop-active";
/// The CSS class of the pin a drop would go before.
const PIN_BEFORE_CLASS: &str = "drop-before";
/// The CSS class of the last pin, when a drop would go after it.
const PIN_END_CLASS: &str = "drop-end";

/// Where a drop on the sidebar goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::window) enum SidebarDropSpot {
    /// Into the folder of the row at `index`.
    Folder {
        /// The row.
        index: i32,
        /// Its folder.
        uri: String,
    },
    /// Onto the drive of the row at `index`, which is mounted first
    /// (DEV-010).
    Volume {
        /// The row.
        index: i32,
        /// The volume to mount.
        id: String,
    },
    /// Pinned to Quick access before the pin at `before`, whose row is at
    /// `index`, or after the last pin, at `index`, when `before` is
    /// `None`.
    Pin {
        /// The row the accent line is drawn at.
        index: i32,
        /// The pin the new pins go before.
        before: Option<String>,
    },
}

impl SidebarDropSpot {
    /// The row the highlight is drawn on, and its class.
    fn highlight(&self) -> (i32, &'static str) {
        match self {
            SidebarDropSpot::Folder { index, .. } | SidebarDropSpot::Volume { index, .. } => {
                (*index, FOLDER_DROP_CLASS)
            }
            SidebarDropSpot::Pin {
                index,
                before: Some(_),
            } => (*index, PIN_BEFORE_CLASS),
            SidebarDropSpot::Pin { index, before: None } => (*index, PIN_END_CLASS),
        }
    }
}

impl Sidebar {
    /// Where a drop at `y` of the list goes; `None` between sections and
    /// on a drive that is not mounted.
    pub(in crate::window) fn drop_spot_at(&self, y: f64) -> Option<SidebarDropSpot> {
        let (row, entry_index) = self.row_widget_at_y(y)?;
        let index = i32::try_from(entry_index).ok()?;
        let entries = self.imp().entries.borrow();
        let entry = entries.get(entry_index)?;
        let uri = match &entry.target {
            RowTarget::Location(uri) => uri,
            RowTarget::PinDropTail | RowTarget::QuickAccess => {
                return Some(SidebarDropSpot::Pin { index, before: None });
            }
            // A drive still to be mounted takes the drop and is mounted
            // first, as Dolphin's places panel does (DEV-010).
            RowTarget::MountVolume(id) if entry.section != Section::QuickAccess => {
                return Some(SidebarDropSpot::Volume {
                    index,
                    id: id.clone(),
                });
            }
            RowTarget::MountVolume(_) | RowTarget::SavedSearch(_) => return None,
        };
        // Recent files lists what the desktop recorded; nothing goes in.
        if uri == RECENT_URI {
            return None;
        }
        if entry.section != Section::QuickAccess {
            return Some(SidebarDropSpot::Folder {
                index,
                uri: uri.clone(),
            });
        }
        // As in Windows Explorer's navigation pane, the middle of a pinned
        // folder's row is the folder; only its top and bottom edges, between
        // pins, pin.
        let bounds = row.compute_bounds(self.list())?;
        let edge = f64::from(bounds.height()) * PIN_EDGE;
        let (top, bottom) = (f64::from(bounds.y()), f64::from(bounds.y() + bounds.height()));
        if y < top + edge {
            return Some(SidebarDropSpot::Pin {
                index,
                before: Some(uri.clone()),
            });
        }
        if y < bottom - edge {
            return Some(SidebarDropSpot::Folder {
                index,
                uri: uri.clone(),
            });
        }
        let next = self.quick_access_pin(index + 1);
        Some(match next {
            Some(before) => SidebarDropSpot::Pin {
                index: index + 1,
                before: Some(before),
            },
            None => SidebarDropSpot::Pin { index, before: None },
        })
    }

    /// The location of the Quick access row at `index`, if it is one.
    fn quick_access_pin(&self, index: i32) -> Option<String> {
        let entries = self.imp().entries.borrow();
        let entry = entries.get(usize::try_from(index).ok()?)?;
        match (&entry.target, entry.section) {
            (RowTarget::Location(uri), Section::QuickAccess) => Some(uri.clone()),
            _ => None,
        }
    }

    /// The label of the row at `index`, which the drag's label names
    /// (DND-028).
    pub(in crate::window) fn row_label(&self, index: i32) -> Option<String> {
        let entries = self.imp().entries.borrow();
        let entry = entries.get(usize::try_from(index).ok()?)?;
        Some(entry.label.clone())
    }

    /// Highlights `spot`, or nothing.
    pub(in crate::window) fn show_drop_spot(&self, spot: Option<&SidebarDropSpot>) {
        let next = spot.and_then(|spot| {
            let (index, class) = spot.highlight();
            let position = self.visible_position_of(usize::try_from(index).ok()?)?;
            let item = self
                .store()
                .item(position)
                .and_downcast::<super::SidebarRowItem>()?;
            Some((item, class))
        });
        let previous = self.imp().drop_item.upgrade();
        if let Some((item, class)) = &next {
            if previous.as_ref() == Some(item) && item.drop_class() == Some(*class) {
                return;
            }
        }
        if let Some(item) = previous {
            item.set_drop_class(None);
            if let Some((_, row)) = self
                .realized_row_for_entry(item.entry_index())
                .filter(|(_, row)| row.is_bound_to(&item))
            {
                row.set_drop_class_visual(None);
            }
        }
        self.imp().drop_item.set(next.as_ref().map(|(item, _)| item));
        if let Some((item, class)) = next {
            item.set_drop_class(Some(class));
            if let Some((_, row)) = self
                .realized_row_for_entry(item.entry_index())
                .filter(|(_, row)| row.is_bound_to(&item))
            {
                row.set_drop_class_visual(Some(class));
            }
        }
    }

    /// The drop highlight's class on the row labelled `label`, for tests.
    #[cfg(test)]
    pub(in crate::window) fn drop_highlight_of(&self, label: &str) -> Option<&'static str> {
        let index = self.labels().iter().position(|shown| shown == label)?;
        let vis_pos = self.visible_position_of(index)?;
        let item = self
            .store()
            .item(vis_pos)
            .and_downcast::<super::model::SidebarRowItem>()?;
        item.drop_class()
    }

    /// The vertical middle of the row labelled `label`, in the list's
    /// coordinates, for tests.
    #[cfg(test)]
    pub(in crate::window) fn middle_of(&self, label: &str) -> f64 {
        let index = self
            .labels()
            .iter()
            .position(|shown| shown == label)
            .unwrap_or_else(|| panic!("the sidebar shows {label}"));
        let (row, _) = self
            .realized_row_for_entry(index)
            .expect("every shown entry has a row");
        let bounds = row.compute_bounds(self.list()).expect("a shown row has bounds");
        f64::from(bounds.y() + bounds.height() / 2.0)
    }

    /// A point just inside the top edge of the row labelled `label`, in
    /// the list's coordinates, where a drop pins before it, for tests.
    #[cfg(test)]
    pub(in crate::window) fn top_edge_of(&self, label: &str) -> f64 {
        let index = self
            .labels()
            .iter()
            .position(|shown| shown == label)
            .unwrap_or_else(|| panic!("the sidebar shows {label}"));
        let (row, _) = self
            .realized_row_for_entry(index)
            .expect("every shown entry has a row");
        let bounds = row.compute_bounds(self.list()).expect("a shown row has bounds");
        f64::from(bounds.y()) + 1.0
    }
}
