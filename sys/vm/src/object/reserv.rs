// SPDX-License-Identifier: BSD-2-Clause
// Copyright (c) 2026 The AbyssBSD Project

//! Reservations (`vm_reserv.c`): a process's own anonymous memory takes its
//! pages from 2 MiB blocks of physical memory, each page at the place in the
//! block that matches its place in 2 MiB of addresses, so that a block whose
//! pages are all in use can be mapped by one large entry.
//!
//! A reservation is found by its physical block ([`Table`], as
//! `vm_reserv_array`), so that freeing a page finds it whichever object holds
//! the page by then. While it lasts, each of its frames is either **unused**,
//! the reservation's own, or **claimed**, an object's page. A claimed page
//! that is freed goes back to the reservation ([`Table::unclaim`], as
//! `vm_reserv_depopulate`), not to the buddy allocator; once none is claimed
//! the block is freed whole, which is what keeps 2 MiB blocks to be had.
//!
//! The block stays one block to the allocator while the reservation lasts,
//! taken and freed whole.
//!
//! A reservation is **broken** (`vm_reserv_break`: its block is split, the
//! unused frames go back through [`PageOps::release_reserved`], and the
//! claimed ones are ordinary pages from then on) when the object that made it goes with some still claimed
//! (pages moved to another object, or lent), or by [`reclaim`] when memory is
//! short, those longest unchanged first.
//!
//! Colour (`pg_color`): which object indices start a block. An object takes it
//! from the address of its first fault (`vm_object_color`).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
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
/// Claims and returns between a changing reservation's moves to the queue's
/// young end.
const REQUEUE: u16 = 64;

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

/// What a [`Table`] has done since it was made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Reservations made.
    pub made: u64,
    /// Faults that wanted one and got no block.
    pub failed: u64,
    /// Times one had its last unused frame claimed.
    pub filled: u64,
    /// Freed whole as their last claimed frame came back (`vm.reserv.freed`).
    pub freed: u64,
    /// Broken with frames still claimed, as their object went.
    pub broken: u64,
    /// Broken to give memory back (`vm.reserv.reclaimed`).
    pub reclaimed: u64,
}

#[derive(Default)]
struct Counts {
    made: AtomicU64,
    failed: AtomicU64,
    filled: AtomicU64,
    freed: AtomicU64,
    broken: AtomicU64,
    reclaimed: AtomicU64,
}

/// A place for the reservation of each 2 MiB block of a stretch of frames,
/// and the queue of those there. The owner of the frames ([`PageOps`]) holds
/// one.
pub struct Table {
    /// The stretches of blocks (`pfn / PAGES`) with places, in order and
    /// apart (`vm_reserv_array` under `VM_PHYSSEG_SPARSE`).
    spans: Box<[Span]>,
    /// Whether each block has a reservation, looked at by every free without
    /// a lock.
    active: Box<[AtomicBool]>,
    /// Whether the place's reservation has every frame claimed, for
    /// [`Self::full`] without its lock.
    complete: Box<[AtomicBool]>,
    held: Box<[PreemptLock<Option<Held>>]>,
    /// The places with reservations that have unused frames, longest
    /// unchanged first (`partpopq`). Taken inside a place's lock, never
    /// around one.
    queue: PreemptLock<Queue>,
    counts: Counts,
}

impl core::fmt::Debug for Table {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Table")
            .field("blocks", &self.active.len())
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

/// One stretch of blocks.
#[derive(Clone, Copy)]
struct Span {
    /// The first block's number, and how many follow it.
    first: u64,
    blocks: u64,
    /// The first block's place.
    place: usize,
}

/// No place, in the queue's links.
const NONE: u32 = u32::MAX;

/// A list through the places, so that no change to it allocates: pages are
/// freed by processes exiting for want of memory.
struct Queue {
    head: u32,
    tail: u32,
    links: Box<[Link]>,
    /// The last number given to a reservation.
    made: u64,
}

#[derive(Clone, Copy)]
struct Link {
    prev: u32,
    next: u32,
    /// The number of the reservation listed, zero if the place is not.
    listed: u64,
}

impl Queue {
    fn new(places: usize) -> Self {
        let off = Link {
            prev: NONE,
            next: NONE,
            listed: 0,
        };
        Self {
            head: NONE,
            tail: NONE,
            links: (0..places).map(|_| off).collect(),
            made: 0,
        }
    }

