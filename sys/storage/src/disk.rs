// SPDX-License-Identifier: BSD-2-Clause
//! Disks: what drivers publish, and the GPT partitions found on them.
//!
//! A driver publishes a [`DiskInfo`] and its [`DiskQueues`]. Requests to
//! the disk are checked against its size and sector alignment, then
//! started on the hardware queue for the submitting CPU; whatever does
//! not fit waits on that queue's deferred list, in order, until the
//! driver reports room ([`Disk::resume`]). Withdrawing the disk revokes
//! its gate (waiting for calls inside the driver), fails what is still
//! deferred with [`BioError::Gone`], and removes the disk and its
//! partitions.
//!
//! On publication the disk is tasted for a GPT (GEOM's PART class:
//! [`geom::table`]); each partition becomes a disk of its own
//! (`vtbd0p1`), forwarding to its parent at its offset. As GEOM does, a
//! disk's partitions go when it is first opened for writing ([`spoil`]),
//! and it is tasted again when the last writer closes it ([`retaste`]):
//! what was written there is the table now. A control request (`gpart`)
//! changes the table in memory ([`set_table`]); the partitions then
//! follow it: new ones are published, deleted ones withdrawn, and
//! modified ones changed in place (a resize grows a partition that is in
//! use).
//!
//! Behavior reference: sys/geom/geom_disk.c, sys/geom/part/g_part.c
//! (`g_part_taste`, `g_part_new_provider`), sys/geom/part/g_part_gpt.c
//! (`g_part_gpt_read`), sys/geom/geom_subr.c (`g_access`'s spoiling and
//! retasting, `g_resize_provider`).

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use abi::errno::Errno;
use bus::Gate;
use sched::lock::{LockClass, Mutex};
use sched::{Sleepable, WaitQueue};
use sync::{PreemptLock, SpinLock};

use vm::object::IoBuf;

use crate::bio::{Bio, BioError, BioOp, Waiter};
use crate::devstat::{self, Stat};

/// What a disk driver implements: hardware queues that take batches.
pub trait DiskQueues: Send + Sync {
    /// Hardware queues; a CPU submits on queue `cpu % queues`.
    fn queues(&self) -> usize;

    /// Starts as many of `bios` as fit on hardware queue `q`, in order,
    /// removing them from the vector. The rest stay, and the class
    /// submits them again when the driver calls [`Disk::resume`].
    fn submit(&self, s: &Sleepable, q: usize, bios: &mut Vec<Bio>);

    /// A request GEOM's DISK class leaves to the driver (`d_ioctl`):
    /// `None` if it has no such request (`ENOTTY`).
    fn ioctl(&self, s: &Sleepable, req: u32, arg: &mut [u8]) -> Option<Result<(), Errno>> {
        let _ = (s, req, arg);
        None
    }

    /// A way to write the disk in a panic (docs/DUMP.md §5), made now, in a thread that may
    /// sleep: `None` if the driver has none (`ENODEV` for `dumpon`).
    fn dump_target(&self, s: &Sleepable) -> Option<Box<dyn crate::dump::DumpTarget>> {
        let _ = s;
        None
    }
}

/// A disk as its driver describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskInfo {
    /// FreeBSD's disk name: `vtbd`, `nda`, `ada`.
    pub name: &'static str,
    /// Its unit number.
    pub unit: u32,
    /// Logical sector size in bytes.
    pub sector_size: u32,
    /// Size in sectors.
    pub sectors: u64,
    /// The largest transfer one request may make, in bytes.
    pub max_transfer: usize,
    /// Writes are refused.
    pub read_only: bool,
}

/// Above the binding serializer, below drivers' own queue locks.
static DEFERRED: LockClass = LockClass::new("disk deferred", 450);

enum Target {
    Device {
        /// The driver's queues, dropped at withdrawal (once the gate has
        /// drained) so a disk that outlives its driver holds none of the
        /// driver's grants.
        queues: PreemptLock<Option<Arc<dyn DiskQueues>>>,
        gate: alloc::boxed::Box<Gate>,
        deferred: Vec<Mutex<Vec<Bio>>>,
    },
    Partition {
        parent: Arc<Disk>,
        /// Byte offset on the parent.
        first: u64,
        /// Its entry and names, which a control request may change (boxed:
        /// the entry is large).
        state: Box<SpinLock<PartitionState>>,
        /// When it was made, with the others made then (a serial, ordered
        /// with disks'): GEOM's tastes of the new providers follow.
        batch: u64,
    },
}

/// What may change of a published partition.
#[derive(Clone, Debug)]
struct PartitionState {
    entry: PartitionEntry,
    /// Its LABEL class names (`gpt/…`, `gptid/…`), as last tasted.
    labels: Vec<String>,
    /// When they were tasted (a serial).
    labeled: u64,
}

/// What a partition's GPT entry says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionEntry {
    /// Its index in the table (`p1` is index 0).
    pub index: u32,
    /// Its type.
    pub type_guid: gpt::Guid,
    /// Its own GUID.
    pub unique_guid: gpt::Guid,
    /// Its first sector on the parent.
    pub first_lba: u64,
    /// Its last sector on the parent.
    pub last_lba: u64,
    /// Its attribute bits (`bootme`, ...).
    pub attributes: u64,
    /// The PART class's entry: its scheme and raw fields.
    pub raw: geom::table::Entry,
    /// Its name as stored: UTF-16 code units, NUL-padded.
    pub name: [u16; gpt::NAME_UNITS],
    /// Its name.
    pub label: String,
}

impl PartitionEntry {
    /// The entry of table entry `e`.
    #[must_use]
    pub fn of(e: &geom::table::Entry) -> Self {
        Self {
            index: e.index - 1,
            type_guid: e.ent.type_guid,
            unique_guid: e.ent.uuid,
            first_lba: e.start,
            last_lba: e.end,
            attributes: e.ent.attr,
            raw: e.clone(),
            name: e.ent.name,
            label: geom::label::utf16_name(&e.ent.name),
        }
    }

    /// The type's `gpart` name (`efi`, `freebsd-ufs`, …), or `!` and its
    /// GUID.
    #[must_use]
    pub fn type_name(&self) -> String {
        self.raw.type_name()
    }

    /// The raw type (`rawtype`): GPT's GUID in lower case, MBR's or
    /// BSD's number.
    #[must_use]
    pub fn raw_type(&self) -> String {
        self.raw.raw_type()
    }

    /// Its own GUID, in lower case (`rawuuid`).
    #[must_use]
    pub fn raw_uuid(&self) -> String {
        format!("{}", self.unique_guid).to_ascii_lowercase()
    }

