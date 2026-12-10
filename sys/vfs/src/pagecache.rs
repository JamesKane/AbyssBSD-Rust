// SPDX-License-Identifier: BSD-2-Clause
//! File data through a VM object's pages (docs/VFS.md §8.1): the page
//! cache. `read`, `write`, and `mmap` share the object, so a mapping sees
//! a write at once and nothing is cached twice.
//!
//! A file system keeps the size; these move bytes between the caller and
//! the pages. Pages a pager supplies are read on first touch; in an object
//! with no pager (tmpfs), a page never written reads as zeros without
//! being made. Written pages are marked dirty when the object's pages go
//! back to a pager.
//!
//! Each transfer holds the object's I/O guard, so reclaiming never frees a
//! frame being copied. A writer that finds more than [`dirty_limit`] pages
//! dirty in all files writes its own file's back before returning
//! (FreeBSD's dirty-buffer throttling, by file rather than by buffer), so
//! a burst of writes cannot fill memory faster than the disk drains it.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use sched::Sleepable;

use abi::errno::Errno;
use vm::object::{IoGuard, LookupError, Object, PageIndex};

use crate::Uio;

const PAGE: u64 = vm::PAGE_SIZE;
/// [`PAGE`], as an index into a page.
const PAGE_BYTES: usize = 4096;

/// Where in its page byte `at` falls.
fn offset_in_page(at: u64) -> usize {
    usize::try_from(at % PAGE).unwrap_or(0)
}

fn errno(e: LookupError) -> Errno {
    match e {
        LookupError::OutOfMemory => Errno::ENOMEM,
        LookupError::PastEnd | LookupError::Io => Errno::EIO,
    }
}

/// Dirty pages in all files past which writers write back their own.
static DIRTY_LIMIT: AtomicUsize = AtomicUsize::new(8192);

/// The dirty-page limit for writers.
#[must_use]
pub fn dirty_limit() -> usize {
    DIRTY_LIMIT.load(Ordering::Relaxed)
}

/// Sets the dirty-page limit (the kernel sizes it from memory).
pub fn set_dirty_limit(pages: usize) {
    DIRTY_LIMIT.store(pages.max(1), Ordering::Relaxed);
}

/// Clean pages a writer short of memory frees behind itself at a time.
const BEHIND: usize = 256;

/// Waits that free nothing before a writer gives up: as many as a page
/// fault allows, for the daemon may spend several passes aging pages
/// before it frees any.
const WAITS: usize = 20;

/// What waits for the page daemon when a writer finds no page
/// ([`set_memory_waiter`]).
type Waiter = fn(&Sleepable) -> bool;
static WAITER: sync::PreemptLock<Option<Waiter>> = sync::PreemptLock::new(None);

/// Whether free memory is low enough that the page daemon is wanted.
static LOW: sync::PreemptLock<Option<fn() -> bool>> = sync::PreemptLock::new(None);

/// Sets the test for low memory ([`set_memory_waiter`]'s companion).
pub fn set_memory_low(f: fn() -> bool) {
    *LOW.lock() = Some(f);
}

/// Whether free memory is below the first low-memory mark, where a writer
/// waits for the daemon before taking another page (`vm_wait` for a
/// thread that is not the daemon's).
static TIGHT: sync::PreemptLock<Option<fn() -> bool>> = sync::PreemptLock::new(None);

/// Sets the test for tight memory.
pub fn set_memory_tight(f: fn() -> bool) {
    *TIGHT.lock() = Some(f);
}

fn memory_tight() -> bool {
    let f = *TIGHT.lock();
    f.is_some_and(|f| f())
}

fn memory_low() -> bool {
    let f = *LOW.lock();
    f.is_some_and(|f| f())
}

/// Sets the function a writer short of memory waits in: it wakes the page
/// daemon, sleeps until the daemon has finished a pass, and says whether
/// that freed any page (FreeBSD's `vm_wait`).
pub fn set_memory_waiter(f: fn(&Sleepable) -> bool) {
    *WAITER.lock() = Some(f);
}

