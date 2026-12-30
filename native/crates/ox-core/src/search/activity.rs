// SPDX-License-Identifier: AGPL-3.0-only
//! Shared user-activity signal used to pace automatic background indexing
//! while the user is actively interacting with any OpenXplorer window.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gio::prelude::CancellableExt;

/// Default quiet period after the most recent user interaction before
/// automatic local scans start or resume.
const DEFAULT_QUIET_MS: u64 = 700;

/// Maximum time an automatic scan may be deferred under continuous
/// interaction so indexing still makes bounded progress.
const DEFAULT_MAX_DEFER_MS: u64 = 5_000;

/// Sleep slice used when yielding an in-progress automatic scan.
const YIELD_SLICE: Duration = Duration::from_millis(25);

#[derive(Debug)]
struct Inner {
    origin: Instant,
    /// Milliseconds since `origin` + 1 of the latest user interaction (`0` = never).
    last_activity_ms: AtomicU64,
    /// Milliseconds since `origin` + 1 when deferral began (`0` = not deferred).
    first_deferred_ms: AtomicU64,
    quiet_window_ms: u64,
    max_defer_ms: u64,
}

/// Lock-free, cloneable user-activity signal shared across windows and the
/// background search indexer.
#[derive(Debug, Clone)]
pub struct ActivitySignal {
    inner: Arc<Inner>,
}

impl Default for ActivitySignal {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivitySignal {
    /// Creates a signal with the default 700 ms quiet window and 5 s max
    /// deferral cap.
    #[must_use]
    pub fn new() -> Self {
        Self::with_windows(
            Duration::from_millis(DEFAULT_QUIET_MS),
            Duration::from_millis(DEFAULT_MAX_DEFER_MS),
        )
    }

    /// Creates a signal with custom quiet and max-deferral durations.
    #[must_use]
    pub fn with_windows(quiet_window: Duration, max_defer: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                origin: Instant::now(),
                last_activity_ms: AtomicU64::new(0),
                first_deferred_ms: AtomicU64::new(0),
                quiet_window_ms: u64::try_from(quiet_window.as_millis()).unwrap_or(u64::MAX),
                max_defer_ms: u64::try_from(max_defer.as_millis()).unwrap_or(u64::MAX),
            }),
        }
    }

    fn now_stamp(&self) -> u64 {
        let elapsed = u64::try_from(self.inner.origin.elapsed().as_millis()).unwrap_or(u64::MAX - 1);
        elapsed.saturating_add(1)
    }

    /// Records a user interaction right now. Cheap, lock-free, and safe to
    /// call from high-frequency UI handlers.
    pub fn mark_activity(&self) {
        let stamp = self.now_stamp();
        self.inner.last_activity_ms.fetch_max(stamp, Ordering::Relaxed);
    }

    /// True if a user interaction occurred within the quiet window.
    #[must_use]
    pub fn is_active(&self) -> bool {
        let last = self.inner.last_activity_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = self.now_stamp();
        now.saturating_sub(last) < self.inner.quiet_window_ms
    }

    /// True if automatic background scanning should defer right now.
    /// Resets the deferral window once the user is idle, and caps continuous
    /// deferral at `max_defer_ms` so indexing never starves indefinitely.
    #[must_use]
    pub fn should_defer_automatic(&self) -> bool {
        if !self.is_active() {
            self.inner.first_deferred_ms.store(0, Ordering::Relaxed);
            return false;
        }
        let now = self.now_stamp();
        let started = match self.inner.first_deferred_ms.compare_exchange(
            0,
            now,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => now,
            Err(existing) => existing,
        };
        now.saturating_sub(started) < self.inner.max_defer_ms
    }

    /// Yields an in-progress automatic scan in short cancellable slices while
    /// the user is actively interacting (outside any DB lock or transaction).
    pub fn yield_if_active(&self, cancellable: &gio::Cancellable) {
        while !cancellable.is_cancelled() && self.should_defer_automatic() {
            std::thread::sleep(YIELD_SLICE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_without_activity_never_defers() {
        let signal = ActivitySignal::new();
        assert!(!signal.is_active());
        assert!(!signal.should_defer_automatic());
    }

    #[test]
    fn activity_defers_until_quiet_window_elapses() {
        let signal = ActivitySignal::with_windows(
            Duration::from_millis(40),
            Duration::from_millis(500),
        );
        signal.mark_activity();
        assert!(signal.is_active());
        assert!(signal.should_defer_automatic());
        std::thread::sleep(Duration::from_millis(55));
        assert!(!signal.is_active());
        assert!(!signal.should_defer_automatic());
    }

    #[test]
    fn continuous_activity_caps_deferral_at_max_window() {
        let signal = ActivitySignal::with_windows(
            Duration::from_millis(120),
            Duration::from_millis(60),
        );
        signal.mark_activity();
        assert!(signal.should_defer_automatic());
        std::thread::sleep(Duration::from_millis(75));
        signal.mark_activity();
        assert!(signal.is_active());
        assert!(
            !signal.should_defer_automatic(),
            "max deferral cap allows bounded progress"
        );
    }
}