    /// The LABEL class's names for it, in the order it makes them: `gpt/`
    /// and its name (mangled to a file name, `data%20disk`) when it has a
    /// usable one, and `gptid/` and its GUID.
    #[must_use]
    pub fn label_names(&self) -> Vec<String> {
        // `g_label_gpt` tastes GPT's partitions only.
        if self.raw.scheme != geom::table::Scheme::Gpt {
            return Vec::new();
        }
        geom::label::gpt(&self.name)
            .into_iter()
            .chain(geom::label::gptid(&self.raw_uuid()))
            .collect()
    }

    /// Its other names under `/dev`, as FreeBSD's `glabel` gives them:
    /// `gptid/<guid>` (lower case), and `gpt/<label>` when it has a label
    /// that makes a file name.
    #[must_use]
    pub fn aliases(&self) -> Vec<String> {
        let mut out = self.label_names();
        out.reverse();
        out
    }
}

/// A disk's partition table, as GEOM's PART class holds it.
#[derive(Clone, Debug)]
pub struct Table {
    /// The class's table: entries, their marks, and the scheme's on-disk
    /// form.
    pub part: geom::table::Table,
    /// When its geom was made (a serial, ordered with disks').
    pub born: u64,
    /// Found by the taste when the disk was published, not later (the
    /// disk was written, or `gpart create` made it).
    pub at_publication: bool,
}

/// `kern.geom.part.check_integrity`: a table that does not fit its disk,
/// or with overlapping entries, is refused (else kept, `CORRUPT`).
pub static CHECK_INTEGRITY: AtomicBool = AtomicBool::new(true);

fn check_integrity() -> bool {
    // A setting; nothing is ordered after it.
    CHECK_INTEGRITY.load(Ordering::Relaxed)
}

/// How fast a disk spins (`d_rotation_rate`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rotation {
    /// The disk does not say.
    #[default]
    Unknown,
    /// It does not spin.
    NonRotating,
    /// This many revolutions per minute.
    Rpm(u16),
}

/// What a driver knows of its disk beyond its size: what GEOM's DISK
/// class shows (`d_descr`, `d_ident`, ...).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Description {
    /// The model (`descr`).
    pub descr: String,
    /// The serial number (`ident`).
    pub ident: String,
    /// A world-wide name, if it has one (`lunid`).
    pub lunid: Option<String>,
    /// How fast it spins.
    pub rotation: Rotation,
    /// Firmware geometry: heads (0 for none).
    pub fwheads: u32,
    /// Firmware geometry: sectors per track (0 for none).
    pub fwsectors: u32,
    /// The physical sector, when larger than the logical one.
    pub stripesize: u64,
    /// Where the first physical sector starts.
    pub stripeoffset: u64,
}

/// A published disk or partition.
pub struct Disk {
    name: String,
    /// Which disk this is, of all published since boot.
    serial: u64,
    sector_size: u32,
    /// Its size in sectors, which a partition's resize changes.
    sectors: AtomicU64,
    max_transfer: usize,
    read_only: bool,
    /// A disk's partition table, while its partitions are published.
    table: SpinLock<Option<Arc<Table>>>,
    description: SpinLock<Description>,
    /// Its GEOM provider's statistics (`gstat`).
    provider_stat: Option<Arc<Stat>>,
    /// A disk's entry in the device list (`iostat`): `geom_disk`'s
    /// `d_devstat`, or its driver's.
    device_stat: Option<Arc<Stat>>,
    target: Target,
    /// A file system has it mounted: see [`MountClaim`].
    mounted: core::sync::atomic::AtomicBool,
}

/// A disk held for one mounted file system, until it is dropped. Two
/// mounts of one disk would each cache and rewrite the same blocks and
/// undo each other's changes, so a second claim is refused, for reading
/// too, as `ffs_mountfs`, `mountmsdosfs` and `iso_mountfs` claim the
/// device's `si_mountpt` and fail with `EBUSY`
/// (sys/fs/msdosfs/msdosfs_vfsops.c).
#[derive(Debug)]
pub struct MountClaim(Arc<Disk>);

impl Drop for MountClaim {
    fn drop(&mut self) {
        self.0
            .mounted
            .store(false, core::sync::atomic::Ordering::Release);
    }
}

/// The serial number of the next disk or partition made.
static SERIAL: AtomicU64 = AtomicU64::new(1);

fn next_serial() -> u64 {
    // Only uniqueness matters.
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

impl core::fmt::Debug for Disk {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Disk")
            .field("name", &self.name)
            .field("sectors", &self.sectors())
            .finish_non_exhaustive()
    }
}

/// The published disks and partitions.
static DISKS: SpinLock<Vec<Arc<Disk>>> = SpinLock::new(Vec::new());

