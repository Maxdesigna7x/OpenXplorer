// SPDX-License-Identifier: AGPL-3.0-only
//! The tooltip of an item: Windows Explorer's infotip (a file's type, size
//! and date modified, a folder's date created), or its full path while
//! searching.
//!
//! Ports `row.title=state.query?displayUri(e.uri):e.name` of `renderRows`
//! in `v2.0.0:desktop/ui/app.js` (VIEW-001, VIEW-042), with Explorer's
//! infotip in place of a name the row already shows: it shows over the
//! item itself (its icon and name, or its tile), under the full name when
//! that is cut short, and the other columns show their own tooltips, or
//! their full text when it is cut short. GTK reuses cells for other items, so the
//! text is worked out when the tooltip is asked for, from the item the
//! cell shows then and whether the window searches then.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use ox_core::format;
use ox_core::i18n::format_message;
use ox_core::search::display_path;

use super::CellOwners;
use crate::folder_view::item::FileItem;

/// What the tooltip of every item names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum RowTooltip {
    /// The item's infotip, while a folder is listed.
    #[default]
    Name,
    /// The item's full display path, while the window searches, so a
    /// result is told apart from others of the same name.
    FullPath,
    /// Nothing but a name cut short, while a folder is listed with Folder
    /// Options' "Show pop-up description for folder and desktop items"
    /// off.
    NameOnly,
}

impl RowTooltip {
    /// The tooltip of the item `item`, if it has one.
    pub(crate) fn text(self, item: &FileItem) -> Option<String> {
        match self {
            RowTooltip::Name => infotip(item),
            RowTooltip::FullPath => Some(display_path(&item.entry().uri)),
            RowTooltip::NameOnly => None,
        }
    }
}

/// Explorer's infotip for `item`: "Type", "Size" and "Date modified" for
/// a file, "Date created" for a folder, each line only when known; none
/// when nothing is, as Explorer shows none then.
fn infotip(item: &FileItem) -> Option<String> {
    let entry = item.entry();
    let mut lines = Vec::new();
    if entry.is_dir {
        if let Some(created) = entry.meta.created {
            let date = format::date_short_time_text(Some(created));
            lines.push(format_message("Date created: {date}", &[("date", &date)]));
        }
    } else {
        if !entry.type_label.is_empty() {
            lines.push(format_message("Type: {type}", &[("type", &entry.type_label)]));
        }
        if let Some(size) = item.file_size() {
            let size = format::short_size(size);
            lines.push(format_message("Size: {size}", &[("size", &size)]));
        }
        if entry.modified.is_some() {
            let date = format::date_short_time_text(entry.modified);
            lines.push(format_message("Date modified: {date}", &[("date", &date)]));
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// A cell's own tooltip for `item`, which takes the place of the row's,
/// or `None` to show the row's.
pub(crate) type CellTooltip = fn(&FileItem) -> Option<String>;

/// Which cell of a row a tooltip is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TooltipCell {
    /// The item itself: its icon and name, or its tile. It shows the
    /// infotip.
    Item,
    /// Another column, which shows its own tooltip, its full text when that
    /// is cut short, or the full path while searching.
    Column,
}

/// Maximum character length for the first line when showing a cut-short name
/// in the infotip, so long filenames keep the popover compact and fixed-width.
const MAX_INFOTIP_NAME_CHARS: usize = 42;
/// Fixed display width (in characters) of the infotip popover label.
const INFOTIP_WIDTH_CHARS: i32 = 34;
/// How long the pointer must rest on an item before its infotip appears,
/// preventing instant popups while sweeping across items.
const INFOTIP_HOVER_DELAY: Duration = Duration::from_millis(650);

struct ActiveInfotip {
    popover: gtk::Popover,
    anchor: glib::WeakRef<gtk::Widget>,
    text: String,
}

struct PendingInfotip {
    token: u64,
    anchor: glib::WeakRef<gtk::Widget>,
    timer: glib::SourceId,
}

thread_local! {
    /// Monotonic token for cancelling stale hover timers.
    static NEXT_INFOTIP_TOKEN: Cell<u64> = const { Cell::new(1) };
    /// Pending hover timer waiting before showing an item's infotip.
    static PENDING_INFOTIP: RefCell<Option<PendingInfotip>> = const { RefCell::new(None) };
    /// Currently hovered item cell (cleared on leave / focus loss).
    static HOVERED_CELL: RefCell<Option<glib::WeakRef<gtk::Widget>>> = const { RefCell::new(None) };
    /// Active item infotip popover positioned directly below the hovered item
    /// (or flipped above when near the bottom of the app view) so it never
    /// covers the item's icon or filename and never redraws on every frame.
    static ACTIVE_INFOTIP: RefCell<Option<ActiveInfotip>> = const { RefCell::new(None) };
    /// Windows that already have top-level infotip dismissal guards installed.
    static GUARDED_WINDOWS: RefCell<Vec<glib::WeakRef<gtk::Window>>> = const { RefCell::new(Vec::new()) };
}

/// Cancels any pending hover timer without touching an already-open popover.
fn cancel_pending_infotip() {
    let pending = PENDING_INFOTIP.with(|slot| slot.borrow_mut().take());
    if let Some(pending) = pending {
        pending.timer.remove();
    }
}

/// Dismisses any pending or visible item infotip popover and detaches it from
/// its anchor widget. Safe to call re-entrantly from GTK signal handlers.
pub(crate) fn hide_infotip() {
    cancel_pending_infotip();
    let active = ACTIVE_INFOTIP.with(|slot| slot.borrow_mut().take());
    if let Some(active) = active {
        active.popover.popdown();
        active.popover.unparent();
    }
}

/// Dismisses any pending or visible infotip belonging to `cell`.
fn hide_infotip_for(cell: &gtk::Widget) {
    let cancel_pending = PENDING_INFOTIP.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|p| p.anchor.upgrade().as_ref() == Some(cell))
    });
    if cancel_pending {
        cancel_pending_infotip();
    }
    let active = ACTIVE_INFOTIP.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|a| a.anchor.upgrade().as_ref() == Some(cell));
        if matches {
            slot.borrow_mut().take()
        } else {
            None
        }
    });
    if let Some(active) = active {
        active.popover.popdown();
        active.popover.unparent();
    }
}

