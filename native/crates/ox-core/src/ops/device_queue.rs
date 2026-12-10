// SPDX-License-Identifier: AGPL-3.0-only
//! Per-device FIFO operation queue.
//!
//! Serializes heavy bulk file operations targeting the same physical device
//! (`st_dev`) to avoid disk thrashing, while allowing operations targeting
//! different drives to run concurrently. Cross-device operations acquire
//! device permits in sorted `st_dev` order to prevent AB-BA deadlocks, and
//! waiting operations wake promptly on [`Cancellation`].

use std::collections::{HashMap, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use super::error::OpsError;
use crate::gio_node::GioNode;
use crate::transfer::{Cancellation, Node};

/// How often a queued operation checks [`Cancellation`] while waiting for a
/// device permit.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// FIFO ticket queue for a single `st_dev`.
#[derive(Default)]
struct DeviceSlot {
    state: Mutex<SlotState>,
    ready: Condvar,
}

#[derive(Default)]
struct SlotState {
    next_ticket: u64,
    queue: VecDeque<u64>,
}

/// Coordinates exclusive per-device permits across concurrent transfer workers.
#[derive(Default)]
pub(crate) struct DeviceQueue {
    slots: Mutex<HashMap<u64, Arc<DeviceSlot>>>,
}

/// RAII permit for a single device; releasing it wakes the next queued waiter.
struct DevicePermit {
    slot: Arc<DeviceSlot>,
    ticket: u64,
}

impl Drop for DevicePermit {
    fn drop(&mut self) {
        let mut state = self.slot.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.queue.retain(|&ticket| ticket != self.ticket);
        self.slot.ready.notify_all();
    }
}

/// RAII guard holding exclusive permits for one or more devices until the
/// transfer finishes or unwinds.
pub(crate) struct DeviceGuard {
    _permits: Vec<DevicePermit>,
}

impl DeviceQueue {
    /// Creates an empty queue with no active devices.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Acquires exclusive FIFO permits for every unique device in `devices`,
    /// sorted by `st_dev` to avoid cross-device deadlocks.
    ///
    /// # Errors
    ///
    /// [`OpsError::Cancelled`] if `cancel` is triggered before or while
    /// waiting in a device queue; any permits already acquired are released
    /// automatically.
    pub(crate) fn acquire(&self, devices: &[u64], cancel: &Cancellation) -> Result<DeviceGuard, OpsError> {
        cancel.check()?;
        if devices.is_empty() {
            return Ok(DeviceGuard { _permits: Vec::new() });
        }

        let mut sorted = devices.to_vec();
        sorted.sort_unstable();
        sorted.dedup();

        let mut permits = Vec::with_capacity(sorted.len());
        for device in sorted {
            permits.push(self.acquire_one(device, cancel)?);
        }
        Ok(DeviceGuard { _permits: permits })
    }

    fn slot_for(&self, device: u64) -> Arc<DeviceSlot> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(slots.entry(device).or_default())
    }

    fn acquire_one(&self, device: u64, cancel: &Cancellation) -> Result<DevicePermit, OpsError> {
        let slot = self.slot_for(device);
        let mut state = slot.state.lock().unwrap_or_else(PoisonError::into_inner);
        if cancel.is_cancelled() {
            return Err(OpsError::Cancelled);
        }
        let ticket = state.next_ticket;
        state.next_ticket = state.next_ticket.wrapping_add(1);
        state.queue.push_back(ticket);

        while state.queue.front() != Some(&ticket) {
            if cancel.is_cancelled() {
                state.queue.retain(|&queued| queued != ticket);
                slot.ready.notify_all();
                return Err(OpsError::Cancelled);
            }
            let (next_state, _) = slot
                .ready
                .wait_timeout(state, CANCEL_POLL_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner);
            state = next_state;
        }

        if cancel.is_cancelled() {
            state.queue.retain(|&queued| queued != ticket);
            slot.ready.notify_all();
            return Err(OpsError::Cancelled);
        }

        drop(state);
        Ok(DevicePermit { slot, ticket })
    }
}

/// Process-wide per-device operation queue shared by local transfer workers.
pub(crate) fn global_device_queue() -> &'static DeviceQueue {
    static QUEUE: OnceLock<DeviceQueue> = OnceLock::new();
    QUEUE.get_or_init(DeviceQueue::new)
}

/// Returns the `st_dev` of `path` without following a trailing symlink,
/// falling back to its parent folder when `path` does not exist yet.
fn device_id_for_path(path: &Path) -> Option<u64> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        return Some(meta.dev());
    }
    path.parent()
        .and_then(|parent| std::fs::metadata(parent).ok())
        .map(|meta| meta.dev())
}