fn wait_for_memory(s: &Sleepable) -> bool {
    let f = *WAITER.lock();
    f.is_some_and(|f| f(s))
}

/// Runs `alloc` until it gives a page: when it gives none, first frees the
/// file's own clean pages behind `index` (an open file's pages are held by
/// the write in progress, which the page daemon leaves alone, and a file
/// bigger than memory is all of that), then waits for the page daemon, and
/// gives up after [`WAITS`] waits that free nothing.
fn make_room<T>(
    s: &Sleepable,
    object: &Arc<Object>,
    writing: &IoGuard<'_>,
    mut written: Option<&mut Written<'_>>,
    index: PageIndex,
    mut alloc: impl FnMut() -> Option<T>,
) -> Option<T> {
    let mut idle = 0;
    loop {
        // Short of the first mark, a writer holds back until the daemon
        // has caught up, as FreeBSD's does, instead of taking the pages
        // everything else needs (an exec, a fork).
        if memory_tight() {
            if let Some(w) = written.as_deref_mut() {
                w.flush();
            }
            object.drop_clean_behind(writing, index, BEHIND);
            wait_for_memory(s);
        }
        if let Some(t) = alloc() {
            return Some(t);
        }
        // Pages this write has filled and not yet marked dirty are clean
        // to the object: marked first, or they would go with the rest and
        // their bytes with them.
        if let Some(w) = written.as_deref_mut() {
            w.flush();
        }
        object.drop_clean_behind(writing, index, BEHIND);
        if let Some(t) = alloc() {
            return Some(t);
        }
        if wait_for_memory(s) {
            idle = 0;
        } else {
            idle += 1;
            if idle >= WAITS {
                return None;
            }
        }
    }
}

/// A page for a file system that holds its own locks: as the write path
/// does, frees the file's clean pages behind `index` and waits for the page
/// daemon when there is none, and gives up as [`make_room`] does. With the
/// page comes the transfer guard it was got under: the caller keeps it
/// until the page is filled and dirty, and holds no other. While it lasts
/// the file's pages from `index` on are not reclaimed.
pub fn room<'a, T>(
    s: &Sleepable,
    object: &'a Arc<Object>,
    index: PageIndex,
    alloc: impl FnMut() -> Option<T>,
) -> Option<(T, IoGuard<'a>)> {
    // The one guard `drop_clean_behind` takes for the writer's.
    let io = object.io();
    make_room(s, object, &io, None, index, alloc).map(|t| (t, io))
}

/// `object.fill(index)`, waiting for the page daemon as a fault does when
/// there is no page for it (FreeBSD's `vm_page_grab` with `VM_ALLOC_WAITOK`).
fn fill_waiting(s: &Sleepable, object: &Object, index: PageIndex) -> Result<vm::Pfn, Errno> {
    let mut idle = 0;
    loop {
        match object.fill(index) {
            Ok(pfn) => return Ok(pfn),
            Err(LookupError::OutOfMemory) => {
                if wait_for_memory(s) {
                    idle = 0;
                } else {
                    idle += 1;
                    if idle >= WAITS {
                        return Err(Errno::ENOMEM);
                    }
                }
            }
            Err(e) => return Err(errno(e)),
        }
    }
}

/// `object.page_here_or_swapped(index)`, waiting for the page daemon as [`fill_waiting`] does
/// when reading a swapped page back finds no memory.
fn here_waiting(
    s: &Sleepable,
    object: &Object,
    index: PageIndex,
) -> Result<Option<vm::Pfn>, Errno> {
    let mut idle = 0;
    loop {
        match object.page_here_or_swapped(index) {
            Err(LookupError::OutOfMemory) => {
                if wait_for_memory(s) {
                    idle = 0;
                } else {
                    idle += 1;
                    if idle >= WAITS {
                        return Err(Errno::ENOMEM);
                    }
                }
            }
            other => return other.map_err(errno),
        }
    }
}

/// Zeros for holes.
static ZEROS: [u8; PAGE_BYTES] = [0; PAGE_BYTES];

