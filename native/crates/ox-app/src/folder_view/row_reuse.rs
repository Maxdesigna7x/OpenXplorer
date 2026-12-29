// SPDX-License-Identifier: AGPL-3.0-only
//! Keeps a view's rows when another folder's items replace its own.
//!
//! GTK's list views reuse a row that scrolled out of the range they keep
//! built, but destroy the row of an item that left the list. Opening a
//! folder so destroyed every row, up to two hundred with a dozen widgets
//! each, and built and styled as many anew, which took most of the time an
//! everyday folder needs to open.
//!
//! [`RowModel`] is the model the view shows: the folder's selection model,
//! with a [`RowItem`] standing in for each file. When every item gives way
//! to others, the stand-ins of the rows on hand take the new items, and
//! those rows are bound again: to GTK the same items are still listed, so
//! it keeps their rows.
//!
//! A folder's rows are cleared before the next folder is read. The view
//! keeps them, answering to nothing, for the moment a local folder takes
//! to read ([`HOLD`]), then shows the blank list as before.
//!
//! Rows there are none to reuse for are built a screenful at a time: GTK
//! builds two hundred whatever a screen holds, so the view is told of the
//! items that fit, and of the rest once those are drawn.
//!
//! A row that is selected, has the keyboard or is under the pointer is not
//! reused, so none of its look fades over to the new item. GTK also
//! remembers the item last clicked, which Shift extends a selection from,
//! the one the keyboard was on and the one the view is scrolled to: in the
//! next folder each is the first item, as after a blank list.

use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};

use crate::folder_view::cells::{CellOwners, ShownRow, ViewRows};
use crate::folder_view::item::FileItem;

/// How long a view keeps the rows of items that went for the next ones.
const HOLD: Duration = Duration::from_millis(50);

/// How long the rest of the items waits for a frame with the first.
const MOST_WAIT: Duration = Duration::from_millis(200);

/// How long a view that is not shown any more keeps its rows: the view shown
/// in its place is drawn first.
const HOLD_HIDDEN: Duration = Duration::from_millis(50);

/// The most items a list may hold for its files to have stand-ins: GTK
/// asks for every item of a list that is sorted again, and an object made
/// for each of 100,000 would slow that down.
const MOST_STOOD_IN_FOR: u32 = 4096;

/// How many more stand-ins than rows need are kept before the unused go.
const SPARE_STAND_INS: usize = 512;

/// What the view is told it lists.
#[derive(Debug, Default)]
enum Listed {
    /// The items as they are.
    #[default]
    Items,
    /// As many items as there were, whose rows are kept for the next.
    Held(u32, Option<glib::SourceId>),
    /// The old item GTK extends a selection from, before so many of the
    /// new items.
    AfterOld(glib::Object, u32),
    /// So many of the items, until those are drawn.
    First(u32),
}

mod item_imp {
    use std::cell::RefCell;

    use gtk::glib;
    use gtk::subclass::prelude::*;

    use crate::folder_view::item::FileItem;

    /// Private state of [`super::RowItem`].
    #[derive(Debug, Default)]
    pub(crate) struct RowItem {
        pub(super) file: RefCell<Option<FileItem>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RowItem {
        const NAME: &'static str = "OxRowItem";
        type Type = super::RowItem;
    }

    impl ObjectImpl for RowItem {}
}

glib::wrapper! {
    /// Stands in for the file a row shows.
    pub(crate) struct RowItem(ObjectSubclass<item_imp::RowItem>);
}

impl RowItem {
    fn new(file: &FileItem) -> Self {
        let item: Self = glib::Object::new();
        item.show(file);
        item
    }

    /// Stands in for `file` from now on.
    fn show(&self, file: &FileItem) {
        self.imp().file.replace(Some(file.clone()));
    }

