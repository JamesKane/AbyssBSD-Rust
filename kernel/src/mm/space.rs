// SPDX-License-Identifier: BSD-2-Clause
//! User address spaces: a `vm` map plus the page tables that mirror it
//! (FreeBSD's `vmspace` and `pmap`).
//!
//! The map is the truth; the tables are a cache of it, filled by faults.
//! Every operation takes the map lock (a sleepable mutex), changes the
//! map, and brings the tables in line before releasing it, so a fault and
//! an `munmap` never interleave. The tables themselves sit behind a spin
//! lock, held only while entries are edited; TLB shootdowns happen after
//! it is released.
//!
//! On x86_64 the tables' upper half is the kernel's (its root entries are
//! copied in, and all of them exist from boot), and TLB entries of other
//! CPUs are shot down with an IPI to the CPUs the space is loaded on. On
//! aarch64 the kernel lives in TTBR1, user tables in TTBR0 tagged with an
//! ASID, and invalidation broadcasts by ASID.

// Processes (P4.3) create address spaces; until then only the kernel tests
// do.
#![cfg_attr(not(feature = "ktest"), allow(dead_code))]

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use addr::{PhysAddr, VirtAddr};
use bootproto::layout::dmap;
use pt::{Attrs, Cache, PageTable};
use sched::Sleepable;
use sched::lock::{LockClass, Mutex};
use sync::SpinLock;
use vm::fault::{self, Access, FaultError};
use vm::map::{Entry, MapError, Prot, VmMap};
use vm::object::{MemAttr, PageOps};
use vm::{Order, PAGE_SIZE, Pfn};

use vm::object::reserv;

use super::{
    Format, Frames, alloc_pages_for, alloc_single_pages_block, alloc_user_block, free_pages,
    free_single_pages_run, split_user_block,
};

/// [`PAGE_SIZE`] as a length.
const PAGE_BYTES: usize = 4096;
const _: () = assert!(PAGE_BYTES as u64 == PAGE_SIZE);
use crate::arch;

/// Taken in the page-fault path, which `copyout` can enter with other
/// sleepable locks held (sysctl's, for one): it ranks above all of them.
static MAP_LOCK: LockClass = LockClass::new("vm map", 900);

/// The lowest user address: page 0 stays unmapped (FreeBSD's
/// `security.bsd.map_at_zero=0`).
pub(crate) const USER_START: u64 = PAGE_SIZE;
/// The end of the user half.
pub(crate) const USER_END: u64 = arch::user::USER_END;

/// The kernel's physical pages, as `vm` objects use them.
pub(crate) struct KernelPages;

impl KernelPages {
    fn page(pfn: Pfn) -> *mut u8 {
        dmap(pfn.addr()).expect("RAM outside the DMAP").get() as *mut u8
    }
}

/// Whether the mapping at `va` has a device's memory anywhere in its
/// object chain (a PCI BAR mapped through `/dev/pci`, a framebuffer,
/// `/dev/mem`): the page [`AddressSpace::resolve`] gives for it may be at
/// a physical address the direct map does not map, so the kernel does not
/// read or write it for a debugger ([`AddressSpace::debug_rw`],
/// [`AddressSpace::peek`]), as core dumps leave such mappings out
/// ([`AddressSpace::entry_info`]). FreeBSD's `proc_rwmem` reaches such a
/// page through a transient mapping (`uiomove_fromphys`); here the request
/// fails as for an address with no page.
fn device_backed(map: &VmMap, va: VirtAddr) -> bool {
    let mut object = map.entry(va).and_then(Entry::object).cloned();
    while let Some(o) = object {
        if o.is_device() {
            return true;
        }
        object = o.backing().map(|(below, _)| below);
    }
    false
}

/// A page for an object (`VM_ALLOC_NORMAL`): from the free pages above
/// the reserve, waking the page daemon when they run low. At the reserve,
/// where FreeBSD's allocation would wait in `vm_wait` for the page daemon,
/// the allocating thread reclaims clean file pages itself (its caller may
/// hold locks no sleep may), then has the heap give back what it caches.
/// `None` only when neither frees a page.
/// Maps the page at `va` to `pa` in a user's tables (`PageTable::set`),
/// counted in test kernels (`mm::mapped`).
fn set_leaf(
    tables: &mut PageTable<Format>,
    va: VirtAddr,
    pa: PhysAddr,
    attrs: Attrs,
) -> Result<Option<pt::Translation>, pt::MapError> {
    let replaced = tables.set(&mut Frames, va, pa, attrs)?;
    if let Some(old) = &replaced {
        super::mapped::remove(va.get(), old.pa);
    }
    super::mapped::add(pa);
    Ok(replaced)
}

fn user_page() -> Option<vm::PhysAddr> {
    use vm::pageout::AllocClass::Normal;
    if let Some(pa) = alloc_pages_for(Order::ZERO, Normal) {
        if super::pageout::needed() {
            super::pageout::wakeup();
        }
        return Some(pa);
    }
    super::pageout::wakeup();
    // Unused reserved frames first: they cost nothing to take back. Not
    // with a lock held that reclaiming might want.
    while !sched::preemption_disabled() && reserv::reclaim(&KernelPages, 256) > 0 {
        if let Some(pa) = alloc_pages_for(Order::ZERO, Normal) {
            return Some(pa);
        }
    }
    // A batch, so the next allocations find pages too.
    while vm::object::reclaim_clean(256) > 0 {
        if let Some(pa) = alloc_pages_for(Order::ZERO, Normal) {
            return Some(pa);
        }
    }
    super::heap_reclaim();
    alloc_pages_for(Order::ZERO, Normal)
}

/// The buddy order of a reservation's block.
fn reservation_order() -> Order {
    u8::try_from(reserv::ORDER)
        .ok()
        .and_then(Order::new)
        .expect("a reservation is a buddy block")
}

/// Frames held unused in reservations: counted free, and given back when
/// memory is short.
pub(crate) static RESERVED_FRAMES: sync::PerCpuCounter = sync::PerCpuCounter::new();

/// Tables replaced by one large mapping, tries that found the table's
/// mappings unlike one, and large mappings taken apart
/// (`vm.pmap.pde.{promotions,p_failures,demotions}`).
pub(crate) static PROMOTIONS: AtomicU64 = AtomicU64::new(0);
pub(crate) static PROMOTION_FAILURES: AtomicU64 = AtomicU64::new(0);
pub(crate) static DEMOTIONS: AtomicU64 = AtomicU64::new(0);

/// The bytes one large mapping covers.
const LARGE: u64 = reserv::PAGES * PAGE_SIZE;

/// Whether the 2 MiB of frames around `pfn` is a reservation all in use.
fn reservation_full(pfn: vm::Pfn) -> bool {
    reserv::enabled() && super::reservation_table().is_some_and(|t| t.full(pfn))
}

/// Pages `vm` objects hold (anonymous memory and file pages): what
/// `vm.stats.vm.v_active_count` reports.
pub(crate) static OBJECT_PAGES: sync::PerCpuCounter = sync::PerCpuCounter::new();

// SAFETY: `page_ptr` returns the page's place in the direct map, which
// is mapped whole, readable and writable, and fixed while the frame is
// allocated.
unsafe impl PageOps for KernelPages {
    fn alloc_zeroed(&self) -> Option<Pfn> {
        let pa = user_page()?;
        OBJECT_PAGES.add(1, core::sync::atomic::Ordering::Relaxed);
        let pfn = Pfn::containing(pa);
        // SAFETY: a fresh page, reached through the DMAP, used by no one.
        unsafe { core::ptr::write_bytes(Self::page(pfn), 0, PAGE_BYTES) };
        Some(pfn)
    }

    fn unmap(&self, s: &sched::Sleepable, cut: &[vm::object::Evicted]) {
        AddressSpace::revoke_all(s, cut);
    }

    fn alloc_block(&self, order: u32) -> Option<Pfn> {
        let order = Order::new(u8::try_from(order).ok()?)?;
        let pa = alloc_single_pages_block(order)?;
        let pfn = Pfn::containing(pa);
        for k in 0..order.pages() {
            // SAFETY: fresh pages, reached through the DMAP, used by no one.
            unsafe { core::ptr::write_bytes(Self::page(Pfn(pfn.0 + k)), 0, PAGE_BYTES) };
        }
        OBJECT_PAGES.add(
            i64::try_from(order.pages()).unwrap_or(0),
            core::sync::atomic::Ordering::Relaxed,
        );
        Some(pfn)
    }

    fn reserve_block(&self) -> Option<Pfn> {
        let order = reservation_order();
        // Not where taking the block would itself call for the daemon.
        if super::pageout::needed_after(order.pages()) {
            return None;
        }
        let pa = alloc_user_block(order)?;
        RESERVED_FRAMES.add(
            i64::try_from(order.pages()).unwrap_or(0),
            core::sync::atomic::Ordering::Relaxed,
        );
        Some(Pfn::containing(pa))
    }

    unsafe fn claim(&self, pfn: Pfn, from: Option<Pfn>) {
        RESERVED_FRAMES.add(-1, core::sync::atomic::Ordering::Relaxed);
        OBJECT_PAGES.add(1, core::sync::atomic::Ordering::Relaxed);
        match from {
            // SAFETY: by this method's contract an unclaimed frame of a
            // block from `reserve_block`, so a whole page of allocated RAM
            // that nothing else knows of, reached through the DMAP.
            None => unsafe { core::ptr::write_bytes(Self::page(pfn), 0, PAGE_BYTES) },
            // SAFETY: as for `alloc_copy`: `from` is a live page of an
            // object, `pfn` a claimed frame no one else knows, both in the
            // DMAP, and the copy goes through raw pointers.
            Some(from) => unsafe {
                hal::mem::copy_shared(Self::page(from), Self::page(pfn), PAGE_BYTES);
            },
        }
    }

    unsafe fn release_block(&self, first: Pfn) {
        RESERVED_FRAMES.add(
            -i64::try_from(reserv::PAGES).unwrap_or(0),
            core::sync::atomic::Ordering::Relaxed,
        );
        free_pages(first.addr(), reservation_order());
    }

    unsafe fn split_block(&self, first: Pfn) {
        split_user_block(first.addr(), reservation_order());
    }

    unsafe fn release_reserved(&self, first: Pfn, count: u64) {
        RESERVED_FRAMES.add(
            -i64::try_from(count).unwrap_or(0),
            core::sync::atomic::Ordering::Relaxed,
        );
        free_single_pages_run(first.addr(), count);
    }

