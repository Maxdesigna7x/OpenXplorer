// SPDX-License-Identifier: AGPL-3.0-only
//! Rubber-band selection: dragging from blank space, or from the empty part
//! of an unselected details row, draws a rectangle that selects the items
//! it touches while it moves (SEL-012). A click on that empty part, with
//! no drag, still selects the row, as Windows 11's full-row select does.
//!
//! Ports Dolphin's `KItemListRubberBand` and `KItemListController`'s band
//! handling: a plain band selects exactly the items it touches, Shift adds
//! them to the selection the band started from, and Ctrl toggles them. The
//! view scrolls when the pointer nears its edge, and in the details view the
//! band takes whole rows. GTK 4.14's own band applies only when it ends and
//! adds with Ctrl, so the window draws its own: [`banded_selection`] is the
//! rule, the drag gesture feeds it, and the folder pane draws the rectangle.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene};

use super::BrowserWindow;

/// How far the pointer moves before a press on blank space becomes a band.
const BAND_THRESHOLD: f64 = 4.0;

/// How close to the view's edge the pointer starts auto-scrolling, in pixels.
const SCROLL_EDGE: f64 = 48.0;

/// Gentle auto-scroll step just inside the edge zone (px per 16 ms tick).
const SCROLL_STEP_MIN: f64 = 8.0;

/// Auto-scroll step right at the viewport boundary (px per 16 ms tick).
const SCROLL_STEP_EDGE: f64 = 28.0;

/// Maximum auto-scroll step when dragged well outside the viewport (px per 16 ms tick).
const SCROLL_STEP_MAX: f64 = 72.0;

/// How often the view scrolls while the pointer is at or past its edge (~60 Hz).
const SCROLL_TICK: Duration = Duration::from_millis(16);

/// The name of the view's controller that ends a band whose release was
/// lost.
pub(super) const RELEASE_WATCH: &str = "rubber-band-release-watch";

/// What a band does with the selection it starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BandMode {
    /// Selects exactly the touched items.
    Replace,
    /// Adds the touched items (Shift).
    Add,
    /// Toggles the touched items (Ctrl).
    Toggle,
}

impl BandMode {
    /// The mode of a band started with `modifiers` held, as in Dolphin.
    pub(super) fn from_modifiers(modifiers: gdk::ModifierType) -> Self {
        if modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
            BandMode::Toggle
        } else if modifiers.contains(gdk::ModifierType::SHIFT_MASK) {
            BandMode::Add
        } else {
            BandMode::Replace
        }
    }
}

/// The selection a band in `mode` gives: from `initial`, the selection when
/// it started, and `touched`, the items it touches now.
pub(super) fn banded_selection(
    initial: &BTreeSet<u32>,
    touched: &BTreeSet<u32>,
    mode: BandMode,
) -> BTreeSet<u32> {
    match mode {
        BandMode::Replace => touched.clone(),
        BandMode::Add => initial.union(touched).copied().collect(),
        BandMode::Toggle => initial.symmetric_difference(touched).copied().collect(),
    }
}

/// A band being drawn.
#[derive(Debug)]
pub(super) struct Band {
    /// The pane that owns the band, even if focus moves elsewhere.
    pane: super::folder_pane::FolderPane,
    /// The view it is drawn in.
    view: gtk::Widget,
    /// Where it started, in the view's scrolled content.
    start: (f64, f64),
    /// Where the pointer is, in the view.
    pointer: (f64, f64),
    /// The selection it started from.
    initial: BTreeSet<u32>,
    /// What it does with that selection.
    mode: BandMode,
    /// Content bounds of items seen while dragging. Items scrolled away
    /// still leave the selection when the rectangle shrinks past them.
    bounds: BTreeMap<u32, graphene::Rect>,
    /// Scrolls the view while the pointer is at its edge.
    scroll_timer: Option<glib::SourceId>,
}

/// The view's scroll offsets, which turn view points into content points.
fn scroll_offsets(view: &gtk::Widget) -> (f64, f64) {
    let Some(scrollable) = view.dynamic_cast_ref::<gtk::Scrollable>() else {
        return (0.0, 0.0);
    };
    let value = |adjustment: Option<gtk::Adjustment>| adjustment.map_or(0.0, |adjustment| adjustment.value());
    (value(scrollable.hadjustment()), value(scrollable.vadjustment()))
}

/// The rectangle between two points.
fn rect_between(a: (f64, f64), b: (f64, f64)) -> graphene::Rect {
    #[expect(clippy::cast_possible_truncation, reason = "pixel coordinates")]
    let rect = graphene::Rect::new(
        a.0.min(b.0) as f32,
        a.1.min(b.1) as f32,
        (a.0 - b.0).abs() as f32,
        (a.1 - b.1).abs() as f32,
    );
    rect
}