/// Units handed out by [`alloc_unit`]: (name, unit).
static UNITS: SpinLock<Vec<(&'static str, u32)>> = SpinLock::new(Vec::new());

/// The lowest free unit for disks named `name` (`nda`, `ada`), for disks
/// whose unit is not their driver's (as CAM numbers its peripherals).
/// Freed when the disk is withdrawn.
#[must_use]
pub fn alloc_unit(name: &'static str) -> u32 {
    let mut units = UNITS.lock();
    let unit = (0..)
        .find(|u| !units.iter().any(|&(n, v)| n == name && v == *u))
        .unwrap_or(0);
    units.push((name, unit));
    unit
}

/// The lowest free CAM bus number (`scbusN`): CAM numbers each bus as it
/// registers (an AHCI channel, a USB disk), lowest free first. Held until
/// [`free_bus`].
#[must_use]
pub fn alloc_bus() -> u32 {
    alloc_unit("scbus")
}

/// Frees a bus number from [`alloc_bus`].
pub fn free_bus(bus: u32) {
    UNITS.lock().retain(|&(n, u)| !(n == "scbus" && u == bus));
}

/// Takes unit `unit` for disks named `name`, if it is free (a unit the
/// user chose, as `mdconfig -u` does). Freed when the disk is withdrawn.
#[must_use]
pub fn reserve_unit(name: &'static str, unit: u32) -> bool {
    let mut units = UNITS.lock();
    if units.iter().any(|&(n, v)| n == name && v == unit) {
        return false;
    }
    units.push((name, unit));
    true
}

impl Disk {
    /// Claims the disk for a mount, or nothing if it has one.
    #[must_use]
    pub fn claim_for_mount(self: &Arc<Self>) -> Option<MountClaim> {
        use core::sync::atomic::Ordering;
        // Not over bytes a kernel dump may write (docs/DUMP.md §7).
        if crate::dump::overlaps(self) {
            return None;
        }
        self.mounted
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .ok()
            .map(|_| MountClaim(Arc::clone(self)))
    }

    /// Its name (`vtbd0`, `vtbd0p1`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Logical sector size in bytes.
    #[must_use]
    pub fn sector_size(&self) -> u32 {
        self.sector_size
    }

    /// Size in sectors.
    #[must_use]
    pub fn sectors(&self) -> u64 {
        // Only its value matters; a resize orders nothing else.
        self.sectors.load(Ordering::Relaxed)
    }

    /// Whether it (or the disk it is a partition of) was withdrawn: its
    /// I/O fails with [`BioError::Gone`].
    #[must_use]
    pub fn is_gone(&self) -> bool {
        match &self.target {
            Target::Device { queues, .. } => queues.lock().is_none(),
            Target::Partition { parent, .. } => parent.is_gone(),
        }
    }

    /// Size in bytes.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.sectors() * u64::from(self.sector_size)
    }

    /// The largest transfer one request may make, in bytes.
    #[must_use]
    pub fn max_transfer(&self) -> usize {
        self.max_transfer
    }

    /// Which disk or partition this is, of all published since boot (a
    /// new one, if the same disk comes back).
    #[must_use]
    pub fn serial(&self) -> u64 {
        self.serial
    }

    /// A disk's partition table, while its partitions are published.
    #[must_use]
    pub fn table(&self) -> Option<Arc<Table>> {
        self.table.lock().clone()
    }

    /// What its driver says of it ([`Self::describe`]); a partition's
    /// disk's.
    #[must_use]
    pub fn description(&self) -> Description {
        match &self.target {
            Target::Partition { parent, .. } => parent.description(),
            Target::Device { .. } => self.description.lock().clone(),
        }
    }

    /// Records what its driver knows of it.
    pub fn describe(&self, d: Description) {
        *self.description.lock() = d;
    }

    /// What its entry in the device list says of it, for a driver whose
    /// FreeBSD counterpart makes its own (CAM's `nda`, `ada`, `da`)
    /// rather than `geom_disk`'s.
    pub fn set_devstat(&self, kind: devstat::Kind) {
        if let Some(s) = &self.device_stat {
            s.set_kind(kind);
        }
    }

    /// For a partition: its parent and GPT entry.
    #[must_use]
    pub fn partition(&self) -> Option<(&Arc<Disk>, PartitionEntry)> {
        match &self.target {
            Target::Partition { parent, state, .. } => Some((parent, state.lock().entry.clone())),
            Target::Device { .. } => None,
        }
    }

    /// For a partition: its parent, and its index in the table (`p1` is
    /// 0), without copying its entry.
    #[must_use]
    pub fn partition_index(&self) -> Option<(&Arc<Disk>, u32)> {
        match &self.target {
            Target::Partition { parent, state, .. } => Some((parent, state.lock().entry.index)),
            Target::Device { .. } => None,
        }
    }

    /// For a partition: when it was published (with the others of its
    /// batch), and when its LABEL names were tasted.
    #[must_use]
    pub fn partition_times(&self) -> Option<(u64, u64)> {
        match &self.target {
            Target::Partition { batch, state, .. } => Some((*batch, state.lock().labeled)),
            Target::Device { .. } => None,
        }
    }

    /// A partition's LABEL class names, in the order the class makes them
    /// (`gpt/…`, then `gptid/…`), as last tasted; none for a disk.
    #[must_use]
    pub fn label_names(&self) -> Vec<String> {
        match &self.target {
            Target::Partition { state, .. } => state.lock().labels.clone(),
            Target::Device { .. } => Vec::new(),
        }
    }

    /// Its other names under `/dev`, as FreeBSD's `glabel` gives them:
    /// `gptid/<guid>`, and `gpt/<label>` when it has a label that makes a
    /// file name.
    #[must_use]
    pub fn aliases(&self) -> Vec<String> {
        let mut out = self.label_names();
        out.reverse();
        out
    }

    fn check(&self, bio: &Bio) -> Result<(), BioError> {
        if bio.op == BioOp::Flush {
            return Ok(());
        }
        if bio.op == BioOp::Write && self.read_only {
            return Err(BioError::ReadOnly);
        }
        let ss = u64::from(self.sector_size);
        let len = bio.len() as u64;
        let fits = bio
            .offset
            .checked_add(len)
            .is_some_and(|end| end <= self.bytes());
        if !fits || !bio.offset.is_multiple_of(ss) || !len.is_multiple_of(ss) || len == 0 {
            return Err(BioError::Invalid);
        }
        if bio.len() > self.max_transfer {
            return Err(BioError::Invalid);
        }
        Ok(())
    }

    /// Sends `bio` to the disk (FreeBSD's `g_io_request`), counting it
    /// on the way (its provider's statistics, then the disk's).
    pub fn strategy(&self, s: &Sleepable, mut bio: Bio) {
        if let Err(e) = self.check(&bio) {
            bio.complete(Err(e));
            return;
        }
        if let Some(st) = &self.provider_stat {
            let now = bio.trail.started().unwrap_or_else(devstat::now);
            bio.trail.start(st, now);
        }
        match &self.target {
            Target::Partition { parent, first, .. } => {
                bio.offset += first;
                parent.strategy(s, bio);
            }
            Target::Device {
                queues,
                gate,
                deferred,
            } => {
                let Ok(_inside) = gate.enter() else {
                    bio.complete(Err(BioError::Gone));
                    return;
                };
                // Inside the gate the queues are there: withdrawal drops
                // them only after draining it. (Cloned in its own
                // statement: no spinlock across `submit`.)
                let queues = queues.lock().clone();
                let Some(queues) = queues else {
                    bio.complete(Err(BioError::Gone));
                    return;
                };
                if let Some(st) = &self.device_stat {
                    let now = bio.trail.started().unwrap_or_else(devstat::now);
                    bio.trail.start(st, now);
                }
                let q = sched::this_cpu().id().index() % deferred.len();
                let mut waiting = deferred[q].lock(s);
                // Behind anything already waiting, to keep order.
                waiting.push(bio);
                if waiting.len() == 1 {
                    queues.submit(s, q, &mut waiting);
                }
            }
        }
    }

    /// A request for the disk's driver (`d_ioctl`, which GEOM's DISK
    /// class calls for what it does not answer itself): `None` if it has
    /// none, as for a partition.
    pub fn driver_ioctl(
        &self,
        s: &Sleepable,
        req: u32,
        arg: &mut [u8],
    ) -> Option<Result<(), Errno>> {
        let Target::Device { queues, gate, .. } = &self.target else {
            return None;
        };
        let Ok(_inside) = gate.enter() else {
            return Some(Err(Errno::ENXIO));
        };
        // Cloned in its own statement: no spinlock across the call.
        let queues = queues.lock().clone();
        queues?.ioctl(s, req, arg)
    }

    /// The disk its driver serves, and where this one starts on it, in bytes.
    pub(crate) fn dump_root(self: &Arc<Self>) -> (Arc<Disk>, u64) {
        match &self.target {
            Target::Device { .. } => (Arc::clone(self), 0),
            Target::Partition { parent, first, .. } => {
                let (root, at) = parent.dump_root();
                (root, at + first)
            }
        }
    }

    /// Whether a file system holds it (or its whole disk's claim).
    pub(crate) fn is_mounted(&self) -> bool {
        self.mounted.load(Ordering::Acquire)
    }

    /// Where a dump to this disk starts on the disk its driver serves: its partitions' offsets
    /// added, 0 for a whole disk; `None` if it is not served by a driver.
    pub(crate) fn dump_first(&self) -> Option<u64> {
        match &self.target {
            Target::Device { .. } => Some(0),
            Target::Partition { parent, first, .. } => Some(parent.dump_first()? + first),
        }
    }

    /// The driver's way to write this disk in a panic (see [`DiskQueues::dump_target`]).
    pub(crate) fn dump_target(&self, s: &Sleepable) -> Option<Box<dyn crate::dump::DumpTarget>> {
        match &self.target {
            Target::Partition { parent, .. } => parent.dump_target(s),
            Target::Device { queues, gate, .. } => {
                let _inside = gate.enter().ok()?;
                let queues = queues.lock().clone();
                queues?.dump_target(s)
            }
        }
    }

    /// Resubmits what waits on queue `q`. The driver calls it when a
    /// completion has made room, with none of its own locks held.
    pub fn resume(&self, s: &Sleepable, q: usize) {
        let Target::Device {
            queues,
            gate,
            deferred,
        } = &self.target
        else {
            return;
        };
        let Ok(_inside) = gate.enter() else { return };
        let Some(list) = deferred.get(q) else { return };
        // Cloned in its own statement: the spinlock must not be held
        // across `submit`, which sleeps on the driver's lock.
        let queues = queues.lock().clone();
        let Some(queues) = queues else { return };
        let mut waiting = list.lock(s);
        if !waiting.is_empty() {
            queues.submit(s, q, &mut waiting);
        }
    }

    fn sync(
        &self,
        s: &Sleepable,
        op: BioOp,
        offset: u64,
        buf: Vec<u8>,
    ) -> (Vec<u8>, Result<(), BioError>) {
        let hook = WAIT_HOOK.get();
        let start = hook.map_or(0, |h| (h.now)());
        let (bio, waiter) = Waiter::bio(op, offset, buf);
        self.strategy(s, bio);
        let r = waiter.wait(s);
        if let Some(h) = hook {
            (h.waited)((h.now)().saturating_sub(start));
        }
        r
    }

    /// Reads `len` bytes at `offset`, in requests of at most the disk's
    /// largest transfer, all sent before any is waited for.
    pub fn read(&self, s: &Sleepable, offset: u64, len: usize) -> Result<Vec<u8>, BioError> {
        Ok(self
            .read_parts(s, &[(offset, len)])?
            .pop()
            .unwrap_or_default())
    }

    /// Reads each of `parts` (offset and length), every request sent
    /// before the first is waited for, so the disk works on them together
    /// (as FreeBSD's clustered reads are in flight at once). Returns each
    /// part's bytes.
    pub fn read_parts(
        &self,
        s: &Sleepable,
        parts: &[(u64, usize)],
    ) -> Result<Vec<Vec<u8>>, BioError> {
        let pending = self.start_read_parts(s, parts);
        self.finish_reads(s, pending)
    }

    /// Sends the reads of [`Self::read_parts`] and returns without waiting:
    /// [`Self::finish_reads`] waits (read-ahead goes on meanwhile).
    pub fn start_read_parts(&self, s: &Sleepable, parts: &[(u64, usize)]) -> PendingReads {
        let chunk = self.max_transfer.max(self.sector_size as usize);
        let started = self.start_hooked(|| {
            let mut waiters = Vec::new();
            for &(offset, len) in parts {
                let mut done = 0;
                while done < len {
                    let n = chunk.min(len - done);
                    let at = offset + done as u64;
                    let (bio, w) = Waiter::bio(BioOp::Read, at, alloc::vec![0; n]);
                    self.strategy(s, bio);
                    waiters.push(w);
                    done += n;
                }
            }
            waiters
        });
        PendingReads {
            started,
            lens: parts.iter().map(|&(_, len)| len).collect(),
        }
    }

    /// Sends reads of each of `parts` (offset, and the buffer it is read
    /// into: lent pages) and returns without waiting;
    /// [`Self::finish_reads_into`] waits. Each request lets its part of
    /// the buffer go as it completes.
    pub fn start_reads_into(&self, s: &Sleepable, parts: Vec<(u64, IoBuf)>) -> PendingFills {
        let chunk = self
            .max_transfer
            .max(usize::try_from(self.sector_size).unwrap_or(0));
        let n = parts.iter().map(|(_, b)| b.len().div_ceil(chunk)).sum();
        let state = Arc::new(Fills {
            left: SpinLock::new((n, Ok(()))),
            done: WaitQueue::new(),
        });
        let ((), begun) = self.start_hooked(|| {
            for (offset, buf) in parts {
                let mut from = 0;
                while from < buf.len() {
                    let len = chunk.min(buf.len() - from);
                    let at = offset + u64::try_from(from).unwrap_or(u64::MAX);
                    let back = Arc::clone(&state);
                    let bio = Bio::new(BioOp::Read, at, buf.slice(from, len), move |buf, r| {
                        drop(buf);
                        let mut left = back.left.lock();
                        left.0 -= 1;
                        if let Err(e) = r {
                            left.1 = left.1.and(Err(e));
                        }
                        drop(left);
                        back.done.wake_all();
                    });
                    self.strategy(s, bio);
                    from += len;
                }
            }
        });
        PendingFills { state, begun }
    }

    /// Waits for reads [`Self::start_reads_into`] sent: the first failure,
    /// if any.
    pub fn finish_reads_into(&self, s: &Sleepable, pending: PendingFills) -> Result<(), BioError> {
        let PendingFills { state, begun } = pending;
        state.done.wait_until(s, || state.left.lock().0 == 0);
        if let Some(h) = WAIT_HOOK.get() {
            (h.waited)((h.now)().saturating_sub(begun));
        }
        state.left.lock().1
    }

    /// Waits for reads [`Self::start_read_parts`] sent: each part's bytes.
    pub fn finish_reads(
        &self,
        s: &Sleepable,
        pending: PendingReads,
    ) -> Result<Vec<Vec<u8>>, BioError> {
        let PendingReads { started, lens } = pending;
        let mut out = Vec::with_capacity(lens.len());
        let mut results = self.wait_all(s, started).into_iter();
        let mut failed = None;
        for len in lens {
            let mut part = Vec::with_capacity(len);
            while part.len() < len {
                let Some((buf, r)) = results.next() else {
                    break;
                };
                if let Err(e) = r {
                    failed.get_or_insert(e);
                }
                if part.is_empty() && buf.len() == len {
                    part = buf;
                } else {
                    part.extend_from_slice(&buf);
                }
            }
            out.push(part);
        }
        failed.map_or(Ok(out), Err)
    }

    /// Writes `data` at `offset`, in requests of at most the disk's largest
    /// transfer, all sent before any is waited for.
    pub fn write(&self, s: &Sleepable, offset: u64, data: &[u8]) -> Result<(), BioError> {
        self.write_parts(s, &[(offset, data)])
    }

    /// Sends `piece` at `at` from a copy of it. Short of a block of memory
    /// that size (the heap needs pages in a row), it goes in halves, down
    /// to a sector's worth, instead of failing the machine.
    fn send_copy(&self, s: &Sleepable, at: u64, piece: &[u8], waiters: &mut Vec<Arc<Waiter>>) {
        let mut copy = Vec::new();
        let small = piece.len() <= usize::try_from(self.sector_size).unwrap_or(512).max(4096);
        if small || copy.try_reserve_exact(piece.len()).is_ok() {
            copy.extend_from_slice(piece);
            let (bio, w) = Waiter::bio(BioOp::Write, at, copy);
            self.strategy(s, bio);
            waiters.push(w);
            return;
        }
        // A multiple of the sector size, so both halves start on a sector.
        let sector = usize::try_from(self.sector_size).unwrap_or(512).max(1);
        let half = (piece.len() / 2).div_ceil(sector) * sector;
        let (a, b) = piece.split_at(half.min(piece.len()));
        self.send_copy(s, at, a, waiters);
        if !b.is_empty() {
            self.send_copy(s, at + a.len() as u64, b, waiters);
        }
    }

    /// Writes each of `parts` (offset and bytes), every request sent
    /// before the first is waited for.
    pub fn write_parts(&self, s: &Sleepable, parts: &[(u64, &[u8])]) -> Result<(), BioError> {
        let chunk = self.max_transfer.max(self.sector_size as usize);
        let waiters = self.start_hooked(|| {
            let mut waiters = Vec::new();
            for &(offset, data) in parts {
                for (i, piece) in data.chunks(chunk).enumerate() {
                    let at = offset + (i * chunk) as u64;
                    self.send_copy(s, at, piece, &mut waiters);
                }
            }
            waiters
        });
        self.wait_all(s, waiters)
            .into_iter()
            .find_map(|(_, r)| r.err())
            .map_or(Ok(()), Err)
    }

    /// Writes `data` (owned, or a file's pages lent) at `offset` without
    /// waiting (FreeBSD's `bawrite`):
    /// `done` runs once every request is done, with the first failure if
    /// any, in whatever context completes the last (a driver's interrupt
    /// thread, or here if the disk refuses at once). It must not sleep.
    pub fn start_write(
        &self,
        s: &Sleepable,
        offset: u64,
        data: IoBuf,
        done: impl FnOnce(Result<(), BioError>) + Send + 'static,
    ) {
        let chunk = self
            .max_transfer
            .max(usize::try_from(self.sector_size).unwrap_or(0));
        if data.len() <= chunk {
            self.strategy(
                s,
                Bio::new(BioOp::Write, offset, data, move |buf, r| {
                    // The bytes (maybe a file's pages, lent) go first.
                    drop(buf);
                    done(r);
                }),
            );
            return;
        }
        // Several requests: the last to finish reports.
        type Done = Box<dyn FnOnce(Result<(), BioError>) + Send>;
        type Left = (usize, Result<(), BioError>, Option<Done>);
        let left: Arc<SpinLock<Left>> = Arc::new(SpinLock::new((
            data.len().div_ceil(chunk),
            Ok(()),
            Some(Box::new(done)),
        )));
        for i in 0..data.len().div_ceil(chunk) {
            let from = i * chunk;
            let at = offset + u64::try_from(from).unwrap_or(u64::MAX);
            // A lent run's pieces stay lent.
            let piece = data.slice(from, chunk.min(data.len() - from));
            let left = Arc::clone(&left);
            let bio = Bio::new(BioOp::Write, at, piece, move |buf, r| {
                drop(buf);
                let finish = {
                    let mut l = left.lock();
                    l.0 -= 1;
                    if let Err(e) = r {
                        l.1 = l.1.and(Err(e));
                    }
                    if l.0 == 0 {
                        l.2.take().map(|f| (f, l.1))
                    } else {
                        None
                    }
                };
                if let Some((f, r)) = finish {
                    f(r);
                }
            });
            self.strategy(s, bio);
        }
    }

    /// Runs `start`, which sends requests, noting when for the wait hook
    /// (which [`Self::wait_all`] then tells).
    fn start_hooked<T>(&self, start: impl FnOnce() -> T) -> (T, u64) {
        let begun = WAIT_HOOK.get().map_or(0, |h| (h.now)());
        (start(), begun)
    }

    /// Waits for every request sent, in order.
    fn wait_all(
        &self,
        s: &Sleepable,
        (waiters, begun): (Vec<Arc<Waiter>>, u64),
    ) -> Vec<(Vec<u8>, Result<(), BioError>)> {
        let out = waiters.iter().map(|w| w.wait(s)).collect();
        if let Some(h) = WAIT_HOOK.get() {
            (h.waited)((h.now)().saturating_sub(begun));
        }
        out
    }

    /// Makes earlier writes durable.
    pub fn flush(&self, s: &Sleepable) -> Result<(), BioError> {
        self.sync(s, BioOp::Flush, 0, Vec::new()).1
    }
}

