// SPDX-License-Identifier: BSD-2-Clause
//! Maps, objects, and faults together, against a simulated MMU: each test
//! process keeps its own page table and resolves its faults through
//! [`crate::fault::resolve`], as the kernel's trap handler will.

extern crate std;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Mutex;

use super::*;
use crate::Pfn;
use crate::fault::{Access, FaultError, resolve};

/// Fake physical memory: each page holds one number.
#[derive(Default)]
struct Pages {
    state: Mutex<(u64, HashMap<u64, u64>)>,
}

impl Pages {
    fn new() -> &'static Self {
        Box::leak(Box::default())
    }

    fn live(&self) -> usize {
        self.state.lock().unwrap().1.len()
    }

    fn get(&self, pfn: Pfn) -> u64 {
        *self
            .state
            .lock()
            .unwrap()
            .1
            .get(&pfn.0)
            .expect("read of a freed page")
    }

    fn set(&self, pfn: Pfn, value: u64) {
        *self
            .state
            .lock()
            .unwrap()
            .1
            .get_mut(&pfn.0)
            .expect("write to a freed page") = value;
    }

    fn alloc(&self, value: u64) -> Pfn {
        let mut s = self.state.lock().unwrap();
        s.0 += 1;
        let pfn = s.0;
        s.1.insert(pfn, value);
        Pfn(pfn)
    }
}

// SAFETY: no `page_ptr` of its own: the default lends no address.
unsafe impl PageOps for Pages {
    fn unmap(&self, _s: &sched::Sleepable, _cut: &[crate::object::Evicted]) {}

    fn alloc_zeroed(&self) -> Option<Pfn> {
        Some(self.alloc(0))
    }

    fn alloc_copy(&self, from: Pfn) -> Option<Pfn> {
        let v = self.get(from);
        Some(self.alloc(v))
    }

    fn alloc_filled(&self, fill: &mut dyn FnMut(&mut [u8])) -> Option<Pfn> {
        let mut page = std::vec![0u8; 4096];
        fill(&mut page);
        let v = u64::from_le_bytes(page[..8].try_into().unwrap());
        Some(self.alloc(v))
    }

    fn free(&self, pfn: Pfn) {
        assert!(
            self.state.lock().unwrap().1.remove(&pfn.0).is_some(),
            "double free of {pfn:?}"
        );
    }

    fn access(&self, pfn: Pfn, f: &mut dyn FnMut(crate::object::PageBytes<'_>)) {
        let mut page = std::vec![0u8; 4096];
        page[..8].copy_from_slice(&self.get(pfn).to_le_bytes());
        f(crate::object::PageBytes::over(&mut page));
        self.set(pfn, u64::from_le_bytes(page[..8].try_into().unwrap()));
    }
}

const BASE: u64 = 0x1000_0000;
const P: u64 = PAGE_SIZE;

fn va(page: u64) -> VirtAddr {
    VirtAddr::new(BASE + page * P)
}

fn range(first: u64, pages: u64) -> Range<VirtAddr> {
    va(first)..va(first + pages)
}

/// A process: its map and its page table.
struct Proc {
    pages: &'static Pages,
    map: VmMap,
    ptes: BTreeMap<u64, (Pfn, Prot)>,
    faults: usize,
    /// Pages a write copied into a shared object: (index, older frame).
    stale: Vec<(u64, Pfn)>,
}

impl Proc {
    fn new(pages: &'static Pages) -> Self {
        Self {
            pages,
            map: VmMap::new(VirtAddr::new(BASE)..VirtAddr::new(BASE + (1 << 30)), pages),
            ptes: BTreeMap::new(),
            faults: 0,
            stale: Vec::new(),
        }
    }

    fn mmap(&mut self, first: u64, n: u64) {
        self.map
            .insert(Entry::anonymous(range(first, n), Prot::RW, Prot::ALL))
            .unwrap();
    }

    /// The page an access reaches, faulting as the MMU would.
    fn access(&mut self, page: u64, access: Access) -> Result<Pfn, FaultError> {
        let need = match access {
            Access::Read | Access::Copy => Prot::READ,
            Access::Write => Prot::WRITE,
            Access::Execute => Prot::EXEC,
        };
        if let Some(&(pfn, prot)) = self.ptes.get(&page)
            && prot.contains(need)
        {
            return Ok(pfn);
        }
        self.faults += 1;
        let r = loop {
            match resolve(&mut self.map, va(page) + 123, access)? {
                crate::fault::Outcome::Map(r) => break r,
                // The map lock would be let go here.
                crate::fault::Outcome::Fill(o, i) => {
                    o.fill(i).map_err(|_| FaultError::PastEnd)?;
                }
                // The other processes' tables are the test's to clear.
                crate::fault::Outcome::Shared(old) => {
                    self.stale.push((old.index, old.pfn));
                }
            }
        };
        assert_eq!(r.page, va(page));
        self.ptes.insert(page, (r.pfn, r.prot));
        Ok(r.pfn)
    }

    fn read(&mut self, page: u64) -> Result<u64, FaultError> {
        let pfn = self.access(page, Access::Read)?;
        Ok(self.pages.get(pfn))
    }

    fn write(&mut self, page: u64, value: u64) -> Result<(), FaultError> {
        let pfn = self.access(page, Access::Write)?;
        self.pages.set(pfn, value);
        Ok(())
    }

    fn fork(&mut self) -> Self {
        let forked = self.map.fork().unwrap();
        for r in forked.write_protect {
            for (_, (_, prot)) in self.ptes.range_mut(page_of(r.start)..page_of(r.end)) {
                *prot = prot.without(Prot::WRITE);
            }
        }
        Self {
            pages: self.pages,
            map: forked.child,
            ptes: BTreeMap::new(),
            faults: 0,
            stale: Vec::new(),
        }
    }

    fn munmap(&mut self, first: u64, n: u64) {
        self.ptes.retain(|&p, _| p < first || p >= first + n);
        self.map.remove(range(first, n)).unwrap();
    }

    fn mprotect(&mut self, first: u64, n: u64, prot: Prot) -> Result<(), MapError> {
        self.map.protect(range(first, n), prot, None)?;
        for (_, (_, p)) in self.ptes.range_mut(first..first + n) {
            *p = Prot(p.0 & prot.0);
        }
        Ok(())
    }

    /// The depth of the object chain under `page`.
    fn depth(&self, page: u64) -> usize {
        self.map.entry(va(page)).unwrap().object().unwrap().depth()
    }
}

fn sleeper() -> sched::Sleepable {
    // SAFETY: a host test thread may sleep.
    unsafe { sched::Sleepable::assume() }
}

fn page_of(v: VirtAddr) -> u64 {
    (v.get() - BASE) / P
}

#[test]
fn anonymous_memory_reads_zero_and_keeps_writes() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.mmap(0, 4);
    assert_eq!(p.read(0), Ok(0));
    p.write(1, 7).unwrap();
    assert_eq!(p.read(1), Ok(7));
    // A read fault on private, unshared memory maps it writable at once.
    p.write(0, 1).unwrap();
    assert_eq!(p.faults, 2);
    assert_eq!(pages.live(), 2);
    drop(p);
    assert_eq!(pages.live(), 0);
}

#[test]
fn unmapped_and_protected_accesses_fail() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.mmap(0, 2);
    assert_eq!(p.read(5), Err(FaultError::NotMapped));
    assert_eq!(p.access(0, Access::Execute), Err(FaultError::Protection));
    p.mprotect(0, 1, Prot::READ).unwrap();
    assert_eq!(p.write(0, 1), Err(FaultError::Protection));
    assert_eq!(p.read(0), Ok(0));
    p.write(1, 1).unwrap();
}

#[test]
fn fork_copies_on_write() {
    let pages = Pages::new();
    let mut parent = Proc::new(pages);
    parent.mmap(0, 4);
    parent.write(0, 1).unwrap();
    let mut child = parent.fork();
    assert_eq!(child.read(0), Ok(1));
    child.write(0, 2).unwrap();
    assert_eq!(parent.read(0), Ok(1));
    parent.write(0, 3).unwrap();
    assert_eq!(child.read(0), Ok(2));
    assert_eq!(parent.read(0), Ok(3));
    drop(child);
    drop(parent);
    assert_eq!(pages.live(), 0);
}

#[test]
fn a_fork_protects_only_entries_written_since_the_last() {
    let pages = Pages::new();
    let mut parent = Proc::new(pages);
    parent.mmap(0, 4);
    parent.write(0, 1).unwrap();
    assert_eq!(parent.map.fork().unwrap().write_protect, [range(0, 4)]);
    // Still copy-on-write: no mapping of it can write.
    assert_eq!(parent.map.fork().unwrap().write_protect, []);
    // The test took the map's forks itself: its mappings go by hand.
    parent.ptes.clear();
    parent.write(0, 2).unwrap();
    assert_eq!(parent.map.fork().unwrap().write_protect, [range(0, 4)]);
}