    /// Puts `place`, which holds reservation `number`, at the young end.
    fn push(&mut self, place: usize, number: u64) {
        let at = u32::try_from(place).unwrap_or(NONE);
        self.links[place] = Link {
            prev: self.tail,
            next: NONE,
            listed: number,
        };
        match self.tail {
            NONE => self.head = at,
            t => self.links[t as usize].next = at,
        }
        self.tail = at;
    }

    /// Takes `place` off the list; whether it was on it.
    fn remove(&mut self, place: usize) -> bool {
        let Link { prev, next, listed } = self.links[place];
        if listed == 0 {
            return false;
        }
        match prev {
            NONE => self.head = next,
            p => self.links[p as usize].next = next,
        }
        match next {
            NONE => self.tail = prev,
            n => self.links[n as usize].prev = prev,
        }
        self.links[place].listed = 0;
        true
    }

    /// Takes off the oldest: its place and its reservation's number.
    fn pop(&mut self) -> Option<(usize, u64)> {
        if self.head == NONE {
            return None;
        }
        let place = self.head as usize;
        let number = self.links[place].listed;
        self.remove(place);
        Some((place, number))
    }
}

/// One reservation.
struct Held {
    /// The object that made it ([`Object::owner`]), and the object index its
    /// block starts at.
    owner: u64,
    base: u64,
    /// A set bit for each frame claimed.
    claimed: [u64; WORDS],
    count: u64,
    /// Its number, and the changes since it last moved in the queue.
    number: u64,
    changes: u16,
}

impl Held {
    fn is_claimed(&self, at: u64) -> bool {
        self.claimed[(at / 64) as usize] & (1 << (at % 64)) != 0
    }

    fn flip(&mut self, at: u64) {
        self.claimed[(at / 64) as usize] ^= 1 << (at % 64);
    }

    /// Counts a change, and moves a changing reservation to the queue's young
    /// end, as `vm_reserv_populate` and `vm_reserv_depopulate` do (there at
    /// most once a tick; here once in so many changes, to keep the queue's
    /// lock off most faults).
    fn changed(&mut self, place: usize, queue: &PreemptLock<Queue>) {
        self.changes += 1;
        if self.changes < REQUEUE {
            return;
        }
        self.changes = 0;
        let mut queue = queue.lock();
        // Off it if `reclaim` has just taken it: it is about to be broken.
        if queue.remove(place) {
            queue.push(place, self.number);
        }
    }
}

/// Where the frame of a freed page now stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unclaimed {
    /// In no reservation: the caller frees it as any page.
    Ordinary,
    /// A reservation's unused frame again.
    Kept,
    /// As [`Unclaimed::Kept`], and it was the reservation's last claimed one:
    /// the reservation is forgotten, and the caller releases the block from
    /// this frame on ([`PageOps::release_block`]).
    Emptied(Pfn),
}

/// What claiming a frame of a reservation came to.
enum Claim {
    Got(Pfn),
    /// The frame is claimed already.
    Taken,
    /// The block has no reservation of this owner's.
    Gone,
}