/// Ensures `window` has window-wide guards that immediately dismiss any
/// pending or visible infotip on focus loss, pointer leaving the window,
/// any mouse button press (left/middle/right), key press, or scroll.
fn ensure_window_guards(window: &gtk::Window) {
    let already_guarded = GUARDED_WINDOWS.with(|list| {
        let mut list = list.borrow_mut();
        list.retain(|weak| weak.upgrade().is_some());
        if list.iter().any(|weak| weak.upgrade().as_ref() == Some(window)) {
            true
        } else {
            list.push(window.downgrade());
            false
        }
    });
    if already_guarded {
        return;
    }

    window.connect_is_active_notify(|win| {
        if !win.is_active() {
            HOVERED_CELL.with(|slot| *slot.borrow_mut() = None);
            hide_infotip();
        }
    });

    let win_leave = gtk::EventControllerMotion::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    win_leave.connect_leave(|_| {
        HOVERED_CELL.with(|slot| *slot.borrow_mut() = None);
        hide_infotip();
    });
    window.add_controller(win_leave);

    let win_click = gtk::GestureClick::builder()
        .button(0)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    win_click.connect_pressed(|_, _, _, _| hide_infotip());
    window.add_controller(win_click);

    let win_key = gtk::EventControllerKey::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    win_key.connect_key_pressed(|_, _, _, _| {
        hide_infotip();
        glib::Propagation::Proceed
    });
    window.add_controller(win_key);

    let win_scroll = gtk::EventControllerScroll::builder()
        .flags(gtk::EventControllerScrollFlags::BOTH_AXES)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    win_scroll.connect_scroll(|_, _, _| {
        hide_infotip();
        glib::Propagation::Proceed
    });
    window.add_controller(win_scroll);
}

/// Returns whether `cell` is still the active hovered cell inside an active,
/// mapped window.
fn cell_is_still_hovered(cell: &gtk::Widget) -> bool {
    if !cell.is_mapped() || !cell.is_visible() || cell.width() <= 0 || cell.height() <= 0 {
        return false;
    }
    let hovered = HOVERED_CELL.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade)
            .is_some_and(|w| w == *cell)
    });
    if !hovered {
        return false;
    }
    cell.root()
        .and_downcast::<gtk::Window>()
        .is_some_and(|win| win.is_active())
}