    fn file(&self) -> Option<FileItem> {
        self.imp().file.borrow().clone()
    }
}

/// The file a row's or a cell's `item` is or stands in for.
pub(crate) fn file_of(item: Option<glib::Object>) -> Option<FileItem> {
    let item = item?;
    if let Ok(row_item) = item.clone().downcast::<RowItem>() {
        return row_item.file();
    }
    if let Ok(tree_row) = item.clone().downcast::<gtk::TreeListRow>() {
        return tree_row.item().and_then(|inner| file_of(Some(inner)));
    }
    item.downcast().ok()
}

/// What tells an item from every other one while it lives.
fn address(item: &impl IsA<glib::Object>) -> *const std::ffi::c_void {
    item.as_ptr().cast_const().cast()
}

#[expect(
    unreachable_pub,
    reason = "the glib::Properties derive always makes the property's accessors pub"
)]
mod imp {
    use std::cell::{Cell, OnceCell, RefCell};
    use std::collections::HashMap;
    use std::marker::PhantomData;
    use std::rc::Rc;

    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use gtk::{gio, glib};

    use super::{Listed, RowItem};
    use crate::folder_view::cells::{CellOwners, ViewRows};

    /// Private state of [`super::RowModel`].
    #[derive(Debug, Default, glib::Properties)]
    #[properties(wrapper_type = super::RowModel)]
    pub(crate) struct RowModel {
        /// How many items there are: GTK updates how many a screen reader
        /// hears when it is notified.
        #[property(name = "n-items", get = |imp: &Self| imp.n_items())]
        count: PhantomData<u32>,
        /// The folder's selection model and the handlers following it.
        pub(super) items: RefCell<Option<(gtk::SelectionModel, [glib::SignalHandlerId; 2])>>,
        pub(super) listed: RefCell<Listed>,
        /// The stand-ins handed out, by the address of their file, which
        /// each keeps alive.
        pub(super) stand_ins: RefCell<HashMap<*const std::ffi::c_void, RowItem>>,
        /// How many stand-ins were in use when the unused last went.
        pub(super) used: Cell<usize>,
        /// Where GTK extends a selection from, as it follows the changes;
        /// `None` once that is not known.
        pub(super) extends_from: Cell<Option<u32>>,
        /// The item there, or its stand-in.
        pub(super) extends_from_item: glib::WeakRef<glib::Object>,
        /// The view that shows the model.
        pub(super) view: glib::WeakRef<gtk::Widget>,
        /// The registry of the view's cells.
        pub(super) owners: OnceCell<Rc<CellOwners>>,
        /// What the view's cells share.
        pub(super) rows: OnceCell<ViewRows>,
        /// How many items fill the view.
        pub(super) screenful: OnceCell<Screenful>,
        /// What tells the view of the rest of the items, after the first
        /// are drawn.
        pub(super) rest: RefCell<Option<super::Rest>>,
    }

    /// Says how many items fill a view, once it has a size.
    pub(crate) struct Screenful(pub(super) Box<dyn Fn() -> Option<u32>>);

    impl std::fmt::Debug for Screenful {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("Screenful")
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RowModel {
        const NAME: &'static str = "OxRowModel";
        type Type = super::RowModel;
        type Interfaces = (gio::ListModel, gtk::SelectionModel);
    }

    #[glib::derived_properties]
    impl ObjectImpl for RowModel {
        fn dispose(&self) {
            self.obj().stop_holding();
            self.rest.take();
            self.obj().follow(None);
        }
    }

    impl RowModel {
        /// The selection model, while the view is told of its items as
        /// they are.
        fn passed_through(&self) -> Option<gtk::SelectionModel> {
            matches!(*self.listed.borrow(), Listed::Items | Listed::First(_))
                .then(|| self.obj().items())
                .flatten()
        }
    }

    impl ListModelImpl for RowModel {
        fn item_type(&self) -> glib::Type {
            <glib::Object as glib::prelude::StaticType>::static_type()
        }

