// SPDX-License-Identifier: AGPL-3.0-only
//! Which row a click lands on, and which rows show a cut item, a dragged
//! item or the folder a drag would drop into.
//!
//! GTK 4.14 has no public hit-test for list views, so the views register
//! each cell's content widget with its list item, and a click position is
//! picked and walked up to a registered widget. The web app reads the row
//! from the clicked element instead (`closest('.file-row,.file-tile')` in
//! `v2.0.0:desktop/ui/app.js`).
//!
//! The same registry styles cells by their item: the views style each cell
//! when they bind it, since GTK reuses cells for other items, and the
//! registry restyles the cells on screen when the state changes, as
//! `renderRows` toggles the `cut` and `drag-source` classes of every row.
//! Cut items (CLIP-002) and dragged items (DND-007) fade. The folder under
//! a drag gets the drop highlight (`file-drop-active`, DND-011) on its
//! whole row or tile, which GTK owns: that class is moved as the drag
//! moves and never set while a view binds a cell, because changing a row
//! widget's classes while GTK binds its cells upsets the list's
//! bookkeeping (a Gtk-CRITICAL in `gtk_widget_get_next_sibling`).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;

use super::row_tooltip::RowTooltip;

/// How many cells are registered before the ones that went are first
/// forgotten.
const MIN_OWNERS_BEFORE_PRUNING: usize = 256;
use super::FileCell;
use crate::folder_view::item::FileItem;
use crate::folder_view::shown_name::{shown_name, shows_whole, Extensions};
use crate::thumbnails::PreviewPolicy;
use crate::window::widget_tree::toggle_class;

/// The CSS class of a cell whose item a cut put on the clipboard. The
/// stylesheet draws such cells at half opacity (`.file-row.cut{opacity:.5}`
/// in `v2.0.0:desktop/ui/style.css`).
const CUT_CSS_CLASS: &str = "cut";

/// The CSS class of a cell whose item is hidden, shown only while "Show
/// hidden files" is on; the stylesheet draws it faded, as Windows Explorer
/// and Dolphin do (VIEW-026).
const HIDDEN_CSS_CLASS: &str = "hidden-item";

/// The CSS class of a cell whose item is being dragged out
/// (`.file-dragging .drag-source{opacity:.55}`).
const DRAGGED_CSS_CLASS: &str = "drag-source";

/// The CSS class of the row or tile of the folder a drag would drop into
/// (`.file-drop-active`).
const DROP_TARGET_CSS_CLASS: &str = "file-drop-active";

/// The CSS names of the widgets GTK wraps a row's cells and a tile's
/// content in: a column view's `row` and a grid view's `child`.
const ITEM_WIDGET_NAMES: [&str; 2] = ["row", "child"];

/// Turns the position a list item shows in its view into the listing's
/// position, `None` for a slot that shows no item: grouped Tiles and
/// Content list headings among the items (VIEW-071).
pub(crate) type PositionMap = Rc<dyn Fn(u32) -> Option<u32>>;

/// A cell's content widget and the list item that shows it.
struct CellOwner {
    cell: glib::WeakRef<gtk::Widget>,
    list_item: glib::WeakRef<gtk::ListItem>,
    /// Maps the list item's position, for a view that lists more than
    /// the items.
    positions: Option<PositionMap>,
    /// Set while the cells are only kept for the next items.
    silent: Rc<Cell<bool>>,
    /// What fills the cell in, for a cell of a GTK list.
    factory: Option<glib::WeakRef<gtk::SignalListItemFactory>>,
}

/// A row, or a cell of one, and what fills it in.
pub(crate) struct BoundCell {
    list_item: glib::Object,
    factory: gtk::SignalListItemFactory,
}

impl BoundCell {
    /// Empties the cell, as GTK does before it shows another item.
    pub(crate) fn unbind(&self) {
        self.factory.emit_by_name::<()>("unbind", &[&self.list_item]);
    }

    /// Fills the cell in with its item, as GTK does for a new one.
    pub(crate) fn bind(&self) {
        self.factory.emit_by_name::<()>("bind", &[&self.list_item]);
    }
}