/// Reads sent and not yet waited for ([`Disk::start_read_parts`]).
/// Dropping them is safe: each request keeps its own buffer until done.
pub struct PendingReads {
    started: (Vec<Arc<Waiter>>, u64),
    lens: Vec<usize>,
}

/// Reads into lent buffers sent and not yet waited for
/// ([`Disk::start_reads_into`]). Dropping them is safe: each request
/// keeps its part of the buffer until done.
pub struct PendingFills {
    state: Arc<Fills>,
    begun: u64,
}

/// What reads into lent buffers share: requests left, and the first
/// failure.
struct Fills {
    left: SpinLock<(usize, Result<(), BioError>)>,
    done: WaitQueue,
}

impl core::fmt::Debug for PendingFills {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "PendingFills({} left)", self.state.left.lock().0)
    }
}

impl core::fmt::Debug for PendingReads {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "PendingReads({} requests)", self.started.0.len())
    }
}

/// Told of each synchronous request's wait, for profiling.
#[derive(Clone, Copy, Debug)]
pub struct WaitHook {
    /// Nanoseconds since some start.
    pub now: fn() -> u64,
    /// A synchronous request took this many nanoseconds, its waiter's
    /// call chain still on the stack.
    pub waited: fn(u64),
}

static WAIT_HOOK: sync::Once<WaitHook> = sync::Once::new();