#[test]
fn every_fork_keeps_what_its_parent_held_then() {
    let pages = Pages::new();
    let mut parent = Proc::new(pages);
    parent.mmap(0, 4);
    parent.write(0, 1).unwrap();
    let mut first = parent.fork();
    parent.write(0, 2).unwrap();
    // Two forks with nothing written between, then rights taken away and
    // given back, then another.
    let mut second = parent.fork();
    let mut third = parent.fork();
    parent.mprotect(0, 4, Prot::READ).unwrap();
    parent.mprotect(0, 4, Prot::RW).unwrap();
    let mut fourth = parent.fork();
    parent.write(0, 3).unwrap();
    assert_eq!(first.read(0), Ok(1));
    assert_eq!(second.read(0), Ok(2));
    assert_eq!(third.read(0), Ok(2));
    assert_eq!(fourth.read(0), Ok(2));
    assert_eq!(parent.read(0), Ok(3));
    drop((first, second, third, fourth, parent));
    assert_eq!(pages.live(), 0);
}

#[test]
fn a_zero_page_faulted_after_fork_stays_shared_until_written() {
    let pages = Pages::new();
    let mut parent = Proc::new(pages);
    parent.mmap(0, 4);
    parent.write(0, 1).unwrap();
    let mut child = parent.fork();
    // Page 1 was never touched: the child's read puts a zero page in the
    // shared object, mapped read-only.
    assert_eq!(child.read(1), Ok(0));
    assert_eq!(child.ptes[&1].1, Prot::READ);
    parent.write(1, 5).unwrap();
    assert_eq!(child.read(1), Ok(0));
    child.write(1, 6).unwrap();
    assert_eq!(parent.read(1), Ok(5));
    drop((parent, child));
    assert_eq!(pages.live(), 0);
}

#[test]
fn repeated_forks_do_not_grow_the_chain() {
    let pages = Pages::new();
    let mut parent = Proc::new(pages);
    parent.mmap(0, 4);
    parent.write(0, 1).unwrap();
    for i in 0..20 {
        let mut child = parent.fork();
        child.write(0, 100 + i).unwrap();
        drop(child);
        parent.write(0, i).unwrap();
        assert!(parent.depth(0) <= 1, "depth {}", parent.depth(0));
    }
    assert_eq!(parent.read(0), Ok(19));
    // Only the parent's page (and nothing collapsed away) is left.
    assert_eq!(pages.live(), 1);
}

#[test]
fn forks_whose_parent_writes_first_do_not_grow_the_chain() {
    // The parent writes while the child still lives (the shared object
    // then has two referrers and cannot fold), and the child goes after:
    // the next fork must fold what only the parent reaches by then.
    let pages = Pages::new();
    let mut parent = Proc::new(pages);
    parent.mmap(0, 4);
    parent.write(0, 1).unwrap();
    for i in 0..50 {
        let child = parent.fork();
        parent.write(0, i).unwrap();
        drop(child);
        assert!(
            parent.depth(0) <= 2,
            "depth {} after {i} forks",
            parent.depth(0)
        );
    }
    assert_eq!(parent.read(0), Ok(49));
}

#[test]
fn inheritance_share_zero_and_none() {
    let pages = Pages::new();
    let mut parent = Proc::new(pages);
    parent.mmap(0, 1);
    parent.mmap(1, 1);
    parent.mmap(2, 1);
    for page in 0..3 {
        parent.write(page, 9).unwrap();
    }
    parent.map.set_inherit(range(0, 1), Inherit::Share).unwrap();
    parent.map.set_inherit(range(1, 1), Inherit::Zero).unwrap();
    parent.map.set_inherit(range(2, 1), Inherit::None).unwrap();
    let mut child = parent.fork();
    child.write(0, 4).unwrap();
    assert_eq!(parent.read(0), Ok(4));
    assert_eq!(child.read(1), Ok(0));
    assert_eq!(child.read(2), Err(FaultError::NotMapped));
    assert_eq!(parent.read(1), Ok(9));
}

#[test]
fn sharing_a_copy_on_write_entry_shares_a_private_copy() {
    let pages = Pages::new();
    let mut a = Proc::new(pages);
    a.mmap(0, 1);
    a.write(0, 1).unwrap();
    let mut b = a.fork();
    // b shares its (still copy-on-write) page with its own child c.
    b.map.set_inherit(range(0, 1), Inherit::Share).unwrap();
    let mut c = b.fork();
    c.write(0, 2).unwrap();
    assert_eq!(b.read(0), Ok(2));
    assert_eq!(a.read(0), Ok(1));
}

#[test]
fn munmap_frees_what_only_it_mapped() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.mmap(0, 8);
    for page in 0..8 {
        p.write(page, page).unwrap();
    }
    p.munmap(2, 3);
    assert_eq!(pages.live(), 5);
    assert_eq!(p.read(2), Err(FaultError::NotMapped));
    assert_eq!(p.read(5), Ok(5));
    assert_eq!(p.map.entries().count(), 2);
    // Pages of an object shared by fork stay until the object goes, even
    // once the sharer is gone (the object is no longer one mapping's).
    let child = p.fork();
    p.munmap(0, 2);
    assert_eq!(pages.live(), 5);
    drop(child);
    assert_eq!(pages.live(), 5);
    p.munmap(5, 3);
    assert_eq!(pages.live(), 0);
}

#[test]
fn only_touched_memory_is_populated() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.mmap(0, 4);
    p.mmap(10, 4);
    assert!(!p.map.populated(&range(0, 14)));
    p.read(12).unwrap();
    assert!(p.map.populated(&range(0, 14)));
    assert!(p.map.populated(&range(13, 1)));
    assert!(!p.map.populated(&range(0, 10)));
}

#[test]
fn protect_checks_the_maximum_and_passes_over_holes() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.map
        .insert(Entry::anonymous(range(0, 2), Prot::READ, Prot::READ))
        .unwrap();
    p.mmap(3, 1);
    assert_eq!(p.mprotect(0, 1, Prot::RW), Err(MapError::Protection));
    // Page 2 is unmapped: no error, as on FreeBSD.
    assert_eq!(p.mprotect(0, 4, Prot::READ), Ok(()));
    p.mprotect(1, 1, Prot::NONE).unwrap();
    assert_eq!(p.map.entries().count(), 3);
    assert_eq!(p.read(1), Err(FaultError::Protection));
    assert_eq!(p.read(0), Ok(0));
}

/// Two processes share a shadow (a copy inherited, then shared with a
/// child): when one writes a page, the copy lands in the shadow, and the
/// other's mapping of the older page below must go, or it reads on from
/// it (kyua `sys/vm/shared_shadow_inval_test`).
#[test]
fn a_copy_into_a_shared_shadow_tells_of_the_stale_page() {
    let pages = Pages::new();
    let mut p1 = Proc::new(pages);
    p1.mmap(0, 2);
    p1.write(0, 1).unwrap();
    let mut p2 = p1.fork();
    p2.map.set_inherit(range(0, 2), Inherit::Share).unwrap();
    assert_eq!(p2.read(0), Ok(1));
    let below = p2.ptes[&0].0;
    let mut p3 = p2.fork();
    p3.write(0, 5).unwrap();
    assert_eq!(p3.stale, [(0, below)]);
    // What the kernel does with it: every mapping of that frame reached
    // through the shadow goes, and the next access finds the copy.
    p2.ptes.remove(&0);
    assert_eq!(p2.read(0), Ok(5));
    assert_eq!(p1.read(0), Ok(1));
    // A private copy tells of nothing.
    let mut p4 = p1.fork();
    p4.write(0, 9).unwrap();
    assert!(p4.stale.is_empty());
    p1.write(1, 2).unwrap();
    assert!(p1.stale.is_empty());
}

#[test]
fn protect_with_a_maximum_only_lowers_it() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.mmap(0, 4);
    let max = |p: &Proc, page| p.map.entry(va(page)).unwrap().max_prot;
    // PROT_MAX(READ) on the middle: the rest keeps its maximum.
    p.map
        .protect(range(1, 2), Prot::READ, Some(Prot::READ))
        .unwrap();
    assert_eq!(
        (max(&p, 0), max(&p, 1), max(&p, 3)),
        (Prot::ALL, Prot::READ, Prot::ALL)
    );
    assert_eq!(p.mprotect(1, 1, Prot::RW), Err(MapError::Protection));
    // A maximum is never raised again, nor may it leave out the rights.
    assert_eq!(
        p.map.protect(range(1, 1), Prot::READ, Some(Prot::RW)),
        Err(MapError::Protection)
    );
    assert_eq!(
        p.map.protect(range(0, 1), Prot::RW, Some(Prot::READ)),
        Err(MapError::Protection)
    );
    p.map
        .protect(range(1, 1), Prot::NONE, Some(Prot::NONE))
        .unwrap();
    assert_eq!(max(&p, 1), Prot::NONE);
    assert_eq!(max(&p, 2), Prot::READ);
}

