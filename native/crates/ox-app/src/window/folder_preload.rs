// SPDX-License-Identifier: AGPL-3.0-only
//! Keep at most one speculative listing per window. The ordinary loader
//! pauses after the first batch, so adoption neither repeats the I/O nor
//! exposes an incomplete listing as a directory cache hit.
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::subclass::prelude::*;
use ox_core::entry::{Entry, EntryError};
use ox_core::location::{is_smb_location, parent_location};

use super::{session::TabId, BrowserWindow};
use crate::folder_view::{
    loader::{self, Listing},
    watch,
};

#[derive(Debug)]
pub(super) struct Preload {
    uri: String,
    tab: TabId,
    _task: Listing,
    reader: Rc<std::cell::RefCell<Option<Reader>>>,
}
#[derive(Debug)]
pub(super) struct OpenedShare {
    uri: String,
    reader: Reader,
    first: Option<Vec<Entry>>,
}
struct Reader {
    _listing: Listing,
    _watch: watch::Watch,
    changed: Rc<Cell<bool>>,
    batches: async_channel::Receiver<Result<Vec<Entry>, EntryError>>,
    resume: async_channel::Sender<()>,
}
impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reader")
    }
}
impl Reader {
    fn start(uri: &str) -> Self {
        let changed = Rc::new(Cell::new(false));
        let dirty = changed.clone();
        let watch = watch::watch_folder(uri, move || dirty.set(true));
        let (tx, batches) = async_channel::bounded(1);
        let (resume, gate) = async_channel::bounded(1);
        let end = tx.clone();
        let listing = loader::list_folder_async(
            uri,
            async move |rows| {
                if tx.send(Ok(rows)).await.is_ok() {
                    let _ = gate.recv().await;
                }
            },
            move |result| {
                if let Err(error) = result {
                    let _ = end.try_send(Err(error));
                }
            },
        );
        Self {
            _listing: listing,
            _watch: watch,
            changed,
            batches,
            resume,
        }
    }
}

impl BrowserWindow {
    pub(super) fn prepare_folder(&self, uri: Option<&str>) {
        let mut slot = self.imp().preload.borrow_mut();
        let Some(uri) = uri else {
            slot.take();
            return;
        };
        let Some(tab) = self.imp().session.borrow().active_id() else {
            return;
        };
        if slot.as_ref().is_some_and(|p| p.uri == uri && p.tab == tab) {
            return;
        }
        slot.take();
        // Never probe a new share, a server root or another location simply
        // because it appeared in search results or the address bar.
        if !(uri.starts_with("file:///") || is_smb_location(uri))
            || parent_location(uri) != self.current_uri()
            || self
                .context()
                .network()
                .sign_out_registry()
                .check_listing(uri)
                .is_err()
            || !self.context().settings_data().preferences.preload_folders
        {
            return;
        }
        let reader = Rc::new(std::cell::RefCell::new(None));
        let pending = reader.clone();
        let address = uri.to_owned();
        let task = Listing::spawn(async move {
            glib::timeout_future(Duration::from_millis(100)).await;
            pending.replace(Some(Reader::start(&address)));
            glib::timeout_future(Duration::from_millis(1500)).await;
            pending.take();
        });
        *slot = Some(Preload {
            uri: uri.into(),
            tab,
            _task: task,
            reader,
        });
    }

    // An explicit SMB address may name a file. Try listing first and
    // leave every failure to the ordinary metadata and activation path.
    pub(super) async fn open_share(&self, uri: &str) -> Option<OpenedShare> {
        if !is_smb_location(uri)
            || ox_core::location::is_smb_server(uri)
            || self
                .context()
                .network()
                .sign_out_registry()
                .check_listing(uri)
                .is_err()
        {
            return None;
        }
        let tab = self.imp().session.borrow().active_id();
        let reader = self
            .imp()
            .preload
            .take()
            .filter(|p| Some(p.tab) == tab && p.uri == uri)
            .and_then(|p| p.reader.take())
            .filter(|r| !r.changed.get() && r._watch.is_live())
            .unwrap_or_else(|| Reader::start(uri));
        let first = match reader.batches.recv().await {
            Ok(Ok(rows)) => Some(rows),
            Ok(Err(_)) => return None,
            Err(_) => None, // successfully listed empty folder
        };
        Some(OpenedShare {
            uri: uri.to_owned(),
            reader,
            first,
        })
    }

    // Only the synchronous navigation initiated by this request may
    // adopt the listing. Never keep it for a later visit.
    pub(super) fn with_share(&self, opened: OpenedShare, navigate: impl FnOnce()) {
        self.imp().opened_share.replace(Some(opened));
        navigate();
        self.imp().opened_share.take();
    }

    pub(super) fn list_prepared(
        &self,
        id: TabId,
        uri: &str,
        allow: bool,
        mut batch: impl AsyncFnMut(Vec<Entry>) + 'static,
        done: impl FnOnce(Result<(), EntryError>) + 'static,
    ) -> Listing {
        let opened = self
            .imp()
            .preload
            .take()
            .filter(|p| allow && p.tab == id && p.uri == uri)
            .and_then(|p| p.reader.take())
            .filter(|r| !r.changed.get() && r._watch.is_live());
        let direct = self
            .imp()
            .opened_share
            .take()
            .filter(|s| allow && s.uri == uri && !s.reader.changed.get());
        let (reader, first) = match direct {
            Some(s) => (s.reader, s.first),
            None => match opened {
                Some(reader) => (reader, None),
                None => return loader::list_folder_async(uri, batch, done),
            },
        };
        Listing::spawn(async move {
            if let Some(rows) = first {
                batch(rows).await;
                let _ = reader.resume.try_send(());
            }
            while let Ok(result) = reader.batches.recv().await {
                match result {
                    Ok(rows) => batch(rows).await,
                    Err(error) => {
                        done(Err(error));
                        return;
                    }
                }
                let _ = reader.resume.try_send(());
            }
            drop(reader);
            done(Ok(()));
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::harness::{wait_until, Fixture, TestWindow};

    #[gtk::test]
    fn a_prepared_folder_delivers_every_batch_once() {
        let fixture = Fixture::standard();
        for n in 0..96 {
            std::fs::write(fixture.path("Documents").join(format!("item-{n}")), b"text").unwrap();
        }
        let test = TestWindow::open(&fixture.uri());
        test.wait_for_listing("the parent");
        let window = &test.window;
        window.prepare_folder(Some("smb://example.invalid/shared/other"));
        assert!(window.imp().preload.borrow().is_none());
        let uri = fixture.uri_of("Documents");
        window.prepare_folder(Some(&uri));
        wait_until("the first batch to be ready", || {
            window
                .imp()
                .preload
                .borrow()
                .as_ref()
                .is_some_and(|p| p.reader.borrow().as_ref().is_some_and(|r| !r.batches.is_empty()))
        });
        window.navigate(&uri).unwrap();
        test.wait_for_listing("the prepared folder");
        let mut names = test.names();
        names.sort();
        let mut expected: Vec<_> = (0..96).map(|n| format!("item-{n}")).collect();
        expected.sort();
        assert_eq!(names, expected);
    }
}