/// Has every synchronous request report its wait to `hook` from now on.
pub fn set_wait_hook(hook: WaitHook) {
    let _ = WAIT_HOOK.set(hook);
}

/// FreeBSD's announcement size: MB under 10 GB, else GB.
fn size_text(bytes: u64) -> String {
    let mb = bytes >> 20;
    if mb >= 10 * 1024 {
        format!("{}GB", mb >> 10)
    } else {
        format!("{mb}MB")
    }
}

/// A disk's provider, as the PART class reads and writes it.
struct DiskIo<'a> {
    s: &'a Sleepable,
    disk: &'a Disk,
}

/// A failed request's error number.
#[must_use]
pub fn bio_errno(e: BioError) -> abi::errno::Errno {
    use abi::errno::Errno;
    match e {
        BioError::Io => Errno::EIO,
        BioError::Gone => Errno::ENXIO,
        BioError::Invalid => Errno::EINVAL,
        BioError::ReadOnly => Errno::EROFS,
    }
}

impl geom::table::Io for DiskIo<'_> {
    fn read(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, abi::errno::Errno> {
        self.disk.read(self.s, offset, len).map_err(bio_errno)
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), abi::errno::Errno> {
        self.disk.write(self.s, offset, data).map_err(bio_errno)
    }

    fn log(&mut self, line: &str) {
        bus::manager().log(format_args!("{line}"));
    }
}