/// Schedules an infotip for `cell` after [`INFOTIP_HOVER_DELAY`] of pointer
/// rest. Resets any previous pending timer so moving across items never
/// flashes popups prematurely.
fn schedule_infotip(cell: &gtk::Widget, owners: &Rc<CellOwners>, own_tooltip: CellTooltip) {
    if let Some(window) = cell.root().and_downcast::<gtk::Window>() {
        ensure_window_guards(&window);
        if !window.is_active() {
            hide_infotip();
            return;
        }
    } else {
        return;
    }

    // If an infotip is already visible for a different cell, hide it now.
    let shown_for_this_cell = ACTIVE_INFOTIP.with(|slot| {
        slot.borrow().as_ref().is_some_and(|active| {
            active.popover.is_visible() && active.anchor.upgrade().as_ref() == Some(cell)
        })
    });
    if shown_for_this_cell {
        return;
    }
    hide_infotip();

    let token = NEXT_INFOTIP_TOKEN.with(|next| {
        let value = next.get();
        next.set(value.wrapping_add(1).max(1));
        value
    });
    let weak_cell = cell.downgrade();
    let owners = Rc::clone(owners);
    let timer = glib::timeout_add_local_once(INFOTIP_HOVER_DELAY, move || {
        // Clear pending slot if this timer is still the current one.
        let is_current = PENDING_INFOTIP.with(|slot| {
            let matches = slot.borrow().as_ref().is_some_and(|p| p.token == token);
            if matches {
                slot.borrow_mut().take();
            }
            matches
        });
        if !is_current {
            return;
        }
        let Some(cell) = weak_cell.upgrade() else {
            return;
        };
        if !cell_is_still_hovered(&cell) {
            return;
        }
        let Some(item) = owners.item_of(&cell) else {
            return;
        };
        let cut_short = cut_short_text(&cell, &owners.shown_name(&item));
        let row = match owners.row_tooltip() {
            RowTooltip::Name if owners.hides_infotips() => RowTooltip::NameOnly,
            row => row,
        };
        let Some(text) = tooltip_text(row, TooltipCell::Item, &item, own_tooltip(&item), cut_short) else {
            return;
        };
        show_infotip_below(&cell, &text);
    });

    let anchor = glib::WeakRef::new();
    anchor.set(Some(cell));
    PENDING_INFOTIP.with(|slot| {
        *slot.borrow_mut() = Some(PendingInfotip { token, anchor, timer });
    });
}

/// Truncates overly long lines (e.g. cut-short filenames) so the infotip
/// stays compact and never pushes Type / Size / Date modified out of view.
fn compact_infotip_text(text: &str) -> String {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return String::new();
    };
    let count = first.chars().count();
    let trimmed_first = if count > MAX_INFOTIP_NAME_CHARS {
        let kept: String = first.chars().take(MAX_INFOTIP_NAME_CHARS - 1).collect();
        format!("{kept}…")
    } else {
        first.to_owned()
    };
    let rest: Vec<&str> = lines.collect();
    if rest.is_empty() {
        trimmed_first
    } else {
        format!("{trimmed_first}\n{}", rest.join("\n"))
    }
}

/// Finds the enclosing scroll viewport (or root window) so the infotip stays
/// strictly inside the visible app view.
fn enclosing_viewport(cell: &gtk::Widget) -> Option<gtk::Widget> {
    let mut cur = cell.parent();
    while let Some(widget) = cur {
        if widget.is::<gtk::ScrolledWindow>() {
            return Some(widget);
        }
        cur = widget.parent();
    }
    cell.root().map(|root| root.upcast())
}