    fn uncache(&self, pfn: Pfn) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: a page of RAM, reached through the DMAP; the lines are
        // written back and dropped.
        unsafe {
            crate::arch::cpu::flush_cache_range(Self::page(pfn), PAGE_BYTES);
        }
        #[cfg(target_arch = "aarch64")]
        crate::arch::cache::clean_to_poc(Self::page(pfn) as usize, PAGE_BYTES);
    }

    fn alloc_copy(&self, from: Pfn) -> Option<Pfn> {
        let pa = user_page()?;
        OBJECT_PAGES.add(1, core::sync::atomic::Ordering::Relaxed);
        let pfn = Pfn::containing(pa);
        // SAFETY: `from` is a live page of some object, which stays
        // allocated while its object reaches it; `pfn` is fresh. Both are
        // in the DMAP, and the copy goes through raw pointers. No one
        // writes `from` through the kernel meanwhile, but a shared user
        // mapping of it can be written from user mode on another CPU:
        // the copy is then of bytes a program was changing, as a program
        // that writes memory while it is copied may expect.
        unsafe {
            hal::mem::copy_shared(Self::page(from), Self::page(pfn), PAGE_BYTES);
        }
        Some(pfn)
    }

    fn alloc_filled(&self, fill: &mut dyn FnMut(&mut [u8])) -> Option<Pfn> {
        let pa = user_page()?;
        OBJECT_PAGES.add(1, core::sync::atomic::Ordering::Relaxed);
        let pfn = Pfn::containing(pa);
        // SAFETY: a fresh page, reached through the DMAP, used by no one.
        fill(unsafe { core::slice::from_raw_parts_mut(Self::page(pfn), PAGE_BYTES) });
        Some(pfn)
    }

    fn reservations(&self) -> Option<&reserv::Table> {
        super::reservation_table()
    }

    fn free(&self, pfn: Pfn) {
        OBJECT_PAGES.add(-1, core::sync::atomic::Ordering::Relaxed);
        super::mapped::freeing(pfn.addr());
        let kept = self
            .reservations()
            // SAFETY: an object's page being freed (`PageOps::free`'s
            // contract), unmapped and out of its object; it is freed as the
            // answer says and not touched otherwise.
            .map_or(reserv::Unclaimed::Ordinary, |t| unsafe { t.unclaim(pfn) });
        match kept {
            reserv::Unclaimed::Ordinary => free_pages(pfn.addr(), Order::ZERO),
            reserv::Unclaimed::Kept => {
                RESERVED_FRAMES.add(1, core::sync::atomic::Ordering::Relaxed);
            }
            reserv::Unclaimed::Emptied(first) => {
                RESERVED_FRAMES.add(1, core::sync::atomic::Ordering::Relaxed);
                // SAFETY: the reservation is forgotten with none of its
                // frames claimed: all of its block is unused, and ours.
                unsafe { self.release_block(first) };
            }
        }
    }

    fn access(&self, pfn: Pfn, f: &mut dyn FnMut(vm::object::PageBytes<'_>)) {
        // SAFETY: a page an object holds, in the direct map (never
        // null), for as long as `f` runs. User mode on another CPU may
        // write it meanwhile through a mapping, which is why it goes as
        // `PageBytes` (by address) and never as a slice.
        f(unsafe {
            vm::object::PageBytes::new(
                core::ptr::NonNull::new_unchecked(Self::page(pfn)),
                PAGE_BYTES,
            )
        });
    }

    fn page_ptr(&self, pfn: Pfn) -> Option<core::ptr::NonNull<u8>> {
        // Its place in the DMAP, fixed while it is allocated.
        core::ptr::NonNull::new(Self::page(pfn))
    }
}

static PAGES: KernelPages = KernelPages;

/// The physical page operations `vm` objects use.
pub(crate) fn page_ops() -> &'static dyn PageOps {
    &PAGES
}

/// The page-table attributes for a mapping with rights `prot`.
/// Makes the code pages among `pages`, about to be mapped in `map`'s space,
/// visible to instruction fetch (aarch64; x86 keeps the caches coherent),
/// as one batch, which past 32 KiB invalidates the instruction cache once
/// rather than line by line. Called with the map's lock held and not the
/// tables' (a spin lock, which masks interrupts): the map's lock keeps the
/// mappings as they were looked at. A file's page synced since it last
/// changed is not synced again (ARCHITECTURE.md §5.2): every exec maps the
/// same text.
#[cfg_attr(not(target_arch = "aarch64"), allow(unused_variables))]
fn sync_code<'a>(map: &VmMap, pages: impl Iterator<Item = &'a fault::Resolved>) {
    #[cfg(target_arch = "aarch64")]
    {
        let code =
            |x: &fault::Resolved| x.prot.contains(Prot::EXEC) && x.attr == MemAttr::WriteBack;
        let mut kva = alloc::vec::Vec::new();
        let mut synced = alloc::vec::Vec::new();
        for x in pages.filter(|x| code(x)) {
            let origin = map
                .entry(x.page)
                .and_then(|e| e.object().and_then(|o| o.code_page(e.index_of(x.page))));
            if let Some((object, index)) = origin {
                if object.icache_synced(index, x.pfn) {
                    continue;
                }
                synced.push((object, index, x.pfn));
            }
            kva.push(KernelPages::page(x.pfn) as usize);
        }
        arch::cache::sync_icache_ranges(&kva, PAGE_BYTES);
        for (object, index, pfn) in synced {
            object.set_icache_synced(index, pfn);
        }
    }
}

const fn attrs(prot: Prot, attr: MemAttr) -> Attrs {
    Attrs {
        write: prot.contains(Prot::WRITE),
        exec: prot.contains(Prot::EXEC),
        user: true,
        global: false,
        cache: match attr {
            MemAttr::WriteBack => Cache::WriteBack,
            MemAttr::WriteCombining => Cache::WriteCombining,
            MemAttr::Device => Cache::Device,
        },
    }
}

/// ASIDs in use (aarch64). ASID 0 is the fallback when all are taken:
/// spaces that share it flush it each time one is loaded.
#[cfg(target_arch = "aarch64")]
static ASIDS: SpinLock<[u64; arch::user::ASIDS as usize / 64]> =
    SpinLock::new([1; arch::user::ASIDS as usize / 64]);

#[cfg(target_arch = "aarch64")]
fn alloc_asid() -> u16 {
    let mut words = ASIDS.lock();
    for (i, w) in words.iter_mut().enumerate() {
        if *w != u64::MAX {
            let bit = w.trailing_ones();
            *w |= 1 << bit;
            return u16::try_from(i * 64).unwrap_or(0) + u16::try_from(bit).unwrap_or(0);
        }
    }
    0
}

#[cfg(target_arch = "aarch64")]
fn free_asid(asid: u16) {
    if asid != 0 {
        // No CPU may keep translations tagged with it for the next owner.
        arch::user::flush_asid(asid);
        ASIDS.lock()[usize::from(asid / 64)] &= !(1 << (asid % 64));
    }
}

/// Pages whose translations changed, to flush: listed while they are few.
struct Batch {
    pages: [VirtAddr; 64],
    /// How many there were; more than `pages` holds means too many.
    n: usize,
}

impl Default for Batch {
    fn default() -> Self {
        Self {
            pages: [VirtAddr::ZERO; 64],
            n: 0,
        }
    }
}

impl Batch {
    fn push(&mut self, va: VirtAddr) {
        if let Some(slot) = self.pages.get_mut(self.n) {
            *slot = va;
        }
        self.n = self.n.saturating_add(1);
    }

    /// The pages, or `None` if there were too many to list.
    fn pages(&self) -> Option<&[VirtAddr]> {
        self.pages.get(..self.n)
    }
}

/// Where and how to map: anonymous memory, or an object.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Anon {
    /// Exactly here, replacing what is there (`MAP_FIXED`).
    pub(crate) fixed: Option<VirtAddr>,
    /// With `fixed`, fail rather than replace (`MAP_EXCL`).
    pub(crate) exclusive: bool,
    /// Otherwise, the lowest free range at or above this.
    pub(crate) hint: VirtAddr,
    /// And ending at or below this (`MAP_32BIT`).
    pub(crate) below: Option<VirtAddr>,
    pub(crate) len: u64,
    /// A power of two of at least a page.
    pub(crate) align: u64,
    pub(crate) prot: Prot,
    pub(crate) max_prot: Prot,
    pub(crate) inherit: vm::map::Inherit,
    pub(crate) kind: AnonKind,
    /// What of an object's resident pages is mapped at once; nothing of
    /// zero-filled memory.
    pub(crate) prefault: Prefault,
}

/// Which of the pages an object already holds a new mapping of it gets at
/// once, read-only (`vm_map_insert`'s `cow` flags).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Prefault {
    /// None: each faults in (a device's memory, anonymous memory).
    #[default]
    None,
    /// Those in the mapping's first [`PREFAULT_PARTIAL_PAGES`] pages
    /// (`MAP_PREFAULT_PARTIAL`): every other mapping of a file or of
    /// shared memory.
    Partial,
    /// All of them (`MAP_PREFAULT`: `mmap`'s `MAP_PREFAULT_READ`).
    All,
}

/// How far into a mapping `MAP_PREFAULT_PARTIAL` looks (`MAX_INIT_PT`).
const PREFAULT_PARTIAL_PAGES: u64 = 96;

/// What anonymous memory [`AddressSpace::map_anon`] makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnonKind {
    /// Memory.
    Memory,
    /// A guard (`MAP_GUARD`).
    Guard,
    /// A stack that grows down, never into its bottom `guard` bytes
    /// (`MAP_STACK`).
    Stack { guard: u64 },
}

impl Default for Anon {
    fn default() -> Self {
        Self {
            fixed: None,
            exclusive: false,
            hint: VirtAddr::new(USER_START),
            below: None,
            len: 0,
            align: PAGE_SIZE,
            prot: Prot::RW,
            max_prot: Prot::ALL,
            inherit: vm::map::Inherit::Copy,
            kind: AnonKind::Memory,
            prefault: Prefault::None,
        }
    }
}

/// Why an address-space operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpaceError {
    Map(MapError),
    /// No memory for the page tables.
    OutOfMemory,
    /// A pager could not write pages back.
    Io,
}

impl From<MapError> for SpaceError {
    fn from(e: MapError) -> Self {
        Self::Map(e)
    }
}

/// Every address space, for the page daemon to find what maps a page
/// (`pmap_remove_all` without `pv` lists). Dead ones are pruned as the
/// list grows: a `Weak` keeps its allocation.
static SPACES: SpinLock<alloc::vec::Vec<alloc::sync::Weak<AddressSpace>>> =
    SpinLock::new(alloc::vec::Vec::new());

/// Spaces whose last reference [`AddressSpace::revoke_all`] came to hold:
/// dropping one releases the files it maps, which may sleep and take a
/// file's lock, and the revoker may hold one. [`AddressSpace::reap`] drops
/// them. (`RETIRED_ANY` saves it the lock when there are none.)
static RETIRED: SpinLock<alloc::vec::Vec<AddressSpace>> = SpinLock::new(alloc::vec::Vec::new());
static RETIRED_ANY: AtomicBool = AtomicBool::new(false);

