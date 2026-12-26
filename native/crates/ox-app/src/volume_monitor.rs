// SPDX-License-Identifier: AGPL-3.0-only
//! The desktop's volume monitor, made on a thread of its own.
//!
//! GIO makes its one volume monitor the first time anything asks for it,
//! and that asks every remote monitor `GVfs` installs (`UDisks2`, gphoto2,
//! MTP, AFC, GNOME Online Accounts) over D-Bus, one after another, and
//! waits for each: starting a monitor that probes a camera or an iPad has
//! taken 24 seconds after a boot. Asked on the main thread, that held up
//! the first window, and the first Open or Save dialog the desktop portal
//! asked for, with the application that called the portal waiting on it.
//!
//! So the monitor is made on a worker thread as soon as the app starts
//! ([`start`]). Until it is ready nothing waits for it: windows show at
//! once without the drives and devices it reports, and add them, and
//! follow its signals, when it is ready ([`when_ready`]). GIO keeps the
//! monitor while a reference to it is held; the worker keeps its own until
//! the main thread holds one, so the monitor is made once. Its signals are
//! delivered on the main loop: the worker has no main context of its own.

use std::cell::RefCell;
use std::sync::mpsc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gio, glib};

/// Something that waits for the monitor on the main thread.
type Then = Box<dyn FnOnce(&gio::VolumeMonitor)>;

/// What waits for the monitor on the main thread.
type Waiting = Vec<Then>;

/// Where making the monitor is.
enum State {
    /// Nothing asked for it yet.
    NotStarted,
    /// The worker is making it; these run once it is ready.
    Starting(Waiting),
    /// Made, and held on the main thread.
    Ready(gio::VolumeMonitor),
}

thread_local! {
    static STATE: RefCell<State> = const { RefCell::new(State::NotStarted) };
}

/// Starts making the monitor on a worker thread, unless that started
/// already. Call it on the main thread.
pub(crate) fn start() {
    let starts = STATE.with_borrow_mut(|state| {
        if matches!(state, State::NotStarted) {
            *state = State::Starting(Vec::new());
            true
        } else {
            false
        }
    });
    if !starts {
        return;
    }
    let (made, ready) = async_channel::bounded::<()>(1);
    let (held, holding) = mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("ox-volume-monitor".to_owned())
        .spawn(move || {
            let monitor = gio::VolumeMonitor::get();
            let _ = made.send_blocking(());
            // GIO drops the monitor with its last reference: this one is
            // kept until the main thread holds its own, or gives up.
            let _ = holding.recv();
            drop(monitor);
        });
    if spawned.is_err() {
        // No thread could be started: the monitor is made here instead.
        become_ready(&gio::VolumeMonitor::get());
        return;
    }
    glib::spawn_future_local(async move {
        // The worker has made it (or ended), so this only takes a
        // reference to the monitor GIO keeps.
        let _ = ready.recv().await;
        let monitor = gio::VolumeMonitor::get();
        let _ = held.send(());
        become_ready(&monitor);
    });
}

/// Keeps `monitor` and runs what waited for it.
fn become_ready(monitor: &gio::VolumeMonitor) {
    let waiting =
        STATE.with_borrow_mut(
            |state| match std::mem::replace(state, State::Ready(monitor.clone())) {
                State::Starting(waiting) => waiting,
                State::NotStarted | State::Ready(_) => Vec::new(),
            },
        );
    for run in waiting {
        run(monitor);
    }
}

/// The monitor when it is ready, else `None` (and it is started).
pub(crate) fn ready() -> Option<gio::VolumeMonitor> {
    start();
    STATE.with_borrow(|state| match state {
        State::Ready(monitor) => Some(monitor.clone()),
        State::NotStarted | State::Starting(_) => None,
    })
}

/// Runs `then` with the monitor: now when it is ready, else once it is.
pub(crate) fn when_ready(then: impl FnOnce(&gio::VolumeMonitor) + 'static) {
    start();
    let mut then: Option<Then> = Some(Box::new(then));
    let now = STATE.with_borrow_mut(|state| match state {
        State::Ready(monitor) => Some(monitor.clone()),
        State::Starting(waiting) => {
            waiting.extend(then.take());
            None
        }
        State::NotStarted => None,
    });
    if let (Some(monitor), Some(then)) = (now, then) {
        then(&monitor);
    }
}

/// The mounts the monitor knows, none before it is ready.
pub(crate) fn mounts() -> Vec<gio::Mount> {
    ready().map(|monitor| monitor.mounts()).unwrap_or_default()
}

/// The volumes the monitor knows, none before it is ready.
pub(crate) fn volumes() -> Vec<gio::Volume> {
    ready().map(|monitor| monitor.volumes()).unwrap_or_default()
}

/// The monitor, waiting at most `patience` for it to be ready.
pub(crate) async fn within(patience: Duration) -> Option<gio::VolumeMonitor> {
    if let Some(monitor) = ready() {
        return Some(monitor);
    }
    let (sender, receiver) = async_channel::bounded::<gio::VolumeMonitor>(1);
    when_ready(move |monitor| {
        let _ = sender.try_send(monitor.clone());
    });
    glib::future_with_timeout(patience, receiver.recv())
        .await
        .ok()?
        .ok()
}
