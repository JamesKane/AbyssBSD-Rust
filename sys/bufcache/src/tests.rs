// SPDX-License-Identifier: BSD-2-Clause
//! The buffer cache over a simulated disk that counts its I/O.

extern crate std;

use alloc::sync::Arc;
use alloc::vec::Vec;
use std::sync::Mutex as StdMutex;

use allocwatch::{Watched, watch};

use super::*;

#[global_allocator]
static ALLOCATOR: Watched = Watched;

#[allow(unsafe_code)]
fn s() -> Sleepable {
    // SAFETY: a host test thread may sleep.
    unsafe { Sleepable::assume() }
}

/// A disk in memory: its bytes, and counts of reads, writes, and flushes.
struct Disk {
    bytes: StdMutex<Vec<u8>>,
    reads: AtomicUsize,
    writes: AtomicUsize,
    flushes: AtomicUsize,
    fail_writes: core::sync::atomic::AtomicBool,
}

impl Disk {
    fn new(size: usize) -> Arc<Self> {
        Arc::new(Self {
            bytes: StdMutex::new(alloc::vec![0; size]),
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            flushes: AtomicUsize::new(0),
            fail_writes: core::sync::atomic::AtomicBool::new(false),
        })
    }

    fn at(&self, offset: usize) -> u8 {
        self.bytes.lock().unwrap()[offset]
    }
}

impl BlockDev for Disk {
    fn sector_size(&self) -> u32 {
        512
    }

    fn size(&self) -> u64 {
        self.bytes.lock().unwrap().len() as u64
    }