        fn n_items(&self) -> u32 {
            let count = || self.obj().items().map_or(0, |items| items.n_items());
            match &*self.listed.borrow() {
                Listed::Items => count(),
                Listed::Held(held, _) => *held,
                Listed::AfterOld(_, new) => new + 1,
                Listed::First(first) => (*first).min(count()),
            }
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let position = match &*self.listed.borrow() {
                Listed::Items => position,
                Listed::First(first) if position < *first => position,
                Listed::First(_) => return None,
                // A row GTK builds for an item that went: an empty one.
                Listed::Held(held, _) => {
                    return (position < *held).then(|| gtk::StringObject::new("").upcast());
                }
                Listed::AfterOld(old, _) if position == 0 => return Some(old.clone()),
                Listed::AfterOld(_, new) if position > *new => return None,
                Listed::AfterOld(..) => position - 1,
            };
            self.obj().stand_in_at(position)
        }
    }

    impl SelectionModelImpl for RowModel {
        fn is_selected(&self, position: u32) -> bool {
            let position = match &*self.listed.borrow() {
                Listed::Items | Listed::First(_) => Some(position),
                Listed::Held(..) => None,
                Listed::AfterOld(..) => position.checked_sub(1),
            };
            position
                .zip(self.obj().items())
                .is_some_and(|(position, items)| items.is_selected(position))
        }

        fn selection_in_range(&self, position: u32, n_items: u32) -> gtk::Bitset {
            match self.passed_through() {
                Some(items) => items.selection_in_range(position, n_items),
                None => gtk::Bitset::new_empty(),
            }
        }

        fn select_all(&self) -> bool {
            self.passed_through().is_some_and(|items| items.select_all())
        }

        fn unselect_all(&self) -> bool {
            self.passed_through().is_some_and(|items| items.unselect_all())
        }

        fn select_item(&self, position: u32, unselect_rest: bool) -> bool {
            self.obj().note_extends_from(Some(position));
            self.passed_through()
                .is_some_and(|items| items.select_item(position, unselect_rest))
        }

        fn unselect_item(&self, position: u32) -> bool {
            self.obj().note_extends_from(Some(position));
            self.passed_through()
                .is_some_and(|items| items.unselect_item(position))
        }

        fn select_range(&self, position: u32, n_items: u32, unselect_rest: bool) -> bool {
            self.passed_through()
                .is_some_and(|items| items.select_range(position, n_items, unselect_rest))
        }

        fn unselect_range(&self, position: u32, n_items: u32) -> bool {
            self.passed_through()
                .is_some_and(|items| items.unselect_range(position, n_items))
        }

