// SPDX-License-Identifier: AGPL-3.0-only
//! The details view: Name, Date modified, Type and Size columns, with
//! Folder path in place of Date modified while searching, and the columns
//! the user adds from the header's menu ([`column_choice`]).
//!
//! Matches the `.column-head` / `.file-row` grid in `v2.0.0:desktop/ui/style.css`
//! and `renderRows` / `applyColumnLayout` in `v2.0.0:desktop/ui/app.js`. Columns
//! start at the widths [`column_widths`] works out and sort by clicking
//! their headers; sizes are right-aligned under a left-aligned Size title.
//! [`DetailsView`] is the widget; it keeps its titles' sort arrows in step
//! with the sort order and reports the column widths once a resize
//! settles. [`column_fit`] fits and nudges columns from their titles;
//! [`column_text`] says what each column shows.

mod column_choice;
mod column_fit;
pub(crate) mod column_text;
mod group_headers;
mod select_all;

pub(crate) use group_headers::{GroupTitle, GROUPED_CLASS};

/// The rows' grouped model, if any, shared with the cells' position map.
type SharedGrouping = Rc<std::cell::RefCell<Option<GroupedSelection>>>;

/// The heading rows of the details view whose accessible name is bound to
/// their heading's title.
type HeadingTitles = Rc<std::cell::RefCell<Vec<(glib::WeakRef<gtk::ColumnViewRow>, glib::Binding)>>>;

/// Unbinds `row`'s name from a heading's title, and drops the bindings of
/// rows that are gone.
fn forget_heading_title(titles: &HeadingTitles, row: &gtk::ColumnViewRow) {
    titles.borrow_mut().retain(|(weak, binding)| {
        let keep = weak.upgrade().is_some_and(|bound| bound != *row);
        if !keep {
            binding.unbind();
        }
        keep
    });
}

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use ox_core::format::DateStyle;
use ox_core::settings::{ColumnWidth, ColumnWidths};

pub(crate) use column_choice::{chosen_from_keys, without_leading_name, FOLLOWING_NAME};
pub(crate) use column_text::shown_cell_text;

use crate::folder_view::cells::{self, CellLayout, CellOwners, ViewRows};
use crate::folder_view::column_keys;
use crate::folder_view::column_titles;
use crate::folder_view::column_widths;
use crate::folder_view::grid::{CollapsedGroups, GroupSlot, GroupedSelection};
use crate::folder_view::item::FileItem;
use crate::folder_view::model::{self, FolderModel};
use crate::folder_view::row_reuse::{file_of, RowModel};
use crate::folder_view::sorting::{SortColumn, SortDirection, SortOrder};
use crate::folder_view::tree::FolderTree;
use crate::window::widget_tree::toggle_class;

/// Icon edge in details rows: 16 pixels, as Windows 11 File Explorer's
/// (owner decision 2026-11-06; the web's `.name-cell svg` was 21).
const ROW_ICON_SIZE: i32 = 16;

/// How long column widths must stay unchanged before they are saved, so a
/// drag saves once instead of on every pixel.
const RESIZE_SETTLE: Duration = Duration::from_millis(500);

/// The signal a [`DetailsView`] emits once the column widths have stayed
/// unchanged for [`RESIZE_SETTLE`].
const COLUMNS_RESIZED: &str = "columns-resized";

/// The signal a [`DetailsView`] emits once the user dragged a column to
/// another place.
const COLUMNS_CHOSEN: &str = "columns-chosen";

/// The Name column's cells: the item's icon beside its name, after the
/// arrow of a folder that expands in `tree`, or a group's heading.
fn name_factory(owners: &Rc<CellOwners>, tree: &FolderTree, rows: &ViewRows) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    cells::connect_mapped_file_cells(&factory, CellLayout::DetailsRow, ROW_ICON_SIZE, owners, rows);
    cells::connect_expanders(&factory, tree);
    factory
}

/// The CSS class of a column's cell in a group's heading row, which
/// carries the heading's line on across the column.
const HEADING_RULE_CLASS: &str = "group-rule";

