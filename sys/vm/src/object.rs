// SPDX-License-Identifier: BSD-2-Clause
//! Memory objects: the pages behind a mapping (`vm_object`).
//!
//! An object holds pages by page index. Anonymous memory starts with no
//! pages and gains a zeroed one at its first fault. Copy-on-write stacks
//! objects into shadow chains: a *shadow* holds the pages written since
//! it was made, and finds every other page in its *backing* object, at an
//! offset. A page belongs to exactly one object, which frees it when the
//! object goes away; the page tables only ever map pages of objects that a
//! live map entry reaches.
//!
//! When a backing object is reachable only through its one shadow (the
//! other sharers exited or wrote their own copies), [`Object::collapse`]
//! folds it into the shadow, so chains do not grow with every `fork`.
//!
//! An object may instead have a *pager*, which supplies its pages: a file
//! (FreeBSD's vnode object). Its pages are filled on first touch and kept,
//! shared by every mapping of the file; private mappings shadow it as
//! usual. A pager object has a size, and has no backing object.
//!
//! A pager object may write its pages back (a file on a disk): it tracks
//! which pages are dirty, and [`Object::sync`] writes them. Filling a page
//! may sleep, so a fault never fills under its map lock: [`Object::lookup`]
//! with `fill` false reports [`Found::Fill`], and the caller fills with
//! [`Object::fill`] after letting the lock go, then looks again.
//!
//! Each object has its own spin lock, held for page lookups and inserts.
//! Locks are taken top-down along a chain (shadow before backing), never
//! the other way.
//!
//! Behavior reference: sys/vm/vm_object.c (shadow chains and collapse).

use alloc::boxed::Box;
use alloc::collections::LinkedList;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};
use sched::Sleepable;

use radix::{Entry, RadixMap};
use sync::PreemptLock;

pub mod reserv;

use crate::Pfn;

/// The bytes of a page (or part of one) that others may be changing at
/// the same time: a program through a mapping of the page, a write to
/// the file. They are reached by address alone. No `&[u8]` or `&mut [u8]`
/// to them is ever made, since neither would be true; every method copies
/// through the pointer, and bytes that change during a copy arrive old or
/// new.
#[derive(Clone, Copy)]
pub struct PageBytes<'a> {
    ptr: core::ptr::NonNull<u8>,
    len: usize,
    _page: core::marker::PhantomData<&'a ()>,
}

impl core::fmt::Debug for PageBytes<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "PageBytes({} bytes)", self.len)
    }
}

impl<'a> PageBytes<'a> {
    /// The `len` bytes at `ptr`.
    ///
    /// # Safety
    ///
    /// They are mapped, readable and writable memory for `'a` (a page
    /// that stays allocated), and no Rust reference to them is live in
    /// `'a`. Nothing else is asked about who reads or writes them: a
    /// program may, through its mapping, and so may another holder of
    /// such a value.
    #[must_use]
    pub unsafe fn new(ptr: core::ptr::NonNull<u8>, len: usize) -> Self {
        Self {
            ptr,
            len,
            _page: core::marker::PhantomData,
        }
    }

    /// A buffer of the caller's own, as a page's bytes.
    #[must_use]
    pub fn over(buf: &'a mut [u8]) -> Self {
        Self {
            len: buf.len(),
            ptr: core::ptr::NonNull::from(buf).cast(),
            _page: core::marker::PhantomData,
        }
    }

    /// How many bytes.
    #[must_use]
    pub fn len(self) -> usize {
        self.len
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len == 0
    }

    /// Where they are, for a copy to or from user memory.
    #[must_use]
    pub fn as_ptr(self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// The `n` bytes from `off` on. Panics if they are not within these.
    #[must_use]
    pub fn sub(self, off: usize, n: usize) -> Self {
        assert!(
            off <= self.len && n <= self.len - off,
            "{off}+{n} of {}",
            self.len
        );
        Self {
            // SAFETY: within the bytes, by the check.
            ptr: unsafe { self.ptr.add(off) },
            len: n,
            _page: core::marker::PhantomData,
        }
    }

    /// The bytes from `off` to the end (none if `off` is past it).
    #[must_use]
    pub fn from(self, off: usize) -> Self {
        let off = off.min(self.len);
        self.sub(off, self.len - off)
    }

    /// Fills `dst` from the first `dst.len()` bytes. Panics if there are
    /// fewer.
    pub fn read(self, dst: &mut [u8]) {
        assert!(dst.len() <= self.len, "{} of {}", dst.len(), self.len);
        // SAFETY: `dst.len()` readable bytes (the type), which may be
        // changing: hence the copy that allows it. `dst` is an exclusive
        // slice, which these bytes are never in (`new`'s contract), and
        // it is written through its own pointer.
        unsafe { hal::mem::copy_shared(self.ptr.as_ptr(), dst.as_mut_ptr(), dst.len()) };
    }

    /// Copies `src` over the first `src.len()` bytes. Panics if there are
    /// fewer.
    pub fn write(self, src: &[u8]) {
        assert!(src.len() <= self.len, "{} of {}", src.len(), self.len);
        // SAFETY: `src.len()` writable bytes (the type), in no reference
        // (`new`'s contract, so `src` is other memory), which others may
        // be reading or writing: hence the copy that allows it.
        unsafe { hal::mem::copy_shared(src.as_ptr(), self.ptr.as_ptr(), src.len()) };
    }

    /// Copies `src`'s bytes over the first `src.len()` bytes, ascending
    /// (so `src` may be these bytes or lie above their start; from below,
    /// overlapping, the result is a smear, not an error). Panics if there
    /// are fewer.
    pub fn write_from(self, src: PageBytes<'_>) {
        assert!(src.len <= self.len, "{} of {}", src.len, self.len);
        // SAFETY: `src.len` readable bytes there and as many writable
        // here (the type), none in a reference; if they are the same
        // page the copy is of it onto itself, ascending.
        unsafe { hal::mem::copy_shared(src.ptr.as_ptr(), self.ptr.as_ptr(), src.len) };
    }

    /// The byte at `at`. Panics if there is none.
    #[must_use]
    pub fn byte(self, at: usize) -> u8 {
        let mut b = [0];
        self.sub(at, 1).read(&mut b);
        b[0]
    }

    /// Sets every byte to `byte`.
    pub fn fill(self, byte: u8) {
        // SAFETY: `len` writable bytes (the type), in no reference.
        unsafe { hal::mem::fill_shared(self.ptr.as_ptr(), byte, self.len) };
    }

    /// Appends a copy of the bytes to `out`, which has room for them
    /// (its caller reserved it: nothing is allocated here). Panics if it
    /// has not.
    pub fn append_to(self, out: &mut Vec<u8>) {
        assert!(out.capacity() - out.len() >= self.len, "no room reserved");
        // SAFETY: `len` readable bytes (the type), which may be changing,
        // into the vector's own spare room, checked above; the length
        // grows only after the bytes are written.
        unsafe {
            hal::mem::copy_shared(self.ptr.as_ptr(), out.as_mut_ptr().add(out.len()), self.len);
            out.set_len(out.len() + self.len);
        }
    }
}

/// What objects need from the physical allocator.
///
/// # Safety
/// An object trusts the address [`PageOps::page_ptr`] returns: it reads,
/// zeroes and writes a page through it and lends it to devices as DMA
/// memory. An implementation must return `None` or the address of the
/// whole page `pfn`, the same and valid for reads and writes for as long
/// as the page is allocated (from the `alloc` that returned it to its
/// `free`).
///
/// It frees pages on the strength of [`PageOps::unmap`]: on its return no
/// page table or translation cache of the implementation's reaches any of
/// the frames it was given.
pub unsafe trait PageOps: Sync {
    /// A zeroed page, or `None` when memory is exhausted.
    fn alloc_zeroed(&self) -> Option<Pfn>;
    /// A new page holding a copy of `from`, or `None` when memory is
    /// exhausted.
    fn alloc_copy(&self, from: Pfn) -> Option<Pfn>;
    /// [`reserv::PAGES`] frames in a row, aligned to their number, for a
    /// reservation, held by nothing else: one block, unused, its contents
    /// unspecified, until it is split or released whole. `None` if there is
    /// no such block to be had without making memory short. One that returns
    /// blocks implements the methods below on them.
    fn reserve_block(&self) -> Option<Pfn> {
        None
    }
    /// Where the reservations of the blocks it hands out are kept: the same
    /// table each time, and this memory's alone. [`Self::free`] gives each
    /// page to [`reserv::Table::unclaim`] first, and does as that says.
    fn reservations(&self) -> Option<&reserv::Table> {
        None
    }
    /// Makes the unused reserved frame `pfn` a page, one [`Self::free`]
    /// takes: all of it zeroed, or a copy of all of `from`. Its
    /// [`Self::page_ptr`] holds from here.
    ///
    /// # Safety
    ///
    /// `pfn` is a frame of a block [`Self::reserve_block`] returned, unused:
    /// not released, and not claimed, or freed since it was and taken back
    /// ([`reserv::Table::unclaim`]); no one else knows of it. `from`, if
    /// any, is a live page.
    unsafe fn claim(&self, _pfn: Pfn, _from: Option<Pfn>) {
        unreachable!("a frame claimed that no block handed out");
    }
    /// Takes back the block at `first`, none of whose frames is claimed.
    ///
    /// # Safety
    ///
    /// `first` is a block [`Self::reserve_block`] returned, not split or
    /// released since, with every frame unused and no one else knowing of
    /// it.
    unsafe fn release_block(&self, _first: Pfn) {
        unreachable!("a block released that none handed out");
    }
    /// Makes each frame of the block at `first` one apart, as its
    /// reservation breaks: the claimed ones then pages [`Self::free`] takes,
    /// the unused ones for [`Self::release_reserved`]. Called with the
    /// block's lock held; takes no lock held around it.
    ///
    /// # Safety
    ///
    /// As [`Self::release_block`]'s, but that frames may be claimed; once a
    /// block.
    unsafe fn split_block(&self, _first: Pfn) {
        unreachable!("a block split that none handed out");
    }
    /// Takes back the `count` unused frames from `first` on, of a block
    /// split.
    ///
    /// # Safety
    ///
    /// Unused frames of a block [`Self::split_block`] split, released once,
    /// and neither claimed nor released again.
    unsafe fn release_reserved(&self, _first: Pfn, _count: u64) {
        unreachable!("a frame released that no block handed out");
    }
    /// A new page that `fill` writes (all of it), or `None` when memory is
    /// exhausted.
    fn alloc_filled(&self, fill: &mut dyn FnMut(&mut [u8])) -> Option<Pfn>;
    /// Returns a page that no page table maps any more.
    fn free(&self, pfn: Pfn);
    /// Removes every mapping of `cut`, pages of one object in index order
    /// that are out of it, from every address space, and flushes: they are
    /// to be freed, so on return no page table or translation cache may
    /// reach them. Takes address-space map locks: the caller holds none.
    fn unmap(&self, s: &Sleepable, cut: &[Evicted]);
    /// `2^order` consecutive zeroed pages, the first aligned to the block's
    /// size, each of which is freed alone ([`PageOps::free`]); `None` where
    /// the system has no such block (or no way to make one), and the caller
    /// takes single pages.
    fn alloc_block(&self, _order: u32) -> Option<Pfn> {
        None
    }
    /// Writes back and drops every cache line of page `pfn`, so that it can
    /// be mapped write-combined without a stale line of the direct map
    /// writing over it later. Nothing where the caches are not an issue.
    fn uncache(&self, _pfn: Pfn) {}
    /// Calls `f` with page `pfn`'s contents.
    fn access(&self, pfn: Pfn, f: &mut dyn FnMut(PageBytes<'_>));
    /// Where page `pfn`'s bytes lie for as long as it is allocated (a
    /// direct map), so a device can take them without a copy; `None` if
    /// pages have no such fixed place. What it returns is under the
    /// trait's safety contract.
    fn page_ptr(&self, _pfn: Pfn) -> Option<core::ptr::NonNull<u8>> {
        None
    }
}

/// A pager could not move a page (an I/O error).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PagerError;

/// Where a pager object's pages come from, and where dirty ones go.
pub trait Pager: Send + Sync {
    /// The object's size in pages; a page past it does not exist. Read
    /// under the object's spin lock: it must not sleep or take a lock.
    fn size(&self) -> PageIndex;
    /// Writes page `index`'s contents into `page` (a whole page, zero
    /// past the end of the data). May sleep.
    fn fill(&self, index: PageIndex, page: &mut [u8]) -> Result<(), PagerError>;
    /// The most pages one fill may read (a cluster: FreeBSD's
    /// `MAXPHYS` worth); 1 reads page by page.
    fn max_run(&self) -> PageIndex {
        1
    }
    /// Fills the pages from `index` on into `buf`, whole pages, as many
    /// as it holds (at most [`Self::max_run`], none past the end): one
    /// transfer where the data is contiguous. May sleep.
    fn fill_run(&self, index: PageIndex, buf: &mut [u8]) -> Result<(), PagerError> {
        for (i, page) in (index..).zip(buf.as_chunks_mut::<PAGE_BYTES>().0) {
            self.fill(i, page)?;
        }
        Ok(())
    }
    /// The pages in one of the pager's blocks: a write-back of a long run
    /// ends its pieces on one.
    fn block_pages(&self) -> PageIndex {
        1
    }
    /// Whether pages written through mappings or the page cache go back
    /// to the pager (then the object tracks which are dirty).
    fn writes_back(&self) -> bool {
        false
    }
    /// Writes page `index` back. May sleep.
    fn write_back(&self, _index: PageIndex, _page: &[u8]) -> Result<(), PagerError> {
        Ok(())
    }
    /// Writes the pages from `index` on back, from `buf` (whole pages, at
    /// most [`Self::max_run`]): one transfer where their blocks are
    /// contiguous (a cluster, as FreeBSD's `cluster_write`). May sleep.
    fn write_back_run(&self, index: PageIndex, buf: &[u8]) -> Result<(), PagerError> {
        for (i, page) in (index..).zip(buf.as_chunks::<PAGE_BYTES>().0) {
            self.write_back(i, page)?;
        }
        Ok(())
    }
    /// Starts filling `pages` (fresh, whole pages from `index` on) where
    /// they lie, without waiting: `None` if this pager cannot, or not now.
    /// May sleep.
    fn start_run(
        &self,
        _index: PageIndex,
        _pages: &Arc<FreshPages>,
    ) -> Option<Box<dyn PendingFill>> {
        None
    }
    /// Starts writing back the pages from `index` on, whose contents `buf`
    /// holds (whole pages: the pages themselves, lent, or a copy), without
    /// waiting (FreeBSD's `bawrite`). `Err` gives `buf` back when this
    /// pager cannot, or not now: the caller keeps the pages dirty. A write
    /// that fails later marks its pages dirty again through `object`. May
    /// sleep.
    fn start_write_back_run(
        &self,
        _index: PageIndex,
        buf: IoBuf,
        _object: Weak<Object>,
    ) -> Result<(), IoBuf> {
        Err(buf)
    }
}

/// A fill [`Pager::start_run`] started.
pub trait PendingFill: Send {
    /// Waits for the data to be in the run's `pages`, whole (holes and
    /// what lies past the end zeroed). May sleep.
    fn wait(&mut self, pages: &FreshPages) -> Result<(), PagerError>;
    /// Runs `insert` if the data still stands for what the pager holds
    /// (nothing written or moved since the fill started), keeping it so
    /// until `insert` returns; returns whether it ran. `insert` must not
    /// allocate. May sleep.
    fn commit(&self, insert: &mut dyn FnMut()) -> bool;
}

/// A read-ahead in flight.
struct Ahead {
    index: PageIndex,
    pages: Arc<FreshPages>,
    fill: Box<dyn PendingFill>,
}

/// Read-ahead windows kept in flight beyond the one being used: two of
/// [`Pager::max_run`] (FreeBSD's `vfs.read_max`, 64 blocks of 32 KiB).
const AHEAD: usize = 2;

/// The pages a fault that is not in order reads about itself, as one
/// transfer (`VM_FAULT_READ_DEFAULT`: 16, aligned in the object).
const FAULT_CLUSTER: PageIndex = 16;

/// Why a page lookup found nothing to map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupError {
    /// No memory to fill a pager's page.
    OutOfMemory,
    /// Past the end of a pager object (`SIGBUS`).
    PastEnd,
    /// The pager could not read the page (`SIGBUS`, or `EIO` to a read).
    Io,
}

/// A page index within an object.
pub type PageIndex = u64;

const PAGE_BYTES: usize = 4096;

/// The most pages a write-back takes from an object at a time: one list of
/// them fits a page, and the largest transfer (1 MiB) fits one piece.
const PIECE: PageIndex = 256;

/// Pages dirty in every object, for throttling writers: how many pages
/// have [`Page::dirty`] set, each object's [`Inner::dirty_n`] summed.
static DIRTY: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
extern crate std;

#[cfg(test)]
std::thread_local! {
    /// What this thread has added to [`DIRTY`], less what it has taken
    /// away: a test's own share of a count every test moves.
    static DIRTY_HERE: core::cell::Cell<isize> = const { core::cell::Cell::new(0) };
}

/// What the calling thread has added to the count of dirty pages, less
/// what it has taken away.
#[cfg(test)]
pub(crate) fn dirty_here() -> isize {
    DIRTY_HERE.with(core::cell::Cell::get)
}

/// `n` pages became dirty.
fn dirty_add(n: usize) {
    DIRTY.fetch_add(n, Ordering::Relaxed);
    #[cfg(test)]
    DIRTY_HERE.with(|c| c.set(c.get() + n.cast_signed()));
}

/// `n` dirty pages became clean, or went.
fn dirty_sub(n: usize) {
    DIRTY.fetch_sub(n, Ordering::Relaxed);
    #[cfg(test)]
    DIRTY_HERE.with(|c| c.set(c.get() - n.cast_signed()));
}

/// Where anonymous pages go when memory is short: the device side of the
/// swap pager (`swap_pager.c`'s `swp_pager_getpages`/`putpages` over its
/// blist). The kernel installs it once ([`set_swap_space`]); slots are page
/// numbers of the swap devices together.
pub trait SwapSpace: Send + Sync {
    /// A free slot, or `None` when swap is full or absent.
    fn alloc(&self) -> Option<u64>;
    /// `n` free slots in a row on one device (written in one transfer), the
    /// first one's number, or `None` where there is no such run.
    fn alloc_run(&self, n: usize) -> Option<u64> {
        if n == 1 { self.alloc() } else { None }
    }
    /// Gives `slot` back.
    fn free(&self, slot: u64);
    /// Writes `page` (one page of bytes) to `slot`; may sleep.
    fn write(&self, slot: u64, page: &[u8]) -> Result<(), PagerError>;
    /// Reads `slot` into `page`; may sleep.
    fn read(&self, slot: u64, page: &mut [u8]) -> Result<(), PagerError>;
    /// Reads the slots from `slot` on into `pages`, one each, where they
    /// lie; may sleep. `None` where it cannot, and the caller reads one
    /// page with [`Self::read`].
    fn read_pages(&self, _slot: u64, _pages: &Arc<FreshPages>) -> Option<Result<(), PagerError>> {
        None
    }
    /// Whether a page read back from `slot` may go on holding it (not on a
    /// device being taken away).
    fn may_keep(&self, _slot: u64) -> bool {
        true
    }
}

/// The swap pager's counts (`cnt.v_swapin`, `v_swappgsin`, `v_swapout`,
/// `v_swappgsout`): transfers each way, and the pages they carried.
#[derive(Debug)]
pub struct SwapCounts {
    pub reads: AtomicU64,
    pub pages_read: AtomicU64,
    pub writes: AtomicU64,
    pub pages_written: AtomicU64,
}

pub static SWAP_COUNTS: SwapCounts = SwapCounts {
    reads: AtomicU64::new(0),
    pages_read: AtomicU64::new(0),
    writes: AtomicU64::new(0),
    pages_written: AtomicU64::new(0),
};

/// Counts a transfer of `pages` pages (statistics: nothing orders by it).
fn count_transfer(transfers: &AtomicU64, carried: &AtomicU64, pages: usize) {
    transfers.fetch_add(1, Ordering::Relaxed);
    carried.fetch_add(pages as u64, Ordering::Relaxed);
}

/// Where an object's page is.
enum Whereabouts {
    /// In memory.
    Here(Pfn),
    /// On the swap device, or on its way there: to be had by a fill.
    Away,
    /// The object has none.
    Nowhere,
}

/// A page out on the swap device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Out {
    slot: u64,
    /// Which swap-out put it there, of all there have been: a read that
    /// finds the slot again but another stamp read what is gone.
    stamp: u64,
}

impl Out {
    fn new(slot: u64) -> Self {
        static STAMP: AtomicU64 = AtomicU64::new(0);
        // Relaxed: only unique; the objects' locks order the uses.
        let stamp = STAMP.fetch_add(1, Ordering::Relaxed);
        Self { slot, stamp }
    }
}

/// Pages read back from swap put in under one hold of the object's lock.
const SWAP_BATCH: usize = 32;

/// `VM_FAULT_READ_DEFAULT`: the pages, aligned to as many, a fault out of
/// order reads in together.
const SWAP_CLUSTER: PageIndex = 16;
/// `VM_FAULT_READ_AHEAD_MIN` and `_MAX` (`maxphys` less a page): how far a
/// run of faults in order reads ahead, at first and at most.
const SWAP_AHEAD_MIN: u32 = 7;
const SWAP_AHEAD_MAX: u32 = 255;

static SWAP: PreemptLock<Option<&'static dyn SwapSpace>> = PreemptLock::new(None);

/// Installs the swap space (once, at boot, before any device is added).
pub fn set_swap_space(space: &'static dyn SwapSpace) {
    *SWAP.lock() = Some(space);
}

fn swap_space() -> Option<&'static dyn SwapSpace> {
    *SWAP.lock()
}

