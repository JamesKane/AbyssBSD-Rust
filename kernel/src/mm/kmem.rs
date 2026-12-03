// SPDX-License-Identifier: BSD-2-Clause
//! Heap blocks of single pages mapped in a row in kernel virtual memory
//! (FreeBSD's `kmem_malloc`, which `malloc` uses above 64 KiB): what a heap
//! request over a few pages gets, so that it needs no pages in a row and
//! cannot fail for want of them while memory is free.
//!
//! A few freed blocks of each size up to 64 KiB stay mapped for the next
//! request of that size, as FreeBSD's `malloc` keeps them in a zone's
//! buckets: a block mapped and unmapped for every request would cost each
//! its page tables and a TLB shootdown (a TLS record is over four pages).
//!
//! The unmapping of the others is deferred. A free comes from any context,
//! with interrupts off or a spin lock held, and unmapping means a TLB
//! shootdown that waits for the other CPUs; so the block is only linked
//! (through its own first bytes: no allocation) onto a list, and the `kmem`
//! thread unmaps it.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicPtr, Ordering};

use addr::VirtAddr;
use bootproto::layout::{KVA_BASE, KVA_SIZE};
use pt::Attrs;
use sched::Sleepable;

use super::KVA;

/// A freed block waiting to be unmapped: the header is the block's own
/// first bytes.
struct Node {
    next: *mut Node,
    bytes: usize,
}

/// The freed blocks, newest first.
static PENDING: AtomicPtr<Node> = AtomicPtr::new(core::ptr::null_mut());
/// Pages freed and not yet unmapped: on the list, or in the thread's hands.
static LIMBO: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Where the `kmem` thread waits.
static QUEUE: sched::WaitQueue = sched::WaitQueue::new();