impl Table {
    /// Places for the reservations of the blocks that meet any of the
    /// stretches of `frames`, which are in order.
    #[must_use]
    pub fn new(frames: impl IntoIterator<Item = Range<Pfn>>) -> Self {
        let mut spans: Vec<Span> = Vec::new();
        let mut places = 0;
        for r in frames {
            let (mut first, end) = (r.start.0 / PAGES, r.end.0.div_ceil(PAGES));
            // A block two stretches share has one place.
            if let Some(last) = spans.last_mut()
                && first <= last.first + last.blocks
            {
                first = last.first + last.blocks;
                let more = end.saturating_sub(first);
                last.blocks += more;
                places += usize::try_from(more).unwrap_or(0);
                continue;
            }
            spans.push(Span {
                first,
                blocks: end - first,
                place: places,
            });
            places += usize::try_from(end - first).unwrap_or(0);
        }
        Self {
            spans: spans.into_boxed_slice(),
            active: (0..places).map(|_| AtomicBool::new(false)).collect(),
            complete: (0..places).map(|_| AtomicBool::new(false)).collect(),
            held: (0..places).map(|_| PreemptLock::new(None)).collect(),
            queue: PreemptLock::new(Queue::new(places)),
            counts: Counts::default(),
        }
    }

    /// What it has done.
    #[must_use]
    pub fn stats(&self) -> Stats {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        Stats {
            made: get(&self.counts.made),
            failed: get(&self.counts.failed),
            filled: get(&self.counts.filled),
            freed: get(&self.counts.freed),
            broken: get(&self.counts.broken),
            reclaimed: get(&self.counts.reclaimed),
        }
    }

    /// The place of the block holding `pfn`, if the table covers it.
    fn place(&self, pfn: Pfn) -> Option<usize> {
        let block = pfn.0 / PAGES;
        let span = self.spans.iter().rev().find(|s| s.first <= block)?;
        let at = block - span.first;
        (at < span.blocks).then(|| span.place + usize::try_from(at).unwrap_or(0))
    }

    /// The first frame of the block with `place`, which is one of them.
    fn block(&self, place: usize) -> Pfn {
        let span = self.spans.iter().rev().find(|s| s.place <= place);
        let (first, from) = span.map_or((0, 0), |s| (s.first, s.place));
        Pfn((first + (place - from) as u64) * PAGES)
    }

    /// Whether `pfn` lies in a block that has a reservation.
    #[must_use]
    pub fn covers(&self, pfn: Pfn) -> bool {
        self.place(pfn)
            .is_some_and(|i| self.active[i].load(Ordering::Acquire))
    }

    /// Whether `pfn` is in a reservation all of whose frames are claimed
    /// (`vm_reserv_level_iffullpop`): its 2 MiB may be worth one mapping.
    #[must_use]
    pub fn full(&self, pfn: Pfn) -> bool {
        self.place(pfn)
            .is_some_and(|place| self.complete[place].load(Ordering::Acquire))
    }