/// Every anonymous object (no pager, not a device): what the page daemon
/// looks at to swap pages out. Pruned as [`PAGED`] is.
static ANON: PreemptLock<Vec<Weak<Object>>> = PreemptLock::new(Vec::new());

fn register_anon(o: &Arc<Object>) {
    let mut list = ANON.lock();
    if list.len() >= 64 && list.len().is_power_of_two() {
        list.retain(|w| w.strong_count() > 0);
    }
    list.push(Arc::downgrade(o));
}

/// Every pager object, for reclaiming clean pages. Dead ones are pruned
/// as reclaiming passes and as the list grows: a `Weak` keeps a dead
/// object's allocation, and memory may never run out.
static PAGED: PreemptLock<Vec<Weak<Object>>> = PreemptLock::new(Vec::new());

/// How many objects [`PAGED`] lists, dead ones too.
#[cfg(test)]
pub(crate) fn paged_len() -> usize {
    PAGED.lock().len()
}

/// Pages dirty in all objects together.
#[must_use]
pub fn dirty_total() -> usize {
    DIRTY.load(Ordering::Relaxed)
}

/// What a reclaiming pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// Pages freed.
    pub freed: usize,
    /// Pages looked at (`v_pdpages`'s count), freed or not.
    pub scanned: usize,
}

/// Frees up to `want` clean pages of pager objects nothing maps (only
/// their file system holds them) and nobody is reading or writing
/// through, oldest objects first; returns how many it freed. Never waits
/// for a lock: a caller may hold one. Allocates nothing: it runs when
/// memory has run out.
pub fn reclaim_clean(want: usize) -> usize {
    reclaim_clean_counted(want).freed
}

/// [`reclaim_clean`], also counting the pages it looked at.
pub fn reclaim_clean_counted(want: usize) -> Reclaimed {
    let mut r = Reclaimed::default();
    {
        let Some(mut list) = PAGED.try_lock() else {
            return r;
        };
        list.retain(|w| w.strong_count() > 0);
    }
    // One object at a time, the list's lock let go between them (an
    // object being registered meanwhile only shifts what comes after).
    let mut i = 0;
    while r.freed < want {
        let o = {
            let Some(list) = PAGED.try_lock() else {
                break;
            };
            let Some(w) = list.get(i) else {
                break;
            };
            w.upgrade()
        };
        i += 1;
        if let Some(o) = o {
            let d = o.drop_clean_counted(want - r.freed);
            r.freed += d.freed;
            r.scanned += d.scanned;
        }
    }
    r
}

/// A map entry's or a shadow's hold on an object: an `Arc` that also
/// counts as one mapper of it ([`Object::is_mapped`]), so the page daemon
/// tells an object that page tables may reach from one a file system or a
/// writer merely holds. Cloning it counts again; dropping it counts off.
pub struct Held(Arc<Object>);

impl Held {
    /// Counts `object` mapped by one more.
    #[must_use]
    pub fn new(object: Arc<Object>) -> Self {
        object.mappers.fetch_add(1, Ordering::SeqCst);
        Self(object)
    }
}

impl Clone for Held {
    fn clone(&self) -> Self {
        Self::new(Arc::clone(&self.0))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.mappers.fetch_sub(1, Ordering::SeqCst);
    }
}

impl core::ops::Deref for Held {
    type Target = Arc<Object>;

    fn deref(&self) -> &Arc<Object> {
        &self.0
    }
}

impl core::fmt::Debug for Held {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

/// A clean page of a file that [`take_mapped_clean`] took out of its
/// object while page tables may still map it: the caller removes those
/// mappings, flushes, and then frees it ([`Evicted::free`]).
#[derive(Debug)]
pub struct Evicted {
    /// The object it was in.
    pub object: Arc<Object>,
    /// Its index there.
    pub index: PageIndex,
    /// The frame.
    pub pfn: Pfn,
}

impl Evicted {
    /// Gives the frame back. Only once no page table maps it: the
    /// function is safe, but nothing here checks that, and a frame freed
    /// while mapped is reused under its mapping.
    pub fn free(self) {
        self.object.pages_ops.free(self.pfn);
    }
}

/// Takes up to `want` clean pages out of the file objects that a map entry
/// or shadow reaches (those [`reclaim_clean`] must leave), into `out`:
/// not the pages of an object a transfer is using, nor a written one.
/// The pages are out of their objects, so a fault finds none and reads
/// the file again; what maps them now is the caller's to remove (the
/// page daemon, with the maps' locks; see `kernel/src/mm/pageout.rs`).
/// Never waits for an object's lock.
pub fn take_mapped_clean(want: usize, out: &mut Vec<Evicted>) {
    pick_mapped_clean(want, out, Pick::Take);
}

/// Which clean pages of mapped files [`pick_mapped_clean`] lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    /// Any, taking them out of their objects.
    Take,
    /// Those the daemon aged on an earlier pass (their mappings' referenced
    /// bits were cleared then), where it left them.
    Aged,
    /// Those it has not aged, marking them aged: the caller clears their
    /// mappings' referenced bits now.
    Fresh,
}

/// [`take_mapped_clean`] without taking: lists up to `want` candidates in
/// `out` and leaves the pages where they are, for the caller to age
/// (read and clear the mappings' referenced bits) and then take the cold
/// ones with [`take_chosen`]. Each is a clean page of a mapped file; a
/// [`Evicted`] listed here must not be freed, only handed to
/// [`take_chosen`].
pub fn pick_mapped_clean(want: usize, out: &mut Vec<Evicted>, pick: Pick) {
    {
        let Some(mut list) = PAGED.try_lock() else {
            return;
        };
        list.retain(|w| w.strong_count() > 0);
    }
    let start = out.len();
    let mut i = 0;
    while out.len() - start < want {
        let o = {
            let Some(list) = PAGED.try_lock() else {
                break;
            };
            let Some(w) = list.get(i) else {
                break;
            };
            w.upgrade()
        };
        i += 1;
        if let Some(o) = o {
            o.take_clean_mapped(want - (out.len() - start), out, pick);
        }
    }
}

/// Takes out of their objects those of `chosen` (listed by
/// [`pick_mapped_clean`]) that are still there, still clean, and in an
/// object no transfer is using: the cold ones, after ageing. Returns them
/// to have their mappings removed and be freed.
#[must_use]
pub fn take_chosen(chosen: Vec<Evicted>) -> Vec<Evicted> {
    let mut taken = Vec::with_capacity(chosen.len());
    for e in chosen {
        let ok = {
            let Some(mut inner) = e.object.inner.try_lock() else {
                continue;
            };
            let removable = e.object.is_mapped()
                && e.object.io.load(Ordering::SeqCst) == 0
                && !held(&inner.lent, e.index)
                && inner
                    .pages
                    .get(&e.index)
                    .is_some_and(|p| p.pfn == e.pfn && !p.dirty && !p.mapped_writable);
            if removable {
                inner.pages.remove(&e.index);
                inner.lent.remove(&e.index);
            }
            removable
        };
        if ok {
            taken.push(e);
        }
    }
    taken
}

/// Pages of `used` were referenced since the daemon aged them: they are
/// in use, so aged no more.
pub fn refreshed(used: &[Evicted]) {
    for e in used {
        if let Some(mut inner) = e.object.inner.try_lock()
            && let Some(p) = inner.pages.get_mut(&e.index)
            && p.pfn == e.pfn
        {
            p.aged = false;
        }
    }
}

/// Lists up to `want` pages of anonymous objects for the page daemon to
/// swap out, into `out`: with [`Pick::Fresh`], pages not yet aged, marked
/// aged (the caller clears their mappings' referenced bits now); with
/// [`Pick::Aged`], aged ones, marked as on their way out (nothing may map
/// or write them until [`swap_out_done`]), for the caller to age once more,
/// unmap, write, and finish. Nothing is listed with no swap space.
pub fn pick_anon(want: usize, out: &mut Vec<Evicted>, pick: Pick) {
    if swap_space().is_none() {
        return;
    }
    {
        let Some(mut list) = ANON.try_lock() else {
            return;
        };
        list.retain(|w| w.strong_count() > 0);
    }
    let start = out.len();
    let mut i = 0;
    while out.len() - start < want {
        let o = {
            let Some(list) = ANON.try_lock() else {
                break;
            };
            let Some(w) = list.get(i) else {
                break;
            };
            w.upgrade()
        };
        i += 1;
        if let Some(o) = o {
            o.pick_anon_here(want - (out.len() - start), out, pick);
        }
    }
}

/// Pages of `used` (listed by [`pick_anon`] as aged) were referenced after
/// all: they stay, and are aged no more.
pub fn anon_used(used: &[Evicted]) {
    for e in used {
        // Waited for, not tried: a page left marked as on its way out is
        // waited for by everything that looks it up, for good (a try that
        // lost to a reader of the object did exactly that).
        let mut inner = e.object.inner.lock();
        if let Some(p) = inner.pages.get_mut(&e.index)
            && p.pfn == e.pfn
        {
            p.paging = false;
            p.aged = false;
        }
    }
}

/// Ends the swap-out of `page` (listed by [`pick_anon`] as aged, its
/// mappings gone): with `slot`, the page's contents are on the device, so
/// the page goes and the slot stands for it; with none, the write failed
/// (or the page could not go), and the page stays. Returns whether the
/// frame was freed.
pub fn swap_out_done(page: &Evicted, slot: Option<u64>) -> bool {
    let o = &page.object;
    let mut inner = o.inner.lock();
    let here = inner
        .pages
        .get(&page.index)
        .is_some_and(|p| p.pfn == page.pfn && p.paging);
    match (here, slot) {
        (true, Some(slot)) => {
            inner.pages.remove(&page.index);
            inner.lent.remove(&page.index);
            // Written anew: nothing held from before stays.
            let old = inner.kept.remove(&page.index);
            inner.swapped.insert(page.index, Out::new(slot));
            o.swapped_n.fetch_add(1, Ordering::AcqRel);
            drop(inner);
            if let Some(old) = old {
                o.give_back_copy(old);
            }
            o.pages_ops.free(page.pfn);
            true
        }
        (true, None) => {
            if let Some(p) = inner.pages.get_mut(&page.index) {
                p.paging = false;
            }
            false
        }
        (false, Some(slot)) => {
            drop(inner);
            if let Some(swap) = swap_space() {
                swap.free(slot);
            }
            false
        }
        (false, None) => false,
    }
}

/// Ends the swap-out of `page` (as [`swap_out_done`]) without writing it,
/// where the swap device still holds its contents from before: read back
/// and not written since (a clean page with swap space,
/// `vm_pageout_scan`). Says whether it did; if not, the page is to be
/// written.
pub fn swap_out_clean(page: &Evicted) -> bool {
    let o = &page.object;
    if o.kept_n.load(Ordering::Acquire) == 0 {
        return false;
    }
    let mut inner = o.inner.lock();
    let here = inner
        .pages
        .get(&page.index)
        .is_some_and(|p| p.pfn == page.pfn && p.paging);
    if !here {
        return false;
    }
    let Some(slot) = inner.kept.remove(&page.index) else {
        return false;
    };
    inner.pages.remove(&page.index);
    inner.lent.remove(&page.index);
    inner.swapped.insert(page.index, Out::new(slot));
    o.kept_n.fetch_sub(1, Ordering::AcqRel);
    o.swapped_n.fetch_add(1, Ordering::AcqRel);
    drop(inner);
    o.pages_ops.free(page.pfn);
    true
}

/// Gives back every slot that a page in memory still holds (swap is full:
/// the slots are wanted for pages that have nowhere to go).
pub fn swap_forget_copies() {
    let mut i = 0;
    loop {
        let o = {
            let list = ANON.lock();
            let Some(w) = list.get(i) else {
                return;
            };
            w.upgrade()
        };
        i += 1;
        if let Some(o) = o {
            o.forget_copies(0, PageIndex::MAX, 0..u64::MAX);
        }
    }
}

/// Reads the bytes of `page` for the swap device.
pub fn read_for_swap(page: &Evicted, out: &mut [u8]) {
    assert_eq!(out.len(), PAGE_BYTES, "a page for the swap device");
    page.object.pages_ops.access(page.pfn, &mut |p| p.read(out));
}

/// A swap slot for a page, or `None` when swap is full.
#[must_use]
pub fn swap_slot() -> Option<u64> {
    swap_space()?.alloc()
}

/// `n` slots in a row, or `None`.
#[must_use]
pub fn swap_slot_run(n: usize) -> Option<u64> {
    swap_space()?.alloc_run(n)
}

/// Writes `bytes` (one or more pages) from `slot` on.
pub fn swap_write(slot: u64, bytes: &[u8]) -> Result<(), PagerError> {
    let c = &SWAP_COUNTS;
    count_transfer(&c.writes, &c.pages_written, bytes.len() / PAGE_BYTES);
    swap_space().ok_or(PagerError)?.write(slot, bytes)
}

/// Gives `slot` back.
pub fn swap_free(slot: u64) {
    if let Some(swap) = swap_space() {
        swap.free(slot);
    }
}

/// Reads back every page of anonymous memory whose swap slot lies in
/// `[lo, hi)` (`swapoff`): a device is to be taken away. Fails if a page
/// cannot be read back (no memory, or the device).
pub fn swap_in_range(lo: u64, hi: u64) -> Result<(), PagerError> {
    let mut i = 0;
    loop {
        let o = {
            let list = ANON.lock();
            let Some(w) = list.get(i) else {
                return Ok(());
            };
            w.upgrade()
        };
        i += 1;
        let Some(o) = o else {
            continue;
        };
        loop {
            // A batch of indices at a time, read in with the lock let go.
            let mut batch = [0u64; 64];
            let mut n = 0;
            for (&index, &Out { slot, .. }) in &o.inner.lock().swapped {
                if slot >= lo && slot < hi {
                    batch[n] = index;
                    n += 1;
                    if n == batch.len() {
                        break;
                    }
                }
            }
            if n == 0 {
                // And what pages in memory still hold there. One on its
                // way out may have left with its slot meanwhile.
                o.forget_copies(0, PageIndex::MAX, lo..hi);
                let left = o
                    .inner
                    .lock()
                    .swapped
                    .values()
                    .any(|out| (lo..hi).contains(&out.slot));
                if left {
                    continue;
                }
                break;
            }
            for &index in &batch[..n] {
                o.swap_in(index).map_err(|_| PagerError)?;
            }
        }
    }
}

/// Starts writing back dirty pages of files, oldest objects first, until
/// about `want` pages are under way (the laundry: `vm_pageout_launder`):
/// each file's own dirty pages all at once, as its pager takes them. They
/// are clean from the start of their write, and the page daemon frees
/// them on a later pass. Returns how many it started.
pub fn launder(want: usize) -> usize {
    {
        let Some(mut list) = PAGED.try_lock() else {
            return 0;
        };
        list.retain(|w| w.strong_count() > 0);
    }
    let mut started = 0;
    let mut i = 0;
    while started < want {
        let o = {
            let Some(list) = PAGED.try_lock() else {
                break;
            };
            let Some(w) = list.get(i) else {
                break;
            };
            w.upgrade()
        };
        i += 1;
        if let Some(o) = o {
            let n = o.dirty_pages();
            if n != 0 {
                o.start_sync(0, PageIndex::MAX);
                started += n;
            }
        }
    }
    started
}

/// How many pages [`Object::drop_clean`] takes out under the lock at a
/// time.
const DROP_BATCH: usize = 64;