/// A row or tile of a view, and what it shows.
pub(crate) struct ShownRow {
    /// Its position in the view.
    pub position: u32,
    pub item: glib::Object,
    /// The row or tile GTK wraps its cells in.
    pub widget: gtk::Widget,
}

use crate::folder_view::row_reuse::file_of;
const MOST_DETAIL_ROWS: usize = 512;
impl ShownRow {
    /// Whether a drag would drop into the row, or its name is edited.
    pub(crate) fn is_marked(&self) -> bool {
        [DROP_TARGET_CSS_CLASS, "renaming"]
            .iter()
            .any(|class| self.widget.has_css_class(class))
    }
}

/// What the cells of one view share besides the registry.
#[derive(Clone)]
pub(crate) struct ViewRows {
    /// Maps the view's positions to the listing's.
    pub positions: PositionMap,
    /// Set while the view only keeps its rows for the next items, which no
    /// cell then tells of ([`crate::folder_view::row_reuse`]).
    pub silent: Rc<Cell<bool>>,
}

impl std::fmt::Debug for ViewRows {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ViewRows")
            .field("silent", &self.silent)
            .finish_non_exhaustive()
    }
}

impl ViewRows {
    pub(crate) fn new(positions: PositionMap) -> Self {
        Self {
            positions,
            silent: Rc::default(),
        }
    }
}

impl std::fmt::Debug for CellOwner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CellOwner")
            .field("cell", &self.cell)
            .field("list_item", &self.list_item)
            .field("maps_positions", &self.positions.is_some())
            .finish()
    }
}

impl CellOwner {
    /// True while both the cell and its list item exist.
    fn is_alive(&self) -> bool {
        self.cell.upgrade().is_some() && self.list_item.upgrade().is_some()
    }

    /// True when `widget` is this owner's cell.
    fn has_cell(&self, widget: &gtk::Widget) -> bool {
        self.cell.upgrade().is_some_and(|cell| cell == *widget)
    }

    /// The cell and the item its list item shows, while it shows one.
    fn bound_cell(&self) -> Option<(gtk::Widget, FileItem)> {
        let list_item = self.list_item.upgrade()?;
        if self.silent.get() {
            return None;
        }
        let item = file_of(list_item.item())?;
        let cell = self.cell.upgrade()?;
        Some((cell, item))
    }

    /// The cell, while its list item shows `position`.
    fn cell_showing(&self, position: u32) -> Option<gtk::Widget> {
        if self.bound_position() != Some(position) {
            return None;
        }
        self.cell.upgrade()
    }

    /// The position of the item the list item shows, or `None` while it
    /// shows none.
    fn bound_position(&self) -> Option<u32> {
        let list_item = self.list_item.upgrade()?;
        if self.silent.get() {
            return None;
        }
        let position = bound_position(&list_item)?;
        match &self.positions {
            Some(positions) => positions(position),
            None => Some(position),
        }
    }
}

/// The position `list_item` shows in its view, or `None` while it shows
/// nothing.
fn bound_position(list_item: &gtk::ListItem) -> Option<u32> {
    let position = list_item.position();
    let is_bound = position != gtk::INVALID_LIST_POSITION && list_item.item().is_some();
    is_bound.then_some(position)
}

/// The row or tile widget GTK wraps `cell` in.
fn item_widget(cell: &gtk::Widget) -> Option<gtk::Widget> {
    std::iter::successors(cell.parent(), WidgetExt::parent)
        .find(|widget| ITEM_WIDGET_NAMES.contains(&widget.css_name().as_str()))
}

