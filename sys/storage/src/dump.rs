// SPDX-License-Identifier: BSD-2-Clause
//! The kernel dump device (docs/DUMP.md): one partition (or disk) a panic's textdump is written
//! to, `dumpon(8)`'s `DIOCSKERNELDUMP`.
//!
//! A disk driver gives [`DiskQueues::dump_target`] a way to write that takes no sleeping lock and
//! allocates nothing. Everything the dump needs is made when the device is configured, in a thread
//! that may sleep: the target, the scratch buffer, and the claim that keeps the disk from being
//! mounted. A panic only takes the configuration with `try_lock`.
//!
//! Every offset becomes a disk address in one place, [`Window::lba`].

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use core::sync::atomic::{AtomicU64, Ordering};

use abi::errno::Errno;
use sync::SpinLock;
use textdump::{BLOCK, METADATA, Sink, SinkError};

use crate::disk::{Disk, MountClaim};

/// Why a dump write did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DumpError {
    /// The controller is not in a state to take it (failed, resetting, no queue).
    NotReady,
    /// The controller reported an error: its status field.
    Io(u16),
    /// A command did not complete in time.
    Timeout,
    /// The range is outside what was configured.
    Bounds,
}

/// A disk's way to be written in a panic. No method takes `&Sleepable`, so none can take a
/// sleeping lock; none may allocate or wait for a lock.
pub trait DumpTarget: Send + Sync {
    /// Writes whole sectors from `data` (at most the bounce buffer) at sector `lba`.
    ///
    /// # Errors
    ///
    /// [`DumpError`] if the disk did not take them.
    fn write(&self, lba: u64, data: &[u8]) -> Result<(), DumpError>;
    /// Makes what was written durable.
    ///
    /// # Errors
    ///
    /// [`DumpError`] if it could not be.
    fn flush(&self) -> Result<(), DumpError>;
    /// The device whose controller does the writing: it is shut down after all the others, with
    /// what it depends on (docs/DUMP.md §6).
    fn device(&self) -> Option<bus::DeviceId> {
        None
    }
}

/// The part of a disk a dump may write: fixed when the device is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// Where it starts on the disk the driver serves, in bytes.
    first: u64,
    /// Its length in bytes.
    len: u64,
    /// The disk's sector size.
    sector: u32,
}

impl Window {
    /// A window of `len` bytes at byte `first` of a disk with `sector`-byte sectors; `None` unless
    /// the sectors are textdump's 512 bytes and the window lies on sector boundaries.
    #[must_use]
    pub fn new(first: u64, len: u64, sector: u32) -> Option<Self> {
        let b = BLOCK as u64;
        (sector as usize == BLOCK && first.is_multiple_of(b) && len.is_multiple_of(b) && len > 0)
            .then_some(Self { first, len, sector })
    }

    /// `dump_check_bounds`, the one place a window offset becomes a disk address: the sector of
    /// byte `offset` for `len` bytes, if they are whole sectors, past the first 64 KiB, and inside
    /// the window.
    ///
    /// # Errors
    ///
    /// [`DumpError::Bounds`] otherwise.
    pub fn lba(&self, offset: u64, len: usize) -> Result<u64, DumpError> {
        textdump::check_bounds(self.len, offset, len).map_err(|_| DumpError::Bounds)?;
        debug_assert!(offset >= METADATA);
        let at = self.first.checked_add(offset).ok_or(DumpError::Bounds)?;
        Ok(at / u64::from(self.sector))
    }

    /// Its length in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether it is empty (it never is).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// A dump device: what a panic needs, all made ahead.
pub struct Dumper {
    disk: Arc<Disk>,
    name: String,
    window: Window,
    target: Box<dyn DumpTarget>,
    scratch: Box<[u8]>,
    _claim: MountClaim,
}

impl core::fmt::Debug for Dumper {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Dumper").field("name", &self.name).finish()
    }
}

/// The size of the scratch buffer: whole blocks that go out as one write.
const SCRATCH: usize = 64 * 1024;

/// Writes through a [`Window`] to a [`DumpTarget`]: the only user of [`Window::lba`].
struct Out<'a> {
    window: Window,
    target: &'a dyn DumpTarget,
    /// The platform clock (nanoseconds) the whole dump must end by; 0 for none.
    deadline_ns: u64,
}

impl Out<'_> {
    fn late(&self) -> bool {
        self.deadline_ns != 0 && sched::now_ns() > self.deadline_ns
    }
}

