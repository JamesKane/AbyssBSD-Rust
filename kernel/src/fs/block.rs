// SPDX-License-Identifier: BSD-2-Clause
//! A disk as a buffer cache's block device: synchronous transfers that
//! sleep on the request's completion (docs/VFS.md §8.2).

use abi::errno::Errno;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use bufcache::{BlockDev, BufCache, BufHook, IoError, Limits};
use sched::Sleepable;
use sched::lock::{LockClass, Mutex};
use sync::{PreemptLock, SpinLock};
use ufs::softdep::Deps;
use vm::object::IoBuf;

/// A UFS mount's soft-updates tracker: taken with buffers held, after
/// them.
static SOFTDEP: LockClass = LockClass::new("softdep", 390);
/// A UFS mount's journal being written: held with buffers held, across
/// the write of its segments.
static JOURNAL: LockClass = LockClass::new("ufs journal", 385);

/// The soft-updates tracker of a mount, which its buffer cache asks before
/// and after each write.
pub(crate) struct SoftDeps {
    deps: Mutex<Deps>,
    /// File data writes done but not yet told the tracker (byte offset
    /// and length): their completions cannot take its lock, so the next
    /// [`Self::with`] does it for them.
    written: PreemptLock<Vec<(u64, u64)>>,
    any_written: AtomicBool,
    /// The tracker's [`Deps::most`] as its last user left it, for the
    /// limit's check on every operation to read with no lock
    /// (`softdep_excess_items` reads its counts so).
    most: core::sync::atomic::AtomicUsize,
    /// A journal is kept ([`Self::journal_kept`]): writes look for its
    /// records first.
    journal: AtomicBool,
    /// Held across a write of the journal's segments, so that whoever
    /// comes next finds every record made before on the disk.
    journal_io: Mutex<()>,
}

impl SoftDeps {
    pub(crate) fn new(sb: &ufs::Superblock) -> Arc<Self> {
        Arc::new(Self {
            deps: Mutex::new(&SOFTDEP, Deps::new(sb)),
            written: PreemptLock::new(Vec::new()),
            any_written: AtomicBool::new(false),
            most: core::sync::atomic::AtomicUsize::new(0),
            journal: AtomicBool::new(false),
            journal_io: Mutex::new(&JOURNAL, ()),
        })
    }

    /// A journal is kept from now on, or no longer; returns whether one
    /// was.
    pub(crate) fn journal_kept(&self, kept: bool) -> bool {
        self.journal.swap(kept, Ordering::AcqRel)
    }

    /// Whether a journal is kept, as far as this knows.
    pub(crate) fn has_journal(&self) -> bool {
        self.journal.load(Ordering::Acquire)
    }

    /// Writes the journal's records not yet on `disk`, and waits: before
    /// a buffer, or file data, goes out (FreeBSD's `softdep_process_journal`
    /// ahead of each write, `softdep_disk_io_initiation`'s `jwait`). As
    /// FreeBSD by default (`vfs.ffs.softdep_flushcache`), the device is
    /// not asked to flush its cache.
    ///
    /// Records that find no room stay behind: the operation that filled
    /// the journal sets it aside before it returns
    /// (`ufs::Ufs::set_journal_aside`), and what goes out meanwhile
    /// without its record can at worst leak, as with soft updates alone.
    pub(crate) fn flush_journal(&self, s: &Sleepable, disk: &storage::Disk) {
        if !self.journal.load(Ordering::Acquire) {
            return;
        }
        let _io = self.journal_io.lock(s);
        let segments = self.with(s, |d| match d.journal() {
            Some(j) if j.has_pending() => j.take(),
            _ => Vec::new(),
        });
        for (at, bytes) in segments {
            if disk.write(s, at, &bytes).is_err() && !disk.is_gone() {
                kprintln!("ufs: {}: journal write failed", disk.name());
            }
        }
    }

    /// Runs `f` with the tracker locked, first telling it of the data
    /// writes done since.
    pub(crate) fn with<R>(&self, s: &Sleepable, f: impl FnOnce(&mut Deps) -> R) -> R {
        let mut d = self.deps.lock(s);
        // Looked at first, so the common case takes no locked operation.
        if self.any_written.load(Ordering::Relaxed)
            && self.any_written.swap(false, Ordering::Acquire)
        {
            let done = core::mem::take(&mut *self.written.lock());
            for (offset, len) in done {
                d.data_written(offset, len);
            }
        }
        let r = f(&mut d);
        self.most.store(d.most(), Ordering::Relaxed);
        r
    }