/// Shows `text` in a non-interactive popover anchored directly below `cell`,
/// flipping above or clamping to the visible app viewport when near an edge.
/// No-ops when the exact same popover is already visible for `cell` so pointer
/// motion never flickers or redraws it.
fn show_infotip_below(cell: &gtk::Widget, raw_text: &str) {
    if !cell.is_mapped() || cell.width() <= 0 || cell.height() <= 0 {
        return;
    }
    let text = compact_infotip_text(raw_text);
    let already_shown = ACTIVE_INFOTIP.with(|slot| {
        slot.borrow().as_ref().is_some_and(|active| {
            active.popover.is_visible()
                && active.anchor.upgrade().as_ref() == Some(cell)
                && active.text == text
        })
    });
    if already_shown {
        return;
    }
    hide_infotip();

    let cell_w = cell.width();
    let cell_h = cell.height();
    #[allow(clippy::cast_precision_loss)]
    let line_count = text.lines().count().max(1) as f32;
    let est_height = (line_count * 20.0 + 26.0).clamp(56.0, 140.0);

    let mut position = gtk::PositionType::Bottom;
    let mut point = gtk::gdk::Rectangle::new(0, 0, cell_w, cell_h);

    if let Some(viewport) = enclosing_viewport(cell) {
        if let Some(bounds) = cell.compute_bounds(&viewport) {
            #[allow(clippy::cast_precision_loss)]
            let vw = viewport.width() as f32;
            #[allow(clippy::cast_precision_loss)]
            let vh = viewport.height() as f32;
            let vis_left = bounds.x().max(0.0);
            let vis_right = (bounds.x() + bounds.width()).min(vw);
            let vis_top = bounds.y().max(0.0);
            let vis_bottom = (bounds.y() + bounds.height()).min(vh);

            let room_below = (vh - vis_bottom).max(0.0);
            let room_above = vis_top.max(0.0);

            #[allow(clippy::cast_possible_truncation)]
            let local_x = ((vis_left - bounds.x()).round() as i32).clamp(0, cell_w.saturating_sub(1));
            #[allow(clippy::cast_possible_truncation)]
            let local_w = ((vis_right - vis_left).round() as i32).clamp(1, cell_w - local_x);
            #[allow(clippy::cast_possible_truncation)]
            let local_top = ((vis_top - bounds.y()).round() as i32).clamp(0, cell_h.saturating_sub(1));
            #[allow(clippy::cast_possible_truncation)]
            let local_bottom = ((vis_bottom - bounds.y()).round() as i32).clamp(local_top + 1, cell_h);

            if room_below >= est_height {
                position = gtk::PositionType::Bottom;
                point = gtk::gdk::Rectangle::new(local_x, local_top, local_w, local_bottom - local_top);
            } else if room_above >= est_height {
                position = gtk::PositionType::Top;
                point = gtk::gdk::Rectangle::new(local_x, local_top, local_w, local_bottom - local_top);
            } else {
                // Tile fills most of the viewport: anchor near the visible bottom inside the view.
                position = gtk::PositionType::Top;
                point = gtk::gdk::Rectangle::new(local_x, local_bottom.saturating_sub(2), local_w, 2);
            }
        }
    }

    let label = gtk::Label::builder()
        .label(&text)
        .xalign(0.0)
        .width_chars(INFOTIP_WIDTH_CHARS)
        .max_width_chars(INFOTIP_WIDTH_CHARS)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .lines(5)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    let popover = gtk::Popover::builder()
        .child(&label)
        .autohide(false)
        .has_arrow(false)
        .can_focus(false)
        .can_target(true)
        .position(position)
        .css_classes(["ox-infotip"])
        .build();
    // Forward wheel scroll over the popover directly to the enclosing
    // ScrolledWindow and dismiss the infotip so scrolling never stalls.
    let scroller = enclosing_viewport(cell)
        .and_then(|v| v.downcast::<gtk::ScrolledWindow>().ok())
        .map(|sw| sw.downgrade());
    let pop_scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    pop_scroll.connect_scroll(move |wheel, _, dy| {
        hide_infotip();
        if let Some(sw) = scroller.as_ref().and_then(glib::WeakRef::upgrade) {
            let vadj = sw.vadjustment();
            let adj = if vadj.upper() > vadj.page_size() {
                vadj
            } else {
                sw.hadjustment()
            };
            let max = (adj.upper() - adj.page_size()).max(adj.lower());
            if max > adj.lower() {
                let delta = match wheel.unit() {
                    gtk::gdk::ScrollUnit::Surface => dy,
                    _ => dy * (adj.step_increment().max(48.0) * 2.0),
                };
                let next = (adj.value() + delta).clamp(adj.lower(), max);
                adj.set_value(next);
            }
        }
        glib::Propagation::Stop
    });
    popover.add_controller(pop_scroll);
    let pop_motion = gtk::EventControllerMotion::new();
    pop_motion.connect_leave(|_| hide_infotip());
    popover.add_controller(pop_motion);
    let pop_click = gtk::GestureClick::builder().button(0).build();
    pop_click.connect_pressed(|_, _, _, _| hide_infotip());
    popover.add_controller(pop_click);
    popover.connect_closed(|_| hide_infotip());
    popover.set_parent(cell);
    popover.set_pointing_to(Some(&point));
    popover.popup();

    let anchor = glib::WeakRef::new();
    anchor.set(Some(cell));
    ACTIVE_INFOTIP.with(|slot| {
        *slot.borrow_mut() = Some(ActiveInfotip {
            popover,
            anchor,
            text,
        });
    });
}