/// The arena may be used: threads exist, so that a free can be done.
static READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The largest block kept mapped for reuse, in pages (64 KiB, as far as
/// FreeBSD's `malloc` serves from its zones).
const KEPT_PAGES: usize = 16;
/// How many freed blocks of each size are kept.
const KEEP: usize = 8;

/// The blocks kept, by their size in pages.
struct Kept {
    at: [[u64; KEEP]; KEPT_PAGES + 1],
    n: [usize; KEPT_PAGES + 1],
}

static KEPT: sync::SpinLock<Kept> = sync::SpinLock::new(Kept {
    at: [[0; KEEP]; KEPT_PAGES + 1],
    n: [0; KEPT_PAGES + 1],
});
/// Pages in the kept blocks.
static KEPT_N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// A kept block of `bytes`, if there is one.
fn reuse(bytes: usize) -> Option<NonNull<u8>> {
    let pages = bytes / 4096;
    if pages > KEPT_PAGES {
        return None;
    }
    let mut k = KEPT.lock();
    let n = k.n[pages].checked_sub(1)?;
    k.n[pages] = n;
    // Relaxed: a statistic.
    KEPT_N.fetch_sub(pages, Ordering::Relaxed);
    NonNull::new(k.at[pages][n] as *mut u8)
}

/// Keeps the block at `p`, of `bytes`, if there is room for its size.
fn keep(p: NonNull<u8>, bytes: usize) -> bool {
    let pages = bytes / 4096;
    if pages > KEPT_PAGES {
        return false;
    }
    let mut k = KEPT.lock();
    let n = k.n[pages];
    if n == KEEP {
        return false;
    }
    k.at[pages][n] = p.as_ptr() as u64;
    k.n[pages] = n + 1;
    // Relaxed: a statistic.
    KEPT_N.fetch_add(pages, Ordering::Relaxed);
    true
}

/// Gives up the kept blocks, to be unmapped soon: memory is short. Waits
/// for nothing.
pub(crate) fn trim() {
    for pages in 1..=KEPT_PAGES {
        // As many as are kept: frees meanwhile may keep more.
        for _ in 0..KEEP {
            let Some(p) = reuse(pages * 4096) else {
                break;
            };
            // SAFETY: a kept block of that size, which is no one's.
            unsafe { unmap_later(p, pages * 4096) };
        }
    }
}

/// Unmaps the kept blocks and every freed one now, for the tests that
/// count pages and addresses. From a thread that may wait for the other
/// CPUs.
#[cfg_attr(not(feature = "ktest"), allow(dead_code))]
pub(crate) fn flush() {
    trim();
    // The `kmem` thread may have a batch in hand.
    while LIMBO.load(Ordering::Relaxed) != 0 {
        drain();
        sched::yield_now();
    }
}

/// How many pages the kept blocks hold: neither the heap's nor free (for
/// the tests that count pages; at most 4.2 MiB).
#[cfg_attr(not(feature = "ktest"), allow(dead_code))]
pub(crate) fn pages_kept() -> u64 {
    KEPT_N.load(Ordering::Relaxed) as u64
}

/// Whether `p` is in the arena.
pub(crate) fn contains(p: *const u8) -> bool {
    let a = p as u64;
    (KVA_BASE..KVA_BASE + KVA_SIZE).contains(&a)
}

/// `bytes` (a multiple of 4096) of mapped pages, holding anything, or
/// `None`.
pub(crate) fn alloc(bytes: usize) -> Option<NonNull<u8>> {
    // Not before the kernel's own tables are the ones in use.
    if !READY.load(Ordering::Acquire) {
        return None;
    }
    if let Some(p) = reuse(bytes) {
        return Some(p);
    }
    let span = bytes as u64;
    let va = VirtAddr::new(KVA.lock().alloc(span, 4096).ok()?);
    if super::map_fresh(va, span, Attrs::KERNEL_RW).is_err() {
        // Cannot fail: the range was just allocated.
        let _ = KVA.lock().free(va.get(), span);
        return None;
    }
    NonNull::new(va.get() as *mut u8)
}

/// Gives the block back: kept for reuse, or to be unmapped soon.
///
/// # Safety
///
/// `p` came from [`alloc`] with `bytes`, and is not used afterwards.
pub(crate) unsafe fn free(p: NonNull<u8>, bytes: usize) {
    if !keep(p, bytes) {
        // SAFETY: per the caller's contract.
        unsafe { unmap_later(p, bytes) };
    }
}

/// Queues the block for the `kmem` thread to unmap.
///
/// # Safety
///
/// As [`free`].
unsafe fn unmap_later(p: NonNull<u8>, bytes: usize) {
    // Relaxed: a statistic.
    LIMBO.fetch_add(bytes / 4096, Ordering::Relaxed);
    let node = p.as_ptr().cast::<Node>();
    let mut head = PENDING.load(Ordering::Relaxed);
    loop {
        // SAFETY: the block is mapped, writable, at least a page, and no
        // longer anyone's.
        unsafe { node.write(Node { next: head, bytes }) };
        // Release: the node is written before it is found.
        match PENDING.compare_exchange_weak(head, node, Ordering::Release, Ordering::Relaxed) {
            Ok(_) => break,
            Err(h) => head = h,
        }
    }
    if head.is_null() {
        // The first of a batch wakes the thread.
        QUEUE.wake_one();
    }
}

/// How many pages have been freed and are still to be unmapped: neither
/// the heap's nor free yet (for the tests that count pages).
#[cfg_attr(not(feature = "ktest"), allow(dead_code))]
pub(crate) fn pages_in_limbo() -> u64 {
    LIMBO.load(Ordering::Relaxed) as u64
}

/// Unmaps every freed block and returns its frames and addresses.
pub(crate) fn drain() {
    // Acquire: pairs with the release of the push.
    let mut node = PENDING.swap(core::ptr::null_mut(), Ordering::Acquire);
    while !node.is_null() {
        // SAFETY: a block `unmap_later` linked; nothing else uses it.
        let Node { next, bytes } = unsafe { node.read() };
        let va = VirtAddr::new(node as u64);
        // In pieces: the list of frames an unmap collects is a heap block of
        // its own, which must stay small.
        let mut done = 0;
        while done < bytes {
            let n = (bytes - done).min(PIECE);
            super::unmap_and_free(va + done as u64, n as u64);
            done += n;
        }
        let _ = KVA.lock().free(va.get(), bytes as u64);
        // Out of limbo once its pages and its addresses are both back.
        LIMBO.fetch_sub(bytes / 4096, Ordering::Relaxed);
        node = next;
    }
}

/// The most unmapped at a time.
const PIECE: usize = 1 << 20;

/// The `kmem` thread's work: frees as blocks come.
fn thread(s: &Sleepable) {
    loop {
        QUEUE.wait_until(s, || !PENDING.load(Ordering::Acquire).is_null());
        drain();
    }
}

/// Starts the thread.
pub(crate) fn start() {
    if sched::Builder::new("kmem")
        .priority(sched::Priority::KERNEL)
        .spawn(thread)
        .is_err()
    {
        kprintln!("kmem: no thread to free with");
        return;
    }
    vm::dma::set_mapped_alias(dmap_alias);
    READY.store(true, Ordering::Release);
}

/// The direct-map address of the page at `p`, for a device's mapping of a
/// mapped heap block ([`vm::dma::set_mapped_alias`]).
pub(crate) fn dmap_alias(p: *const u8) -> Option<*mut u8> {
    if !contains(p) {
        return None;
    }
    let va = VirtAddr::new(p as u64);
    let t = super::translate(va)?;
    let alias = bootproto::layout::dmap(t.pa)?;
    Some(alias.get() as *mut u8)
}