    /// Makes the block at `first`, just handed out and in no reservation, one
    /// of `owner`'s for its index `base` on, with frame `at` claimed. `false`
    /// if the table has no place for it.
    fn insert(&self, first: Pfn, owner: u64, base: u64, at: u64) -> bool {
        let Some(place) = self.place(first) else {
            return false;
        };
        let mut slot = self.held[place].lock();
        assert!(slot.is_none(), "a block reserved twice");
        let number = {
            let mut queue = self.queue.lock();
            queue.made += 1;
            let number = queue.made;
            queue.push(place, number);
            number
        };
        let mut new = Held {
            owner,
            base,
            claimed: [0; WORDS],
            count: 1,
            number,
            changes: 0,
        };
        new.flip(at);
        *slot = Some(new);
        // Before the claimed frame is anyone's: whoever frees it sees this.
        self.active[place].store(true, Ordering::Release);
        self.counts.made.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Claims frame `at` of the block at `first` for `owner`'s index `base`
    /// on.
    fn claim(&self, first: Pfn, owner: u64, base: u64, at: u64) -> Claim {
        let Some(place) = self.place(first) else {
            return Claim::Gone;
        };
        let mut slot = self.held[place].lock();
        // Not the owner's reservation of another range, made of the same
        // block since this one was forgotten.
        let Some(held) = slot.as_mut().filter(|h| h.owner == owner && h.base == base) else {
            return Claim::Gone;
        };
        if held.is_claimed(at) {
            return Claim::Taken;
        }
        held.flip(at);
        held.count += 1;
        if held.count == PAGES {
            // Nothing to take back from a full one.
            self.queue.lock().remove(place);
            self.complete[place].store(true, Ordering::Release);
            self.counts.filled.fetch_add(1, Ordering::Relaxed);
        } else {
            held.changed(place, &self.queue);
        }
        Claim::Got(Pfn(first.0 + at))
    }

    /// A page at `pfn` is freed: takes the frame back if a reservation holds
    /// it (`vm_reserv_free_page`).
    ///
    /// # Safety
    ///
    /// `pfn` is a page being freed: no mapping, transfer or object reaches
    /// it any more, and the caller does nothing more with it but what the
    /// answer says. A frame taken back may be claimed again at once.
    ///
    /// # Panics
    ///
    /// If a reservation holds the frame unused: it is being freed twice.
    pub unsafe fn unclaim(&self, pfn: Pfn) -> Unclaimed {
        let Some(place) = self.place(pfn) else {
            return Unclaimed::Ordinary;
        };
        if !self.active[place].load(Ordering::Acquire) {
            return Unclaimed::Ordinary;
        }
        let mut slot = self.held[place].lock();
        // Broken since the look.
        let Some(held) = slot.as_mut() else {
            return Unclaimed::Ordinary;
        };
        let at = pfn.0 % PAGES;
        assert!(held.is_claimed(at), "a reserved frame freed unused");
        held.flip(at);
        held.count -= 1;
        if held.count == PAGES - 1 {
            self.complete[place].store(false, Ordering::Release);
            // Something to take back again.
            self.queue.lock().push(place, held.number);
        } else if held.count != 0 {
            held.changed(place, &self.queue);
        }
        if held.count != 0 {
            return Unclaimed::Kept;
        }
        self.queue.lock().remove(place);
        self.active[place].store(false, Ordering::Release);
        *slot = None;
        self.counts.freed.fetch_add(1, Ordering::Relaxed);
        Unclaimed::Emptied(self.block(place))
    }

    /// Forgets the reservation in `place` if `which` accepts it, and gives
    /// its unused frames back through `ops`, each run of them at once.
    /// Returns how many, or `None` if it left the place alone.
    fn break_if(
        &self,
        place: usize,
        ops: &dyn PageOps,
        which: impl FnOnce(&Held) -> bool,
    ) -> Option<u64> {
        let held = {
            let mut slot = self.held[place].lock();
            if !slot.as_ref().is_some_and(which) {
                return None;
            }
            let held = slot.take()?;
            self.queue.lock().remove(place);
            // Before the frees of its claimed frames find no reservation.
            // SAFETY: the block the reservation, which goes here, was made
            // of: neither split nor released.
            unsafe { ops.split_block(self.block(place)) };
            self.active[place].store(false, Ordering::Release);
            self.complete[place].store(false, Ordering::Release);
            held
        };
        // The frames still claimed are ordinary pages from here: their frees
        // find no reservation, and the block cannot be reserved anew while a
        // frame of it is out.
        let first = self.block(place);
        let mut at = 0;
        while at < PAGES {
            if held.is_claimed(at) {
                at += 1;
                continue;
            }
            let from = at;
            while at < PAGES && !held.is_claimed(at) {
                at += 1;
            }
            // SAFETY: clear bits say these frames of a block `ops` handed
            // out are neither claimed nor released, and the reservation,
            // which alone said so, is gone.
            unsafe { ops.release_reserved(Pfn(first.0 + from), at - from) };
        }
        Some(PAGES - held.count)
    }
}

/// Breaks reservations of `ops`'s, those longest unchanged first, until
/// `want` unused frames have gone back or none is left
/// (`vm_reserv_reclaim_inactive`). Returns how many went. Takes no object's
/// lock.
pub fn reclaim(ops: &dyn PageOps, want: u64) -> u64 {
    let Some(table) = ops.reservations() else {
        return 0;
    };
    let mut got = 0;
    while got < want {
        let oldest = table.queue.lock().pop();
        let Some((place, number)) = oldest else {
            break;
        };
        if let Some(n) = table.break_if(place, ops, |h| h.number == number) {
            got += n;
            table.counts.reclaimed.fetch_add(1, Ordering::Relaxed);
        }
    }
    got
}

/// The blocks one object has reserved, by the object index each starts at.
/// One may be gone from the table since, freed or broken.
pub(super) type Blocks = BTreeMap<u64, Pfn>;

impl Object {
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