/// Gives `cell`, one of the cells registered in `owners`, the tooltip
/// `own_tooltip` gives for its item, else what [`tooltip_text`] says.
pub(crate) fn show_row_tooltip(
    cell: &impl IsA<gtk::Widget>,
    owners: &Rc<CellOwners>,
    own_tooltip: CellTooltip,
    kind: TooltipCell,
) {
    let owners = Rc::clone(owners);
    cell.set_has_tooltip(true);
    if kind == TooltipCell::Item {
        let motion = gtk::EventControllerMotion::new();
        {
            let weak_cell = cell.upcast_ref::<gtk::Widget>().downgrade();
            let owners = Rc::clone(&owners);
            motion.connect_enter(move |_, _, _| {
                if let Some(cell) = weak_cell.upgrade() {
                    let hovered = glib::WeakRef::new();
                    hovered.set(Some(&cell));
                    HOVERED_CELL.with(|slot| *slot.borrow_mut() = Some(hovered));
                    schedule_infotip(&cell, &owners, own_tooltip);
                }
            });
        }
        {
            let weak_cell = cell.upcast_ref::<gtk::Widget>().downgrade();
            let owners = Rc::clone(&owners);
            motion.connect_motion(move |_, _, _| {
                if let Some(cell) = weak_cell.upgrade() {
                    let hovered = glib::WeakRef::new();
                    hovered.set(Some(&cell));
                    HOVERED_CELL.with(|slot| *slot.borrow_mut() = Some(hovered));
                    schedule_infotip(&cell, &owners, own_tooltip);
                }
            });
        }
        {
            let weak_cell = cell.upcast_ref::<gtk::Widget>().downgrade();
            motion.connect_leave(move |_| {
                if let Some(cell) = weak_cell.upgrade() {
                    HOVERED_CELL.with(|slot| {
                        if slot
                            .borrow()
                            .as_ref()
                            .and_then(glib::WeakRef::upgrade)
                            .is_some_and(|w| w == cell)
                        {
                            *slot.borrow_mut() = None;
                        }
                    });
                }
                hide_infotip();
            });
        }
        cell.add_controller(motion);
        let click = gtk::GestureClick::builder()
            .button(0)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        click.connect_pressed(|_, _, _, _| hide_infotip());
        cell.add_controller(click);
        let cell_scroll = gtk::EventControllerScroll::builder()
            .flags(gtk::EventControllerScrollFlags::BOTH_AXES)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        cell_scroll.connect_scroll(|_, _, _| {
            hide_infotip();
            glib::Propagation::Proceed
        });
        cell.add_controller(cell_scroll);
        cell.connect_unmap(|cell| {
            let widget: &gtk::Widget = cell.upcast_ref();
            HOVERED_CELL.with(|slot| {
                if slot
                    .borrow()
                    .as_ref()
                    .and_then(glib::WeakRef::upgrade)
                    .is_some_and(|w| w == *widget)
                {
                    *slot.borrow_mut() = None;
                }
            });
            hide_infotip_for(widget);
        });
    }
    cell.connect_query_tooltip(move |cell, _, _, keyboard_mode, tooltip| {
        if kind == TooltipCell::Item && !keyboard_mode {
            // Pointer infotips are driven by our own hover-delay timer above
            // so GTK's tooltip browse mode never flashes them instantaneously.
            return false;
        }
        let Some(item) = owners.item_of(cell) else {
            return false;
        };
        let cut_short = cut_short_text(cell.upcast_ref(), &owners.shown_name(&item));
        let row = match owners.row_tooltip() {
            RowTooltip::Name if owners.hides_infotips() => RowTooltip::NameOnly,
            row => row,
        };
        let Some(text) = tooltip_text(row, kind, &item, own_tooltip(&item), cut_short) else {
            return false;
        };
        tooltip.set_text(Some(&text));
        tooltip.set_tip_area(&gtk::gdk::Rectangle::new(0, 0, cell.width(), cell.height()));
        true
    });
}