/// The last error a dump write met, for the panic report: operation (1 write, 2 flush), kind
/// (1 not ready, 2 I/O, 3 timeout, 4 bounds, 5 deadline), the controller's status, the sector.
static LAST_ERROR: AtomicU64 = AtomicU64::new(0);

fn record(op: u64, e: DumpError, lba: u64) {
    let (kind, status) = match e {
        DumpError::NotReady => (1, 0),
        DumpError::Io(s) => (2, u64::from(s)),
        DumpError::Timeout => (3, 0),
        DumpError::Bounds => (4, 0),
    };
    LAST_ERROR.store(
        op | kind << 4 | status << 8 | (lba & 0xffff_ffff) << 24,
        Ordering::Relaxed,
    );
}

/// What the last failed dump write was, as text for the panic report, without allocating
/// beyond `out`'s own.
pub fn last_error(out: &mut dyn core::fmt::Write) {
    let v = LAST_ERROR.load(Ordering::Relaxed);
    let op = match v & 0xf {
        1 => "write",
        2 => "flush",
        _ => "no operation",
    };
    let kind = match v >> 4 & 0xf {
        1 => "controller not ready",
        2 => "controller error",
        3 => "timeout",
        4 => "outside the window",
        5 => "whole-dump deadline",
        _ => "no error",
    };
    let _ = write!(
        out,
        "{op}: {kind}, status {:#x}, sector {:#x}",
        v >> 8 & 0xffff,
        v >> 24
    );
}

impl Sink for Out<'_> {
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), SinkError> {
        if self.late() {
            LAST_ERROR.store(1 | 5 << 4, Ordering::Relaxed);
            return Err(SinkError);
        }
        let lba = match self.window.lba(offset, data.len()) {
            Ok(l) => l,
            Err(e) => {
                record(1, e, offset);
                return Err(SinkError);
            }
        };
        self.target.write(lba, data).map_err(|e| {
            record(1, e, lba);
            SinkError
        })
    }
    fn flush(&mut self) -> Result<(), SinkError> {
        self.target.flush().map_err(|e| {
            record(2, e, 0);
            SinkError
        })
    }
}

impl Dumper {
    /// Its device's name (`nda1p5`), `kern.shutdown.dumpdevname`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Writes the textdump `d` describes, ending by `deadline_ns` on the platform clock (0 for
    /// no limit). Allocates nothing and sleeps never.
    ///
    /// # Errors
    ///
    /// [`textdump::Error`]; nothing that reads as a dump is left on a failure.
    pub fn write(
        &mut self,
        d: textdump::Dump<'_>,
        deadline_ns: u64,
    ) -> Result<textdump::Summary, textdump::Error> {
        let mut out = Out {
            window: self.window,
            target: &*self.target,
            deadline_ns,
        };
        let d = textdump::Dump {
            media_size: self.window.len(),
            ..d
        };
        textdump::write_dump(&mut out, &mut self.scratch, d)
    }
}

/// Whether a mount of `disk` would lie over the bytes the dump device may write: the same disk
/// (or one the dumper's window covers, or that covers it) is the dump device.
pub(crate) fn overlaps(disk: &Arc<Disk>) -> bool {
    let Some(g) = DUMPER.try_lock() else {
        // Being configured or removed right now: not now.
        return true;
    };
    let Some(d) = g.as_ref() else {
        return false;
    };
    let (root, first) = disk.dump_root();
    let (droot, dfirst) = d.disk.dump_root();
    Arc::ptr_eq(&root, &droot) && first < dfirst + d.window.len() && dfirst < first + disk.bytes()
}

/// The configured dump device, if any (one at a time).
static DUMPER: SpinLock<Option<Dumper>> = SpinLock::new(None);

