// SPDX-License-Identifier: AGPL-3.0-only
//! Work on parts of an archive done on several processors, with the
//! results taken in the order the parts were handed out.
//!
//! Compressing and decompressing take most of an archive's time and none
//! of it depends on the parts before, so the thread running the job reads
//! the parts and takes the results in, in order, while a few workers do
//! the rest. An archive therefore comes out the same however many
//! processors there are.

use std::collections::VecDeque;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::ArchiveError;

/// The most workers of one job: more would mostly fill memory with parts
/// waiting for the one thread that reads and writes the archive.
const MAX_WORKERS: usize = 8;

type Job = Box<dyn FnOnce() + Send>;

/// Workers started as parts are handed out, and the results still to
/// come. Dropping it waits for the parts being worked on; the others are
/// dropped undone.
pub(super) struct OrderedPool<T> {
    jobs: Option<Sender<Job>>,
    queue: Arc<Mutex<Receiver<Job>>>,
    abandoned: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    workers: usize,
    pending: VecDeque<Receiver<T>>,
}

impl<T: Send + 'static> OrderedPool<T> {
    /// A pool of as many workers as the computer runs at once, at most
    /// `most`.
    pub(super) fn new(most: usize) -> Self {
        let (jobs, queue) = mpsc::channel();
        let processors = thread::available_parallelism().map_or(1, std::num::NonZero::get);
        Self {
            jobs: Some(jobs),
            queue: Arc::new(Mutex::new(queue)),
            abandoned: Arc::default(),
            threads: Vec::new(),
            workers: processors.min(most).clamp(1, MAX_WORKERS),
            pending: VecDeque::new(),
        }
    }

    /// Hands out `work`.
    pub(super) fn submit(&mut self, work: impl FnOnce() -> T + Send + 'static) {
        if self.threads.len() < self.workers.min(self.pending.len() + 1) {
            let queue = Arc::clone(&self.queue);
            let abandoned = Arc::clone(&self.abandoned);
            self.threads
                .push(thread::spawn(move || work_off(&queue, &abandoned)));
        }
        let (done, result) = mpsc::channel();
        let job: Job = Box::new(move || {
            let _ = done.send(work());
        });
        if let Some(jobs) = &self.jobs {
            // Work that could not be handed out has no result, which
            // `next` reports.
            let _ = jobs.send(job);
        }
        self.pending.push_back(result);
    }

    /// How many results are still to be taken.
    pub(super) fn len(&self) -> usize {
        self.pending.len()
    }

    /// Whether enough parts are handed out to keep every worker busy.
    pub(super) fn is_full(&self) -> bool {
        self.len() >= self.workers * 2
    }

    /// The result of the oldest part whose result was not taken, waiting
    /// for it; `None` when all were taken.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::DamagedArchive`] when the work panicked, as for the
    /// job as a whole ([`on_worker`](super::worker::on_worker)).
    pub(super) fn next(&mut self) -> Option<Result<T, ArchiveError>> {
        self.next_ticking(Duration::MAX, &mut || {})
    }

    /// [`Self::next`], calling `waiting` after every `tick` it waits.
    ///
    /// # Errors
    ///
    /// As [`Self::next`].
    pub(super) fn next_ticking(
        &mut self,
        tick: Duration,
        waiting: &mut dyn FnMut(),
    ) -> Option<Result<T, ArchiveError>> {
        let result = self.pending.pop_front()?;
        loop {
            match result.recv_timeout(tick) {
                Ok(result) => return Some(Ok(result)),
                Err(RecvTimeoutError::Timeout) => waiting(),
                Err(RecvTimeoutError::Disconnected) => return Some(Err(ArchiveError::DamagedArchive)),
            }
        }
    }
}

impl<T> Drop for OrderedPool<T> {
    fn drop(&mut self) {
        self.abandoned.store(true, Ordering::Release);
        self.jobs = None;
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Does the jobs of `queue` until it closes.
fn work_off(queue: &Mutex<Receiver<Job>>, abandoned: &AtomicBool) {
    loop {
        // One worker waits on the queue at a time; the others wait for it.
        let job = queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok(job) = job else {
            return;
        };
        if !abandoned.load(Ordering::Acquire) {
            // A panic drops the job's result, which says so.
            let _ = panic::catch_unwind(AssertUnwindSafe(job));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_come_in_the_order_the_parts_were_handed_out() {
        let mut pool = OrderedPool::new(4);
        for part in 0..20_u64 {
            pool.submit(move || {
                thread::sleep(Duration::from_millis((20 - part) % 5));
                part
            });
        }
        assert_eq!(pool.len(), 20);
        let mut results = Vec::new();
        while let Some(result) = pool.next() {
            results.push(result.expect("no panic"));
        }
        assert_eq!(results, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn a_part_that_panics_is_a_damaged_archive_and_the_others_go_on() {
        let mut pool = OrderedPool::new(1);
        pool.submit(|| panic!("a decoder met data it never foresaw"));
        pool.submit(|| 7);
        assert_eq!(pool.next(), Some(Err(ArchiveError::DamagedArchive)));
        assert_eq!(pool.next(), Some(Ok(7)));
        assert_eq!(pool.next(), None);
    }
}