/// Maps cell widgets back to their list items, so a click position can be
/// turned into a row, and styles rows by the state of their item.
#[derive(Debug, Default)]
pub(crate) struct CellOwners {
    detail_rows: RefCell<HashMap<usize, glib::WeakRef<gtk::ColumnViewRow>>>,
    detail_row_factory: glib::WeakRef<gtk::SignalListItemFactory>,
    owners: RefCell<Vec<CellOwner>>,
    icon_options: Cell<ox_core::settings::IconOptions>,
    /// How many owners were left after the cells that went were last
    /// forgotten; see [`CellOwners::register_mapped`].
    alive_after_pruning: Cell<usize>,
    /// The URIs of the items a cut put on the clipboard, whose cells are
    /// dimmed until they are pasted or the clipboard changes.
    cut_uris: RefCell<HashSet<String>>,
    /// The URIs of the items this window's drag carries, dimmed while it
    /// lasts.
    dragged_uris: RefCell<HashSet<String>>,
    /// The row or tile of the folder a drag hovers over, highlighted.
    drop_row: RefCell<Option<glib::WeakRef<gtk::Widget>>>,
    /// What the rows' tooltips name.
    row_tooltip: Cell<RowTooltip>,
    /// Items show no infotip (Folder Options' "Show pop-up description
    /// for folder and desktop items" off).
    hides_infotips: Cell<bool>,
    /// Which items show previews in the folder shown.
    previews: Cell<PreviewPolicy>,
    /// Folders in the Size column say how many items they hold.
    counts_items: Cell<bool>,
    /// Item check boxes are off (SEL-014); on by default, as in Windows 11.
    hides_item_checks: Cell<bool>,
    /// Item check boxes let clicks through to their rows: they wait for
    /// Ctrl and it is not held.
    item_checks_pass_clicks: Cell<bool>,
    /// Whether names show the extensions of known types (VIEW-069).
    extensions: Cell<Extensions>,
    /// The words marked in the names, lower-cased (SRCH-046).
    marked_words: RefCell<Vec<String>>,
}

impl CellOwners {
    pub(crate) fn rows_in(&self, view: &gtk::Widget) -> Vec<ShownRow> {
        let mut rows: Vec<ShownRow> = self
            .owners
            .borrow()
            .iter()
            .filter_map(|owner| {
                let list_item = owner.list_item.upgrade()?;
                let cell = owner.cell.upgrade().filter(ObjectExt::is::<FileCell>)?;
                let widget = item_widget(&cell).filter(|row| row.is_ancestor(view))?;
                Some(ShownRow {
                    position: bound_position(&list_item)?,
                    item: list_item.item()?,
                    widget,
                })
            })
            .collect();
        rows.sort_unstable_by_key(|row| row.position);
        rows
    }

    pub(crate) fn name_detail_row(&self, row: &gtk::ColumnViewRow, item: &FileItem) {
        row.set_accessible_label(&item.entry().name);
        let mut rows = self.detail_rows.borrow_mut();
        // Looked up by address: walking every row for each one bound made
        // building a list's rows quadratic. Rows GTK freed go now and then.
        if rows.len() > MOST_DETAIL_ROWS {
            rows.retain(|_, kept| kept.upgrade().is_some_and(|kept| kept.item().is_some()));
        }
        rows.insert(row.as_ptr() as usize, row.downgrade());
    }

    /// Records what names and describes the Details rows.
    pub(crate) fn set_detail_row_factory(&self, factory: &gtk::SignalListItemFactory) {
        self.detail_row_factory.set(Some(factory));
    }

    /// The rows and cells that show one of `items`, the rows first.
    pub(crate) fn bound_to(&self, items: &HashSet<glib::Object>) -> Vec<BoundCell> {
        let shows = |item: Option<glib::Object>| item.is_some_and(|item| items.contains(&item));
        let mut bound = Vec::new();
        if let Some(factory) = self.detail_row_factory.upgrade() {
            let rows = self.detail_rows.borrow();
            let rows = rows.values().filter_map(glib::WeakRef::upgrade);
            bound.extend(rows.filter(|row| shows(row.item())).map(|row| BoundCell {
                list_item: row.upcast(),
                factory: factory.clone(),
            }));
        }
        bound.extend(self.owners.borrow().iter().filter_map(|owner| {
            let list_item = owner
                .list_item
                .upgrade()
                .filter(|list_item| shows(list_item.item()))?;
            Some(BoundCell {
                list_item: list_item.upcast(),
                factory: owner.factory.as_ref()?.upgrade()?,
            })
        }));
        bound
    }