impl Disk {
    /// Its size and geometry, as the PART class sees its provider.
    #[must_use]
    pub fn media(&self) -> geom::table::Media {
        let d = self.description();
        let (fwheads, fwsectors) = self.firmware();
        geom::table::Media {
            mediasize: self.bytes(),
            sectorsize: self.sector_size,
            stripesize: d.stripesize,
            stripeoffset: d.stripeoffset,
            fwheads,
            fwsectors,
        }
    }

    /// What its provider answers for `GEOM::fwheads` and
    /// `GEOM::fwsectors`: a disk's driver's geometry, a partition's
    /// table's (`g_part_start`), which is its disk's when that has one.
    #[must_use]
    pub fn firmware(&self) -> (u32, u32) {
        let mut fw = {
            let d = self.description();
            (d.fwheads, d.fwsectors)
        };
        // From the disk down: each table's geometry is its provider's
        // when that reports one, else its own (a loop, not a recursion).
        let mut chain = Vec::new();
        let mut cur = self;
        while let Target::Partition { parent, .. } = &cur.target {
            chain.push(Arc::clone(parent));
            cur = parent;
        }
        for t in chain.iter().rev().filter_map(|p| p.table()) {
            if fw.0 == 0 || fw.1 == 0 {
                fw = (t.part.heads, t.part.sectors);
            }
        }
        fw
    }

    /// Reads and writes it for the PART class.
    pub fn io<'a>(&'a self, s: &'a Sleepable) -> impl geom::table::Io + 'a {
        DiskIo { s, disk: self }
    }
}

/// A partition of `disk` for table entry `e`, made in `batch`.
fn new_partition(disk: &Arc<Disk>, e: &geom::table::Entry, batch: u64) -> Arc<Disk> {
    let entry = PartitionEntry::of(e);
    let serial = next_serial();
    Arc::new(Disk {
        name: format!("{}{}", disk.name, e.name()),
        serial,
        sector_size: disk.sector_size,
        sectors: AtomicU64::new(e.end - e.start + 1),
        max_transfer: disk.max_transfer,
        read_only: disk.read_only,
        table: SpinLock::new(None),
        description: SpinLock::new(Description::default()),
        provider_stat: devstat::for_provider(serial),
        device_stat: None,
        mounted: core::sync::atomic::AtomicBool::new(false),
        target: Target::Partition {
            parent: Arc::clone(disk),
            first: e.start * u64::from(disk.sector_size),
            state: Box::new(SpinLock::new(PartitionState {
                labels: entry.label_names(),
                entry,
                labeled: batch,
            })),
            batch,
        },
    })
}

/// Where `disk` nests (`PART::depth`, `PART::scheme`): 0 and none for
/// a disk; `None` for a partition nothing may nest in (`PART::isleaf`).
fn nesting(disk: &Disk) -> Option<(u32, Option<geom::table::Scheme>)> {
    match &disk.target {
        Target::Device { .. } => Some((0, None)),
        Target::Partition { parent, .. } => {
            let t = parent.table()?;
            let depth = t.part.depth + 1;
            (!t.part.isleaf && depth < MAX_DEPTH).then_some((depth, Some(t.part.scheme)))
        }
    }
}

/// How deep tables nest at most. The schemes' own rules stop sooner (GPT
/// only on a disk, MBR never in MBR, nothing in a BSD partition: three
/// levels); this bound holds whatever a disk says.
const MAX_DEPTH: u32 = 4;

/// Publishes the partitions a taste of `disk` finds, if it has a table
/// (`g_part_taste`), and tastes them in turn, oldest first, as GEOM's
/// event queue does (a loop: what a disk holds decides how many).
fn publish_table(s: &Sleepable, disk: &Arc<Disk>, retasted: bool) {
    let mut queue = alloc::collections::VecDeque::new();
    queue.push_back((Arc::clone(disk), retasted));
    while let Some((d, retasted)) = queue.pop_front() {
        for p in taste_one(s, &d, retasted) {
            tell(s, Event::Published(&p));
            queue.push_back((p, false));
        }
    }
}