/// The tooltip of a `kind` cell showing `item`, or `None` for none: the
/// cell's `own` tooltip, else the full path while searching, else the
/// item's infotip under its full name when that is `cut_short`, or a
/// column's full text when it is `cut_short`, as Explorer shows them.
fn tooltip_text(
    row: RowTooltip,
    kind: TooltipCell,
    item: &FileItem,
    own: Option<String>,
    cut_short: Option<String>,
) -> Option<String> {
    if own.is_some() {
        return own;
    }
    match (row, kind) {
        (RowTooltip::FullPath, _) => row.text(item),
        (RowTooltip::Name | RowTooltip::NameOnly, TooltipCell::Item) => match (cut_short, row.text(item)) {
            (Some(name), Some(tip)) => Some(format!("{name}\n{tip}")),
            (name, None) => name,
            (None, tip) => tip,
        },
        (RowTooltip::Name | RowTooltip::NameOnly, TooltipCell::Column) => cut_short,
    }
}

/// The full text `cell` cuts short with an ellipsis, if it does: the
/// item's name as it shows (`shown_name`), or a column's text.
fn cut_short_text(cell: &gtk::Widget, shown_name: &str) -> Option<String> {
    if let Some(file_cell) = cell.downcast_ref::<super::FileCell>() {
        return file_cell.name_is_elided().then(|| shown_name.to_owned());
    }
    if let Some(text) = cell.downcast_ref::<gtk::Inscription>() {
        // An inscription keeps no layout to ask: its text is cut short
        // when it is wider than the cell.
        let shown = text.text()?.to_string();
        let (wide, _) = text.create_pango_layout(Some(&shown)).pixel_size();
        return (wide > text.width()).then_some(shown);
    }
    let label = cell.downcast_ref::<gtk::Label>()?;
    label.layout().is_ellipsized().then(|| label.text().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{file_entry, folder_entry};

    /// The infotip writes a size as the status bar and the details pane
    /// do, "4.38 KB" for 4,486 bytes, and one byte in the singular.
    ///
    /// parity: VIEW-001
    #[test]
    fn the_infotip_size_reads_as_the_status_bar_writes_it() {
        let size_line = |bytes| {
            let mut entry = file_entry("Notes 2.txt");
            entry.size = Some(bytes);
            let tooltip = RowTooltip::default()
                .text(&FileItem::new(entry))
                .unwrap_or_default();
            tooltip
                .lines()
                .find(|line| line.starts_with("Size:"))
                .map(str::to_owned)
        };
        assert_eq!(size_line(4_486).as_deref(), Some("Size: 4.38 KB"));
        assert_eq!(size_line(1).as_deref(), Some("Size: 1 byte"));
        assert_eq!(size_line(912).as_deref(), Some("Size: 912 bytes"));
    }

    /// An item's tooltip is Explorer's infotip, with only what is known,
    /// or its full path while searching.
    ///
    /// parity: VIEW-001, VIEW-041, VIEW-042
    #[test]
    fn an_item_shows_its_infotip_or_its_full_path_while_searching() {
        let mut entry = file_entry("Notes 2.txt");
        entry.type_label = "Text document".into();
        entry.size = Some(2_048);
        entry.modified = Some(1_789_378_200);
        let item = FileItem::new(entry);
        assert_eq!(
            RowTooltip::default().text(&item),
            Some(format!(
                "Type: Text document\nSize: {}\nDate modified: {}",
                format::short_size(2_048),
                format::date_short_time_text(Some(1_789_378_200))
            ))
        );
        assert_eq!(
            RowTooltip::FullPath.text(&item).as_deref(),
            Some("/tmp/ox-test/Notes 2.txt")
        );

        let mut folder = folder_entry("Photos");
        folder.modified = Some(1_789_378_200);
        std::sync::Arc::make_mut(&mut folder.meta).created = Some(1_789_000_000);
        assert_eq!(
            RowTooltip::default().text(&FileItem::new(folder.clone())),
            Some(format!(
                "Date created: {}",
                format::date_short_time_text(Some(1_789_000_000))
            )),
            "a folder shows when it was created, as Explorer's infotip does"
        );
        std::sync::Arc::make_mut(&mut folder.meta).created = None;
        let unknown = FileItem::new(folder);
        assert_eq!(
            RowTooltip::default().text(&unknown),
            None,
            "nothing Explorer shows is known: no infotip"
        );
        assert_eq!(
            tooltip_text(
                RowTooltip::Name,
                TooltipCell::Item,
                &unknown,
                None,
                Some("Photos".to_owned())
            ),
            Some("Photos".to_owned()),
            "a name cut short is still read in full"
        );
        assert_eq!(
            tooltip_text(RowTooltip::Name, TooltipCell::Item, &unknown, None, None),
            None
        );
    }

    /// With Folder Options' "Show pop-up description for folder and
    /// desktop items" off, an item shows no infotip, only its name when
    /// that is cut short, and a column its own tooltip as before.
    ///
    /// parity: VIEW-042
    #[test]
    fn pop_up_descriptions_off_leave_only_a_name_cut_short() {
        let mut entry = file_entry("Notes 2.txt");
        entry.type_label = "Text document".into();
        entry.size = Some(2_048);
        let file = FileItem::new(entry);
        assert!(RowTooltip::Name.text(&file).is_some(), "an infotip by default");
        assert_eq!(RowTooltip::NameOnly.text(&file), None);
        assert_eq!(
            tooltip_text(RowTooltip::NameOnly, TooltipCell::Item, &file, None, None),
            None
        );
        assert_eq!(
            tooltip_text(
                RowTooltip::NameOnly,
                TooltipCell::Item,
                &file,
                None,
                Some("Notes 2.txt".to_owned())
            ),
            Some("Notes 2.txt".to_owned())
        );
        assert_eq!(
            tooltip_text(
                RowTooltip::NameOnly,
                TooltipCell::Column,
                &file,
                Some("Own".to_owned()),
                None
            ),
            Some("Own".to_owned())
        );
    }

    /// The item cell shows the infotip, under its full name when that is
    /// cut short; other columns show only their own tooltip, their full
    /// text when cut short, or the path while searching.
    ///
    /// parity: VIEW-001, VIEW-041, VIEW-042
    #[test]
    fn each_cell_shows_its_own_tooltip_or_the_infotip() {
        let file = FileItem::new({
            let mut entry = file_entry("A long report name.txt");
            entry.type_label = "Text document".into();
            entry
        });
        let tip = RowTooltip::Name.text(&file).expect("a file's type is known");
        assert_eq!(
            tooltip_text(RowTooltip::Name, TooltipCell::Item, &file, None, None),
            Some(tip.clone())
        );
        assert_eq!(
            tooltip_text(
                RowTooltip::Name,
                TooltipCell::Item,
                &file,
                None,
                Some("A long report name.txt".to_owned())
            ),
            Some(format!("A long report name.txt\n{tip}")),
            "a name cut short is read in full above the infotip"
        );
        assert_eq!(
            tooltip_text(RowTooltip::Name, TooltipCell::Column, &file, None, None),
            None,
            "other columns do not repeat the infotip"
        );
        assert_eq!(
            tooltip_text(
                RowTooltip::Name,
                TooltipCell::Column,
                &file,
                None,
                Some("Text document".to_owned())
            ),
            Some("Text document".to_owned()),
            "a column cut short shows its full text"
        );
        assert_eq!(
            tooltip_text(RowTooltip::FullPath, TooltipCell::Column, &file, None, None),
            Some("/tmp/ox-test/A long report name.txt".to_owned()),
            "every cell shows the path while searching"
        );
        assert_eq!(
            tooltip_text(
                RowTooltip::Name,
                TooltipCell::Column,
                &file,
                Some("own".to_owned()),
                None
            ),
            Some("own".to_owned())
        );
    }
}
