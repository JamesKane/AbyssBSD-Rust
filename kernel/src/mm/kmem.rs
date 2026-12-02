// SPDX-License-Identifier: BSD-2-Clause
//! Heap blocks of single pages mapped in a row in kernel virtual memory
//! (FreeBSD's `kmem_malloc`, which `malloc` uses above 64 KiB): what a heap
//! request over a few pages gets, so that it needs no pages in a row and
//! cannot fail for want of them while memory is free.
//!
//! A free is deferred. It comes from any context, with interrupts off or
//! a spin lock held, and unmapping means a TLB shootdown that waits for
//! the other CPUs; so the freed block is only linked (through its own first
//! bytes: no allocation) onto a list, and the `kmem` thread unmaps it.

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

/// Whether `p` is in the arena.
pub(crate) fn contains(p: *const u8) -> bool {
    let a = p as u64;
    (KVA_BASE..KVA_BASE + KVA_SIZE).contains(&a)
}

/// `bytes` (a multiple of 4096) of fresh mapped pages, or `None`.
pub(crate) fn alloc(bytes: usize) -> Option<NonNull<u8>> {
    // Not before the kernel's own tables are the ones in use.
    if !READY.load(Ordering::Acquire) {
        return None;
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

/// Gives the block back, to be unmapped soon.
///
/// # Safety
///
/// `p` came from [`alloc`] with `bytes`, and is not used afterwards.
pub(crate) unsafe fn free(p: NonNull<u8>, bytes: usize) {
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
        // SAFETY: a block `free` linked; nothing else uses it.
        let Node { next, bytes } = unsafe { node.read() };
        let va = VirtAddr::new(node as u64);
        // In pieces: the list of frames an unmap collects is a heap block of
        // its own, which must stay small.
        let mut done = 0;
        while done < bytes {
            let n = (bytes - done).min(PIECE);
            super::unmap_and_free(va + done as u64, n as u64);
            LIMBO.fetch_sub(n / 4096, Ordering::Relaxed);
            done += n;
        }
        let _ = KVA.lock().free(va.get(), bytes as u64);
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
