// SPDX-License-Identifier: AGPL-3.0-only
//! The copy speed limit: a token bucket every copy of a run takes its
//! bytes from.
//!
//! The bucket fills at the limit, up to a quarter of a second's worth (or
//! one block, when that is more), and starts empty, so a run never
//! bursts above the limit when it starts. A copy takes the bytes of each
//! block it moves; when the bucket holds fewer, it waits until the limit
//! has paid them off. Waits are cut into short slices so Cancel stops a
//! throttled copy at once. Several copies may share one bucket (copies
//! side by side): each pays for its own blocks, and together they stay
//! at the limit.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::cancellation::Cancellation;
use super::error::TransferError;
use super::stream_copy::CHUNK_SIZE;

/// The longest a throttled copy sleeps before it looks at Cancel again.
const WAIT_SLICE: Duration = Duration::from_millis(50);

/// The time a throttle reads and sleeps by; tests use a virtual one.
pub(crate) trait Clock: Send + Sync {
    /// The current time.
    fn now(&self) -> Instant;
    /// Waits for `duration`.
    fn sleep(&self, duration: Duration);
}

/// The system's monotonic clock.
#[derive(Debug, Default)]
struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// A token bucket holding copies to a speed in bytes per second.
pub(crate) struct Throttle {
    /// The limit, in bytes per second; never 0.
    rate: u64,
    /// The most bytes the bucket holds, which is the largest burst.
    capacity: f64,
    /// The bytes in the bucket, negative while copies owe it, and when it
    /// was last filled.
    bucket: Mutex<Bucket>,
    clock: Box<dyn Clock>,
}

impl std::fmt::Debug for Throttle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Throttle")
            .field("rate", &self.rate)
            .finish_non_exhaustive()
    }
}

/// What a [`Throttle`] holds.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    filled_at: Instant,
}

impl Throttle {
    /// A throttle holding copies to `rate` bytes per second (at least 1).
    pub(crate) fn new(rate: u64) -> Self {
        Self::with_clock(rate, Box::new(SystemClock))
    }

    /// [`Throttle::new`] reading and sleeping by `clock`.
    #[expect(
        clippy::cast_precision_loss,
        reason = "a speed limit needs far less precision than f64 keeps"
    )]
    pub(crate) fn with_clock(rate: u64, clock: Box<dyn Clock>) -> Self {
        let rate = rate.max(1);
        let capacity = (rate as f64 / 4.0).max(CHUNK_SIZE as f64);
        let bucket = Bucket {
            tokens: 0.0,
            filled_at: clock.now(),
        };
        Self {
            rate,
            capacity,
            bucket: Mutex::new(bucket),
            clock,
        }
    }

    /// Takes `bytes` from the bucket, waiting until the limit has paid
    /// for them.
    ///
    /// # Errors
    ///
    /// [`TransferError::Cancelled`] when the user cancels while it waits.
    pub(crate) fn take(&self, bytes: u64, cancel: &Cancellation) -> Result<(), TransferError> {
        let mut wait = self.reserve(bytes);
        while !wait.is_zero() {
            cancel.check()?;
            let slice = wait.min(WAIT_SLICE);
            self.clock.sleep(slice);
            wait -= slice;
        }
        cancel.check()
    }

    /// Fills the bucket for the time since it was last filled, takes
    /// `bytes` from it, and returns how long the taker must wait to pay
    /// off what the bucket now owes.
    #[expect(
        clippy::cast_precision_loss,
        reason = "a speed limit needs far less precision than f64 keeps"
    )]
    fn reserve(&self, bytes: u64) -> Duration {
        let now = self.clock.now();
        let mut bucket = self.bucket.lock().unwrap_or_else(PoisonError::into_inner);
        let elapsed = now.saturating_duration_since(bucket.filled_at).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.rate as f64).min(self.capacity);
        bucket.filled_at = now;
        bucket.tokens -= bytes as f64;
        if bucket.tokens >= 0.0 {
            return Duration::ZERO;
        }
        Duration::from_secs_f64(-bucket.tokens / self.rate as f64)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// A clock whose sleeps only move its time on.
    #[derive(Debug, Clone)]
    struct VirtualClock {
        start: Instant,
        elapsed: Arc<Mutex<Duration>>,
    }

    impl VirtualClock {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                elapsed: Arc::default(),
            }
        }

        fn elapsed(&self) -> Duration {
            *self.elapsed.lock().expect("clock")
        }

        fn advance(&self, duration: Duration) {
            *self.elapsed.lock().expect("clock") += duration;
        }
    }

    impl Clock for VirtualClock {
        fn now(&self) -> Instant {
            self.start + self.elapsed()
        }

        fn sleep(&self, duration: Duration) {
            self.advance(duration);
        }
    }

    const MIB: u64 = 1024 * 1024;

    /// The synthetic transfer of `total` bytes in blocks, through a
    /// throttle of `rate` bytes per second; the time it took.
    fn transfer(rate: u64, total: u64, work_per_block: Duration) -> Duration {
        let clock = VirtualClock::new();
        let throttle = Throttle::with_clock(rate, Box::new(clock.clone()));
        let cancel = Cancellation::new();
        let mut left = total;
        while left > 0 {
            let block = left.min(CHUNK_SIZE as u64);
            // Reading and writing the block takes time of its own.
            clock.advance(work_per_block);
            throttle.take(block, &cancel).expect("not cancelled");
            left -= block;
        }
        clock.elapsed()
    }

    fn assert_within_a_fifth(took: Duration, expected: Duration) {
        let ratio = took.as_secs_f64() / expected.as_secs_f64();
        assert!(
            (0.8..=1.2).contains(&ratio),
            "took {took:?}, expected {expected:?}"
        );
    }

    #[test]
    fn a_synthetic_transfer_keeps_to_the_limit_within_a_fifth() {
        // 10 MiB at 2 MiB/s, with the disk itself much faster.
        let took = transfer(2 * MIB, 10 * MIB, Duration::from_millis(1));
        assert_within_a_fifth(took, Duration::from_secs(5));
        // 64 MiB at 50 MiB/s.
        let took = transfer(50 * MIB, 64 * MIB, Duration::from_micros(200));
        assert_within_a_fifth(took, Duration::from_secs_f64(64.0 / 50.0));
    }

    #[test]
    fn cancel_stops_a_throttled_copy_while_it_waits() {
        let clock = VirtualClock::new();
        let throttle = Throttle::with_clock(1024, Box::new(clock.clone()));
        let cancel = Cancellation::new();
        cancel.cancel();

        let taken = throttle.take(CHUNK_SIZE as u64, &cancel);

        assert_eq!(taken, Err(TransferError::Cancelled));
        // It never slept out the 256 seconds the block would have taken.
        assert!(clock.elapsed() < Duration::from_secs(1));
    }
}