    /// A shared, empty registry.
    pub(crate) fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    /// Records that `cell` is the content widget of `list_item`, whose
    /// positions `positions` maps to the listing's when the view lists
    /// more than the items, and forgets cells that are gone.
    pub(crate) fn register_mapped(
        &self,
        cell: &impl IsA<gtk::Widget>,
        list_item: &gtk::ListItem,
        factory: &gtk::SignalListItemFactory,
        rows: &ViewRows,
    ) {
        let mut owners = self.owners.borrow_mut();
        // Forgetting the cells that went looks at every cell, so it waits
        // until the list has doubled: a view that makes hundreds of cells
        // at once, as a search's results replacing a big folder do, would
        // otherwise look at every cell for each new one.
        if owners.len() >= (2 * self.alive_after_pruning.get()).max(MIN_OWNERS_BEFORE_PRUNING) {
            owners.retain(CellOwner::is_alive);
            self.alive_after_pruning.set(owners.len());
        }
        owners.push(CellOwner {
            cell: cell.as_ref().downgrade(),
            list_item: list_item.downgrade(),
            positions: Some(Rc::clone(&rows.positions)),
            silent: Rc::clone(&rows.silent),
            factory: Some(factory.downgrade()),
        });
    }

    pub(crate) fn icon_options(&self) -> ox_core::settings::IconOptions {
        self.icon_options.get()
    }

    pub(crate) fn set_icon_options(&self, options: ox_core::settings::IconOptions) {
        if self.icon_options.replace(options) == options {
            return;
        }
        let previews = self.previews();
        for (cell, item) in self.owners.borrow().iter().filter_map(CellOwner::bound_cell) {
            if let Ok(cell) = cell.downcast::<FileCell>() {
                cell.set_icon_options(options);
                cell.show_item_art(&item);
                if item.entry().is_dir {
                    cell.look_up_picture(&item, previews);
                }
            }
        }
    }

    /// What the tooltips of the rows and tiles name now.
    pub(crate) fn row_tooltip(&self) -> RowTooltip {
        self.row_tooltip.get()
    }

    /// Makes the tooltips of the rows and tiles name `tooltip`: full paths
    /// while the window searches, names otherwise.
    pub(crate) fn set_row_tooltip(&self, tooltip: RowTooltip) {
        self.row_tooltip.set(tooltip);
    }

    /// Whether items show no infotip, only a name cut short.
    pub(crate) fn hides_infotips(&self) -> bool {
        self.hides_infotips.get()
    }

    /// Shows the items' infotips, or only names cut short with `hide`.
    pub(crate) fn set_hides_infotips(&self, hide: bool) {
        self.hides_infotips.set(hide);
    }

    /// The item the registered `cell` shows, while it shows one.
    pub(crate) fn item_of(&self, cell: &impl IsA<gtk::Widget>) -> Option<FileItem> {
        let owners = self.owners.borrow();
        let owner = owners.iter().find(|owner| owner.has_cell(cell.as_ref()))?;
        if owner.silent.get() {
            return None;
        }
        file_of(owner.list_item.upgrade()?.item())
    }

    /// Styles `cell`, which shows `item`: dimmed while a cut has `item` on
    /// the clipboard or a drag carries it. The views call this whenever
    /// they bind a cell, since GTK reuses cells for other items.
    pub(crate) fn style_cell(&self, cell: &impl IsA<gtk::Widget>, item: &FileItem) {
        let uri = &item.entry().uri;
        toggle_class(cell, CUT_CSS_CLASS, self.cut_uris.borrow().contains(uri));
        toggle_class(cell, DRAGGED_CSS_CLASS, self.dragged_uris.borrow().contains(uri));
        toggle_class(cell, HIDDEN_CSS_CLASS, item.entry().is_hidden);
    }

    /// Takes an item's styles off `cell`, which shows no item now.
    pub(crate) fn unstyle_cell(cell: &impl IsA<gtk::Widget>) {
        for class in [CUT_CSS_CLASS, DRAGGED_CSS_CLASS, HIDDEN_CSS_CLASS] {
            toggle_class(cell, class, false);
        }
    }