impl BrowserWindow {
    /// Lets a drag from blank space in `view` draw a rubber band, returning the
    /// drag gesture so blank-space click handling can group with it.
    pub(super) fn attach_rubber_band(&self, view: &gtk::Widget) -> gtk::GestureDrag {
        let drag = gtk::GestureDrag::new();
        drag.set_button(gdk::BUTTON_PRIMARY);
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        drag.connect_drag_begin(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            view,
            move |drag, x, y| {
                if window.are_item_clicks_paused() || !window.is_blank_space(&view, x, y) {
                    drag.set_state(gtk::EventSequenceState::Denied);
                    return;
                }
                // On the empty part of a row the band leaves the press to
                // the row until it moves: a click there selects the row on
                // release, as Windows' full-row select does. Once the
                // pointer moves BAND_THRESHOLD, less than GTK's drag
                // threshold, the band claims the press below, so the row
                // neither selects nor drags its item.
                let mode = BandMode::from_modifiers(drag.current_event_state());
                window.begin_band(&view, (x, y), mode);
            }
        ));
        drag.connect_drag_update(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |drag, dx, dy| {
                let Some((x, y)) = drag.start_point() else { return };
                if dx.hypot(dy) < BAND_THRESHOLD && !window.band_is_shown() {
                    return;
                }
                if let Some(band) = window.imp().rubber_band.borrow_mut().as_mut() {
                    band.mode = BandMode::from_modifiers(drag.current_event_state());
                }
                drag.set_state(gtk::EventSequenceState::Claimed);
                window.move_band((x + dx, y + dy));
            }
        ));
        drag.connect_drag_end(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _, _| window.end_band()
        ));
        drag.connect_cancel(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.end_band()
        ));
        // A release the drag never hears of, as some remote and nested
        // sessions lose, must not leave the band drawn over the view: the
        // pointer moving with no button held ends it. The drag forgets its
        // press too, so the next press starts afresh.
        let motion = gtk::EventControllerMotion::new();
        motion.set_name(Some(RELEASE_WATCH));
        motion.connect_motion(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            drag,
            move |motion, _, _| window.end_band_released(motion, &drag)
        ));
        motion.connect_leave(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            drag,
            move |motion| window.end_band_released(motion, &drag)
        ));
        view.add_controller(motion);
        view.connect_unmap(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.end_band()
        ));
        for pane in self
            .all_folder_panes()
            .into_iter()
            .filter(|pane| view.is_ancestor(*pane))
        {
            pane.model().selection().connect_items_changed(glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                pane,
                move |_, _, _, _| {
                    let changed = window
                        .imp()
                        .rubber_band
                        .borrow()
                        .as_ref()
                        .is_some_and(|band| band.pane == pane);
                    if changed {
                        window.end_band();
                    }
                }
            ));
        }
        view.add_controller(drag.clone());
        drag
    }

    /// Starts a band at `point` in `view`, in `mode`.
    pub(super) fn begin_band(&self, view: &gtk::Widget, point: (f64, f64), mode: BandMode) {
        self.end_band();
        let (dx, dy) = scroll_offsets(view);
        let initial = self
            .folder_pane()
            .model()
            .selected_positions()
            .into_iter()
            .collect();
        self.imp().rubber_band.replace(Some(Band {
            pane: self.folder_pane().clone(),
            view: view.clone(),
            start: (point.0 + dx, point.1 + dy),
            pointer: point,
            initial,
            mode,
            bounds: BTreeMap::new(),
            scroll_timer: None,
        }));
    }

    /// Whether a band is drawn now.
    fn band_is_shown(&self) -> bool {
        self.imp()
            .rubber_band
            .borrow()
            .as_ref()
            .is_some_and(|band| band.pane.rubber_band_shown())
    }

    /// Moves the band's free corner to `pointer` in its view: selects what
    /// it touches, draws it, and scrolls the view at its edge.
    pub(super) fn move_band(&self, pointer: (f64, f64)) {
        if let Some(band) = self.imp().rubber_band.borrow_mut().as_mut() {
            band.pointer = pointer;
        }
        self.update_band();
        self.scroll_at_edge();
    }

    /// Selects what the band touches and draws it where it is now.
    fn update_band(&self) {
        let mut state = self.imp().rubber_band.borrow_mut();
        let Some(band) = state.as_mut() else { return };
        let pane = band.pane.clone();
        let (dx, dy) = scroll_offsets(&band.view);
        let start = (band.start.0 - dx, band.start.1 - dy);
        // Drawn where the pointer drags it, in every view, as Explorer
        // draws its band; in the details view it still takes whole rows.
        let rect = rect_between(start, band.pointer);
        let content_rect = rect_between(band.start, (band.pointer.0 + dx, band.pointer.1 + dy));
        // Always test both X and Y against each item's visual bounds so dragging
        // in the empty margin outside Details columns never selects rows.
        let full_rows = false;
        for (position, row) in pane.owners().shown_items(&band.view) {
            let Some(mut bounds) = row.compute_bounds(&band.view) else {
                continue;
            };
            #[expect(clippy::cast_possible_truncation, reason = "pixel coordinates")]
            bounds.offset(dx as f32, dy as f32);
            band.bounds.insert(position, bounds);
        }
        let touched = touched_positions(&band.bounds, &content_rect, full_rows);
        let selected = banded_selection(&band.initial, &touched, band.mode);
        let positions: Vec<u32> = selected.into_iter().collect();
        let shown = band.view.clone();
        drop(state);
        pane.model().select_positions(&positions);
        pane.show_rubber_band(&shown, Some(&rect));
    }

    /// Scrolls the band's view while the pointer is near its edge, moving
    /// the band with it.
    fn scroll_at_edge(&self) {
        let needs_timer = {
            let state = self.imp().rubber_band.borrow();
            state
                .as_ref()
                .is_some_and(|band| band.scroll_timer.is_none() && edge_step(band) != (0.0, 0.0))
        };
        if !needs_timer {
            return;
        }
        let timer = glib::timeout_add_local(
            SCROLL_TICK,
            glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || window.scroll_band_view()
            ),
        );
        if let Some(band) = self.imp().rubber_band.borrow_mut().as_mut() {
            band.scroll_timer = Some(timer);
        }
    }

    /// One scroll tick: scrolls the view toward the pointer's edge, or
    /// stops once the pointer has left it.
    fn scroll_band_view(&self) -> glib::ControlFlow {
        let step = {
            let mut state = self.imp().rubber_band.borrow_mut();
            let Some(band) = state.as_mut() else {
                return glib::ControlFlow::Break;
            };
            let step = edge_step(band);
            if step == (0.0, 0.0) {
                band.scroll_timer = None;
                return glib::ControlFlow::Break;
            }
            let scrollable = band.view.dynamic_cast_ref::<gtk::Scrollable>().cloned();
            (scrollable, step)
        };
        let mut moved = false;
        if let (Some(scrollable), (dx, dy)) = step {
            for (adjustment, delta) in [(scrollable.hadjustment(), dx), (scrollable.vadjustment(), dy)] {
                if let Some(adjustment) = adjustment.filter(|_| delta != 0.0) {
                    let before = adjustment.value();
                    adjustment.set_value(before + delta);
                    moved |= (adjustment.value() - before).abs() > f64::EPSILON;
                }
            }
        }
        if !moved {
            if let Some(band) = self.imp().rubber_band.borrow_mut().as_mut() {
                band.scroll_timer = None;
            }
            return glib::ControlFlow::Break;
        }
        self.update_band();
        glib::ControlFlow::Continue
    }

    /// Ends the band and resets `drag` when `motion`'s event, a move over
    /// the view or the pointer leaving it, comes with no button held: the
    /// release was lost.
    fn end_band_released(&self, motion: &gtk::EventControllerMotion, drag: &gtk::GestureDrag) {
        let released = !motion
            .current_event_state()
            .contains(gdk::ModifierType::BUTTON1_MASK);
        if released && self.imp().rubber_band.borrow().is_some() {
            self.end_band();
            drag.reset();
        }
    }

    /// Ends the band: the selection stays as it was drawn.
    pub(super) fn end_band(&self) {
        let Some(mut band) = self.imp().rubber_band.take() else {
            return;
        };
        if let Some(timer) = band.scroll_timer.take() {
            timer.remove();
        }
        band.pane.show_rubber_band(&band.view, None);
    }
}