    /// Items of the kind the tracker holds most of, as of its last use.
    pub(crate) fn most(&self) -> usize {
        self.most.load(Ordering::Relaxed)
    }

    /// File data at `offset` is written: told the tracker at its next use.
    /// Any context (a write's completion).
    pub(crate) fn note_written(&self, offset: u64, len: u64) {
        self.written.lock().push((offset, len));
        self.any_written.store(true, Ordering::Release);
    }
}

/// A UFS mount's buffer hook: cylinder groups' check-hashes, checked as
/// groups come from the disk and set as they go to it (FreeBSD's
/// `BX_CYLGRP` buffers), and with soft updates, the tracker's rollbacks.
struct UfsHook {
    sb: ufs::Superblock,
    deps: Option<Arc<SoftDeps>>,
    disk: Arc<storage::Disk>,
}

impl BufHook for UfsHook {
    fn filled(&self, _s: &Sleepable, offset: u64, bytes: &[u8]) -> Result<(), IoError> {
        let Some(cg) = self.sb.group_at(offset) else {
            return Ok(());
        };
        ufs::cg::verify(&self.sb, bytes, cg).map_err(|e| {
            kprintln!("ufs: cylinder group {cg}: {e:?}");
            IoError
        })
    }

    fn start(&self, s: &Sleepable, offset: u64, bytes: &mut [u8]) -> Option<Vec<u8>> {
        if self.sb.group_at(offset).is_some() {
            ufs::cg::update_ckhash(&self.sb, bytes);
        }
        let d = self.deps.as_ref()?;
        // No record covers the superblock, which also goes out to set a
        // full journal aside.
        if offset != ufs::sb::SBLOCK {
            d.flush_journal(s, &self.disk);
        }
        d.with(s, |d| d.write_start(offset, bytes))
    }

    fn done(&self, s: &Sleepable, offset: u64, ok: bool) {
        if let Some(d) = &self.deps {
            d.with(s, |d| d.write_done(offset, ok));
        }
    }
}

/// A disk under a buffer cache.
pub(crate) struct DiskBlocks(pub(crate) Arc<storage::Disk>);

impl BlockDev for DiskBlocks {
    fn sector_size(&self) -> u32 {
        self.0.sector_size()
    }

    fn size(&self) -> u64 {
        self.0.bytes()
    }

    fn read(&self, s: &Sleepable, offset: u64, buf: &mut [u8]) -> Result<(), IoError> {
        let data = self.0.read(s, offset, buf.len()).map_err(|_| IoError)?;
        buf.copy_from_slice(&data);
        Ok(())
    }

    fn write(&self, s: &Sleepable, offset: u64, buf: &[u8]) -> Result<(), IoError> {
        self.0.write(s, offset, buf).map_err(|_| IoError)
    }

    fn start_write(
        &self,
        s: &Sleepable,
        offset: u64,
        buf: Vec<u8>,
        done: alloc::boxed::Box<dyn FnOnce(bool) + Send>,
    ) {
        self.0
            .start_write(s, offset, IoBuf::from(buf), move |r| done(r.is_ok()));
    }

    fn flush(&self, s: &Sleepable) -> Result<(), IoError> {
        self.0.flush(s).map_err(|_| IoError)
    }
}

/// A mount's buffer cache limits, sized to memory as FreeBSD sizes its
/// buffer space (`hibufspace`) and dirty buffers (`hidirtybuffers`, a
/// quarter of them; `lodirtybuffers`, half that).
fn limits() -> Limits {
    let memory = crate::mm::phys_stats().managed * addr::PAGE_SIZE;
    let max = usize::try_from(memory / 16)
        .unwrap_or(usize::MAX)
        .max(32 << 20);
    Limits {
        max,
        hi_dirty: max / 4,
        lo_dirty: max / 8,
    }
}

/// A buffer cache over `disk`, its dirty times on the syncer's clock.
pub(crate) fn cache(disk: Arc<storage::Disk>, limits: Limits) -> BufCache {
    BufCache::new(Arc::new(DiskBlocks(disk)), limits, crate::time::now_ns)
}