        fn set_selection(&self, selected: &gtk::Bitset, mask: &gtk::Bitset) -> bool {
            self.passed_through()
                .is_some_and(|items| items.set_selection(selected, mask))
        }
    }
}

glib::wrapper! {
    /// The folder's selection model as one view shows it, which gives the
    /// view's rows to the next folder's items.
    pub(crate) struct RowModel(ObjectSubclass<imp::RowModel>)
        @implements gio::ListModel, gtk::SelectionModel;
}

impl RowModel {
    /// The model of `view`, whose cells `owners` registers and which
    /// `screenful` items fill.
    pub(crate) fn new(
        view: &impl IsA<gtk::Widget>,
        owners: &Rc<CellOwners>,
        rows: &ViewRows,
        screenful: impl Fn() -> Option<u32> + 'static,
    ) -> Self {
        let model: Self = glib::Object::new();
        model.imp().view.set(Some(view.as_ref()));
        model
            .imp()
            .owners
            .set(Rc::clone(owners))
            .expect("a new model has no registry yet");
        if model.imp().rows.set(rows.clone()).is_err() {
            unreachable!("a new model has no rows yet");
        }
        model
            .imp()
            .screenful
            .set(imp::Screenful(Box::new(screenful)))
            .expect("a new model has no screenful yet");
        // GTK's own keys go by the rows it knows of.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(glib::clone!(
            #[weak]
            model,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, _, _, _| {
                model.show_rest();
                glib::Propagation::Proceed
            }
        ));
        view.as_ref().add_controller(keys);
        model
    }

    /// The selection model whose items the view shows, all of them.
    pub(crate) fn items(&self) -> Option<gtk::SelectionModel> {
        self.imp().items.borrow().as_ref().map(|(items, _)| items.clone())
    }

    /// How many items the folder shows, whatever the view is told.
    fn count(&self) -> u32 {
        self.items().map_or(0, |items| items.n_items())
    }

    /// The item at `position`, a file's as its stand-in.
    fn stand_in_at(&self, position: u32) -> Option<glib::Object> {
        let items = self.items()?;
        let item = items.item(position)?;
        let Some(file) = item.downcast_ref::<FileItem>() else {
            return Some(item);
        };
        let mut stand_ins = self.imp().stand_ins.borrow_mut();
        if let Some(kept) = stand_ins.get(&address(file)) {
            return Some(kept.clone().upcast());
        }
        if items.n_items() > MOST_STOOD_IN_FOR {
            return Some(item);
        }
        let stand_in = RowItem::new(file);
        stand_ins.insert(address(file), stand_in.clone());
        Some(stand_in.upcast())
    }

    /// Drops the stand-ins no row uses once there are many, or now.
    fn drop_unused_stand_ins(&self, now: bool) {
        let imp = self.imp();
        let mut stand_ins = imp.stand_ins.borrow_mut();
        if now || stand_ins.len() > imp.used.get() + SPARE_STAND_INS {
            stand_ins.retain(|_, stand_in| stand_in.ref_count() > 1);
            imp.used.set(stand_ins.len());
        }
    }

    /// Lets go of the rows a view that shows nothing keeps: they are about
    /// to look different.
    pub(crate) fn drop_kept_rows(&self) {
        if !self.shows_items() {
            self.stop_holding();
        }
    }

    /// Whether the view shows a folder's items.
    pub(crate) fn shows_items(&self) -> bool {
        self.imp().items.borrow().is_some()
    }

    /// Shows `items` from the first, or nothing. A view that shows nothing
    /// lets go of its rows in a moment.
    pub(crate) fn show(&self, items: Option<&gtk::SelectionModel>) {
        let imp = self.imp();
        imp.rest.take();
        let told = self.n_items();
        let held = self.held().or_else(|| (told > 0).then_some(told));
        self.follow(items);
        let count = self.count();
        let is_shown = imp.view.upgrade().is_some_and(|view| view_has_model(&view));
        match held.filter(|_| is_shown) {
            Some(held) if items.is_none() => self.hold_for(held, HOLD_HIDDEN),
            Some(held) => {
                // Held, so the change is told as another folder's is.
                imp.listed.replace(Listed::Held(held, None));
                self.end_hold(held);
            }
            None => {
                self.leave_hold();
                let first = self.first_of(count);
                if let Some(first) = first {
                    self.show_rest_later(first);
                }
                self.note_extends_from((count > 0).then_some(0));
                if is_shown && count > 0 {
                    self.tell(0, 0, first.unwrap_or(count));
                }
            }
        }
    }

    /// Follows `items` in place of the ones followed, telling no one.
    fn follow(&self, items: Option<&gtk::SelectionModel>) {
        let followed = items.map(|items| {
            let changed = items.connect_items_changed(glib::clone!(
                #[weak(rename_to = model)]
                self,
                move |_, position, removed, added| model.items_did_change(position, removed, added)
            ));
            let selected = items.connect_selection_changed(glib::clone!(
                #[weak(rename_to = model)]
                self,
                move |_, position, count| {
                    let told = match &*model.imp().listed.borrow() {
                        Listed::Items => u32::MAX,
                        Listed::First(first) => *first,
                        Listed::Held(..) | Listed::AfterOld(..) => 0,
                    };
                    if position < told {
                        model.selection_changed(position, count.min(told - position));
                    }
                }
            ));
            (items.clone(), [changed, selected])
        });
        if let Some((old, handlers)) = self.imp().items.replace(followed) {
            for handler in handlers {
                old.disconnect(handler);
            }
        }
    }

    /// Tells the view of a change.
    fn tell(&self, position: u32, removed: u32, added: u32) {
        self.items_changed(position, removed, added);
        if removed != added {
            self.notify_n_items();
        }
    }

    /// Takes in a change of the items.
    fn items_did_change(&self, position: u32, removed: u32, added: u32) {
        let count = self.count();
        if let Some(held) = self.held() {
            if count > 0 {
                self.end_hold(held);
            }
            return;
        }
        // The view knows of the first items alone: for it, everything from
        // the change on is new.
        let first = match &*self.imp().listed.borrow() {
            Listed::First(first) => Some(*first),
            _ => None,
        };
        let (position, removed, added) = first.map_or((position, removed, added), |first| {
            let position = position.min(first);
            (position, first - position, count - position)
        });
        self.stop_waiting();
        if count == 0 && removed > 0 && self.hold(removed) {
            return;
        }
        self.drop_unused_stand_ins(false);
        let first = (removed == 0 && added == count)
            .then(|| self.first_of(count))
            .flatten();
        self.follow_extension(position, removed, added);
        match first {
            Some(first) => {
                self.show_rest_later(first);
                self.tell(0, 0, first);
            }
            None => self.tell(position, removed, added),
        }
    }

    /// How many of `count` items the view is told of first, unless all,
    /// as in a view that has no size yet.
    fn first_of(&self, count: u32) -> Option<u32> {
        let imp = self.imp();
        let first = imp.screenful.get()?.0()?;
        (count > first + first / 4 && imp.view.upgrade()?.root()?.is_mapped()).then_some(first)
    }

    /// Tells the view of the first `first` items only, until the window has
    /// drawn them.
    fn show_rest_later(&self, first: u32) {
        let imp = self.imp();
        imp.listed.replace(Listed::First(first));
        let clock = imp
            .view
            .upgrade()
            .and_then(|view| view.root())
            .and_then(|root| root.frame_clock());
        let Some(clock) = clock else {
            self.show_rest();
            return;
        };
        let drawn = clock.connect_after_paint(glib::clone!(
            #[weak(rename_to = model)]
            self,
            move |_| {
                if let Some(rest) = model.imp().rest.borrow_mut().as_mut() {
                    rest.tell_when_idle(&model);
                }
            }
        ));
        clock.request_phase(gtk::gdk::FrameClockPhase::PAINT);
        imp.rest.replace(Some(Rest {
            drawn: Some((clock, drawn)),
            // A window that draws nothing, such as a minimized one, is told
            // all the same.
            tell: Some(glib::timeout_add_local_once(MOST_WAIT, tell_rest(self))),
        }));
    }

    /// Tells the view of the items it was not told of yet.
    pub(crate) fn show_rest(&self) {
        let first = match &*self.imp().listed.borrow() {
            Listed::First(first) => *first,
            _ => return,
        };
        self.stop_waiting();
        let count = self.count();
        if count > first {
            self.tell(first, 0, count - first);
        }
    }

    /// Tells the view of the rest of the items when it does not know of the
    /// one at `position`, which it is to scroll to.
    pub(crate) fn reach(&self, position: u32) {
        if matches!(&*self.imp().listed.borrow(), Listed::First(first) if position >= *first) {
            self.show_rest();
        }
    }

    /// Shows the items as they are, without waiting for the first to be
    /// drawn, once the view is told of the rest.
    fn stop_waiting(&self) {
        self.imp().rest.take();
        self.imp().listed.replace(Listed::Items);
    }

    /// How many items' rows are kept for the next ones, while they are.
    fn held(&self) -> Option<u32> {
        match &*self.imp().listed.borrow() {
            Listed::Held(held, _) => Some(*held),
            _ => None,
        }
    }

    /// Notes that GTK extends a selection from the item at `position`, or
    /// that where is not known.
    fn note_extends_from(&self, position: Option<u32>) {
        let imp = self.imp();
        imp.extends_from.set(position);
        let item = position.and_then(|position| self.stand_in_at(position));
        imp.extends_from_item.set(item.as_ref());
    }

    /// Keeps where GTK extends a selection from as GTK does: with its item
    /// while that stays, else as far into what replaced it.
    fn follow_extension(&self, position: u32, removed: u32, added: u32) {
        let imp = self.imp();
        let count = self.count();
        if count == 0 || (count == added && removed == 0) {
            // GTK starts at the first item of a list that was empty.
            self.note_extends_from((count > 0).then_some(0));
            return;
        }
        let Some(from) = imp.extends_from.get() else {
            return;
        };
        let now = if from >= position + removed {
            Some(from - removed + added)
        } else if from < position {
            Some(from)
        } else if count > MOST_STOOD_IN_FOR {
            None
        } else {
            // One of the items that changed, or only moved.
            let item = file_of(imp.extends_from_item.upgrade());
            let moved_to = item.zip(self.items()).and_then(|(file, items)| {
                (position..position + added).find(|at| items.item(*at).as_ref() == Some(file.upcast_ref()))
            });
            Some(moved_to.unwrap_or_else(|| {
                let into = u64::from(from - position) * u64::from(added) / u64::from(removed);
                position + u32::try_from(into).unwrap_or(added)
            }))
        };
        self.note_extends_from(now.map(|now| now.min(count - 1)));
    }

    /// Keeps the rows of the `count` items that all went for the next ones;
    /// `false` when the view shows none to keep.
    fn hold(&self, count: u32) -> bool {
        let imp = self.imp();
        let is_shown = imp.view.upgrade().is_some_and(|view| view.is_mapped());
        if !is_shown || imp.extends_from.get().is_none() {
            return false;
        }
        self.hold_for(count, HOLD);
        true
    }

    /// Keeps the rows of `count` items that went for `time`.
    fn hold_for(&self, count: u32, time: Duration) {
        let imp = self.imp();
        let timer = glib::timeout_add_local_once(
            time,
            glib::clone!(
                #[weak(rename_to = model)]
                self,
                move || {
                    if let Listed::Held(_, timer) = &mut *model.imp().listed.borrow_mut() {
                        // Fired: nothing is left to remove.
                        *timer = None;
                    }
                    model.stop_holding();
                }
            ),
        );
        let held = Listed::Held(count, Some(timer));
        if let Listed::Held(_, Some(timer)) = imp.listed.replace(held) {
            timer.remove();
        }
        self.silence_rows(true);
    }

    /// Makes the view's cells tell of no row while the rows are only
    /// kept, so the pointer and the keyboard find a blank list.
    fn silence_rows(&self, silent: bool) {
        if let Some(rows) = self.imp().rows.get() {
            rows.silent.set(silent);
        }
    }

    /// Lets go of the rows kept, if any are.
    fn stop_holding(&self) {
        if let Some(held) = self.held() {
            self.end_hold(held);
        }
    }

    /// Gives the rows kept of `held` items to the items there are now.
    fn end_hold(&self, held: u32) {
        let count = self.count();
        if count == 0 {
            self.leave_hold();
            self.note_extends_from(None);
            let view = self.imp().view.upgrade();
            let had_keyboard = view.as_ref().is_some_and(has_keyboard);
            self.tell(0, held, 0);
            // The keyboard stays on the list, as when the folder is empty
            // from the start, rather than where GTK would take it.
            if let Some(list) = view.filter(|_| had_keyboard).as_ref().and_then(list_of) {
                list.grab_focus();
            }
            self.drop_unused_stand_ins(true);
        } else if !self.replace(held) {
            // As the changes came: the list was blank between them.
            self.leave_hold();
            self.tell_blank_then_items(held);
        }
    }

    /// Tells the view that the `held` items went, then that those there
    /// are now came.
    fn tell_blank_then_items(&self, held: u32) {
        let imp = self.imp();
        let count = self.count();
        imp.listed.replace(Listed::Held(0, None));
        self.items_changed(0, held, 0);
        imp.listed.replace(Listed::Items);
        let first = self.first_of(count);
        if let Some(first) = first {
            self.show_rest_later(first);
        }
        self.note_extends_from(Some(0));
        self.tell(0, 0, first.unwrap_or(count));
    }

    /// Ends the time in which rows are kept.
    fn leave_hold(&self) {
        if let Listed::Held(_, Some(timer)) = self.imp().listed.replace(Listed::Items) {
            timer.remove();
        }
        self.silence_rows(false);
    }

    /// Gives the rows of the `held` items that went to those there are now;
    /// `false`, with nothing told, when none can be reused.
    fn replace(&self, held: u32) -> bool {
        let imp = self.imp();
        let count = self.count();
        let (Some(view), Some(owners), Some(from)) =
            (imp.view.upgrade(), imp.owners.get(), imp.extends_from.get())
        else {
            return false;
        };
        if count > MOST_STOOD_IN_FOR || !may_scroll_unlaid(&view) {
            return false;
        }
        let rows = owners.rows_in(&view);
        let Some(old) = rows
            .iter()
            .find(|row| row.position == from)
            .map(|row| row.item.clone())
        else {
            return false;
        };
        let standing: Vec<RowItem> = rows
            .iter()
            .filter_map(|row| row.item.downcast_ref::<RowItem>().cloned())
            .collect();
        let reused: Vec<RowItem> = rows
            .into_iter()
            .filter(|row| row.position != from && !is_busy(row))
            .filter_map(|row| row.item.downcast::<RowItem>().ok())
            .collect();
        self.drop_unused_stand_ins(true);
        let items = self.items().expect("there are items");
        // Headings and blanks keep rows of their own.
        let files = (0..count).filter_map(|at| items.item(at).and_downcast::<FileItem>());
        let pairs: Vec<(RowItem, FileItem)> = reused.into_iter().zip(files).collect();
        if pairs.is_empty() {
            return false;
        }
        let bound = owners.bound_to(&pairs.iter().map(|(item, _)| item.clone().upcast()).collect());
        for cell in &bound {
            cell.unbind();
        }
        {
            let mut stand_ins = imp.stand_ins.borrow_mut();
            // No row goes on showing its file, not even one listed again.
            for file in standing.iter().filter_map(RowItem::file) {
                stand_ins.remove(&address(&file));
            }
            for (stand_in, file) in &pairs {
                stand_in.show(file);
                stand_ins.insert(address(file), stand_in.clone());
            }
        }
        self.leave_hold();
        let had_keyboard = has_keyboard(&view);
        // Every row on hand is used at once, a screenful or not.
        let first = self
            .first_of(count)
            .map(|first| first.max(u32::try_from(pairs.len()).unwrap_or(first)))
            .filter(|first| *first < count);
        let told = first.unwrap_or(count);
        // The item GTK extends a selection from goes from before the
        // others, which leaves GTK at the first of them.
        imp.listed.replace(Listed::AfterOld(old, told));
        self.items_changed(0, held, told + 1);
        imp.listed.replace(Listed::Items);
        if let Some(first) = first {
            self.show_rest_later(first);
        }
        self.items_changed(0, 1, 0);
        for cell in &bound {
            cell.bind();
        }
        self.note_extends_from(Some(0));
        self.notify_n_items();
        scroll_to_first(&view);
        if had_keyboard && !has_keyboard(&view) {
            // The row that had it went: the first one takes it.
            if let Some(list) = list_of(&view) {
                list.grab_focus();
            }
        }
        true
    }
}