    /// This object's name in a [`Table`], given at its first use and no
    /// other object's.
    fn owner(&self) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let name = self.reserver.load(Ordering::Relaxed);
        if name != 0 {
            return name;
        }
        let new = NEXT.fetch_add(1, Ordering::Relaxed);
        self.reserver
            .compare_exchange(0, new, Ordering::Relaxed, Ordering::Relaxed)
            .map_or_else(|first| first, |_| new)
    }

    /// Claims the frame for page `index` from the reservation starting at
    /// index `base`, making the reservation if the object holds nothing in
    /// its range. The frame's contents are unspecified, and it is the
    /// caller's, to fill ([`PageOps::claim`]) and then insert or free.
    pub(super) fn claim_reserved(&self, base: u64, index: u64) -> Option<Pfn> {
        let table = self.pages_ops.reservations()?;
        let at = index - base;
        {
            let mut inner = self.inner.lock();
            if let Some(claim) = inner.claim_in(table, self.owner(), base, at) {
                return claim;
            }
            // Pages there already: they are not in a block that this one
            // could be (`vm_reserv_alloc_page`'s look at the neighbours).
            if inner.holds_any(base, base + PAGES) {
                return None;
            }
        }
        // Allocated outside the lock.
        let Some(first) = self.pages_ops.reserve_block() else {
            table.counts.failed.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let made = {
            let mut inner = self.inner.lock();
            match inner.claim_in(table, self.owner(), base, at) {
                // Lost a race: someone else made it.
                Some(claim) => Err(claim),
                None if !inner.holds_any(base, base + PAGES)
                    && table.insert(first, self.owner(), base, at) =>
                {
                    inner.reserved.insert(base, first);
                    Ok(Pfn(first.0 + at))
                }
                None => Err(None),
            }
        };
        match made {
            Ok(pfn) => Some(pfn),
            Err(other) => {
                // SAFETY: the block is as `reserve_block` handed it out: no
                // reservation was made of it, and no one else knows of it.
                unsafe { self.pages_ops.release_block(first) };
                other
            }
        }
    }

    /// Breaks the reservations this object made whose frames its pages did
    /// not all give back (pages moved to another object, say), as it goes.
    pub(super) fn break_reservations(&mut self) {
        let owner = self.owner();
        let blocks: Blocks = core::mem::take(&mut self.inner.get_mut().reserved);
        let Some(table) = self.pages_ops.reservations() else {
            return;
        };
        for first in blocks.into_values() {
            let Some(place) = table.place(first) else {
                continue;
            };
            if table.active[place].load(Ordering::Acquire)
                && table
                    .break_if(place, self.pages_ops, |h| h.owner == owner)
                    .is_some()
            {
                table.counts.broken.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl super::Inner {
    /// Claims frame `at` of the reservation this object made at index `base`:
    /// `None` if it has none there (one gone since is forgotten), else the
    /// frame, unless it is claimed already.
    fn claim_in(&mut self, table: &Table, owner: u64, base: u64, at: u64) -> Option<Option<Pfn>> {
        let first = *self.reserved.get(&base)?;
        match table.claim(first, owner, base, at) {
            Claim::Got(pfn) => Some(Some(pfn)),
            Claim::Taken => Some(None),
            Claim::Gone => {
                self.reserved.remove(&base);
                None
            }
        }
    }

    /// Whether a page of `start..end` is here, in memory or on swap.
    fn holds_any(&self, start: u64, end: u64) -> bool {
        self.pages.range(start..end).next().is_some()
            || self.swapped.range(start..end).next().is_some()
    }
}
