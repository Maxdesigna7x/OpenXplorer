// SPDX-License-Identifier: AGPL-3.0-only
//! Copying a folder's small files several at a time, on solid-state
//! storage and SMB shares.
//!
//! A folder of many small files copies at the speed of the round trips
//! per file (open, create, write, set times, close), not of the drive: an
//! SSD or memory serves several of those at once, so a few
//! files copied side by side finish sooner. A spinning disk does the
//! opposite: files read side by side make its head seek between them, so
//! there files are copied one after another, as before.
//!
//! - Local solid-state copies use a fixed pool. SMB copies to or from
//!   another share or solid-state storage adapt to the server's throughput.
//!   Other transports, unknown disks and spinning disks stay serial.
//! - Only the regular files of a folder that holds at least
//!   [`MIN_SMALL_FILES`] of [`SMALL_FILE`] or less are handed to the
//!   [`FilePool`], whose [`MAX_WORKERS`] at most copy their bytes. All else,
//!   the folders, links, larger files, the names the destination cannot
//!   store, the write guard, the questions about a failed entry and the
//!   progress reports, stays on the thread running the copy, in the
//!   folder's order (see `Copier::copy_children`).
//! - Workers copy as one file copy does: through the backend, or through
//!   the engine's streams with the run's check and its one shared speed
//!   limit. They wait while the user pauses, stop when the user cancels,
//!   and stop taking files once the copy that started them gave up.
//! - No crate is added: the pool is a few threads and two channels.

use std::any::Any;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::cancellation::Cancellation;
use super::error::TransferError;
use super::node::{Node, NodeInfo, NodeKind};
use super::options::Copying;
use super::stream_copy::copy_checked;

/// The most files copied at once on local solid-state storage.
pub(crate) const MAX_WORKERS: usize = 8;

/// The most files copied at once on an SMB share (adaptive probing cap).
const MAX_SMB_WORKERS: usize = 4;

/// The largest file copied beside others, in bytes. A larger one is
/// copied by itself, as its own bytes keep the drive busy.
pub(crate) const SMALL_FILE: u64 = 4 * 1024 * 1024;

/// The fewest small files a folder must hold to be copied in parallel:
/// below this, starting the workers costs more than it saves. Once a local
/// copy has started them, two are enough.
pub(crate) const MIN_SMALL_FILES: usize = 8;

/// Concurrency for one staged tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Workers {
    Fixed(usize),
    Smb,
}