/// The cells of the Date modified, Folder path, Type or Size column: one
/// dim label, registered in `owners`, which dims the cells of cut items.
/// Dates are written in the style `dates` holds when a cell is bound.
fn text_factory(
    column: SortColumn,
    owners: &Rc<CellOwners>,
    dates: &Rc<Cell<DateStyle>>,
    rows: &ViewRows,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let setup_owners = Rc::clone(owners);
    let rows = rows.clone();
    factory.connect_setup(move |factory, object| {
        let label = cells::dim_cell_text();
        if column == SortColumn::Size {
            // `.file-row .size-cell{text-align:right}`
            label.set_xalign(1.0);
        }
        let list_item = cells::as_list_item(object);
        list_item.set_child(Some(&label));
        setup_owners.register_mapped(&label, list_item, factory, &rows);
        cells::show_row_tooltip(
            &label,
            &setup_owners,
            column_text::cell_tooltip(column),
            cells::TooltipCell::Column,
        );
    });
    let bind_owners = Rc::clone(owners);
    let dates = Rc::clone(dates);
    factory.connect_bind(move |_, object| {
        let list_item = cells::as_list_item(object);
        let label = list_item.child().and_downcast::<gtk::Inscription>();
        let is_heading = list_item.item().is_some_and(|item| item.is::<GroupSlot>());
        if let Some(label) = label.as_ref() {
            if !label.is_visible() {
                label.set_visible(true);
            }
            if is_heading {
                // A heading's row: the line goes on across the column.
                if label.text().is_some() {
                    label.set_text(None);
                }
                CellOwners::unstyle_cell(label);
                if list_item.is_selectable() {
                    list_item.set_selectable(false);
                }
                if list_item.is_activatable() {
                    list_item.set_activatable(false);
                }
            } else {
                if !list_item.is_selectable() {
                    list_item.set_selectable(true);
                }
                if !list_item.is_activatable() {
                    list_item.set_activatable(true);
                }
            }
            toggle_class(label, HEADING_RULE_CLASS, is_heading);
        }
        if let (Some(item), Some(label)) = (cells::bound_item(list_item), label) {
            let text = shown_cell_text(column, &item, dates.get(), bind_owners.counts_items());
            if label.text().as_deref() != Some(text.as_str()) {
                label.set_text(Some(&text));
            }
            bind_owners.style_cell(&label, &item);
            if column == SortColumn::Size {
                column_text::request_item_count(&label, &item, &bind_owners);
            }
        }
    });
    factory
}

/// What the columns' cells share: the registry they are kept in, how dates
/// are written, the folders that expand, and the map from the rows to the
/// listing, which lists group headings among the items while grouped.
struct CellContext {
    owners: Rc<CellOwners>,
    dates: Rc<Cell<DateStyle>>,
    tree: FolderTree,
    positions: ViewRows,
}

impl std::fmt::Debug for CellContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CellContext")
            .field("dates", &self.dates)
            .finish_non_exhaustive()
    }
}

impl CellContext {
    /// The factory of `column`'s cells.
    fn factory(&self, column: SortColumn) -> gtk::SignalListItemFactory {
        match column {
            SortColumn::Name => name_factory(&self.owners, &self.tree, &self.positions),
            _ => text_factory(column, &self.owners, &self.dates, &self.positions),
        }
    }
}

/// A resizable column showing `column`, sorted by its header.
fn new_view_column(column: SortColumn, cells: &CellContext) -> gtk::ColumnViewColumn {
    let factory = cells.factory(column);
    let view_column = gtk::ColumnViewColumn::new(Some(column.label()), Some(factory));
    view_column.set_id(Some(column.as_str()));
    view_column.set_resizable(true);
    view_column.set_sorter(Some(&model::column_sorter(column)));
    view_column
}

/// The details columns a window has room for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DetailsColumns {
    /// Name, Date modified (or Folder path), Type and Size.
    #[default]
    All,
    /// Name and Size only, in a compact window (the 680-pixel rules in
    /// `style.css` hide Date modified and Type); a search keeps Name and
    /// Folder path.
    NameAndSize,
}

/// What the view lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DetailsListing {
    /// A folder's items.
    #[default]
    Folder,
    /// The results of a search, which show Folder path in place of Date
    /// modified (`columnFields` in app.js, VIEW-042).
    SearchResults,
    /// The Recycle Bin's items, which show Original location and Date
    /// deleted in place of Date modified (VIEW-062).
    RecycleBin,
}

/// Whether `listing` has `column` at all, whatever the room.
pub(crate) const fn lists_column(listing: DetailsListing, column: SortColumn) -> bool {
    match column {
        SortColumn::Modified => matches!(listing, DetailsListing::Folder),
        SortColumn::FolderPath => matches!(listing, DetailsListing::SearchResults),
        SortColumn::OriginalLocation | SortColumn::Deleted => matches!(listing, DetailsListing::RecycleBin),
        _ => true,
    }
}

/// Whether settings save `column`'s width while the view lists
/// `listing`: of the columns sharing a saved width, the one the listing
/// has, else the first.
fn saves_width(column: SortColumn, listing: DetailsListing) -> bool {
    let shared = column_widths::settings_column(column);
    let sharing = || {
        SortColumn::ALL
            .into_iter()
            .filter(move |other| column_widths::settings_column(*other) == shared)
    };
    let owner = sharing()
        .find(|other| lists_column(listing, *other))
        .or_else(|| sharing().next());
    owner == Some(column)
}

