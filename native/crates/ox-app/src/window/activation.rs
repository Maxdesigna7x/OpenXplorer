// SPDX-License-Identifier: AGPL-3.0-only
//! Opening items and typed addresses: folders open in the tab, files in
//! their default application.
//!
//! Ports `openEntry`, `submitAddress` and `openIncoming` in
//! `v2.0.0:desktop/ui/app.js` and `activation_kind` in `v2.0.0:desktop/activation.py`.
//! An address or command-line argument is looked up first, so a file is
//! opened without moving the tab or adding a history entry, and a typed
//! page title ("Network") names a folder of that name when one exists.
//! A typed `http:` or `https:` address opens in the web browser.
//! Only an explicit request (Enter, double-click, Open, a typed address or
//! a command-line argument) ever launches an application.

use std::collections::HashMap;

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gio, glib};
use ox_core::entry::{self, Entry, EntryError, EntryKind};
use ox_core::integration;
use ox_core::location::VirtualPlace;

use crate::folder_view::loader::Listing;
use crate::locations::{self, Page};

use super::desktop_link::{link_target_of_file, may_be_link, LinkTarget};
use super::run_on_open::RunChoice;
use super::session::TabId;
use super::session::TabPlacement;
use super::slow_location::OpeningKind;
use super::window_action::WindowAction;
use super::BrowserWindow;

mod outcome;

/// Why an item cannot be opened (`activation_kind` in activation.py).
const NOT_OPENABLE: &str = crate::i18n::message_id("This item is not a regular file or a readable folder.");

/// What is left to do once an activated item was read again.
#[derive(Debug)]
enum Resolved {
    /// Open this folder in the tab.
    Folder(String),
    /// Browse this ZIP archive.
    Archive(Box<Entry>),
    /// The file opened in its application.
    Opened,
    /// The file a Recent row stands for is no longer there: "Item Not
    /// Found" says so.
    Gone,
}

/// What activating an item does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Activation {
    /// Open this folder in the tab.
    Folder(String),
    /// Open the file in its default application.
    File,
    /// Browse the ZIP archive in the archive browser (ARC-002).
    Archive,
    /// Refuse, with this message.
    Refused(&'static str),
}

/// Where a folder from the command line or another app opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IncomingTab {
    /// The active tab moves to it: the first location, as `openIncoming`.
    Active,
    /// A new tab in front: every later location.
    New,
}

/// A lookup started for one tab: a typed address or a location the tab
/// found to be a file. Its answer counts only while it is that tab's
/// newest lookup, the tab has not navigated and the user has not
/// switched away from it (the activation token of `openEntry`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PendingActivation {
    tab: TabId,
    generation: u64,
}

/// The newest lookup of each tab that has one running.
#[derive(Debug, Default)]
pub(super) struct Activations {
    started: u64,
    newest: HashMap<TabId, u64>,
    /// How many lookups have answered, current or not.
    #[cfg(test)]
    answered: u64,
}

/// What activating `entry` does, from freshly queried metadata.
pub(super) fn activation_for(entry: &Entry) -> Activation {
    let not_a_file = !matches!(
        entry.kind,
        EntryKind::File | EntryKind::Special | EntryKind::Symlink
    );
    if entry.kind == EntryKind::Directory || (not_a_file && entry.is_dir) {
        return Activation::Folder(entry.opened_uri().to_owned());
    }
    if matches!(
        entry.kind,
        EntryKind::Special | EntryKind::Unknown | EntryKind::Symlink
    ) {
        return Activation::Refused(ox_core::i18n::gettext_static(NOT_OPENABLE));
    }
    if integration::Activation::for_entry(entry) == Ok(integration::Activation::BrowseArchive) {
        return Activation::Archive;
    }
    Activation::File
}

/// Whether `typed` is an `http:` or `https:` address with a host, which
/// the address bar hands to the web browser.
fn is_web_address(typed: &str) -> bool {
    let Some((scheme, rest)) = typed.split_once("://") else {
        return false;
    };
    let is_web = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    let has_host = rest
        .chars()
        .next()
        .is_some_and(|first| !matches!(first, '/' | '?' | '#'));
    is_web && has_host && !typed.chars().any(char::is_control)
}