/// A user address space.
pub(crate) struct AddressSpace {
    map: Mutex<VmMap>,
    tables: SpinLock<PageTable<Format>>,
    /// CPUs this space is loaded on, for shootdowns (x86_64).
    loaded_on: AtomicU64,
    #[cfg(target_arch = "aarch64")]
    asid: u16,
    /// The System V shared memory segments attached (FreeBSD's
    /// `vm_shm`).
    pub(crate) sysv_shm: sync::PreemptLock<crate::sysv::Attached>,
    /// Writable and executable mappings are refused (`MAP_WXORX`).
    wxorx: core::sync::atomic::AtomicBool,
    /// The pages `mlock` wired (`MAP_ENTRY_USER_WIRED`).
    wired: SpinLock<Wired>,
    /// Set once `wired` has held anything; see [`Self::wires`].
    wiring: core::sync::atomic::AtomicBool,
    /// The program's data segment, as `break` moves its end: its first
    /// page and its size in bytes (`vm_daddr`, `vm_dsize`).
    data: SpinLock<(u64, u64)>,
}

/// User-wired pages, as ranges of page numbers (`[start, end)`), merged.
/// Every page here is resident already, so wiring is accounting: it holds
/// `RLIMIT_MEMLOCK` and `vm.max_user_wired`.
#[derive(Debug, Default)]
pub(crate) struct Wired {
    ranges: alloc::collections::BTreeMap<u64, u64>,
    /// How many pages (`pmap_wired_count`).
    pub(crate) count: u64,
    /// `mlockall(MCL_FUTURE)`: new mappings come wired
    /// (`MAP_WIREFUTURE`).
    pub(crate) future: bool,
}

/// Pages user processes have wired, system-wide
/// (`vm.stats.vm.v_user_wire_count`).
pub(crate) static USER_WIRED: AtomicU64 = AtomicU64::new(0);
/// `vm.max_user_wired`, in pages (`vm_page_max_user_wired`): set once
/// the system is up, then root's to change.
pub(crate) static MAX_USER_WIRED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

impl Wired {
    /// Whether all of pages `[start, end)` are wired.
    pub(crate) fn covers(&self, start: u64, end: u64) -> bool {
        self.ranges
            .range(..=start)
            .next_back()
            .is_some_and(|(_, &e)| e >= end)
    }

    /// Wires `[start, end)`: the pages newly wired. [`USER_WIRED`] moves
    /// by this space's count, once: re-wiring wired pages adds nothing.
    fn wire(&mut self, start: u64, end: u64) -> u64 {
        let before = self.count;
        self.cut(start, end);
        // Merge with neighbors that touch.
        let (mut s, mut e) = (start, end);
        if let Some((&ps, &pe)) = self.ranges.range(..=s).next_back()
            && pe >= s
        {
            self.ranges.remove(&ps);
            self.count -= pe - ps;
            s = ps;
            e = e.max(pe);
        }
        if let Some((&ns, &ne)) = self.ranges.range(s..).next()
            && ns <= e
        {
            self.ranges.remove(&ns);
            self.count -= ne - ns;
            e = e.max(ne);
        }
        self.ranges.insert(s, e);
        self.count += e - s;
        let added = self.count - before;
        USER_WIRED.fetch_add(added, Ordering::Relaxed);
        added
    }

    /// Unwires whatever of `[start, end)` is wired.
    fn unwire(&mut self, start: u64, end: u64) {
        let before = self.count;
        self.cut(start, end);
        USER_WIRED.fetch_sub(before - self.count, Ordering::Relaxed);
    }

    /// Takes `[start, end)` out of the ranges and the count, leaving
    /// [`USER_WIRED`] to the caller.
    fn cut(&mut self, start: u64, end: u64) {
        let hit: alloc::vec::Vec<(u64, u64)> = self
            .ranges
            .range(..end)
            .filter(|&(_, &e)| e > start)
            .map(|(&s, &e)| (s, e))
            .collect();
        for (s, e) in hit {
            self.ranges.remove(&s);
            self.count -= e - s;
            if s < start {
                self.ranges.insert(s, start);
                self.count += start - s;
            }
            if e > end {
                self.ranges.insert(end, e);
                self.count += e - end;
            }
        }
    }
}

impl Drop for Wired {
    fn drop(&mut self) {
        USER_WIRED.fetch_sub(self.count, Ordering::Relaxed);
    }
}

/// Makes `space` the current thread's address space and loads it
/// (`sched::set_address_space`); returns the old one. The only call of
/// that function in the kernel, which is what lets
/// [`AddressSpace::with_current`] take the current space to be an
/// [`AddressSpace`] without asking.
///
/// # Safety
///
/// The caller is not inside [`AddressSpace::with_current`]'s closure (or
/// any other borrow of the current space that the scheduler lent): the
/// old space may be freed when the caller drops what this returns.
pub(crate) unsafe fn install(
    space: Option<Arc<AddressSpace>>,
) -> Option<Arc<dyn sched::AddressSpace>> {
    // SAFETY: the argument's type is the one concrete type there is; no
    // borrow of the old space is live, by this function's contract.
    unsafe { sched::set_address_space(space.map(|s| s as Arc<dyn sched::AddressSpace>)) }
}

impl AddressSpace {
    /// Runs `f` on the current thread's address space, borrowed (no
    /// reference taken): `None` if it runs in none.
    #[inline]
    pub(crate) fn with_current<R>(f: impl FnOnce(&Self) -> R) -> Option<R> {
        // SAFETY: the closure only asks the space for its type.
        debug_assert!(unsafe {
            sched::with_address_space(|a| a.is_none_or(|a| a.as_any().is::<Self>()))
        });
        // SAFETY: this type is the kernel's one `sched::AddressSpace`,
        // and the kernel's one call of `sched::set_address_space`
        // (`install`, below) takes an `Arc<AddressSpace>`: that
        // function's rule, which makes it `unsafe`, is that only one
        // type is ever passed. A
        // pointer that is not null is then to this type; the thread holds
        // it until it sets another, which `f` does not. Asking the value
        // what it is (`as_any`, `downcast_ref`) would be two indirect
        // calls.
        unsafe { sched::address_space_at().cast::<Self>().as_ref() }.map(f)
    }