    /// Styles every cell on screen again after the state changed.
    fn restyle_cells(&self) {
        let bound_cells: Vec<(gtk::Widget, FileItem)> = self
            .owners
            .borrow()
            .iter()
            .filter_map(CellOwner::bound_cell)
            .collect();
        for (cell, item) in bound_cells {
            self.style_cell(&cell, &item);
        }
    }

    /// Whether folders in the Size column say how many items they hold.
    pub(crate) fn counts_items(&self) -> bool {
        self.counts_items.get()
    }

    /// Makes folders in the Size column count their items, or not.
    pub(crate) fn set_counts_items(&self, counts: bool) {
        self.counts_items.set(counts);
    }

    /// Which items show previews now.
    pub(crate) fn previews(&self) -> PreviewPolicy {
        self.previews.get()
    }

    /// Makes the items `previews` allows show previews, and looks the
    /// pictures up again in every cell on screen when that changed.
    pub(crate) fn set_previews(&self, previews: PreviewPolicy) {
        if self.previews.replace(previews) != previews {
            self.look_up_pictures(|_| true);
        }
    }

    /// Looks up the custom icon of the item at `uri` again in every cell
    /// that shows it (PROP-016).
    pub(crate) fn refresh_custom_icon(&self, uri: &str) {
        super::custom_icon::forget_own_pictures(uri);
        self.look_up_pictures(|item| item.entry().uri == uri);
    }

    /// Looks up the custom icon or preview again in every cell on screen
    /// whose item `matches`.
    fn look_up_pictures(&self, matches: impl Fn(&FileItem) -> bool) {
        let showing: Vec<(gtk::Widget, FileItem)> = self
            .owners
            .borrow()
            .iter()
            .filter_map(CellOwner::bound_cell)
            .filter(|(_, item)| matches(item))
            .collect();
        let previews = self.previews();
        for (cell, item) in showing {
            if let Some(cell) = cell.downcast_ref::<FileCell>() {
                cell.look_up_picture(&item, previews);
            }
        }
    }

    /// Updates the icon size of every currently bound [`FileCell`] inside
    /// `view` in place, avoiding a factory teardown/recreation on zoom steps.
    pub(crate) fn resize_file_cells_in(&self, view: &impl IsA<gtk::Widget>, icon_size: i32) {
        let view = view.as_ref();
        let showing: Vec<(FileCell, FileItem)> = self
            .owners
            .borrow()
            .iter()
            .filter_map(CellOwner::bound_cell)
            .filter(|(cell, _)| cell.is_ancestor(view))
            .filter_map(|(cell, item)| cell.downcast::<FileCell>().ok().map(|cell| (cell, item)))
            .collect();
        let previews = self.previews();
        for (cell, item) in showing {
            cell.set_icon_size(icon_size);
            cell.bind(&item);
            let name = self.shown_name(&item);
            cell.show_name(&name, &self.marked_words());
            cell.look_up_picture(&item, previews);
        }
    }

    /// Dims the cells of the items at `uris` and no others: the items a cut
    /// put on the clipboard, until they are pasted or the clipboard changes
    /// (CLIP-002, CLIP-009).
    pub(crate) fn show_cut_items(&self, uris: HashSet<String>) {
        if *self.cut_uris.borrow() == uris {
            return;
        }
        self.cut_uris.replace(uris);
        self.restyle_cells();
    }

    /// Dims the cells of the items at `uris` and no others: the items a
    /// drag out of this window carries, until it ends (DND-007).
    pub(crate) fn show_dragged_items(&self, uris: HashSet<String>) {
        if *self.dragged_uris.borrow() == uris {
            return;
        }
        self.dragged_uris.replace(uris);
        self.restyle_cells();
    }