/// A memory object.
pub struct Object {
    inner: PreemptLock<Inner>,
    /// Woken as a walk of [`Object::sync`] ends, for [`Object::sync_waiting`].
    walked: sched::WaitQueue,
    pages_ops: &'static dyn PageOps,
    /// Only one mapping (possibly clipped into several entries of one map)
    /// reaches this object, so unmapping a range may free its pages
    /// (`OBJ_ONEMAPPING`). Cleared for good once shared.
    one_mapping: AtomicBool,
    pager: Option<Arc<dyn Pager>>,
    /// Page-cache transfers and write-backs under way, which hold page
    /// frames outside the lock: reclaiming leaves the object alone.
    io: AtomicUsize,
    /// Frames in [`Inner::orphans`].
    orphaned: AtomicUsize,
    /// A pager object's file system still holds its reference (see
    /// [`Object::disown`]).
    owned: AtomicBool,
    /// Read-ahead: the page a sequential fill would ask next, and how many
    /// pages the next fill reads.
    ra_next: AtomicU64,
    ra_window: AtomicU64,
    /// The next windows, read ahead while the last is used, in order.
    ahead: PreemptLock<VecDeque<Ahead>>,
    /// A device's memory (`OBJT_DEVICE`): its pages are the device's,
    /// never allocated or freed.
    device: Option<Device>,
    /// How the pages of an object that is not a device's are mapped
    /// (`MemAttr` as a number: 0 write-back, 1 write-combining): set once,
    /// before the first page, for a graphics buffer the engines read
    /// without snooping the processor's caches.
    attr: core::sync::atomic::AtomicU8,
    /// Bytes of shared mappings that may be made writable
    /// (`writemappings`), which a write seal must wait out.
    writemappings: AtomicU64,
    /// Map entries and shadows holding the object ([`Held`]s alive).
    mappers: AtomicUsize,
    /// Pages of it out on the swap device, so that a lookup that finds
    /// none (the usual case) takes no look at the list.
    swapped_n: AtomicUsize,
    /// How many [`Inner::kept`] holds, to skip the lock where none.
    kept_n: AtomicUsize,
    /// Where a fault on a swapped page comes next if they come in order,
    /// and how far the last such one read ahead (`swap_window_at`).
    swap_next: AtomicU64,
    swap_ahead: AtomicU32,
    /// Where [`take_mapped_clean`] looks next in this object, so that
    /// passes take from all of it in turn.
    evict_from: AtomicU64,
    /// Where [`pick_anon`] and [`pick_mapped_clean`] look next for aged
    /// pages to take.
    take_from: AtomicU64,
    /// The colour for reservations (`pg_color`; see [`reserv`]): which
    /// indices start a block, or that none are made.
    color: AtomicU64,
    /// The name its reservations carry, zero until it makes one.
    reserver: AtomicU64,
    /// Pages a mapping may reach (`object->size` of a sized anonymous
    /// object, as POSIX shared memory's); past them a fault is `SIGBUS`.
    limit: AtomicU64,
}

/// How memory is mapped (`vm_memattr_t`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemAttr {
    /// Normal memory, write-back cacheable.
    #[default]
    WriteBack,
    /// Uncached but write-combining (`VM_MEMATTR_WRITE_COMBINING`):
    /// frame buffers.
    WriteCombining,
    /// Device registers: uncached, no speculation or combining
    /// (`VM_MEMATTR_DEVICE`), for a BAR mapped through `/dev/pci`.
    Device,
}

/// A device object's physical pages.
#[derive(Clone, Copy, Debug)]
struct Device {
    base: Pfn,
    /// The first object page index that is the device's (its page `first`
    /// is `base`).
    first: PageIndex,
    pages: PageIndex,
    attr: MemAttr,
}

/// One page of the kernel's own, for writing a page out when there is no
/// memory for a copy of it (as FreeBSD keeps buffers back for its
/// pageout, and a writer sleeps for one): one thread at a time has it,
/// and the others wait.
struct SparePage(());

struct Spare(core::cell::UnsafeCell<[u8; PAGE_BYTES]>);

// SAFETY: the array is reached only through a `SparePage`, of which
// `SPARE_HOLDER` allows one at a time.
unsafe impl Sync for Spare {}

static SPARE: Spare = Spare(core::cell::UnsafeCell::new([0; PAGE_BYTES]));
/// The thread that has the page.
static SPARE_HOLDER: sync::SpinLock<Option<sched::Tid>> = sync::SpinLock::new(None);
static SPARE_FREE: sched::WaitQueue = sched::WaitQueue::new();

impl SparePage {
    /// The page, once no other thread has it. `None` only if this thread
    /// has it already: a pager's write that came back to write pages of
    /// its own (it cannot wait for itself).
    fn take(s: &sched::Sleepable) -> Option<Self> {
        let me = sched::current().tid();
        let mut mine = false;
        SPARE_FREE.wait_until(s, || {
            let mut holder = SPARE_HOLDER.lock();
            match *holder {
                None => {
                    *holder = Some(me);
                    mine = true;
                    true
                }
                Some(t) => t == me,
            }
        });
        mine.then_some(Self(()))
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: this value is the one holder of the page (`take`), and
        // the slice borrows it exclusively.
        unsafe { &mut *SPARE.0.get() }
    }
}

impl Drop for SparePage {
    fn drop(&mut self) {
        *SPARE_HOLDER.lock() = None;
        SPARE_FREE.wake_all();
    }
}

/// A frame cut out of an object ([`Inner::orphans`]).
struct Orphan {
    pfn: Pfn,
    loan: Option<Arc<()>>,
}

/// A transfer through an object's pages: its frames stay put until the
/// guard goes.
#[derive(Debug)]
pub struct IoGuard<'a>(&'a Object);

impl Drop for IoGuard<'_> {
    fn drop(&mut self) {
        if self.0.io.fetch_sub(1, Ordering::SeqCst) == 1
            && self.0.orphaned.load(Ordering::SeqCst) != 0
        {
            self.0.reap_orphans();
        }
    }
}

/// An object's pages lent for a transfer without copying them (FreeBSD's
/// buffer over its pages, `vfs_busy_pages`): while it lasts the object is
/// held, and either it is counted as under I/O, so none of its pages is
/// freed, or (for one page lent for as long as a socket likes,
/// [`Object::lend_page`], FreeBSD's wired page) that page alone is held.
/// A page cut off an object while it is lent, or while another transfer
/// may be reading it, keeps its frame (an orphan, no longer a page of the
/// object) at least that long ([`Inner::orphans`]). A page written meanwhile goes out as it is
/// when the device reads it, and is dirty again for a later write.
pub struct PageRun {
    ranges: Vec<(core::ptr::NonNull<u8>, usize)>,
    object: Arc<Object>,
    /// One page's hold ([`Inner::lent`]); `None` for a run counted in
    /// the object's transfers.
    hold: Option<Arc<()>>,
}

// SAFETY: the ranges are pages of `object`, which the run holds; they are
// reached only by address (a device's transfers, and copies through
// `PageBytes`), which any thread may do.
unsafe impl Send for PageRun {}
// SAFETY: as above; a shared run only lends addresses.
unsafe impl Sync for PageRun {}

impl PageRun {
    /// Bytes in all.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ranges.iter().map(|&(_, n)| n).sum()
    }

    /// Whether it holds no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes of a run that is one range (a page lent by
    /// [`Object::lend_page`], or part of one), by address.
    #[must_use]
    pub fn page_bytes(&self) -> Option<PageBytes<'_>> {
        match self.ranges[..] {
            // SAFETY: `n` bytes of a page of the object this run holds, so
            // the page stays allocated while the run is borrowed; no
            // reference to a page of an object is made (see `PageBytes`).
            [(p, n)] => Some(unsafe { PageBytes::new(p, n) }),
            _ => None,
        }
    }

    /// Bytes `from..from + len` of the run, as a run of their own.
    #[must_use]
    pub fn slice(&self, from: usize, len: usize) -> Self {
        if self.hold.is_none() {
            self.object.io.fetch_add(1, Ordering::SeqCst);
        }
        Self {
            ranges: slice_ranges(&self.ranges, from, len),
            object: Arc::clone(&self.object),
            hold: self.hold.clone(),
        }
    }

    /// The bytes, copied. A page that is written during the copy (the run
    /// does not own it alone) gives old or new bytes; no reference to the
    /// pages is made.
    #[must_use]
    pub fn to_vec(&self) -> Vec<u8> {
        self.try_to_vec().expect("memory for a copy of pages")
    }

    /// [`Self::to_vec`], or `None` with no memory for the copy.
    #[must_use]
    pub fn try_to_vec(&self) -> Option<Vec<u8>> {
        copy_ranges(&self.ranges, self.len())
    }
}

/// The `len` bytes of `ranges`, copied through their addresses, with no
/// reference to memory that the caller may not own alone.
fn copy_ranges(ranges: &[(core::ptr::NonNull<u8>, usize)], len: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    out.try_reserve_exact(len).ok()?;
    let mut done = 0;
    for &(p, n) in ranges {
        assert!(n <= len - done, "ranges longer than their sum");
        // SAFETY: `n` readable bytes of a page the lender of `ranges`
        // holds (see `PageRun` and `FreshSlice`), copied into the spare
        // capacity of `out`, which has room for `n` more by the check
        // above and is a different allocation. The page may be changing:
        // hence the copy that allows it.
        unsafe { hal::mem::copy_shared(p.as_ptr(), out.as_mut_ptr().add(done), n) };
        done += n;
    }
    // SAFETY: the first `done` bytes were written just above, and `done`
    // is at most the capacity.
    unsafe { out.set_len(done) };
    Some(out)
}

impl core::fmt::Debug for PageRun {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "PageRun({} bytes in {} ranges)",
            self.len(),
            self.ranges.len()
        )
    }
}

impl Drop for PageRun {
    fn drop(&mut self) {
        // A page's hold goes with its field, taking no lock: a run may be
        // dropped as a socket's buffer is, with its locks held.
        if self.hold.is_none() {
            self.object.io.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Whether page `index` is lent ([`Object::lend_page`]) to someone still
/// holding it. Asked with the object's lock held, under which alone a hold
/// begins, so that a page found free stays free while it is.
fn held(lent: &alloc::collections::BTreeMap<PageIndex, Arc<()>>, index: PageIndex) -> bool {
    let Some(hold) = lent.get(&index) else {
        return false;
    };
    !loan_over(hold)
}

/// Whether nobody else holds the loan `hold`. If so, what the last holder
/// read of the page comes before whatever follows this.
fn loan_over(hold: &Arc<()>) -> bool {
    if Arc::strong_count(hold) > 1 {
        return false;
    }
    fence(Ordering::Acquire);
    true
}

// SAFETY: each range is part of a page the run's object holds and keeps
// while the run lives.
unsafe impl crate::dma::DmaBuf for PageRun {
    fn ranges(&self) -> usize {
        self.ranges.len()
    }
    fn range(&self, i: usize) -> (*mut u8, usize) {
        let (p, n) = self.ranges[i];
        (p.as_ptr(), n)
    }
    /// Pages of an object: file data only (a payload-only zone, mapped in
    /// place under an IOMMU).
    fn payload_only(&self) -> bool {
        true
    }
}

/// The part `from..from + len` of `ranges` (each within one page).
fn slice_ranges(
    ranges: &[(core::ptr::NonNull<u8>, usize)],
    from: usize,
    len: usize,
) -> Vec<(core::ptr::NonNull<u8>, usize)> {
    let mut out = Vec::new();
    let (mut skip, mut want) = (from, len);
    for &(p, n) in ranges {
        if want == 0 {
            break;
        }
        if skip >= n {
            skip -= n;
            continue;
        }
        let take = (n - skip).min(want);
        // In the same page as `p`, `skip` bytes on.
        out.push((
            core::ptr::NonNull::new(p.as_ptr().wrapping_add(skip)).unwrap_or(p),
            take,
        ));
        want -= take;
        skip = 0;
    }
    out
}

/// Pages allocated for a fill and in no object yet: a device reads into
/// them where they lie (FreeBSD's read cluster over the object's busy
/// pages), and the object takes them after. Those not taken are freed
/// when the last reference goes (a transfer still under way holds one).
pub struct FreshPages {
    pfns: Vec<Pfn>,
    ranges: Vec<(core::ptr::NonNull<u8>, usize)>,
    ops: &'static dyn PageOps,
}

// SAFETY: the pages are allocated to this value alone until it frees or
// gives them up; their bytes are written only by the transfers it lends
// them to, and by `zero` once those are done.
unsafe impl Send for FreshPages {}
// SAFETY: as above; a shared value only lends addresses.
unsafe impl Sync for FreshPages {}

impl FreshPages {
    /// `n` pages from `ops` (their contents left as they are), or `None`
    /// if memory runs out or pages have no fixed place to lend.
    fn alloc(ops: &'static dyn PageOps, n: usize) -> Option<Self> {
        let mut out = Self {
            pfns: Vec::new(),
            ranges: Vec::new(),
            ops,
        };
        out.pfns.try_reserve_exact(n).ok()?;
        out.ranges.try_reserve_exact(n).ok()?;
        for _ in 0..n {
            let pfn = ops.alloc_filled(&mut |_| {})?;
            out.pfns.push(pfn);
            out.ranges.push((ops.page_ptr(pfn)?, PAGE_BYTES));
        }
        Some(out)
    }

    /// Bytes in all.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ranges.len() * PAGE_BYTES
    }

    /// Whether it holds no pages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Bytes `from..from + len`, lent for a transfer.
    #[must_use]
    pub fn slice(self: &Arc<Self>, from: usize, len: usize) -> IoBuf {
        IoBuf::Fresh(FreshSlice {
            ranges: slice_ranges(&self.ranges, from, len),
            _pages: Arc::clone(self),
        })
    }

    /// Zeroes bytes `from..from + len`. No transfer into them may be under
    /// way.
    pub fn zero(&self, from: usize, len: usize) {
        for (p, n) in slice_ranges(&self.ranges, from, len) {
            // SAFETY: `n` bytes of a page this value holds (see the type),
            // which no transfer writes now; a program that has it mapped
            // may, hence the fill that allows it.
            unsafe { hal::mem::fill_shared(p.as_ptr(), 0, n) };
        }
    }

    /// Gives the pages up, in order.
    fn take(&mut self) -> Vec<Pfn> {
        self.ranges.clear();
        core::mem::take(&mut self.pfns)
    }
}

impl Drop for FreshPages {
    fn drop(&mut self) {
        for pfn in self.take() {
            self.ops.free(pfn);
        }
    }
}

impl core::fmt::Debug for FreshPages {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "FreshPages({})", self.pfns.len())
    }
}

/// Part of [`FreshPages`], lent for a transfer.
pub struct FreshSlice {
    ranges: Vec<(core::ptr::NonNull<u8>, usize)>,
    _pages: Arc<FreshPages>,
}

// SAFETY: parts of pages the slice's `FreshPages` holds (see there).
unsafe impl Send for FreshSlice {}
// SAFETY: as above.
unsafe impl Sync for FreshSlice {}

impl FreshSlice {
    fn len(&self) -> usize {
        self.ranges.iter().map(|&(_, n)| n).sum()
    }

    fn to_vec(&self) -> Vec<u8> {
        copy_ranges(&self.ranges, self.len()).expect("memory for a copy of pages")
    }
}

impl core::fmt::Debug for FreshSlice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "FreshSlice({} bytes)", self.len())
    }
}

/// Bytes for a transfer: owned, or an object's pages lent ([`PageRun`]).
#[derive(Debug)]
pub enum IoBuf {
    Owned(Vec<u8>),
    Lent(PageRun),
    /// Pages for a fill, not yet in an object.
    Fresh(FreshSlice),
}

impl Default for IoBuf {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl From<Vec<u8>> for IoBuf {
    fn from(v: Vec<u8>) -> Self {
        Self::Owned(v)
    }
}

impl IoBuf {
    /// Bytes in all.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            Self::Lent(r) => r.len(),
            Self::Fresh(f) => f.len(),
        }
    }

    /// Whether it holds no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes `from..from + len`, as a buffer of their own (a lent run's
    /// pages stay lent; owned bytes are copied).
    #[must_use]
    pub fn slice(&self, from: usize, len: usize) -> Self {
        match self {
            Self::Owned(v) => Self::Owned(v[from..from + len].to_vec()),
            Self::Lent(r) => Self::Lent(r.slice(from, len)),
            Self::Fresh(f) => Self::Fresh(FreshSlice {
                ranges: slice_ranges(&f.ranges, from, len),
                _pages: Arc::clone(&f._pages),
            }),
        }
    }

    /// A copy of its bytes, for a driver that moves them with the CPU.
    #[must_use]
    pub fn to_vec(&self) -> Vec<u8> {
        match self {
            Self::Owned(v) => v.clone(),
            Self::Lent(r) => r.to_vec(),
            Self::Fresh(f) => f.to_vec(),
        }
    }

    /// Fills the buffer where it is with `src`, which is as long as it: a
    /// read's data, put by the CPU into whatever memory it was given for
    /// (pages not to be traded for a copy of them).
    ///
    /// # Panics
    ///
    /// If `src` has another length.
    pub fn copy_from(&mut self, src: &[u8]) {
        assert_eq!(src.len(), self.len(), "a read's length");
        let mut done = 0;
        for i in 0..crate::dma::DmaBuf::ranges(self) {
            let (p, n) = crate::dma::DmaBuf::range(self, i);
            // SAFETY: a `DmaBuf`'s range is `n` bytes, valid while `self`
            // is, and its to fill: `&mut self` is the one use of it, as a
            // device's write by DMA would be.
            unsafe { hal::mem::copy_shared(src[done..done + n].as_ptr(), p, n) };
            done += n;
        }
    }

    /// The bytes, owned (a lent run's copied).
    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Owned(v) => v,
            Self::Lent(r) => r.to_vec(),
            Self::Fresh(f) => f.to_vec(),
        }
    }
}

// SAFETY: an owned vector's bytes, a lent run's (see `PageRun`), or fresh
// pages' (see `FreshPages`).
unsafe impl crate::dma::DmaBuf for IoBuf {
    fn ranges(&self) -> usize {
        match self {
            Self::Owned(v) => v.ranges(),
            Self::Lent(r) => r.ranges(),
            Self::Fresh(f) => f.ranges.len(),
        }
    }
    fn range(&self, i: usize) -> (*mut u8, usize) {
        match self {
            Self::Owned(v) => v.range(i),
            Self::Lent(r) => r.range(i),
            Self::Fresh(f) => {
                let (p, n) = f.ranges[i];
                (p.as_ptr(), n)
            }
        }
    }
    /// A lent run's or fresh pages are object pages (payload only); owned
    /// bytes are the general heap's.
    fn payload_only(&self) -> bool {
        !matches!(self, Self::Owned(_))
    }
}

/// A page an object holds.
#[derive(Clone, Copy, Debug)]
struct Page {
    pfn: Pfn,
    /// The instruction cache holds nothing older than the page's contents
    /// (synced for an executable mapping since it last changed): another
    /// executable mapping needs no sync. Only for pages of objects whose
    /// written pages go back to a pager (files), and only while the page
    /// is clean and the object has no writable shared mapping
    /// (ARCHITECTURE.md §5.2). A page that leaves takes it along.
    synced: bool,
    /// Written since it was last written back (only in objects whose
    /// pager writes back): the page's own state, as `vm_page`'s dirty
    /// bits and a buffer's `B_DELWRI` are, counted in [`Inner::dirty_n`]
    /// and in [`DIRTY`].
    dirty: bool,
    /// A shared mapping has mapped it writable: writing it back leaves it
    /// dirty, since writes through that mapping are not seen (no page
    /// table is searched to take the write right back). Cleared when the
    /// object's last writable shared mapping goes
    /// ([`Object::sub_writemappings`]). Only ever set on a dirty page.
    mapped_writable: bool,
    /// The page daemon cleared its mappings' referenced bits on an earlier
    /// pass: if they are still clear on the next, nothing has used it
    /// since, and it goes (the inactive queue's second look).
    aged: bool,
    /// Being swapped out: its mappings are going and its contents are on
    /// their way to the swap device. Nothing may map or write it; a lookup
    /// waits (`vm_page_busy`).
    paging: bool,
}

impl Page {
    /// A clean page, not synced for execution, that no mapping writes.
    const fn new(pfn: Pfn) -> Self {
        Self {
            pfn,
            synced: false,
            dirty: false,
            mapped_writable: false,
            aged: false,
            paging: false,
        }
    }

