// SPDX-License-Identifier: BSD-2-Clause
// Copyright (c) 2026 The AbyssBSD Project

//! Reservations (`vm_reserv.c`): a process's own anonymous memory takes its
//! pages from 2 MiB blocks of physical memory, each page at the place in the
//! block that matches its place in 2 MiB of addresses, so that a block whose
//! pages are all in use can be mapped by one large entry.
//!
//! Every frame of a block is in one of two states. An **unused** frame is the
//! reservation's: nothing else knows of it, and it goes back through
//! [`PageOps::release_reserved`]. Once a fault **claims** it, it is a page of
//! the object like any other, freed, moved or swapped as any other, and the
//! reservation never looks at it again, even after it is freed.
//!
//! A reservation lasts until all its frames are claimed, its object goes, the
//! whole of its range is given back, or [`reclaim`] takes its unused frames
//! when memory is short, those longest unfilled first.
//!
//! Colour (`pg_color`): which object indices start a block. An object takes it
//! from the address of its first fault (`vm_object_color`).

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use sync::PreemptLock;

use super::{Object, PageOps};
use crate::{PAGE_SIZE, Pfn, VirtAddr};

/// The buddy order of a reservation (`VM_LEVEL_0_ORDER`).
pub const ORDER: u32 = 9;
/// Pages in one.
pub const PAGES: u64 = 1 << ORDER;
const BYTES: u64 = PAGES * PAGE_SIZE;
const WORDS: usize = 1 << (ORDER - 6);
/// Claims between a filling reservation's moves to the queue's young end.
const REQUEUE: u64 = 64;

/// [`Object::color`] of an object that takes no reservations.
pub(super) const NEVER: u64 = u64::MAX;
/// [`Object::color`] of one that takes them and has had no fault.
pub(super) const UNSET: u64 = u64::MAX - 1;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether faults make reservations.
#[must_use]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Turns the making of reservations on or off. Those there stay.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Reservations made, and those whose unused frames were taken back for
/// want of memory (`vm.reserv.reclaimed`).
static MADE: AtomicU64 = AtomicU64::new(0);
static RECLAIMED: AtomicU64 = AtomicU64::new(0);

/// Reservations made since boot.
#[must_use]
pub fn made() -> u64 {
    MADE.load(Ordering::Relaxed)
}

/// Reservations [`reclaim`] has broken since boot.
#[must_use]
pub fn reclaimed() -> u64 {
    RECLAIMED.load(Ordering::Relaxed)
}

/// Every reservation with unused frames, the longest unfilled first: its object and the
/// object index its block starts at. Taken with no object's lock inside it.
static QUEUE: PreemptLock<Queue> = PreemptLock::new(Queue {
    next: 0,
    all: BTreeMap::new(),
});

struct Queue {
    next: u64,
    all: BTreeMap<u64, (Weak<Object>, u64)>,
}

/// One block, as its object holds it.
pub(super) struct Reservation {
    /// The block's first frame.
    first: Pfn,
    /// A set bit for each frame not claimed.
    unused: [u64; WORDS],
    left: u64,
    /// Its place in [`QUEUE`].
    seq: u64,
}

impl Reservation {
    fn new(first: Pfn) -> Self {
        Self {
            first,
            unused: [u64::MAX; WORDS],
            left: PAGES,
            seq: u64::MAX,
        }
    }

    /// Claims frame `at` of the block, if it is unused.
    fn claim(&mut self, at: u64) -> Option<Pfn> {
        let (word, bit) = ((at / 64) as usize, 1u64 << (at % 64));
        if self.unused[word] & bit == 0 {
            return None;
        }
        self.unused[word] &= !bit;
        self.left -= 1;
        Some(Pfn(self.first.0 + at))
    }

    /// Gives the unused frames back, each run of them at once (as
    /// `vm_reserv_break`); returns how many.
    fn release(self, ops: &dyn PageOps) -> u64 {
        let unused = |at: u64| self.unused[(at / 64) as usize] & (1 << (at % 64)) != 0;
        let mut at = 0;
        while at < PAGES {
            if !unused(at) {
                at += 1;
                continue;
            }
            let first = at;
            while at < PAGES && unused(at) {
                at += 1;
            }
            // SAFETY: the bits say these frames of the block `ops` handed
            // out are neither claimed nor released, and `self`, which alone
            // says so, goes here.
            unsafe { ops.release_reserved(Pfn(self.first.0 + first), at - first) };
        }
        self.left
    }
}

/// The reservations of one object, by the index each starts at.
pub(super) type Reservations = BTreeMap<u64, Reservation>;

/// Gives back everything in `held`, of an object that is going. The caller
/// holds no object's lock.
pub(super) fn release_all(held: Reservations, ops: &dyn PageOps) {
    if held.is_empty() {
        return;
    }
    {
        let mut queue = QUEUE.lock();
        for r in held.values() {
            queue.all.remove(&r.seq);
        }
    }
    for r in held.into_values() {
        r.release(ops);
    }
}

/// Breaks reservations, the oldest first, until `want` unused frames have
/// gone back or none is left (`vm_reserv_reclaim_inactive`). Returns how
/// many went. Takes objects' locks: not to be called with one held.
pub fn reclaim(want: u64) -> u64 {
    let mut got = 0;
    while got < want {
        let oldest = QUEUE.lock().all.pop_first();
        let Some((seq, (object, base))) = oldest else {
            break;
        };
        // Dead: its drop gives the frames back.
        let Some(object) = object.upgrade() else {
            continue;
        };
        let held = {
            let mut inner = object.inner.lock();
            if inner.reservations.get(&base).is_some_and(|r| r.seq == seq) {
                inner.reservations.remove(&base)
            } else {
                None
            }
        };
        if let Some(r) = held {
            got += r.release(object.pages_ops);
            RECLAIMED.fetch_add(1, Ordering::Relaxed);
        }
    }
    got
}