    fn read(&self, _s: &Sleepable, offset: u64, buf: &mut [u8]) -> Result<(), IoError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let o = usize::try_from(offset).unwrap();
        buf.copy_from_slice(&self.bytes.lock().unwrap()[o..o + buf.len()]);
        Ok(())
    }

    fn write(&self, _s: &Sleepable, offset: u64, buf: &[u8]) -> Result<(), IoError> {
        if self.fail_writes.load(Ordering::Relaxed) {
            return Err(IoError);
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        let o = usize::try_from(offset).unwrap();
        self.bytes.lock().unwrap()[o..o + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&self, _s: &Sleepable) -> Result<(), IoError> {
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// A clock the tests move: one tick per reading.
static CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn clock() -> u64 {
    CLOCK.fetch_add(1, Ordering::Relaxed) + 1
}

fn cache(disk: &Arc<Disk>, limits: Limits) -> BufCache {
    BufCache::new(Arc::clone(disk) as Arc<dyn BlockDev>, limits, clock)
}

#[test]
fn reads_are_cached_and_misaligned_ones_refused() {
    let disk = Disk::new(1 << 20);
    disk.bytes.lock().unwrap()[4096] = 7;
    let c = cache(&disk, Limits::default());
    let s = s();
    assert_eq!(c.read(&s, 4096, 4096, |d| d[0]), Ok(7));
    assert_eq!(c.read(&s, 4096, 4096, |d| d[0]), Ok(7));
    assert_eq!(disk.reads.load(Ordering::Relaxed), 1);
    assert_eq!(c.read(&s, 100, 512, |_| ()), Err(IoError));
    assert_eq!(c.read(&s, 0, 100, |_| ()), Err(IoError));
    assert_eq!(c.read(&s, 1 << 20, 512, |_| ()), Err(IoError));
}

#[test]
fn delayed_writes_wait_for_the_syncer_or_sync() {
    let disk = Disk::new(1 << 20);
    let c = cache(&disk, Limits::default());
    let s = s();
    c.write(&s, 8192, 4096, Fill::Overwrite, WriteMode::Delayed, |d| {
        d[0] = 1
    })
    .unwrap();
    let early = CLOCK.load(Ordering::Relaxed);
    c.write(&s, 16384, 4096, Fill::Read, WriteMode::Delayed, |d| {
        d[0] = 2
    })
    .unwrap();
    assert_eq!(disk.writes.load(Ordering::Relaxed), 0);
    assert_eq!(c.usage().1, 8192);
    // The syncer writes only what is old enough.
    c.write_aged(&s, early).unwrap();
    assert_eq!((disk.at(8192), disk.at(16384)), (1, 0));
    // A synchronous write goes now; sync writes the rest and flushes.
    c.write(&s, 0, 512, Fill::Read, WriteMode::Now, |d| d[0] = 3)
        .unwrap();
    assert_eq!(disk.at(0), 3);
    c.sync(&s).unwrap();
    assert_eq!(disk.at(16384), 2);
    assert_eq!(c.usage().1, 0);
    assert_eq!(disk.flushes.load(Ordering::Relaxed), 1);
}

#[test]
fn a_burst_of_writes_is_throttled() {
    let disk = Disk::new(4 << 20);
    let limits = Limits {
        max: 4 << 20,
        hi_dirty: 64 << 10,
        lo_dirty: 32 << 10,
    };
    let c = cache(&disk, limits);
    let s = s();
    for i in 0..64u64 {
        c.write(
            &s,
            i * 4096,
            4096,
            Fill::Overwrite,
            WriteMode::Delayed,
            |d| d.fill(9),
        )
        .unwrap();
        assert!(
            c.usage().1 <= limits.hi_dirty + 4096,
            "dirty {}",
            c.usage().1
        );
    }
    // The oldest went first.
    assert_eq!(disk.at(0), 9);
}

#[test]
fn clean_idle_buffers_are_evicted_past_the_limit() {
    let disk = Disk::new(4 << 20);
    let limits = Limits {
        max: 16 << 10,
        ..Limits::default()
    };
    let c = cache(&disk, limits);
    let s = s();
    for i in 0..10u64 {
        c.read(&s, i * 4096, 4096, |_| ()).unwrap();
    }
    assert!(c.usage().0 <= 16 << 10, "held {}", c.usage().0);
    // The most recent stay.
    let reads = disk.reads.load(Ordering::Relaxed);
    c.read(&s, 9 * 4096, 4096, |_| ()).unwrap();
    assert_eq!(disk.reads.load(Ordering::Relaxed), reads);
    // A dirty buffer is never evicted.
    c.write(&s, 0, 4096, Fill::Overwrite, WriteMode::Delayed, |d| {
        d[0] = 4
    })
    .unwrap();
    for i in 1..10u64 {
        c.read(&s, i * 4096, 4096, |_| ()).unwrap();
    }
    c.sync(&s).unwrap();
    assert_eq!(disk.at(0), 4);
}

#[test]
fn a_failed_write_stays_dirty() {
    let disk = Disk::new(1 << 20);
    let c = cache(&disk, Limits::default());
    let s = s();
    c.write(&s, 0, 4096, Fill::Overwrite, WriteMode::Delayed, |d| {
        d[0] = 5
    })
    .unwrap();
    disk.fail_writes.store(true, Ordering::Relaxed);
    assert_eq!(c.sync(&s), Err(IoError));
    assert_eq!(c.usage().1, 4096);
    disk.fail_writes.store(false, Ordering::Relaxed);
    c.sync(&s).unwrap();
    assert_eq!(disk.at(0), 5);
}

/// Syncing and trimming a cache of many buffers asks for no block that
/// grows with how many there are, and a failed write is still reported
/// when the writing of many goes on after it.
#[test]
fn many_buffers_make_no_large_request() {
    const MANY: u64 = 20_000;
    const MOST: usize = 64 * 1024;
    let disk = Disk::new(usize::try_from(MANY * 512).unwrap());
    let c = cache(
        &disk,
        Limits {
            max: 1 << 30,
            hi_dirty: 1 << 30,
            lo_dirty: 1 << 29,
        },
    );
    let s = s();
    let dirty = |from: u64| {
        for i in from..MANY {
            c.write(&s, i * 512, 512, Fill::Overwrite, WriteMode::Delayed, |d| {
                d.fill(1);
            })
            .unwrap();
        }
    };
    dirty(0);
    let mut result = Err(IoError);
    let largest = watch(|| result = c.sync(&s));
    assert_eq!(result, Ok(()));
    assert!(largest <= MOST, "sync asked for {largest} bytes");
    assert_eq!(disk.writes.load(Ordering::Relaxed) as u64, MANY);
    assert_eq!(c.usage().1, 0);

    dirty(0);
    disk.fail_writes.store(true, Ordering::Relaxed);
    assert_eq!(c.sync(&s), Err(IoError));
    assert_eq!(c.usage().1 as u64, MANY * 512);
    disk.fail_writes.store(false, Ordering::Relaxed);
    c.sync(&s).unwrap();

    // Past a smaller limit, the next new buffer evicts.
    let c = cache(
        &disk,
        Limits {
            max: usize::try_from(MANY * 512).unwrap() - 4096,
            hi_dirty: 1 << 30,
            lo_dirty: 1 << 29,
        },
    );
    let largest = watch(|| {
        for i in 0..MANY {
            c.read(&s, i * 512, 512, |_| ()).unwrap();
        }
    });
    assert!(largest <= MOST, "trim asked for {largest} bytes");
    assert!(c.usage().0 <= usize::try_from(MANY * 512).unwrap() - 4096);
    // The oldest went; the newest stayed.
    let reads = disk.reads.load(Ordering::Relaxed);
    c.read(&s, (MANY - 1) * 512, 512, |_| ()).unwrap();
    assert_eq!(disk.reads.load(Ordering::Relaxed), reads);
    c.read(&s, 0, 512, |_| ()).unwrap();
    assert_eq!(disk.reads.load(Ordering::Relaxed), reads + 1);
}

#[test]
fn a_new_size_keeps_the_bytes() {
    let disk = Disk::new(1 << 20);
    disk.bytes.lock().unwrap()[20000] = 5;
    let c = cache(&disk, Limits::default());
    let s = s();
    c.write(&s, 0, 4096, Fill::Overwrite, WriteMode::Delayed, |d| {
        d[4000] = 8
    })
    .unwrap();
    // A fragment grown in place: what it held stays, still dirty, and
    // the new tail comes from the disk.
    assert_eq!(c.read(&s, 0, 32768, |d| (d[4000], d[20000])), Ok((8, 5)));
    assert_eq!(disk.at(4000), 0);
    assert_eq!(c.usage(), (32768, 32768));
    c.sync(&s).unwrap();
    assert_eq!(disk.at(4000), 8);
}

/// A hook that rolls back byte 0 of the buffer at 0 while `hold` is set.
struct Holder {
    hold: core::sync::atomic::AtomicBool,
    done: AtomicUsize,
}

impl BufHook for Holder {
    fn start(&self, _s: &Sleepable, offset: u64, bytes: &mut [u8]) -> Option<Vec<u8>> {
        if offset != 0 || !self.hold.load(Ordering::Relaxed) {
            return None;
        }
        let mut copy = bytes.to_vec();
        copy[0] = 0;
        Some(copy)
    }

    fn done(&self, _s: &Sleepable, _offset: u64, ok: bool) {
        assert!(ok);
        self.done.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn rolled_back_writes_stay_dirty() {
    let disk = Disk::new(1 << 20);
    let c = cache(&disk, Limits::default());
    let hook = Arc::new(Holder {
        hold: core::sync::atomic::AtomicBool::new(true),
        done: AtomicUsize::new(0),
    });
    c.set_hook(hook.clone());
    let s = s();
    c.write(&s, 0, 4096, Fill::Overwrite, WriteMode::Delayed, |d| {
        d[0] = 1;
        d[1] = 2;
    })
    .unwrap();
    c.sync(&s).unwrap();
    // The rest went; the rolled-back byte did not, and the buffer is
    // still dirty for it (and nobody sees the rollback).
    assert_eq!((disk.at(0), disk.at(1)), (0, 2));
    assert!(c.any_dirty());
    assert_eq!(c.read(&s, 0, 4096, |d| d[0]), Ok(1));
    hook.hold.store(false, Ordering::Relaxed);
    assert_eq!(c.write_buffer(&s, 0), Ok(true));
    assert_eq!(disk.at(0), 1);
    assert!(!c.any_dirty());
    assert_eq!(hook.done.load(Ordering::Relaxed), 2);
    // A clean buffer is not written again.
    assert_eq!(c.write_buffer(&s, 0), Ok(true));
    assert_eq!(hook.done.load(Ordering::Relaxed), 2);
}

#[test]
fn discarded_buffers_are_never_written() {
    let disk = Disk::new(1 << 20);
    let c = cache(&disk, Limits::default());
    let s = s();
    c.write(&s, 8192, 8192, Fill::Overwrite, WriteMode::Delayed, |d| {
        d.fill(3)
    })
    .unwrap();
    c.write(&s, 32768, 4096, Fill::Overwrite, WriteMode::Delayed, |d| {
        d.fill(4)
    })
    .unwrap();
    // A range that overlaps the first buffer's tail only.
    c.discard(&s, 12288, 4096);
    assert_eq!(c.usage(), (4096, 4096));
    c.sync(&s).unwrap();
    assert_eq!((disk.at(8192), disk.at(32768)), (0, 4));
}

/// A write started, not yet done.
type Queued = (u64, Vec<u8>, Box<dyn FnOnce(bool) + Send>);

/// A disk whose writes finish only when the test says.
struct Slow {
    disk: Arc<Disk>,
    queued: StdMutex<Vec<Queued>>,
}

impl Slow {
    fn finish(&self) {
        let queued = core::mem::take(&mut *self.queued.lock().unwrap());
        for (offset, buf, done) in queued {
            let o = usize::try_from(offset).unwrap();
            self.disk.bytes.lock().unwrap()[o..o + buf.len()].copy_from_slice(&buf);
            done(true);
        }
    }
}

impl BlockDev for Slow {
    fn sector_size(&self) -> u32 {
        512
    }

    fn size(&self) -> u64 {
        self.disk.size()
    }

    fn read(&self, s: &Sleepable, offset: u64, buf: &mut [u8]) -> Result<(), IoError> {
        self.disk.read(s, offset, buf)
    }

    fn write(&self, s: &Sleepable, offset: u64, buf: &[u8]) -> Result<(), IoError> {
        self.disk.write(s, offset, buf)
    }

    fn start_write(
        &self,
        _s: &Sleepable,
        offset: u64,
        buf: Vec<u8>,
        done: Box<dyn FnOnce(bool) + Send>,
    ) {
        self.queued.lock().unwrap().push((offset, buf, done));
    }

    fn flush(&self, s: &Sleepable) -> Result<(), IoError> {
        self.disk.flush(s)
    }
}

#[test]
fn a_buffer_changed_while_written_stays_dirty() {
    let slow = Arc::new(Slow {
        disk: Disk::new(1 << 20),
        queued: StdMutex::new(Vec::new()),
    });
    let limits = Limits {
        max: 1 << 20,
        hi_dirty: 4096,
        lo_dirty: 0,
    };
    let c = BufCache::new(Arc::clone(&slow) as Arc<dyn BlockDev>, limits, clock);
    let s = s();
    let w = |at: u64, v: u8| {
        c.write(&s, at, 4096, Fill::Overwrite, WriteMode::Delayed, |d| {
            d[0] = v
        })
        .unwrap();
    };
    // Past the watermark, both go out in the background, still dirty.
    w(0, 1);
    w(4096, 2);
    assert_eq!(slow.queued.lock().unwrap().len(), 2);
    assert_eq!(c.usage().1, 8192);
    // One changes while its write is under way.
    w(0, 3);
    slow.finish();
    assert_eq!((slow.disk.at(0), slow.disk.at(4096)), (1, 2));
    // The next use finishes both writes: only the changed one is dirty.
    c.read(&s, 8192, 4096, |_| ()).unwrap();
    assert_eq!(c.usage().1, 4096);
    // It goes out again with the next burst.
    w(0, 4);
    w(8192, 5);
    assert_eq!(slow.queued.lock().unwrap().len(), 2);
    slow.finish();
    c.read(&s, 8192, 4096, |_| ()).unwrap();
    assert_eq!((slow.disk.at(0), slow.disk.at(8192)), (4, 5));
    assert_eq!(c.usage().1, 0);
}

/// FreeBSD's values: the X870E's 64 GiB give `vfs.hirunningspace`
/// 27131904 on stock 15.1, and a small machine gets the 1 MiB floor.
#[test]
fn running_space_as_freebsd_sizes_it() {
    let r = crate::running_space(64 << 30);
    assert_eq!(r.hi, 27_131_904);
    assert_eq!(r.lo, 18_087_936);
    assert_eq!(crate::running_space(32 << 20).hi, 1 << 20);
}