/// Collects the local `st_dev` device identifiers for every `file://` URI in
/// `uris`; non-local URIs (SMB, MTP, Trash, etc.) are ignored.
pub(crate) fn device_ids_for_uris<'a>(uris: impl IntoIterator<Item = &'a str>) -> Vec<u64> {
    let mut devices = Vec::new();
    for uri in uris {
        if let Some(path) = GioNode::new(uri).path() {
            if let Some(dev) = device_id_for_path(&path) {
                devices.push(dev);
            }
        }
    }
    devices.sort_unstable();
    devices.dedup();
    devices
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Barrier;
    use std::thread;
    use std::time::Instant;

    use super::*;

    #[test]
    fn same_device_operations_serialize() {
        let queue = Arc::new(DeviceQueue::new());
        let cancel = Cancellation::new();
        let guard = queue.acquire(&[42], &cancel).expect("acquire device 42");

        let entered = Arc::new(AtomicBool::new(false));
        let entered_worker = Arc::clone(&entered);
        let queue_worker = Arc::clone(&queue);
        let worker = thread::spawn(move || {
            let _second = queue_worker
                .acquire(&[42], &Cancellation::new())
                .expect("acquire device 42 after release");
            entered_worker.store(true, Ordering::SeqCst);
        });

        thread::sleep(Duration::from_millis(60));
        assert!(
            !entered.load(Ordering::SeqCst),
            "second operation on the same device must wait until the first finishes"
        );

        drop(guard);
        worker.join().expect("worker joined");
        assert!(entered.load(Ordering::SeqCst));
    }

    #[test]
    fn different_devices_run_concurrently() {
        let queue = Arc::new(DeviceQueue::new());
        let barrier = Arc::new(Barrier::new(2));

        let q1 = Arc::clone(&queue);
        let b1 = Arc::clone(&barrier);
        let t1 = thread::spawn(move || {
            let _guard = q1.acquire(&[100], &Cancellation::new()).expect("dev 100");
            b1.wait();
        });

        let q2 = Arc::clone(&queue);
        let b2 = Arc::clone(&barrier);
        let t2 = thread::spawn(move || {
            let _guard = q2.acquire(&[200], &Cancellation::new()).expect("dev 200");
            b2.wait();
        });

        t1.join().expect("t1 joined");
        t2.join().expect("t2 joined");
    }

    #[test]
    fn queued_operation_respects_cancellation_promptly() {
        let queue = Arc::new(DeviceQueue::new());
        let holder = queue
            .acquire(&[77], &Cancellation::new())
            .expect("holder acquires device 77");

        let waiter_cancel = Cancellation::new();
        let waiter_cancel_clone = waiter_cancel.clone();
        let queue_waiter = Arc::clone(&queue);
        let waiter = thread::spawn(move || {
            let start = Instant::now();
            let result = queue_waiter.acquire(&[77], &waiter_cancel_clone);
            (result.err(), start.elapsed())
        });

        // A third waiter behind the cancelled one must still proceed once the
        // holder drops its guard.
        let queue_third = Arc::clone(&queue);
        let third_entered = Arc::new(AtomicBool::new(false));
        let third_entered_clone = Arc::clone(&third_entered);
        thread::sleep(Duration::from_millis(20));
        let third = thread::spawn(move || {
            let _guard = queue_third
                .acquire(&[77], &Cancellation::new())
                .expect("third waiter acquires device 77");
            third_entered_clone.store(true, Ordering::SeqCst);
        });

        thread::sleep(Duration::from_millis(30));
        waiter_cancel.cancel();

        let (err, elapsed) = waiter.join().expect("waiter joined");
        assert_eq!(err, Some(OpsError::Cancelled));
        assert!(
            elapsed < Duration::from_secs(1),
            "cancellation should wake within ~100ms poll interval, took {elapsed:?}"
        );

        drop(holder);
        third.join().expect("third waiter joined");
        assert!(third_entered.load(Ordering::SeqCst));
    }

    #[test]
    fn cross_device_sorted_acquisition_avoids_deadlock() {
        let queue = Arc::new(DeviceQueue::new());
        let q1 = Arc::clone(&queue);
        let q2 = Arc::clone(&queue);

        let t1 = thread::spawn(move || {
            for _ in 0..50 {
                let _g = q1.acquire(&[2, 1], &Cancellation::new()).expect("acquire [2, 1]");
            }
        });
        let t2 = thread::spawn(move || {
            for _ in 0..50 {
                let _g = q2.acquire(&[1, 2], &Cancellation::new()).expect("acquire [1, 2]");
            }
        });

        t1.join().expect("t1 joined");
        t2.join().expect("t2 joined");
    }
}