/// Tastes `disk` once: makes the partitions of the table found, lists them,
/// and returns them for the caller to announce. Its own function, and the
/// announcing not in it: reading a table takes a frame of some 3 KiB, which
/// would otherwise stay on a 16 KiB kernel stack under every subscriber's
/// handler (devfs's, with its tree insert) and overflow it in a release build.
#[inline(never)]
fn taste_one(s: &Sleepable, disk: &Arc<Disk>, retasted: bool) -> Vec<Arc<Disk>> {
    let Some((depth, parent)) = nesting(disk) else {
        return Vec::new();
    };
    let media = disk.media();
    let Some(part) = geom::table::taste(
        &media,
        &disk.name,
        &mut disk.io(s),
        check_integrity(),
        depth,
        parent,
    ) else {
        return Vec::new();
    };
    let born = next_serial();
    let parts: Vec<Arc<Disk>> = part
        .providers()
        .map(|e| new_partition(disk, e, born))
        .collect();
    *disk.table.lock() = Some(Arc::new(Table {
        part,
        born,
        at_publication: !retasted,
    }));
    DISKS.lock().extend(parts.iter().cloned());
    parts
}

/// Removes `disk`'s partitions, and theirs, from the published disks.
fn take_descendants(disk: &Arc<Disk>) -> Vec<Arc<Disk>> {
    let mut disks = DISKS.lock();
    let mut gone: Vec<Arc<Disk>> = Vec::new();
    loop {
        let before = gone.len();
        disks.retain(|d| {
            let child = matches!(&d.target, Target::Partition { parent, .. }
                if Arc::ptr_eq(parent, disk) || gone.iter().any(|g| Arc::ptr_eq(parent, g)));
            if child {
                gone.push(Arc::clone(d));
            }
            !child
        });
        if gone.len() == before {
            return gone;
        }
    }
}

/// Gives a whole disk a new size (`g_resize_provider`, for a memory
/// disk's `mdconfig -r`): requests are held to it from here on. A table
/// on it is not read again; its partitions keep their places, and one
/// that now ends past the disk fails its requests there.
pub fn resize(disk: &Arc<Disk>, sectors: u64) {
    // Only its value matters, as for `sectors()`.
    disk.sectors.store(sectors, Ordering::Relaxed);
    // A dump window was fixed at configuration.
    crate::dump::forget(disk, "resized");
    for p in partitions(disk) {
        crate::dump::forget(&p, "its disk was resized");
    }
}

/// Gives `disk` table `t` (a control request's work on it), or none
/// (its geom withers), and has its partitions follow: those of entries
/// gone are withdrawn, those of new entries published
/// (`g_part_new_provider`), and the others changed in place: their
/// entries, and their sizes (`g_resize_provider`).
pub fn set_table(s: &Sleepable, disk: &Arc<Disk>, t: Option<geom::table::Table>) {
    {
        let mut table = disk.table.lock();
        match (t, table.as_mut()) {
            (None, _) => *table = None,
            (Some(t), Some(cur)) => Arc::make_mut(cur).part = t,
            (Some(t), None) => {
                *table = Some(Arc::new(Table {
                    part: t,
                    born: next_serial(),
                    at_publication: false,
                }));
            }
        }
    }
    sync(s, disk);
}

/// Makes `disk`'s partitions those of its table's entries in use.
fn sync(s: &Sleepable, disk: &Arc<Disk>) {
    let live: Vec<geom::table::Entry> = disk
        .table()
        .map(|t| t.part.providers().cloned().collect())
        .unwrap_or_default();
    let ss = u64::from(disk.sector_size);
    let mut gone = Vec::new();
    let mut kept = Vec::new();
    for p in partitions(disk) {
        let Target::Partition { first, state, .. } = &p.target else {
            continue;
        };
        let index = state.lock().entry.index + 1;
        match live.iter().find(|e| e.index == index) {
            Some(e) if e.start * ss == *first => {
                state.lock().entry = PartitionEntry::of(e);
                // Only its value matters, as for `sectors()`.
                if p.sectors.swap(e.end - e.start + 1, Ordering::Relaxed) != e.end - e.start + 1 {
                    crate::dump::forget(&p, "resized");
                }
                kept.push(index);
            }
            _ => gone.push(p),
        }
    }
    if !gone.is_empty() {
        DISKS
            .lock()
            .retain(|d| !gone.iter().any(|g| Arc::ptr_eq(d, g)));
        let mut under = Vec::new();
        for d in &gone {
            under.extend(take_descendants(d));
        }
        for d in under.iter().chain(&gone) {
            tell(s, Event::Withdrawn(d));
        }
    }
    let batch = next_serial();
    let new: Vec<Arc<Disk>> = live
        .iter()
        .filter(|e| !kept.contains(&e.index))
        .map(|e| new_partition(disk, e, batch))
        .collect();
    DISKS.lock().extend(new.iter().cloned());
    for p in &new {
        tell(s, Event::Published(p));
    }
    for p in &new {
        publish_table(s, p, false);
    }
}

/// Tastes partition `part`'s names again (GEOM's LABEL class, after
/// `g_media_changed` or the last write close): if its entry now gives
/// others, they replace the old.
pub fn relabel(s: &Sleepable, part: &Arc<Disk>) {
    let Target::Partition { state, .. } = &part.target else {
        return;
    };
    let old = {
        let mut st = state.lock();
        let names = st.entry.label_names();
        if names == st.labels {
            return;
        }
        st.labeled = next_serial();
        core::mem::replace(&mut st.labels, names)
    };
    tell(s, Event::Relabeled { disk: part, old });
}

/// Withdraws `disk`'s partitions, as GEOM withers its partition table
/// when another opens the disk for writing (`g_part_spoiled`): the table
/// may be rewritten. The caller sees that none of them is open.
pub fn spoil(s: &Sleepable, disk: &Arc<Disk>) {
    let gone = take_descendants(disk);
    *disk.table.lock() = None;
    for d in &gone {
        tell(s, Event::Withdrawn(d));
    }
}

/// Tastes `disk` again once its last writer has closed it (GEOM's retaste
/// on the last write close): a table written there is published. Nothing
/// happens while its partitions are still there, or once it is withdrawn.
pub fn retaste(s: &Sleepable, disk: &Arc<Disk>) {
    if disk.is_gone() || disk.table().is_some() {
        return;
    }
    if !DISKS.lock().iter().any(|d| Arc::ptr_eq(d, disk)) {
        return;
    }
    publish_table(s, disk, true);
}