/// Where the local `.desktop` link file `entry` points, if it is one.
pub(super) fn desktop_link(entry: &Entry) -> Option<Result<LinkTarget, String>> {
    if !may_be_link(entry.content_type.as_deref(), &entry.name) {
        return None;
    }
    let path = gio::File::for_uri(&entry.uri).path()?;
    let target = link_target_of_file(&path)?;
    Some(target.map_err(str::to_owned))
}

/// Queries `uri` without blocking the interface.
pub(super) async fn query_entry(uri: &str) -> Result<Entry, EntryError> {
    #[cfg(test)]
    crate::test_support::held::wait_while_held(uri).await;
    #[cfg(test)]
    crate::test_support::held::wait_while_held(&crate::test_support::held::lookup_key(uri)).await;
    let file = gio::File::for_uri(uri);
    let info = file
        .query_info_future(
            entry::ATTRIBUTES,
            gio::FileQueryInfoFlags::NONE,
            glib::Priority::DEFAULT,
        )
        .await?;
    Ok(entry::entry_from_info(&file, &info))
}

/// Counts a typed address's lookup as answered once it ends, answered
/// or cancelled, for tests.
#[cfg(test)]
struct AnsweredOnDrop(glib::WeakRef<BrowserWindow>);

#[cfg(test)]
impl Drop for AnsweredOnDrop {
    fn drop(&mut self) {
        if let Some(window) = self.0.upgrade() {
            window.imp().activations.borrow_mut().answered += 1;
        }
    }
}

/// Where an address given to the address bar came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddressSource {
    /// Typed and applied with Enter, or chosen from the list below.
    Typed,
    /// Pasted: Paste and go, or the primary selection.
    Pasted,
}

/// An address being opened: where it resolved to, as given, the place
/// of that name if any, and where it came from.
struct AddressRequest<'a> {
    uri: &'a str,
    typed: &'a str,
    place: Option<&'a str>,
    source: AddressSource,
}

/// Why an item could not be read again before it is opened.
#[derive(Debug)]
pub(super) enum ReadAgain {
    /// Nothing is there any more.
    Gone(EntryError),
    /// Its share could not be mounted, or it could not be read.
    Failed(String),
}

impl std::fmt::Display for ReadAgain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone(error) => error.fmt(f),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

impl BrowserWindow {
    /// Reads the item at `uri` again, as opening it does: a share that
    /// was unmounted since it was listed is mounted once and read again
    /// (NET-004).
    pub(super) async fn read_again(&self, uri: &str) -> Result<Entry, ReadAgain> {
        let mut queried = query_entry(uri).await;
        if matches!(queried, Err(EntryError::NotMounted(_))) {
            self.network()
                .mount(uri)
                .await
                .map_err(|error| ReadAgain::Failed(error.to_string()))?;
            queried = query_entry(uri).await;
        }
        queried.map_err(|error| match error {
            EntryError::NotFound(_) => ReadAgain::Gone(error),
            other => ReadAgain::Failed(other.to_string()),
        })
    }

    /// Drops the lookup tab `id` has running: it navigated.
    pub(super) fn supersede_activations(&self, id: TabId) {
        self.imp().activations.borrow_mut().newest.remove(&id);
    }

    /// Drops the lookups of every tab but `id`, which the user switched
    /// to.
    pub(super) fn keep_activations_of(&self, id: TabId) {
        let mut activations = self.imp().activations.borrow_mut();
        activations.newest.retain(|tab, _| *tab == id);
    }

    /// Whether a lookup started for tab `id` still speaks for it.
    fn has_current_activation(&self, id: TabId) -> bool {
        self.imp().activations.borrow().newest.contains_key(&id)
    }

    /// Starts a lookup for tab `id`, superseding its earlier one.
    fn begin_activation(&self, id: TabId) -> PendingActivation {
        let mut activations = self.imp().activations.borrow_mut();
        activations.started += 1;
        let generation = activations.started;
        activations.newest.insert(id, generation);
        PendingActivation { tab: id, generation }
    }

    /// Whether `pending` still speaks for its tab, and ends it.
    fn finish_activation(&self, pending: PendingActivation) -> bool {
        #[cfg(test)]
        {
            self.imp().activations.borrow_mut().answered += 1;
        }
        self.ends_activation(pending)
    }