    /// Highlights the row or tile showing `position`, the folder a drag
    /// would drop into, or none (DND-011). Called on every motion of the
    /// drag, so a row GTK has meanwhile reused for another item loses the
    /// highlight at the next one.
    pub(crate) fn show_drop_target(&self, position: Option<u32>) {
        let row = position
            .and_then(|position| self.widget_at(position))
            .and_then(|cell| item_widget(&cell));
        let highlighted = self.drop_row.borrow().as_ref().and_then(glib::WeakRef::upgrade);
        if highlighted == row {
            return;
        }
        if let Some(previous) = highlighted {
            previous.remove_css_class(DROP_TARGET_CSS_CLASS);
        }
        if let Some(row) = &row {
            row.add_css_class(DROP_TARGET_CSS_CLASS);
        }
        self.drop_row.replace(row.map(|row| row.downgrade()));
    }

    /// Whether every cell on screen that shows `position` is dimmed as
    /// cut; `None` when none shows it. For tests of what the views show.
    #[cfg(test)]
    pub(crate) fn is_shown_cut(&self, position: u32) -> Option<bool> {
        self.cells_have_class(position, CUT_CSS_CLASS)
    }

    /// Whether every cell on screen that shows `position` is faded as
    /// hidden; `None` when none shows it. For tests.
    #[cfg(test)]
    pub(crate) fn is_shown_hidden(&self, position: u32) -> Option<bool> {
        self.cells_have_class(position, HIDDEN_CSS_CLASS)
    }

    /// Whether every cell on screen that shows `position` is dimmed as
    /// dragged; `None` when none shows it. For tests.
    #[cfg(test)]
    pub(crate) fn is_shown_dragged(&self, position: u32) -> Option<bool> {
        self.cells_have_class(position, DRAGGED_CSS_CLASS)
    }

    /// Whether every cell on screen that shows `position` has `class`;
    /// `None` when none shows it.
    #[cfg(test)]
    fn cells_have_class(&self, position: u32, class: &str) -> Option<bool> {
        let owners = self.owners.borrow();
        let cells: Vec<gtk::Widget> = owners
            .iter()
            .filter_map(|owner| owner.cell_showing(position))
            .collect();
        if cells.is_empty() {
            return None;
        }
        Some(cells.iter().all(|cell| cell.has_css_class(class)))
    }

    /// Whether the row or tile showing `position` is highlighted as the
    /// folder a drag would drop into; `None` when none shows it. For tests.
    #[cfg(test)]
    pub(crate) fn is_shown_drop_target(&self, position: u32) -> Option<bool> {
        let cell = self.widget_at(position)?;
        let row = item_widget(&cell)?;
        Some(row.has_css_class(DROP_TARGET_CSS_CLASS))
    }

    /// The position of the item under (`x`, `y`) in `view`'s coordinates,
    /// or `None` over empty space. In Details view, clicks outside a row's
    /// horizontal bounds (such as the left margin or empty space past the
    /// rightmost column) return `None`.
    pub(crate) fn position_at(&self, view: &impl IsA<gtk::Widget>, x: f64, y: f64) -> Option<u32> {
        let view = view.as_ref();
        let picked = view.pick(x, y, gtk::PickFlags::DEFAULT)?;
        let row_widget = if view.is::<gtk::ColumnView>() {
            std::iter::successors(Some(picked.clone()), WidgetExt::parent)
                .take_while(|w| !w.is::<gtk::ListBase>())
                .find(|w| w.css_name() == "row")
        } else {
            None
        };
        let position = self.position_near(view, picked)?;
        if let Some(row) = row_widget {
            if let Some(bounds) = row.compute_bounds(view) {
                let left = f64::from(bounds.x());
                let right = left + f64::from(bounds.width());
                if x < left || x >= right {
                    return None;
                }
            }
        }
        Some(position)
    }

    /// The position of the item whose row or tile holds `widget`, inside
    /// `view`.
    pub(crate) fn position_holding(&self, view: &impl IsA<gtk::Widget>, widget: gtk::Widget) -> Option<u32> {
        self.position_near(view.as_ref(), widget)
    }

