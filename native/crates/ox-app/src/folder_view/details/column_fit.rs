// SPDX-License-Identifier: AGPL-3.0-only
//! Fitting and nudging the details columns: a double-click on a title's
//! resize edge, or Home on a focused title, fits the column to the widest
//! text among the first 2,000 shown items; Left and Right on a focused
//! title make it 10 pixels narrower or wider. Dragged widths stay within
//! the column's limits, and Name stops filling the spare width once it
//! has a width of its own; wider columns then scroll sideways.
//!
//! A fitted column is never narrower than its title, as in Windows File
//! Explorer, and [`DetailsView::fit_all_columns`] fits every shown column
//! at once: Windows' "Size all columns to fit" and Ctrl+plus on the
//! number pad (VIEW-072).
//!
//! Ports `fitColumn`, `setColumnWidth` and the `.column-resizer` handlers
//! of `renderColumns` in `v2.0.0:desktop/ui/app.js` (VIEW-028, VIEW-029,
//! VIEW-030). GTK draws the resize edge itself and has no widget for it,
//! so the title stands in for the web app's focusable separator. Every
//! change goes through the column's fixed width, so it is saved like a
//! drag once it settles.

use gtk::prelude::*;
use gtk::{gdk, glib};

use super::{shown_cell_text, DetailsView};
use crate::folder_view::column_widths;
#[cfg(test)]
use crate::folder_view::item::FileItem;
use crate::folder_view::sorting::SortColumn;

/// The most items a fitted column is measured against (`fitColumn`).
const FIT_ITEM_LIMIT: u32 = 2_000;

/// How close to a title's end edge a double-click fits the column.
const RESIZE_EDGE: f64 = 10.0;

/// How many pixels Left and Right change a focused title's column.
const NUDGE_STEP: i32 = 10;

/// What a title says about its edge (`handle.title` in app.js).
const TITLE_TOOLTIP: &str =
    crate::i18n::message_id("Drag to resize · double-click to fit loaded items (up to 2,000)");