#[test]
fn insert_rejects_bad_ranges() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.mmap(4, 4);
    let anon = |r| Entry::anonymous(r, Prot::RW, Prot::ALL);
    assert_eq!(p.map.insert(anon(range(6, 4))), Err(MapError::Overlap));
    assert_eq!(p.map.insert(anon(range(0, 5))), Err(MapError::Overlap));
    assert_eq!(
        p.map.insert(anon(va(0)..va(0) + 1)),
        Err(MapError::Misaligned)
    );
    assert_eq!(p.map.insert(anon(range(1, 0))), Err(MapError::Misaligned));
    let low = VirtAddr::new(BASE - P)..VirtAddr::new(BASE);
    assert_eq!(p.map.insert(anon(low)), Err(MapError::OutOfRange));
    p.map.insert(anon(range(0, 4))).unwrap();
    p.map.insert(anon(range(8, 1))).unwrap();
}

/// The lowest free `len` bytes at or above `hint` by looking at every
/// entry (the search before the chunks kept their widest hole).
fn naive_first_fit(
    map: &VmMap,
    len: u64,
    align: u64,
    hint: u64,
    limit: u64,
    from: u64,
) -> Option<u64> {
    let mut start = from.max(hint).next_multiple_of(align);
    loop {
        let end = start.checked_add(len)?;
        if end > limit {
            return None;
        }
        match map
            .entries
            .iter()
            .find(|e| e.start.get() < end && e.end.get() > start)
        {
            None => return Some(start),
            Some(e) => start = e.end.get().next_multiple_of(align),
        }
    }
}

#[test]
fn find_space_agrees_with_a_search_of_every_entry() {
    let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let pages = Pages::new();
    let mut map = VmMap::new(va(0)..va(1 << 16), pages);
    let bounds = map.bounds();
    let (lo, hi) = (bounds.start.get(), bounds.end.get());
    for round in 0..6000 {
        // Fill up, thin out, fill again: many entries with holes of all
        // widths.
        let fill = round % 3000 < 1800;
        let first = next() % (1 << 16);
        let pages_n = next() % 6 + 1;
        let r = range(first, pages_n);
        if fill {
            if r.end.get() <= hi {
                let _ = map.insert(Entry::anonymous(r, Prot::RW, Prot::ALL));
            }
        } else {
            let _ = map.remove(range(first, next() % 3 + 1));
        }
        for _ in 0..3 {
            let len = (next() % 12 + 1) * P;
            let align = P << (next() % 4);
            let hint = lo + (next() % (1 << 16)) * P;
            let limit = if next() % 4 == 0 {
                lo + (next() % (1 << 16)) * P
            } else {
                hi
            };
            let want = naive_first_fit(&map, len, align, hint, limit, lo)
                .map(VirtAddr::new)
                .or_else(|| naive_first_fit(&map, len, align, lo, limit, lo).map(VirtAddr::new));
            assert_eq!(
                map.find_space_below(len, align, VirtAddr::new(hint), VirtAddr::new(limit)),
                want,
                "round {round}: len {len:#x} align {align:#x} hint {hint:#x} limit {limit:#x}"
            );
        }
    }
}

#[test]
fn find_space_is_first_fit_above_the_hint() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.mmap(0, 2);
    p.mmap(3, 1);
    p.mmap(8, 1);
    assert_eq!(p.map.find_space(P, P, va(0)), Some(va(2)));
    assert_eq!(p.map.find_space(2 * P, P, va(0)), Some(va(4)));
    assert_eq!(p.map.find_space(4 * P, P, va(0)), Some(va(4)));
    assert_eq!(p.map.find_space(5 * P, P, va(0)), Some(va(9)));
    // Inside an entry: the gap after it.
    assert_eq!(p.map.find_space(P, P, va(3)), Some(va(4)));
    // Aligned: 16 KiB alignment from page 4 (BASE is 16 KiB aligned).
    assert_eq!(p.map.find_space(P, 4 * P, va(1)), Some(va(4)));
    assert_eq!(p.map.find_space(P, 8 * P, va(1)), Some(va(16)));
    // Wraps to the bottom when nothing fits above the hint.
    let top = p.map.bounds().end;
    p.map
        .insert(Entry::anonymous(
            VirtAddr::new(top.get() - 4 * P)..top,
            Prot::RW,
            Prot::ALL,
        ))
        .unwrap();
    assert_eq!(
        p.map.find_space(P, P, VirtAddr::new(top.get() - 2 * P)),
        Some(va(2))
    );
    assert_eq!(p.map.find_space(1 << 31, P, va(0)), None);
    // Below a limit: only what ends at or under it, wrapping to the
    // bottom.
    assert_eq!(p.map.find_space_below(P, P, va(3), va(5)), Some(va(4)));
    assert_eq!(p.map.find_space_below(2 * P, P, va(0), va(5)), None);
    assert_eq!(p.map.find_space_below(P, P, va(10), va(5)), Some(va(2)));
    assert_eq!(p.map.find_space(0, P, va(0)), None);
}

#[test]
fn clipped_entries_keep_their_object_offsets() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.mmap(0, 6);
    for page in 0..6 {
        p.write(page, 10 + page).unwrap();
    }
    p.ptes.clear();
    p.mprotect(2, 2, Prot::READ).unwrap();
    for page in 0..6 {
        assert_eq!(p.read(page), Ok(10 + page));
    }
    let mut c = p.fork();
    for page in 0..6 {
        assert_eq!(c.read(page), Ok(10 + page));
    }
    c.write(5, 1).unwrap();
    assert_eq!(p.read(5), Ok(15));
}

#[test]
fn a_long_chain_drops_without_recursing() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.mmap(0, 1);
    p.write(0, 1).unwrap();
    // Keep every generation alive, so nothing collapses.
    let mut keep = alloc::vec::Vec::new();
    for i in 0..10_000 {
        keep.push(p.fork());
        p.write(0, i).unwrap();
    }
    assert!(p.depth(0) >= 10_000);
    drop(keep);
    drop(p);
    assert_eq!(pages.live(), 0);
}

/// A file of `pages` pages whose page `i` holds `1000 + i`, counting fills.
struct File {
    pages: u64,
    fills: std::sync::atomic::AtomicU64,
}

impl crate::object::Pager for File {
    fn size(&self) -> u64 {
        self.pages
    }

    fn fill(&self, index: u64, page: &mut [u8]) -> Result<(), crate::object::PagerError> {
        self.fills
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        page.fill(0);
        page[..8].copy_from_slice(&(1000 + index).to_le_bytes());
        Ok(())
    }
}

/// A file that takes writes back, recording them.
struct WrittenFile {
    pages: u64,
    written: std::sync::Mutex<Vec<(u64, u64)>>,
}

impl crate::object::Pager for WrittenFile {
    fn size(&self) -> u64 {
        self.pages
    }

    fn fill(&self, index: u64, page: &mut [u8]) -> Result<(), crate::object::PagerError> {
        page.fill(0);
        page[..8].copy_from_slice(&(1000 + index).to_le_bytes());
        Ok(())
    }

    fn writes_back(&self) -> bool {
        true
    }

    fn write_back(&self, index: u64, page: &[u8]) -> Result<(), crate::object::PagerError> {
        let v = u64::from_le_bytes(page[..8].try_into().unwrap());
        self.written.lock().unwrap().push((index, v));
        Ok(())
    }
}