    /// Whether it has ever wired pages or asked that new ones be
    /// (`mlock`, `mlockall`): until it has, nothing need look at `wired`.
    pub(crate) fn wires(&self) -> bool {
        self.wiring.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// `mlockall(MCL_FUTURE)`: new memory comes wired.
    pub(crate) fn wire_future(&self) {
        self.wiring
            .store(true, core::sync::atomic::Ordering::Relaxed);
        self.wired.lock().future = true;
    }

    /// Whether mappings both writable and executable are refused
    /// (`MAP_WXORX`).
    pub(crate) fn wxorx(&self) -> bool {
        self.wxorx.load(core::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set_wxorx(&self, on: bool) {
        self.wxorx.store(on, core::sync::atomic::Ordering::Relaxed);
    }

    /// Its user-wired pages.
    pub(crate) fn wired(&self) -> sync::SpinGuard<'_, Wired> {
        self.wired.lock()
    }

    /// Wires `range` (`vm_map_wire` with `VM_MAP_WIRE_USER |
    /// VM_MAP_WIRE_NOHOLES`): `None` if part of it is not mapped, else the
    /// pages newly wired.
    pub(crate) fn wire(&self, s: &Sleepable, range: core::ops::Range<VirtAddr>) -> Option<u64> {
        let map = self.map.lock(s);
        let mut at = range.start;
        while at < range.end {
            let e = map.entry(at)?;
            // An entry neither readable nor executable cannot be wired
            // (`vm_map_wire_locked`: `KERN_INVALID_ADDRESS`).
            if !e.prot().contains(vm::map::Prot::READ) && !e.prot().contains(vm::map::Prot::EXEC) {
                return None;
            }
            at = e.range().end;
        }
        drop(map);
        let (a, b) = (range.start.get() / PAGE_SIZE, range.end.get() / PAGE_SIZE);
        self.wiring
            .store(true, core::sync::atomic::Ordering::Relaxed);
        let newly = self.wired.lock().wire(a, b);
        // What is resident is mapped now, whole 2 MiB where a block is full
        // (`vm_map_wire` faults each page in, and a page that fills a block
        // maps it large).
        self.prefault_range(
            s,
            range,
            usize::try_from(b - a).unwrap_or(usize::MAX).min(1 << 16),
        );
        Some(newly)
    }

    /// Each entry's range, in order.
    pub(crate) fn mapped_ranges(
        &self,
        s: &Sleepable,
    ) -> alloc::vec::Vec<core::ops::Range<VirtAddr>> {
        self.map.lock(s).entries().map(Entry::range).collect()
    }

    /// Unwires `range` (`vm_map_unwire`).
    pub(crate) fn unwire(&self, range: core::ops::Range<VirtAddr>) {
        let (a, b) = (range.start.get() / PAGE_SIZE, range.end.get() / PAGE_SIZE);
        self.wired.lock().unwire(a, b);
    }

    /// `munlock`'s unwiring (`vm_map_unwire` with `VM_MAP_WIRE_NOHOLES`):
    /// `None`, and nothing unwired, if part of `range` is not mapped.
    pub(crate) fn unwire_mapped(
        &self,
        s: &Sleepable,
        range: core::ops::Range<VirtAddr>,
    ) -> Option<()> {
        let map = self.map.lock(s);
        let mut at = range.start;
        while at < range.end {
            let e = map.entry(at)?;
            at = e.range().end;
        }
        drop(map);
        self.unwire(range);
        Some(())
    }

    /// Unwires everything (`munlockall`, and `MCL_FUTURE` goes).
    pub(crate) fn unwire_all(&self) {
        let mut w = self.wired.lock();
        w.unwire(0, u64::MAX);
        w.future = false;
    }

    /// How much it maps, in bytes (`vm_map`'s `size`).
    pub(crate) fn size(&self, s: &Sleepable) -> u64 {
        self.map
            .lock(s)
            .entries()
            .map(|e| e.range().end.get() - e.range().start.get())
            .sum()
    }

    /// A copy of every entry, in order (for process information:
    /// `kern.proc.vmmap`, `ki_size`).
    /// Pages of the process's memory that are out on swap (`vmspace_swap_count`), or `None`
    /// if the map is busy (the caller does not wait for it).
    pub(crate) fn swapped(&self) -> Option<u64> {
        let map = self.map.try_lock()?;
        Some(
            map.entries()
                .filter_map(|e| {
                    let pages = (e.end().get() - e.start().get()) / PAGE_SIZE;
                    e.object().map(|o| o.swapped_pages(e.offset(), pages))
                })
                .sum(),
        )
    }

    pub(crate) fn entries(&self, s: &Sleepable) -> alloc::vec::Vec<Entry> {
        self.map.lock(s).entries().cloned().collect()
    }

    /// The process's main stack (`vm_maxsaddr` and `vm_ssize`).
    pub(crate) fn proc_stack(&self, s: &Sleepable) -> Option<vm::map::ProcStack> {
        self.map.lock(s).proc_stack().cloned()
    }

    /// Pages of `range` the page tables map (`pmap_resident_count` over
    /// it): what is resident for this space.
    pub(crate) fn resident(&self, range: core::ops::Range<VirtAddr>) -> u64 {
        let len = range.end.get().saturating_sub(range.start.get());
        self.tables.lock().resident(&mut Frames, range.start, len)
    }

    /// Reads `buf.len()` bytes at `va` through the kernel, faulting the
    /// pages in for reading as user mode would, whether or not this space
    /// is loaded anywhere (FreeBSD's `proc_readmem`, for another process's
    /// environment).
    pub(crate) fn peek(
        &self,
        s: &Sleepable,
        va: VirtAddr,
        buf: &mut [u8],
    ) -> Result<(), FaultError> {
        let mut done = 0;
        while done < buf.len() {
            let at = va
                .get()
                .checked_add(done as u64)
                .ok_or(FaultError::Protection)?;
            let in_page = (at % PAGE_SIZE) as usize;
            let n = (PAGE_BYTES - in_page).min(buf.len() - done);
            let (map, r, _) = self.resolve(s, VirtAddr::new(at), Access::Read)?;
            if device_backed(&map, VirtAddr::new(at)) {
                return Err(FaultError::Protection);
            }
            // SAFETY: the page is this space's (just resolved for reading,
            // under the map lock) and an object's own page of memory (no
            // device's, checked above), so the direct map reaches it.
            unsafe {
                hal::mem::copy_shared(
                    KernelPages::page(r.pfn).add(in_page),
                    buf[done..].as_mut_ptr(),
                    n,
                );
            }
            drop(map);
            done += n;
        }
        Ok(())
    }

    /// An empty address space.
    pub(crate) fn new() -> Result<Arc<Self>, SpaceError> {
        let mut map = VmMap::new(VirtAddr::new(USER_START)..VirtAddr::new(USER_END), &PAGES);
        map.set_charger(&crate::uidinfo::CHARGER);
        Self::with_map(map)
    }

    fn with_map(map: VmMap) -> Result<Arc<Self>, SpaceError> {
        let mut frames = Frames;
        let table = PageTable::<Format>::new(&mut frames, pt::PageSize::Size4K)
            .map_err(|_| SpaceError::OutOfMemory)?;
        #[cfg(target_arch = "x86_64")]
        // The kernel's half: the same root entries, so the same tables.
        super::copy_kernel_half(table.root());
        let space = Arc::new(Self {
            map: Mutex::new(&MAP_LOCK, map),
            tables: SpinLock::new(table),
            loaded_on: AtomicU64::new(0),
            #[cfg(target_arch = "aarch64")]
            asid: alloc_asid(),
            sysv_shm: sync::PreemptLock::new(alloc::vec::Vec::new()),
            wxorx: core::sync::atomic::AtomicBool::new(false),
            wired: SpinLock::new(Wired::default()),
            wiring: core::sync::atomic::AtomicBool::new(false),
            data: SpinLock::new((0, 0)),
        });
        let mut all = SPACES.lock();
        // (Test kernels do not prune: a dead entry there is a space that
        // is ending, which `wait_for_ending` must see, and each one
        // leaves the list itself.)
        if cfg!(not(feature = "ktest")) && all.len() >= 64 && all.len().is_power_of_two() {
            all.retain(|w| w.strong_count() > 0);
        }
        all.push(Arc::downgrade(&space));
        drop(all);
        Ok(space)
    }

    /// Puts `victims` in the order [`Self::revoke_all`] and
    /// [`Self::age_all`] expect.
    pub(crate) fn order_victims(victims: &mut [vm::object::Evicted]) {
        victims.sort_unstable_by_key(|v| (Arc::as_ptr(&v.object) as usize, v.index));
    }

    /// Test kernels: waits until no address space is between its last
    /// reference and the end of its drop. Such a space is not in
    /// [`Self::live_spaces`], so [`Self::revoke_all`] left its tables
    /// alone (nothing runs on them again), and its entries are counted
    /// out only as it drops; the count check at the free wants that done.
    #[cfg(feature = "ktest")]
    fn wait_for_ending(s: &Sleepable) {
        // A sleep, not a yield: the thread that is dropping the space
        // may have a lower priority than this one.
        while SPACES.lock().iter().any(|w| w.strong_count() == 0) {
            crate::time::sleep_ns(s, 1_000_000);
        }
    }

    fn live_spaces() -> alloc::vec::Vec<Arc<Self>> {
        SPACES
            .lock()
            .iter()
            .filter_map(alloc::sync::Weak::upgrade)
            .collect()
    }

    /// Lets go of a reference [`Self::live_spaces`] took. If its owner let
    /// the space go meanwhile, this is the last one: the space is set
    /// aside for [`Self::reap`].
    fn let_go(space: Arc<Self>) {
        #[cfg(feature = "ktest")]
        let at = Arc::as_ptr(&space);
        let Some(space) = Arc::into_inner(space) else {
            return;
        };
        // Test kernels count its entries out now and take it off the list,
        // which `wait_for_ending` would otherwise wait on.
        #[cfg(feature = "ktest")]
        let space = {
            let mut space = space;
            let mut frames = Frames;
            space
                .tables
                .get_mut()
                .clear(&mut frames, VirtAddr::ZERO, USER_END, |va, pa| {
                    super::mapped::remove(va.get(), pa);
                });
            SPACES.lock().retain(|w| !core::ptr::eq(w.as_ptr(), at));
            space
        };
        RETIRED.lock().push(space);
        RETIRED_ANY.store(true, Ordering::Release);
    }

    /// Drops the spaces set aside by [`Self::let_go`]. The caller holds no
    /// lock of a file or a map.
    pub(crate) fn reap(_: &Sleepable) {
        if !RETIRED_ANY.load(Ordering::Acquire) || !RETIRED_ANY.swap(false, Ordering::AcqRel) {
            return;
        }
        let gone = core::mem::take(&mut *RETIRED.lock());
        drop(gone);
    }

    /// Removes every mapping of `victims`' pages from every address space
    /// and flushes, so that the pages can be freed: they are out of their
    /// objects already, so no fault finds them again. Waits for each map's
    /// lock in turn, so only a thread holding none may call it: the page
    /// daemon, a fault with its map unlocked, an object being cut short. Wiring does not hold a file's page here: `mlock` of a file
    /// is accounting only (see [`Wired`]) until it faults pages in.
    /// `victims` is in [`Self::order_victims`]'s order.
    pub(crate) fn revoke_all(s: &Sleepable, victims: &[vm::object::Evicted]) {
        for space in Self::live_spaces() {
            space.each_mapping(s, victims, |tables, va, _, v| {
                if tables
                    .translate(&mut Frames, va)
                    .is_some_and(|t| t.pa == v.pfn.addr())
                {
                    tables.clear(&mut Frames, va, PAGE_SIZE, |va, pa| {
                        super::mapped::remove(va.get(), pa);
                    });
                    true
                } else {
                    false
                }
            });
            // Flushed in `each_mapping` with the map locked, as `unmap`
            // does; the pages are not freed until every space has.
            Self::let_go(space);
        }
        #[cfg(feature = "ktest")]
        Self::wait_for_ending(s);
    }

    /// Reads and clears the referenced bit of every mapping of `victims`'
    /// pages in every space (`pmap_ts_referenced`), and says which were
    /// referenced since the last time: those are in use, and the page
    /// daemon leaves them. Where the hardware keeps no such bit (Arm
    /// without hardware update of the access flag), none is reported, and
    /// nothing is cleared. `victims` is in [`Self::order_victims`]'s order.
    pub(crate) fn age_all(s: &Sleepable, victims: &[vm::object::Evicted]) -> alloc::vec::Vec<bool> {
        let mut hot = alloc::vec![false; victims.len()];
        for space in Self::live_spaces() {
            space.each_mapping(s, victims, |tables, va, i, v| {
                let _ = v;
                // A wired page stays (`mlock`): taken as in use.
                if space.wiring.load(Ordering::Relaxed)
                    && space
                        .wired
                        .lock()
                        .covers(va.get() / PAGE_SIZE, va.get() / PAGE_SIZE + 1)
                {
                    hot[i] = true;
                    return false;
                }
                #[cfg(target_arch = "x86_64")]
                if tables
                    .translate(&mut Frames, va)
                    .is_some_and(|t| t.pa == v.pfn.addr())
                {
                    tables.age(&mut Frames, va, PAGE_SIZE, |_, _, referenced| {
                        hot[i] |= referenced;
                    });
                }
                #[cfg(target_arch = "aarch64")]
                let _ = tables;
                false
            });
        }
        hot
    }

    /// Calls `f` for each page of `victims` this space maps, with its page
    /// table, address and victim, under the map's lock; the pages `f`
    /// returns true for are flushed before it returns. The entries whose
    /// object chain reaches a victim's object are the ones looked at.
    fn each_mapping(
        &self,
        s: &Sleepable,
        victims: &[vm::object::Evicted],
        mut f: impl FnMut(&mut PageTable<Format>, VirtAddr, usize, &vm::object::Evicted) -> bool,
    ) {
        let mut gone: alloc::vec::Vec<VirtAddr> = alloc::vec::Vec::new();
        let map = self.map.lock(s);
        for e in map.entries() {
            let Some(top) = e.object() else {
                continue;
            };
            let range = e.range();
            let first = e.offset();
            let pages = (range.end.get() - range.start.get()) / PAGE_SIZE;
            let mut object = Arc::clone(top);
            // Where the chain's object `object` has its index 0 in the
            // entry's own: an index there is the top's plus this.
            let mut below: u64 = 0;
            loop {
                let key = Arc::as_ptr(&object) as usize;
                let lo = victims.partition_point(|v| (Arc::as_ptr(&v.object) as usize) < key);
                for (i, v) in victims
                    .iter()
                    .enumerate()
                    .skip(lo)
                    .take_while(|(_, v)| Arc::as_ptr(&v.object) as usize == key)
                {
                    let Some(top_index) = v.index.checked_sub(below) else {
                        continue;
                    };
                    if top_index < first || top_index >= first + pages {
                        continue;
                    }
                    let va = VirtAddr::new(range.start.get() + (top_index - first) * PAGE_SIZE);
                    // The tables' lock only for this page: other CPUs take it
                    // to switch to this space.
                    if f(&mut self.tables.lock(), va, i, v) {
                        gone.push(va);
                    }
                }
                match object.backing() {
                    Some((next, offset)) => {
                        below += offset;
                        object = next;
                    }
                    None => break,
                }
            }
        }
        // Flushed with the map locked, as `unmap` does.
        for chunk in gone.chunks(64) {
            self.flush_pages(chunk);
        }
        drop(map);
    }

    /// Removes the stale translations for `[va, va + len)` everywhere.
    /// Call with the tables' lock released and interrupts enabled.
    fn flush(&self, va: VirtAddr, len: u64) {
        #[cfg(target_arch = "x86_64")]
        {
            // The CPU flushed here is the one the shootdown leaves out.
            let pinned = sched::preempt_disable();
            let me = 1u64 << hal::cpu_id().0;
            // The table stores just made must be visible before the CPUs
            // that load this space are read: a CPU that sets its bit after
            // this read then walks the new tables. x86 lets a load pass an
            // earlier store, so without the fence that CPU could cache an
            // old entry and be skipped (`activate` sets its bit with a
            // locked instruction, a full barrier on its side).
            core::sync::atomic::fence(Ordering::SeqCst);
            let loaded = self.loaded_on.load(Ordering::SeqCst);
            if loaded & me != 0 {
                if len > 64 * PAGE_SIZE {
                    arch::user::flush_user();
                } else {
                    let mut off = 0;
                    while off < len {
                        arch::user::flush_page(va.get() + off);
                        off += PAGE_SIZE;
                    }
                }
            }
            if loaded & !me != 0 {
                crate::smp::shootdown_cpus(&pinned, va, len, loaded & !me);
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if len > 64 * PAGE_SIZE {
                arch::user::flush_asid(self.asid);
            } else {
                let mut off = 0;
                while off < len {
                    arch::user::flush_page(va.get() + off, self.asid);
                    off += PAGE_SIZE;
                }
            }
        }
    }

    /// [`Self::flush`] for a few scattered pages: one barrier and one
    /// look at the CPUs for all of them.
    fn flush_pages(&self, pages: &[VirtAddr]) {
        let (Some(first), Some(last)) = (pages.iter().min(), pages.iter().max()) else {
            return;
        };
        #[cfg(target_arch = "x86_64")]
        {
            // As in `flush`.
            let pinned = sched::preempt_disable();
            let me = 1u64 << hal::cpu_id().0;
            core::sync::atomic::fence(Ordering::SeqCst);
            let loaded = self.loaded_on.load(Ordering::SeqCst);
            if loaded & me != 0 {
                for va in pages {
                    arch::user::flush_page(va.get());
                }
            }
            if loaded & !me != 0 {
                let len = last.get() - first.get() + PAGE_SIZE;
                crate::smp::shootdown_cpus(&pinned, *first, len, loaded & !me);
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            let _ = (first, last);
            for va in pages {
                arch::user::flush_page(va.get(), self.asid);
            }
        }
    }

    /// Maps anonymous memory: at `fixed` (replacing what was there), or
    /// wherever `len` bytes fit at or above `hint`.
    pub(crate) fn map_anonymous(
        &self,
        s: &Sleepable,
        fixed: Option<VirtAddr>,
        hint: VirtAddr,
        len: u64,
        prot: Prot,
    ) -> Result<VirtAddr, SpaceError> {
        self.map_anon(
            s,
            &Anon {
                fixed,
                hint,
                len,
                prot,
                ..Anon::default()
            },
        )
    }

    /// The lowest free, page-aligned range of `len` bytes at or above
    /// `hint` (wrapping around), as a mapping without a fixed address
    /// would take.
    pub(crate) fn find_space(&self, s: &Sleepable, len: u64, hint: VirtAddr) -> Option<VirtAddr> {
        self.map.lock(s).find_space(len, PAGE_SIZE, hint)
    }

    /// Maps anonymous memory as `a` says (`mmap` with `MAP_ANON`).
    pub(crate) fn map_anon(&self, s: &Sleepable, a: &Anon) -> Result<VirtAddr, SpaceError> {
        match a.kind {
            AnonKind::Memory => self.map_entry(s, a, |map, range| {
                map.insert(Entry::anonymous(range, a.prot, a.max_prot).with_inherit(a.inherit))
            }),
            AnonKind::Guard => self.map_entry(s, a, |map, range| map.insert(Entry::guard(range))),
            AnonKind::Stack { guard } => self.map_entry(s, a, |map, range| {
                map.insert_stack(range, guard, a.prot, a.max_prot)
            }),
        }
    }

    /// Makes `stack` the process's main stack, which `RLIMIT_STACK`'s
    /// current value, `limit`, bounds.
    pub(crate) fn set_proc_stack(&self, s: &Sleepable, stack: vm::map::ProcStack, limit: u64) {
        let mut map = self.map.lock(s);
        map.set_proc_stack(stack);
        map.set_stack_limit(limit);
    }

    /// Sets `RLIMIT_STACK`'s current value (`setrlimit`).
    pub(crate) fn set_stack_limit(&self, s: &Sleepable, limit: u64) {
        self.map.lock(s).set_stack_limit(limit);
    }

    /// Maps `object` from page `offset` on, placed as `a` says: shared
    /// (counted among its write mappings if `writecnt`), or privately
    /// (shared until written, then copied). The mapping keeps `keep` (a
    /// file in use) until its last piece is unmapped.
    pub(crate) fn map_object(
        &self,
        s: &Sleepable,
        a: &Anon,
        object: Arc<vm::object::Object>,
        offset: u64,
        writecnt: bool,
        keep: Option<vm::map::Keep>,
    ) -> Result<VirtAddr, SpaceError> {
        self.map_entry(s, a, |map, range| {
            let all = range.clone();
            let held = Arc::clone(&object);
            let e = if a.inherit == vm::map::Inherit::Share {
                // `MAP_SHARED`: writes reach the file's pages.
                let e = Entry::shared(range, a.prot, a.max_prot, object, offset);
                if writecnt { e.counting_writes() } else { e }
            } else {
                Entry::private(range, a.prot, a.max_prot, object, offset).with_inherit(a.inherit)
            };
            map.insert(e.keeping(keep))?;
            // Under the same hold of the map's lock (`vm_map_insert`).
            self.prefault_new(map, &held, all, offset, a.prefault);
            Ok(())
        })
    }

    /// Unlocks `map`, then lets go of what the entries removed from it
    /// kept: a file's last use going may sleep and takes the file's lock,
    /// which comes before the map's (FreeBSD's
    /// `vm_map_process_deferred`, run as the map is unlocked).
    fn unlock(mut map: impl core::ops::DerefMut<Target = VmMap>) {
        let dead = map.take_dead();
        drop(map);
        drop(dead);
    }

    /// Places a mapping as `a` says and has `insert` put its entry in
    /// the map over the range chosen.
    fn map_entry(
        &self,
        s: &Sleepable,
        a: &Anon,
        insert: impl FnOnce(&mut VmMap, core::ops::Range<VirtAddr>) -> Result<(), MapError>,
    ) -> Result<VirtAddr, SpaceError> {
        let mut map = self.map.lock(s);
        let r = (|| {
            let start = match a.fixed {
                Some(at) => {
                    let end = at.checked_add(a.len).ok_or(MapError::OutOfRange)?;
                    // Taken: no space there (FreeBSD's `KERN_NO_SPACE`, so
                    // `mmap` fails with `ENOMEM`).
                    if a.exclusive && !map.is_free(&(at..end)) {
                        return Err(MapError::NoSpace.into());
                    }
                    self.unmap_locked(&mut map, at..end)?;
                    at
                }
                None => match a.below {
                    Some(limit) => map.find_space_below(a.len, a.align, a.hint, limit),
                    None => map.find_space(a.len, a.align, a.hint),
                }
                .ok_or(MapError::NoSpace)?,
            };
            let end = start.checked_add(a.len).ok_or(MapError::OutOfRange)?;
            insert(&mut map, start..end)?;
            Ok(start)
        })();
        Self::unlock(map);
        r
    }

    /// Writes back the dirty pages of the files mapped over `range`
    /// (`msync`); `NotMapped` if some of it is not mapped.
    pub(crate) fn msync(
        &self,
        s: &Sleepable,
        range: core::ops::Range<VirtAddr>,
    ) -> Result<(), SpaceError> {
        let objects = self.map.lock(s).objects_in(&range)?;
        // Written with the map unlocked: a pager may sleep.
        for (object, start, end) in objects {
            if object.sync_waiting(s, start, end).is_err() {
                return Err(SpaceError::Io);
            }
        }
        Ok(())
    }

    /// Sets what a child inherits of `range` (`minherit`).
    pub(crate) fn set_inherit(
        &self,
        s: &Sleepable,
        range: core::ops::Range<VirtAddr>,
        inherit: vm::map::Inherit,
    ) -> Result<(), SpaceError> {
        self.map.lock(s).set_inherit(range, inherit)?;
        Ok(())
    }

    /// Maps `object` from page `offset` on over `range`, privately (a
    /// file's text or data: shared until written, then copied), with
    /// rights `prot` that `mprotect` may raise to `max_prot`. With the
    /// object comes what the mapping keeps (a file in use), if anything.
    pub(crate) fn map_private(
        &self,
        s: &Sleepable,
        range: core::ops::Range<VirtAddr>,
        (object, keep): (Arc<vm::object::Object>, Option<vm::map::Keep>),
        offset: u64,
        prot: Prot,
        max_prot: Prot,
    ) -> Result<(), SpaceError> {
        let mut map = self.map.lock(s);
        map.insert(Entry::private(range, prot, max_prot, object, offset).keeping(keep))?;
        Ok(())
    }

    /// Maps the page a resolution (`resolve`) found, in place of what was
    /// mapped there. A resolution for writing may have given the space its
    /// own copy of a copy-on-write page; the mapping that still showed the
    /// page it came from would outlive that page (it is freed once the
    /// shadow is folded into, `Object::collapse`). The map is locked.
    fn enter_resolved(&self, r: &fault::Resolved) -> Result<(), FaultError> {
        let replaced = set_leaf(
            &mut self.tables.lock(),
            r.page,
            r.pfn.addr(),
            attrs(r.prot, r.attr),
        )
        .map_err(|_| FaultError::OutOfMemory)?;
        if replaced.is_some() {
            self.flush(r.page, PAGE_SIZE);
        }
        Ok(())
    }

    /// Writes `bytes` at `va` through the kernel, faulting the pages in for
    /// writing as user mode would (so copy-on-write applies), whether or
    /// not this space is loaded anywhere. For building a new image.
    pub(crate) fn poke(&self, s: &Sleepable, va: VirtAddr, bytes: &[u8]) -> Result<(), FaultError> {
        let mut done = 0;
        while done < bytes.len() {
            let at = va.get() + done as u64;
            let in_page = (at % PAGE_SIZE) as usize;
            let n = (PAGE_BYTES - in_page).min(bytes.len() - done);
            let (map, r, _) = self.resolve(s, VirtAddr::new(at), Access::Write)?;
            self.enter_resolved(&r)?;
            // SAFETY: the page is this space's (just resolved for writing,
            // under the map lock), reached through the DMAP.
            unsafe {
                hal::mem::copy_shared(
                    bytes[done..].as_ptr(),
                    KernelPages::page(r.pfn).add(in_page),
                    n,
                );
            }
            drop(map);
            done += n;
        }
        Ok(())
    }

    fn unmap_locked(
        &self,
        map: &mut VmMap,
        range: core::ops::Range<VirtAddr>,
    ) -> Result<(), SpaceError> {
        if range.start >= range.end {
            return Err(MapError::Misaligned.into());
        }
        // Unmapped pages are no longer wired.
        if self.wires() && self.wired.lock().count > 0 {
            self.unwire(range.clone());
        }
        let len = range.end.get() - range.start.get();
        if map.populated(&range) {
            let mut cleared = false;
            self.tables
                .lock()
                .clear(&mut Frames, range.start, len, |va, pa| {
                    super::mapped::remove(va.get(), pa);
                    cleared = true;
                });
            if cleared {
                self.flush(range.start, len);
            }
        }
        map.remove(range)?;
        Ok(())
    }

    /// Unmaps `range` (`munmap`).
    pub(crate) fn unmap(
        &self,
        s: &Sleepable,
        range: core::ops::Range<VirtAddr>,
    ) -> Result<(), SpaceError> {
        let mut map = self.map.lock(s);
        let r = self.unmap_locked(&mut map, range);
        Self::unlock(map);
        r
    }

    /// Sets the rights of `range` (`mprotect`).
    pub(crate) fn protect(
        &self,
        s: &Sleepable,
        range: core::ops::Range<VirtAddr>,
        prot: Prot,
        max: Option<Prot>,
    ) -> Result<(), SpaceError> {
        let mut map = self.map.lock(s);
        map.protect(range.clone(), prot, max)?;
        let len = range.end.get() - range.start.get();
        let allowed = attrs(prot, MemAttr::WriteBack);
        let mut changed = false;
        // Only rights go away here; added ones arrive by fault. A page
        // with no rights left is unmapped outright.
        if prot == Prot::NONE {
            self.tables
                .lock()
                .clear(&mut Frames, range.start, len, |va, pa| {
                    super::mapped::remove(va.get(), pa);
                    changed = true;
                });
        } else {
            self.tables.lock().protect(
                &mut Frames,
                range.start,
                len,
                |a| Attrs {
                    write: a.write && allowed.write,
                    exec: a.exec && allowed.exec,
                    ..a
                },
                |_| changed = true,
                |va, pa| super::mapped::remove(va.get(), pa),
            );
        }
        if changed {
            self.flush(range.start, len);
        }
        Ok(())
    }

    /// The child's address space for `fork`.
    pub(crate) fn fork(&self, s: &Sleepable) -> Result<Arc<Self>, SpaceError> {
        let mut map = self.map.lock(s);
        let forked = map.fork()?;
        // The pages that lose write: usually the few the parent wrote since
        // the last fork, which are flushed one by one; past a batch, the
        // whole space.
        let mut changed = Batch::default();
        {
            let mut tables = self.tables.lock();
            for r in forked.write_protect {
                let len = r.end.get() - r.start.get();
                tables.protect(
                    &mut Frames,
                    r.start,
                    len,
                    |a| Attrs { write: false, ..a },
                    |va| changed.push(va),
                    |va, pa| super::mapped::remove(va.get(), pa),
                );
            }
        }
        match changed.pages() {
            Some(pages) => self.flush_pages(pages),
            None => self.flush(VirtAddr::new(USER_START), USER_END - USER_START),
        }
        // The large mappings the parent has now (read-only, as every
        // copy-on-write page is) are the child's too, as far as it has the
        // same pages: a whole 2 MiB inside one entry it copies. Made with
        // the parent's map locked: no page of the parent's is let go
        // before the daemon has taken its mapping, which waits for that.
        let mut large: alloc::vec::Vec<(VirtAddr, PhysAddr, Attrs)> = alloc::vec::Vec::new();
        {
            let tables = self.tables.lock();
            for e in forked.child.entries() {
                // Only a whole 2 MiB inside a copy-on-write entry (small
                // entries, most of them, are passed by at once).
                let from = e.start().get().next_multiple_of(LARGE);
                let to = e.end().get() & !(LARGE - 1);
                if from >= to
                    || !e.needs_copy()
                    || e.inherit() != vm::map::Inherit::Copy
                    || device_backed(&forked.child, e.start())
                {
                    continue;
                }
                let from = VirtAddr::new(from);
                tables.large_leaves(&mut Frames, from, to - from.get(), &mut |va, pa, a| {
                    if !a.write {
                        large.push((va, pa, a));
                    }
                });
            }
        }
        let child = Self::with_map(forked.child)?;
        {
            let mut tables = child.tables.lock();
            for (va, pa, a) in large {
                // Declined (no frame for a table), the faults map them.
                if tables.set_large(&mut Frames, va, pa, a).is_ok() {
                    for n in 0..LARGE / PAGE_SIZE {
                        super::mapped::add(pa + n * PAGE_SIZE);
                    }
                }
            }
        }
        drop(map);
        child.set_wxorx(self.wxorx());
        *child.data.lock() = *self.data.lock();
        // The child shares the segments attached (`shmfork`).
        let attached = self.sysv_shm.lock().clone();
        crate::sysv::shm_forked(&attached);
        *child.sysv_shm.lock() = attached;
        Ok(child)
    }

    /// Resolves a fault at `va`: the map, locked, and what to map. A page
    /// a pager must read first is read with the map unlocked (it may sleep
    /// on the file system, whose locks come before the map's), then the
    /// fault is resolved again.
    fn resolve(
        &self,
        s: &Sleepable,
        va: VirtAddr,
        access: Access,
    ) -> Result<(sched::lock::MutexGuard<'_, VmMap>, fault::Resolved, bool), FaultError> {
        // With no page free, the lookup waits for the page daemon (FreeBSD's
        // `vm_waitpfault`), holding no lock, and tries again; it fails only
        // when the daemon has nothing more to free. For every caller: a
        // fault, the program loader writing a new stack, a debugger.
        let mut idle = 0;
        // Whether a page was read from its file or the swap device.
        let mut read = false;
        loop {
            let mut map = self.map.lock(s);
            let wait = match fault::resolve(&mut map, va, access) {
                Ok(fault::Outcome::Map(r)) => return Ok((map, r, read)),
                // The page went into an object other mappings share: the
                // older page's mappings through it go, everywhere (ours
                // too, which the next turn maps anew), with no map locked.
                // Rare: a shadow shared after `minherit(INHERIT_SHARE)`.
                Ok(fault::Outcome::Shared(old)) => {
                    drop(map);
                    Self::revoke_all(s, core::slice::from_ref(&old));
                    continue;
                }
                Ok(fault::Outcome::Fill(object, index)) => {
                    drop(map);
                    let reads = object.fill_reads(index);
                    match object.fill_for_fault(index) {
                        Ok(_) => {
                            read |= reads;
                            continue;
                        }
                        Err(vm::object::LookupError::OutOfMemory) => true,
                        Err(vm::object::LookupError::PastEnd | vm::object::LookupError::Io) => {
                            return Err(FaultError::PastEnd);
                        }
                    }
                }
                Err(FaultError::OutOfMemory) => {
                    drop(map);
                    true
                }
                Err(e) => return Err(e),
            };
            debug_assert!(wait);
            // A process the daemon has killed for want of memory is not to
            // wait for what its own death gives back.
            if crate::signal::killed_pending() {
                return Err(FaultError::OutOfMemory);
            }
            if super::pageout::wait_for_memory(s) {
                idle = 0;
            } else {
                idle += 1;
                // Long enough for the daemon to decide the machine is out of
                // memory and kill something, whose pages come back.
                if idle >= 20 {
                    return Err(FaultError::OutOfMemory);
                }
            }
        }
    }

    /// The memory object behind `va` and the byte offset of `va` in it,
    /// as a umtx key for a word other processes may map names it
    /// (FreeBSD's `vm_map_lookup` for `VM_PROT_WRITE` in `umtx_key_get`):
    /// for any mapping if `any`, else only for one children inherit
    /// shared (`None` otherwise). The write lookup gives a copy-on-write
    /// mapping its own copy first, and fails as a write would.
    pub(crate) fn object_at(
        &self,
        s: &Sleepable,
        va: VirtAddr,
        any: bool,
    ) -> Result<Option<(Arc<vm::object::Object>, u64)>, FaultError> {
        self.object_for(s, va, Access::Write, any)
    }

    /// [`object_at`](Self::object_at) for an `access` lookup.
    pub(crate) fn object_for(
        &self,
        s: &Sleepable,
        va: VirtAddr,
        access: Access,
        any: bool,
    ) -> Result<Option<(Arc<vm::object::Object>, u64)>, FaultError> {
        let (map, r, _) = self.resolve(s, va, access)?;
        // A write lookup may have copied the page: the mapping goes to the
        // copy, as a fault's would (the old page is let go when the shadow
        // is next folded into). A read finds the page as it is.
        if access != Access::Read {
            self.enter_resolved(&r)?;
        }
        let e = map.entry(va).ok_or(FaultError::NotMapped)?;
        if !any && e.inherit() != vm::map::Inherit::Share {
            return Ok(None);
        }
        let object = e.object().cloned().ok_or(FaultError::NotMapped)?;
        Ok(Some((
            object,
            e.index_of(va) * PAGE_SIZE + va.get() % PAGE_SIZE,
        )))
    }

    /// Resolves a fault at `va` and maps the page, and counts it for the
    /// thread (`ru_minflt`, `ru_majflt`).
    pub(crate) fn fault(
        &self,
        s: &Sleepable,
        va: VirtAddr,
        access: Access,
    ) -> Result<(), FaultError> {
        // With no page free, the fault waits for the page daemon (FreeBSD's
        // `vm_waitpfault`), holding no lock, and tries again; it fails only
        // when the daemon has nothing more to free.
        let mut idle = 0;
        loop {
            match self.fault_once(s, va, access) {
                Err(FaultError::OutOfMemory) => {
                    // Killed for want of memory: out, not another wait.
                    if crate::signal::killed_pending() {
                        return Err(FaultError::OutOfMemory);
                    }
                    if super::pageout::wait_for_memory(s) {
                        idle = 0;
                    } else {
                        idle += 1;
                        if idle >= 20 {
                            return Err(FaultError::OutOfMemory);
                        }
                    }
                }
                Ok(tally) => {
                    sched::current().tally(tally);
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn fault_once(
        &self,
        s: &Sleepable,
        va: VirtAddr,
        access: Access,
    ) -> Result<sched::Tally, FaultError> {
        let (map, r, read) = self.resolve(s, va, access)?;
        // Not after a write: the neighbors would be mapped read-only, and
        // a process writing a run of copy-on-write pages would then take a
        // protection fault and a flush for each instead of a cheap fault.
        // After a read or execute, the resident pages around it are mapped
        // too, read-only, where nothing is mapped yet (FreeBSD's
        // `vm_fault_prefault`, four pages each side): a program touching
        // its text or data in order faults once per few pages instead of
        // once per page. New entries need no flush.
        const AROUND: u64 = 4;
        let near = if access == Access::Write {
            alloc::vec::Vec::new()
        } else {
            fault::prefault(&map, va, AROUND)
        };
        let near: alloc::vec::Vec<_> = {
            let tables = self.tables.lock();
            near.into_iter()
                .filter(|n| tables.translate(&mut Frames, n.page).is_none())
                .collect()
        };
        // Code reaches instruction fetch only once synced: the faulting
        // page and its new neighbors in one batch.
        sync_code(&map, core::iter::once(&r).chain(near.iter()));
        let mut tables = self.tables.lock();
        let wanted = attrs(r.prot, r.attr);
        // A large mapping that already gives what the fault wants (another
        // thread's fault made it, or this one met it half made) stays
        // whole: only this CPU's stale view of the page is to go.
        let there = tables.translate(&mut Frames, r.page).is_some_and(|t| {
            t.size == pt::PageSize::Size2M && t.pa == r.pfn.addr() && t.attrs == wanted
        });
        let replaced = if there {
            None
        } else {
            set_leaf(&mut tables, r.page, r.pfn.addr(), wanted)
                .map_err(|_| FaultError::OutOfMemory)?
        };
        for n in near {
            // Out of table memory: the page faults in later instead.
            let _ = set_leaf(&mut tables, n.page, n.pfn.addr(), attrs(n.prot, n.attr));
        }
        drop(tables);
        if there || replaced.is_some() {
            self.flush(r.page, PAGE_SIZE);
        }
        if !there && reservation_full(r.pfn) {
            self.promote(&map, r.page);
        }
        Ok(if read {
            sched::Tally::MajorFault
        } else {
            sched::Tally::MinorFault
        })
    }

    /// Maps the resident pages of `range`, at most `limit`, read-only where
    /// nothing is mapped yet (FreeBSD's `vm_map_pmap_enter`): the ELF
    /// loader's segments all at once (`MAP_PREFAULT`), so a new program does
    /// not fault its text in a few pages at a time, and its code is synced
    /// as one batch. New entries need no flush.
    pub(crate) fn prefault_range(
        &self,
        s: &Sleepable,
        range: core::ops::Range<VirtAddr>,
        limit: usize,
    ) {
        let map = self.map.lock(s);
        let run = fault::resident_run(&map, range.start, range.end, limit);
        self.enter_resident(&map, run);
    }

    /// Maps what `object`, just mapped over `range` from its page `offset`
    /// on, already holds, as `how` says (FreeBSD's `vm_map_pmap_enter`).
    /// Only the object itself is looked at, and only for the pages it has,
    /// however long the mapping; a batch at a time.
    fn prefault_new(
        &self,
        map: &VmMap,
        object: &vm::object::Object,
        range: core::ops::Range<VirtAddr>,
        offset: u64,
        how: Prefault,
    ) {
        const BATCH: usize = 64;
        let pages = (range.end.get() - range.start.get()) / PAGE_SIZE;
        let pages = match how {
            Prefault::None => return,
            Prefault::Partial => pages.min(PREFAULT_PARTIAL_PAGES),
            Prefault::All => pages,
        };
        let end = VirtAddr::new(range.start.get() + pages * PAGE_SIZE);
        let mut from = range.start;
        while from < end {
            let run = fault::resident_in(map, object, offset, range.start, from..end, BATCH);
            let Some(last) = run.last() else {
                return;
            };
            from = VirtAddr::new(last.page.get() + PAGE_SIZE);
            let more = run.len() == BATCH;
            self.enter_resident(map, run);
            if !more {
                return;
            }
        }
    }

    /// Maps the pages of `run`, resident ones of `map`'s, each where
    /// nothing is mapped yet.
    fn enter_resident(&self, map: &VmMap, run: alloc::vec::Vec<fault::Resolved>) {
        if run.is_empty() {
            return;
        }
        let run: alloc::vec::Vec<_> = {
            let tables = self.tables.lock();
            run.into_iter()
                .filter(|n| tables.translate(&mut Frames, n.page).is_none())
                .collect()
        };
        sync_code(map, run.iter());
        let mut tables = self.tables.lock();
        for n in &run {
            // Out of table memory: the page faults in later instead.
            let _ = set_leaf(&mut tables, n.page, n.pfn.addr(), attrs(n.prot, n.attr));
        }
        drop(tables);
        // Each 2 MiB the run reached, by the last of its pages there.
        let mut pages = run.iter().peekable();
        while let Some(n) = pages.next() {
            let last = pages
                .peek()
                .is_none_or(|next| next.page.get() / LARGE != n.page.get() / LARGE);
            if last && reservation_full(n.pfn) {
                self.promote(map, n.page);
            }
        }
    }

    /// Makes the 2 MiB mapping around `va` one large one, if its 4 KiB
    /// mappings amount to that (`pmap_promote_pde`). The map is locked, so
    /// nothing changes these mappings between the new entry and the flush
    /// after which the old table is no CPU's.
    fn promote(&self, _map: &VmMap, va: VirtAddr) {
        let table = self.tables.lock().promote(&mut Frames, va);
        let table = match table {
            Ok(table) => table,
            Err(pt::Declined::NotFilled) => return,
            Err(pt::Declined::Unlike) => {
                PROMOTION_FAILURES.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        self.flush(VirtAddr::new(va.get() & !(LARGE - 1)), LARGE);
        self.tables.lock().set_aside(&mut Frames, table);
        PROMOTIONS.fetch_add(1, Ordering::Relaxed);
    }

    /// Unmaps everything (at exit); the empty space stays loaded until its
    /// CPUs switch to another.
    pub(crate) fn clear(&self, s: &Sleepable) {
        let mut map = self.map.lock(s);
        let _ = self.unmap_locked(&mut map, VirtAddr::new(USER_START)..VirtAddr::new(USER_END));
        Self::unlock(map);
    }

    /// How many times the map has changed (`PT_VM_TIMESTAMP`).
    pub(crate) fn timestamp(&self, s: &Sleepable) -> u32 {
        self.map.lock(s).timestamp()
    }

    /// The `index`th mapping (in address order), as `PT_VM_ENTRY` and
    /// core dumps describe it.
    pub(crate) fn entry_info(&self, s: &Sleepable, index: usize) -> Option<EntryInfo> {
        let map = self.map.lock(s);
        let e = map.entries().nth(index)?;
        let prot = e.prot();
        let bits = u32::from(prot.contains(Prot::READ))
            | u32::from(prot.contains(Prot::WRITE)) << 1
            | u32::from(prot.contains(Prot::EXEC)) << 2;
        Some(EntryInfo {
            start: e.start().get(),
            end: e.end().get(),
            prot: bits,
            dumpable: e.object().is_some_and(|o| !o.is_device()),
        })
    }

    /// `proc_rwmem` for a debugger: reads `buf.len()` bytes at `va` into
    /// `buf`, or writes them there, page by page, through the kernel,
    /// whether or not the space is loaded anywhere. A write gives a
    /// private mapping its own copy first (`VM_PROT_COPY`), and keeps the
    /// instruction cache coherent with what it wrote. Returns how many
    /// bytes moved before a page that could not be had.
    pub(crate) fn debug_rw(&self, s: &Sleepable, va: u64, buf: &mut [u8], write: bool) -> usize {
        let access = if write { Access::Copy } else { Access::Read };
        let mut done = 0;
        while done < buf.len() {
            let Some(at) = va.checked_add(done as u64).filter(|&a| a < USER_END) else {
                break;
            };
            let in_page = (at % PAGE_SIZE) as usize;
            let n = (PAGE_BYTES - in_page).min(buf.len() - done);
            let Ok((map, r, _)) = self.resolve(s, VirtAddr::new(at), access) else {
                break;
            };
            if device_backed(&map, VirtAddr::new(at)) {
                break;
            }
            // SAFETY: the page belongs to this space's map (resolved under
            // its lock, for writing a private copy if `write`) and is an
            // object's own page of memory (no device's, checked above), so
            // the direct map reaches it while the lock is held.
            unsafe {
                let page = KernelPages::page(r.pfn).add(in_page);
                if write {
                    hal::mem::copy_shared(buf[done..].as_ptr(), page, n);
                } else {
                    hal::mem::copy_shared(page, buf[done..].as_mut_ptr(), n);
                }
            }
            if write {
                // The page may have been replaced by its copy: what is
                // mapped there now must be it.
                let replaced = set_leaf(
                    &mut self.tables.lock(),
                    r.page,
                    r.pfn.addr(),
                    attrs(r.prot, r.attr),
                );
                if let Ok(Some(_)) = replaced {
                    self.flush(r.page, PAGE_SIZE);
                }
                #[cfg(target_arch = "aarch64")]
                {
                    // SAFETY: as above.
                    let kva = unsafe { KernelPages::page(r.pfn).add(in_page) };
                    arch::cache::sync_icache(kva as usize, n);
                }
            }
            drop(map);
            done += n;
        }
        done
    }

    /// The program's data segment: its first page and its size in bytes
    /// (`vm_daddr`, `vm_dsize`).
    pub(crate) fn data_segment(&self) -> (u64, u64) {
        *self.data.lock()
    }

    /// Records the program's data segment, as `execve` sized it.
    pub(crate) fn set_data_segment(&self, base: u64, size: u64) {
        *self.data.lock() = (base, size);
    }

    /// Moves the data segment's end to `new`, page-aligned (`kern_break`):
    /// up maps zero-filled memory after it, read-write, which must not
    /// overlap a mapping (`MapError`), and wired after
    /// `mlockall(MCL_FUTURE)`; down unmaps what is past it. Checking the
    /// limits is the caller's, with the map locked: `allowed` gets the old
    /// end and the space's size, and refuses with `false` (`NoSpace`).
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn set_break(
        &self,
        s: &Sleepable,
        new: u64,
        allowed: impl FnOnce(u64, u64) -> bool,
    ) -> Result<(), SpaceError> {
        let mut map = self.map.lock(s);
        let (base, size) = *self.data.lock();
        let old = base + size;
        let total = map
            .entries()
            .map(|e| e.range().end.get() - e.range().start.get())
            .sum();
        if !allowed(old, total) {
            return Err(MapError::NoSpace.into());
        }
        let range = VirtAddr::new(old.min(new))..VirtAddr::new(old.max(new));
        if new > old {
            map.insert(Entry::anonymous(range.clone(), Prot::RW, Prot::ALL))?;
            drop(map);
            if self.wires() && self.wired().future {
                let _ = self.wire(s, range);
            }
        } else if new < old {
            let r = self.unmap_locked(&mut map, range);
            Self::unlock(map);
            r?;
        }
        self.data.lock().1 = new - base;
        Ok(())
    }

    /// Whether the tables, while no one is changing them, allow `access`
    /// to the user page at `va`.
    fn maps_now(&self, va: VirtAddr, access: Access) -> bool {
        self.tables
            .lock()
            .translate(&mut Frames, va)
            .is_some_and(|t| t.attrs.user && (access != Access::Write || t.attrs.write))
    }

    /// How `va`'s page is mapped, if it is (`pmap_mincore`'s lookup).
    pub(crate) fn mapping(&self, va: VirtAddr) -> Option<pt::Translation> {
        self.tables.lock().translate(&mut Frames, va)
    }

    /// Whether `[start, end)` is mapped throughout, without holes
    /// (`kern_mincore`'s walk of the entries).
    pub(crate) fn mapped_throughout(&self, s: &Sleepable, start: VirtAddr, end: VirtAddr) -> bool {
        let map = self.map.lock(s);
        let mut at = start;
        for e in map.entries() {
            let r = e.range();
            if r.end <= at {
                continue;
            }
            if r.start > at {
                return false;
            }
            at = r.end;
            if at >= end {
                return true;
            }
        }
        false
    }

    /// The CPUs this space is loaded on now, one bit each
    /// (`pmap_active_cpus`).
    pub(crate) fn loaded_cpus(&self) -> u64 {
        self.loaded_on.load(Ordering::SeqCst)
    }

    /// The physical page `va` is mapped to, if it is (for tests).
    #[cfg_attr(not(feature = "ktest"), allow(dead_code))]
    pub(crate) fn translate(&self, va: VirtAddr) -> Option<PhysAddr> {
        self.tables.lock().translate(&mut Frames, va).map(|t| t.pa)
    }

    /// The leaf that maps `va`, with its attributes.
    #[cfg(feature = "ktest")]
    pub(crate) fn leaf(&self, va: VirtAddr) -> Option<pt::Translation> {
        self.tables.lock().translate(&mut Frames, va)
    }
}

impl sched::AddressSpace for AddressSpace {
    fn activate(&self) {
        let root = self.tables.lock().root();
        self.loaded_on
            .fetch_or(1 << hal::cpu_id().0, Ordering::AcqRel);
        #[cfg(target_arch = "x86_64")]
        // SAFETY: the root's upper half is the kernel's (copied at
        // creation; the kernel's root entries never change).
        unsafe {
            arch::user::activate(root);
        }
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: a lower-half hierarchy; an ASID of our own carries no
            // other space's entries, and ASID 0 is flushed when shared.
            unsafe { arch::user::activate(root, self.asid) };
            if self.asid == 0 {
                arch::user::flush_asid(0);
            }
        }
    }

    fn deactivate(&self) {
        self.loaded_on
            .fetch_and(!(1 << hal::cpu_id().0), Ordering::AcqRel);
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        let mut frames = Frames;
        let table = self.tables.get_mut();
        // No CPU has it loaded (the scheduler holds a reference while one
        // does), so no TLB holds its entries but under its ASID. The leaf
        // entries need no clearing: the tables holding them go, and the
        // pages they map belong to the map's objects.
        #[cfg(feature = "ktest")]
        {
            // Test kernels count each one out (`mm::mapped`).
            table.clear(&mut frames, VirtAddr::ZERO, USER_END, |va, pa| {
                super::mapped::remove(va.get(), pa);
            });
            // Every large mapping gone has let its spare table go.
            assert!(!table.has_aside(), "tables set aside outlived mappings");
        }
        table.free_tables(&mut frames, VirtAddr::ZERO, USER_END);
        pt::Memory::free_frame(&mut frames, table.root());
        #[cfg(target_arch = "aarch64")]
        free_asid(self.asid);
        // Its System V segments are detached (`shmexit`).
        crate::sysv::shm_exited(core::mem::take(self.sysv_shm.get_mut()));
        // Test kernels: the page daemon, which cannot revoke the mappings
        // of a space that is ending, waits for the entries to be counted
        // out above (`wait_for_ending`).
        #[cfg(feature = "ktest")]
        {
            let me: *const Self = self;
            SPACES.lock().retain(|w| !core::ptr::eq(w.as_ptr(), me));
        }
        // The map drops after this, freeing the pages no table maps now.
    }
}

/// A mapping as a debugger sees it ([`AddressSpace::entry_info`]).
pub(crate) struct EntryInfo {
    pub(crate) start: u64,
    pub(crate) end: u64,
    /// `VM_PROT_*`.
    pub(crate) prot: u32,
    /// It has memory a core dump holds: an object (touched), not a
    /// device's (`each_dumpable_segment`).
    pub(crate) dumpable: bool,
}

/// Stops this CPU using the user space it has loaded, if the current
/// thread runs in none, so the space can be freed.
pub(crate) fn unload() {
    sched::unload_address_space(load_kernel_tables);
}

/// Points the MMU at tables with no user half. Interrupts are masked.
pub(crate) fn load_kernel_tables() {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: the kernel's own tables map the kernel as every user root
    // does.
    unsafe {
        arch::user::activate(super::kernel_root());
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: the kernel keeps nothing in the lower half.
    unsafe {
        arch::mmu::disable_lower_half();
    }
}

/// The page sizes user memory may have (`pagesizes`, the vector `AT_PAGESIZES`
/// points at, `hw.pagesizes`): the base page, then on amd64 2 MiB when
/// superpages are on (`vm.pmap.pg_ps_enabled`, which `pmap_init` reads), the
/// rest zero. arm64 would list 64 KiB between (its contiguous bit, which
/// the tables here do not use) and is left at the base page.
pub(crate) fn page_sizes() -> [u64; abi::exec::MAXPAGESIZES] {
    let mut sizes = [0u64; abi::exec::MAXPAGESIZES];
    sizes[0] = PAGE_SIZE;
    if cfg!(target_arch = "x86_64") && reserv::enabled() {
        sizes[1] = LARGE;
    }
    sizes
}

/// Test kernels, on the way to a panic: which live address spaces map the
/// frame at `pa` (the user mapping of a frame that is being freed), with
/// where, how, and what their map says is there. Takes no lock it must
/// wait for: the thread that is freeing may hold some of these.
#[cfg(feature = "ktest")]
pub(crate) fn report_mappers(pa: u64) {
    let me = AddressSpace::with_current(core::ptr::from_ref).unwrap_or(core::ptr::null());
    let spaces: alloc::vec::Vec<_> = SPACES
        .lock()
        .iter()
        .filter_map(alloc::sync::Weak::upgrade)
        .collect();
    kprintln!(
        "frame {pa:#x}: {} live address spaces, this thread's is {me:p}",
        spaces.len()
    );
    for space in &spaces {
        let at = Arc::as_ptr(space);
        let Some(tables) = space.tables.try_lock() else {
            kprintln!("  space {at:p}: tables busy");
            continue;
        };
        let mut hits = alloc::vec::Vec::new();
        tables.for_each_leaf(&mut Frames, &mut |va, size, attrs| {
            if va >= USER_END {
                return;
            }
            let bytes = match size {
                pt::PageSize::Size4K => 4096,
                pt::PageSize::Size2M => 2 << 20,
                pt::PageSize::Size1G => 1 << 30,
            };
            hits.push((va, bytes, attrs.write));
        });
        let mut found = alloc::vec::Vec::new();
        for (va, bytes, write) in hits {
            if let Some(t) = tables.translate(&mut Frames, VirtAddr::new(va))
                && t.pa.get() <= pa
                && pa < t.pa.get() + bytes
            {
                found.push((va, bytes, write));
            }
        }
        drop(tables);
        for (va, bytes, write) in found {
            kprintln!(
                "  space {at:p} (strong {}): leaf at {va:#x}, {bytes} bytes, write {write}",
                Arc::strong_count(space)
            );
            // This thread's own space has its map locked by this very
            // thread (it is freeing under the fault or the fork): its
            // entry is not read here, another's only if it can be had at
            // once.
            let guard = if core::ptr::eq(at, me) {
                None
            } else {
                space.map.try_lock()
            };
            let Some(map) = guard.as_deref() else {
                kprintln!("    map not read (this thread's own, or busy)");
                continue;
            };
            let Some(e) = map.entry(VirtAddr::new(va)) else {
                kprintln!("    no entry at the leaf");
                continue;
            };
            // The page of the leaf that is the frame, then the chain of
            // objects under the entry: who holds what at that index.
            let leaf_pa = {
                let tables = space.tables.lock();
                tables
                    .translate(&mut Frames, VirtAddr::new(va))
                    .map_or(0, |t| t.pa.get() & !(bytes - 1))
            };
            let k = (pa - leaf_pa) / PAGE_SIZE;
            let at_va = VirtAddr::new(va + k * PAGE_SIZE);
            kprintln!(
                "    entry {:#x}..{:#x} prot {:?} needs_copy {} offset {}; frame is page {k} of the leaf",
                e.start().get(),
                e.end().get(),
                e.prot(),
                e.needs_copy(),
                e.offset()
            );
            let mut index = e.index_of(at_va);
            let mut object = e.object().cloned();
            let mut depth = 0;
            while let Some(o) = object {
                kprintln!(
                    "    level {depth}: object {:p} strong {} index {index}: own page {:?}",
                    Arc::as_ptr(&o),
                    Arc::strong_count(&o),
                    o.resident_page(index)
                );
                let next = o.backing();
                object = next.map(|(b, off)| {
                    index += off;
                    b
                });
                depth += 1;
                if depth > 8 {
                    break;
                }
            }
        }
    }
    // Held on purpose: the last reference of a space dropped here would
    // run its teardown in the middle of a report.
    core::mem::forget(spaces);
}

/// The page-fault hook: resolves faults on user addresses from user mode,
/// or from the kernel's copy routines, in the current thread's space.
pub(crate) fn page_fault(f: &arch::PageFault) -> bool {
    if f.address >= USER_END || !(f.user || f.in_copy) {
        return false;
    }
    let access = match f.access {
        arch::FaultAccess::Read => Access::Read,
        arch::FaultAccess::Write => Access::Write,
        arch::FaultAccess::Execute => Access::Execute,
    };
    // Resolving may sleep (the map lock): only in a thread that could.
    if !f.interrupts_enabled || hal::interrupt::active() || hal::critical::depth() != 0 {
        // arm64 breaks before it makes: a promotion or demotion leaves
        // nothing mapped for a moment, under the tables' lock. An access
        // that may not fault looks again once that is over (FreeBSD's
        // `pmap_fault`).
        return cfg!(target_arch = "aarch64")
            && AddressSpace::with_current(|space| {
                space.maps_now(VirtAddr::new(f.address), access)
            })
            .unwrap_or(false);
    }
    AddressSpace::with_current(|space| {
        hal::irq::enable();
        // SAFETY: the fault came from a thread (interrupts were enabled,
        // outside interrupt handlers and critical sections), which may
        // sleep as the code it interrupted could have.
        let s = unsafe { Sleepable::assume() };
        if f.user {
            // SAFETY: the thread's own, straight from user mode: this
            // entry has borrowed no credential yet. amd64's `trap` does
            // this for every trap from user mode, page faults among them
            // (`trap_update_thread`). A fault in the kernel's copy
            // routines is inside an entry and leaves the credential be.
            crate::uthread::UserThread::with_current(|t| unsafe { t.cred_entered() });
        }
        // A traced process's faults are recorded (`trap_pfault`): the
        // access as `VM_PROT_*`, the result as `KERN_*`.
        let traced = crate::ktrace::point(abi::ktrace::KTR_FAULT)
            || crate::ktrace::point(abi::ktrace::KTR_FAULTEND);
        if traced {
            let prot = match access {
                Access::Read | Access::Copy => 1,
                Access::Write => 2,
                Access::Execute => 4,
            };
            crate::ktrace::fault(f.address, prot);
        }
        let r = space.fault(&s, VirtAddr::new(f.address), access);
        if traced {
            crate::ktrace::fault_end(match r {
                Ok(()) => 0,
                Err(vm::fault::FaultError::NotMapped) => 1,
                Err(vm::fault::FaultError::Protection) => 2,
                Err(vm::fault::FaultError::OutOfMemory) => 6,
                Err(vm::fault::FaultError::PastEnd) => 9,
            });
        }
        let ok = r.is_ok();
        // Masked again for the trap's return path; it restores the
        // interrupted state from the frame.
        let _ = hal::irq::disable();
        ok
    })
    .unwrap_or(false)
}