impl DetailsView {
    /// Lets the titles fit and nudge their columns, and keeps dragged
    /// widths within the columns' limits.
    pub(super) fn install_column_fit(&self) {
        let Some(header) = self.header() else { return };
        for (column, title) in self.titles(&header) {
            title.set_focusable(true);
            title.set_tooltip_text(Some(ox_core::i18n::gettext_static(TITLE_TOOLTIP)));
            describe_resizing(&title, column);
            let keys = gtk::EventControllerKey::new();
            keys.connect_key_pressed(glib::clone!(
                #[weak(rename_to = view)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, key, _, _| view.title_key(column, key)
            ));
            title.add_controller(keys);
        }
        // Track edge clicks ourselves by (column, Instant) instead of relying on
        // GTK's GestureClick `n_press == 2`: when press 1 lands on a column's
        // resize handle, GtkColumnViewTitle's internal GestureDrag claims press 1
        // and cancels our GestureClick, which resets GTK's `n_press` back to 1
        // on the second click!
        let last_edge_click: std::rc::Rc<std::cell::Cell<Option<(SortColumn, std::time::Instant)>>> =
            std::rc::Rc::default();
        let double_click = gtk::GestureClick::new();
        double_click.set_button(gdk::BUTTON_PRIMARY);
        double_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        double_click.connect_pressed(glib::clone!(
            #[weak(rename_to = view)]
            self,
            #[weak]
            header,
            move |gesture, presses, x, y| {
                #[expect(clippy::cast_possible_truncation, reason = "pointer coordinates")]
                let pt = gtk::graphene::Point::new(x as f32, y as f32);
                let Some(in_header) = view.column_view().compute_point(&header, &pt) else {
                    last_edge_click.set(None);
                    return;
                };
                if in_header.y() < 0.0 || in_header.y() > header.height() as f32 {
                    last_edge_click.set(None);
                    return;
                }
                let Some(column) = view.column_at_edge(&header, f64::from(in_header.x())) else {
                    last_edge_click.set(None);
                    return;
                };
                let now = std::time::Instant::now();
                let window_ms = gtk::Settings::default()
                    .map_or(400_u64, |s| u64::try_from(s.gtk_double_click_time().max(250)).unwrap_or(400));
                let is_double = presses == 2
                    || last_edge_click.get().is_some_and(|(prev_col, prev_at)| {
                        prev_col == column
                            && now.saturating_duration_since(prev_at)
                                <= std::time::Duration::from_millis(window_ms)
                    });
                if !is_double {
                    last_edge_click.set(Some((column, now)));
                    return;
                }
                last_edge_click.set(None);
                gesture.set_state(gtk::EventSequenceState::Claimed);
                view.fit_column(column);
                // Re-assert once on idle in case GTK's cancelled first-press resize
                // gesture touches fixed_width during teardown.
                let view_weak = view.downgrade();
                glib::idle_add_local_once(move || {
                    if let Some(view) = view_weak.upgrade() {
                        view.fit_column(column);
                    }
                });
            }
        ));
        self.column_view().add_controller(double_click);
        // The list's font is known once it is shown, and Size follows it.
        self.column_view().connect_map(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_| view.fit_size_to_its_font()
        ));
        let titles = self.titles(&header);
        for ((column, view_column), (_, title)) in self.view_columns().zip(titles) {
            // The title holds its column, so the column holds it weakly.
            if let Some(start) = column_widths::saved_width(column, view_column.fixed_width()) {
                title.update_property(&[gtk::accessible::Property::ValueNow(start)]);
            }
            let title = title.downgrade();
            let view = self.downgrade();
            view_column.connect_fixed_width_notify(move |view_column| {
                let width = view_column.fixed_width();
                let saved = column_widths::saved_width(column, width);
                if let (Some(saved), Some(title)) = (saved, title.upgrade()) {
                    title.update_property(&[gtk::accessible::Property::ValueNow(saved)]);
                }
                // -1 is no width of its own. GTK sets 0 when a title's end
                // is dragged past the column's start, which the limits
                // turn into the narrowest width, as for any other drag.
                if width >= 0 {
                    // A column with a width of its own stops filling the
                    // space: after a resize, every width is exact.
                    view_column.set_expand(false);
                    let mut clamped = column_widths::clamped_fixed_width(column, width);
                    // Size never gets narrower than its text in the list's
                    // font, whatever drags or keys ask.
                    if column == SortColumn::Size {
                        if let Some(view) = view.upgrade() {
                            let narrowest = column_widths::fixed_width(column, Some(view.size_minimum()));
                            clamped = clamped.max(narrowest);
                        }
                    }
                    if clamped != width {
                        view_column.set_fixed_width(clamped);
                    }
                }
            });
        }
    }

    /// The column view's row of titles.
    pub(crate) fn header(&self) -> Option<gtk::Widget> {
        self.column_view()
            .first_child()
            .filter(|child| child.css_name() == "header")
    }

    /// Each column with its title, in column order.
    fn titles(&self, header: &gtk::Widget) -> Vec<(SortColumn, gtk::Widget)> {
        let titles = std::iter::successors(header.first_child(), WidgetExt::next_sibling);
        self.column_order().into_iter().zip(titles).collect()
    }

    /// The shown column whose title ends within [`RESIZE_EDGE`] of `x`,
    /// a position in `header`. For the last visible column (whose visual
    /// divider is inset by 14px in `folder-views.css`), matches both the
    /// visual divider and the outer edge.
    fn column_at_edge(&self, header: &gtk::Widget, x: f64) -> Option<SortColumn> {
        let titles = self.titles(header);
        let shown: Vec<(SortColumn, gtk::graphene::Rect)> = titles
            .iter()
            .filter(|(_, title)| title.is_visible())
            .filter_map(|(column, title)| Some((*column, title.compute_bounds(header)?)))
            .collect();
        let last_idx = shown.len().checked_sub(1);
        shown
            .iter()
            .enumerate()
            .find(|(idx, (_, bounds))| {
                let right = f64::from(bounds.x() + bounds.width());
                let at_outer = (right - x).abs() <= RESIZE_EDGE;
                let at_last_divider = Some(*idx) == last_idx && ((right - 14.0) - x).abs() <= RESIZE_EDGE;
                at_outer || at_last_divider
            })
            .map(|(_, (column, _))| *column)
    }

    /// Fits the column whose title ends at `x`, a position in `header`,
    /// as a double-click on its resize edge does; `false` when no title
    /// ends there.
    fn fit_column_at_edge(&self, header: &gtk::Widget, x: f64) -> bool {
        let Some(column) = self.column_at_edge(header, x) else {
            return false;
        };
        self.fit_column(column);
        true
    }

    /// Left, Right and Home on `column`'s focused title.
    fn title_key(&self, column: SortColumn, key: gdk::Key) -> glib::Propagation {
        match key {
            gdk::Key::Left | gdk::Key::KP_Left => self.nudge_column(column, -NUDGE_STEP),
            gdk::Key::Right | gdk::Key::KP_Right => self.nudge_column(column, NUDGE_STEP),
            gdk::Key::Home | gdk::Key::KP_Home => self.fit_column(column),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    /// Makes `column` `step` pixels wider (narrower when negative), from
    /// the width it has on screen, within its limits.
    pub(crate) fn nudge_column(&self, column: SortColumn, step: i32) {
        let Some(view_column) = self.column(column) else {
            return;
        };
        let fixed = view_column.fixed_width();
        let current = if fixed > 0 {
            fixed
        } else {
            self.header()
                .and_then(|header| {
                    let titles = self.titles(&header);
                    let title = titles.into_iter().find(|(shown, _)| *shown == column)?.1;
                    Some(title.width())
                })
                .unwrap_or_default()
        };
        view_column.set_expand(false);
        view_column.set_fixed_width(column_widths::clamped_fixed_width(column, current + step));
    }

    /// The width `column` has, in the pixels settings save and Choose
    /// Details shows: its own width, or for Name filling the spare width,
    /// the width of its title on screen.
    pub(crate) fn width_on_screen(&self, column: SortColumn) -> u32 {
        let fixed = self
            .column(column)
            .map_or(-1, |view_column| view_column.fixed_width());
        let on_screen = || {
            let header = self.header()?;
            let titles = self.titles(&header);
            let title = titles.into_iter().find(|(shown, _)| *shown == column)?.1;
            let bounds = title.compute_bounds(&title)?;
            #[expect(clippy::cast_possible_truncation, reason = "a title's width fits in i32")]
            let width = bounds.width().round() as i32;
            Some(width)
        };
        let width = if fixed > 0 { Some(fixed) } else { on_screen() };
        let saved = width.and_then(|width| column_widths::saved_width(column, width));
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a saved width is a positive number of pixels"
        )]
        let pixels = saved.map(|saved| saved.round() as u32);
        pixels
            .or_else(|| column_widths::start_width(column, None))
            .unwrap_or(*column_widths::width_limits(column).start())
    }

    /// Gives `column` a width of its own, `width` pixels as settings save
    /// it, as Choose Details does; Name then stops filling the spare
    /// width. The width is saved as a drag's is.
    pub(crate) fn set_column_width(&self, column: SortColumn, width: u32) {
        let Some(view_column) = self.column(column) else {
            return;
        };
        view_column.set_expand(false);
        view_column.set_fixed_width(column_widths::fixed_width(column, Some(width)));
    }

    /// Fits `column` to the widest text among the first
    /// [`FIT_ITEM_LIMIT`] shown items (`fitColumn`), and never narrower
    /// than its title, as Windows File Explorer fits a column.
    pub(crate) fn fit_column(&self, column: SortColumn) {
        let Some(view_column) = self.column(column) else {
            return;
        };
        let mut widest = self.widest_text(column);
        if column == SortColumn::Name {
            widest += self.name_check_room();
            if self.column_view().has_css_class("has-folder-arrows") {
                widest += 18.0;
            }
        }
        let width = column_widths::fitted_width(column, widest);
        let fitted = column_widths::fixed_width(column, Some(width));
        let title = self.title_width(column);
        let fixed = if title > fitted {
            column_widths::clamped_fixed_width(column, title)
        } else {
            fitted
        };
        view_column.set_expand(false);
        view_column.set_fixed_width(fixed);
    }

    /// Fits every shown column, as [`Self::fit_column`] fits one: Windows
    /// File Explorer's "Size all columns to fit" and Ctrl+plus on the
    /// number pad (VIEW-072).
    pub(crate) fn fit_all_columns(&self) {
        let shown: Vec<SortColumn> = self
            .view_columns()
            .filter(|(_, view_column)| view_column.is_visible())
            .map(|(column, _)| column)
            .collect();
        for column in shown {
            self.fit_column(column);
        }
    }

    /// The width `column`'s title needs to show its whole label: what its
    /// label and sort indicator need, and the title's padding and border
    /// around them. The title itself cannot say: GTK gives a title its
    /// column's fixed width whatever it holds.
    pub(crate) fn title_width(&self, column: SortColumn) -> i32 {
        let Some(header) = self.header() else { return 0 };
        let titles = self.titles(&header);
        let Some((_, title)) = titles.into_iter().find(|(shown, _)| *shown == column) else {
            return 0;
        };
        let Some(content) = title.first_child() else {
            return 0;
        };
        let needed = content.measure(gtk::Orientation::Horizontal, -1).1;
        // `width()` leaves out the title's own padding and border; its
        // bounds, its border box, include them.
        let outer = title.compute_bounds(&title).map_or(0.0, |bounds| bounds.width());
        #[expect(clippy::cast_possible_truncation, reason = "a title's width fits in i32")]
        let padding = ((f64::from(outer) - f64::from(title.width())).ceil() as i32).max(0);
        needed + padding
    }

    /// The middle of `column`'s shown title, a position in the titles'
    /// row.
    pub(crate) fn title_middle(&self, column: SortColumn) -> Option<f64> {
        let header = self.header()?;
        let titles = self.titles(&header);
        let (_, title) = titles
            .into_iter()
            .find(|(shown, title)| *shown == column && title.is_visible())?;
        let bounds = title.compute_bounds(&header)?;
        Some(f64::from(bounds.x() + bounds.width() / 2.0))
    }

    /// The shown column whose title is under `x`, a position in the
    /// titles' row, as the titles' menu fits the column it was opened on.
    pub(crate) fn column_at(&self, x: f64) -> Option<SortColumn> {
        let header = self.header()?;
        let titles = self.titles(&header);
        let shown = titles.iter().filter(|(_, title)| title.is_visible());
        shown
            .filter_map(|(column, title)| Some((*column, title.compute_bounds(&header)?)))
            .find(|(_, bounds)| {
                let start = f64::from(bounds.x());
                (start..start + f64::from(bounds.width())).contains(&x)
            })
            .map(|(column, _)| column)
    }

    /// The width in pixels of the widest text `column` shows for the first
    /// [`FIT_ITEM_LIMIT`] items.
    pub(crate) fn widest_text(&self, column: SortColumn) -> f64 {
        let view = self.column_view();
        let Some(model) = view.model() else { return 0.0 };
        let shown = model.n_items().min(FIT_ITEM_LIMIT);
        let widths = (0..shown)
            .filter_map(|position| crate::folder_view::row_reuse::file_of(model.item(position)))
            .map(|item| {
                let text = shown_cell_text(column, &item, self.date_style(), self.counts_items());
                let layout = view.create_pango_layout(Some(&text));
                layout.pixel_size().0
            });
        f64::from(widths.max().unwrap_or_default())
    }
}