/// Waits until the first items are drawn to tell of the rest.
#[derive(Debug)]
struct Rest {
    /// The window's frame clock and the handler of its next frame.
    drawn: Option<(gtk::gdk::FrameClock, glib::SignalHandlerId)>,
    /// Tells of the rest: once the main loop has nothing to do after that
    /// frame, or after [`MOST_WAIT`] without one.
    tell: Option<glib::SourceId>,
}

impl Rest {
    /// Has `model` tell of the rest once what is waiting has run.
    fn tell_when_idle(&mut self, model: &RowModel) {
        if let Some((clock, handler)) = self.drawn.take() {
            clock.disconnect(handler);
        }
        let tell = glib::idle_add_local_once(tell_rest(model));
        if let Some(waiting) = self.tell.replace(tell) {
            waiting.remove();
        }
    }
}

/// Has `model` tell its view of the rest of the items, run by a source of
/// its [`Rest`].
fn tell_rest(model: &RowModel) -> impl FnOnce() + 'static {
    glib::clone!(
        #[weak]
        model,
        move || {
            if let Some(rest) = model.imp().rest.borrow_mut().as_mut() {
                // Fired: nothing is left to remove.
                rest.tell = None;
            }
            model.show_rest();
        }
    )
}

impl Drop for Rest {
    fn drop(&mut self) {
        if let Some((clock, handler)) = self.drawn.take() {
            clock.disconnect(handler);
        }
        if let Some(tell) = self.tell.take() {
            tell.remove();
        }
    }
}