    /// Whether `pending` still speaks for its tab, and ends it, without
    /// counting it as answered.
    fn ends_activation(&self, pending: PendingActivation) -> bool {
        let imp = self.imp();
        let mut activations = imp.activations.borrow_mut();
        let is_current = activations.newest.get(&pending.tab) == Some(&pending.generation);
        if is_current {
            activations.newest.remove(&pending.tab);
        }
        is_current && imp.session.borrow().tab(pending.tab).is_some()
    }

    /// How many lookups have answered so far, including dropped ones.
    #[cfg(test)]
    pub(super) fn answered_activations(&self) -> u64 {
        self.imp().activations.borrow().answered
    }

    /// Opens the item at a display position (Enter, double-click, Open),
    /// as `openEntry` does: its metadata is read again rather than
    /// trusted, one item of a tab opens at a time, and the result belongs
    /// to the tab that asked. It is dropped when that tab moved elsewhere
    /// or closed meanwhile; a folder opens in that tab even when another
    /// one is in front by then (OPEN-001, OPEN-004). With Folder Options'
    /// "Open each folder in its own window", a folder opens in a new
    /// window instead, by double-click, Enter or Open alike, as in Windows.
    pub(super) fn activate_item(&self, position: u32) {
        // A double-click opens; it never also renames (OPS-011).
        self.cancel_slow_click_rename();
        let own_window = self.opens_folders_in_own_window();
        if let Some(uri) = self.folder_in_view(position).filter(|_| own_window) {
            WindowAction::OpenWindow.activate_from(self, Some(&uri.to_variant()));
            return;
        }
        let Some(item) = self.folder_pane().model().item(position) else {
            return;
        };
        self.activate_listed_entry(item.entry().clone());
    }