/// Tells screen readers that `title` resizes `column` from the keyboard,
/// and within which widths, as the web app's focusable separator did
/// (`aria-label`, `aria-valuemin`, `aria-valuemax`). The title keeps its
/// column's name as its label, so the resize text is its description;
/// [`DetailsView::install_column_fit`] keeps its current width.
fn describe_resizing(title: &gtk::Widget, column: SortColumn) {
    let limits = column_widths::width_limits(column);
    let description = ox_core::i18n::format_message(
        "Resize {label} column: Left and Right change its width, Home fits it",
        &[("label", column.label())],
    );
    title.update_property(&[
        gtk::accessible::Property::Description(&description),
        gtk::accessible::Property::ValueMin(f64::from(*limits.start())),
        gtk::accessible::Property::ValueMax(f64::from(*limits.end())),
    ]);
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gtk::gio;
    use ox_core::settings::{Column, ColumnWidth};

    use super::*;
    use crate::folder_view::cells::CellOwners;
    use crate::folder_view::model::FolderModel;
    use crate::test_support::file_entry;
    use crate::test_support::harness::wait_until;
    use crate::test_support::{window_font, WINDOW_FONT_STACK};

    /// A details view showing files named `names`.
    fn view_of(names: &[&str]) -> (DetailsView, FolderModel) {
        let model = FolderModel::new();
        let store = crate::folder_view::file_store::FileStore::new();
        for name in names {
            store.append(&FileItem::new(file_entry(name)));
        }
        model.set_store(Some(&store));
        let view = DetailsView::new(&model, &CellOwners::new());
        view.column_view().set_model(Some(model.selection()));
        (view, model)
    }

    /// Fitting measures only the first 2,000 shown items: a longer name
    /// sorted after them does not widen the column (`fitColumn`).
    ///
    /// parity: PERF-005
    #[gtk::test]
    fn fitting_measures_at_most_the_first_2000_items() {
        let names: Vec<String> = (0..FIT_ITEM_LIMIT)
            .map(|number| format!("item {number:04}.txt"))
            .collect();
        let mut with_long_name: Vec<&str> = names.iter().map(String::as_str).collect();
        let (bounded, _model) = view_of(&with_long_name);
        with_long_name.push("zz a far longer name than every item before it in this folder.txt");
        let (with_more, model) = view_of(&with_long_name);

        assert_eq!(model.n_items(), FIT_ITEM_LIMIT + 1);
        assert!(
            (with_more.widest_text(SortColumn::Name) - bounded.widest_text(SortColumn::Name)).abs() < 0.5,
            "the 2,001st item is not measured"
        );
    }

    /// Home fits a column to its widest name; Left and Right step it by
    /// 10 pixels, never past its limits. The titles are focusable and
    /// describe their keys to screen readers.
    ///
    /// parity: VIEW-029, VIEW-030
    #[gtk::test]
    fn titles_fit_and_nudge_their_columns() {
        let long_name = "A rather long file name that needs a wide column.txt";
        let (view, _model) = view_of(&["a.txt", long_name]);
        let header = view.header().expect("column titles");
        let titles = view.titles(&header);
        assert!(titles.iter().all(|(_, title)| title.is_focusable()));
        let name = view.column(SortColumn::Name).expect("a Name column");
        assert_eq!(
            view.title_key(SortColumn::Name, gdk::Key::Home),
            glib::Propagation::Stop
        );
        let widest = view.widest_text(SortColumn::Name);
        assert!(widest > 100.0, "the long name was measured");
        let room = view.name_check_room();
        let fitted = column_widths::fitted_width(SortColumn::Name, widest + room);
        assert_eq!(
            name.fixed_width(),
            column_widths::fixed_width(SortColumn::Name, Some(fitted))
        );
        assert!(!name.expands(), "a fitted Name no longer fills the space");

        let size = view.column(SortColumn::Size).expect("a Size column");
        let before = size.fixed_width();
        view.title_key(SortColumn::Size, gdk::Key::Right);
        assert_eq!(size.fixed_width(), before + NUDGE_STEP);
        for _ in 0..20 {
            view.title_key(SortColumn::Size, gdk::Key::Left);
        }
        let narrowest = column_widths::fixed_width(SortColumn::Size, Some(view.size_minimum()));
        assert_eq!(
            size.fixed_width(),
            narrowest,
            "Size stops where its text still fits"
        );
    }

    /// A double-click on a title's end edge fits that column, and the
    /// fitted width is reported to be saved once it settles.
    ///
    /// parity: VIEW-029, VIEW-032
    #[gtk::test]
    fn a_double_click_on_a_resize_edge_fits_and_saves_the_column() {
        let (view, _model) = view_of(&["a.txt", "A rather long file name that needs a wide column.txt"]);
        let window = gtk::Window::builder()
            .default_width(900)
            .default_height(300)
            .child(&view)
            .build();
        window.present();
        let header = view.header().expect("column titles");
        let titles = view.titles(&header);
        let name_title = &titles[0].1;
        wait_until("the titles to be laid out", || name_title.width() > 0);
        let reported = Rc::new(RefCell::new(None));
        let sink = Rc::clone(&reported);
        view.connect_columns_resized(move |widths| {
            sink.replace(Some(widths));
        });
        let bounds = name_title.compute_bounds(&header).expect("a laid-out title");
        let edge = f64::from(bounds.x() + bounds.width()) - 2.0;

        assert!(!view.fit_column_at_edge(&header, f64::from(bounds.x()) + 20.0));
        assert!(view.fit_column_at_edge(&header, edge));

        let name = view.column(SortColumn::Name).expect("a Name column");
        let widest = view.widest_text(SortColumn::Name) + view.name_check_room();
        let fitted = column_widths::fitted_width(SortColumn::Name, widest);
        assert_eq!(
            name.fixed_width(),
            column_widths::fixed_width(SortColumn::Name, Some(fitted))
        );
        wait_until("the fit to be reported", || reported.borrow().is_some());
        let widths: Vec<ColumnWidth> = reported.take().expect("reported widths");
        let saved = widths.iter().find(|width| width.column == Column::Name);
        assert_eq!(saved.map(|width| width.pixels), Some(f64::from(fitted)));
        window.destroy();
    }

    /// "Size all columns to fit" fits every shown column to its widest
    /// text, and a column whose title is wider than its values to the
    /// title; hidden columns keep their widths (VIEW-072).
    ///
    /// parity: VIEW-072
    #[gtk::test]
    fn sizing_all_columns_fits_each_shown_one_and_keeps_its_title_whole() {
        let (view, _model) = view_of(&["a.txt", "A rather long file name that needs a wide column.txt"]);
        let window = gtk::Window::builder()
            .default_width(900)
            .default_height(300)
            .child(&view)
            .build();
        window.present();
        let header = view.header().expect("column titles");
        wait_until("the titles to be laid out", || {
            view.titles(&header)
                .iter()
                .all(|(_, title)| !title.is_visible() || title.width() > 0)
        });
        let hidden: Vec<(SortColumn, i32)> = view
            .view_columns()
            .filter(|(_, column)| !column.is_visible())
            .map(|(column, view_column)| (column, view_column.fixed_width()))
            .collect();
        assert!(!hidden.is_empty(), "some columns are hidden by default");

        view.fit_all_columns();

        for (column, view_column) in view.view_columns().filter(|(_, column)| column.is_visible()) {
            let mut widest = view.widest_text(column);
            if column == SortColumn::Name {
                widest += view.name_check_room();
            }
            let text = column_widths::fixed_width(column, Some(column_widths::fitted_width(column, widest)));
            let title = view.title_width(column);
            assert!(title > 0, "{column:?} has a title");
            let mut expected = text.max(column_widths::clamped_fixed_width(column, title));
            if column == SortColumn::Size {
                // Never narrower than its text in the list's font.
                expected = expected.max(column_widths::fixed_width(column, Some(view.size_minimum())));
            }
            assert_eq!(view_column.fixed_width(), expected, "{column:?}");
            assert!(!view_column.expands(), "{column:?}");
        }
        for (column, width) in hidden {
            let view_column = view.column(column).expect("the column");
            assert_eq!(view_column.fixed_width(), width, "{column:?} stays as it was");
        }
        window.destroy();
    }

    /// Dragging a title's edge sets its column's fixed width; the column
    /// holds it within its limits.
    ///
    /// parity: VIEW-028
    #[gtk::test]
    fn a_dragged_width_stays_within_the_column_limits() {
        let (view, _model) = view_of(&["a.txt"]);
        let name = view.column(SortColumn::Name).expect("a Name column");
        name.set_fixed_width(40);
        assert_eq!(
            name.fixed_width(),
            column_widths::clamped_fixed_width(SortColumn::Name, 40)
        );
        assert!(name.fixed_width() > 140, "Name keeps its 140-pixel minimum");
        name.set_fixed_width(0);
        assert_eq!(
            name.fixed_width(),
            column_widths::clamped_fixed_width(SortColumn::Name, 0),
            "a drag past the column's start leaves the narrowest Name, not none"
        );
        name.set_fixed_width(5_000);
        assert_eq!(
            name.fixed_width(),
            column_widths::clamped_fixed_width(SortColumn::Name, 5_000)
        );
    }

    /// Date modified starts wide enough for a late date and time at 125%
    /// text size (13-pixel text grows to 16.25 pixels) in the window's font
    /// stack (`base.css`), when one of its fonts is installed.
    ///
    /// parity: VIEW-028
    #[gtk::test]
    fn the_default_date_width_fits_a_date_and_time_at_125_percent() {
        let (view, _model) = view_of(&["a.txt"]);
        if let Err(fallback) = window_font(view.column_view()) {
            eprintln!(
                "none of the window's fonts is installed ({fallback} draws instead); nothing to measure"
            );
            return;
        }
        let layout = view
            .column_view()
            .create_pango_layout(Some("12/31/2026 11:59 PM"));
        let mut font = gtk::pango::FontDescription::from_string(WINDOW_FONT_STACK);
        font.set_absolute_size(16.25 * f64::from(gtk::pango::SCALE));
        layout.set_font_description(Some(&font));
        let text = layout.pixel_size().0;
        let column = view.column(SortColumn::Modified).expect("a Date modified column");
        let cell_padding = 12;
        assert!(
            text + cell_padding <= column.fixed_width(),
            "{text} pixels of text in a {}-pixel column",
            column.fixed_width()
        );
    }

    /// The pixels "9,999,999 KB", a Size of 9.5 GB, takes in the list's
    /// own font, which a larger desktop font or text size widens.
    fn size_text_width(view: &DetailsView) -> i32 {
        let text = ox_core::format::column_size_text(Some(9_999_999 * 1024));
        view.column_view().create_pango_layout(Some(&text)).pixel_size().0
    }

    /// The room a Size cell's text has in a Size column `fixed` pixels
    /// wide: its padding (folder-views.css) is 12 pixels at the start and
    /// 26 at the end, the list's own 14 among them.
    fn size_text_room(fixed: i32) -> i32 {
        fixed - 12 - 26
    }

    /// Size's default and narrowest width follow the list's font: with a
    /// font as large as the desktop's at 125% text size, "9,999,999 KB"
    /// still fits a Size column nobody resized, one restored from a saved
    /// width narrower than that, and one dragged as narrow as it goes; a
    /// wider width the user chose is kept.
    ///
    /// parity: VIEW-028
    #[gtk::test]
    fn size_fits_nine_digits_of_kilobytes_in_the_lists_own_font() {
        let (view, _model) = view_of(&["a.txt"]);
        let large = gtk::CssProvider::new();
        large.load_from_string("columnview { font-family: \"Noto Sans\", sans-serif; font-size: 18.3px; }");
        let display = gdk::Display::default().expect("a display");
        gtk::style_context_add_provider_for_display(&display, &large, gtk::STYLE_PROVIDER_PRIORITY_USER);
        let window = gtk::Window::new();
        window.set_child(Some(&view));
        window.present();
        wait_until("the list to be shown", || view.column_view().is_mapped());
        let size = view.column(SortColumn::Size).expect("a Size column");
        let text = size_text_width(&view);
        let fits = |what: &str| {
            assert!(
                text <= size_text_room(size.fixed_width()),
                "{what}: {text} pixels of text in a {}-pixel column",
                size.fixed_width()
            );
        };

        view.apply_column_widths(None);
        fits("the default width");
        let narrow = ox_core::settings::ColumnWidths {
            size: Some(90),
            ..Default::default()
        };
        view.apply_column_widths(Some(&narrow));
        fits("a narrower saved width");
        size.set_fixed_width(0);
        fits("a drag past the column's start");
        let wide = size.fixed_width() + 60;
        size.set_fixed_width(wide);
        assert_eq!(size.fixed_width(), wide, "a wider width the user chose is kept");

        gtk::style_context_remove_provider_for_display(&display, &large);
        window.destroy();
    }

    /// Name fills the spare width until it is resized; then its width is
    /// exact.
    ///
    /// parity: VIEW-031
    #[gtk::test]
    fn name_fills_the_width_until_it_is_resized() {
        let (view, _model) = view_of(&["a.txt"]);
        let name = view.column(SortColumn::Name).expect("a Name column");
        assert!(name.expands());
        name.set_fixed_width(320);
        assert!(!name.expands());
        assert_eq!(name.fixed_width(), 320);
    }
}