/// Whether `view` may be scrolled to an item it has not laid out: GTK
/// before 4.20 may crash doing so in a grid (`grid/scroll_guard.rs`).
fn may_scroll_unlaid(view: &gtk::Widget) -> bool {
    !view.is::<gtk::GridView>() || (gtk::major_version(), gtk::minor_version()) >= (4, 20)
}

/// Whether the keyboard is in `view`.
fn has_keyboard(view: &gtk::Widget) -> bool {
    view.root()
        .and_then(|root| root.focus())
        .is_some_and(|focus| focus == *view || focus.is_ancestor(view))
}

/// What takes the keyboard in `view` while it shows no item: the list of
/// Details' rows, or the grid itself.
fn list_of(view: &gtk::Widget) -> Option<gtk::Widget> {
    if view.is::<gtk::GridView>() {
        return Some(view.clone());
    }
    std::iter::successors(view.first_child(), WidgetExt::next_sibling).find(ObjectExt::is::<gtk::ListView>)
}

/// Whether `view` has its model.
fn view_has_model(view: &gtk::Widget) -> bool {
    if let Some(list) = view.downcast_ref::<gtk::ColumnView>() {
        list.model().is_some()
    } else {
        view.downcast_ref::<gtk::GridView>()
            .is_some_and(|grid| grid.model().is_some())
    }
}

/// Anchors `view` to its first item and puts the keyboard there once it is
/// in the list.
fn scroll_to_first(view: &gtk::Widget) {
    if let Some(list) = view.downcast_ref::<gtk::ColumnView>() {
        // Details keeps how far its columns are scrolled sideways.
        let down = gtk::ScrollInfo::new();
        down.set_enable_horizontal(false);
        list.scroll_to(0, None, gtk::ListScrollFlags::FOCUS, Some(down));
    } else if let Some(grid) = view.downcast_ref::<gtk::GridView>() {
        grid.scroll_to(0, gtk::ListScrollFlags::FOCUS, None);
    }
}

/// Whether `row` shows that it is selected, in use or under the pointer or
/// a drag.
fn is_busy(row: &ShownRow) -> bool {
    row.is_marked()
        || row.widget.state_flags().intersects(
            gtk::StateFlags::SELECTED
                | gtk::StateFlags::PRELIGHT
                | gtk::StateFlags::ACTIVE
                | gtk::StateFlags::FOCUSED
                | gtk::StateFlags::FOCUS_WITHIN,
        )
}