    /// Opens `entry` as a double-click on it does: read again, a share
    /// mounted or signed in to first, a folder in the tab, a file in its
    /// application, a link followed, an item gone said so. Home's Recent
    /// and Favorites rows open this way too.
    pub(super) fn activate_listed_entry(&self, entry: Entry) {
        // An item listed inside a ZIP has no file of its own to read again
        // (ARC-026).
        if self.activate_zip_member(&entry) {
            return;
        }
        let Some(origin) = self.begin_item_activation() else {
            return;
        };
        let Activation::Folder(target) = activation_for(&entry) else {
            glib::spawn_future_local(glib::clone!(
                #[weak(rename_to = window)]
                self,
                async move {
                    let outcome = window.resolve_activation(&entry).await;
                    if window.end_item_activation(origin) {
                        window.show_item_activation(origin, &entry, outcome);
                    }
                }
            ));
            return;
        };
        // A folder may be on a slow share, or one to mount first: the tab
        // shows that it is opening it, and Stop cancels it (VIEW-068).
        let lookup = Listing::spawn(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let outcome = window.resolve_activation(&entry).await;
                window.end_opening(origin.tab());
                if window.end_item_activation(origin) {
                    window.show_item_activation(origin, &entry, outcome);
                }
                window.after_opening(origin.tab());
            }
        ));
        self.begin_opening(origin.tab(), &target, OpeningKind::Item, lookup);
    }

    /// Reads `entry` again, mounting its share first when it has to, and
    /// opens a file at once; says what else to do. A row of Recent files
    /// is read and opened as the file it stands for, so it opens as that
    /// file does from its folder, and is [`Resolved::Gone`] when the file
    /// is not there any more.
    async fn resolve_activation(&self, entry: &Entry) -> Result<Resolved, String> {
        let stands_for_a_file = entry.meta.recent_target.is_some();
        let fresh = match self.read_again(entry.opened_uri()).await {
            Ok(fresh) => fresh,
            Err(ReadAgain::Gone(_)) if stands_for_a_file => return Ok(Resolved::Gone),
            Err(failure) => return Err(failure.to_string()),
        };
        // In a file dialog, activating a file chooses it (INT-032).
        if self.is_picking() && matches!(activation_for(&fresh), Activation::File | Activation::Archive) {
            self.pick_activated(&fresh);
            return Ok(Resolved::Opened);
        }
        match activation_for(&fresh) {
            Activation::Folder(uri) => Ok(Resolved::Folder(uri)),
            Activation::Archive => Ok(Resolved::Archive(Box::new(fresh))),
            Activation::Refused(message) => Err(message.to_owned()),
            Activation::File => {
                if let Some(target) = desktop_link(&fresh) {
                    return self.follow_link(target?).await;
                }
                match self.run_or_open(&fresh).await {
                    RunChoice::Open => {}
                    RunChoice::Run(program) => {
                        self.run_program(&program, &[]).await?;
                        return Ok(Resolved::Opened);
                    }
                    RunChoice::Cancel => return Ok(Resolved::Opened),
                }
                let window = self.upcast_ref::<gtk::Window>();
                self.context().open_file(&fresh, window).await?;
                Ok(Resolved::Opened)
            }
        }
    }

    /// Goes where a `.desktop` link points: a folder in the tab, a web
    /// page or mail address in the desktop's handler (OPEN-009).
    async fn follow_link(&self, target: LinkTarget) -> Result<Resolved, String> {
        match target {
            LinkTarget::Location(uri) => Ok(Resolved::Folder(uri)),
            LinkTarget::Web(url) => {
                gtk::UriLauncher::new(&url)
                    .launch_future(Some(self.upcast_ref::<gtk::Window>()))
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(Resolved::Opened)
            }
        }
    }

    /// Follows the `.desktop` link `entry`, pointing at `target`, when it
    /// opens with other items: a folder in a background tab, a web page in
    /// the browser; a broken link is reported.
    pub(super) fn follow_link_in_background(&self, entry: &Entry, target: Result<LinkTarget, String>) {
        let entry = entry.clone();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let outcome = match target {
                    Ok(target) => window.follow_link(target).await,
                    Err(reason) => Err(reason),
                };
                match outcome {
                    Ok(Resolved::Folder(uri)) => window.open_tab_or_report(&uri, TabPlacement::Background),
                    Ok(Resolved::Archive(_) | Resolved::Opened | Resolved::Gone) => {}
                    Err(reason) => window.report_open_failure(&reason, &entry),
                }
            }
        ));
    }

    /// Opens an entry of a typed address or another app's request; in a
    /// file dialog, a file is the choice (INT-032).
    fn activate_entry(&self, entry: &Entry) {
        if self.is_picking() && matches!(activation_for(entry), Activation::File | Activation::Archive) {
            self.pick_activated(entry);
            return;
        }
        match activation_for(entry) {
            Activation::Folder(uri) => self.navigate_or_report(&uri),
            Activation::File => {
                let file = entry.clone();
                self.after_mounting(&entry.uri, move |window| window.open_file(&file));
            }
            Activation::Archive => {
                let archive = entry.clone();
                self.after_mounting(&entry.uri, move |window| window.open_archive_or_file(&archive));
            }
            Activation::Refused(message) => self.show_message(message),
        }
    }

    /// Opens an archive in the archive browser, or, with "Open archives
    /// as folders" off (ARC-022), in its default application other than
    /// this one.
    fn open_archive_or_file(&self, entry: &Entry) {
        if self.opens_zip_as_folder(entry) {
            // Like a folder, in the tab (ARC-026).
            self.navigate_or_report(&Self::zip_root_of(entry));
        } else if self.context().settings_data().preferences.browse_archives {
            self.open_archive(entry);
        } else {
            // The default opener never picks this app, so the archive is
            // not handed back here to be launched again.
            self.open_file(entry);
        }
    }

    /// Opens a file in its default application and records it among the
    /// recent files; a failure is shown in a dialog.
    pub(super) fn open_file(&self, entry: &Entry) {
        let entry = entry.clone();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let opened = window.context().open_file(&entry, window.upcast_ref()).await;
                if let Err(reason) = opened {
                    window.report_open_failure(&reason, &entry);
                }
            }
        ));
    }

    /// Opens the file at `uri`, which tab `id` tried to list as a folder.
    pub(super) fn open_file_location(&self, id: TabId, uri: &str) {
        let uri = uri.to_owned();
        let pending = self.begin_activation(id);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let result = query_entry(&uri).await;
                if !window.finish_activation(pending) {
                    return;
                }
                match result {
                    Ok(entry)
                        if window.is_picking()
                            && matches!(activation_for(&entry), Activation::File | Activation::Archive) =>
                    {
                        window.pick_activated(&entry);
                    }
                    Ok(entry) if activation_for(&entry) == Activation::File => window.open_file(&entry),
                    Ok(entry) if activation_for(&entry) == Activation::Archive => {
                        window.open_archive_or_file(&entry);
                    }
                    Ok(_) => {}
                    Err(error) => window.show_message(&error.to_string()),
                }
            }
        ));
    }

    /// Opens what was typed into the address bar and pressed Enter on.
    pub(super) fn submit_address(&self, text: &str) {
        self.open_address(text, AddressSource::Typed);
    }

    /// Goes to a pasted address: Paste and go, or the text selected
    /// elsewhere and middle-clicked onto the crumbs (NAV-032). A file
    /// named there is shown in its folder rather than launched, and the
    /// address is not added to the typed history.
    pub(super) fn go_to_pasted_address(&self, text: &str) {
        self.open_address(text, AddressSource::Pasted);
    }

    /// Opens the address `text`, given as `source` says.
    fn open_address(&self, text: &str, source: AddressSource) {
        let typed = text.trim();
        if is_web_address(typed) {
            self.accept_address(typed, source);
            self.open_web_address(typed);
            return;
        }
        let current = self.current_uri();
        let place = self.place_titled(typed);
        let unchanged_page = place.is_some() && place == current;
        // The Recycle Bin's, Recent's and Recent locations' own addresses
        // open them as the pages' do (SIDE-034).
        let is_page_uri = locations::is_home_alias(typed)
            || Page::from_uri(typed).is_some()
            || super::navigation::listed_place(VirtualPlace::from_uri(typed)).is_some();
        if unchanged_page || is_page_uri {
            self.accept_address(typed, source);
            self.navigate_or_report(typed);
            return;
        }
        let folder = match self.resolve_relative(text) {
            Ok(folder) => folder,
            Err(error) => {
                match place {
                    Some(place) => {
                        self.accept_address(typed, source);
                        self.navigate_or_report(&place);
                    }
                    None => self.show_message(&error.to_string()),
                }
                return;
            }
        };
        if let Some(inside) = self.typed_path_through_zip(&folder) {
            self.accept_address(typed, source);
            self.navigate_or_report(&inside);
            return;
        }
        let typed = typed.to_owned();
        let Some(tab) = self.imp().session.borrow().active_id() else {
            return;
        };
        let kind = match source {
            AddressSource::Typed => OpeningKind::Typed,
            AddressSource::Pasted => OpeningKind::Pasted,
        };
        // VIEW-068: Enter on the address the tab is going to already does
        // not start it over. A lookup of an address ends the edit once it
        // answers; nothing else would, so the address bar returns to its
        // crumbs now. A lookup asked for another way (pasted rather than
        // typed), or that lost its right to open a file as the user looked
        // at another tab meanwhile, is started over: this Enter decides
        // what a file it names does (SAFE-013).
        if self.is_going_to(tab, &folder) {
            match self.opening_kind(tab) {
                None | Some(OpeningKind::Item) => {
                    self.accept_address(&typed, source);
                    return;
                }
                Some(going) if going == kind && self.has_current_activation(tab) => return,
                Some(_) => {}
            }
        }
        let pending = self.begin_activation(tab);
        let target = folder.clone();
        // Tests count the lookup as answered also when it is cancelled,
        // even before it ran.
        #[cfg(test)]
        let answered = AnsweredOnDrop(self.downgrade());
        let lookup = Listing::spawn(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                #[cfg(test)]
                let _answered = answered;
                let opened = window.open_share(&folder).await;
                let result = if opened.is_none() {
                    Some(query_entry(&folder).await)
                } else {
                    None
                };
                // The user may have looked at another tab meanwhile, which
                // drops the lookup's right to open a file (SAFE-013).
                let is_current = window.ends_activation(pending);
                if !window.end_opening(tab) {
                    return;
                }
                let request = AddressRequest {
                    uri: &folder,
                    typed: &typed,
                    place: place.as_deref(),
                    source,
                };
                if let Some(share) = opened {
                    window.with_share(share, || {
                        if window.imp().session.borrow().is_active(tab) {
                            window.accept_address(request.typed, request.source);
                            window.navigate_or_report(&folder);
                        } else {
                            window.navigate_background_tab(tab, &folder);
                        }
                    });
                } else if let Some(result) = result {
                    if is_current {
                        window.open_typed_location(&request, result);
                    } else {
                        window.open_typed_folder_only(tab, &request, result);
                    }
                }
                window.after_opening(tab);
            }
        ));
        // The address stays in the address bar, with its progress, while
        // it is looked up, as in Windows Explorer.
        self.begin_opening(tab, &target, kind, lookup);
    }

    /// Tab `id`, moved here from another window while it was going to
    /// `target`, goes on there: the lookup starts over in this window and,
    /// as for a tab the user left, opens only a folder (VIEW-068,
    /// SAFE-013).
    pub(super) fn resume_opening(&self, id: TabId, target: &str) {
        let folder = target.to_owned();
        let lookup = Listing::spawn(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let result = query_entry(&folder).await;
                if !window.end_opening(id) {
                    return;
                }
                let request = AddressRequest {
                    uri: &folder,
                    typed: &folder,
                    place: None,
                    source: AddressSource::Pasted,
                };
                window.open_typed_folder_only(id, &request, result);
                window.after_opening(id);
            }
        ));
        self.begin_opening(id, target, OpeningKind::Pasted, lookup);
    }

    /// Opens the location a typed address resolved to, in tab `id`, which
    /// the user left while it was looked up: a folder opens there, where
    /// the user asked for it, but nothing else is opened or said.
    fn open_typed_folder_only(
        &self,
        id: TabId,
        request: &AddressRequest<'_>,
        result: Result<Entry, EntryError>,
    ) {
        let folder = match result {
            Ok(entry) => match activation_for(&entry) {
                Activation::Folder(folder) => folder,
                _ => return,
            },
            // A location on a share not mounted yet is not known to be a
            // folder: mounting it may find a file, which must not be
            // launched here (SAFE-013).
            Err(_) => return,
        };
        if self.imp().session.borrow().is_active(id) {
            self.accept_address(request.typed, request.source);
            self.navigate_or_report(&folder);
        } else {
            self.navigate_background_tab(id, &folder);
        }
    }

    /// The address `typed` is going to be opened: the crumbs show again,
    /// and a typed one goes to the top of the typed history (NAV-043).
    fn accept_address(&self, typed: &str, source: AddressSource) {
        self.finish_address();
        if source == AddressSource::Typed {
            self.address_bar().remember_typed(typed);
        }
    }

    /// Hands a typed web address to the web browser and says so, as
    /// Explorer and Dolphin do, where app.js refused it (NAV-036).
    fn open_web_address(&self, address: &str) {
        let on_error = glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |error: glib::Error| window.show_message(&error.to_string())
        );
        self.context().open_uri(address, self.upcast_ref(), on_error);
        self.show_message(&ox_core::i18n::format_message(
            "Opening {address} in your web browser.",
            &[("address", address)],
        ));
    }

    /// Opens the location an address resolved to, whose metadata query
    /// gave `result`.
    fn open_typed_location(&self, request: &AddressRequest<'_>, result: Result<Entry, EntryError>) {
        let entry = match (result, request.place) {
            (Ok(entry), _) => entry,
            (Err(EntryError::NotFound(_)), Some(place)) => {
                self.accept_address(request.typed, request.source);
                self.navigate_or_report(place);
                return;
            }
            // An unmounted share opens in the tab, which says why it is
            // unavailable and offers Try again.
            (Err(EntryError::NotMounted(_)), _) => {
                self.accept_address(request.typed, request.source);
                self.navigate_or_report(request.uri);
                return;
            }
            (Err(error), _) => {
                self.show_message(&error.to_string());
                return;
            }
        };
        match activation_for(&entry) {
            Activation::Refused(message) => self.show_message(message),
            Activation::File if request.source == AddressSource::Pasted => {
                self.accept_address(request.typed, request.source);
                self.show_in_its_folder(&entry.uri);
            }
            _ => {
                self.accept_address(request.typed, request.source);
                self.activate_entry(&entry);
            }
        }
    }

    /// Opens command-line or desktop locations, as `openIncoming`: the
    /// first folder in the active tab, the others in new tabs, and files
    /// in their applications.
    pub(crate) fn open_locations(&self, uris: Vec<String>) {
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                for (index, uri) in uris.iter().enumerate() {
                    let tab = if index == 0 {
                        IncomingTab::Active
                    } else {
                        IncomingTab::New
                    };
                    if let Some(share) = window.open_share(uri).await {
                        window.with_share(share, || window.open_incoming_folder(uri, tab));
                    } else {
                        let result = query_entry(uri).await;
                        window.open_incoming(uri, tab, result);
                    }
                }
            }
        ));
    }

    /// Opens one incoming location, whose metadata query gave `result`.
    pub(super) fn open_incoming(&self, uri: &str, tab: IncomingTab, result: Result<Entry, EntryError>) {
        let Ok(entry) = result else {
            // A missing or unreadable location opens as a tab that says so.
            self.open_incoming_folder(uri, tab);
            return;
        };
        match activation_for(&entry) {
            Activation::Folder(folder) => self.open_incoming_folder(&folder, tab),
            Activation::File => self.open_file(&entry),
            // The user handed the archive to this app, which may be its
            // default application: it is browsed whatever "Open archives as
            // folders" says, in the tab when ZIPs open like folders.
            Activation::Archive if self.browses_zip_as_folder(&entry) => {
                self.open_incoming_folder(&Self::zip_root_of(&entry), tab);
            }
            Activation::Archive => self.open_archive(&entry),
            Activation::Refused(message) => self.show_message(message),
        }
    }

    /// Opens the folder `uri` where `tab` says, showing an address the app
    /// cannot open in the message line.
    fn open_incoming_folder(&self, uri: &str, tab: IncomingTab) {
        let opened = match tab {
            IncomingTab::Active => self.navigate(uri),
            IncomingTab::New => self.add_tab(uri),
        };
        if let Err(error) = opened {
            self.show_message(&error.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{file_entry, folder_entry};

    /// parity: ARC-002
    #[test]
    fn folders_open_in_the_tab_files_in_an_application_and_zips_in_the_browser() {
        let folder = folder_entry("Projects");
        assert_eq!(activation_for(&folder), Activation::Folder(folder.uri.clone()));
        assert_eq!(activation_for(&file_entry("notes.txt")), Activation::File);
        assert_eq!(activation_for(&file_entry("photos.zip")), Activation::Archive);
        assert_eq!(activation_for(&file_entry("PHOTOS.ZIP")), Activation::Archive);
        assert_eq!(
            activation_for(&folder_entry("Archive.zip")),
            Activation::Folder(folder_entry("Archive.zip").uri)
        );
    }

    /// A folder's name never makes it a file, and a stale folder flag, such
    /// as a search row's, never makes a file a folder (`activation_kind`).
    ///
    /// parity: NAV-040
    #[test]
    fn the_kind_decides_what_opens_not_the_name_or_a_stale_flag() {
        let video_folder = folder_entry("clip.mp4");
        let mut stale = file_entry("report.txt");
        stale.is_dir = true;

        assert_eq!(
            activation_for(&video_folder),
            Activation::Folder(video_folder.uri.clone())
        );
        assert_eq!(activation_for(&stale), Activation::File);
    }

    #[test]
    fn special_items_and_dangling_links_are_refused() {
        for kind in [EntryKind::Special, EntryKind::Symlink, EntryKind::Unknown] {
            let mut entry = file_entry("pipe");
            entry.kind = kind;
            assert_eq!(
                activation_for(&entry),
                Activation::Refused(NOT_OPENABLE),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn shares_and_shortcuts_open_their_target() {
        let mut share = folder_entry("media");
        share.kind = EntryKind::Mountable;
        share.target_uri = Some("smb://nas/media".into());
        assert_eq!(
            activation_for(&share),
            Activation::Folder("smb://nas/media".into())
        );
    }
}