impl Object {
    /// Gives back the reservations lying wholly in `start..end`, one at a
    /// time and allocating nothing: an exiting process gets here, and may be
    /// exiting for want of memory.
    pub(super) fn release_reservations(&self, start: u64, end: u64) {
        loop {
            let taken = self.inner.lock().take_within(start, end);
            let Some(r) = taken else {
                break;
            };
            QUEUE.lock().all.remove(&r.seq);
            r.release(self.pages_ops);
        }
    }

    /// The index a reservation for a fault on page `index`, mapped at `page`
    /// by an entry covering `entry`, would start at: `None` if reservations
    /// are off, the object takes none, or the 2 MiB of addresses around
    /// `page` is not the entry's whole or does not line up with the object's
    /// colour.
    pub(crate) fn reservation_at(
        &self,
        page: VirtAddr,
        index: u64,
        entry: Range<VirtAddr>,
    ) -> Option<u64> {
        if !enabled() {
            return None;
        }
        let mut color = self.color.load(Ordering::Relaxed);
        if color == NEVER {
            return None;
        }
        let here = (page.get() / PAGE_SIZE).wrapping_sub(index) % PAGES;
        if color == UNSET {
            color = self
                .color
                .compare_exchange(UNSET, here, Ordering::Relaxed, Ordering::Relaxed)
                .map_or_else(|set| set, |_| here);
        }
        if color != here {
            return None;
        }
        let at = index.wrapping_add(color) % PAGES;
        let start = page.get().checked_sub(at * PAGE_SIZE)?;
        if start < entry.start.get() || start.checked_add(BYTES)? > entry.end.get() {
            return None;
        }
        let base = index.checked_sub(at)?;
        (base.checked_add(PAGES)? <= self.limit()).then_some(base)
    }

    /// Claims the frame for page `index` from the reservation starting at
    /// `base`, making the reservation if the object holds nothing in its
    /// range yet. The frame's contents are unspecified, and it is the
    /// caller's, to fill ([`PageOps::claim`]) and then insert or free.
    pub(super) fn claim_reserved(self: &Arc<Self>, base: u64, index: u64) -> Option<Pfn> {
        let at = index - base;
        {
            let mut inner = self.inner.lock();
            if inner.reservations.contains_key(&base) {
                return inner.claim(base, at);
            }
            // Pages there already: they are not in a block that this one
            // could be (`vm_reserv_alloc_page`'s look at the neighbours).
            if inner.holds_any(base, base + PAGES) {
                return None;
            }
        }
        // Allocated outside the lock.
        let first = self.pages_ops.reserve_block()?;
        let (pfn, spare, seq) = {
            let mut inner = self.inner.lock();
            if inner.reservations.contains_key(&base) || inner.holds_any(base, base + PAGES) {
                (inner.claim(base, at), Some(Reservation::new(first)), None)
            } else {
                // Numbered under both locks, so that a number in the object
                // is always one the queue is about to hold or holds.
                let mut r = Reservation::new(first);
                let pfn = r.claim(at);
                let seq = {
                    let mut queue = QUEUE.lock();
                    queue.next += 1;
                    let seq = queue.next;
                    queue.all.insert(seq, (Arc::downgrade(self), base));
                    seq
                };
                r.seq = seq;
                inner.reservations.insert(base, r);
                (pfn, None, Some(seq))
            }
        };
        if let Some(r) = spare {
            // Lost a race: someone else made it, or put a page there.
            r.release(self.pages_ops);
        }
        if seq.is_some() {
            MADE.fetch_add(1, Ordering::Relaxed);
        }
        pfn
    }
}

impl super::Inner {
    /// Whether a page of `start..end` is here, in memory or on swap.
    fn holds_any(&self, start: u64, end: u64) -> bool {
        self.pages.range(start..end).next().is_some()
            || self.swapped.range(start..end).next().is_some()
    }

    /// Claims frame `at` of the reservation at `base`, forgetting the
    /// reservation with its last one.
    fn claim(&mut self, base: u64, at: u64) -> Option<Pfn> {
        let r = self.reservations.get_mut(&base)?;
        let pfn = r.claim(at)?;
        if r.left == 0 {
            let seq = r.seq;
            self.reservations.remove(&base);
            QUEUE.lock().all.remove(&seq);
        } else if r.left % REQUEUE == 0 {
            // Still filling: to the young end, as `vm_reserv_populate` does
            // (there at most once a tick; here once so many claims, to keep
            // the queue's lock off most faults).
            let mut queue = QUEUE.lock();
            if let Some(entry) = queue.all.remove(&r.seq) {
                queue.next += 1;
                r.seq = queue.next;
                queue.all.insert(r.seq, entry);
            }
        }
        Some(pfn)
    }

    /// Takes out the first reservation lying wholly in `start..end`.
    fn take_within(&mut self, start: u64, end: u64) -> Option<Reservation> {
        if self.reservations.is_empty() || end.saturating_sub(start) < PAGES {
            return None;
        }
        let base = *self.reservations.range(start..=end - PAGES).next()?.0;
        self.reservations.remove(&base)
    }
}