/// Configures `disk` (a disk or a partition) as the dump device, replacing any other
/// (`dumper_insert`, `g_dev_setdumpdev`).
///
/// # Errors
///
/// `EINVAL` for a sector size other than 512; `ENODEV` if the disk's driver has no way to dump;
/// `EBUSY` if the disk is mounted; `ENXIO` if it is gone.
pub fn configure(s: &sched::Sleepable, disk: &Arc<Disk>) -> Result<(), Errno> {
    let Some(window) = disk
        .dump_first()
        .and_then(|first| Window::new(first, disk.bytes(), disk.sector_size()))
    else {
        bus::manager().log(format_args!(
            "{}: not a dump device (a textdump needs 512-byte sectors)",
            disk.name()
        ));
        return Err(Errno::EINVAL);
    };
    if disk.is_gone() {
        return Err(Errno::ENXIO);
    }
    // One device at a time: the old one goes first, which also frees its claim.
    remove(None);
    // A dump writes around the file systems: none may hold any of its bytes.
    let (root, first) = disk.dump_root();
    let end = first + disk.bytes();
    let busy = crate::disk::all().iter().any(|d| {
        let (r, f) = d.dump_root();
        d.is_mounted() && Arc::ptr_eq(&r, &root) && f < end && first < f + d.bytes()
    });
    if busy {
        return Err(Errno::EBUSY);
    }
    let target = disk.dump_target(s).ok_or(Errno::ENODEV)?;
    let claim = disk.claim_for_mount().ok_or(Errno::EBUSY)?;
    let node = target.device();
    let new = Dumper {
        disk: Arc::clone(disk),
        name: String::from(disk.name()),
        window,
        target,
        scratch: vec![0u8; SCRATCH].into_boxed_slice(),
        _claim: claim,
    };
    // The old one is dropped (releasing its claim) after the lock is.
    let old = DUMPER.lock().replace(new);
    if let Some(old) = old {
        release(old);
    }
    bus::manager().set_shutdown_last(node);
    bus::manager().log(format_args!("{}: kernel dumps go here", disk.name()));
    Ok(())
}

/// Removes the dump device, if `name` is it or `name` is `None` (`dumper_remove`).
pub fn remove(name: Option<&str>) {
    let old = {
        let mut g = DUMPER.lock();
        if g.as_ref().is_some_and(|d| name.is_none_or(|n| d.name == n)) {
            g.take()
        } else {
            None
        }
    };
    if let Some(old) = old {
        release(old);
    }
}

/// A dumper that is no more: its controller no longer has to be the last to stop.
fn release(old: Dumper) {
    if let Some(node) = old.target.device() {
        bus::manager().clear_shutdown_last(node);
    }
}

/// Drops the dump device if it is `disk`: the disk was withdrawn or its size changed.
pub(crate) fn forget(disk: &Arc<Disk>, why: &str) {
    let old = {
        let mut g = DUMPER.lock();
        if g.as_ref().is_some_and(|d| Arc::ptr_eq(&d.disk, disk)) {
            g.take()
        } else {
            None
        }
    };
    if let Some(d) = old {
        bus::manager().log(format_args!(
            "{}: no longer the dump device ({why})",
            d.name
        ));
        release(d);
    }
}

/// `kern.shutdown.dumpdevname`: the configured device's name, empty if none.
#[must_use]
pub fn device_name() -> String {
    DUMPER
        .lock()
        .as_ref()
        .map(|d| d.name.clone())
        .unwrap_or_default()
}

/// Runs `f` on the dump device if there is one and nothing holds its lock (a panic's way in: it
/// never waits).
pub fn try_with<R>(f: impl FnOnce(&mut Dumper) -> R) -> Option<R> {
    let mut g = DUMPER.try_lock()?;
    g.as_mut().map(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_turns_offsets_into_sectors_in_one_place() {
        let w = Window::new(1 << 20, 1 << 20, 512).unwrap();
        assert_eq!(w.lba(METADATA, 512), Ok(((1 << 20) + METADATA) / 512));
        assert_eq!(w.lba((1 << 20) - 512, 512), Ok(((2 << 20) - 512) / 512));
        assert_eq!(w.lba(METADATA - 512, 512), Err(DumpError::Bounds));
        assert_eq!(w.lba(1 << 20, 512), Err(DumpError::Bounds));
        assert_eq!(w.lba((1 << 20) - 512, 1024), Err(DumpError::Bounds));
        assert_eq!(w.lba(METADATA + 1, 512), Err(DumpError::Bounds));
        assert_eq!(w.lba(METADATA, 100), Err(DumpError::Bounds));
        assert_eq!(w.lba(u64::MAX - 511, 512), Err(DumpError::Bounds));
        // A window at the very top of the address space cannot overflow into a bad address.
        let top = Window::new(u64::MAX - 1023, 1 << 20, 512).unwrap();
        assert_eq!(top.lba(METADATA, 512), Err(DumpError::Bounds));
    }

    #[test]
    fn only_512_byte_sectors_make_a_window() {
        assert!(Window::new(0, 1 << 20, 512).is_some());
        assert!(Window::new(0, 1 << 20, 4096).is_none());
        assert!(Window::new(100, 1 << 20, 512).is_none());
        assert!(Window::new(0, 0, 512).is_none());
    }
}