/// A disk under a file system: metadata through a buffer cache, file data
/// straight to the disk (the page cache holds it).
pub(crate) struct DiskIo {
    /// Held while the file system on the disk is mounted.
    claim: SpinLock<Option<storage::disk::MountClaim>>,
    pub(crate) cache: BufCache,
    pub(crate) disk: Arc<storage::Disk>,
    /// With soft updates (UFS), the tracker its writes report to.
    deps: sync::Once<Arc<SoftDeps>>,
    /// UFS's cylinder-group check-hashes are kept by the cache's hook.
    groups_hashed: AtomicBool,
    /// What runs when I/O fails because the disk is gone (UFS's forced
    /// unmount).
    gone: sync::Once<alloc::boxed::Box<dyn Fn() + Send + Sync>>,
    /// A write started without waiting failed (the syncer looks).
    failed_async: Arc<AtomicBool>,
}

impl DiskIo {
    /// The disk of a file system being mounted: `EBUSY` if it is mounted.
    pub(crate) fn new(disk: Arc<storage::Disk>) -> Result<Self, Errno> {
        let claim = disk.claim_for_mount().ok_or(Errno::EBUSY)?;
        Ok(Self {
            claim: SpinLock::new(Some(claim)),
            cache: cache(Arc::clone(&disk), limits()),
            disk,
            deps: sync::Once::new(),
            groups_hashed: AtomicBool::new(false),
            gone: sync::Once::new(),
            failed_async: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Gives the disk up, at the end of an unmount: another mount may have
    /// it at once, though files a forced unmount left open still hold this
    /// file system (its vnodes are reclaimed by then).
    pub(crate) fn release(&self) {
        let claim = self.claim.lock().take();
        drop(claim);
    }

    /// Whether a write started without waiting has failed.
    pub(crate) fn gone_seen(&self) -> bool {
        self.failed_async.load(Ordering::Acquire)
    }

    /// Runs `f` the first time I/O fails with the disk gone (FreeBSD's
    /// `ffs_fsfail_cleanup` on `ENXIO`); in thread context, so it may
    /// start things but should not wait on the disk.
    pub(crate) fn on_gone(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.gone.set(alloc::boxed::Box::new(f));
    }

    /// Passes `r` on, telling [`Self::on_gone`]'s hook of an error with
    /// the disk gone.
    pub(crate) fn seen<T, E>(&self, r: Result<T, E>) -> Result<T, E> {
        if r.is_err()
            && self.disk.is_gone()
            && let Some(f) = self.gone.get()
        {
            f();
        }
        r
    }

    /// Serves the UFS file system with superblock `sb` from now on: its
    /// groups' check-hashes kept here, and with `deps` (soft updates),
    /// its writes ordered by that tracker.
    pub(crate) fn use_ufs(&self, sb: &ufs::Superblock, deps: Option<&Arc<SoftDeps>>) {
        if let Some(d) = deps {
            // Once, at mount: read on every soft-updates step, unlocked.
            let _ = self.deps.set(Arc::clone(d));
        }
        self.cache.set_hook(Arc::new(UfsHook {
            sb: sb.clone(),
            deps: deps.cloned(),
            disk: Arc::clone(&self.disk),
        }));
        self.groups_hashed.store(true, Ordering::Release);
    }

    /// The soft-updates tracker, if writes go through one.
    pub(crate) fn deps(&self) -> Option<&Arc<SoftDeps>> {
        self.deps.get()
    }

    /// The sector-aligned span covering `[offset, offset + len)`.
    fn span(&self, offset: u64, len: usize) -> (u64, usize) {
        let ss = u64::from(self.disk.sector_size());
        let start = offset - offset % ss;
        let end = (offset + len as u64).next_multiple_of(ss);
        (start, usize::try_from(end - start).unwrap_or(usize::MAX))
    }

    fn read_meta(
        &self,
        s: &Sleepable,
        offset: u64,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<(), IoError> {
        self.cache.read(s, offset, len, |b| f(b))
    }

    fn modify_meta(
        &self,
        s: &Sleepable,
        offset: u64,
        len: usize,
        zero: bool,
        now: bool,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> Result<(), IoError> {
        let fill = if zero {
            bufcache::Fill::Overwrite
        } else {
            bufcache::Fill::Read
        };
        let mode = if now {
            bufcache::WriteMode::Now
        } else {
            bufcache::WriteMode::Delayed
        };
        self.cache.write(s, offset, len, fill, mode, |b| f(b))
    }

    fn read_data(&self, s: &Sleepable, offset: u64, buf: &mut [u8]) -> Result<(), IoError> {
        let (start, len) = self.span(offset, buf.len());
        let data = self.disk.read(s, start, len).map_err(|_| IoError)?;
        let from = usize::try_from(offset - start).unwrap_or(0);
        buf.copy_from_slice(&data[from..from + buf.len()]);
        Ok(())
    }

    /// Writes file data straight to the disk; with soft updates, pointers
    /// to new blocks it fills may go out then.
    pub(crate) fn write_data(
        &self,
        s: &Sleepable,
        offset: u64,
        data: &[u8],
    ) -> Result<(), IoError> {
        let (start, len) = self.span(offset, data.len());
        if let Some(d) = self.deps() {
            d.flush_journal(s, &self.disk);
        }
        if start == offset && len == data.len() {
            self.disk.write(s, offset, data).map_err(|_| IoError)?;
        } else {
            // Partial sectors: read, change, write.
            let mut buf = self.disk.read(s, start, len).map_err(|_| IoError)?;
            let from = usize::try_from(offset - start).unwrap_or(0);
            buf[from..from + data.len()].copy_from_slice(data);
            self.disk.write(s, start, &buf).map_err(|_| IoError)?;
        }
        if let Some(d) = self.deps() {
            let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
            d.with(s, |d| d.data_written(offset, len));
        }
        Ok(())
    }
}

impl DiskIo {
    /// Starts writing file data `parts` (byte offset and bytes, each
    /// sector-aligned) without waiting; once all are done, the tracker is
    /// told (when it went well) and `done` runs with whether it did, in a
    /// completion's context: it must not sleep. Parts not aligned are
    /// given back.
    pub(crate) fn start_write_data(
        &self,
        s: &Sleepable,
        parts: Vec<(u64, IoBuf)>,
        done: impl FnOnce(bool) + Send + 'static,
    ) -> Result<(), Vec<(u64, IoBuf)>> {
        let ss = u64::from(self.disk.sector_size());
        let aligned = |(at, data): &(u64, IoBuf)| {
            at.is_multiple_of(ss) && u64::try_from(data.len()).is_ok_and(|n| n.is_multiple_of(ss))
        };
        if parts.is_empty() || !parts.iter().all(aligned) {
            return Err(parts);
        }
        let extents: Vec<(u64, u64)> = parts
            .iter()
            .map(|(at, data)| (*at, u64::try_from(data.len()).unwrap_or(0)))
            .collect();
        let deps = self.deps().cloned();
        if let Some(d) = &deps {
            d.flush_journal(s, &self.disk);
        }
        let failed = Arc::clone(&self.failed_async);
        // The parts left, whether all went well, and what to run after.
        type Done = alloc::boxed::Box<dyn FnOnce(bool) + Send>;
        let left: Arc<SpinLock<(usize, bool, Option<Done>)>> = Arc::new(SpinLock::new((
            parts.len(),
            true,
            Some(alloc::boxed::Box::new(move |ok: bool| {
                if !ok {
                    failed.store(true, Ordering::Release);
                }
                if ok && let Some(d) = &deps {
                    for &(at, len) in &extents {
                        d.note_written(at, len);
                    }
                }
                done(ok);
            })),
        )));
        for (at, data) in parts {
            let left = Arc::clone(&left);
            self.disk.start_write(s, at, data, move |r| {
                let finish = {
                    let mut l = left.lock();
                    l.0 -= 1;
                    l.1 &= r.is_ok();
                    if l.0 == 0 {
                        l.2.take().map(|f| (f, l.1))
                    } else {
                        None
                    }
                };
                if let Some((f, ok)) = finish {
                    f(ok);
                }
            });
        }
        Ok(())
    }

    /// As [`Self::write_data`] for several parts, whose writes go out
    /// together (a clustered write-back).
    pub(crate) fn write_data_parts(
        &self,
        s: &Sleepable,
        parts: &[(u64, &[u8])],
    ) -> Result<(), IoError> {
        let ss = u64::from(self.disk.sector_size());
        let aligned = |&(at, data): &(u64, &[u8])| {
            at.is_multiple_of(ss) && u64::try_from(data.len()).is_ok_and(|n| n.is_multiple_of(ss))
        };
        if !parts.iter().all(aligned) {
            for &(at, data) in parts {
                self.write_data(s, at, data)?;
            }
            return Ok(());
        }
        if let Some(d) = self.deps() {
            d.flush_journal(s, &self.disk);
        }
        self.disk.write_parts(s, parts).map_err(|_| IoError)?;
        if let Some(d) = self.deps() {
            d.with(s, |d| {
                for &(at, data) in parts {
                    d.data_written(at, u64::try_from(data.len()).unwrap_or(u64::MAX));
                }
            });
        }
        Ok(())
    }
}

impl ufs::BlockIo for DiskIo {
    type Cx = Sleepable;

    fn read(
        &self,
        s: &Sleepable,
        offset: u64,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<(), ufs::Error> {
        self.seen(self.read_meta(s, offset, len, f))
            .map_err(|_| ufs::Error::Io)
    }

    fn modify(
        &self,
        s: &Sleepable,
        offset: u64,
        len: usize,
        fill: ufs::Fill,
        mode: ufs::Mode,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> Result<(), ufs::Error> {
        self.seen(self.modify_meta(
            s,
            offset,
            len,
            fill == ufs::Fill::Zero,
            mode == ufs::Mode::Sync,
            f,
        ))
        .map_err(|_| ufs::Error::Io)
    }

    fn read_data(&self, s: &Sleepable, offset: u64, buf: &mut [u8]) -> Result<(), ufs::Error> {
        self.seen(DiskIo::read_data(self, s, offset, buf))
            .map_err(|_| ufs::Error::Io)
    }

    fn write_data(&self, s: &Sleepable, offset: u64, data: &[u8]) -> Result<(), ufs::Error> {
        self.seen(DiskIo::write_data(self, s, offset, data))
            .map_err(|_| ufs::Error::Io)
    }

    fn forget(&self, s: &Sleepable, offset: u64, len: usize) {
        self.cache.discard(s, offset, len);
    }

    fn flush(&self, s: &Sleepable) -> Result<(), ufs::Error> {
        self.seen(self.cache.sync(s)).map_err(|_| ufs::Error::Io)
    }

    fn deps(&self, s: &Sleepable, f: &mut dyn FnMut(&mut Deps)) -> bool {
        match DiskIo::deps(self) {
            Some(d) => {
                d.with(s, |d| f(d));
                true
            }
            None => false,
        }
    }

    fn hashes_groups(&self) -> bool {
        self.groups_hashed.load(Ordering::Acquire)
    }
}

impl fat::fs::BlockIo for DiskIo {
    type Cx = Sleepable;

    fn read(
        &self,
        s: &Sleepable,
        offset: u64,
        len: usize,
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<(), fat::fs::Error> {
        self.read_meta(s, offset, len, f)
            .map_err(|_| fat::fs::Error::Io)
    }

    fn modify(
        &self,
        s: &Sleepable,
        offset: u64,
        len: usize,
        fill: fat::fs::Fill,
        mode: fat::fs::Mode,
        f: &mut dyn FnMut(&mut [u8]),
    ) -> Result<(), fat::fs::Error> {
        self.modify_meta(
            s,
            offset,
            len,
            fill == fat::fs::Fill::Zero,
            mode == fat::fs::Mode::Sync,
            f,
        )
        .map_err(|_| fat::fs::Error::Io)
    }

    fn write_data(&self, s: &Sleepable, offset: u64, data: &[u8]) -> Result<(), fat::fs::Error> {
        DiskIo::write_data(self, s, offset, data).map_err(|_| fat::fs::Error::Io)
    }

    fn forget(&self, s: &Sleepable, offset: u64, len: usize) {
        self.cache.discard(s, offset, len);
    }

    fn flush(&self, s: &Sleepable) -> Result<(), fat::fs::Error> {
        self.cache.sync(s).map_err(|_| fat::fs::Error::Io)
    }
}