    /// A page dirty from the start. Whoever puts it in an object counts
    /// it ([`Inner::dirtied`]).
    #[expect(dead_code, reason = "every page is put in clean and marked after")]
    const fn new_dirty(pfn: Pfn) -> Self {
        Self {
            pfn,
            synced: false,
            dirty: true,
            mapped_writable: false,
            aged: false,
            paging: false,
        }
    }
}

struct Inner {
    pages: RadixMap<Page>,
    /// How many of `pages` are dirty.
    dirty_n: usize,
    /// Every dirty page's index lies in `dirty_lo..dirty_hi`, clean ones'
    /// too: the span only grows while a page is dirty, and is empty again
    /// when none is. A walk for dirty pages looks no further.
    dirty_lo: PageIndex,
    dirty_hi: PageIndex,
    /// What each [`Object::sync`] walking the object has yet to take, under
    /// its number, the oldest first.
    cleaning: Vec<(u64, core::ops::Range<PageIndex>)>,
    /// The next such walk's number.
    walks: u64,
    /// The object this one shadows, and where this one's index 0 falls in
    /// it.
    backing: Option<(Held, PageIndex)>,
    /// The blocks this object has reserved (see [`reserv`]).
    reserved: reserv::Blocks,
    /// Pages swapped out, by index: the swap slot holding each.
    swapped: alloc::collections::BTreeMap<PageIndex, Out>,
    /// Pages in memory, read back from swap and not written since, with
    /// the slot that still holds each: they go out again without a write.
    /// No mapping of such a page may write it, and nothing that hands one
    /// out to be written leaves its entry.
    kept: alloc::collections::BTreeMap<PageIndex, u64>,
    /// The holds of pages lent one at a time ([`Object::lend_page`]), by
    /// index: a page whose hold someone else has a reference to is neither
    /// reclaimed, swapped out nor freed. An entry nobody else holds stays
    /// for the next loan, until its page goes.
    lent: alloc::collections::BTreeMap<PageIndex, Arc<()>>,
    /// Frames of pages cut out of the object while something may still
    /// have been reading them (a loan's hold with each such page): no
    /// longer pages of it. Looked at again when the last guard of a
    /// transfer on the object goes, and freed then if no loan holds them;
    /// all of them go with the object. (A loan's end alone, or a run counted
    /// in `io`, frees none by itself.)
    orphans: LinkedList<Orphan>,
}

impl Inner {
    /// Takes up to `out.len()` swap slots of pages `[start, end)` out of
    /// the list, into `out`, and returns how many (no allocation: it runs
    /// when an exiting process gives memory back).
    fn take_swapped(&mut self, start: PageIndex, end: PageIndex, out: &mut [u64]) -> usize {
        if self.swapped.is_empty() {
            return 0;
        }
        let mut n = 0;
        while n < out.len() {
            let Some((&k, _)) = self.swapped.range(start..end).next() else {
                break;
            };
            if let Some(Out { slot, .. }) = self.swapped.remove(&k) {
                out[n] = slot;
                n += 1;
            }
        }
        n
    }

    /// Whether page `index` is out on the swap device.
    fn is_swapped(&self, index: PageIndex) -> bool {
        !self.swapped.is_empty() && self.swapped.contains_key(&index)
    }

    const fn new(backing: Option<(Held, PageIndex)>) -> Self {
        Self {
            pages: RadixMap::new(),
            dirty_n: 0,
            dirty_lo: 0,
            dirty_hi: 0,
            cleaning: Vec::new(),
            walks: 0,
            backing,
            reserved: reserv::Blocks::new(),
            swapped: alloc::collections::BTreeMap::new(),
            kept: alloc::collections::BTreeMap::new(),
            lent: alloc::collections::BTreeMap::new(),
            orphans: LinkedList::new(),
        }
    }

    /// `n` clean pages, all in `lo..hi`, were just flagged dirty.
    fn dirtied(&mut self, lo: PageIndex, hi: PageIndex, n: usize) {
        if n == 0 {
            return;
        }
        if self.dirty_n == 0 {
            self.dirty_lo = lo;
            self.dirty_hi = hi;
        } else {
            self.dirty_lo = self.dirty_lo.min(lo);
            self.dirty_hi = self.dirty_hi.max(hi);
        }
        self.dirty_n += n;
        dirty_add(n);
    }

    /// `n` dirty pages were just flagged clean, or taken out of `pages`.
    fn cleaned(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        self.dirty_n -= n;
        if self.dirty_n == 0 {
            self.dirty_lo = 0;
            self.dirty_hi = 0;
        }
        dirty_sub(n);
    }

    /// The part of `[start, end)` a dirty page may be in, if any.
    fn dirty_span(&self, start: PageIndex, end: PageIndex) -> Option<core::ops::Range<PageIndex>> {
        if self.dirty_n == 0 {
            return None;
        }
        let lo = start.max(self.dirty_lo);
        let hi = end.min(self.dirty_hi);
        (lo < hi).then_some(lo..hi)
    }

    /// A piece of the dirty pages in `span`, to write back, into `out`
    /// (cleared first, with room for [`PIECE`]): each is clean from now,
    /// unless a shared mapping maps it writable. The piece covers at most
    /// [`PIECE`] pages from its first dirty one, and ends where a block of
    /// `block` pages does if the span goes further. Returns where the next
    /// piece's walk begins (`span.end`: nowhere). As
    /// `vm_object_page_clean`, which walks the object's pages for the dirty
    /// ones, a cluster at a time.
    ///
    /// What older walks in [`Self::cleaning`] have yet to take is theirs
    /// and is passed over; `walk` is this one's number there, or `None` for
    /// one that is not there, to which all of them are older. So one walk
    /// writes a file's pages in order, and its pager allocates their blocks
    /// in order, as `vn_lock` around `vm_object_page_clean` has it; but a
    /// second does not wait for the first, which its own pager may be
    /// inside (out of space).
    fn take_dirty(
        &mut self,
        span: core::ops::Range<PageIndex>,
        walk: Option<u64>,
        block: PageIndex,
        out: &mut Vec<(PageIndex, Pfn)>,
    ) -> PageIndex {
        out.clear();
        let mine = walk.and_then(|n| self.cleaning.iter().position(|c| c.0 == n));
        let older = &self.cleaning[..mine.unwrap_or(self.cleaning.len())];
        let mut open = span;
        while !open.is_empty()
            && let Some((_, theirs)) = older.iter().find(|c| c.1.contains(&open.start))
        {
            open.start = theirs.end.min(open.end);
        }
        for (_, theirs) in older {
            if !theirs.is_empty() && theirs.start > open.start {
                open.end = open.end.min(theirs.start);
            }
        }
        let mut next = open.end;
        let mut cleaned = 0;
        for (i, p) in self.pages.range_mut(open) {
            if i >= next {
                break;
            }
            if p.dirty {
                if out.is_empty() {
                    let full = i.saturating_add(PIECE);
                    let on_block = full - full % block.max(1);
                    next = next.min(if on_block > i { on_block } else { full });
                }
                if !p.mapped_writable {
                    p.dirty = false;
                    cleaned += 1;
                }
                out.push((i, p.pfn));
            }
        }
        self.cleaned(cleaned);
        if let Some(mine) = mine {
            self.cleaning[mine].1.start = next;
        }
        next
    }

    /// No mapping writes any page now. Only dirty pages are held for
    /// one, so this walks no further than their span.
    fn forget_mapped_writes(&mut self) {
        let Some(span) = self.dirty_span(0, PageIndex::MAX) else {
            return;
        };
        for (_, p) in self.pages.range_mut(span) {
            p.mapped_writable = false;
        }
    }

    /// Flags the pages held in `[start, end)` dirty.
    fn redirty(&mut self, start: PageIndex, end: PageIndex) {
        if start >= end {
            return;
        }
        let (mut lo, mut hi, mut added) = (0, 0, 0);
        for (i, p) in self.pages.range_mut(start..end) {
            if !p.dirty {
                p.dirty = true;
                if added == 0 {
                    lo = i;
                }
                hi = i + 1;
                added += 1;
            }
        }
        self.dirtied(lo, hi, added);
    }
}

/// What [`Object::page_filled`] gave.
#[derive(Clone, Copy, Debug)]
pub enum Filled {
    /// A page the object held: the caller writes into it.
    Held(Pfn),
    /// A new page, written by the caller's fill.
    New(Pfn),
}

/// Where a page lookup found the page.
#[derive(Clone, Debug)]
pub enum Found {
    /// In the object asked (the top of the chain): it may be written.
    Top(Pfn),
    /// In an object it shadows: it may only be read until copied up.
    Backing(Pfn),
    /// Nowhere in the chain: the page reads as zeros.
    Absent,
    /// A pager object of the chain should have it but has not read it
    /// yet: fill it (with no map lock held) and look again.
    Fill(Arc<Object>, PageIndex),
}

impl Object {
    /// An empty anonymous object.
    #[must_use]
    pub fn anonymous(ops: &'static dyn PageOps) -> Arc<Self> {
        Arc::new(Self {
            inner: PreemptLock::new(Inner::new(None)),
            walked: sched::WaitQueue::new(),
            pages_ops: ops,
            one_mapping: AtomicBool::new(true),
            writemappings: AtomicU64::new(0),
            color: AtomicU64::new(reserv::NEVER),
            reserver: AtomicU64::new(0),
            limit: AtomicU64::new(u64::MAX),
            evict_from: AtomicU64::new(0),
            take_from: AtomicU64::new(0),
            mappers: AtomicUsize::new(0),
            swapped_n: AtomicUsize::new(0),
            swap_next: AtomicU64::new(PageIndex::MAX),
            swap_ahead: AtomicU32::new(0),
            kept_n: AtomicUsize::new(0),
            pager: None,
            owned: AtomicBool::new(false),
            io: AtomicUsize::new(0),
            orphaned: AtomicUsize::new(0),
            ra_next: AtomicU64::new(0),
            ra_window: AtomicU64::new(1),
            ahead: PreemptLock::new(VecDeque::new()),
            device: None,
            attr: core::sync::atomic::AtomicU8::new(0),
        })
    }

    /// Swappable anonymous memory holding a file (a `tmpfs` file): as
    /// [`Self::process_anonymous`], but taking no reservations, since its
    /// size moves and its pages are filled by writes as much as by faults.
    #[must_use]
    pub fn file_anonymous(ops: &'static dyn PageOps) -> Arc<Self> {
        let o = Self::anonymous(ops);
        register_anon(&o);
        o
    }

    /// `self`, taking reservations as a process's anonymous memory does (a
    /// shared memory object, whose pages fill by faults as well as writes,
    /// and which `ftruncate` takes pages back from).
    #[must_use]
    pub fn reserving(self: Arc<Self>) -> Arc<Self> {
        self.color.store(reserv::UNSET, Ordering::Relaxed);
        self
    }

    /// [`Self::anonymous`] for a process's own memory (`mmap` of anonymous
    /// memory): its pages may go to a swap device, which the kernel's own
    /// anonymous objects (the shared page, tmpfs and shared memory files,
    /// graphics buffers) may not, since the kernel reaches those through
    /// pointers or hands them to devices.
    #[must_use]
    pub fn process_anonymous(ops: &'static dyn PageOps) -> Arc<Self> {
        let o = Self::file_anonymous(ops);
        o.color.store(reserv::UNSET, Ordering::Relaxed);
        o
    }

    /// A device's memory, `pages` pages from `base`, mapped as `attr`
    /// (the device pager's object, `dev_pager_ctor`): shared from the
    /// start, its pages never allocated or freed.
    #[must_use]
    pub fn device(
        ops: &'static dyn PageOps,
        base: Pfn,
        pages: PageIndex,
        attr: MemAttr,
    ) -> Arc<Self> {
        let o = Self::anonymous(ops);
        o.set_shared();
        let mut o = Arc::into_inner(o).unwrap_or_else(|| unreachable!("a new object"));
        o.device = Some(Device {
            base,
            first: 0,
            pages,
            attr,
        });
        Arc::new(o)
    }

    /// A device's memory whose pages are the object's pages `first` to
    /// `first + pages - 1` (a graphics buffer, which sits at a fake file
    /// offset): page `first` is physical page `base`.
    #[must_use]
    pub fn device_at(
        ops: &'static dyn PageOps,
        base: Pfn,
        first: PageIndex,
        pages: PageIndex,
        attr: MemAttr,
    ) -> Arc<Self> {
        let o = Self::anonymous(ops);
        o.set_shared();
        let mut o = Arc::into_inner(o).unwrap_or_else(|| unreachable!("a new object"));
        o.device = Some(Device {
            base,
            first,
            pages,
            attr,
        });
        Arc::new(o)
    }

    /// Whether this is a device's memory.
    #[must_use]
    pub fn is_device(&self) -> bool {
        self.device.is_some()
    }

    /// How its pages are mapped.
    #[must_use]
    pub fn memattr(&self) -> MemAttr {
        match self.device {
            Some(d) => d.attr,
            None => match self.attr.load(Ordering::Acquire) {
                1 => MemAttr::WriteCombining,
                _ => MemAttr::WriteBack,
            },
        }
    }

    /// Maps the pages of this (anonymous) object write-combined, and makes
    /// each page uncached in the processor's caches when it is made
    /// ([`PageOps::uncache`]). Before any page exists.
    pub fn set_write_combining(&self) {
        self.attr.store(1, Ordering::Release);
    }

    /// Makes the pages `first .. first + pages` of this (anonymous) object
    /// now, as runs of consecutive frames aligned to their size, the largest
    /// that fit (up to `max_order`, as 2^order pages) where the object's
    /// pages are the aligned ones (counted from page `base`, where the
    /// buffer starts), so a device's page tables can map them as large
    /// pages. Pages the object holds already stay; where no block can
    /// be had the pages are left to be made one at a time when touched.
    pub fn populate_runs(&self, first: PageIndex, pages: u64, max_order: u32, base: PageIndex) {
        if self.device.is_some() {
            return;
        }
        let end = first + pages;
        let mut at = first;
        while at < end {
            if self.resident_page(at).is_some() {
                at += 1;
                continue;
            }
            // The largest aligned block of absent pages from here.
            let mut order = max_order;
            while order > 0 {
                let n = 1u64 << order;
                if (at - base).is_multiple_of(n)
                    && at + n <= end
                    && (0..n).all(|k| self.resident_page(at + k).is_none())
                {
                    break;
                }
                order -= 1;
            }
            // A smaller block where there is no block of that size.
            let block = loop {
                if let Some(base) = self.pages_ops.alloc_block(order) {
                    break Some(base);
                }
                if order == 0 {
                    break None;
                }
                order -= 1;
            };
            let Some(base) = block else {
                // No block at all (or none to make): single pages, when
                // touched.
                at += 1;
                continue;
            };
            let n = 1u64 << order;
            for k in 0..n {
                let pfn = Pfn(base.0 + k);
                if self.attr.load(Ordering::Acquire) != 0 {
                    self.pages_ops.uncache(pfn);
                }
                let held = {
                    let mut inner = self.inner.lock();
                    // A page out on the swap device is not a hole.
                    if inner.is_swapped(at + k) {
                        drop(inner);
                        self.pages_ops.free(pfn);
                        continue;
                    }
                    match inner.pages.entry(at + k) {
                        Entry::Vacant(e) => {
                            e.insert(Page::new(pfn));
                            false
                        }
                        Entry::Occupied(_) => true,
                    }
                };
                if held {
                    self.pages_ops.free(pfn);
                }
            }
            at += n;
        }
    }

    /// Takes page `pfn` of this object out of the processor's caches, and
    /// writes back what they held: before another reader of the page than
    /// the processor's write-combined mappings looks at it, or after the
    /// processor wrote it through the direct map.
    pub fn uncache_page(&self, pfn: Pfn) {
        self.pages_ops.uncache(pfn);
    }

    /// A device object's page `index`.
    fn device_page(d: Device, index: PageIndex) -> Result<Pfn, LookupError> {
        if index >= d.first && index - d.first < d.pages {
            Ok(Pfn(d.base.0 + (index - d.first)))
        } else {
            Err(LookupError::PastEnd)
        }
    }

    /// An empty object shadowing `backing` from page `offset` on.
    #[must_use]
    pub fn shadow(backing: Arc<Self>, offset: PageIndex) -> Arc<Self> {
        let ops = backing.pages_ops;
        let o = Arc::new(Self {
            inner: PreemptLock::new(Inner::new(Some((Held::new(backing), offset)))),
            walked: sched::WaitQueue::new(),
            pages_ops: ops,
            one_mapping: AtomicBool::new(true),
            writemappings: AtomicU64::new(0),
            color: AtomicU64::new(reserv::UNSET),
            reserver: AtomicU64::new(0),
            limit: AtomicU64::new(u64::MAX),
            evict_from: AtomicU64::new(0),
            take_from: AtomicU64::new(0),
            mappers: AtomicUsize::new(0),
            swapped_n: AtomicUsize::new(0),
            swap_next: AtomicU64::new(PageIndex::MAX),
            swap_ahead: AtomicU32::new(0),
            kept_n: AtomicUsize::new(0),
            pager: None,
            owned: AtomicBool::new(false),
            io: AtomicUsize::new(0),
            orphaned: AtomicUsize::new(0),
            ra_next: AtomicU64::new(0),
            ra_window: AtomicU64::new(1),
            ahead: PreemptLock::new(VecDeque::new()),
            device: None,
            attr: core::sync::atomic::AtomicU8::new(0),
        });
        register_anon(&o);
        o
    }

    /// An object whose pages `pager` supplies. It counts as shared from
    /// the start: unmapping never frees its pages, which stay cached.
    ///
    /// Its file system holds a reference until it calls [`Self::disown`]
    /// (when the file's vnode goes): knowing which reference is the file
    /// system's is how [`reclaim_clean`] tells an object nothing maps.
    #[must_use]
    pub fn with_pager(ops: &'static dyn PageOps, pager: Arc<dyn Pager>) -> Arc<Self> {
        let o = Arc::new(Self {
            inner: PreemptLock::new(Inner::new(None)),
            walked: sched::WaitQueue::new(),
            pages_ops: ops,
            one_mapping: AtomicBool::new(false),
            writemappings: AtomicU64::new(0),
            color: AtomicU64::new(reserv::NEVER),
            reserver: AtomicU64::new(0),
            limit: AtomicU64::new(u64::MAX),
            evict_from: AtomicU64::new(0),
            take_from: AtomicU64::new(0),
            mappers: AtomicUsize::new(0),
            swapped_n: AtomicUsize::new(0),
            swap_next: AtomicU64::new(PageIndex::MAX),
            swap_ahead: AtomicU32::new(0),
            kept_n: AtomicUsize::new(0),
            pager: Some(pager),
            owned: AtomicBool::new(true),
            io: AtomicUsize::new(0),
            orphaned: AtomicUsize::new(0),
            ra_next: AtomicU64::new(0),
            ra_window: AtomicU64::new(1),
            ahead: PreemptLock::new(VecDeque::new()),
            device: None,
            attr: core::sync::atomic::AtomicU8::new(0),
        });
        let mut list = PAGED.lock();
        if list.len() >= 64 && list.len().is_power_of_two() {
            list.retain(|w| w.strong_count() > 0);
        }
        list.push(Arc::downgrade(&o));
        drop(list);
        o
    }