/// What happened to a disk or partition, for whoever names them in `/dev`.
#[derive(Debug)]
pub enum Event<'a> {
    Published(&'a Arc<Disk>),
    Withdrawn(&'a Arc<Disk>),
    /// A partition's LABEL names changed; these were its old ones.
    Relabeled {
        disk: &'a Arc<Disk>,
        old: Vec<String>,
    },
}

static LISTENER: sync::Once<fn(&Sleepable, Event<'_>)> = sync::Once::new();

/// Sets the function told of every disk and partition published or
/// withdrawn from now on (devfs's). Disks published before are in
/// [`all`].
pub fn set_listener(f: fn(&Sleepable, Event<'_>)) {
    let _ = LISTENER.set(f);
}

fn tell(s: &Sleepable, e: Event<'_>) {
    // A dumper goes with its disk, before the driver lets go of the hardware.
    if let Event::Withdrawn(d) = &e {
        crate::dump::forget(d, "withdrawn");
    }
    if let Some(f) = LISTENER.get() {
        f(s, e);
    }
}

/// Every published disk and partition.
#[must_use]
pub fn all() -> Vec<Arc<Disk>> {
    DISKS.lock().clone()
}

/// Publishes a disk, announces it as FreeBSD does, and publishes its GPT
/// partitions. Call from the driver's `start`, ready for I/O.
pub fn publish(s: &Sleepable, info: DiskInfo, queues: Arc<dyn DiskQueues>) -> Arc<Disk> {
    let n = queues.queues().max(1);
    let queues = PreemptLock::new(Some(queues));
    let serial = next_serial();
    let disk = Arc::new(Disk {
        name: format!("{}{}", info.name, info.unit),
        serial,
        sector_size: info.sector_size,
        sectors: AtomicU64::new(info.sectors),
        max_transfer: info.max_transfer,
        read_only: info.read_only,
        table: SpinLock::new(None),
        description: SpinLock::new(Description::default()),
        provider_stat: devstat::for_provider(serial),
        mounted: core::sync::atomic::AtomicBool::new(false),
        device_stat: Stat::device(
            info.name,
            info.unit,
            info.sector_size,
            devstat::Kind::GEOM_DISK,
        ),
        target: Target::Device {
            queues,
            gate: Gate::boxed(),
            deferred: (0..n).map(|_| Mutex::new(&DEFERRED, Vec::new())).collect(),
        },
    });
    bus::manager().log(format_args!(
        "{}: {} ({} {} byte sectors)",
        disk.name,
        size_text(disk.bytes()),
        disk.sectors(),
        disk.sector_size
    ));
    DISKS.lock().push(Arc::clone(&disk));
    tell(s, Event::Published(&disk));
    publish_table(s, &disk, false);
    disk
}

/// Withdraws a disk and its partitions: new requests fail with
/// [`BioError::Gone`], calls inside the driver finish first, and deferred
/// requests are failed. Call from the driver's `stop`, before it resets
/// the hardware (which must then fail what the hardware still holds).
pub fn withdraw(s: &Sleepable, disk: &Arc<Disk>) {
    if let Some(i) = disk.name.find(|c: char| c.is_ascii_digit())
        && let Ok(unit) = disk.name[i..].parse::<u32>()
    {
        let base = &disk.name[..i];
        UNITS.lock().retain(|&(n, u)| !(n == base && u == unit));
    }
    let mut gone = take_descendants(disk);
    DISKS.lock().retain(|d| !Arc::ptr_eq(d, disk));
    gone.push(Arc::clone(disk));
    for d in &gone {
        tell(s, Event::Withdrawn(d));
    }
    // Out of the device list now; the entry goes with the last request
    // that counts in it.
    if let Some(st) = &disk.device_stat {
        devstat::unlist(st);
    }
    if let Target::Device {
        gate,
        deferred,
        queues,
    } = &disk.target
    {
        gate.revoke(s);
        for list in deferred {
            for bio in core::mem::take(&mut *list.lock(s)) {
                bio.complete(Err(BioError::Gone));
            }
        }
        // Nothing can reach the driver now; let go of its state.
        queues.lock().take();
    }
}

/// The partitions found on `disk`, in table order.
#[must_use]
pub fn partitions(disk: &Arc<Disk>) -> Vec<Arc<Disk>> {
    let mut out: Vec<Arc<Disk>> = DISKS
        .lock()
        .iter()
        .filter(|d| {
            d.partition_index()
                .is_some_and(|(p, _)| Arc::ptr_eq(p, disk))
        })
        .cloned()
        .collect();
    // By index, which is cheap to read (no entry copied per comparison).
    out.sort_unstable_by_key(|d| d.partition_index().map(|(_, i)| i));
    out
}

/// The disk or partition named `name`: its own name (`vtbd0p2`) or one
/// of its [`PartitionEntry::aliases`] (`gpt/rootfs0`, `gptid/…`).
#[must_use]
pub fn find(name: &str) -> Option<Arc<Disk>> {
    let disks = DISKS.lock();
    let by_name = disks.iter().find(|d| d.name == name);
    by_name
        .or_else(|| {
            let lower = name.to_ascii_lowercase();
            let name = if name.starts_with("gptid/") {
                lower.as_str()
            } else {
                name
            };
            disks
                .iter()
                .find(|d| d.label_names().iter().any(|a| a == name))
        })
        .cloned()
}

/// Every published disk and partition, by name.
#[must_use]
pub fn disks() -> Vec<String> {
    DISKS.lock().iter().map(|d| d.name.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(label: &str) -> PartitionEntry {
        let mut name = [0u16; gpt::NAME_UNITS];
        for (n, u) in name.iter_mut().zip(label.encode_utf16()) {
            *n = u;
        }
        PartitionEntry::of(&geom::table::Entry {
            index: 2,
            start: 2048,
            end: 4095,
            created: false,
            modified: false,
            deleted: false,
            internal: false,
            scheme: geom::table::Scheme::Gpt,
            ent: geom::table::Ent {
                type_guid: gpt::types::FREEBSD_UFS,
                uuid: gpt::Guid::must_parse("8B5D3C2A-11E4-4F0B-9C1D-0123456789AB"),
                lba_start: 2048,
                lba_end: 4095,
                attr: 0,
                name,
            },
            dos: geom::table::mbr::Dos::default(),
            bsd: geom::table::bsd::Part::default(),
        })
    }

    #[test]
    fn partitions_are_also_named_by_guid_and_label() {
        assert_eq!(
            entry("rootfs0").aliases(),
            ["gptid/8b5d3c2a-11e4-4f0b-9c1d-0123456789ab", "gpt/rootfs0"]
        );
        assert_eq!(entry("rootfs0").type_name(), "freebsd-ufs");
        // As glabel mangles them.
        assert_eq!(entry("data disk").aliases()[1], "gpt/data%20disk");
        assert_eq!(entry("tab\there").aliases()[1], "gpt/tab%09here");
        // Labels that make no file name give no `gpt/` name.
        for bad in ["", "  ", "../x", "a/.."] {
            assert_eq!(entry(bad).aliases().len(), 1, "{bad:?}");
        }
    }
}
