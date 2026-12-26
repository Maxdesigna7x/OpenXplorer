// SPDX-License-Identifier: AGPL-3.0-only
//! What a run's copies do besides copying bytes: check each copied file
//! before it is published, and hold the copy to a speed.
//!
//! Settings → Files & folders → "Verify copied files" and "Copy speed
//! limit" set them. Windows 11 File Explorer has neither, so both are off
//! in Pure Windows mode, and off by default.
//!
//! [`CopyOptions`] is the seam later copy features build on: with both
//! options off, a file is copied by the backend's own copy
//! ([`Node::copy_file`](super::Node::copy_file), `g_file_copy`); with
//! either on, through the engine's own
//! [`StreamCopier`](super::stream_copy::StreamCopier), which reads and
//! writes in [`CHUNK_SIZE`](super::stream_copy::CHUNK_SIZE) blocks, takes
//! the blocks through one [`Throttle`] per run, and computes the BLAKE3
//! digest a full verification compares.

use std::sync::Arc;

use serde::Serialize;

use super::throttle::Throttle;

/// How a copied file is checked before it is published under its final
/// name (`preferences.copyVerify`). A file that fails the check is never
/// published: the item fails as any failed copy does, and its staging is
/// removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CopyVerify {
    /// No check, as in Windows.
    #[default]
    Off,
    /// The copy's size must be the original's, and its modification time
    /// the original's within [`QUICK_TIME_TOLERANCE`], where the
    /// destination keeps modification times.
    Quick,
    /// The copy is read back from the destination, and the BLAKE3 digest
    /// of what was read must be that of what was read from the original.
    Full,
}

impl CopyVerify {
    /// Every choice, in the order Settings lists them.
    pub const ALL: [CopyVerify; 3] = [CopyVerify::Off, CopyVerify::Quick, CopyVerify::Full];

    /// The value stored in `settings.json`.
    pub const fn as_str(self) -> &'static str {
        match self {
            CopyVerify::Off => "off",
            CopyVerify::Quick => "quick",
            CopyVerify::Full => "full",
        }
    }

    /// The choice stored as `key`, or `None` for anything else.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|choice| choice.as_str() == key)
    }

    /// True for [`CopyVerify::Off`], the default, which is not stored.
    pub fn is_off(&self) -> bool {
        *self == CopyVerify::Off
    }
}

/// How far a quick check lets the copy's modification time differ from
/// the original's, in seconds: FAT stores times in 2-second steps, and
/// some SMB servers round them too.
pub const QUICK_TIME_TOLERANCE: u64 = 2;

/// The speed limits Settings offers, in MiB per second (shown as MB/s,
/// as Windows names them); 0 is no limit. Only these are stored.
pub const COPY_SPEED_LIMITS: [u32; 6] = [0, 10, 25, 50, 100, 250];

/// What a run's copies do besides copying bytes. The default copies as
/// Windows does: no check, no speed limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CopyOptions {
    /// How each copied file is checked before it is published.
    pub verify: CopyVerify,
    /// The most a run's copies write per second, in MiB; 0 is no limit.
    pub speed_limit_mib: u32,
}

impl CopyOptions {
    /// True when files are copied by the engine's own streams instead of
    /// the backend's copy: a check or a speed limit needs every block to
    /// pass through the engine.
    pub fn streams(&self) -> bool {
        self.verify != CopyVerify::Off || self.speed_limit_mib > 0
    }

    /// The speed limit in bytes per second, or `None` without one.
    pub fn bytes_per_second(&self) -> Option<u64> {
        (self.speed_limit_mib > 0).then(|| u64::from(self.speed_limit_mib) * 1024 * 1024)
    }
}

/// The copy options of one engine, and the throttle every copy of its
/// runs shares, so files copied one after another, or side by side, are
/// held to the limit together.
#[derive(Debug, Clone, Default)]
pub(crate) struct Copying {
    /// The options the user chose.
    pub(crate) options: CopyOptions,
    /// Holds the copies to the speed limit; `None` without one.
    pub(crate) throttle: Option<Arc<Throttle>>,
    /// How many small files a folder copy copies at once, whatever the
    /// storage; `None` lets [`copy_workers`](super::parallel::copy_workers)
    /// decide from the storage.
    pub(crate) workers: Option<usize>,
}

impl Copying {
    /// Copies with `options`.
    pub(crate) fn new(options: CopyOptions) -> Self {
        Self {
            options,
            throttle: options
                .bytes_per_second()
                .map(|rate| Arc::new(Throttle::new(rate))),
            workers: None,
        }
    }

    /// The throttle, when there is a speed limit.
    pub(crate) fn throttle(&self) -> Option<&Throttle> {
        self.throttle.as_deref()
    }
}