/// Pixels scrolled per tick along one axis for a pointer at `at` within `0..size`.
/// Starts gently inside `SCROLL_EDGE` and accelerates smoothly when dragged past
/// the viewport edge, matching GNOME Files / GTK 4 rubber-band feel.
fn axis_step(at: f64, size: f64) -> f64 {
    let (sign, depth) = if at < SCROLL_EDGE {
        (-1.0, SCROLL_EDGE - at)
    } else if at > size - SCROLL_EDGE {
        (1.0, at - (size - SCROLL_EDGE))
    } else {
        return 0.0;
    };
    let norm = depth / SCROLL_EDGE;
    let step = if norm <= 1.0 {
        SCROLL_STEP_MIN + (SCROLL_STEP_EDGE - SCROLL_STEP_MIN) * norm * norm
    } else {
        let extra = (norm - 1.0).min(2.5);
        SCROLL_STEP_EDGE + (SCROLL_STEP_MAX - SCROLL_STEP_EDGE) * (extra / 2.5)
    };
    sign * step.min(SCROLL_STEP_MAX)
}

/// How far a tick scrolls the band's view: toward the edge the pointer is
/// near, across and down; nothing away from the edges.
fn edge_step(band: &Band) -> (f64, f64) {
    let (x, y) = band.pointer;
    let width = f64::from(band.view.width());
    let height = f64::from(band.view.height());
    (axis_step(x, width), axis_step(y, height))
}