/// Whether `column` is shown in a window with room for `columns` while it
/// lists `listing` (the `.searching` rules of `style.css` included), when
/// the user chose to show the columns in `chosen`.
fn is_column_shown(
    column: SortColumn,
    columns: DetailsColumns,
    listing: DetailsListing,
    chosen: &[SortColumn],
) -> bool {
    let is_roomy = matches!(columns, DetailsColumns::All);
    let is_search = matches!(listing, DetailsListing::SearchResults);
    lists_column(listing, column)
        && match column {
            SortColumn::Name | SortColumn::FolderPath | SortColumn::OriginalLocation => true,
            SortColumn::Deleted => is_roomy,
            _ if !chosen.contains(&column) => false,
            SortColumn::Size => is_roomy || !is_search,
            _ => is_roomy,
        }
}

mod imp {
    use std::cell::{Cell, OnceCell, RefCell};
    use std::sync::OnceLock;

    use gtk::glib;
    use gtk::glib::subclass::Signal;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;

    use super::{DetailsColumns, DetailsListing, COLUMNS_CHOSEN, COLUMNS_RESIZED};
    use crate::folder_view::sorting::SortColumn;

    /// Private state of [`super::DetailsView`].
    #[derive(Default)]
    pub(crate) struct DetailsView {
        /// Scrolls the column view; the view's only child. The column view
        /// must be the scroller's direct child: GTK then builds rows only
        /// for the part of the list on screen.
        pub(super) scroller: gtk::ScrolledWindow,
        /// The rows and their column titles.
        pub(super) column_view: gtk::ColumnView,
        /// The pending report of settled column widths, restarted by every
        /// width change. A `RefCell`, as a `Cell` of a type that is not
        /// `Copy` cannot be debug-printed.
        pub(super) resize_timer: RefCell<Option<glib::SourceId>>,
        /// The column titles' sort arrows, in column order; set by
        /// [`super::DetailsView::new`].
        pub(super) carets: OnceCell<Vec<gtk::Widget>>,
        /// The check box before the Name title that selects every item
        /// or none (SEL-014).
        pub(super) select_all: OnceCell<gtk::CheckButton>,
        /// The columns the window has room for.
        pub(super) columns: Cell<DetailsColumns>,
        /// Whether the view lists a folder or search results.
        pub(super) listing: Cell<DetailsListing>,
        /// The columns the user chose to show after Name, in their order.
        pub(super) chosen: RefCell<Vec<SortColumn>>,
        /// Set while the view puts its own columns in order, which is not
        /// the user reordering them.
        pub(super) arranging: Cell<bool>,
        /// Size's narrowest width when the view was last laid out, so a
        /// new font or text size is noticed ([`super::DetailsView::fit_size_to_its_font`]).
        pub(super) size_minimum: Cell<u32>,
        /// What the cells share, set by [`super::DetailsView::new`].
        pub(super) cells: OnceCell<super::CellContext>,
        /// The folder's selection model, while the view shows it.
        pub(super) items: RefCell<Option<gtk::MultiSelection>>,
        /// The model the rows show, over the folder's own.
        pub(super) row_model: OnceCell<crate::folder_view::row_reuse::RowModel>,
        /// Names each item's group while the folder is grouped.
        pub(super) group_title: RefCell<Option<super::GroupTitle>>,
        /// The rows' model while the folder is grouped, shared with the
        /// cells' position map.
        pub(super) grouping: super::SharedGrouping,
        /// The groups collapsed under their headings, which the folder
        /// model shares.
        pub(super) collapsed: RefCell<super::CollapsedGroups>,
    }