impl Workers {
    pub(crate) fn maximum(self) -> usize {
        match self {
            Self::Fixed(count) => count,
            Self::Smb => MAX_SMB_WORKERS,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Storage {
    Solid,
    Smb,
}

/// Only known endpoints qualify. In particular a `GVfs` FUSE path alone
/// says nothing about which transport serves an item.
pub(crate) fn copy_workers(copying: &Copying, source: &dyn Node, destination_folder: &dyn Node) -> Workers {
    if let Some(workers) = copying.workers {
        return Workers::Fixed(workers.max(1));
    }
    let mut system = System::live();
    let mut storage = |node: &dyn Node| {
        let uri = node.uri();
        if uri.starts_with("smb://") {
            Some(Storage::Smb)
        } else if uri.starts_with("file://") {
            system.storage(&node.path()?)
        } else {
            None
        }
    };
    workers_between(storage(source), storage(destination_folder))
}

fn workers_between(from: Option<Storage>, to: Option<Storage>) -> Workers {
    match (from, to) {
        (Some(Storage::Solid), Some(Storage::Solid)) => Workers::Fixed(processors()),
        (Some(_), Some(_)) => Workers::Smb,
        _ => Workers::Fixed(1),
    }
}

/// Up to [`MAX_WORKERS`], as many as the computer runs at once.
fn processors() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(MAX_WORKERS)
}

/// Where the kernel says what storage a path is on: `/sys` and the mount
/// table, or a test's copies of them.
pub(crate) struct System {
    /// The sysfs root.
    sys: PathBuf,
    /// The text of `/proc/self/mountinfo`, read when first needed.
    mountinfo: Option<String>,
    mountinfo_path: PathBuf,
}

impl System {
    /// The running kernel's.
    fn live() -> Self {
        Self::at(PathBuf::from("/sys"), PathBuf::from("/proc/self/mountinfo"))
    }

    /// The sysfs at `sys` and the mount table at `mountinfo`.
    pub(crate) fn at(sys: PathBuf, mountinfo: PathBuf) -> Self {
        Self {
            sys,
            mountinfo: None,
            mountinfo_path: mountinfo,
        }
    }

    /// Only known non-rotating drives and kernel SMB mounts qualify.
    fn storage(&mut self, path: &Path) -> Option<Storage> {
        let device = fs::metadata(path).ok()?.dev();
        let (major, minor) = (rustix::fs::major(device), rustix::fs::minor(device));
        let mount = self.mount_of(path, device);
        if mount
            .as_ref()
            .is_some_and(|mount| matches!(mount.fs_type.as_str(), "cifs" | "smb3" | "smbfs" | "smb2"))
        {
            return Some(Storage::Smb);
        }
        if major != 0 {
            // A FUSE file system on a disk (ntfs-3g's `fuseblk`) reports the
            // disk's numbers, but serves files through a daemon.
            if mount.is_some_and(|mount| mount.fs_type.starts_with("fuse")) {
                return None;
            }
            return (!self.block_rotational(major, minor)?).then_some(Storage::Solid);
        }
        // Device 0 is the kernel's numbering for file systems without one
        // block device of their own: memory, the network, FUSE, and the
        // subvolumes of btrfs, which still name their device as the
        // mount's source.
        (!self.mount_rotational(&mount?)?).then_some(Storage::Solid)
    }

    /// Whether the file system `mount` is on rotating storage: never for
    /// memory; for a block device named as its source, what the device
    /// says; unknown for the rest (the network, FUSE, ZFS pools).
    fn mount_rotational(&self, mount: &Mount) -> Option<bool> {
        match mount.fs_type.as_str() {
            "tmpfs" | "ramfs" => Some(false),
            // FUSE serves files through a daemon, whatever it is mounted from.
            fs_type if fs_type.starts_with("fuse") => None,
            _ if mount.source.starts_with("/dev/") => {
                let device = fs::metadata(&mount.source).ok()?.rdev();
                let major = rustix::fs::major(device);
                if major == 0 {
                    return None;
                }
                self.block_rotational(major, rustix::fs::minor(device))
            }
            _ => None,
        }
    }

    /// What the block device `major:minor` says of itself; a partition
    /// has no queue, so its disk's is read.
    fn block_rotational(&self, major: u32, minor: u32) -> Option<bool> {
        let device = self.sys.join(format!("dev/block/{major}:{minor}"));
        [
            device.join("queue/rotational"),
            device.join("../queue/rotational"),
        ]
        .iter()
        .find_map(|queue| fs::read_to_string(queue).ok())
        .and_then(|text| match text.trim() {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        })
    }

    /// The mount `path`, on the device `device`, is on: the mount of that
    /// device, else the one with the longest mount point above the path.
    fn mount_of(&mut self, path: &Path, device: u64) -> Option<Mount> {
        if self.mountinfo.is_none() {
            self.mountinfo = Some(fs::read_to_string(&self.mountinfo_path).ok()?);
        }
        let mounts: Vec<Mount> = self
            .mountinfo
            .as_deref()?
            .lines()
            .filter_map(Mount::parse)
            .collect();
        let numbers = (rustix::fs::major(device), rustix::fs::minor(device));
        if let Some(mount) = mounts.iter().rev().find(|mount| mount.device == numbers) {
            return Some(mount.clone());
        }
        let path = fs::canonicalize(path).ok()?;
        mounts
            .into_iter()
            .filter(|mount| path.starts_with(&mount.point))
            .max_by_key(|mount| mount.point.as_os_str().len())
    }
}

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    /// The device number the mount's files report, as major and minor.
    device: (u32, u32),
    /// Where it is mounted.
    point: PathBuf,
    /// The file system type, such as `ext4` or `tmpfs`.
    fs_type: String,
    /// What is mounted, such as `/dev/nvme0n1p2` or `//server/share`.
    source: String,
}

impl Mount {
    /// Reads one line: `id parent major:minor root point options
    /// [optional...] - type source super-options`.
    fn parse(line: &str) -> Option<Self> {
        let (left, right) = line.split_once(" - ")?;
        let mut fields = left.split(' ');
        let numbers = fields.nth(2)?;
        let point = fields.nth(1)?;
        let (major, minor) = numbers.split_once(':')?;
        let mut right = right.split(' ');
        Some(Self {
            device: (major.parse().ok()?, minor.parse().ok()?),
            point: PathBuf::from(unescape(point)),
            fs_type: right.next()?.to_owned(),
            source: unescape(right.next()?),
        })
    }
}

/// Undoes the octal escapes (`\040` for a space) the mount table writes
/// for spaces, tabs, new lines and backslashes.
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escape = bytes.get(index + 1..index + 4).filter(|_| bytes[index] == b'\\');
        let value = escape
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        if let Some(value) = value {
            out.push(value);
            index += 4;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One small file for a worker to copy.
pub(crate) struct FileJob {
    /// Where the file is in its folder's listing, so failures are asked
    /// about in the folder's order.
    pub(crate) index: usize,
    /// The file.
    pub(crate) source: Box<dyn Node>,
    /// Its new name in staging, which the write guard allowed.
    pub(crate) target: Box<dyn Node>,
}

/// A file a worker has copied, or failed to.
pub(crate) struct Finished {
    pub(crate) job: FileJob,
    pub(crate) result: Result<Handled, TransferError>,
}

/// What a worker did with a file it took.
pub(crate) enum Handled {
    /// Facts read by the worker just before copying (XFER-017).
    Copied(NodeInfo),
    /// It was no longer a small regular file when the worker started, so
    /// nothing was made of it: the copy copies it by itself, as what it
    /// is now.
    Serial,
}

/// Limit outstanding SMB requests, including queued work. Compare the
/// time for equal batches of small files at two levels. A serialized
/// server gains nothing from a deeper queue. After backing off, allow
/// four batches to settle before probing again.
struct SmbWindow {
    limit: usize,
    start: Instant,
    completed: usize,
    previous: Option<Duration>,
    probing: bool,
    cooldown: usize,
}

impl SmbWindow {
    fn new() -> Self {
        Self {
            limit: 2,
            start: Instant::now(),
            completed: 0,
            previous: None,
            probing: false,
            cooldown: 0,
        }
    }

    fn observe(&mut self, success: bool, now: Instant) {
        self.completed += 1;
        if success && self.completed < MIN_SMALL_FILES {
            return;
        }
        let elapsed = now.duration_since(self.start);
        self.start = now;
        self.completed = 0;
        let slower = self.previous.is_some_and(|last| {
            if self.probing {
                elapsed >= last.mul_f32(0.9)
            } else {
                elapsed > last.mul_f32(1.5)
            }
        });
        self.probing = false;
        if !success || slower {
            self.limit = (self.limit / 2).max(1);
            self.cooldown = 4;
            self.previous = None;
        } else {
            self.previous = Some(elapsed);
            if self.cooldown > 0 {
                self.cooldown -= 1;
            } else if self.limit < MAX_SMB_WORKERS {
                self.limit *= 2;
                self.probing = true;
            }
        }
    }
}

/// The workers of one copy, started when its first run of small files
/// needs them, and the files handed to them. One pool serves every folder
/// of the copy: starting threads for each took longer than copying a few
/// small files.
pub(crate) struct FilePool {
    jobs: Option<mpsc::Sender<FileJob>>,
    finished: mpsc::Receiver<Finished>,
    shared: Arc<Shared>,
    threads: Vec<thread::JoinHandle<()>>,
    /// The workers the current run of files gets.
    workers: usize,
    /// Files handed out whose result has not been taken.
    in_flight: usize,
    queue_limit: usize,
    smb: Option<SmbWindow>,
}

/// What the workers of a pool share.
struct Shared {
    queue: Mutex<mpsc::Receiver<FileJob>>,
    done: mpsc::Sender<Finished>,
    /// Set when the copy gives up on what it handed out: files not yet
    /// started are handed back.
    abandoned: AtomicBool,
    /// The panic of a worker, passed on once the pool closes.
    panic: Mutex<Option<Box<dyn Any + Send>>>,
    cancel: Cancellation,
    copying: Copying,
}

impl FilePool {
    /// A pool copying files as `copying` says, until `cancel` stops them.
    pub(crate) fn new(cancel: &Cancellation, copying: &Copying) -> Self {
        let (jobs, queue) = mpsc::channel::<FileJob>();
        let (done, finished) = mpsc::channel::<Finished>();
        Self {
            jobs: Some(jobs),
            finished,
            shared: Arc::new(Shared {
                queue: Mutex::new(queue),
                done,
                abandoned: AtomicBool::new(false),
                panic: Mutex::new(None),
                cancel: cancel.clone(),
                copying: copying.clone(),
            }),
            threads: Vec::new(),
            workers: 1,
            in_flight: 0,
            queue_limit: 2,
            smb: None,
        }
    }

    /// Starts a run of `files` small files of one folder, copied as many
    /// at once as `workers` says.
    pub(crate) fn start_run(&mut self, workers: Workers, files: usize) {
        self.workers = workers.maximum().min(files).max(1);
        self.queue_limit = self.workers * 2;
        self.smb = (workers == Workers::Smb).then(SmbWindow::new);
    }

    /// Whether workers were started, so that handing them a file costs
    /// little.
    pub(crate) fn has_started(&self) -> bool {
        !self.threads.is_empty()
    }

    /// Hands `job` to the next free worker.
    pub(crate) fn submit(&mut self, job: FileJob) {
        if self.threads.len() < self.workers {
            let shared = Arc::clone(&self.shared);
            self.threads.push(thread::spawn(move || shared.work()));
        }
        if let Some(jobs) = &self.jobs {
            if jobs.send(job).is_ok() {
                self.in_flight += 1;
            }
        }
    }

    /// Recheck after each completion, including after a reduction.
    pub(crate) fn has_room(&self) -> bool {
        self.in_flight < self.smb.as_ref().map_or(self.queue_limit, |window| window.limit)
    }

    fn received(&mut self, finished: &Finished) {
        self.in_flight -= 1;
        if let Some(window) = &mut self.smb {
            window.observe(finished.result.is_ok(), Instant::now());
        }
    }

    /// A finished file, without waiting for one.
    pub(crate) fn try_finished(&mut self) -> Option<Finished> {
        let finished = self.finished.try_recv().ok()?;
        self.received(&finished);
        Some(finished)
    }

    /// The next file to finish, waiting for it; `None` once every file
    /// handed out was taken. Every file handed out is given back, by a
    /// worker that panicked too.
    pub(crate) fn wait_finished(&mut self) -> Option<Finished> {
        if self.in_flight == 0 {
            return None;
        }
        let finished = self.finished.recv().ok()?;
        self.received(&finished);
        Some(finished)
    }

    /// Ends a run of files, whatever became of it: once this returns, no
    /// worker writes into staging, so the caller may remove what is there.
    pub(crate) fn end_run(&mut self) {
        if self.in_flight == 0 {
            return;
        }
        self.shared.abandoned.store(true, Ordering::Release);
        while self.wait_finished().is_some() {}
        self.shared.abandoned.store(false, Ordering::Release);
    }
}

impl Drop for FilePool {
    /// Waits for the workers to end, and passes a worker's panic on.
    fn drop(&mut self) {
        self.shared.abandoned.store(true, Ordering::Release);
        self.jobs = None;
        for worker in self.threads.drain(..) {
            let _ = worker.join();
        }
        let panic = self
            .shared
            .panic
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(panic) = panic.filter(|_| !thread::panicking()) {
            panic::resume_unwind(panic);
        }
    }
}

impl Shared {
    /// Copies the files of the queue until the pool closes, sending each
    /// result to the copy.
    fn work(&self) {
        loop {
            // One worker waits on the queue at a time; the others wait for it.
            let job = self.queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
            let Ok(job) = job else {
                return;
            };
            let result = if self.abandoned.load(Ordering::Acquire) {
                Err(TransferError::Cancelled)
            } else {
                let copy = AssertUnwindSafe(|| copy_small_file(&job, &self.cancel, &self.copying));
                panic::catch_unwind(copy).unwrap_or_else(|panic| {
                    // The copy waiting for this file hears of it, so it
                    // never waits forever.
                    let mut first = self.panic.lock().unwrap_or_else(PoisonError::into_inner);
                    first.get_or_insert(panic);
                    Err(stopped_unexpectedly())
                })
            };
            if self.done.send(Finished { job, result }).is_err() {
                return;
            }
        }
    }
}

/// Copies one small file as one file copy does, without progress reports
/// of its own: the copy reports it once it is done. Waits while the user
/// pauses.
///
/// The file is read again first, as a copy made one at a time reads it
/// right before copying it: it may have been listed or handed out long
/// before, and changed since. What it is now is what the copy is checked
/// against (a change while it is copied then fails the check, as it does
/// one at a time) and what a move records of it (XFER-013).
fn copy_small_file(
    job: &FileJob,
    cancel: &Cancellation,
    copying: &Copying,
) -> Result<Handled, TransferError> {
    cancel.wait_while_paused();
    cancel.check()?;
    if !copying.options.streams() {
        let copied = job
            .source
            .inspect_and_copy(job.target.as_ref(), SMALL_FILE, cancel, &mut |_, _| {
                cancel.wait_while_paused();
            })?;
        if let Some(info) = copied {
            return Ok(Handled::Copied(info));
        }
    }
    // XFER-017: inspected without following a symbolic link.
    let info = job.source.info(Some(cancel))?;
    if info.kind != NodeKind::File || info.size > SMALL_FILE {
        return Ok(Handled::Serial);
    }
    let copied = if copying.options.streams() {
        copy_checked(
            job.source.as_ref(),
            &info,
            job.target.as_ref(),
            copying,
            cancel,
            &mut |_| {
                cancel.wait_while_paused();
            },
        )
    } else {
        job.source.copy_file(job.target.as_ref(), cancel, &mut |_, _| {
            cancel.wait_while_paused();
        })
    };
    copied.map(|()| Handled::Copied(info))
}

/// The error of a copy whose worker stopped unexpectedly (a panic).
fn stopped_unexpectedly() -> TransferError {
    TransferError::failed(crate::i18n::gettext(
        "The file operation stopped unexpectedly. Check the folder before trying again.",
    ))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, MetadataExt};

    use super::*;

    /// A sysfs and mount table of a test's own.
    struct FakeSystem {
        root: tempfile::TempDir,
    }

    impl FakeSystem {
        fn new() -> Self {
            let root = tempfile::tempdir().expect("a folder");
            fs::create_dir_all(root.path().join("sys/dev/block")).expect("sysfs");
            fs::write(root.path().join("mountinfo"), "").expect("mount table");
            Self { root }
        }

        fn sys(&self) -> PathBuf {
            self.root.path().join("sys")
        }

        /// The block device `major:minor`, a disk whose queue says
        /// `rotational`.
        fn disk(&self, major: u32, minor: u32, rotational: &str) {
            let queue = self.sys().join(format!("dev/block/{major}:{minor}/queue"));
            fs::create_dir_all(&queue).expect("queue");
            fs::write(queue.join("rotational"), rotational).expect("rotational");
        }

        /// The partition `major:minor` of the disk `disk`, linked as sysfs
        /// links a partition into its disk's folder.
        fn partition(&self, disk: &str, major: u32, minor: u32, rotational: &str) {
            let disk_folder = self.root.path().join("devices").join(disk);
            fs::create_dir_all(disk_folder.join("queue")).expect("queue");
            fs::write(disk_folder.join("queue/rotational"), rotational).expect("rotational");
            let partition = disk_folder.join(format!("{disk}p1"));
            fs::create_dir_all(&partition).expect("partition");
            symlink(&partition, self.sys().join(format!("dev/block/{major}:{minor}"))).expect("link");
        }

        fn mounts(&self, table: &str) {
            fs::write(self.root.path().join("mountinfo"), table).expect("mount table");
        }

        fn system(&self) -> System {
            System::at(self.sys(), self.root.path().join("mountinfo"))
        }
    }

    /// The major and minor numbers of `path`'s device.
    fn device_of(path: &Path) -> (u32, u32) {
        let device = fs::metadata(path).expect("stat").dev();
        (rustix::fs::major(device), rustix::fs::minor(device))
    }

    /// Makes `path`'s storage read as `rotational` ("0" or "1"), through
    /// its block device or, for a device without one, a mount table naming
    /// a block device as the source.
    fn storage_of(fake: &FakeSystem, path: &Path, rotational: &str) {
        let (major, minor) = device_of(path);
        if major != 0 {
            fake.disk(major, minor, rotational);
            return;
        }
        // Any block or character device's numbers do: `/dev/null` is on
        // every Linux system.
        let null = fs::metadata("/dev/null").expect("/dev/null").rdev();
        fake.disk(rustix::fs::major(null), rustix::fs::minor(null), rotational);
        fake.mounts(&format!(
            "40 1 0:{minor} / {} rw,relatime shared:1 - ext4 /dev/null rw\n",
            path.display()
        ));
    }

    #[test]
    fn a_disk_says_whether_it_rotates() {
        let fake = FakeSystem::new();
        fake.disk(8, 0, "1\n");
        fake.disk(259, 0, "0\n");
        let system = fake.system();
        assert_eq!(system.block_rotational(8, 0), Some(true));
        assert_eq!(system.block_rotational(259, 0), Some(false));
        assert_eq!(system.block_rotational(7, 3), None, "unknown");
    }

    #[test]
    fn a_partition_reads_its_disks_queue() {
        let fake = FakeSystem::new();
        fake.partition("nvme0n1", 259, 1, "0");
        fake.partition("sda", 8, 1, "1");
        let system = fake.system();
        assert_eq!(system.block_rotational(259, 1), Some(false));
        assert_eq!(system.block_rotational(8, 1), Some(true));
    }

    #[test]
    fn smb_needs_a_known_peer_and_recognises_kernel_mounts() {
        // Construct addresses only. No share is contacted.
        let source = crate::gio_node::GioNode::new("smb://server/share/photos");
        let destination = crate::gio_node::GioNode::new("smb://server/backup");
        let other = crate::gio_node::GioNode::new("sftp://server/backup");
        let copying = Copying::default();
        assert_eq!(copy_workers(&copying, &source, &destination), Workers::Smb);
        assert_eq!(copy_workers(&copying, &source, &other), Workers::Fixed(1));
        let smb = Some(Storage::Smb);
        let solid = Some(Storage::Solid);
        assert_eq!(workers_between(smb, solid), Workers::Smb);
        assert_eq!(workers_between(solid, smb), Workers::Smb);
        assert_eq!(workers_between(smb, smb), Workers::Smb);
        assert_eq!(workers_between(None, smb), Workers::Fixed(1));
        assert_eq!(workers_between(smb, None), Workers::Fixed(1));
        let fake = FakeSystem::new();
        for kind in ["cifs", "smb3"] {
            let (major, minor) = device_of(fake.root.path());
            fake.mounts(&format!(
                "40 1 {major}:{minor} / / rw - {kind} //server/share rw\n"
            ));
            assert!(fake.system().storage(fake.root.path()) == smb);
        }
    }

    #[test]
    fn smb_probes_then_backs_off_on_flat_throughput_stalls_and_errors() {
        let mut window = SmbWindow::new();
        let batch = |window: &mut SmbWindow, millis| {
            let end = window.start + Duration::from_millis(millis);
            for _ in 0..MIN_SMALL_FILES {
                window.observe(true, end);
            }
            window.limit
        };
        assert_eq!(window.limit, 2);
        assert_eq!(batch(&mut window, 80), 4);
        assert_eq!(batch(&mut window, 80), 2);
        for _ in 0..4 {
            assert_eq!(batch(&mut window, 80), 2);
        }
        assert_eq!(batch(&mut window, 80), 4);
        assert_eq!(batch(&mut window, 45), 4);
        assert_eq!(batch(&mut window, 120), 2);
        window.observe(false, window.start);
        assert_eq!(window.limit, 1);
        assert_eq!(batch(&mut window, 80), 1);
    }

    fn workers_for(system: &mut System, from: &Path, to: &Path) -> usize {
        workers_between(system.storage(from), system.storage(to)).maximum()
    }

    #[test]
    fn rotating_or_unknown_storage_copies_one_file_at_a_time() {
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path();

        let unknown = FakeSystem::new();
        assert_eq!(workers_for(&mut unknown.system(), path, path), 1);

        let spinning = FakeSystem::new();
        storage_of(&spinning, path, "1");
        assert!(spinning.system().storage(path).is_none());
        assert_eq!(workers_for(&mut spinning.system(), path, path), 1);

        let solid = FakeSystem::new();
        storage_of(&solid, path, "0");
        assert!(solid.system().storage(path) == Some(Storage::Solid));
        assert_eq!(workers_for(&mut solid.system(), path, path), processors());
        assert!((1..=MAX_WORKERS).contains(&processors()));
    }

    #[test]
    fn a_copy_onto_or_from_a_disk_that_rotates_is_one_file_at_a_time() {
        let solid_folder = tempfile::tempdir().expect("a folder");
        let solid = FakeSystem::new();
        storage_of(&solid, solid_folder.path(), "0");
        // A path that is not there has unknown storage, as a share's does.
        let gone = solid_folder.path().join("gone");
        assert_eq!(workers_for(&mut solid.system(), solid_folder.path(), &gone), 1);
        assert_eq!(workers_for(&mut solid.system(), &gone, solid_folder.path()), 1);
    }

    #[test]
    fn memory_is_solid_state_and_the_network_is_unknown() {
        let fake = FakeSystem::new();
        let system = fake.system();
        let mount = |fs_type: &str, source: &str| Mount {
            device: (0, 40),
            point: PathBuf::from("/mnt/place"),
            fs_type: fs_type.to_owned(),
            source: source.to_owned(),
        };
        assert_eq!(system.mount_rotational(&mount("tmpfs", "tmpfs")), Some(false));
        assert_eq!(system.mount_rotational(&mount("ramfs", "none")), Some(false));
        assert_eq!(system.mount_rotational(&mount("cifs", "//server/share")), None);
        assert_eq!(system.mount_rotational(&mount("nfs4", "server:/export")), None);
        assert_eq!(
            system.mount_rotational(&mount("fuse.gvfsd-fuse", "gvfsd-fuse")),
            None
        );
        assert_eq!(system.mount_rotational(&mount("zfs", "pool/home")), None);
        assert_eq!(
            system.mount_rotational(&mount("btrfs", "/dev/not-a-device")),
            None
        );
        // ntfs-3g on a disk: FUSE, whatever the disk says.
        let null = fs::metadata("/dev/null").expect("/dev/null").rdev();
        fake.disk(rustix::fs::major(null), rustix::fs::minor(null), "0");
        assert_eq!(system.mount_rotational(&mount("fuseblk", "/dev/null")), None);
        assert_eq!(system.mount_rotational(&mount("ext4", "/dev/null")), Some(false));
    }

    #[test]
    fn mount_table_lines_are_read_with_their_escapes() {
        let line = "36 35 0:42 /home /mnt/my\\040disk rw,noatime master:1 - btrfs /dev/nvme0n1p2 rw,ssd";
        assert_eq!(
            Mount::parse(line),
            Some(Mount {
                device: (0, 42),
                point: PathBuf::from("/mnt/my disk"),
                fs_type: "btrfs".to_owned(),
                source: "/dev/nvme0n1p2".to_owned(),
            })
        );
        assert_eq!(Mount::parse("not a mount line"), None);
        assert_eq!(unescape("a\\134b\\011c\\x"), "a\\b\tc\\x");
    }

    #[test]
    fn a_path_is_on_the_mount_of_its_device_else_the_closest_above_it() {
        let folder = tempfile::tempdir().expect("a folder");
        let path = fs::canonicalize(folder.path()).expect("canonical");
        let (major, minor) = device_of(&path);
        let fake = FakeSystem::new();
        fake.mounts(&format!(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
             2 1 {major}:{minor} / {} rw - tmpfs tmpfs rw\n",
            path.parent().expect("a parent").display()
        ));
        let mut system = fake.system();
        let device = fs::metadata(&path).expect("stat").dev();
        let found = system.mount_of(&path, device).expect("a mount");
        assert_eq!(found.fs_type, "tmpfs");

        let other = FakeSystem::new();
        other.mounts(&format!(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
             2 1 8:2 / {} rw - xfs /dev/sda2 rw\n",
            path.parent().expect("a parent").display()
        ));
        let found = other.system().mount_of(&path, u64::MAX).expect("a mount");
        assert_eq!(found.fs_type, "xfs");
    }
}