/// Reads from `offset` into `uio`, up to the file's `size`; returns the
/// bytes read (0 at or past the end).
pub fn read(
    s: &Sleepable,
    object: &Object,
    size: u64,
    offset: u64,
    uio: &mut dyn Uio,
) -> Result<usize, Errno> {
    let _io = object.io();
    let mut done = 0;
    let mut at = offset;
    while at < size && uio.resid() > 0 {
        let index = at / PAGE;
        let within = offset_in_page(at);
        let n = (PAGE_BYTES - within)
            .min(uio.resid())
            .min(usize::try_from(size - at).unwrap_or(usize::MAX));
        let page = match here_waiting(s, object, index)? {
            Some(p) => Some(p),
            // A hole in an object with no pager: zeros, made by nobody.
            None if !object.has_pager() => None,
            None => Some(fill_waiting(s, object, index)?),
        };
        let moved = match page {
            Some(pfn) => {
                let mut r = Ok(0);
                object.access(pfn, &mut |p| r = uio.copy_out_page(p.sub(within, n)));
                r?
            }
            None => uio.copy_out(&ZEROS[within..within + n])?,
        };
        done += moved;
        at += moved as u64;
        if moved < n {
            break;
        }
    }
    Ok(done)
}

/// Whole pages a write looks up at once.
const RUN: usize = 16;

/// The pages a write has put bytes in and not yet marked dirty: a run of
/// consecutive ones, marked when another page does not continue it and
/// when this is dropped.
struct Written<'a> {
    object: &'a Object,
    first: PageIndex,
    n: u64,
    /// New pages the write filled, not yet in the object: put there
    /// together, before any is marked.
    new: [(PageIndex, vm::Pfn); RUN],
    new_n: usize,
}

impl Written<'_> {
    /// A new page, filled, for `index`.
    fn made(&mut self, index: PageIndex, pfn: vm::Pfn) {
        if self.new_n == RUN {
            self.settle();
        }
        self.new[self.new_n] = (index, pfn);
        self.new_n += 1;
    }

    /// The new pages into the object.
    fn settle(&mut self) {
        self.object.insert_filled_run(&self.new[..self.new_n]);
        self.new_n = 0;
    }

    /// The run so far into the object, marked dirty.
    fn flush(&mut self) {
        self.settle();
        if self.n != 0 {
            self.object.mark_dirty_run(self.first, self.n);
            self.n = 0;
        }
    }

    fn add(&mut self, index: PageIndex) {
        if self.n != 0 && self.first.checked_add(self.n) != Some(index) {
            self.settle();
            self.object.mark_dirty_run(self.first, self.n);
            self.n = 0;
        }
        if self.n == 0 {
            self.first = index;
        }
        self.n += 1;
    }
}

impl Drop for Written<'_> {
    fn drop(&mut self) {
        self.settle();
        self.object.mark_dirty_run(self.first, self.n);
    }
}

/// Writes `uio` at `offset` into the pages; returns the bytes written. The
/// file system has made room (and will set the size from the result).
pub fn write(
    s: &Sleepable,
    object: &Arc<Object>,
    offset: u64,
    uio: &mut dyn Uio,
) -> Result<usize, Errno> {
    write_fresh(s, object, offset, uio, &|_| false)
}