    /// The position of the item whose row or tile is, or contains,
    /// `widget`, such as the one with keyboard focus.
    pub(crate) fn position_of(&self, widget: &gtk::Widget) -> Option<u32> {
        // A list's own first child is a row, so the walk stops below it.
        std::iter::successors(Some(widget.clone()), WidgetExt::parent)
            .take_while(|widget| !widget.is::<gtk::ListBase>())
            .find_map(|widget| self.position_within(&widget))
    }

    /// The content widget showing `position`, if it is on screen.
    pub(crate) fn widget_at(&self, position: u32) -> Option<gtk::Widget> {
        self.owners
            .borrow()
            .iter()
            .find_map(|owner| owner.cell_showing(position))
    }

    /// The icon-and-name cell showing `position` inside `view`, if it is
    /// on screen.
    pub(crate) fn file_cell_at(&self, position: u32, view: &impl IsA<gtk::Widget>) -> Option<FileCell> {
        self.owners
            .borrow()
            .iter()
            .filter_map(|owner| owner.cell_showing(position))
            .filter(|cell| cell.is_ancestor(view))
            .find_map(|cell| cell.downcast::<FileCell>().ok())
    }

    /// The rows or tiles on screen inside `view`, each once, with the
    /// position each shows, for a rubber band to test against.
    pub(crate) fn shown_items(&self, view: &impl IsA<gtk::Widget>) -> Vec<(u32, gtk::Widget)> {
        let view = view.as_ref();
        let mut shown = Vec::new();
        let mut positions = HashSet::new();
        for owner in self.owners.borrow().iter() {
            let (Some(position), Some(cell)) = (owner.bound_position(), owner.cell.upgrade()) else {
                continue;
            };
            let row = item_widget(&cell).filter(|row| row.is_ancestor(view));
            if let Some(row) = row.filter(|_| positions.insert(position)) {
                shown.push((position, row));
            }
        }
        shown
    }

    /// The name the cells show for `item`: its own, or without a known
    /// type's extension while extensions are hidden.
    pub(crate) fn shown_name(&self, item: &FileItem) -> String {
        let entry = item.entry();
        shown_name(&entry.name, shows_whole(entry), self.extensions.get()).to_owned()
    }

    /// Shows names with or without the extensions of known types; a cell
    /// bound later follows when it is bound.
    pub(crate) fn set_extensions(&self, extensions: Extensions) {
        if self.extensions.replace(extensions) != extensions {
            self.show_names_again();
        }
    }

    /// The words a search marks in the names it shows (SRCH-046); none
    /// while nothing is searched or the search filter bar shows.
    pub(crate) fn marked_words(&self) -> Vec<String> {
        self.marked_words.borrow().clone()
    }

    /// Marks `words` in the names shown, and in those bound later.
    pub(crate) fn set_marked_words(&self, words: Vec<String>) {
        if *self.marked_words.borrow() != words {
            self.marked_words.replace(words);
            self.show_names_again();
        }
    }

    /// Shows the names of the bound cells again, after what they show of
    /// them changed.
    fn show_names_again(&self) {
        let bound: Vec<(gtk::ListItem, gtk::Widget, FileItem)> = self
            .owners
            .borrow()
            .iter()
            .filter_map(|owner| {
                let (cell, item) = owner.bound_cell()?;
                Some((owner.list_item.upgrade()?, cell, item))
            })
            .collect();
        let words = self.marked_words();
        for (list_item, cell, item) in bound {
            if let Some(cell) = cell.downcast_ref::<FileCell>() {
                // The name a screen reader reads follows the one shown,
                // as binding set them together.
                let name = self.shown_name(&item);
                list_item.set_accessible_label(&name);
                cell.show_name(&name, &words);
            }
        }
    }

    /// The accessible labels of the list items bound now, each once and
    /// sorted, as a screen reader reads them.
    #[cfg(test)]
    pub(crate) fn bound_accessible_labels(&self) -> Vec<String> {
        let mut labels: Vec<String> = self
            .owners
            .borrow()
            .iter()
            .filter_map(|owner| owner.list_item.upgrade())
            .filter(|list_item| list_item.item().is_some())
            .map(|list_item| list_item.accessible_label().to_string())
            .collect();
        labels.sort();
        labels.dedup();
        labels
    }

