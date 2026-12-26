// SPDX-License-Identifier: AGPL-3.0-only
//! Compressing the parts of a new archive on several processors.
//!
//! The formats allow it: a deflate stream, an LZMA2 stream, a `.bz2` and
//! an `.xz` may each be made of parts compressed without looking at the
//! others, as `pigz`, 7-Zip, `pbzip2` and `xz -T` write them, and every
//! reader reads them. One thread reads the files and writes the archive,
//! in order; the workers of an [`OrderedPool`] compress what it hands out.
//! Each looks at the cancellation every few blocks, and counts the bytes
//! it took in, which is how far the job is.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use flate2::{Compress, Compression, FlushCompress, Status};
use lzma_rust2::{LzmaOptions, XzOptions, XzWriter};

use crate::archive::pool::OrderedPool;
fn available_memory() -> u64 {
    let read = || {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let line = text.lines().find_map(|line| line.strip_prefix("MemAvailable:"))?;
        line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
    };
    read().unwrap_or(0).saturating_mul(1024)
}

use crate::archive::ArchiveError;
use crate::transfer::Cancellation;

/// The uncompressed bytes of a part of a deflate stream. Each forgets the
/// 32 KiB before it, which costs well under a hundredth of its size.
pub(super) const DEFLATE_PART: usize = 1024 * 1024;
/// How much a worker compresses between two looks at the cancellation.
const STEP: usize = 64 * 1024;
/// How often a caller waiting for a part hears of it, to report how far
/// the workers are.
const TICK: Duration = Duration::from_millis(20);

/// What a compression's workers share: when to stop, and how many bytes
/// they have taken in.
#[derive(Clone)]
pub(in crate::archive) struct Packing {
    cancel: Cancellation,
    taken: Arc<AtomicU64>,
}

impl Packing {
    pub(in crate::archive) fn new(cancel: &Cancellation) -> Self {
        Self {
            cancel: cancel.clone(),
            taken: Arc::default(),
        }
    }

    /// The uncompressed bytes the workers have taken in.
    #[cfg(test)]
    pub(in crate::archive) fn taken(&self) -> u64 {
        self.taken.load(Ordering::Relaxed)
    }