/// As [`write`], where `fresh` says which pages hold nothing on the disk
/// (past the old end, or in space just allocated): those start from zeros
/// instead of being read, as do pages the write covers whole. A copy that
/// faults partway leaves the rest of such a page zero, as FreeBSD's
/// `ffs_write` clears a buffer it did not read.
pub fn write_fresh(
    s: &Sleepable,
    object: &Arc<Object>,
    offset: u64,
    uio: &mut dyn Uio,
    fresh: &dyn Fn(PageIndex) -> bool,
) -> Result<usize, Errno> {
    let io = object.io();
    let mut done = 0;
    let mut at = offset;
    // The pages written, marked dirty a run at a time: once a call that
    // writes in order, and on every way out.
    let mut dirty = Written {
        object,
        first: 0,
        n: 0,
        new: [(0, vm::Pfn(0)); RUN],
        new_n: 0,
    };
    'pages: while uio.resid() > 0 {
        let index = at / PAGE;
        let within = offset_in_page(at);
        let n = (PAGE_BYTES - within).min(uio.resid());
        if n == PAGE_BYTES {
            // Pages covered whole, a run of them at a time: the ones held
            // are found under one hold of the object's lock.
            let mut held = [None; RUN];
            let run = (uio.resid() / PAGE_BYTES).min(RUN);
            object.pages_for_overwrite(index, &mut held[..run]);
            for (k, held) in (0u64..).zip(&held[..run]) {
                let mut r = Ok(0);
                let moved = if let Some(pfn) = *held {
                    object.access(pfn, &mut |p| r = uio.copy_in_page(p));
                    r?
                } else {
                    // A new page takes the bytes straight, with no zeroing
                    // first (what a fault leaves uncopied reads as zeros).
                    let mut fill = |p: &mut [u8]| {
                        r = uio.copy_in(p);
                        let got = *r.as_ref().unwrap_or(&0);
                        p[got..].fill(0);
                    };
                    let new = make_room(s, object, &io, Some(&mut dirty), index, || {
                        object.alloc_filled(&mut fill)
                    })
                    .ok_or(Errno::ENOMEM)?;
                    // In the object with the run's others, whatever the
                    // copy came to.
                    dirty.made(index + k, new);
                    r?
                };
                dirty.add(index + k);
                done += moved;
                at += moved as u64;
                if moved < PAGE_BYTES {
                    break 'pages;
                }
            }
            continue;
        }
        let mut r = Ok(0);
        let page = |object: &Object| {
            if fresh(index) {
                object.page_for_overwrite(index)
            } else {
                object.page_for_write(index)
            }
        };
        let mut failed = None;
        let pfn = make_room(s, object, &io, Some(&mut dirty), index, || {
            match page(object) {
                Ok(pfn) => {
                    // An earlier try that found no memory is no failure now.
                    failed = None;
                    Some(pfn)
                }
                Err(e) => {
                    failed = Some(e);
                    // Only a page that was not to be had is worth another try.
                    (e != LookupError::OutOfMemory).then_some(vm::Pfn(0))
                }
            }
        });
        let pfn = match (pfn, failed) {
            (Some(pfn), None) => pfn,
            (_, Some(e)) => return Err(errno(e)),
            (None, None) => return Err(Errno::ENOMEM),
        };
        object.access(pfn, &mut |p| r = uio.copy_in_page(p.sub(within, n)));
        let moved = r?;
        dirty.add(index);
        done += moved;
        at += moved as u64;
        if moved < n {
            break;
        }
    }
    drop(dirty);
    // Short of memory, the pages this write has left behind go now, while
    // they are clean, instead of when nothing else can be had (a file
    // bigger than memory would take every page the kernel's own
    // structures need). FreeBSD puts a sequential writer's pages at the
    // head of the inactive queue for the same reason.
    if memory_low() {
        object.drop_clean_behind(&io, at / PAGE, 4 * BEHIND);
    }
    drop(io);
    if vm::object::dirty_total() > dirty_limit() {
        // A failure leaves the pages dirty, for fsync or the syncer to
        // report.
        let _ = object.sync(0, u64::MAX);
    }
    Ok(done)
}

/// The file shrinks or grows from `old` to `new` bytes: pages wholly past
/// the end go, out of its mappings too (`vnode_pager_setsize`; with no map
/// lock held), and the part of the last page past the end is
/// zeroed, so growing again reads zeros.
pub fn resize(s: &Sleepable, object: &Arc<Object>, old: u64, new: u64) {
    if new < old {
        object.truncate(s, new.div_ceil(PAGE));
    }
    let _io = object.io();
    let within = offset_in_page(new.min(old));
    if within != 0
        && let Ok(Some(pfn)) = object.page_here_or_swapped(new.min(old) / PAGE)
    {
        object.forget_synced(new.min(old) / PAGE);
        object.access(pfn, &mut |p| p.from(within).fill(0));
    }
}