#[test]
fn shared_file_mappings_share_writes_and_track_dirt() {
    let pages = Pages::new();
    let file = Arc::new(WrittenFile {
        pages: 4,
        written: std::sync::Mutex::new(Vec::new()),
    });
    let object = crate::object::Object::with_pager(
        pages,
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    let mut a = Proc::new(pages);
    let mut b = Proc::new(pages);
    a.map
        .insert(
            Entry::shared(range(0, 4), Prot::RW, Prot::ALL, Arc::clone(&object), 0)
                .counting_writes(),
        )
        .unwrap();
    b.map
        .insert(
            Entry::shared(range(8, 4), Prot::RW, Prot::ALL, Arc::clone(&object), 0)
                .counting_writes(),
        )
        .unwrap();
    // A read maps a clean page without write; the write then faults again.
    assert_eq!(a.read(1), Ok(1001));
    assert!(!a.ptes[&1].1.contains(Prot::WRITE));
    assert!(!object.is_dirty(1));
    a.write(1, 42).unwrap();
    assert!(object.is_dirty(1));
    // One page for both mappings.
    assert_eq!(b.read(9), Ok(42));
    object.sync(0, 4).unwrap();
    assert_eq!(*file.written.lock().unwrap(), [(1, 42)]);
    // Mapped writable: it stays dirty, so later writes are not lost.
    assert!(object.is_dirty(1));
    // A fork shares the mapping.
    let mut c = a.fork();
    c.write(2, 7).unwrap();
    assert_eq!(a.read(2), Ok(7));
}

impl Proc {
    /// Maps `file` pages `[offset, offset + n)` at page `first`, private.
    fn map_file(
        &mut self,
        first: u64,
        n: u64,
        file: &Arc<crate::object::Object>,
        offset: u64,
        prot: Prot,
    ) {
        self.map
            .insert(Entry::private(
                range(first, n),
                prot,
                Prot::ALL,
                Arc::clone(file),
                offset,
            ))
            .unwrap();
    }
}

#[test]
fn dead_file_objects_do_not_pile_up() {
    let pages = Pages::new();
    let file = Arc::new(File {
        pages: 1,
        fills: std::sync::atomic::AtomicU64::new(0),
    });
    for _ in 0..100_000 {
        drop(crate::object::Object::with_pager(
            pages,
            Arc::clone(&file) as Arc<dyn crate::object::Pager>,
        ));
    }
    // Pruned each time the list reaches a power of two; other tests may
    // be holding a few.
    assert!(
        crate::object::paged_len() < 4096,
        "{}",
        crate::object::paged_len()
    );
}

#[test]
fn file_pages_are_filled_once_and_shared() {
    let pages = Pages::new();
    let file = Arc::new(File {
        pages: 4,
        fills: std::sync::atomic::AtomicU64::new(0),
    });
    let object = crate::object::Object::with_pager(
        pages,
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    let mut a = Proc::new(pages);
    let mut b = Proc::new(pages);
    // Text: read-only, at file page 1.
    a.map_file(0, 2, &object, 1, Prot::READ.union(Prot::EXEC));
    b.map_file(8, 2, &object, 1, Prot::READ.union(Prot::EXEC));
    assert_eq!(a.read(0), Ok(1001));
    assert_eq!(b.read(8), Ok(1001));
    assert_eq!(a.ptes[&0].0, b.ptes[&8].0, "one cached page");
    assert_eq!(file.fills.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(a.write(0, 5), Err(FaultError::Protection));

    // Data: private and writable; a write copies, the file page stays.
    a.map_file(4, 3, &object, 2, Prot::RW);
    assert_eq!(a.read(4), Ok(1002));
    a.write(4, 7).unwrap();
    assert_eq!(a.read(4), Ok(7));
    assert_eq!(b.read(9), Ok(1002));
    // Page 6 maps file page 4: past the end.
    assert_eq!(a.read(6), Err(FaultError::PastEnd));

    // Unmapping never frees cached file pages; the object's end does.
    a.munmap(0, 8);
    b.munmap(8, 2);
    assert_eq!(pages.live(), 2);
    drop(object);
    drop((a, b));
    assert_eq!(pages.live(), 0);
}

#[test]
fn fork_of_a_file_mapping_copies_on_write() {
    let pages = Pages::new();
    let file = Arc::new(File {
        pages: 2,
        fills: std::sync::atomic::AtomicU64::new(0),
    });
    let object = crate::object::Object::with_pager(pages, file as Arc<dyn crate::object::Pager>);
    let mut p = Proc::new(pages);
    p.map_file(0, 2, &object, 0, Prot::RW);
    p.write(0, 1).unwrap();
    for i in 1..6 {
        let mut c = p.fork();
        assert_eq!(c.read(0), Ok(i));
        assert_eq!(c.read(1), Ok(1001));
        c.write(1, 9).unwrap();
        drop(c);
        p.write(0, i + 1).unwrap();
        // The file object never folds into the private copy.
        assert!(p.depth(0) <= 2, "depth {}", p.depth(0));
    }
    assert_eq!(p.read(1), Ok(1001));
}

/// A file read in clusters of up to 8 pages, recording each run's length.
struct ClusterFile {
    pages: u64,
    runs: std::sync::Mutex<Vec<(u64, usize)>>,
}

impl crate::object::Pager for ClusterFile {
    fn size(&self) -> u64 {
        self.pages
    }

    fn max_run(&self) -> u64 {
        8
    }

    fn fill(&self, index: u64, page: &mut [u8]) -> Result<(), crate::object::PagerError> {
        self.fill_run(index, page)
    }

    fn fill_run(&self, index: u64, buf: &mut [u8]) -> Result<(), crate::object::PagerError> {
        self.runs.lock().unwrap().push((index, buf.len() / 4096));
        for (i, page) in (index..).zip(buf.as_chunks_mut::<4096>().0) {
            page.fill(0);
            page[..8].copy_from_slice(&(1000 + i).to_le_bytes());
        }
        Ok(())
    }

    fn writes_back(&self) -> bool {
        true
    }
}

#[test]
fn sequential_fills_read_ahead_and_random_ones_do_not() {
    let pages = Pages::new();
    let file = Arc::new(ClusterFile {
        pages: 20,
        runs: std::sync::Mutex::new(Vec::new()),
    });
    let object = crate::object::Object::with_pager(
        pages,
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    let mut a = Proc::new(pages);
    a.map_file(0, 20, &object, 0, Prot::READ);
    for i in 0..20 {
        assert_eq!(a.read(i), Ok(1000 + i));
    }
    // A read from the start counts as in order; the window doubles to the
    // pager's run, and stops at the end.
    assert_eq!(
        *file.runs.lock().unwrap(),
        [(0, 2), (2, 4), (6, 8), (14, 6)]
    );
    // Out of order: a page at a time.
    let other = crate::object::Object::with_pager(
        pages,
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    file.runs.lock().unwrap().clear();
    let mut b = Proc::new(pages);
    b.map_file(0, 20, &other, 0, Prot::READ);
    for i in [10, 3, 17] {
        assert_eq!(b.read(i), Ok(1000 + i));
    }
    assert_eq!(*file.runs.lock().unwrap(), [(10, 1), (3, 1), (17, 1)]);
}

#[test]
fn a_fault_out_of_order_reads_the_cluster_about_it() {
    let pages = Pages::new();
    let file = Arc::new(ClusterFile {
        pages: 20,
        runs: std::sync::Mutex::new(Vec::new()),
    });
    let object = crate::object::Object::with_pager(
        pages,
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    // The pager's runs are 8 pages here: the cluster is 8, aligned in the
    // file, behind the page as well as ahead; at the end it is short.
    for i in [10, 3, 17] {
        object.fill_for_fault(i).unwrap();
    }
    assert_eq!(*file.runs.lock().unwrap(), [(8, 8), (0, 8), (16, 4)]);
    // Those are in: no more reads.
    for i in [8, 15, 0, 7, 16, 19] {
        object.fill_for_fault(i).unwrap();
    }
    assert_eq!(file.runs.lock().unwrap().len(), 3);
}

/// Page memory at fixed addresses, so a pager can start fills into it
/// (as [`crate::object::Pager::start_run`] does on the kernel's pages).
#[derive(Default)]
struct HeldPages {
    state: Mutex<(u64, HashMap<u64, HeldPage>)>,
}

type HeldPage = Box<[u8; 4096]>;

impl HeldPages {
    fn alloc(&self, page: HeldPage) -> Pfn {
        let mut s = self.state.lock().unwrap();
        s.0 += 1;
        let pfn = s.0;
        s.1.insert(pfn, page);
        Pfn(pfn)
    }
}

// SAFETY: `page_ptr` returns the start of the page's own boxed bytes,
// which stay where they are until the page is freed.
unsafe impl PageOps for HeldPages {
    fn unmap(&self, _s: &sched::Sleepable, _cut: &[crate::object::Evicted]) {}

    fn alloc_zeroed(&self) -> Option<Pfn> {
        Some(self.alloc(Box::new([0; 4096])))
    }

    fn alloc_copy(&self, from: Pfn) -> Option<Pfn> {
        let page = self.state.lock().unwrap().1[&from.0].clone();
        Some(self.alloc(page))
    }

    fn alloc_filled(&self, fill: &mut dyn FnMut(&mut [u8])) -> Option<Pfn> {
        let mut page = Box::new([0; 4096]);
        fill(&mut page[..]);
        Some(self.alloc(page))
    }

    fn free(&self, pfn: Pfn) {
        assert!(
            self.state.lock().unwrap().1.remove(&pfn.0).is_some(),
            "double free of {pfn:?}"
        );
    }

    fn access(&self, pfn: Pfn, f: &mut dyn FnMut(crate::object::PageBytes<'_>)) {
        f(crate::object::PageBytes::over(
            &mut self.state.lock().unwrap().1.get_mut(&pfn.0).unwrap()[..],
        ));
    }

    fn page_ptr(&self, pfn: Pfn) -> Option<core::ptr::NonNull<u8>> {
        let mut s = self.state.lock().unwrap();
        core::ptr::NonNull::new(s.1.get_mut(&pfn.0)?.as_mut_ptr())
    }
}

/// A file read in runs of 4 pages started without waiting (as UFS's
/// clustered reads are), whose size can shrink (a truncate).
struct StartedFile {
    pages: std::sync::atomic::AtomicU64,
}

/// A run [`StartedFile`] started: already done.
struct Started;

impl crate::object::PendingFill for Started {
    fn wait(&mut self, pages: &crate::object::FreshPages) -> Result<(), crate::object::PagerError> {
        pages.zero(0, pages.len());
        Ok(())
    }

    fn commit(&self, insert: &mut dyn FnMut()) -> bool {
        insert();
        true
    }
}

impl crate::object::Pager for StartedFile {
    fn size(&self) -> u64 {
        self.pages.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn max_run(&self) -> u64 {
        4
    }

    fn fill(&self, _index: u64, page: &mut [u8]) -> Result<(), crate::object::PagerError> {
        page.fill(0);
        Ok(())
    }

    fn start_run(
        &self,
        _index: u64,
        _pages: &Arc<crate::object::FreshPages>,
    ) -> Option<Box<dyn crate::object::PendingFill>> {
        Some(Box::new(Started))
    }
}

#[test]
fn read_ahead_stops_at_an_end_that_moved_in() {
    let pages: &'static HeldPages = Box::leak(Box::default());
    let file = Arc::new(StartedFile {
        pages: std::sync::atomic::AtomicU64::new(40),
    });
    let object = crate::object::Object::with_pager(
        pages,
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    // In order: windows of 2 and 4 pages, then two more read ahead,
    // [6, 10) and [10, 14), then [14, 18) once [6, 10) is taken.
    for i in 0..7 {
        object.fill(i).unwrap();
    }
    // The file shrinks under the windows read ahead (fsx's truncate on the
    // Orange Pi): taking [10, 14) keeps reading ahead from 18, past the end.
    file.pages.store(12, std::sync::atomic::Ordering::Relaxed);
    object.fill(10).unwrap();
    object.fill(11).unwrap();
}

#[test]
fn clean_pages_nothing_maps_are_reclaimed() {
    let pages = Pages::new();
    let file = Arc::new(ClusterFile {
        pages: 4,
        runs: std::sync::Mutex::new(Vec::new()),
    });
    let object = crate::object::Object::with_pager(
        pages,
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    for i in 0..4 {
        object.fill(i).unwrap();
    }
    object.mark_dirty(2);
    // Mapped: kept.
    let mut a = Proc::new(pages);
    a.map_file(0, 4, &object, 0, Prot::READ);
    assert_eq!(Arc::clone(&object).drop_clean(usize::MAX), 0);
    drop(a);
    // A transfer under way: kept.
    let io = object.io();
    assert_eq!(Arc::clone(&object).drop_clean(usize::MAX), 0);
    drop(io);
    // Otherwise the clean ones go; the dirty one stays.
    assert_eq!(Arc::clone(&object).drop_clean(usize::MAX), 3);
    assert_eq!(object.resident(), 1);
    assert!(object.is_dirty(2));
    // And come back from the pager.
    file.runs.lock().unwrap().clear();
    object.fill(0).unwrap();
    assert_eq!(file.runs.lock().unwrap().len(), 1);
    // Mapped, after the file system let go: the mapping's reference alone
    // keeps the pages.
    let mut b = Proc::new(pages);
    b.map_file(0, 4, &object, 0, Prot::READ);
    object.disown();
    // `held` stands for the reclaimer's own reference.
    let held = Arc::clone(&object);
    drop(object);
    assert_eq!(held.drop_clean(usize::MAX), 0);
    drop(b);
    assert_eq!(held.drop_clean(usize::MAX), 1);
}

#[test]
fn reclaiming_looks_at_each_page_once() {
    let pages = Pages::new();
    let file = Arc::new(ClusterFile {
        pages: 1000,
        runs: std::sync::Mutex::new(Vec::new()),
    });
    let object = crate::object::Object::with_pager(
        pages,
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    for i in 0..1000 {
        object.fill(i).unwrap();
    }
    for i in (0..1000).step_by(10) {
        object.mark_dirty(i);
    }
    // 150 clean pages are the first 167 (17 of them dirty, every tenth
    // from 0): batches pick up where the last left off.
    let r = Arc::clone(&object).drop_clean_counted(150);
    assert_eq!(r.freed, 150);
    assert_eq!(r.scanned, 167);
    assert_eq!(object.resident(), 850);
    // The rest: 900 clean in all, each page looked at once.
    let r = Arc::clone(&object).drop_clean_counted(usize::MAX);
    assert_eq!(r.freed, 750);
    assert_eq!(r.scanned, 850);
    assert_eq!(object.resident(), 100);
}

/// Pages that come in aligned blocks of consecutive frames.
struct Blocks {
    next: std::sync::Mutex<u64>,
    live: std::sync::Mutex<std::collections::BTreeSet<u64>>,
}

// SAFETY: no `page_ptr` of its own: the default lends no address.
unsafe impl PageOps for Blocks {
    fn unmap(&self, _s: &sched::Sleepable, _cut: &[crate::object::Evicted]) {}

    fn alloc_zeroed(&self) -> Option<Pfn> {
        None
    }
    fn alloc_copy(&self, _: Pfn) -> Option<Pfn> {
        None
    }
    fn alloc_filled(&self, _: &mut dyn FnMut(&mut [u8])) -> Option<Pfn> {
        None
    }
    fn free(&self, pfn: Pfn) {
        assert!(self.live.lock().unwrap().remove(&pfn.0), "double free");
    }
    fn access(&self, _: Pfn, _: &mut dyn FnMut(crate::object::PageBytes<'_>)) {}
    fn alloc_block(&self, order: u32) -> Option<Pfn> {
        let n = 1u64 << order;
        let mut next = self.next.lock().unwrap();
        // A block is aligned to its size.
        let base = next.next_multiple_of(n);
        *next = base + n;
        self.live.lock().unwrap().extend(base..base + n);
        Some(Pfn(base))
    }
}

#[test]
fn an_object_is_made_of_aligned_runs_of_consecutive_frames() {
    let ops: &'static Blocks = Box::leak(Box::new(Blocks {
        next: std::sync::Mutex::new(0x10_0001),
        live: Default::default(),
    }));
    let object = Object::anonymous(ops);
    // A buffer at object page 4096, mapped from its page 8, 520 pages.
    object.populate_runs(4096 + 8, 520, 9, 4096);
    let pfn = |i: u64| object.resident_page(4096 + i).unwrap().0;
    for i in 8..528 {
        assert!(object.resident_page(4096 + i).is_some(), "page {i}");
    }
    assert!(object.resident_page(4096 + 7).is_none());
    assert!(object.resident_page(4096 + 528).is_none());
    // Runs: 8 pages at 8, 16 at 16, 32 at 32, ... 256 at 256; each starts
    // aligned in the buffer and in memory.
    for (start, len) in [
        (8u64, 8u64),
        (16, 16),
        (32, 32),
        (64, 64),
        (128, 128),
        (256, 256),
    ] {
        assert_eq!(pfn(start) % len, 0, "run at {start}");
        for k in 1..len {
            assert_eq!(pfn(start + k), pfn(start) + k, "run at {start}");
        }
    }
    // All of it freed with the object, a page at a time.
    drop(object);
    assert!(ops.live.lock().unwrap().is_empty());
}

#[test]
fn a_device_object_at_a_file_offset_has_its_pages_there_and_none_before() {
    use crate::object::MemAttr;
    let pages = Pages::new();
    // A graphics buffer: 4 pages at fake file offset 0x10_0000, physical
    // pages from 5000.
    let dev = Object::device_at(pages, Pfn(5000), 0x10_0000, 4, MemAttr::WriteCombining);
    assert!(dev.is_device());
    assert_eq!(dev.page_for_write(0x10_0000), Ok(Pfn(5000)));
    assert_eq!(dev.page_for_write(0x10_0003), Ok(Pfn(5003)));
    assert_eq!(dev.page_for_overwrite(0x10_0002), Ok(Pfn(5002)));
    assert_eq!(dev.resident_page(0x10_0001), Some(Pfn(5001)));
    // Before it and past it: not the device's.
    assert!(dev.page_for_write(0xf_ffff).is_err());
    assert!(dev.page_for_write(0x10_0004).is_err());
    assert_eq!(dev.resident_page(0), None);
}

#[test]
fn a_device_mapping_reaches_the_device_pages_write_combining() {
    use crate::object::MemAttr;
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    // Pages 1000 to 1003, mapped from the second.
    let dev = Object::device(pages, Pfn(1000), 4, MemAttr::WriteCombining);
    assert!(dev.is_device());
    p.map
        .insert(Entry::shared(
            range(0, 4),
            Prot::RW,
            Prot::ALL,
            Arc::clone(&dev),
            1,
        ))
        .unwrap();
    assert_eq!(p.access(0, Access::Write), Ok(Pfn(1001)));
    assert_eq!(p.access(2, Access::Read), Ok(Pfn(1003)));
    // Past the device's pages.
    assert_eq!(p.access(3, Access::Read), Err(FaultError::PastEnd));
    match resolve(&mut p.map, va(1), Access::Write) {
        Ok(crate::fault::Outcome::Map(r)) => {
            assert_eq!(
                (r.pfn, r.prot, r.attr),
                (Pfn(1002), Prot::RW, MemAttr::WriteCombining)
            );
        }
        _ => panic!("no mapping"),
    }
    // A child shares it, even inheriting a copy: there is none.
    let mut child = p.fork();
    assert_eq!(child.access(0, Access::Write), Ok(Pfn(1001)));
    p.map.set_inherit(range(0, 4), Inherit::Copy).unwrap();
    let mut child = p.fork();
    assert_eq!(child.access(0, Access::Write), Ok(Pfn(1001)));
    // Nothing was allocated, and unmapping frees nothing.
    p.munmap(0, 4);
    drop(child);
    drop(p);
    assert_eq!(pages.live(), 0);
}

/// Pages in [`SGROWSIZ`].
const GROW: u64 = SGROWSIZ / P;

/// A 1024-page stack at pages 0-1023 with a one-page guard.
fn stack(p: &mut Proc) {
    p.map
        .insert_stack(range(0, 1024), P, Prot::RW, Prot::ALL)
        .unwrap();
}

#[test]
fn a_stack_starts_with_its_top_mapped() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    stack(&mut p);
    let top = p.map.entry(va(1023)).unwrap();
    assert_eq!(top.role(), Role::Stack);
    assert_eq!(top.range(), range(1024 - GROW, GROW));
    let gap = p.map.entry(va(0)).unwrap();
    assert!(matches!(gap.role(), Role::StackGap { guard: P, .. }));
    assert_eq!(gap.range(), range(0, 1024 - GROW));
}

#[test]
fn an_access_below_grows_the_stack_to_it() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    stack(&mut p);
    // A few pages below the mapped top: one growth of SGROWSIZ.
    p.write(1024 - GROW - 3, 7).unwrap();
    assert_eq!(p.read(1024 - GROW - 3), Ok(7));
    assert_eq!(
        p.map.entry(va(0)).unwrap().range(),
        range(0, 1024 - 2 * GROW)
    );
    // Far below: straight there, in whole SGROWSIZ steps.
    p.write(100, 1).unwrap();
    let gap_end = p.map.entry(va(0)).unwrap().end();
    assert!(gap_end <= va(100) && (va(1024).get() - gap_end.get()).is_multiple_of(SGROWSIZ));
}

#[test]
fn the_guard_is_never_given() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    stack(&mut p);
    p.write(1, 1).unwrap();
    // Grown down to the guard, which stays.
    assert_eq!(p.map.entry(va(0)).unwrap().range(), range(0, 1));
    assert_eq!(p.read(0), Err(FaultError::Protection));
}

#[test]
fn the_main_stack_stops_at_its_limit() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    stack(&mut p);
    p.map.set_proc_stack(ProcStack {
        area: range(0, 1024),
        size: SGROWSIZ,
    });
    // Two growths' worth.
    p.map.set_stack_limit(3 * SGROWSIZ);
    p.write(1024 - 3 * GROW, 1).unwrap();
    assert_eq!(p.map.proc_stack().unwrap().size, 3 * SGROWSIZ);
    assert_eq!(p.write(1024 - 3 * GROW - 1, 1), Err(FaultError::Protection));
    // Raising the limit lets it grow on.
    p.map.set_stack_limit(4 * SGROWSIZ);
    p.write(1024 - 3 * GROW - 1, 1).unwrap();
}

#[test]
fn a_thread_stack_is_not_bound_by_the_limit() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    stack(&mut p);
    p.map.set_stack_limit(SGROWSIZ);
    p.write(10, 1).unwrap();
}

#[test]
fn mprotect_passes_guards_and_tells_the_gap() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    p.map.insert(Entry::guard(range(2000, 4))).unwrap();
    p.mmap(2004, 4);
    // Over a guard and memory: the guard is left alone.
    p.mprotect(2000, 8, Prot::READ).unwrap();
    assert_eq!(p.map.entry(va(2000)).unwrap().prot(), Prot::NONE);
    assert_eq!(p.map.entry(va(2004)).unwrap().prot(), Prot::READ);
    // Over a whole stack: what grows later is executable too.
    stack(&mut p);
    p.mprotect(0, 1024, Prot::ALL).unwrap();
    p.access(500, Access::Execute).unwrap();
    assert_eq!(p.map.entry(va(500)).unwrap().prot(), Prot::ALL);
}

#[test]
fn a_forked_stack_grows_on_its_own() {
    let pages = Pages::new();
    let mut p = Proc::new(pages);
    stack(&mut p);
    p.write(1023, 5).unwrap();
    let mut c = p.fork();
    c.write(900, 6).unwrap();
    assert_eq!(c.read(1023), Ok(5));
    // The parent's gap is untouched.
    assert_eq!(p.map.entry(va(900)).unwrap().prot(), Prot::NONE);
}

/// The instruction-cache "synced" bit of a file's page (ARCHITECTURE.md
/// §5.2): set after a sync, honored only for the same frame while clean
/// and with no writable shared mapping, and gone wherever the contents may
/// change or the page leaves.
#[test]
fn icache_synced_bit_follows_the_contents() {
    let pages = Pages::new();
    let file = Arc::new(ClusterFile {
        pages: 4,
        runs: std::sync::Mutex::new(Vec::new()),
    });
    let object = crate::object::Object::with_pager(
        pages,
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    let mut pfn = [Pfn(0); 4];
    for (i, p) in pfn.iter_mut().enumerate() {
        *p = object.fill(i as u64).unwrap();
    }
    // The file's own pages, through a shadow too.
    let shadow = crate::object::Object::shadow(Arc::clone(&object), 1);
    let (o, i) = shadow.code_page(0).unwrap();
    assert!(Arc::ptr_eq(&o, &object));
    assert_eq!(i, 1);
    // Anonymous memory keeps no bit.
    let anon = crate::object::Object::anonymous(pages);
    anon.get_or_insert(0, None).unwrap();
    assert!(anon.code_page(0).is_none());

    // Set, and honored for that frame only.
    assert!(!object.icache_synced(0, pfn[0]));
    object.set_icache_synced(0, pfn[0]);
    assert!(object.icache_synced(0, pfn[0]));
    assert!(!object.icache_synced(0, pfn[1]));
    // A wrong frame sets nothing.
    object.set_icache_synced(1, pfn[0]);
    assert!(!object.icache_synced(1, pfn[1]));

    // Written: gone, and not set again while dirty.
    object.mark_dirty(0);
    assert!(!object.icache_synced(0, pfn[0]));
    object.set_icache_synced(0, pfn[0]);
    assert!(!object.icache_synced(0, pfn[0]));

    // The write paths' lookups clear it before the caller writes.
    object.set_icache_synced(1, pfn[1]);
    object.page_for_write(1).unwrap();
    assert!(!object.icache_synced(1, pfn[1]));
    object.set_icache_synced(2, pfn[2]);
    object.page_for_overwrite(2).unwrap();
    assert!(!object.icache_synced(2, pfn[2]));
    object.set_icache_synced(3, pfn[3]);
    object.page_filled(3, &mut |_| {}).unwrap();
    assert!(!object.icache_synced(3, pfn[3]));
    object.set_icache_synced(3, pfn[3]);
    object.forget_synced(3);
    assert!(!object.icache_synced(3, pfn[3]));

    // A writable shared mapping: every bit goes, none is honored or set
    // while it lasts.
    object.set_icache_synced(3, pfn[3]);
    object.add_writemappings(4096);
    assert!(!object.icache_synced(3, pfn[3]));
    object.set_icache_synced(3, pfn[3]);
    object.sub_writemappings(4096);
    assert!(!object.icache_synced(3, pfn[3]));

    // Truncated while someone else holds the object: zeroed in place, so
    // gone.
    object.set_icache_synced(3, pfn[3]);
    let held = Arc::clone(&object);
    held.truncate(&sleeper(), 3);
    assert!(!object.icache_synced(3, pfn[3]));
    drop(held);

    // A page that leaves and comes back starts without it.
    let file2 = Arc::new(ClusterFile {
        pages: 1,
        runs: std::sync::Mutex::new(Vec::new()),
    });
    let o2 = crate::object::Object::with_pager(pages, file2 as Arc<dyn crate::object::Pager>);
    let p = o2.fill(0).unwrap();
    o2.set_icache_synced(0, p);
    assert!(o2.icache_synced(0, p));
    assert_eq!(Arc::clone(&o2).drop_clean(usize::MAX), 1);
    let q = o2.fill(0).unwrap();
    assert!(!o2.icache_synced(0, q));
}

/// A file object of `n` pages that take writes back, all read in, and its
/// pager.
fn written_file(n: u64) -> (Arc<crate::object::Object>, Arc<WrittenFile>) {
    let file = Arc::new(WrittenFile {
        pages: n,
        written: std::sync::Mutex::new(Vec::new()),
    });
    let object = crate::object::Object::with_pager(
        Pages::new(),
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    for i in 0..n {
        object.fill(i).unwrap();
    }
    (object, file)
}

#[test]
fn dirty_pages_are_counted_through_mark_sync_and_redirty() {
    use crate::object::dirty_here;
    let before = dirty_here();
    let (object, file) = written_file(8);
    assert_eq!(object.dirty_pages(), 0);
    object.mark_dirty(1);
    object.mark_dirty(1);
    object.mark_dirty_run(3, 3);
    // Marked again: counted once.
    object.mark_dirty_run(4, 3);
    assert_eq!(object.dirty_pages(), 5);
    assert_eq!(dirty_here() - before, 5);
    for i in 0..8 {
        assert_eq!(object.is_dirty(i), [1, 3, 4, 5, 6].contains(&i), "page {i}");
    }
    // Part of them written back.
    object.sync(4, 6).unwrap();
    assert_eq!(*file.written.lock().unwrap(), [(4, 1004), (5, 1005)]);
    assert_eq!(object.dirty_pages(), 3);
    assert_eq!(dirty_here() - before, 3);
    // Dirty again, the clean and the dirty alike, each counted once.
    object.redirty(3, 6);
    assert_eq!(object.dirty_pages(), 5);
    assert_eq!(dirty_here() - before, 5);
    object.redirty(6, 3);
    assert_eq!(object.dirty_pages(), 5);
    // All written back: none left, and a second sync writes nothing.
    file.written.lock().unwrap().clear();
    object.sync(0, u64::MAX).unwrap();
    assert_eq!(
        *file.written.lock().unwrap(),
        [(1, 1001), (3, 1003), (4, 1004), (5, 1005), (6, 1006)]
    );
    assert_eq!(object.dirty_pages(), 0);
    assert_eq!(dirty_here() - before, 0);
    object.sync(0, u64::MAX).unwrap();
    assert_eq!(file.written.lock().unwrap().len(), 5);
    // A page marked after the count fell to none is found again.
    object.mark_dirty(7);
    object.mark_dirty(0);
    file.written.lock().unwrap().clear();
    object.sync(0, 8).unwrap();
    assert_eq!(*file.written.lock().unwrap(), [(0, 1000), (7, 1007)]);
    assert_eq!(dirty_here() - before, 0);
}

/// A file whose writes back fail, or are started without waiting.
struct WriteBehindFile {
    pages: u64,
    fail: bool,
    started: std::sync::Mutex<Vec<(u64, usize)>>,
}

impl crate::object::Pager for WriteBehindFile {
    fn size(&self) -> u64 {
        self.pages
    }

    fn fill(&self, _index: u64, page: &mut [u8]) -> Result<(), crate::object::PagerError> {
        page.fill(0);
        Ok(())
    }

    fn max_run(&self) -> u64 {
        4
    }

    fn writes_back(&self) -> bool {
        true
    }

    fn write_back(&self, _index: u64, _page: &[u8]) -> Result<(), crate::object::PagerError> {
        Err(crate::object::PagerError)
    }

    fn start_write_back_run(
        &self,
        index: u64,
        buf: crate::object::IoBuf,
        _object: alloc::sync::Weak<crate::object::Object>,
    ) -> Result<(), crate::object::IoBuf> {
        if self.fail {
            return Err(buf);
        }
        self.started.lock().unwrap().push((index, buf.len() / 4096));
        Ok(())
    }
}

#[test]
fn a_write_back_that_fails_or_does_not_start_leaves_its_pages_dirty() {
    use crate::object::dirty_here;
    let before = dirty_here();
    for fail in [true, false] {
        let file = Arc::new(WriteBehindFile {
            pages: 8,
            fail,
            started: std::sync::Mutex::new(Vec::new()),
        });
        let object = crate::object::Object::with_pager(
            Pages::new(),
            Arc::clone(&file) as Arc<dyn crate::object::Pager>,
        );
        for i in 0..8 {
            object.fill(i).unwrap();
        }
        object.mark_dirty_run(0, 3);
        object.mark_dirty(5);
        object.start_sync(0, 8);
        if fail {
            // Not started: dirty as before, and a sync that fails leaves
            // them so too (runs and single pages alike).
            assert_eq!(object.dirty_pages(), 4);
            assert!(object.sync(0, 8).is_err());
            assert_eq!(object.dirty_pages(), 4);
            assert!(object.is_dirty(0) && object.is_dirty(2) && object.is_dirty(5));
            assert!(!object.is_dirty(3));
            assert_eq!(dirty_here() - before, 4);
        } else {
            // Started, a run at a time: clean from then.
            assert_eq!(*file.started.lock().unwrap(), [(0, 3), (5, 1)]);
            assert_eq!(object.dirty_pages(), 0);
            assert_eq!(dirty_here() - before, 0);
        }
        drop(object);
        assert_eq!(dirty_here() - before, 0);
    }
}

#[test]
fn a_page_mapped_writable_stays_dirty_when_written_back() {
    use crate::object::dirty_here;
    let before = dirty_here();
    let (object, file) = written_file(4);
    object.mark_dirty(0);
    object.mark_mapped_writable(2);
    object.mark_mapped_writable(2);
    assert_eq!(object.dirty_pages(), 2);
    object.sync(0, 4).unwrap();
    assert_eq!(*file.written.lock().unwrap(), [(0, 1000), (2, 1002)]);
    assert!(!object.is_dirty(0));
    assert!(object.is_dirty(2));
    assert_eq!(object.dirty_pages(), 1);
    assert_eq!(dirty_here() - before, 1);
    // Each later write back takes it again; so does one only started
    // (this pager starts none, so it is written by the next sync).
    object.start_sync(0, 4);
    assert!(object.is_dirty(2));
    assert_eq!(object.dirty_pages(), 1);
    object.sync(0, 4).unwrap();
    assert_eq!(file.written.lock().unwrap().len(), 3);
    assert!(object.is_dirty(2));
    assert_eq!(dirty_here() - before, 1);
    // Dirty, it is never reclaimed.
    assert_eq!(Arc::clone(&object).drop_clean(usize::MAX), 3);
    assert_eq!(object.resident(), 1);
    drop(object);
    assert_eq!(dirty_here() - before, 0);
}

#[test]
fn pages_are_cleanable_once_their_writable_mappings_go() {
    use crate::object::dirty_here;
    let before = dirty_here();
    let (object, file) = written_file(4);
    let shared = |first, offset, pages| {
        Entry::shared(
            range(first, pages),
            Prot::RW,
            Prot::ALL,
            Arc::clone(&object),
            offset,
        )
        .counting_writes()
    };
    let pages = Pages::new();
    let mut a = VmMap::new(va(0)..va(1 << 18), pages);
    a.insert(shared(0, 0, 4)).unwrap();
    // What a write fault through it does.
    object.mark_mapped_writable(1);
    // A forked child shares the mapping.
    a.set_inherit(range(0, 4), Inherit::Share).unwrap();
    let mut child = a.fork().unwrap().child;
    // Part of the parent's goes, then all of it: the child's still writes.
    a.remove(range(2, 2)).unwrap();
    object.sync(0, 4).unwrap();
    assert!(object.is_dirty(1));
    a.remove(range(0, 2)).unwrap();
    object.sync(0, 4).unwrap();
    assert!(object.is_dirty(1));
    assert_eq!(file.written.lock().unwrap().len(), 2);
    // The last goes: written once more, as it may have been written
    // through since the last time, and clean from then.
    child.remove(range(0, 4)).unwrap();
    assert_eq!(object.writemappings(), 0);
    assert!(object.is_dirty(1));
    object.sync(0, 4).unwrap();
    assert_eq!(file.written.lock().unwrap().len(), 3);
    assert!(!object.is_dirty(1));
    object.sync(0, 4).unwrap();
    assert_eq!(file.written.lock().unwrap().len(), 3);
    assert_eq!(dirty_here() - before, 0);
    // Mapped writable again, it is held dirty again, until that goes.
    a.insert(shared(8, 0, 4)).unwrap();
    object.mark_mapped_writable(1);
    object.sync(0, 4).unwrap();
    assert!(object.is_dirty(1));
    drop(a);
    object.sync(0, 4).unwrap();
    assert!(!object.is_dirty(1));
    // And is then reclaimed.
    drop(child);
    assert_eq!(Arc::clone(&object).drop_clean(usize::MAX), 4);
    assert_eq!(dirty_here() - before, 0);
}

#[test]
fn dirty_pages_that_go_leave_the_count() {
    use crate::object::dirty_here;
    let before = dirty_here();
    // Cut off and freed.
    let (object, _file) = written_file(8);
    object.mark_dirty_run(2, 5);
    object.mark_mapped_writable(7);
    assert_eq!(dirty_here() - before, 6);
    object.truncate(&sleeper(), 4);
    assert_eq!(object.resident(), 4);
    assert_eq!(object.dirty_pages(), 2);
    assert_eq!(dirty_here() - before, 2);
    assert!(object.is_dirty(3) && !object.is_dirty(4));
    // Cut off while someone else holds the object: gone all the same, and
    // no longer held dirty by a mapping.
    let held = Arc::clone(&object);
    object.mark_mapped_writable(3);
    held.truncate(&sleeper(), 3);
    assert_eq!(object.resident(), 3);
    assert_eq!(object.dirty_pages(), 1);
    assert!(!object.is_dirty(3));
    drop(held);
    assert_eq!(dirty_here() - before, 1);
    // A range freed.
    object.mark_dirty_run(0, 2);
    assert_eq!(dirty_here() - before, 3);
    object.free_range(1, 3);
    assert_eq!(object.resident(), 1);
    assert_eq!(object.dirty_pages(), 1);
    assert_eq!(dirty_here() - before, 1);
    // Cut to nothing.
    object.truncate(&sleeper(), 0);
    assert_eq!(object.dirty_pages(), 0);
    assert_eq!(dirty_here() - before, 0);
    // An object dropped with dirty pages.
    let (object, _file) = written_file(8);
    object.mark_dirty_run(0, 8);
    assert_eq!(dirty_here() - before, 8);
    drop(object);
    assert_eq!(dirty_here() - before, 0);
}

#[test]
fn only_pages_held_are_marked_dirty() {
    use crate::object::dirty_here;
    let before = dirty_here();
    let file = Arc::new(WrittenFile {
        pages: 16,
        written: std::sync::Mutex::new(Vec::new()),
    });
    let object = crate::object::Object::with_pager(
        Pages::new(),
        Arc::clone(&file) as Arc<dyn crate::object::Pager>,
    );
    for i in [2, 3, 6, 9] {
        object.fill(i).unwrap();
    }
    object.mark_dirty_run(0, 8);
    object.mark_dirty(12);
    object.mark_mapped_writable(13);
    object.redirty(8, 16);
    assert_eq!(object.dirty_pages(), 4);
    assert_eq!(dirty_here() - before, 4);
    for i in 0..16 {
        assert_eq!(object.is_dirty(i), [2, 3, 6, 9].contains(&i), "page {i}");
    }
    // A page that comes later is clean.
    object.fill(12).unwrap();
    object.fill(13).unwrap();
    assert!(!object.is_dirty(12) && !object.is_dirty(13));
    object.sync(0, 16).unwrap();
    assert_eq!(
        *file.written.lock().unwrap(),
        [(2, 1002), (3, 1003), (6, 1006), (9, 1009)]
    );
    assert_eq!(dirty_here() - before, 0);
}

#[test]
fn an_object_that_writes_nothing_back_counts_no_dirty_pages() {
    use crate::object::dirty_here;
    let before = dirty_here();
    let pages = Pages::new();
    let file = Arc::new(File {
        pages: 4,
        fills: std::sync::atomic::AtomicU64::new(0),
    });
    let object = crate::object::Object::with_pager(pages, file as Arc<dyn crate::object::Pager>);
    let pfn = object.fill(0).unwrap();
    object.fill(1).unwrap();
    object.set_icache_synced(0, pfn);
    assert!(object.icache_synced(0, pfn));
    object.mark_dirty(0);
    object.mark_dirty_run(0, 2);
    object.mark_mapped_writable(1);
    // Written all the same: not synced for execution any more.
    assert!(!object.icache_synced(0, pfn));
    assert!(!object.is_dirty(0) && !object.is_dirty(1));
    assert_eq!(object.dirty_pages(), 0);
    assert_eq!(dirty_here() - before, 0);
    assert_eq!(Arc::clone(&object).drop_clean(usize::MAX), 2);
}

/// A transfer under way keeps the frames of pages cut off meanwhile, even
/// with no other reference to the object; they go when it ends.
#[test]
fn a_cut_leaves_a_transfer_its_frames() {
    let pages = Pages::new();
    let object = crate::object::Object::anonymous(pages);
    for i in 0..4 {
        object.get_or_insert(i, None).unwrap();
    }
    let io = object.io();
    let other = object.io();
    object.truncate(&sleeper(), 1);
    assert_eq!((object.resident(), pages.live()), (1, 4));
    drop(io);
    assert_eq!(pages.live(), 4, "one transfer is still under way");
    drop(other);
    assert_eq!(pages.live(), 1);
    drop(object);
    assert_eq!(pages.live(), 0);
}

/// Nothing is put past an object's end, by a fault that looked at the end
/// before it moved or by anyone else.
#[test]
fn nothing_is_put_past_the_end() {
    let pages = Pages::new();
    let object = crate::object::Object::anonymous(pages);
    object.set_limit(2);
    assert!(object.get_or_insert(1, None).is_some());
    assert!(object.get_or_insert(2, None).is_none());
    assert_eq!(pages.live(), 1);
}

/// A user's reservation: pages held, and a ceiling.
struct Budget {
    held: std::sync::atomic::AtomicU64,
    limit: u64,
}

impl Account for Budget {
    fn reserve(&self, pages: u64) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        if self.held.fetch_add(pages, SeqCst) + pages > self.limit {
            self.held.fetch_sub(pages, SeqCst);
            return false;
        }
        true
    }

    fn release(&self, pages: u64) {
        self.held
            .fetch_sub(pages, std::sync::atomic::Ordering::SeqCst);
    }
}

struct Who(Arc<Budget>);

impl Charger for Who {
    fn current(&self) -> Option<Arc<dyn Account>> {
        Some(Arc::clone(&self.0) as Arc<dyn Account>)
    }
}

fn held(b: &Budget) -> u64 {
    b.held.load(std::sync::atomic::Ordering::SeqCst)
}

#[test]
fn swap_is_reserved_for_private_writable_memory_and_given_back() {
    let budget = Arc::new(Budget {
        held: 0.into(),
        limit: 100,
    });
    let who: &'static Who = Box::leak(Box::new(Who(Arc::clone(&budget))));
    let mut map = VmMap::new(
        VirtAddr::new(0x10000)..VirtAddr::new(0x1000_0000),
        Pages::new(),
    );
    map.set_charger(who);
    let at = |p: u64| VirtAddr::new(0x10000 + p * PAGE_SIZE);
    // Memory that can never be written costs nothing; memory that can, costs its pages even
    // while it is read-only.
    map.insert(Entry::anonymous(at(0)..at(10), Prot::READ, Prot::READ))
        .unwrap();
    assert_eq!(held(&budget), 0);
    map.insert(Entry::anonymous(at(10)..at(30), Prot::READ, Prot::ALL))
        .unwrap();
    assert_eq!(held(&budget), 20);
    // Changing the rights within the maximum changes nothing.
    map.protect(at(10)..at(20), Prot::RW, None).unwrap();
    assert_eq!(held(&budget), 20);
    assert_eq!(
        map.insert(Entry::anonymous(at(40)..at(140), Prot::RW, Prot::ALL)),
        Err(MapError::NoReserve)
    );
    assert_eq!(held(&budget), 20);
    // Taking part of an entry back gives back that part.
    map.remove(at(10)..at(20)).unwrap();
    assert_eq!(held(&budget), 10);
    // A fork reserves the child's copy, or fails whole.
    let forked = map.fork().unwrap();
    assert_eq!(held(&budget), 20);
    drop(forked);
    assert_eq!(held(&budget), 10);
    map.insert(Entry::anonymous(at(50)..at(120), Prot::RW, Prot::ALL))
        .unwrap();
    assert_eq!(held(&budget), 80);
    assert!(map.fork().is_err());
    assert_eq!(held(&budget), 80);
    drop(map);
    assert_eq!(held(&budget), 0);
}