/// The band being drawn, kept by the window.
pub(super) type BandState = RefCell<Option<Band>>;

/// Hit-tests in content coordinates, including cached bounds of rows that
/// have scrolled outside GTK's realized viewport.
/// Checks both X and Y (treating zero-width vertical or zero-height horizontal
/// drags as lines that still hit items they pass through, while ignoring drags
/// completely outside the items' horizontal bounds).
fn touched_positions(
    bounds: &BTreeMap<u32, graphene::Rect>,
    rect: &graphene::Rect,
    full_rows: bool,
) -> BTreeSet<u32> {
    let rx1 = rect.x();
    let rx2 = rx1 + rect.width();
    let ry1 = rect.y();
    let ry2 = ry1 + rect.height();
    bounds
        .iter()
        .filter_map(|(position, b)| {
            let bx1 = b.x();
            let bx2 = bx1 + b.width();
            let by1 = b.y();
            let by2 = by1 + b.height();
            let y_hits = by1 < ry2 && ry1 < by2 || (ry1 == ry2 && by1 <= ry1 && ry1 <= by2);
            let x_hits = full_rows
                || (bx1 < rx2 && rx1 < bx2)
                || (rx1 == rx2 && bx1 <= rx1 && rx1 <= bx2);
            (x_hits && y_hits).then_some(*position)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(positions: &[u32]) -> BTreeSet<u32> {
        positions.iter().copied().collect()
    }

    /// A plain band selects what it touches, Shift adds that to the
    /// selection it started from and Ctrl toggles it, as in Dolphin.
    ///
    /// parity: SEL-012
    #[test]
    fn a_band_replaces_adds_or_toggles_what_it_touches() {
        let initial = set(&[1, 2]);
        let touched = set(&[2, 3]);
        assert_eq!(
            banded_selection(&initial, &touched, BandMode::Replace),
            set(&[2, 3])
        );
        assert_eq!(
            banded_selection(&initial, &touched, BandMode::Add),
            set(&[1, 2, 3])
        );
        assert_eq!(
            banded_selection(&initial, &touched, BandMode::Toggle),
            set(&[1, 3])
        );
        let ctrl_shift = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK;
        assert_eq!(BandMode::from_modifiers(ctrl_shift), BandMode::Toggle);
        assert_eq!(
            BandMode::from_modifiers(gdk::ModifierType::SHIFT_MASK),
            BandMode::Add
        );
        let bounds = BTreeMap::from([
            (1, graphene::Rect::new(0.0, 100.0, 80.0, 30.0)),
            (2, graphene::Rect::new(0.0, 200.0, 80.0, 30.0)),
        ]);
        let wide = graphene::Rect::new(0.0, 0.0, 80.0, 250.0);
        let short = graphene::Rect::new(0.0, 0.0, 80.0, 150.0);
        assert_eq!(touched_positions(&bounds, &wide, false), set(&[1, 2]));
        assert_eq!(
            touched_positions(&bounds, &short, false),
            set(&[1]),
            "scrolled-away rows leave a shrinking band"
        );
    }

    #[test]
    fn edge_scroll_accelerates_past_the_viewport_boundary() {
        assert_eq!(axis_step(300.0, 600.0), 0.0);
        let gentle = axis_step(600.0 - SCROLL_EDGE + 4.0, 600.0);
        let at_edge = axis_step(600.0, 600.0);
        let outside = axis_step(660.0, 600.0);
        let far = axis_step(900.0, 600.0);
        assert!(gentle >= SCROLL_STEP_MIN && gentle < at_edge);
        assert!((at_edge - SCROLL_STEP_EDGE).abs() < 1e-6);
        assert!(outside > at_edge && outside < SCROLL_STEP_MAX);
        assert!((far - SCROLL_STEP_MAX).abs() < 1e-6);
        assert!((axis_step(0.0, 600.0) + at_edge).abs() < 1e-6);
    }
}