    /// Holds this object's page frames in place for a transfer through
    /// them (see [`reclaim_clean`]): take it before looking pages up.
    pub fn io(&self) -> IoGuard<'_> {
        self.io.fetch_add(1, Ordering::SeqCst);
        IoGuard(self)
    }

    /// The file system lets go of its reference (it drops it next): any
    /// reference left is a mapping's or a shadow's.
    pub fn disown(&self) {
        self.owned.store(false, Ordering::SeqCst);
    }

    /// Frees up to `want` of this object's clean pages, if nothing maps it
    /// and no transfer is under way. `self` is a reference of the caller's
    /// own, beside the file system's if it has not disowned the object.
    pub fn drop_clean(self: &Arc<Self>, want: usize) -> usize {
        self.drop_clean_counted(want).freed
    }

    /// [`Object::drop_clean`], also counting the pages it looked at.
    pub(crate) fn drop_clean_counted(self: &Arc<Self>, want: usize) -> Reclaimed {
        self.drop_clean_in(want, PageIndex::MAX, 0)
    }

    /// Frees up to `want` clean pages below index `below` of an object the
    /// caller is itself writing, as [`Self::drop_clean`] frees an idle
    /// one's: `writing` is the caller's transfer guard, the only one, and
    /// that transfer works only on pages from `below` on. For a writer that finds no page for the
    /// next one, which would otherwise leave all it wrote before unfreeable
    /// until it returns.
    pub fn drop_clean_behind(
        self: &Arc<Self>,
        writing: &IoGuard<'_>,
        below: PageIndex,
        want: usize,
    ) -> usize {
        assert!(
            core::ptr::eq(writing.0, Arc::as_ptr(self)),
            "another object's guard"
        );
        // Only a file's pages have a copy to read again.
        if self.pager.is_none() {
            return 0;
        }
        self.drop_clean_in(want, below, 1).freed
    }

    /// [`Self::drop_clean_counted`] for the pages below `below`, with
    /// `io_held` transfers (the caller's) under way.
    fn drop_clean_in(self: &Arc<Self>, want: usize, below: PageIndex, io_held: usize) -> Reclaimed {
        let mut r = Reclaimed::default();
        // Where the next batch looks from: each page is looked at once,
        // however many batches it takes.
        let mut from: PageIndex = 0;
        // In batches, without allocating, each freed with the lock let go.
        while r.freed < want {
            let mut batch = [(0, Pfn(0)); DROP_BATCH];
            let mut k = 0;
            let mut more = false;
            {
                let Some(mut inner) = self.inner.try_lock() else {
                    break;
                };
                // No map entry or shadow reaches it, and a new one finds the
                // pages gone when it looks (under this lock). A transfer
                // takes its guard before it looks.
                if self.is_mapped() || self.io.load(Ordering::SeqCst) != io_held {
                    break;
                }
                let Inner { pages, lent, .. } = &mut *inner;
                let room = DROP_BATCH.min(want - r.freed);
                for (i, &Page { pfn, dirty, .. }) in pages.range(from..below) {
                    r.scanned += 1;
                    if !dirty && !held(lent, i) {
                        batch[k] = (i, pfn);
                        k += 1;
                    }
                    match i.checked_add(1) {
                        Some(next) if k < room => from = next,
                        Some(next) => {
                            from = next;
                            more = true;
                            break;
                        }
                        None => break,
                    }
                }
                for &(i, _) in &batch[..k] {
                    pages.remove(&i);
                    lent.remove(&i);
                }
            }
            for &(_, pfn) in &batch[..k] {
                self.pages_ops.free(pfn);
            }
            r.freed += k;
            if !more {
                break;
            }
        }
        r
    }

    /// Whether a map entry or a shadow holds the object, so that a page
    /// table may map its pages.
    #[must_use]
    pub fn is_mapped(&self) -> bool {
        self.mappers.load(Ordering::SeqCst) != 0
    }

    /// Whether more than one map entry or shadow holds the object, so
    /// that another mapping than the caller's may reach its pages (the
    /// opposite of FreeBSD's `OBJ_ONEMAPPING`).
    #[must_use]
    pub fn has_other_mappers(&self) -> bool {
        self.mappers.load(Ordering::SeqCst) > 1
    }

    /// [`take_mapped_clean`] for this object, if it is mapped.
    fn take_clean_mapped(self: &Arc<Self>, want: usize, out: &mut Vec<Evicted>, pick: Pick) {
        let Some(mut inner) = self.inner.try_lock() else {
            return;
        };
        // A map entry or a shadow holds it: the case here; `drop_clean`
        // has the rest.
        if !self.is_mapped() || self.io.load(Ordering::SeqCst) != 0 {
            return;
        }
        // As `pick_anon_here`: taking goes on behind the aging, each from
        // where its own last look ended.
        let cursor = match pick {
            Pick::Aged => &self.take_from,
            _ => &self.evict_from,
        };
        let from = cursor.load(Ordering::Relaxed);
        let mut picked = Vec::new();
        // From where the last pass stopped to the end, then from the start.
        for range in [from..PageIndex::MAX, 0..from] {
            for (i, p) in inner.pages.range(range) {
                if picked.len() == want {
                    break;
                }
                let wanted = match pick {
                    Pick::Take => true,
                    Pick::Aged => p.aged,
                    Pick::Fresh => !p.aged,
                };
                if wanted && !p.dirty && !p.mapped_writable && !held(&inner.lent, i) {
                    picked.push(i);
                }
            }
        }
        if let Some(&last) = picked.last() {
            cursor.store(last.saturating_add(1), Ordering::Relaxed);
        }
        for i in picked {
            let Some(pfn) = inner.pages.get(&i).map(|p| p.pfn) else {
                continue;
            };
            match pick {
                Pick::Take => {
                    inner.pages.remove(&i);
                    inner.lent.remove(&i);
                }
                Pick::Fresh => {
                    if let Some(p) = inner.pages.get_mut(&i) {
                        p.aged = true;
                    }
                }
                Pick::Aged => {}
            }
            out.push(Evicted {
                object: Arc::clone(self),
                index: i,
                pfn,
            });
        }
    }

    /// [`pick_anon`] for this object.
    fn pick_anon_here(self: &Arc<Self>, want: usize, out: &mut Vec<Evicted>, pick: Pick) {
        let Some(mut inner) = self.inner.try_lock() else {
            return;
        };
        if self.io.load(Ordering::SeqCst) != 0 {
            return;
        }
        // Each look goes on from where its own last one ended: pages are
        // taken in the order they were aged, behind the aging. (Taking
        // from where aging stands walked the whole object for each batch.)
        let cursor = match pick {
            Pick::Aged => &self.take_from,
            _ => &self.evict_from,
        };
        let from = cursor.load(Ordering::Relaxed);
        let mut picked = Vec::new();
        for range in [from..PageIndex::MAX, 0..from] {
            for (i, p) in inner.pages.range(range) {
                if picked.len() == want {
                    break;
                }
                let wanted = match pick {
                    Pick::Aged => p.aged,
                    _ => !p.aged,
                };
                if wanted && !p.paging && !held(&inner.lent, i) {
                    picked.push(i);
                }
            }
        }
        if let Some(&last) = picked.last() {
            cursor.store(last.saturating_add(1), Ordering::Relaxed);
        }
        for i in picked {
            let Some(p) = inner.pages.get_mut(&i) else {
                continue;
            };
            match pick {
                Pick::Aged => p.paging = true,
                _ => p.aged = true,
            }
            out.push(Evicted {
                object: Arc::clone(self),
                index: i,
                pfn: p.pfn,
            });
        }
    }

    /// Where page `index` of this anonymous object is, in one look.
    fn whereabouts(&self, index: PageIndex) -> Whereabouts {
        let inner = self.inner.lock();
        match inner.pages.get(&index) {
            Some(&Page {
                pfn, paging: false, ..
            }) => Whereabouts::Here(pfn),
            Some(_) => Whereabouts::Away,
            None if inner.is_swapped(index) => Whereabouts::Away,
            None => Whereabouts::Nowhere,
        }
    }

    /// Gives back the swap slots of pages `[start, end)` (a batch at a
    /// time, with no allocation).
    fn drop_swapped(&self, start: PageIndex, end: PageIndex) {
        // What is out first: then no page of the range can be read back
        // and come to hold a slot behind the second step.
        while self.swapped_n.load(Ordering::Acquire) != 0 {
            let mut batch = [0u64; 64];
            let n = self.inner.lock().take_swapped(start, end, &mut batch);
            if n == 0 {
                break;
            }
            self.release_slots(&batch[..n]);
        }
        self.forget_copies(start, end, 0..u64::MAX);
    }

    /// Gives swap `slots` back.
    fn release_slots(&self, slots: &[u64]) {
        if slots.is_empty() {
            return;
        }
        self.swapped_n.fetch_sub(slots.len(), Ordering::AcqRel);
        if let Some(swap) = swap_space() {
            for &slot in slots {
                swap.free(slot);
            }
        }
    }

    /// Gives back the swap slots in `slots` that pages `[start, end)`,
    /// here in memory, still hold: they may be written, or the slots are
    /// wanted.
    fn forget_copies(&self, start: PageIndex, end: PageIndex, slots: core::ops::Range<u64>) {
        if self.kept_n.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut from = start;
        loop {
            let mut batch = [(0, 0); SWAP_BATCH];
            let mut n = 0;
            {
                let mut inner = self.inner.lock();
                for (&i, &slot) in inner.kept.range(from..end) {
                    if slots.contains(&slot) {
                        batch[n] = (i, slot);
                        n += 1;
                        if n == batch.len() {
                            break;
                        }
                    }
                }
                for &(i, _) in &batch[..n] {
                    inner.kept.remove(&i);
                }
            }
            for &(_, slot) in &batch[..n] {
                self.give_back_copy(slot);
            }
            match batch[..n].last() {
                Some(&(i, _)) if n == batch.len() && i < PageIndex::MAX => from = i + 1,
                _ => break,
            }
        }
    }

    /// Waits until no page of `[start, end)` is on its way to the swap
    /// device. With the caller's [`Self::io`] guard held, none is after.
    fn wait_paging(&self, start: PageIndex, end: PageIndex) {
        while self
            .inner
            .lock()
            .pages
            .range(start..end)
            .any(|(_, p)| p.paging)
        {
            sched::yield_now();
        }
    }

    /// Page `index`, in memory, may be written from now on: what the swap
    /// device holds of it is given back (`vm_pager_page_unswapped`).
    fn forget_copy(&self, index: PageIndex) {
        if self.kept_n.load(Ordering::Acquire) == 0 {
            return;
        }
        let slot = self.inner.lock().kept.remove(&index);
        if let Some(slot) = slot {
            self.give_back_copy(slot);
        }
    }

    /// Frees a slot taken out of [`Inner::kept`].
    fn give_back_copy(&self, slot: u64) {
        self.kept_n.fetch_sub(1, Ordering::AcqRel);
        if let Some(swap) = swap_space() {
            swap.free(slot);
        }
    }

    /// For a fault, which has found page `index` of this object in memory
    /// and is to map it: whether the swap device still holds its contents,
    /// so that it must be mapped without write rights. A fault that writes
    /// gives the copy up.
    pub(crate) fn keeps_copy(&self, index: PageIndex, write: bool) -> bool {
        if self.kept_n.load(Ordering::Acquire) == 0 {
            return false;
        }
        if write {
            self.forget_copy(index);
            return false;
        }
        self.inner.lock().kept.contains_key(&index)
    }

    /// Reads page `index` back from the swap device (may sleep: no map
    /// lock held), with the pages around it that lie around it there too,
    /// in one transfer (`swap_pager_getpages`). Each keeps its slot until
    /// it may be written. A copy another thread read first wins. `None` if the page is
    /// not here after all (read in, replaced, or out again meanwhile): the
    /// caller looks again.
    fn swap_in(&self, index: PageIndex) -> Result<Option<Pfn>, LookupError> {
        let (behind, ahead) = self.swap_window_at(index);
        let Some((first, run)) = self.swapped_around(index, behind, ahead) else {
            return Ok(self.held_page(index));
        };
        // Where a fault in order would come next (`entry->next_read`).
        let end = first + PageIndex::try_from(run.len()).unwrap_or(0);
        self.swap_next.store(end, Ordering::Relaxed);
        let swap = swap_space().ok_or(LookupError::Io)?;
        if let Some(pages) = FreshPages::alloc(self.pages_ops, run.len()).map(Arc::new)
            && let Some(Ok(())) = swap.read_pages(run[0].slot, &pages)
            // The transfer is done and has let its part go.
            && let Ok(mut pages) = Arc::try_unwrap(pages)
        {
            let c = &SWAP_COUNTS;
            count_transfer(&c.reads, &c.pages_read, run.len());
            self.swapped_in(first, &run, &pages.take());
            return Ok(self.held_page(index));
        }
        // No room for the run, or it could not be read: the page alone,
        // which reports what is wrong.
        let out = run[usize::try_from(index - first).map_err(|_| LookupError::Io)?];
        let mut failed = false;
        let new = self
            .pages_ops
            .alloc_filled(&mut |p| {
                if swap.read(out.slot, p).is_err() {
                    failed = true;
                    p.fill(0);
                }
            })
            .ok_or(LookupError::OutOfMemory)?;
        if failed {
            self.pages_ops.free(new);
            // The error is the page's only if that is still where it is.
            return if self.inner.lock().swapped.get(&index) == Some(&out) {
                Err(LookupError::Io)
            } else {
                Ok(None)
            };
        }
        count_transfer(&SWAP_COUNTS.reads, &SWAP_COUNTS.pages_read, 1);
        self.swapped_in(index, &[out], &[new]);
        Ok(self.held_page(index))
    }

    /// How many pages before and after `index` a fault there on a swapped
    /// page asks for (`vm_fault_readahead`, `vm_fault_getpages`): ahead,
    /// further each time, while the faults come in order; else the pages
    /// of its aligned cluster. FreeBSD keeps the window per map entry,
    /// here it is the object's.
    fn swap_window_at(&self, index: PageIndex) -> (PageIndex, PageIndex) {
        // Relaxed, all of it: a hint, and a lost update costs a window.
        let ahead = if self.swap_next.load(Ordering::Relaxed) == index {
            match self.swap_ahead.load(Ordering::Relaxed) {
                0 => SWAP_AHEAD_MIN,
                last => (SWAP_AHEAD_MIN + last + 1).min(SWAP_AHEAD_MAX),
            }
        } else {
            0
        };
        self.swap_ahead.store(ahead, Ordering::Relaxed);
        if ahead == 0 {
            let within = index % SWAP_CLUSTER;
            (within, SWAP_CLUSTER - 1 - within)
        } else {
            (0, PageIndex::from(ahead))
        }
    }

    /// The run of swapped pages about `index`, at most `behind` before and
    /// `ahead` after it, whose slots follow one another as the pages do
    /// (`swap_pager_haspage`): its first page's index, and where each is.
    /// `None` if `index` itself is not out. Short of memory for the list,
    /// `index` alone.
    fn swapped_around(
        &self,
        index: PageIndex,
        behind: PageIndex,
        ahead: PageIndex,
    ) -> Option<(PageIndex, Vec<Out>)> {
        let mut run = Vec::new();
        let most = usize::try_from(behind + 1 + ahead).unwrap_or(1);
        if run.try_reserve_exact(most).is_err() {
            run.try_reserve_exact(1).ok()?;
        }
        let inner = self.inner.lock();
        let here = *inner.swapped.get(&index)?;
        let mut first = index;
        if run.capacity() >= most {
            while index - first < behind
                && let Some(before) = first.checked_sub(1)
                && let Some(out) = inner.swapped.get(&before)
                && out.slot.checked_add(index - before) == Some(here.slot)
            {
                first = before;
            }
        }
        for i in first..index {
            run.push(*inner.swapped.get(&i)?);
        }
        run.push(here);
        for i in index + 1.. {
            if run.len() == run.capacity() || i - index > ahead {
                break;
            }
            match inner.swapped.get(&i) {
                Some(&out) if here.slot.checked_add(i - index) == Some(out.slot) => run.push(out),
                _ => break,
            }
        }
        Some((first, run))
    }

    /// Puts in `pfns`, read from where `run` said the pages from `first` on
    /// were: each that is still there becomes the object's, and goes on
    /// holding its slot, so that it can leave again unwritten if nothing
    /// writes it; the others are freed.
    fn swapped_in(&self, first: PageIndex, run: &[Out], pfns: &[Pfn]) {
        for (at, (outs, new)) in (first..)
            .step_by(SWAP_BATCH)
            .zip(run.chunks(SWAP_BATCH).zip(pfns.chunks(SWAP_BATCH)))
        {
            // Asked before the lock: the swap space has its own.
            let mut keep = [false; SWAP_BATCH];
            for (keep, out) in keep.iter_mut().zip(outs) {
                *keep = swap_space().is_some_and(|s| s.may_keep(out.slot));
            }
            let mut slots = [0u64; SWAP_BATCH];
            let mut lost = [None; SWAP_BATCH];
            let mut taken = 0;
            let mut back = 0;
            {
                let mut inner = self.inner.lock();
                for (k, (i, (out, &pfn))) in (at..).zip(outs.iter().zip(new)).enumerate() {
                    if inner.swapped.get(&i) == Some(out) {
                        inner.swapped.remove(&i);
                        inner.pages.insert(i, Page::new(pfn));
                        if keep[k] {
                            inner.kept.insert(i, out.slot);
                            self.kept_n.fetch_add(1, Ordering::AcqRel);
                            back += 1;
                        } else {
                            slots[taken] = out.slot;
                            taken += 1;
                        }
                    } else {
                        // Read in meanwhile by someone else, or overwritten.
                        lost[k] = Some(pfn);
                    }
                }
            }
            self.swapped_n.fetch_sub(back, Ordering::AcqRel);
            self.release_slots(&slots[..taken]);
            for pfn in lost.into_iter().flatten() {
                self.pages_ops.free(pfn);
            }
        }
    }

    /// Bytes of shared mappings that are or may become writable.
    #[must_use]
    pub fn writemappings(&self) -> u64 {
        self.writemappings.load(Ordering::Acquire)
    }

    /// Pages a mapping may reach.
    #[must_use]
    pub fn limit(&self) -> PageIndex {
        self.limit.load(Ordering::Acquire)
    }

    /// Limits mappings to the first `pages` pages.
    pub fn set_limit(&self, pages: PageIndex) {
        self.limit.store(pages, Ordering::Release);
    }

    pub(crate) fn add_writemappings(&self, bytes: u64) {
        // The first writable shared mapping may change any page: none is
        // synced for execution any more.
        if self.writemappings.fetch_add(bytes, Ordering::AcqRel) == 0 && bytes != 0 {
            for p in self.inner.lock().pages.values_mut() {
                p.synced = false;
            }
        }
    }

    /// `bytes` of writable shared mappings are gone: their translations
    /// were removed and flushed first (or their space is loaded nowhere).
    /// With the last of them nothing can write a page unseen, so those
    /// held dirty for them are written back once more and are then clean.
    pub(crate) fn sub_writemappings(&self, bytes: u64) {
        // Counted down under the lock: another mapping's fault marks its
        // page under it, after that mapping was counted.
        let mut inner = self.inner.lock();
        if self.writemappings.fetch_sub(bytes, Ordering::AcqRel) == bytes && bytes != 0 {
            inner.forget_mapped_writes();
        }
    }

    /// Whether only one mapping reaches this object.
    #[must_use]
    pub fn one_mapping(&self) -> bool {
        self.one_mapping.load(Ordering::Relaxed)
    }

    /// Records that a second mapping (a `fork`) reaches this object.
    pub fn set_shared(&self) {
        self.one_mapping.store(false, Ordering::Relaxed);
    }

    /// Finds page `index` along the chain, filling it from a pager object
    /// that should have it. With `fold` (the caller's mapping alone
    /// reaches this object), first folds away what only this object still
    /// reaches, as [`Self::collapse`] does, if the look at this object
    /// shows there is some: a fault in a shared chain then pays nothing
    /// for it.
    ///
    /// With `fill` false, a page a pager object of the chain has not read
    /// is reported as [`Found::Fill`] instead of read here.
    ///
    /// This is a fault's look: a page read back from swap keeps its slot,
    /// so it may be mapped to be written only as `fault::resolve` does.
    pub fn lookup(
        self: &Arc<Self>,
        index: PageIndex,
        fold: bool,
        fill: bool,
    ) -> Result<Found, LookupError> {
        if let Some(d) = self.device {
            return Self::device_page(d, index).map(Found::Top);
        }
        let mut next = if self.pager.is_some() {
            if let Some(pfn) = self.page_or_fill(index, fill, false)? {
                return Ok(Found::Top(pfn));
            }
            return Ok(Found::Fill(Arc::clone(self), index));
        } else {
            let inner = self.inner.lock();
            if let Some(&Page { pfn, paging, .. }) = inner.pages.get(&index) {
                if paging {
                    // Going to the swap device: wait for it, then take
                    // what it comes to.
                    return Ok(Found::Fill(Arc::clone(self), index));
                }
                return Ok(Found::Top(pfn));
            }
            if inner.is_swapped(index) {
                drop(inner);
                if fill {
                    return self
                        .page_or_fill(index, true, false)
                        .map(|p| p.map_or(Found::Absent, Found::Top));
                }
                return Ok(Found::Fill(Arc::clone(self), index));
            }
            let foldable = fold
                && inner
                    .backing
                    .as_ref()
                    .is_some_and(|(b, _)| Arc::strong_count(b) == 1 && b.pager.is_none());
            // What it shadows is read in the same hold as the miss: none
            // for an anonymous page's first fault, which then takes the
            // lock only once more, to insert.
            // (Not when about to fold: the count of the shadowed object
            // is what says nothing else holds it.)
            if !foldable
                && let Some((b, off)) = &inner.backing
                && b.pager.is_none()
                && b.device.is_none()
            {
                // The page is in the shadowed object, which is almost
                // always where a copy-on-write fault finds it: look there
                // with this object's lock still held (a shadow's lock
                // comes before the one it shadows, as `collapse` takes
                // them), so the miss, the reference to the shadowed
                // object, and its lock cost one lock cycle and no clone.
                let below = b.inner.lock();
                let present = below.pages.get(&(index + off)).map(|p| (p.pfn, p.paging));
                let out = present.is_none() && below.is_swapped(index + off);
                drop(below);
                match present {
                    Some((pfn, false)) => return Ok(Found::Backing(pfn)),
                    // Going out to the swap device, or out already: read in
                    // (after it is there) before it is copied.
                    Some((_, true)) => return Ok(Found::Fill(Arc::clone(b), index + off)),
                    None if out => return Ok(Found::Fill(Arc::clone(b), index + off)),
                    None => {}
                }
            }
            let backing = if foldable {
                None
            } else {
                inner.backing.as_ref().map(|(b, off)| (Arc::clone(b), *off))
            };
            drop(inner);
            if foldable {
                self.collapse();
                return self.lookup(index, false, fill);
            }
            backing
        };
        let mut index = index;
        while let Some((object, off)) = next {
            index += off;
            if object.pager.is_some() {
                if let Some(pfn) = object.page_or_fill(index, fill, false)? {
                    return Ok(Found::Backing(pfn));
                }
                return Ok(Found::Fill(object, index));
            }
            // One look: a page that comes back from swap between two would
            // be passed over, for an older one below.
            match object.whereabouts(index) {
                Whereabouts::Here(pfn) => return Ok(Found::Backing(pfn)),
                Whereabouts::Away => {
                    if !fill {
                        return Ok(Found::Fill(object, index));
                    }
                    if let Some(pfn) = object.page_or_fill(index, true, false)? {
                        return Ok(Found::Backing(pfn));
                    }
                }
                Whereabouts::Nowhere => {}
            }
            next = object.backing();
        }
        Ok(Found::Absent)
    }

    /// The first index in `from..end` whose page this object itself holds
    /// (in memory or on the swap device), or with `held` false the first
    /// it does not: what `swap_pager_seek_data` and `swap_pager_seek_hole`
    /// tell a memory file system of its file's holes.
    #[must_use]
    pub fn next_held(&self, from: PageIndex, end: PageIndex, held: bool) -> Option<PageIndex> {
        let inner = self.inner.lock();
        (from..end).find(|i| (inner.pages.get(i).is_some() || inner.is_swapped(*i)) == held)
    }

    /// The pages in `range` this object itself holds in memory, but for
    /// those on their way out: at most `limit`, in index order. Looks at
    /// the pages there are, not at every index.
    #[must_use]
    pub fn held_in(
        &self,
        range: core::ops::Range<PageIndex>,
        limit: usize,
    ) -> Vec<(PageIndex, Pfn)> {
        if range.is_empty() {
            return Vec::new();
        }
        // Room made first: the lock is a spin lock.
        let most = usize::try_from(range.end - range.start).map_or(limit, |n| n.min(limit));
        let mut out = Vec::with_capacity(most);
        let inner = self.inner.lock();
        out.extend(
            inner
                .pages
                .range(range)
                .filter(|(_, p)| !p.paging)
                .map(|(i, p)| (i, p.pfn))
                .take(most),
        );
        out
    }

    /// Page `index` along the chain if some object already holds it: no
    /// filling, no allocating (for prefaulting, which maps without write
    /// rights: the page may hold a swap slot).
    #[must_use]
    pub fn resident_page(&self, index: PageIndex) -> Option<Pfn> {
        if let Some(d) = self.device {
            return Self::device_page(d, index).ok();
        }
        {
            let inner = self.inner.lock();
            if let Some(&Page { pfn, paging, .. }) = inner.pages.get(&index) {
                return (!paging).then_some(pfn);
            }
            // Out on the swap device: what is below is older.
            if inner.is_swapped(index) {
                return None;
            }
        }
        let mut next = self.backing();
        let mut index = index;
        while let Some((object, off)) = next {
            index += off;
            {
                let inner = object.inner.lock();
                if let Some(&Page { pfn, paging, .. }) = inner.pages.get(&index) {
                    return (!paging).then_some(pfn);
                }
                if inner.is_swapped(index) {
                    return None;
                }
            }
            next = object.backing();
        }
        None
    }

    /// This object's page `index`: present, or (with `fill`) filled now if
    /// this is a pager object.
    fn page_or_fill(
        &self,
        index: PageIndex,
        fill: bool,
        around: bool,
    ) -> Result<Option<Pfn>, LookupError> {
        loop {
            let inner = self.inner.lock();
            match inner.pages.get(&index) {
                Some(&Page { paging: true, .. }) => {
                    drop(inner);
                    if !fill {
                        return Ok(None);
                    }
                    // Out for the swap device: wait for that to end.
                    sched::yield_now();
                    continue;
                }
                Some(&Page { pfn, .. }) => return Ok(Some(pfn)),
                None => {}
            }
            if self.pager.is_none() && inner.is_swapped(index) {
                drop(inner);
                if !fill {
                    return Ok(None);
                }
                match self.swap_in(index)? {
                    Some(pfn) => return Ok(Some(pfn)),
                    None => continue,
                }
            }
            break;
        }
        let Some(pager) = &self.pager else {
            return Ok(None);
        };
        if index >= pager.size() {
            return Err(LookupError::PastEnd);
        }
        if !fill {
            return Ok(None);
        }
        if let Some(pfn) = self.take_ahead(pager.as_ref(), index)? {
            return Ok(Some(pfn));
        }
        let (start, run) = self.run_at(pager.as_ref(), index, around);
        if run == pager.max_run() {
            // A stream: the next window goes out before this one is waited
            // for, so the disk has it in hand by the time it is asked.
            self.start_ahead(pager.as_ref(), start + run);
        }
        if run == 1 {
            return self.fill_one(pager.as_ref(), index);
        }
        // A cluster: one transfer into fresh pages where they lie.
        if let Some(pfn) = self.fill_fresh(pager.as_ref(), start, run, index)? {
            return Ok(Some(pfn));
        }
        // Or into a buffer, copied into pages (a copy costs far less than
        // the transfer saved).
        // Short of a block that size (the heap needs pages in a row), in a
        // smaller one, down to the one page.
        let mut run = run;
        let mut buf: Vec<u8> = Vec::new();
        while run > 1 {
            let bytes = usize::try_from(run).unwrap_or(1) * PAGE_BYTES;
            if buf.try_reserve_exact(bytes).is_ok() {
                buf.resize(bytes, 0);
                break;
            }
            run /= 2;
        }
        if run <= 1 {
            return self.fill_one(pager.as_ref(), index);
        }
        pager
            .fill_run(start, &mut buf)
            .map_err(|_| LookupError::Io)?;
        let mut first = None;
        for (i, chunk) in (start..).zip(buf.as_chunks::<PAGE_BYTES>().0) {
            let Some(new) = self
                .pages_ops
                .alloc_filled(&mut |page| page.copy_from_slice(chunk))
            else {
                // Pages before the one asked for are only read around it.
                if i < index {
                    continue;
                }
                // The page asked for is in; read-ahead may stop short.
                if first.is_none() {
                    return Err(LookupError::OutOfMemory);
                }
                break;
            };
            let Some(pfn) = self.insert_filled(i, new) else {
                if i == index {
                    return Err(LookupError::PastEnd);
                }
                continue;
            };
            if i == index {
                first = Some(pfn);
            }
        }
        first.map(Some).ok_or(LookupError::OutOfMemory)
    }

    /// Page `index` read from `pager` into a new page, put in the object.
    fn fill_one(&self, pager: &dyn Pager, index: PageIndex) -> Result<Option<Pfn>, LookupError> {
        // Fill outside the lock; a racing fill of the same page loses.
        let mut failed = false;
        let new = self
            .pages_ops
            .alloc_filled(&mut |page| failed = pager.fill(index, page).is_err())
            .ok_or(LookupError::OutOfMemory)?;
        if failed {
            self.pages_ops.free(new);
            return Err(LookupError::Io);
        }
        self.insert_filled(index, new)
            .map(Some)
            .ok_or(LookupError::PastEnd)
    }

    /// Fills the `run` pages from `start` on with one transfer into fresh
    /// pages, then puts them in: page `index` of them, or `None` if the
    /// pager cannot (or its data moved meanwhile), for the caller to fill
    /// otherwise.
    fn fill_fresh(
        &self,
        pager: &dyn Pager,
        start: PageIndex,
        run: PageIndex,
        index: PageIndex,
    ) -> Result<Option<Pfn>, LookupError> {
        let n = usize::try_from(run).map_err(|_| LookupError::OutOfMemory)?;
        let Some(pages) = FreshPages::alloc(self.pages_ops, n) else {
            return Ok(None);
        };
        let pages = Arc::new(pages);
        let Some(fill) = pager.start_run(start, &pages) else {
            return Ok(None);
        };
        self.finish_fill(start, index, pages, fill)
    }

    /// Waits for fill `fill` of `pages` from `start` on, and puts them in
    /// if the data still stands: page `index` of them.
    fn finish_fill(
        &self,
        start: PageIndex,
        index: PageIndex,
        pages: Arc<FreshPages>,
        mut fill: Box<dyn PendingFill>,
    ) -> Result<Option<Pfn>, LookupError> {
        if fill.wait(&pages).is_err() {
            // Read again, the usual way, to report the error.
            return Ok(None);
        }
        // Every transfer is done and has let its part go.
        let Ok(mut pages) = Arc::try_unwrap(pages) else {
            return Ok(None);
        };
        let pfns = pages.take();
        let mut first = None;
        let committed = fill.commit(&mut || {
            for (i, &new) in (start..).zip(&pfns) {
                if let Some(pfn) = self.insert_filled(i, new)
                    && i == index
                {
                    first = Some(pfn);
                }
            }
        });
        if !committed {
            for new in pfns {
                self.pages_ops.free(new);
            }
            return Ok(None);
        }
        Ok(first)
    }

    /// Keeps [`AHEAD`] windows of `max_run` pages read ahead past `index`
    /// (where the reader's window ends), unless they already are; never
    /// past the end or over a page held.
    fn start_ahead(&self, pager: &dyn Pager, index: PageIndex) {
        loop {
            let next = {
                let ahead = self.ahead.lock();
                if ahead.len() >= AHEAD {
                    return;
                }
                ahead.back().map_or(index, |a| {
                    a.index + PageIndex::try_from(a.pages.len() / PAGE_BYTES).unwrap_or(0)
                })
            };
            // The last window can end past the end now (a truncate since
            // it started): nothing more to read ahead.
            let size = pager.size();
            if next >= size {
                return;
            }
            let end = next.saturating_add(pager.max_run()).min(size);
            let end = self
                .inner
                .lock()
                .pages
                .range(next..end)
                .next()
                .map_or(end, |(i, _)| i);
            if end <= next {
                return;
            }
            let Some(pages) = usize::try_from(end - next)
                .ok()
                .and_then(|n| FreshPages::alloc(self.pages_ops, n))
            else {
                return;
            };
            let pages = Arc::new(pages);
            let Some(fill) = pager.start_run(next, &pages) else {
                return;
            };
            let mut ahead = self.ahead.lock();
            if ahead.back().map_or(index, |a| {
                a.index + PageIndex::try_from(a.pages.len() / PAGE_BYTES).unwrap_or(0)
            }) != next
            {
                // Another reader got there first; this one is dropped.
                return;
            }
            ahead.push_back(Ahead {
                index: next,
                pages,
                fill,
            });
        }
    }

    /// Page `index` from the read-ahead in flight there, if one is: the
    /// windows past it are kept going, then this one waited for and put
    /// in. `Ok(None)` when there is none, or its data no longer stands.
    fn take_ahead(&self, pager: &dyn Pager, index: PageIndex) -> Result<Option<Pfn>, LookupError> {
        let taken = {
            let mut ahead = self.ahead.lock();
            let Some(at) = ahead.iter().position(|a| a.index == index) else {
                return Ok(None);
            };
            // Windows before it were skipped: dropped (unused).
            let skipped: Vec<Ahead> = ahead.drain(..at).collect();
            let taken = ahead.pop_front();
            drop(ahead);
            drop(skipped);
            taken
        };
        let Some(Ahead { pages, fill, .. }) = taken else {
            return Ok(None);
        };
        let n = PageIndex::try_from(pages.len() / PAGE_BYTES).unwrap_or(0);
        self.start_ahead(pager, index + n);
        self.ra_window.store(n, Ordering::Relaxed);
        self.ra_next.store(index + n, Ordering::Relaxed);
        self.finish_fill(index, index, pages, fill)
    }

    /// Inserts a page just filled at `index`, unless a racing fill got
    /// there first (then that page wins and this one is freed). `None`,
    /// the page freed, if the pager's data ends before it by now: a
    /// truncate overtook the read.
    fn insert_filled(&self, index: PageIndex, new: Pfn) -> Option<Pfn> {
        let mut inner = self.inner.lock();
        if self.pager.as_ref().is_some_and(|p| index >= p.size()) {
            drop(inner);
            self.pages_ops.free(new);
            return None;
        }
        // The look and the insert under one hold of the lock.
        match inner.pages.entry(index) {
            Entry::Occupied(held) => {
                let pfn = held.get().pfn;
                drop(inner);
                self.pages_ops.free(new);
                Some(pfn)
            }
            Entry::Vacant(slot) => {
                slot.insert(Page::new(new));
                Some(new)
            }
        }
    }

    /// Where to read from, and how many pages, for a fill of `index`: the
    /// read-ahead window when fills come in order (doubling each time, up
    /// to the pager's run). Otherwise, for a fault (`around`), the
    /// cluster of [`FAULT_CLUSTER`] pages aligned in the object that holds
    /// `index` (`vm_fault_getpages`: a fault that is not in order reads
    /// the pages about it, those behind as well as ahead, as one transfer);
    /// for any other fill, the one page. Never past the end or over a page
    /// held.
    fn run_at(&self, pager: &dyn Pager, index: PageIndex, around: bool) -> (PageIndex, PageIndex) {
        let max = pager.max_run().max(1);
        let (start, window) = if self.ra_next.load(Ordering::Relaxed) == index {
            let window = self
                .ra_window
                .load(Ordering::Relaxed)
                .saturating_mul(2)
                .min(max);
            (index, window)
        } else if around {
            let cluster = FAULT_CLUSTER.min(max);
            (index - index % cluster, cluster)
        } else {
            (index, 1)
        };
        // The size is read again here: never below `index + 1`, should a
        // truncate have moved it in since the caller checked.
        let end = start
            .saturating_add(window)
            .min(pager.size())
            .max(index + 1);
        let inner = self.inner.lock();
        let end = inner
            .pages
            .range(index + 1..end)
            .next()
            .map_or(end, |(i, _)| i);
        let start = inner
            .pages
            .range(start..index)
            .last()
            .map_or(start, |(i, _)| i + 1);
        drop(inner);
        let run = end.saturating_sub(start).max(1);
        self.ra_window.store(run, Ordering::Relaxed);
        self.ra_next.store(start + run, Ordering::Relaxed);
        (start, run)
    }

    /// The page at `index` of this object (not the chain), creating it if
    /// it is missing: zeroed, or a copy of `below` (the page the chain
    /// supplied). Returns `None` when memory is exhausted.
    ///
    /// If another fault inserted the page meanwhile, that page wins and the
    /// new one is freed.
    pub fn get_or_insert(&self, index: PageIndex, below: Option<Pfn>) -> Option<Pfn> {
        if let Some(pfn) = self.page_here(index) {
            return Some(pfn);
        }
        // Allocate (and zero or copy) outside the lock.
        self.insert_new(index, below)
    }

    /// [`Self::get_or_insert`] for a page the caller just found missing
    /// here: no first look. `None` too past the object's end
    /// ([`Self::limit`]), looked at under the lock a truncate takes its
    /// pages out under.
    pub fn insert_new(&self, index: PageIndex, below: Option<Pfn>) -> Option<Pfn> {
        self.insert_frame(index, below, None)
    }

    /// [`Self::insert_new`] for a fault whose 2 MiB takes a reservation
    /// starting at `block`, if any ([`Self::reservation_at`]): the page is
    /// that block's own frame for `index` while it has it.
    pub(crate) fn insert_reserved(
        self: &Arc<Self>,
        index: PageIndex,
        below: Option<Pfn>,
        block: Option<PageIndex>,
    ) -> Option<Pfn> {
        let reserved = block.and_then(|base| self.claim_reserved(base, index));
        if let Some(pfn) = reserved {
            // SAFETY: `claim_reserved` marked the frame claimed under its
            // block's lock, so no one else claims or releases it, and it is
            // not yet anywhere another could see it; `below` is the page the
            // fault's chain holds.
            unsafe { self.pages_ops.claim(pfn, below) };
        }
        self.insert_frame(index, below, reserved)
    }

    /// Inserts `frame`, already filled, as page `index`, or a new page.
    fn insert_frame(
        &self,
        index: PageIndex,
        below: Option<Pfn>,
        frame: Option<Pfn>,
    ) -> Option<Pfn> {
        let new = match (frame, below) {
            (Some(pfn), _) => pfn,
            (None, Some(from)) => self.pages_ops.alloc_copy(from)?,
            (None, None) => self.pages_ops.alloc_zeroed()?,
        };
        if self.attr.load(Ordering::Acquire) != 0 {
            // Zeroed through the direct map, in the caches: out before the
            // page is mapped write-combined.
            self.pages_ops.uncache(new);
        }
        let mut inner = self.inner.lock();
        if index >= self.limit() {
            drop(inner);
            self.pages_ops.free(new);
            return None;
        }
        // The look and the insert under one hold of the lock.
        match inner.pages.entry(index) {
            Entry::Occupied(held) => {
                let pfn = held.get().pfn;
                drop(inner);
                self.forget_copy(index);
                self.pages_ops.free(new);
                Some(pfn)
            }
            Entry::Vacant(slot) => {
                slot.insert(Page::new(new));
                // Whatever was out on the swap device for it is dropped:
                // the page is new (a write that covers it, or a first touch).
                let old = inner.swapped.remove(&index).map(|o| o.slot);
                drop(inner);
                if let Some(old) = old {
                    self.release_slots(&[old]);
                }
                Some(new)
            }
        }
    }

    /// Page `index` for a write that covers it whole: one held already
    /// ([`Filled::Held`]; the caller writes into it), or a new one `fill`
    /// writes all of, never zeroed first ([`Filled::New`]). A page put in
    /// meanwhile by someone else gets what `fill` wrote.
    pub fn page_filled(
        &self,
        index: PageIndex,
        fill: &mut dyn FnMut(&mut [u8]),
    ) -> Result<Filled, LookupError> {
        if let Some(pfn) = self.page_here(index) {
            self.forget_synced(index);
            return Ok(Filled::Held(pfn));
        }
        let new = self
            .pages_ops
            .alloc_filled(fill)
            .ok_or(LookupError::OutOfMemory)?;
        let mut inner = self.inner.lock();
        if let Some(&Page { pfn, .. }) = inner.pages.get(&index) {
            drop(inner);
            // Lost a race (a fill or a fault): the bytes go to the winner.
            self.forget_copy(index);
            self.copy_page(new, pfn);
            self.pages_ops.free(new);
            return Ok(Filled::New(pfn));
        }
        inner.pages.insert(index, Page::new(new));
        let old = inner.swapped.remove(&index).map(|o| o.slot);
        drop(inner);
        if let Some(old) = old {
            self.release_slots(&[old]);
        }
        Ok(Filled::New(new))
    }

    /// A page of this object's kind that `fill` writes all of, not yet in
    /// the object ([`Self::insert_filled_run`] puts it there).
    pub fn alloc_filled(&self, fill: &mut dyn FnMut(&mut [u8])) -> Option<Pfn> {
        self.pages_ops.alloc_filled(fill)
    }

    /// Puts pages made by [`Self::alloc_filled`] at their indices, under
    /// one hold of the lock. Where someone put a page meanwhile (a fill or
    /// a fault), that page gets the bytes and the new one is freed, as
    /// [`Self::page_filled`] settles the same race.
    pub fn insert_filled_run(&self, pages: &[(PageIndex, Pfn)]) {
        if pages.is_empty() {
            return;
        }
        let mut lost: Vec<(PageIndex, Pfn, Pfn)> = Vec::new();
        let mut old_slots: Vec<u64> = Vec::new();
        {
            let mut inner = self.inner.lock();
            for &(index, new) in pages {
                match inner.pages.entry(index) {
                    Entry::Occupied(held) => lost.push((index, new, held.get().pfn)),
                    Entry::Vacant(slot) => {
                        slot.insert(Page::new(new));
                        // The page replaces what was out on the swap device.
                        if let Some(old) = inner.swapped.remove(&index) {
                            old_slots.push(old.slot);
                        }
                    }
                }
            }
        }
        self.release_slots(&old_slots);
        for (index, new, pfn) in lost {
            // Written: what the swap device holds of it is old now.
            self.forget_copy(index);
            self.copy_page(new, pfn);
            self.pages_ops.free(new);
        }
    }

    /// Frees the pages in `[start, end)`, which no page table maps any
    /// more (an unmapped range of an object nothing else shares). The
    /// function is safe, but nothing here checks that: the caller must
    /// have removed every mapping of the range first, or a freed frame is
    /// reused under its mapping.
    pub fn free_range(&self, start: PageIndex, end: PageIndex) {
        self.try_free_range(start, end);
    }

    /// [`Self::free_range`], saying whether it did: not while a transfer
    /// is under way.
    fn try_free_range(&self, start: PageIndex, end: PageIndex) -> bool {
        // Pages lent to a transfer stay; they go with the object.
        if self.io.load(Ordering::SeqCst) != 0 {
            return false;
        }
        self.drop_swapped(start, end);
        let mut inner = self.inner.lock();
        // Looked at again under the lock, as `drop_clean_in` does: a
        // transfer takes its guard before it looks its pages up under this
        // lock, so one that began since the test above is seen here, and a
        // later one finds the pages gone.
        if self.io.load(Ordering::SeqCst) != 0 {
            return false;
        }
        let tail = inner.pages.split_off(&start);
        let mut keep = tail;
        let mut doomed = keep.split_off(&end);
        core::mem::swap(&mut doomed, &mut keep);
        inner.pages.append(&mut keep);
        // A lent page stays; it goes with the object. (The private memory
        // an exiting process frees, without allocating, is never lent.)
        if !inner.lent.is_empty() {
            let Inner { pages, lent, .. } = &mut *inner;
            let stay: Vec<PageIndex> = lent
                .range(start..end)
                .filter(|&(&i, _)| held(lent, i))
                .map(|(&i, _)| i)
                .collect();
            for i in stay {
                if let Some(page) = doomed.remove(&i) {
                    pages.insert(i, page);
                }
            }
        }
        // The loans of the pages that go end with them.
        inner
            .lent
            .retain(|&i, h| i < start || i >= end || Arc::strong_count(h) > 1);
        // A dirty page that goes is no longer counted.
        if inner.dirty_n != 0 {
            let gone = doomed.values().filter(|p| p.dirty).count();
            inner.cleaned(gone);
        }
        drop(inner);
        // One the page daemon finished writing out meanwhile.
        self.drop_swapped(start, end);
        for page in doomed.into_values() {
            self.pages_ops.free(page.pfn);
        }
        true
    }

    /// Page `index` of this object, read from its pager if need be (may
    /// sleep: call with no map lock held).
    pub fn fill(&self, index: PageIndex) -> Result<Pfn, LookupError> {
        let pfn = self
            .page_or_fill(index, true, false)?
            .ok_or(LookupError::PastEnd)?;
        self.forget_copy(index);
        Ok(pfn)
    }

    /// As [`Self::fill`], for a fault, which maps the page as
    /// `fault::resolve` then says: one read back from swap goes on holding
    /// its slot.
    pub fn fill_for_fault(&self, index: PageIndex) -> Result<Pfn, LookupError> {
        self.page_or_fill(index, true, true)?
            .ok_or(LookupError::PastEnd)
    }

    /// Whether [`Self::fill_for_fault`] at `index` would read the page
    /// from the pager or the swap device (a major fault, as `vm_fault`'s
    /// `hardfault`): not one already held, or on its way in a read-ahead.
    /// A look only: another thread may bring the page in first.
    #[must_use]
    pub fn fill_reads(&self, index: PageIndex) -> bool {
        let inner = self.inner.lock();
        if inner.pages.get(&index).is_some() {
            return false;
        }
        let Some(pager) = &self.pager else {
            return inner.is_swapped(index);
        };
        drop(inner);
        index < pager.size() && !self.ahead.lock().iter().any(|a| a.index == index)
    }

    /// Page `index` of this object, if it holds it.
    #[must_use]
    pub fn page_here(&self, index: PageIndex) -> Option<Pfn> {
        let pfn = self.held_page(index)?;
        // Whoever asked may write it.
        self.forget_copy(index);
        Some(pfn)
    }

    /// As [`Self::page_here`], for a caller that does not write it: the
    /// swap device's copy of it stays good.
    fn held_page(&self, index: PageIndex) -> Option<Pfn> {
        loop {
            match self.inner.lock().pages.get(&index) {
                Some(&Page { paging: true, .. }) => {}
                Some(p) => return Some(p.pfn),
                None => return None,
            }
            // Out for the swap device: it is the object's again when that
            // ends (or gone to the device, and then not here).
            sched::yield_now();
        }
    }

    /// Page `index` of this object if it holds it, in memory or out on the
    /// swap device (then read back now: may sleep). A page a file system or
    /// the kernel looks at to find out whether the object has data there.
    pub fn page_here_or_swapped(&self, index: PageIndex) -> Result<Option<Pfn>, LookupError> {
        loop {
            match self.whereabouts(index) {
                Whereabouts::Here(pfn) => {
                    // Whoever asked may write it.
                    self.forget_copy(index);
                    return Ok(Some(pfn));
                }
                Whereabouts::Away => {
                    if let Some(pfn) = self.page_or_fill(index, true, false)? {
                        self.forget_copy(index);
                        return Ok(Some(pfn));
                    }
                }
                Whereabouts::Nowhere => return Ok(None),
            }
        }
    }

    /// Page `index` of this object to write into: held, read from the
    /// pager, or (for an anonymous object, or past the pager's data) a new
    /// zeroed page.
    pub fn page_for_write(&self, index: PageIndex) -> Result<Pfn, LookupError> {
        if let Some(d) = self.device {
            return Self::device_page(d, index);
        }
        self.forget_synced(index);
        match self.page_or_fill(index, true, false) {
            Ok(Some(pfn)) => {
                self.forget_copy(index);
                Ok(pfn)
            }
            Ok(None) | Err(LookupError::PastEnd) => self
                .get_or_insert(index, None)
                .ok_or(LookupError::OutOfMemory),
            Err(e) => Err(e),
        }
    }

    /// Page `index` of this object to overwrite or to start from zeros:
    /// held, or a new zeroed page, never read from the pager.
    pub fn page_for_overwrite(&self, index: PageIndex) -> Result<Pfn, LookupError> {
        if let Some(d) = self.device {
            return Self::device_page(d, index);
        }
        if let Some(pfn) = self.page_here(index) {
            self.forget_synced(index);
            return Ok(pfn);
        }
        self.get_or_insert(index, None)
            .ok_or(LookupError::OutOfMemory)
    }

    /// Calls `f` with page `pfn`'s contents (a page of this object).
    pub fn access(&self, pfn: Pfn, f: &mut dyn FnMut(PageBytes<'_>)) {
        self.pages_ops.access(pfn, f);
    }

    /// Whether a pager supplies this object's pages.
    #[must_use]
    pub fn has_pager(&self) -> bool {
        self.pager.is_some()
    }

    /// Whether written pages must go back to the pager.
    #[must_use]
    pub fn tracks_dirty(&self) -> bool {
        self.pager.as_ref().is_some_and(|p| p.writes_back())
    }

    /// The pages of `[first, first + out.len())` this object holds, for a
    /// write that covers each whole, under one hold of its lock: each is
    /// no longer synced for execution, as [`Self::forget_synced`] leaves
    /// it. `None` where it holds none.
    pub fn pages_for_overwrite(&self, first: PageIndex, out: &mut [Option<Pfn>]) {
        out.fill(None);
        let Some(end) = first.checked_add(out.len() as u64) else {
            return;
        };
        self.wait_paging(first, end);
        // Written by whoever asked: no copy on the swap device stays good.
        // Looked at again under the lock the numbers are taken under.
        let mut inner = loop {
            self.forget_copies(first, end, 0..u64::MAX);
            let inner = self.inner.lock();
            if inner.kept.range(first..end).next().is_none() {
                break inner;
            }
        };
        if let [one] = out {
            // One page: a lookup, not a walk.
            *one = inner.pages.get_mut(&first).map(|p| {
                p.synced = false;
                p.pfn
            });
            return;
        }
        for (i, p) in inner.pages.range_mut(first..end) {
            p.synced = false;
            if let Some(slot) = usize::try_from(i - first).ok().and_then(|k| out.get_mut(k)) {
                *slot = Some(p.pfn);
            }
        }
    }

    /// [`Self::mark_dirty`] for the `n` pages from `first`, under one hold
    /// of the lock (a write's pages, as `ffs_write` marks a block's buffer
    /// once).
    pub fn mark_dirty_run(&self, first: PageIndex, n: u64) {
        let Some(end) = first.checked_add(n) else {
            return;
        };
        if n == 0 {
            return;
        }
        if n == 1 {
            return self.mark_dirty(first);
        }
        let tracks = self.tracks_dirty();
        let mut inner = self.inner.lock();
        let (mut lo, mut hi, mut added) = (0, 0, 0);
        for (i, p) in inner.pages.range_mut(first..end) {
            p.synced = false;
            if tracks && !p.dirty {
                p.dirty = true;
                if added == 0 {
                    lo = i;
                }
                hi = i + 1;
                added += 1;
            }
        }
        inner.dirtied(lo, hi, added);
    }

    /// Records that page `index` was written. Only a page the object
    /// holds is dirty: an index with no page has nothing to write back.
    pub fn mark_dirty(&self, index: PageIndex) {
        let mut inner = self.inner.lock();
        let Some(p) = inner.pages.get_mut(&index) else {
            return;
        };
        p.synced = false;
        if !p.dirty && self.tracks_dirty() {
            p.dirty = true;
            inner.dirtied(index, index.saturating_add(1), 1);
        }
    }

    /// Page `index` is about to be written in place (by the caller, not a
    /// mapping): no longer synced for execution.
    pub fn forget_synced(&self, index: PageIndex) {
        if let Some(p) = self.inner.lock().pages.get_mut(&index) {
            p.synced = false;
        }
    }

    /// The object along this one's chain that holds page `index`, and the
    /// page's index there, if that object can keep pages synced for
    /// execution: one whose written pages go back to a pager (a file).
    #[must_use]
    pub fn code_page(self: &Arc<Self>, index: PageIndex) -> Option<(Arc<Self>, PageIndex)> {
        let mut object = Arc::clone(self);
        let mut index = index;
        loop {
            {
                let inner = object.inner.lock();
                if inner.pages.contains_key(&index) {
                    drop(inner);
                    return object.tracks_dirty().then_some((object, index));
                }
                // Out on the swap device: this object has it, not the file.
                if inner.is_swapped(index) {
                    return None;
                }
            }
            let (next, off) = object.backing()?;
            index = index.checked_add(off)?;
            object = next;
        }
    }

    /// Whether page `index`, still `pfn`, needs no instruction-cache sync
    /// for an executable mapping (synced since it last changed, and no
    /// writable shared mapping can change it).
    #[must_use]
    pub fn icache_synced(&self, index: PageIndex, pfn: Pfn) -> bool {
        let inner = self.inner.lock();
        self.writemappings.load(Ordering::Acquire) == 0
            && inner
                .pages
                .get(&index)
                .is_some_and(|p| p.synced && p.pfn == pfn)
    }

    /// Records that page `index`, still `pfn`, was synced for execution:
    /// kept only while it is clean and no writable shared mapping exists.
    pub fn set_icache_synced(&self, index: PageIndex, pfn: Pfn) {
        let mut inner = self.inner.lock();
        if self.writemappings.load(Ordering::Acquire) != 0 {
            return;
        }
        if let Some(p) = inner.pages.get_mut(&index)
            && p.pfn == pfn
            && !p.dirty
        {
            p.synced = true;
        }
    }

    /// Records that a shared mapping maps page `index` writable (it was
    /// just marked dirty): it stays dirty while any writable shared
    /// mapping does. That mapping must be counted among them
    /// (`Entry::counting_writes`).
    pub fn mark_mapped_writable(&self, index: PageIndex) {
        if self.tracks_dirty() {
            let mut inner = self.inner.lock();
            let Some(p) = inner.pages.get_mut(&index) else {
                return;
            };
            p.synced = false;
            p.mapped_writable = true;
            if !p.dirty {
                p.dirty = true;
                inner.dirtied(index, index.saturating_add(1), 1);
            }
        }
    }

    /// Whether page `index` was written since it was last written back.
    #[must_use]
    pub fn is_dirty(&self, index: PageIndex) -> bool {
        self.inner.lock().pages.get(&index).is_some_and(|p| p.dirty)
    }

    /// How many pages are dirty.
    #[must_use]
    pub fn dirty_pages(&self) -> usize {
        self.inner.lock().dirty_n
    }

    /// Where to walk for the dirty pages in `[start, end)` now, and an
    /// empty list with room for a piece of them, made with the lock free
    /// (making it may reclaim). The walk goes no further than what is
    /// dirty now, so writers appending meanwhile do not keep it going.
    #[allow(clippy::type_complexity)]
    fn dirty_walk(
        &self,
        start: PageIndex,
        end: PageIndex,
    ) -> Option<(core::ops::Range<PageIndex>, Vec<(PageIndex, Pfn)>)> {
        let span = self.inner.lock().dirty_span(start, end)?;
        let room = usize::try_from((span.end - span.start).min(PIECE)).unwrap_or(0);
        Some((span, Vec::with_capacity(room)))
    }

    /// Writes the dirty pages in `[start, end)` back to the pager (each is
    /// clean from just before its write; one that fails is dirty again).
    /// Those an older call here has yet to reach are left to it, without
    /// waiting for it.
    pub fn sync(&self, start: PageIndex, end: PageIndex) -> Result<(), PagerError> {
        let Some(pager) = &self.pager else {
            return Ok(());
        };
        // The pages are written outside the lock: hold them in place.
        let _io = self.io();
        let Some((mut span, mut todo)) = self.dirty_walk(start, end) else {
            return Ok(());
        };
        // Runs of consecutive pages go back together.
        let max_run = usize::try_from(pager.max_run().max(1)).unwrap_or(1);
        let block = pager.block_pages();
        let walk = {
            let mut inner = self.inner.lock();
            let walk = inner.walks;
            inner.walks += 1;
            inner.cleaning.push((walk, span.clone()));
            walk
        };
        let mut result = Ok(());
        while !span.is_empty() {
            span.start = self
                .inner
                .lock()
                .take_dirty(span.clone(), Some(walk), block, &mut todo);
            let mut rest = todo.as_slice();
            while let Some(&(first, _)) = rest.first() {
                let len = rest
                    .iter()
                    .zip(first..)
                    .take(max_run)
                    .take_while(|&(&(i, _), want)| i == want)
                    .count();
                let (run, after) = rest.split_at(len);
                rest = after;
                if let Err(e) = self.write_run(&**pager, run) {
                    // The run is every index from `first` to its last.
                    let last = run.last().map_or(first, |&(i, _)| i);
                    self.inner.lock().redirty(first, last.saturating_add(1));
                    result = Err(e);
                }
            }
        }
        self.inner.lock().cleaning.retain(|c| c.0 != walk);
        self.walked.wake_all();
        result
    }

    /// Whether a walk numbered below `n` is still under way.
    fn walking_before(&self, n: u64) -> bool {
        self.inner.lock().cleaning.iter().any(|c| c.0 < n)
    }

    /// [`Object::sync`], and then, for the pages an older walk had yet to
    /// reach, waits until that walk is over (FreeBSD's `fsync` waits for
    /// the vnode lock, which a `sync` holds for its walk): when this
    /// returns, what was dirty in `[start, end)` on entry is written, or
    /// failed. Only for callers that hold nothing a walk may need, and not
    /// from a pager (`sync` is the one that does not wait, as a walk that
    /// runs out of space comes back here).
    pub fn sync_waiting(
        &self,
        s: &sched::Sleepable,
        start: PageIndex,
        end: PageIndex,
    ) -> Result<(), PagerError> {
        let older = self.inner.lock().walks;
        let mut result = self.sync(start, end);
        self.walked.wait_until(s, || !self.walking_before(older));
        // What the older walk could not write is dirty again.
        if self.inner.lock().dirty_span(start, end).is_some() {
            let again = self.sync(start, end);
            result = result.and(again);
        }
        result
    }

    /// Copies page `from` over page `to`, a piece at a time through a
    /// small buffer: one `access` is over before the next begins (page
    /// operations may lock around each), and nothing is allocated.
    fn copy_page(&self, from: Pfn, to: Pfn) {
        let mut piece = [0u8; 256];
        for at in (0..PAGE_BYTES).step_by(piece.len()) {
            let n = piece.len();
            self.pages_ops
                .access(from, &mut |p| p.sub(at, n).read(&mut piece));
            self.pages_ops
                .access(to, &mut |p| p.sub(at, n).write(&piece));
        }
    }

    /// Writes `run`, consecutive pages of this object, to `pager`: in one
    /// transfer from a copy of them, or, with no memory for that, one
    /// page at a time through the page kept for it ([`SparePage`]). The
    /// pager is given a copy either way: the pages may change under it.
    fn write_run(&self, pager: &dyn Pager, run: &[(PageIndex, Pfn)]) -> Result<(), PagerError> {
        let mut buf = Vec::new();
        if buf.try_reserve_exact(run.len() * PAGE_BYTES).is_ok() {
            for &(_, pfn) in run {
                self.pages_ops
                    .access(pfn, &mut |page| page.append_to(&mut buf));
            }
            let first = run.first().map_or(0, |&(i, _)| i);
            return if run.len() == 1 {
                pager.write_back(first, &buf)
            } else {
                pager.write_back_run(first, &buf)
            };
        }
        // No memory, which writing pages out is the way to get: through
        // the one page set aside, after whoever has it. (Not now, with
        // the run left dirty and an error, only for a write that is
        // itself part of a write through that page.)
        // SAFETY: a walk runs in thread context with nothing held that
        // forbids sleeping: the pager's write below sleeps too.
        let s = unsafe { sched::Sleepable::assume() };
        let Some(mut spare) = SparePage::take(&s) else {
            return Err(PagerError);
        };
        let mut result = Ok(());
        for &(i, pfn) in run {
            let copy = spare.bytes();
            self.pages_ops.access(pfn, &mut |page| page.read(copy));
            if let Err(e) = pager.write_back(i, copy) {
                result = Err(e);
            }
        }
        result
    }

    /// Starts writing back the dirty pages in `[start, end)` without
    /// waiting (FreeBSD's `bawrite` of a filled block): each run of them
    /// is clean from now, lent to the write as it is (or copied where
    /// pages have no fixed place); a run the pager will not start now
    /// stays dirty, for a later [`Self::sync`]. Pages a [`Self::sync`] has
    /// yet to reach are left to it.
    pub fn start_sync(self: &Arc<Self>, start: PageIndex, end: PageIndex) {
        let Some(pager) = &self.pager else {
            return;
        };
        // The pages are clean from `take_dirty` on and lent only after it:
        // held in place across.
        let _io = self.io();
        let Some((mut span, mut todo)) = self.dirty_walk(start, end) else {
            return;
        };
        let block = pager.block_pages();
        while !span.is_empty() {
            span.start = self
                .inner
                .lock()
                .take_dirty(span.clone(), None, block, &mut todo);
            let mut rest = todo.as_slice();
            while let Some(&(first, _)) = rest.first() {
                let len = rest
                    .iter()
                    .zip(first..)
                    .take_while(|&(&(i, _), want)| i == want)
                    .count();
                let (run, after) = rest.split_at(len);
                rest = after;
                // The kernel lends every page (its direct map): the copy
                // is for page operations with no fixed place.
                let buf = self.lend(run).unwrap_or_else(|| {
                    let mut buf = Vec::with_capacity(run.len() * PAGE_BYTES);
                    for &(_, pfn) in run {
                        self.pages_ops
                            .access(pfn, &mut |page| page.append_to(&mut buf));
                    }
                    IoBuf::Owned(buf)
                });
                if pager
                    .start_write_back_run(first, buf, Arc::downgrade(self))
                    .is_err()
                {
                    self.redirty(first, PageIndex::try_from(len).map_or(end, |n| first + n));
                }
            }
        }
    }

    /// Pages `run` of this object lent for a transfer, if pages have fixed
    /// places (see [`PageRun`]).
    fn lend(self: &Arc<Self>, run: &[(PageIndex, Pfn)]) -> Option<IoBuf> {
        let ranges = run
            .iter()
            .map(|&(_, pfn)| self.pages_ops.page_ptr(pfn).map(|p| (p, PAGE_BYTES)))
            .collect::<Option<Vec<_>>>()?;
        self.io.fetch_add(1, Ordering::SeqCst);
        Some(IoBuf::Lent(PageRun {
            ranges,
            object: Arc::clone(self),
            hold: None,
        }))
    }

    /// Page `index` held in place and lent by address (what FreeBSD's
    /// `sendfile` does with `vm_page_grab` and `VM_ALLOC_WIRED`): read from
    /// the pager if need be (may sleep: call with no map lock held), or a
    /// hole with no pager behind it filled with a new zeroed page, as
    /// `sendfile_swapin` does. The hold is on this page alone, for as long
    /// as the run lasts: the rest of the object is reclaimed as ever.
    /// `Ok(None)` if pages have no fixed place.
    ///
    /// # Errors
    ///
    /// The pager's failure, or no memory for the page.
    pub fn lend_page(self: &Arc<Self>, index: PageIndex) -> Result<Option<PageRun>, LookupError> {
        if self.device.is_some() {
            return Ok(None);
        }
        // Keeps the page from being reclaimed until its own hold is on it.
        let _io = self.io();
        loop {
            let pfn = match self.page_or_fill(index, true, false) {
                Ok(Some(pfn)) => pfn,
                // Cut short meanwhile: the caller reads it the usual way,
                // which stops at the end.
                Err(LookupError::PastEnd) if self.pager.is_some() => return Ok(None),
                Ok(None) | Err(LookupError::PastEnd) => {
                    self.get_or_insert(index, None)
                        .ok_or(if index >= self.limit() {
                            LookupError::PastEnd
                        } else {
                            LookupError::OutOfMemory
                        })?
                }
                Err(e) => return Err(e),
            };
            let Some(p) = self.pages_ops.page_ptr(pfn) else {
                return Ok(None);
            };
            let hold = {
                let mut inner = self.inner.lock();
                match inner.pages.get(&index) {
                    Some(page) if page.pfn == pfn && !page.paging => {}
                    // Gone, or on its way to the swap device: again.
                    _ => continue,
                }
                Arc::clone(inner.lent.entry(index).or_default())
            };
            self.forget_copy(index);
            return Ok(Some(PageRun {
                ranges: alloc::vec![(p, PAGE_BYTES)],
                object: Arc::clone(self),
                hold: Some(hold),
            }));
        }
    }

    /// Marks the pages held in `[start, end)` dirty again (a write of them
    /// failed, or was not started).
    pub fn redirty(&self, start: PageIndex, end: PageIndex) {
        self.inner.lock().redirty(start, end);
    }

    /// Cuts the object to `pages` pages: those past it go
    /// (`vm_object_page_remove`), out of every mapping first if the object
    /// is mapped.
    pub fn truncate(self: &Arc<Self>, s: &Sleepable, pages: PageIndex) {
        let mut inner = self.inner.lock();
        // A transfer needs no reference of its own to be reading a page.
        if Arc::strong_count(self) > 1 || self.io.load(Ordering::SeqCst) != 0 {
            drop(inner);
            self.cut(s, pages, PageIndex::MAX);
            return;
        }
        let doomed = inner.pages.split_off(&pages);
        // Nobody else holds the object, so no loan is out.
        inner.lent.retain(|&i, _| i < pages);
        // The dirty ones among them are no longer counted.
        if inner.dirty_n != 0 {
            let gone = doomed.values().filter(|p| p.dirty).count();
            inner.cleaned(gone);
        }
        drop(inner);
        self.drop_swapped(pages, PageIndex::MAX);
        for page in doomed.into_values() {
            self.pages_ops.free(page.pfn);
        }
    }

    /// Gives up pages `[start, end)` (`vm_object_page_remove`), as
    /// [`truncate`](Self::truncate) does those past the end: they read as
    /// zeros from now.
    pub fn deallocate(self: &Arc<Self>, s: &Sleepable, start: PageIndex, end: PageIndex) {
        // A transfer may begin between any two looks.
        if Arc::strong_count(self) != 1 || !self.try_free_range(start, end) {
            self.cut(s, start, end);
        }
    }

    /// Takes pages `[start, end)` out of an object others hold, removes
    /// every mapping of them ([`PageOps::unmap`]) and frees them, a batch
    /// at a time: there may be more of them than a list has room for. One
    /// pass in index order: a page a fault puts back behind it stays (past
    /// a new end none can be put). A page lent to a transfer, or taken out
    /// while another transfer is under way, becomes an orphan. Takes the
    /// locks of the maps that hold the object: call with none of them held.
    fn cut(self: &Arc<Self>, s: &Sleepable, start: PageIndex, end: PageIndex) {
        // Held to the end: the page daemon takes none.
        let _io = self.io();
        self.wait_paging(start, end);
        self.drop_swapped(start, end);
        let mut out: Vec<Evicted> = Vec::with_capacity(DROP_BATCH);
        let mut loans: [Option<Arc<()>>; DROP_BATCH] = [const { None }; DROP_BATCH];
        let mut stays = [false; DROP_BATCH];
        let mut from = start;
        while from < end {
            {
                let mut inner = self.inner.lock();
                // Looked at under the lock: a transfer takes its guard
                // before it looks its pages up under it.
                let busy = self.io.load(Ordering::SeqCst) > 1;
                let mut at = [0; DROP_BATCH];
                let mut n = 0;
                for (i, _) in inner.pages.range(from..end).take(DROP_BATCH) {
                    at[n] = i;
                    n += 1;
                }
                let mut dirty = 0;
                for &index in &at[..n] {
                    let Some(page) = inner.pages.remove(&index) else {
                        continue;
                    };
                    let k = out.len();
                    // Its loan goes with it, not to a later page there.
                    loans[k] = inner.lent.remove(&index).filter(|hold| !loan_over(hold));
                    stays[k] = busy || loans[k].is_some();
                    dirty += usize::from(page.dirty);
                    out.push(Evicted {
                        object: Arc::clone(self),
                        index,
                        pfn: page.pfn,
                    });
                }
                if dirty != 0 {
                    inner.cleaned(dirty);
                }
            }
            let Some(last) = out.last() else {
                break;
            };
            from = last.index.saturating_add(1);
            // Mapped, or no longer: a mapping made from here on finds the
            // pages gone.
            if self.is_mapped() {
                self.pages_ops.unmap(s, &out);
            }
            let mut kept = LinkedList::new();
            let mut n = 0;
            for (k, page) in out.drain(..).enumerate() {
                if stays[k] {
                    kept.push_back(Orphan {
                        pfn: page.pfn,
                        loan: loans[k].take(),
                    });
                    n += 1;
                } else {
                    page.free();
                }
            }
            self.keep_orphans(kept, n);
        }
        // One the page daemon finished writing out meanwhile.
        self.drop_swapped(start, end);
    }

    /// Adds `n` orphans, made outside the lock (joining lists allocates
    /// nothing).
    fn keep_orphans(&self, mut orphans: LinkedList<Orphan>, n: usize) {
        if n == 0 {
            return;
        }
        let mut inner = self.inner.lock();
        inner.orphans.append(&mut orphans);
        self.orphaned.fetch_add(n, Ordering::SeqCst);
    }

    /// Frees the orphans no loan holds, if no transfer is under way.
    fn reap_orphans(&self) {
        let list = {
            let mut inner = self.inner.lock();
            if self.io.load(Ordering::SeqCst) != 0 {
                return;
            }
            core::mem::take(&mut inner.orphans)
        };
        let mut held = LinkedList::new();
        let (mut kept, mut gone) = (0, 0);
        for orphan in list {
            if orphan.loan.as_ref().is_some_and(|l| !loan_over(l)) {
                held.push_back(orphan);
                kept += 1;
            } else {
                self.pages_ops.free(orphan.pfn);
                gone += 1;
            }
        }
        self.orphaned.fetch_sub(kept + gone, Ordering::SeqCst);
        self.keep_orphans(held, kept);
    }

    /// Pages this object holds itself.
    #[must_use]
    pub fn resident(&self) -> usize {
        self.inner.lock().pages.len()
    }

    /// How many of pages `[first, first + pages)` are out on a swap device, in this object and
    /// the ones below it that the window reaches (`vmspace_swap_count` for one entry): a page
    /// the object above holds, in memory or on swap, hides the one below.
    #[must_use]
    pub fn swapped_pages(self: &Arc<Self>, first: PageIndex, pages: u64) -> u64 {
        let mut count = 0;
        let (mut object, mut first, mut end) =
            (Arc::clone(self), first, first.saturating_add(pages));
        // A bounded walk: a chain is a few objects deep.
        for _ in 0..64 {
            let next = {
                let i = object.inner.lock();
                count += i.swapped.range(first..end).count() as u64;
                i.backing.as_ref().map(|(b, off)| (Arc::clone(b), *off))
            };
            let Some((below, off)) = next else {
                break;
            };
            first += off;
            end += off;
            object = below;
        }
        count
    }

    /// The object this one shadows, and the page offset into it.
    #[must_use]
    pub fn backing(&self) -> Option<(Arc<Self>, PageIndex)> {
        self.inner
            .lock()
            .backing
            .as_ref()
            .map(|(b, off)| (Arc::clone(b), *off))
    }

    /// How many objects deep the chain below this one is.
    #[must_use]
    pub fn depth(&self) -> usize {
        let mut depth = 0;
        let mut next = self.backing();
        while let Some((o, _)) = next {
            depth += 1;
            next = o.backing();
        }
        depth
    }

    /// Folds the backing object into this one while nothing else reaches
    /// it: its pages that this object does not shadow move up, the rest
    /// are freed, and this object takes over its backing.
    ///
    /// `this` must be the only path to the backing object besides
    /// references that are about to be dropped; the check is the backing
    /// object's reference count, which only this object holds.
    pub fn collapse(&self) {
        loop {
            let mut inner = self.inner.lock();
            let Some((backing, offset)) = inner.backing.take() else {
                return;
            };
            // Ours is the only reference: no other map or shadow can reach
            // it, or take a new reference, since all of those go through
            // an object that holds one.
            // A pager object's absent pages are its pager's, not zeros: it
            // never folds into a shadow.
            if Arc::strong_count(&backing) != 1 || backing.pager.is_some() {
                inner.backing = Some((backing, offset));
                return;
            }
            let mut below = backing.inner.lock();
            let mut freed = alloc::vec::Vec::new();
            // A page that moves up arrives clean: neither object writes
            // pages back (a shadow has no pager, and one with a pager
            // never folds). What the backing object counted dirty, its
            // drop takes off the count.
            for (index, mut page) in core::mem::take(&mut below.pages) {
                page.dirty = false;
                page.mapped_writable = false;
                // Not on its way out any more: the daemon's claim was on the
                // backing object, which is going.
                page.paging = false;
                // Only the window this object sees moves up; the rest of
                // the backing object is unreachable.
                // A copy of ours hides it, in memory or on the swap device.
                let moved = index
                    .checked_sub(offset)
                    .filter(|i| !inner.pages.contains_key(i) && !inner.swapped.contains_key(i));
                let copy = below.kept.remove(&index);
                if copy.is_some() {
                    backing.kept_n.fetch_sub(1, Ordering::AcqRel);
                }
                match moved {
                    Some(i) => {
                        if let Some(slot) = copy {
                            inner.kept.insert(i, slot);
                            self.kept_n.fetch_add(1, Ordering::AcqRel);
                        }
                        inner.pages.insert(i, page);
                    }
                    None => {
                        if let (Some(slot), Some(swap)) = (copy, swap_space()) {
                            swap.free(slot);
                        }
                        freed.push(page.pfn);
                    }
                }
            }
            // What the backing object had out on the swap device moves up the
            // same way.
            let mut moved_slots = 0;
            let mut released = 0;
            for (index, out) in core::mem::take(&mut below.swapped) {
                let moved = index
                    .checked_sub(offset)
                    .filter(|i| !inner.pages.contains_key(i) && !inner.swapped.contains_key(i));
                match moved {
                    Some(i) => {
                        inner.swapped.insert(i, out);
                        moved_slots += 1;
                    }
                    None => {
                        // Out of the window: gone with the backing object.
                        if let Some(swap) = swap_space() {
                            swap.free(out.slot);
                        }
                        released += 1;
                    }
                }
            }
            backing
                .swapped_n
                .fetch_sub(moved_slots + released, Ordering::AcqRel);
            self.swapped_n.fetch_add(moved_slots, Ordering::AcqRel);
            inner.backing = below.backing.take().map(|(o, off)| (o, off + offset));
            drop(below);
            drop(inner);
            for pfn in freed {
                self.pages_ops.free(pfn);
            }
            // `backing` is empty now and drops here.
        }
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        let inner = self.inner.get_mut();
        dirty_sub(inner.dirty_n);
        for page in core::mem::take(&mut inner.pages).into_values() {
            self.pages_ops.free(page.pfn);
        }
        for orphan in core::mem::take(&mut inner.orphans) {
            self.pages_ops.free(orphan.pfn);
        }
        if let Some(swap) = swap_space() {
            for out in core::mem::take(&mut inner.swapped).into_values() {
                swap.free(out.slot);
            }
            for slot in core::mem::take(&mut inner.kept).into_values() {
                swap.free(slot);
            }
        }
        // After the pages: a block all of whose pages came back is freed
        // whole by then.
        self.break_reservations();
        let inner = self.inner.get_mut();
        // Long chains would recurse through `Drop`; unlink them one at a
        // time instead, stopping at an object someone else still holds.
        let mut next = inner.backing.take();
        while let Some((held, _)) = next {
            // Not counted as mapped now; the last reference unwraps.
            let object = Arc::clone(&held);
            drop(held);
            match Arc::try_unwrap(object) {
                Ok(mut o) => next = o.inner.get_mut().backing.take(),
                Err(_) => break,
            }
        }
    }
}

impl core::fmt::Debug for Object {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let inner = self.inner.lock();
        f.debug_struct("Object")
            .field("pages", &inner.pages.len())
            .field("backing", &inner.backing.as_ref().map(|(_, off)| off))
            .finish()
    }
}

#[cfg(test)]
mod tests;