    impl std::fmt::Debug for DetailsView {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("DetailsView")
                .field("columns", &self.columns)
                .field("listing", &self.listing)
                .field("grouped", &self.group_title.borrow().is_some())
                .finish_non_exhaustive()
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for DetailsView {
        const NAME: &'static str = "OxDetailsView";
        type Type = super::DetailsView;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for DetailsView {
        fn signals() -> &'static [Signal] {
            static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
            SIGNALS.get_or_init(|| {
                vec![
                    Signal::builder(COLUMNS_RESIZED).build(),
                    Signal::builder(COLUMNS_CHOSEN).build(),
                ]
            })
        }

        fn constructed(&self) {
            self.parent_constructed();
            let column_view = &self.column_view;
            column_view.add_css_class("files");
            column_view.set_show_row_separators(false);
            column_view.set_show_column_separators(false);
            // Titles are dragged to reorder the columns (VIEW-034).
            column_view.set_reorderable(true);
            column_view.set_tab_behavior(gtk::ListTabBehavior::Item);
            self.scroller.set_child(Some(column_view));
            self.scroller.set_parent(&*self.obj());
        }

        fn dispose(&self) {
            self.obj().cancel_resize_report();
            // The rows go first, while every column and header is still
            // there to take its cells back: the column view lets go of
            // its columns only when it is finalized, which may come later
            // than its window (a task holding the window ends after it
            // closed), and GTK 4.22 was seen to crash there removing a
            // column's cells.
            self.column_view.set_header_factory(None::<&gtk::ListItemFactory>);
            self.column_view.set_model(None::<&gtk::SelectionModel>);
            self.scroller.unparent();
            // A column titles' menu still open goes with the view.
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    // `GtkColumnView` cannot be subclassed, so the view wraps its scroller
    // and gives it all of its own size, as a `GtkBinLayout` would; the
    // view lays it out itself to see each new layout.
    impl WidgetImpl for DetailsView {
        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            self.scroller.measure(orientation, for_size)
        }

        /// A new font or text size lays the view out again, with its
        /// styles applied: once Size's text has a new width, Size is fitted
        /// to it after this layout.
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.scroller.allocate(width, height, baseline, None);
            // The column titles' menu is a popover of this view.
            let children = std::iter::successors(self.obj().first_child(), WidgetExt::next_sibling);
            for popover in children.filter_map(|child| child.downcast::<gtk::Popover>().ok()) {
                popover.present();
            }
            let minimum = self.obj().size_minimum();
            if self.size_minimum.replace(minimum) != minimum {
                let view = self.obj().downgrade();
                glib::idle_add_local_once(move || {
                    if let Some(view) = view.upgrade() {
                        view.fit_size_to_its_font();
                    }
                });
            }
        }
    }
}

glib::wrapper! {
    /// The details view: a column view of the folder's items in a
    /// scroller, sorted by its column titles.
    pub(crate) struct DetailsView(ObjectSubclass<imp::DetailsView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl DetailsView {
    fn row_model(&self) -> &RowModel {
        self.imp().row_model.get().expect("view initialized")
    }

    /// Whether the view is connected to the current selection. The
    /// reusable adapter can remain attached to GTK while it is empty.
    #[cfg(test)]
    pub(crate) fn shows_items(&self) -> bool {
        self.row_model().shows_items()
    }

    /// A details view over `model` whose cells are registered in
    /// `owners`. It completes the model's sorter and sorts by Name
    /// ascending, but shows no model until the window makes it the visible
    /// view.
    pub(crate) fn new(model: &FolderModel, owners: &Rc<CellOwners>) -> Self {
        let view: Self = glib::Object::new();
        view.imp().collapsed.replace(Rc::clone(model.collapsed_groups()));
        let column_view = view.column_view();
        let grouping = Rc::clone(&view.imp().grouping);
        let cells = CellContext {
            owners: Rc::clone(owners),
            dates: Rc::default(),
            tree: model.tree().clone(),
            positions: ViewRows::new(Rc::new(move |row| match grouping.borrow().as_ref() {
                Some(grouped) => grouped.item_at(row),
                None => Some(row),
            })),
        };
        let grid = column_view;
        view.imp()
            .row_model
            .set(RowModel::new(
                grid,
                owners,
                &cells.positions,
                glib::clone!(
                    #[weak]
                    grid,
                    #[upgrade_or_default]
                    move || {
                        let height = grid.height();
                        if height <= 0 {
                            return None;
                        }
                        u32::try_from(height / 18 + 2).ok()
                    }
                ),
            ))
            .expect("row model initialized once");
        for column in SortColumn::ALL {
            column_view.append_column(&new_view_column(column, &cells));
        }
        view.imp().chosen.replace(column_choice::default_chosen());
        view.imp()
            .cells
            .set(cells)
            .expect("DetailsView::new sets the cells' context once");
        view.apply_column_widths(None);
        view.show_fitting_columns();
        view.watch_column_widths();
        if let Some(sorter) = column_view.sorter() {
            model.attach_column_sorter(&sorter);
        }
        model.tree().mark_arrows_on(column_view);
        view.add_sort_carets();
        view.add_select_all(model.selection());
        view.install_column_fit();
        view.follow_column_drags();
        column_keys::make_titles_keyboard_operable(&view);
        view.describe_rows(model);
        view.sort_by(SortOrder::DEFAULT);
        view
    }

    /// Names each row after its item and tells screen readers how many
    /// rows the folder has, drawn or not (`aria-label` and
    /// `aria-rowcount` in `renderRows`).
    fn describe_rows(&self, model: &FolderModel) {
        let column_view = self.column_view();
        cells::label_view(column_view.upcast_ref());
        let rows = gtk::SignalListItemFactory::new();
        // A heading row's name follows its heading's title: the grouped
        // model retitles a heading in place when the groups change, and GTK
        // does not bind the row again for the same object.
        let titles: HeadingTitles = Rc::default();
        let unbind_titles = Rc::clone(&titles);
        self.cells().owners.set_detail_row_factory(&rows);
        let owners = Rc::clone(&self.cells().owners);
        rows.connect_bind(move |_, object| {
            if let Some(row) = object.downcast_ref::<gtk::ColumnViewRow>() {
                forget_heading_title(&titles, row);
                let item = row.item();
                if let Some(item) = file_of(item.clone()) {
                    owners.name_detail_row(row, &item);
                    row.set_selectable(true);
                    row.set_activatable(true);
                } else if let Some(heading) = item.and_downcast_ref::<GroupSlot>() {
                    // A heading takes the keyboard, but is neither
                    // selected nor opened.
                    let title = heading
                        .bind_property("text", row, "accessible-label")
                        .sync_create()
                        .build();
                    titles.borrow_mut().push((row.downgrade(), title));
                    row.set_selectable(false);
                    row.set_activatable(false);
                }
            }
        });
        rows.connect_unbind(move |_, object| {
            if let Some(row) = object.downcast_ref::<gtk::ColumnViewRow>() {
                forget_heading_title(&unbind_titles, row);
            }
        });
        column_view.set_row_factory(Some(&rows));
        model.selection().connect_items_changed(glib::clone!(
            #[weak]
            column_view,
            move |selection, _, _, _| {
                let count = i32::try_from(selection.n_items()).unwrap_or(i32::MAX);
                let columns = column_view
                    .columns()
                    .iter::<gtk::ColumnViewColumn>()
                    .filter_map(Result::ok)
                    .filter(gtk::ColumnViewColumn::is_visible)
                    .count();
                column_view.update_relation(&[
                    gtk::accessible::Relation::RowCount(count),
                    gtk::accessible::Relation::ColCount(i32::try_from(columns).unwrap_or(i32::MAX)),
                ]);
            }
        ));
    }

    /// The column view, which holds the selection model, the sorter and
    /// the keyboard focus.
    pub(crate) fn column_view(&self) -> &gtk::ColumnView {
        &self.imp().column_view
    }

    /// The adjustment of the vertical scroll position.
    pub(crate) fn vadjustment(&self) -> gtk::Adjustment {
        self.imp().scroller.vadjustment()
    }

    /// What `column` shows for the first `limit` items the view lists.
    pub(crate) fn cell_texts(&self, column: SortColumn, limit: u32) -> Vec<String> {
        let Some(items) = self.row_model().items() else {
            return Vec::new();
        };
        (0..items.n_items().min(limit))
            .filter_map(|position| items.item(position).and_downcast::<FileItem>())
            .map(|item| shown_cell_text(column, &item, self.date_style(), self.counts_items()))
            .collect()
    }

    /// The room a fitted Name keeps for the item check boxes before the
    /// icons, besides the icon's own: none while items have no boxes.
    pub(crate) fn name_check_room(&self) -> f64 {
        let context = self.cells();
        if context.owners.shows_item_checks() {
            cells::row_check_room(context.tree.is_expandable())
        } else {
            0.0
        }
    }

    /// The cells' shared context, which `new` sets.
    fn cells(&self) -> &CellContext {
        self.imp()
            .cells
            .get()
            .expect("DetailsView::new sets the cells' context")
    }

    /// How dates are written.
    pub(crate) fn date_style(&self) -> DateStyle {
        self.cells().dates.get()
    }

    /// Writes dates in `style` (VIEW-004), redrawing the date cells
    /// shown.
    pub(crate) fn set_date_style(&self, style: DateStyle) {
        if self.cells().dates.replace(style) != style {
            for column in [SortColumn::Modified, SortColumn::Created, SortColumn::Deleted] {
                self.redraw_column(column);
            }
        }
    }

    /// Whether folders in the Size column say how many items they hold.
    pub(crate) fn counts_items(&self) -> bool {
        self.cells().owners.counts_items()
    }

    /// Makes folders in the Size column count their items, or not,
    /// redrawing the Size cells shown: a count already made hides at once,
    /// and shows again once counting is back on (VIEW-037).
    pub(crate) fn set_counts_items(&self, counts: bool) {
        if self.counts_items() != counts {
            self.cells().owners.set_counts_items(counts);
            self.redraw_column(SortColumn::Size);
        }
    }

    /// Binds every shown cell of `column` again, through a new factory.
    pub(crate) fn redraw_column(&self, column: SortColumn) {
        if let Some(view_column) = self.column(column) {
            view_column.set_factory(Some(&self.cells().factory(column)));
        }
    }

    /// The column view's column for `column`.
    pub(crate) fn column(&self, column: SortColumn) -> Option<gtk::ColumnViewColumn> {
        let columns = self.column_view().columns();
        (0..columns.n_items())
            .filter_map(|position| columns.item(position).and_downcast::<gtk::ColumnViewColumn>())
            .find(|candidate| candidate.id().as_deref() == Some(column.as_str()))
    }

    /// Each details column with the column view's column that shows it.
    fn view_columns(&self) -> impl Iterator<Item = (SortColumn, gtk::ColumnViewColumn)> + '_ {
        SortColumn::ALL
            .into_iter()
            .filter_map(|column| Some((column, self.column(column)?)))
    }

    /// Shows the columns a window with room for `columns` has.
    pub(crate) fn show_columns(&self, columns: DetailsColumns) {
        self.imp().columns.set(columns);
        self.show_fitting_columns();
    }

    /// Shows the columns of `listing`: Folder path in place of Date
    /// modified for search results, Original location and Date deleted in
    /// the Recycle Bin. A view sorted by a column only another listing
    /// has, such as Folder path in a folder, goes back to sorting by name;
    /// the Sort menu's columns sort every listing.
    pub(crate) fn show_listing(&self, listing: DetailsListing) {
        let earlier = self.imp().listing.replace(listing);
        if earlier != listing {
            self.carry_shared_widths(earlier, listing);
        }
        self.show_fitting_columns();
        let column = self.sort_order().column;
        if !lists_column(listing, column) && !SortColumn::IN_SORT_MENU.contains(&column) {
            self.sort_by(SortOrder::DEFAULT);
        }
    }

    /// What the view lists now: a folder, search results or the Recycle
    /// Bin.
    pub(crate) fn listing(&self) -> DetailsListing {
        self.imp().listing.get()
    }

    /// Gives each column `listing` brings in the width of the column it
    /// shares a saved width with in `earlier`, so a width the user set in
    /// one listing holds in the other (Date deleted and Date modified).
    fn carry_shared_widths(&self, earlier: DetailsListing, listing: DetailsListing) {
        for (column, view_column) in self.view_columns() {
            if !lists_column(listing, column) || lists_column(earlier, column) {
                continue;
            }
            let shared = column_widths::settings_column(column);
            let partner = SortColumn::ALL.into_iter().find(|other| {
                *other != column
                    && lists_column(earlier, *other)
                    && column_widths::settings_column(*other) == shared
            });
            if let Some(partner) = partner.and_then(|partner| self.column(partner)) {
                view_column.set_fixed_width(partner.fixed_width());
            }
        }
    }

    /// Shows the columns the room and the listing call for, and hides the
    /// others.
    fn show_fitting_columns(&self) {
        let columns = self.imp().columns.get();
        let listing = self.imp().listing.get();
        let chosen = self.imp().chosen.borrow().clone();
        let changes: Vec<(gtk::ColumnViewColumn, bool)> = self
            .view_columns()
            .map(|(column, view_column)| {
                let shown = is_column_shown(column, columns, listing, &chosen);
                (view_column, shown)
            })
            .filter(|(view_column, shown)| view_column.is_visible() != *shown)
            .collect();
        for (view_column, shown) in changes {
            view_column.set_visible(shown);
        }
    }

    /// Applies saved column widths. Name keeps expanding until the user
    /// saved a width for it, as in `applyColumnLayout`.
    pub(crate) fn apply_column_widths(&self, saved: Option<&ColumnWidths>) {
        let size_minimum = self.size_minimum();
        for (column, view_column) in self.view_columns() {
            let mut width = column_widths::start_width(column, saved);
            // Size starts wide enough for its text in the list's font, also
            // from a saved width narrower than that.
            if column == SortColumn::Size {
                width = width.map(|width| width.max(size_minimum));
            }
            view_column.set_expand(width.is_none());
            view_column.set_fixed_width(column_widths::fixed_width(column, width));
        }
        // Applying widths is not a resize by the user: reporting it would
        // save widths the user never set.
        self.cancel_resize_report();
    }

    /// The narrowest width Size may have, in the pixels settings save:
    /// room for [`column_widths::SIZE_THAT_FITS`] as the Size column writes
    /// it, measured in the list's own font, which follows the desktop's
    /// font and the text size ([`column_widths::size_minimum`]).
    pub(crate) fn size_minimum(&self) -> u32 {
        let text = ox_core::format::column_size_text(Some(column_widths::SIZE_THAT_FITS));
        let width = self.column_view().create_pango_layout(Some(&text)).pixel_size().0;
        column_widths::size_minimum(width)
    }

    /// Widens Size to [`Self::size_minimum`] when the list's font has grown
    /// past it; a wider width stays as it is.
    pub(crate) fn fit_size_to_its_font(&self) {
        let Some(size) = self.column(SortColumn::Size) else {
            return;
        };
        let narrowest = column_widths::fixed_width(SortColumn::Size, Some(self.size_minimum()));
        if size.fixed_width() >= 0 && size.fixed_width() < narrowest {
            size.set_fixed_width(narrowest);
        }
    }

    /// The widths the user set, in the form settings save them. Name
    /// counts only once it has a width of its own.
    pub(crate) fn widths_to_save(&self) -> Vec<ColumnWidth> {
        let listing = self.imp().listing.get();
        let saved = self
            .view_columns()
            .filter(|(column, _)| saves_width(*column, listing));
        let widths = saved.filter_map(|(column, view_column)| {
            let pixels = column_widths::saved_width(column, view_column.fixed_width())?;
            let column = column_widths::settings_column(column);
            Some(ColumnWidth { column, pixels })
        });
        widths.collect()
    }

    /// Calls `on_resized` with every column width, in the form settings
    /// save them, once a resize has settled for [`RESIZE_SETTLE`].
    pub(crate) fn connect_columns_resized(
        &self,
        on_resized: impl Fn(Vec<ColumnWidth>) + 'static,
    ) -> glib::SignalHandlerId {
        self.connect_closure(
            COLUMNS_RESIZED,
            false,
            glib::closure_local!(move |view: DetailsView| on_resized(view.widths_to_save())),
        )
    }

    /// Restarts the wait for settled widths whenever a column's width
    /// changes, as it does while the user drags a title's edge.
    fn watch_column_widths(&self) {
        for (_, view_column) in self.view_columns() {
            view_column.connect_fixed_width_notify(glib::clone!(
                #[weak(rename_to = view)]
                self,
                move |_| {
                    view.restart_resize_timer();
                    view.respan_headings();
                }
            ));
            view_column.connect_visible_notify(glib::clone!(
                #[weak(rename_to = view)]
                self,
                move |_| view.respan_headings()
            ));
        }
    }

    /// Lays each group heading out across its row again: another column's
    /// width can change the row's while Name's stays.
    fn respan_headings(&self) {
        let column_view = self.column_view();
        let mut pending = vec![column_view.clone().upcast::<gtk::Widget>()];
        while let Some(widget) = pending.pop() {
            if let Some(cell) = widget.downcast_ref::<cells::FileCell>() {
                cell.respan_heading();
                continue;
            }
            pending.extend(std::iter::successors(
                widget.first_child(),
                WidgetExt::next_sibling,
            ));
        }
    }

    /// A column's width changed: reports the widths once they have stayed
    /// unchanged for [`RESIZE_SETTLE`].
    fn restart_resize_timer(&self) {
        self.cancel_resize_report();
        let report = glib::clone!(
            #[weak(rename_to = view)]
            self,
            move || view.report_settled_widths()
        );
        let timer = glib::timeout_add_local_once(RESIZE_SETTLE, report);
        self.imp().resize_timer.replace(Some(timer));
    }

    /// The widths have settled: tells the [`COLUMNS_RESIZED`] handlers.
    fn report_settled_widths(&self) {
        // The timer has fired; removing it again would be a GLib error.
        self.imp().resize_timer.take();
        self.emit_by_name::<()>(COLUMNS_RESIZED, &[]);
    }

    /// Drops the pending report of settled widths, if there is one.
    fn cancel_resize_report(&self) {
        if let Some(pending) = self.imp().resize_timer.take() {
            pending.remove();
        }
    }

    /// Sorts by `order`.
    pub(crate) fn sort_by(&self, order: SortOrder) {
        let column_view = self.column_view();
        let sort_type = order.direction.to_sort_type();
        if self.sort_order().column != order.column {
            // GTK updates the sort indicator only on the column it sorts by
            // now, so the previously sorted title would keep a stale
            // `ascending` or `descending` class. Clearing the sorter first
            // resets it.
            column_view.sort_by_column(None, sort_type);
        }
        column_view.sort_by_column(self.column(order.column).as_ref(), sort_type);
    }

    /// The column and direction the view sorts by (Name ascending while
    /// unsorted).
    pub(crate) fn sort_order(&self) -> SortOrder {
        self.primary_sort().unwrap_or(SortOrder::DEFAULT)
    }

    /// The column and direction the view sorts by, or `None` while
    /// unsorted.
    pub(crate) fn primary_sort(&self) -> Option<SortOrder> {
        let sorter = self.column_view().sorter();
        let sorter = sorter.and_downcast::<gtk::ColumnViewSorter>()?;
        let id = sorter.primary_sort_column()?.id()?;
        let column = SortColumn::from_key(&id)?;
        let direction = SortDirection::from_sort_type(sorter.primary_sort_order());
        Some(SortOrder { column, direction })
    }

    /// Gives the titles Windows' sort chevrons, which follow the view's
    /// sorter from now on.
    fn add_sort_carets(&self) {
        let carets = column_titles::style_titles(self.column_view());
        self.imp()
            .carets
            .set(carets)
            .expect("DetailsView::new adds the carets once");
        self.show_sort_caret();
        let Some(sorter) = self.column_view().sorter() else {
            return;
        };
        sorter.connect_changed(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_, _| view.show_sort_caret()
        ));
    }

    /// Shows the sorted column's chevron, pointing its way, and clears
    /// the others.
    fn show_sort_caret(&self) {
        if let Some(carets) = self.imp().carets.get() {
            column_titles::show_sort_caret(carets, self.primary_sort());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use ox_core::settings::Column;

    use super::*;
    use crate::test_support::harness::{wait_for, wait_until};

    /// A details view over an empty model, as a new window builds it.
    fn new_details_view() -> DetailsView {
        let model = FolderModel::new();
        DetailsView::new(&model, &CellOwners::new())
    }

    /// The last widths a view reported, `None` until it reports any.
    type ReportedWidths = Rc<RefCell<Option<Vec<ColumnWidth>>>>;

    /// The widths `view` reports once its next resize settles, filled in
    /// by its `columns-resized` handler.
    fn reported_widths(view: &DetailsView) -> ReportedWidths {
        let reported = ReportedWidths::default();
        let sink = Rc::clone(&reported);
        view.connect_columns_resized(move |widths| {
            sink.replace(Some(widths));
        });
        reported
    }

    /// The columns shown with room for `columns` while listing `listing`.
    fn shown_columns(columns: DetailsColumns, listing: DetailsListing) -> Vec<SortColumn> {
        let chosen = column_choice::default_chosen();
        let shown = SortColumn::ALL
            .into_iter()
            .filter(|column| is_column_shown(*column, columns, listing, &chosen));
        shown.collect()
    }

    #[test]
    fn a_compact_window_keeps_only_name_and_size() {
        let compact = shown_columns(DetailsColumns::NameAndSize, DetailsListing::Folder);
        let roomy = shown_columns(DetailsColumns::All, DetailsListing::Folder);

        assert_eq!(compact, [SortColumn::Name, SortColumn::Size]);
        assert_eq!(
            roomy,
            [
                SortColumn::Name,
                SortColumn::Modified,
                SortColumn::Type,
                SortColumn::Size
            ]
        );
    }

    /// parity: VIEW-042
    #[test]
    fn search_results_show_folder_path_in_place_of_date_modified() {
        let roomy = shown_columns(DetailsColumns::All, DetailsListing::SearchResults);
        let compact = shown_columns(DetailsColumns::NameAndSize, DetailsListing::SearchResults);

        assert_eq!(
            roomy,
            [
                SortColumn::Name,
                SortColumn::FolderPath,
                SortColumn::Type,
                SortColumn::Size
            ]
        );
        assert_eq!(compact, [SortColumn::Name, SortColumn::FolderPath]);
    }

    /// parity: VIEW-014
    #[gtk::test]
    fn the_sort_order_reads_back_and_one_arrow_shows_it() {
        let view = new_details_view();
        assert_eq!(view.sort_order(), SortOrder::DEFAULT);
        let size_descending = SortOrder {
            column: SortColumn::Size,
            direction: SortDirection::Descending,
        };
        view.sort_by(size_descending);
        assert_eq!(view.sort_order(), size_descending);
        assert_eq!(
            column_titles::shown_carets(view.column_view()),
            [None, None, None, Some(SortDirection::Descending)]
        );
    }

    /// Folder path has a saved width of its own (`parentUri`).
    ///
    /// parity: VIEW-028, VIEW-042
    #[gtk::test]
    fn a_settled_resize_reports_the_widths_settings_save() {
        let view = new_details_view();
        let reported = reported_widths(&view);
        let type_column = view.column(SortColumn::Type).expect("a Type column");
        type_column.set_fixed_width(200);
        wait_until("the resize to settle", || reported.borrow().is_some());
        let expected = [
            ColumnWidth {
                column: Column::Modified,
                pixels: 176.0,
            },
            ColumnWidth {
                column: Column::ParentUri,
                pixels: 330.0,
            },
            ColumnWidth {
                column: Column::Type,
                pixels: 200.0,
            },
            ColumnWidth {
                column: Column::Size,
                pixels: f64::from(view.size_minimum()),
            },
            ColumnWidth {
                column: Column::Created,
                pixels: 176.0,
            },
            ColumnWidth {
                column: Column::Extension,
                pixels: 90.0,
            },
            ColumnWidth {
                column: Column::Owner,
                pixels: 110.0,
            },
            ColumnWidth {
                column: Column::Permissions,
                pixels: 110.0,
            },
        ];
        assert_eq!(
            reported.take().as_deref(),
            Some(&expected[..]),
            "Name fills the space, so it has no width to save"
        );
    }

    /// parity: VIEW-028
    #[gtk::test]
    fn applying_saved_widths_is_not_reported_as_a_resize() {
        let view = new_details_view();
        let reported = reported_widths(&view);
        let saved = ColumnWidths {
            name: Some(300),
            ..ColumnWidths::default()
        };
        view.apply_column_widths(Some(&saved));
        wait_for(RESIZE_SETTLE * 2);
        assert_eq!(*reported.borrow(), None, "nothing was resized");
    }
}