    /// Passes `data` to `take` step by step, until the user cancels.
    fn feed(&self, data: &[u8], mut take: impl FnMut(&[u8]) -> io::Result<()>) -> Result<(), ArchiveError> {
        for step in data.chunks(STEP) {
            self.cancel.check()?;
            take(step)?;
            self.taken.fetch_add(step.len() as u64, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// A compressed part.
pub(super) struct Part {
    pub(super) bytes: Vec<u8>,
    /// The CRC-32 of its uncompressed bytes, with their number, where the
    /// format wants it.
    pub(super) checksum: crc32fast::Hasher,
    /// How many uncompressed bytes it holds.
    pub(super) size: u64,
}

/// The parts being compressed, in order.
pub(super) struct Parts {
    pool: OrderedPool<Result<Part, ArchiveError>>,
    packing: Packing,
}

impl Parts {
    /// Parts compressed by at most `workers` workers.
    pub(super) fn new(packing: Packing, workers: usize) -> Self {
        Self {
            pool: OrderedPool::new(workers),
            packing,
        }
    }

    /// Hands out `data`, compressed by `compress`.
    pub(super) fn submit(
        &mut self,
        data: Vec<u8>,
        compress: impl FnOnce(&Packing, &[u8]) -> Result<Vec<u8>, ArchiveError> + Send + 'static,
    ) {
        let packing = self.packing.clone();
        self.pool.submit(move || {
            let mut checksum = crc32fast::Hasher::new();
            checksum.update(&data);
            Ok(Part {
                bytes: compress(&packing, &data)?,
                checksum,
                size: data.len() as u64,
            })
        });
    }

    /// Whether enough is handed out for now.
    pub(super) fn is_full(&self) -> bool {
        self.pool.is_full()
    }

    /// The oldest part, waiting for it; `waiting` is called now and then
    /// meanwhile. `None` once every part was taken.
    ///
    /// # Errors
    ///
    /// Why it could not be compressed.
    pub(super) fn next(&mut self, waiting: &mut dyn FnMut()) -> Option<Result<Part, ArchiveError>> {
        let part = self.pool.next_ticking(TICK, waiting)?;
        waiting();
        Some(part.and_then(|part| part))
    }
}

/// Reads up to `size` bytes of `content`, fewer only at its end, calling
/// `reading` after each block.
///
/// # Errors
///
/// The error of reading, or [`ArchiveError::Cancelled`].
pub(super) fn read_part(
    content: &mut dyn Read,
    size: usize,
    cancel: &Cancellation,
    reading: &mut dyn FnMut(u64),
) -> Result<Vec<u8>, ArchiveError> {
    let mut data = Vec::new();
    while data.len() < size {
        cancel.check()?;
        let wanted = (size - data.len()).min(STEP);
        let before = data.len();
        (&mut *content).take(wanted as u64).read_to_end(&mut data)?;
        if data.len() == before {
            break;
        }
        reading((data.len() - before) as u64);
    }
    Ok(data)
}

/// `data` as a part of a raw deflate stream: ended when it is the `last`,
/// otherwise on a byte boundary where the next part goes on.
///
/// # Errors
///
/// [`ArchiveError::Cancelled`].
pub(super) fn deflate(
    packing: &Packing,
    data: &[u8],
    level: Compression,
    last: bool,
) -> Result<Vec<u8>, ArchiveError> {
    let mut encoder = Compress::new(level, false);
    // Room for data that does not compress; more is made below if needed.
    let mut bytes = Vec::with_capacity(data.len() + data.len() / 1000 + 64);
    let mut run = |mut input: &[u8], flush: FlushCompress| -> io::Result<()> {
        loop {
            if bytes.capacity() - bytes.len() < 64 {
                bytes.reserve(STEP);
            }
            let (read, room) = (encoder.total_in(), bytes.capacity() - bytes.len());
            let status = encoder
                .compress_vec(input, &mut bytes, flush)
                .map_err(io::Error::other)?;
            let read = usize::try_from(encoder.total_in() - read).map_err(io::Error::other)?;
            input = &input[read..];
            // With room left, everything asked for was written.
            let has_room = bytes.len() < bytes.capacity() && room > 0;
            let done = match flush {
                FlushCompress::Finish => status == Status::StreamEnd,
                _ => input.is_empty() && has_room,
            };
            if done {
                return Ok(());
            }
        }
    };
    packing.feed(data, |step| run(step, FlushCompress::None))?;
    let end = if last {
        FlushCompress::Finish
    } else {
        FlushCompress::Sync
    };
    run(&[], end)?;
    Ok(bytes)
}

/// `data` as a whole `.bz2` stream.
///
/// # Errors
///
/// [`ArchiveError::Cancelled`].
pub(super) fn bzip2(
    packing: &Packing,
    data: &[u8],
    level: bzip2::Compression,
) -> Result<Vec<u8>, ArchiveError> {
    let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), level);
    packing.feed(data, |step| encoder.write_all(step))?;
    Ok(encoder.finish()?)
}

/// `data` as a whole `.xz` stream at `preset`.
///
/// # Errors
///
/// [`ArchiveError::Cancelled`], or the encoder's error.
pub(super) fn xz(packing: &Packing, data: &[u8], preset: u32) -> Result<Vec<u8>, ArchiveError> {
    let mut options = XzOptions::with_preset(preset);
    options.lzma_options = lzma_options(preset, data.len() as u64);
    let mut encoder = XzWriter::new(Vec::new(), options)?;
    packing.feed(data, |step| encoder.write_all(step))?;
    Ok(encoder.finish()?)
}

/// The smallest window LZMA data declares here.
const SMALLEST_WINDOW: u32 = 64 * 1024;

/// The LZMA options of `preset` for `size` bytes: no window is larger than
/// they are, as 7-Zip sizes it. They pack the same, while setting aside
/// and clearing the preset's whole window took longer than packing a small
/// file.
pub(super) fn lzma_options(preset: u32, size: u64) -> LzmaOptions {
    let mut options = LzmaOptions::with_preset(preset);
    let fitting = u32::try_from(size).unwrap_or(u32::MAX).max(SMALLEST_WINDOW);
    options.dict_size = options.dict_size.min(fitting);
    options
}

/// The uncompressed bytes of a part of LZMA data at `preset`: twice its
/// window, so little is lost by starting afresh, and at least 1 MiB.
pub(super) fn lzma_part(preset: u32) -> usize {
    let window = usize::try_from(LzmaOptions::with_preset(preset).dict_size).unwrap_or(0);
    window.saturating_mul(2).max(1024 * 1024)
}

/// How many workers may compress LZMA at `preset` in an eighth of the
/// memory that is free: the encoder takes about eleven times its window.
pub(super) fn lzma_workers(preset: u32) -> usize {
    let part = lzma_part(preset) as u64;
    let window = u64::from(LzmaOptions::with_preset(preset).dict_size);
    let each = window
        .saturating_mul(12)
        .saturating_add(part.saturating_mul(3))
        .max(1);
    usize::try_from(available_memory() / 8 / each).unwrap_or(1).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text that compresses, and bytes that do not.
    fn data(size: usize) -> Vec<u8> {
        let mut state = 7_u32;
        (0..size)
            .map(|index| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let noise = state.to_le_bytes()[2];
                if index / 5000 % 2 == 0 {
                    b'a' + noise % 4
                } else {
                    noise
                }
            })
            .collect()
    }

    #[test]
    fn deflated_parts_of_any_size_make_one_stream() {
        let packing = Packing::new(&Cancellation::new());
        for level in [1, 6, 9] {
            for size in [0, 1, 63, 64 * 1024, 200_001] {
                let part = data(size);
                let mut stream = deflate(&packing, &part, Compression::new(level), false).unwrap();
                stream.extend(deflate(&packing, &part, Compression::new(level), false).unwrap());
                stream.extend(deflate(&packing, &[], Compression::new(level), true).unwrap());
                let mut unpacked = Vec::new();
                flate2::read::DeflateDecoder::new(stream.as_slice())
                    .read_to_end(&mut unpacked)
                    .unwrap();
                assert!(unpacked == [part.clone(), part].concat(), "{level} {size}");
            }
        }
    }

    #[test]
    fn a_cancelled_part_stops() {
        let cancel = Cancellation::new();
        let packing = Packing::new(&cancel);
        cancel.cancel();
        let part = data(100_000);
        assert_eq!(xz(&packing, &part, 6), Err(ArchiveError::Cancelled));
        assert_eq!(packing.taken(), 0);
    }
}