    /// Whether items have check boxes.
    pub(crate) fn shows_item_checks(&self) -> bool {
        !self.hides_item_checks.get()
    }

    /// Gives every item a check box, or none; a cell bound later follows
    /// when it is bound.
    pub(crate) fn set_item_checks(&self, shown: bool) {
        self.hides_item_checks.set(!shown);
        for (cell, _) in self.owners.borrow().iter().filter_map(CellOwner::bound_cell) {
            if let Some(cell) = cell.downcast_ref::<FileCell>() {
                cell.show_item_check(shown);
            }
        }
    }

    /// Whether item check boxes take clicks.
    pub(crate) fn item_checks_take_clicks(&self) -> bool {
        !self.item_checks_pass_clicks.get()
    }

    /// Makes every item check box take clicks, or let them through to
    /// its row while it is not shown; a cell bound later follows.
    pub(crate) fn set_item_checks_take_clicks(&self, take: bool) {
        self.item_checks_pass_clicks.set(!take);
        for (cell, _) in self.owners.borrow().iter().filter_map(CellOwner::bound_cell) {
            if let Some(cell) = cell.downcast_ref::<FileCell>() {
                cell.item_check_takes_clicks(take);
            }
        }
    }

    /// The index of the owner whose content widget is `widget`.
    fn owner_index_of(&self, widget: &gtk::Widget) -> Option<usize> {
        self.owners
            .borrow()
            .iter()
            .position(|owner| owner.has_cell(widget))
    }

    /// The position of the item the owner at `index` shows.
    fn position_at_owner(&self, index: usize) -> Option<u32> {
        self.owners.borrow().get(index)?.bound_position()
    }

    /// The position of the item of the nearest widget from `picked` up
    /// to, but not including, `view` that holds a registered cell.
    ///
    /// When none of them does, the row that holds `picked` (the child of a
    /// list) is searched for a registered cell among all its cells and
    /// their children: how GTK nests a column view's row, its cells and
    /// their content differs between GTK releases, and a press anywhere in
    /// a row is on its item.
    fn position_near(&self, view: &gtk::Widget, picked: gtk::Widget) -> Option<u32> {
        let ancestors: Vec<gtk::Widget> = std::iter::successors(Some(picked), WidgetExt::parent)
            .take_while(|widget| widget != view)
            .collect();
        let index = ancestors
            .iter()
            .find_map(|widget| self.owner_index_within(widget))
            .or_else(|| {
                let row = ancestors
                    .iter()
                    .find(|widget| widget.parent().is_some_and(|parent| parent.is::<gtk::ListBase>()))?;
                self.owner_index_in_row(row)
            })?;
        self.position_at_owner(index)
    }

    /// The index of the owner of the first registered cell inside `row`,
    /// up to three levels down.
    fn owner_index_in_row(&self, row: &gtk::Widget) -> Option<usize> {
        let mut level = vec![row.clone()];
        for _ in 0..3 {
            let mut next = Vec::new();
            for widget in &level {
                let mut child = widget.first_child();
                while let Some(current) = child {
                    if let Some(index) = self.owner_index_of(&current) {
                        return Some(index);
                    }
                    child = current.next_sibling();
                    next.push(current);
                }
            }
            level = next;
        }
        None
    }

    /// The position of the item whose content widget is `widget`, its
    /// first child or that child's first child.
    fn position_within(&self, widget: &gtk::Widget) -> Option<u32> {
        self.position_at_owner(self.owner_index_within(widget)?)
    }

    /// The index of the owner whose content widget is `widget`, its first
    /// child or that child's first child. GTK wraps a content widget in a
    /// row widget, and in a column view in a cell widget too, which a click
    /// in the padding picks.
    fn owner_index_within(&self, widget: &gtk::Widget) -> Option<usize> {
        let first_child = widget.first_child();
        let grandchild = first_child.as_ref().and_then(WidgetExt::first_child);
        [Some(widget.clone()), first_child, grandchild]
            .iter()
            .flatten()
            .find_map(|candidate| self.owner_index_of(candidate))
    }
}
