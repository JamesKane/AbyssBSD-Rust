// SPDX-License-Identifier: BSD-2-Clause
//! Memory management glue: the boot-time frame allocator, the kernel's own
//! page tables, and the hand-over to `sys/vm`'s buddy allocator and heap.
//!
//! The kernel tables replace the loader's: the DMAP covers every RAM
//! range, the image is mapped W^X in 2 MiB leaves (`kernel.ld` aligns its
//! segments for that) with an unmapped guard page under the boot stack,
//! the console devices keep their device-window addresses, and
//! the identity map is gone. A second table maps the UEFI runtime regions
//! 1:1 for firmware calls.
//!
//! Until the buddy allocator exists, page-table frames come from
//! [`BootFrames`], which hands out free frames in address order. [`init`]
//! then carves the `VmPage` array out of free memory, gives every frame
//! nobody has used yet to the buddy allocator, and retires the boot
//! allocator.

pub(crate) mod dma;
mod heap;
pub(crate) mod kmem;
pub(crate) mod kstack;
pub(crate) mod pageout;
pub(crate) mod space;

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

use addr::{PhysAddr, VirtAddr};
use bootproto::layout::{KVA_BASE, KVA_SIZE, dmap};
use bootproto::{BootInfo, MemoryKind, MemoryRegion};
use hal::MAX_CPUS;
use pt::{Attrs, Frame, PageTable};
use sync::SpinLock;
use vm::object::reserv;
use vm::pageout::{AllocClass, Thresholds};
use vm::phys::{self, DomainId, PageMagazine, PhysAllocator, Segment, VmPage};
use vm::vmem::{Vmem, VmemError};
use vm::{Order, Pfn};

use crate::arch;

#[cfg(feature = "ktest")]
pub(crate) use heap::NO_ALLOC;
pub(crate) use heap::{heap_reclaim, heap_stats, heap_trim, start_heap_trim, zone_stats};

type Format = arch::mmu::Format;

/// Frames below this are left alone (x86 real-mode trampolines later).
pub(crate) const LOW_RESERVE: u64 = 1 << 20;

/// The address past which RAM is left unused: `hw.physmem`, a size with an
/// optional `K`, `M`, or `G` suffix, counts RAM up from the bottom and the
/// rest goes unused, as FreeBSD's loader tunable trims physical memory.
/// Without it, no limit.
fn physmem_top() -> u64 {
    // 0 until worked out (no RAM ends at 0).
    static TOP: AtomicU64 = AtomicU64::new(0);
    let top = TOP.load(Ordering::Relaxed);
    if top != 0 {
        return top;
    }
    let top = (|| {
        let Some(v) = crate::boot::value("hw.physmem") else {
            return u64::MAX;
        };
        let (digits, shift) = match v.as_bytes().last() {
            Some(b'k' | b'K') => (&v[..v.len() - 1], 10),
            Some(b'm' | b'M') => (&v[..v.len() - 1], 20),
            Some(b'g' | b'G') => (&v[..v.len() - 1], 30),
            _ => (v, 0),
        };
        let Some(want) = digits
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_shl(shift))
        else {
            return u64::MAX;
        };
        let mut seen = 0u64;
        for r in crate::boot::memory_map().iter().filter(|r| r.kind.is_ram()) {
            let range = r.range();
            let len = range.end.get() - range.start.get();
            if seen + len >= want {
                let top = range.start.get() + (want - seen);
                kprintln!("memory: hw.physmem={v}: RAM above {top:#x} left unused");
                return top;
            }
            seen += len;
        }
        u64::MAX
    })();
    TOP.store(top, Ordering::Relaxed);
    top
}

/// Hands out free frames in address order until the buddy allocator takes
/// over.
#[derive(Debug)]
struct BootFrames {
    region: usize,
    next: u64,
    /// Frames handed out so far.
    used: u64,
    retired: bool,
}

impl BootFrames {
    const fn new() -> Self {
        Self {
            region: 0,
            next: 0,
            used: 0,
            retired: false,
        }
    }

    fn take(&mut self) -> Option<PhysAddr> {
        if self.retired {
            return None;
        }
        let map = crate::boot::memory_map();
        while let Some(r) = map.get(self.region) {
            let range = r.range();
            let start = self.next.max(range.start.get()).max(LOW_RESERVE);
            let end = range.end.get().min(physmem_top());
            if r.kind == MemoryKind::Free && start + 4096 <= end {
                self.next = start + 4096;
                self.used += 1;
                return Some(PhysAddr::new(start));
            }
            self.region += 1;
        }
        None
    }

    /// The part of free region `i` this allocator has not handed out.
    fn unused_part(&self, i: usize, r: &MemoryRegion) -> Option<(u64, u64)> {
        if r.kind != MemoryKind::Free || i < self.region {
            return None;
        }
        let range = r.range();
        let mut start = range.start.get().max(LOW_RESERVE);
        if i == self.region {
            start = start.max(self.next);
        }
        let end = range.end.get().min(physmem_top());
        (start < end).then_some((start, end))
    }

    /// `pages` contiguous frames from the top of the highest free region
    /// that has room, outside what [`BootFrames::take`] handed out. Only
    /// valid as the last allocation before retiring.
    fn carve(&mut self, pages: u64) -> Option<PhysAddr> {
        let map = crate::boot::memory_map();
        let bytes = pages * 4096;
        map.iter().enumerate().rev().find_map(|(i, r)| {
            let (start, end) = self.unused_part(i, r)?;
            (end - start >= bytes).then(|| PhysAddr::new(end - bytes))
        })
    }
}

static FRAMES: SpinLock<BootFrames> = SpinLock::new(BootFrames::new());

/// The buddy allocator, once [`init`] has built it.
static PHYS: SpinLock<Option<PhysAllocator<'static>>> = SpinLock::new(None);

/// Each CPU's cache of single pages, touched only by that CPU, from thread
/// context, in a critical section.
struct PageCaches([UnsafeCell<PageMagazine>; MAX_CPUS]);

// SAFETY: see the type's comment: a CPU's slot is only used by that CPU,
// in a critical section (no other thread runs there meanwhile), and never
// from interrupt context (which could interrupt that use).
unsafe impl Sync for PageCaches {}

static PAGE_CACHES: PageCaches =
    PageCaches([const { UnsafeCell::new(PageMagazine::new()) }; MAX_CPUS]);
/// How many pages each CPU's cache holds (they count as free in
/// [`phys_stats`]). Written only by the owning CPU, on its own cache line.
#[repr(align(64))]
struct CachedCount(AtomicU64);
static CACHED_PAGES: [CachedCount; MAX_CPUS] = [const { CachedCount(AtomicU64::new(0)) }; MAX_CPUS];

/// Runs `f` on this CPU's page cache in a critical section, then
/// publishes the cache's size. Not from interrupt context.
fn with_page_cache<R>(f: impl FnOnce(&mut PageMagazine) -> R) -> R {
    hal::critical::enter();
    let cpu = hal::cpu_id().index();
    // SAFETY: this CPU's slot, in a critical section, from thread context
    // (see `PageCaches`).
    let m = unsafe { &mut *PAGE_CACHES.0[cpu].get() };
    let r = f(m);
    CACHED_PAGES[cpu].0.store(m.len() as u64, Ordering::Relaxed);
    hal::critical::exit();
    r
}

/// The paging thresholds, set with the buddy allocator.
static THRESHOLDS: sync::Once<Thresholds> = sync::Once::new();

/// Free pages in the buddy allocator as of its last change, read without
/// its lock (FreeBSD's `vmd_free_count`: pages in the CPUs' caches are
/// not free). Written only under [`PHYS`]'s lock.
static FREE: AtomicU64 = AtomicU64::new(0);

/// FreeBSD's paging thresholds for this machine's memory.
pub(crate) fn thresholds() -> Thresholds {
    THRESHOLDS
        .get()
        .copied()
        .unwrap_or(const { Thresholds::new(0, 0) })
}

/// Free pages, as the paging policy counts them (see [`FREE`]).
pub(crate) fn free_count() -> u64 {
    FREE.load(Ordering::Relaxed)
}

/// Records `a`'s free pages in [`FREE`]; the caller holds [`PHYS`].
fn publish(a: &PhysAllocator<'_>) {
    FREE.store(a.domain_stats(USER_ZONE).free, Ordering::Relaxed);
}

/// Allocates a block of `order` from the buddy allocator for the kernel
/// (`VM_ALLOC_SYSTEM`; `VM_ALLOC_INTERRUPT` in an interrupt handler).
pub(crate) fn alloc_pages(order: Order) -> Option<PhysAddr> {
    alloc_pages_for(order, AllocClass::System)
}

/// Allocates a block of `order` for `class`, leaving the free pages that
/// class may not take (`_vm_domain_allocate`; see `vm::pageout`), single
/// pages through this CPU's cache. Never reclaims: callers that may,
/// do. In an interrupt handler the class is
/// [`AllocClass::Interrupt`].
pub(crate) fn alloc_pages_for(order: Order, class: AllocClass) -> Option<PhysAddr> {
    if hal::interrupt::active() {
        return alloc_locked(order, AllocClass::Interrupt);
    }
    if order != Order::ZERO {
        return alloc_locked(order, class);
    }
    with_page_cache(|m| {
        if m.is_empty() {
            let mut phys = PHYS.lock();
            let a = phys.as_mut()?;
            // A refill is a `VM_ALLOC_NORMAL` allocation, as
            // `vm_page_zone_import`'s: below the reserve the cache stays
            // empty, and the kernel takes its pages one at a time.
            let t = thresholds();
            m.refill_above(a, USER_ZONE, t.floor(AllocClass::Normal));
            if m.is_empty() {
                let page = t
                    .allows(a.domain_stats(USER_ZONE).free, class, 1)
                    .then(|| a.alloc_only(Order::ZERO, USER_ZONE))
                    .flatten();
                publish(a);
                return page.map(Pfn::addr);
            }
            publish(a);
        }
        m.pop().map(Pfn::addr)
    })
}

/// What a panic or an NMI says of the two zones: free pages, and free
/// blocks by order (where the allocator is not held).
pub(crate) fn zone_report() {
    let Some(phys) = PHYS.try_lock() else {
        kprintln!("zones: allocator busy");
        return;
    };
    let Some(a) = phys.as_ref() else {
        return;
    };
    for (name, zone) in [("user", USER_ZONE), ("kernel", KERNEL_ZONE)] {
        let st = a.domain_stats(zone);
        kprintln!(
            "zone {name}: {} of {} pages free, blocks by order {:?}",
            st.free,
            st.managed,
            a.free_blocks(zone)
        );
    }
    drop(phys);
    kprintln!("heap: {:?}", heap::heap_stats_now());
}

/// A block of `order` from the buddy allocator itself, for `class`.
fn alloc_locked(order: Order, class: AllocClass) -> Option<PhysAddr> {
    let mut phys = PHYS.lock();
    let a = phys.as_mut()?;
    // The kernel's blocks come from the kernel zone, where nothing else
    // splits them (a heap block needs its pages in a row); pages for
    // objects come from the user zone alone, below the reserve for the class.
    let user_ok = thresholds().allows(a.domain_stats(USER_ZONE).free, class, order.pages());
    let page = if class == AllocClass::Normal {
        user_ok.then(|| a.alloc_only(order, USER_ZONE)).flatten()
    } else {
        a.alloc_only(order, KERNEL_ZONE)
            .or_else(|| user_ok.then(|| a.alloc_only(order, USER_ZONE)).flatten())
    };
    publish(a);
    page.map(Pfn::addr)
}

/// A block of `order` for a reservation, as one allocation (freed whole, or
/// split by [`split_user_block`]), from the objects' zone, its contents
/// unspecified: `None` if it has none or the free pages are below what an
/// object may take.
pub(crate) fn alloc_user_block(order: Order) -> Option<PhysAddr> {
    if hal::interrupt::active() {
        return None;
    }
    let mut phys = PHYS.lock();
    let a = phys.as_mut()?;
    if !thresholds().allows(
        a.domain_stats(USER_ZONE).free,
        AllocClass::Normal,
        order.pages(),
    ) {
        return None;
    }
    let page = a.alloc_only(order, USER_ZONE);
    publish(a);
    page.map(Pfn::addr)
}

/// Makes the block of `order` at `pa`, from [`alloc_user_block`], single
/// allocated pages, each freed alone.
pub(crate) fn split_user_block(pa: PhysAddr, order: Order) {
    let mut phys = PHYS.lock();
    let phys = phys
        .as_mut()
        .expect("split_user_block before the buddy allocator");
    phys.make_single_pages(Pfn::containing(pa), order);
}

/// A block of `order`, aligned to its size, its contents unspecified, as
/// single allocated pages (each freed alone, at order 0), for an object's
/// pages: from the buddy
/// allocator itself, `None` if it has no such block or the free pages are
/// below what an object may take.
pub(crate) fn alloc_single_pages_block(order: Order) -> Option<PhysAddr> {
    if hal::interrupt::active() {
        return None;
    }
    let mut phys = PHYS.lock();
    let a = phys.as_mut()?;
    if !thresholds().allows(
        a.domain_stats(USER_ZONE).free,
        AllocClass::Normal,
        order.pages(),
    ) {
        return None;
    }
    let page = a
        .alloc_only(order, USER_ZONE)
        .map(|pfn| a.make_single_pages(pfn, order));
    publish(a);
    page.map(Pfn::addr)
}

/// Returns the pages this CPU's cache holds to the buddy allocator, so
/// they can merge into larger blocks. Not from interrupt context.
pub(crate) fn drain_page_cache() {
    with_page_cache(|m| {
        if m.is_empty() {
            return;
        }
        let mut phys = PHYS.lock();
        let Some(a) = phys.as_mut() else {
            return;
        };
        if let Err(e) = m.drain(a, true) {
            panic!("drain_page_cache: {e}");
        }
        publish(a);
    });
}

/// Frees `count` frames from `pa` on, single allocated pages all, straight
/// to the buddy allocator under one hold of its lock.
pub(crate) fn free_single_pages_run(pa: PhysAddr, count: u64) {
    let mut phys = PHYS.lock();
    let phys = phys
        .as_mut()
        .expect("free_single_pages_run before the buddy allocator");
    if let Err(e) = phys.free_run(Pfn::containing(pa), usize::try_from(count).unwrap_or(0)) {
        panic!("free_single_pages_run: {e}");
    }
    publish(phys);
}

/// Returns a block from [`alloc_pages`]. A bad free is a kernel bug.
pub(crate) fn free_pages(pa: PhysAddr, order: Order) {
    let pfn = Pfn::containing(pa);
    // An object's page in a reservation goes back to it (`KernelPages::free`),
    // never straight here.
    #[cfg(feature = "ktest")]
    assert!(
        !reservation_table().is_some_and(|t| t.covers(pfn)),
        "{pfn:?} freed past its reservation"
    );
    if order == Order::ZERO && !hal::interrupt::active() {
        let cached = with_page_cache(|m| {
            if m.push(pfn).is_ok() {
                return true;
            }
            let mut phys = PHYS.lock();
            let a = phys
                .as_mut()
                .expect("free_pages before the buddy allocator");
            if let Err(e) = m.drain(a, false) {
                panic!("free_pages: {e}");
            }
            publish(a);
            m.push(pfn).is_ok()
        });
        if cached {
            return;
        }
    }
    let mut phys = PHYS.lock();
    let phys = phys
        .as_mut()
        .expect("free_pages before the buddy allocator");
    if let Err(e) = phys.free(pfn, order) {
        panic!("free_pages: {e}");
    }
    publish(phys);
}

/// The rule that a frame is freed only once no user page table maps it
/// (`vm::Object::free_range`, `vm::object::Evicted::free`, and every
/// other way an object lets a page go), checked in test kernels: each
/// frame has a count of the user page-table entries that map it, kept
/// where an entry is written, replaced or removed and where an address
/// space ends, and a frame that is freed with a count is a panic there.
pub(crate) mod mapped {
    use super::PhysAddr;

    #[cfg(feature = "ktest")]
    mod counts {
        use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};

        static COUNTS: AtomicPtr<AtomicU32> = AtomicPtr::new(core::ptr::null_mut());
        static LEN: AtomicUsize = AtomicUsize::new(0);

        pub(super) fn start(frames: u64) {
            let n = usize::try_from(frames).expect("frames");
            let counts: alloc::vec::Vec<AtomicU32> = (0..n).map(|_| AtomicU32::new(0)).collect();
            let counts = alloc::boxed::Box::leak(counts.into_boxed_slice());
            // The length first: a reader that sees the pointer sees it.
            LEN.store(n, Ordering::Release);
            COUNTS.store(counts.as_mut_ptr(), Ordering::Release);
        }

        pub(super) fn of(frame: u64) -> Option<&'static AtomicU32> {
            let p = COUNTS.load(Ordering::Acquire);
            let i = usize::try_from(frame).ok()?;
            if p.is_null() || i >= LEN.load(Ordering::Acquire) {
                return None;
            }
            // SAFETY: `start` leaked a slice of `LEN` counts at `p`
            // (stored before the pointer), and `i` is within it.
            Some(unsafe { &*p.add(i) })
        }
    }

    /// Starts the counting, before the first user address space (the
    /// test runner, with the heap up).
    #[cfg(feature = "ktest")]
    pub(crate) fn start() {
        counts::start(super::dma::top_of_ram() / 4096);
    }

    /// A user page-table entry now maps `pa`.
    #[inline]
    pub(crate) fn add(pa: PhysAddr) {
        #[cfg(feature = "ktest")]
        if let Some(c) = counts::of(pa.get() / 4096) {
            c.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        #[cfg(not(feature = "ktest"))]
        let _ = pa;
    }

    /// The entry at `va` that mapped `pa` is gone.
    #[inline]
    pub(crate) fn remove(va: u64, pa: PhysAddr) {
        #[cfg(feature = "ktest")]
        if let Some(c) = counts::of(pa.get() / 4096) {
            use core::sync::atomic::Ordering::Relaxed;
            let had = c.try_update(Relaxed, Relaxed, |n| n.checked_sub(1));
            assert!(
                had.is_ok(),
                "the user mapping of frame {:#x} at {va:#x} was not counted",
                pa.get()
            );
        }
        #[cfg(not(feature = "ktest"))]
        let _ = (va, pa);
    }

    /// An object's page at `pa` is being freed: nothing may map it. (Only
    /// objects' pages are looked at: `/dev/mem` may map any frame, the
    /// kernel's own among them, which come and go under such a mapping.)
    #[inline]
    pub(crate) fn freeing(pa: PhysAddr) {
        #[cfg(feature = "ktest")]
        if let Some(c) = counts::of(pa.get() / 4096) {
            let n = c.load(core::sync::atomic::Ordering::Relaxed);
            if n != 0 {
                super::space::report_mappers(pa.get());
            }
            assert!(
                n == 0,
                "frame {:#x} is freed while {n} user page-table entries map it",
                pa.get()
            );
        }
        #[cfg(not(feature = "ktest"))]
        let _ = pa;
    }
}

/// How many reservations' worth of memory is free in blocks large enough
/// for one, in the objects' zone.
#[cfg(feature = "ktest")]
pub(crate) fn free_blocks_of_a_reservation() -> u64 {
    PHYS.lock().as_ref().map_or(0, |a| {
        let order = reserv::ORDER as usize;
        a.free_blocks(USER_ZONE)
            .iter()
            .enumerate()
            .skip(order)
            .map(|(o, n)| n << (o - order))
            .sum()
    })
}

/// Frame counts from the buddy allocator; cached pages count as free.
pub(crate) fn phys_stats() -> phys::Stats {
    let mut s = PHYS
        .lock()
        .as_ref()
        .map(PhysAllocator::stats)
        .unwrap_or_default();
    s.free += CACHED_PAGES
        .iter()
        .map(|c| c.0.load(Ordering::Relaxed))
        .sum::<u64>();
    s
}

/// Page-table frames: from the boot allocator, then the buddy allocator.
struct Frames;

impl pt::Memory for Frames {
    fn alloc_frame(&mut self) -> Option<PhysAddr> {
        let pa = match alloc_pages(Order::ZERO) {
            Some(pa) => pa,
            None => FRAMES.lock().take()?,
        };
        self.frame(pa).fill(0);
        Some(pa)
    }

    fn frame(&mut self, pa: PhysAddr) -> &mut Frame {
        let va = dmap(pa).expect("page-table frame outside the DMAP");
        // SAFETY: `pa` is a page-table frame (from `alloc_frame`, or a
        // root being read), RAM in the DMAP, used only by the table code
        // while it holds the lock of the table the frame belongs to (the
        // kernel map's lock for the kernel's tables, an address space's
        // `tables` lock for its own, nothing yet for a table being built)
        // or during single-threaded init. Nothing else makes a reference
        // to a frame: a new address space reads the live kernel root
        // through a raw pointer (`copy_kernel_half`).
        unsafe { &mut *(va.get() as *mut Frame) }
    }

    #[cfg(target_arch = "aarch64")]
    fn invalidate_broken_range(&mut self, va: VirtAddr, len: u64) {
        arch::mmu::flush_range(va, len);
    }

    fn demoted(&mut self) {
        space::DEMOTIONS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }

    fn free_frame(&mut self, pa: PhysAddr) {
        free_pages(pa, Order::ZERO);
    }

    fn invalidate_broken(&mut self, va: VirtAddr) {
        #[cfg(target_arch = "aarch64")]
        // Every address space's, so the table's own need not be known.
        arch::mmu::flush_page(va);
        // x86 replaces entries without this.
        #[cfg(target_arch = "x86_64")]
        let _ = va;
    }
}

// SAFETY: `kernel.ld` defines these symbols at the image's section
// boundaries. Only their addresses are taken, never their values.
unsafe extern "C" {
    static __kernel_start: u8;
    static __text_end: u8;
    static __rodata_end: u8;
    static __boot_stack_guard: u8;
    static __kernel_end: u8;
}

/// Kernel image section boundaries, at run time (slid) addresses.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    pub(crate) start: u64,
    pub(crate) text_end: u64,
    pub(crate) rodata_end: u64,
    pub(crate) guard: u64,
    pub(crate) end: u64,
}

pub(crate) fn layout() -> Layout {
    Layout {
        start: (&raw const __kernel_start) as u64,
        text_end: (&raw const __text_end) as u64,
        rodata_end: (&raw const __rodata_end) as u64,
        guard: (&raw const __boot_stack_guard) as u64,
        end: (&raw const __kernel_end) as u64,
    }
}

/// The tables built by [`init`].
#[derive(Debug)]
pub(crate) struct Tables {
    /// The table firmware runtime calls run under.
    pub(crate) firmware_root: PhysAddr,
}

/// The live kernel page table. Changes to it (kernel stacks, `kmem`) go
/// through this lock.
static KERNEL_MAP: SpinLock<Option<PageTable<Format>>> = SpinLock::new(None);

/// Summarizes the memory map, builds the kernel tables, switches to them,
/// and starts the buddy allocator.
pub(crate) fn init(info: &BootInfo) -> Tables {
    let map = crate::boot::memory_map();
    let pages =
        |k: MemoryKind| -> u64 { map.iter().filter(|r| r.kind == k).map(|r| r.pages).sum() };
    let ram: u64 = map
        .iter()
        .filter(|r| r.kind.is_ram())
        .map(|r| r.pages)
        .sum();
    kprintln!(
        "memory: {} MiB RAM, {} MiB free, {} regions",
        (ram * 4096) >> 20,
        (pages(MemoryKind::Free) * 4096) >> 20,
        map.len()
    );

    let mut mem = Frames;
    let mut kernel =
        PageTable::<Format>::new(&mut mem, arch::mmu::max_leaf()).expect("kernel root");
    let mut map_or_die = |t: &mut PageTable<Format>, va: VirtAddr, pa: PhysAddr, len, a| {
        t.map(&mut mem, va, pa, len, a)
            .unwrap_or_else(|e| panic!("mapping {va:?} -> {pa:?} ({len:#x}): {e:?}"));
    };

    // The DMAP, coalescing adjacent RAM of any kind so large pages fit.
    for (start, end) in ram_ranges(map) {
        let va = dmap(start).expect("RAM beyond the DMAP");
        map_or_die(
            &mut kernel,
            va,
            start,
            end.get() - start.get(),
            Attrs::KERNEL_RW,
        );
    }

    // The image, W^X, with the guard page left out. The segments start
    // on 2 MiB boundaries, so all but the boot stack is in 2 MiB leaves.
    let l = layout();
    let phys = |va: u64| info.kernel.phys + (va - info.kernel.virt.get());
    for (from, to, attrs) in [
        (l.start, l.text_end, Attrs::KERNEL_RX),
        (l.text_end, l.rodata_end, Attrs::KERNEL_RO),
        (l.rodata_end, l.guard, Attrs::KERNEL_RW),
        (l.guard + 4096, l.end, Attrs::KERNEL_RW),
    ] {
        if to > from {
            map_or_die(
                &mut kernel,
                VirtAddr::new(from),
                phys(from),
                to - from,
                attrs,
            );
        }
    }

    // The console devices, where the loader put them.
    if let Some(m) = info.serial.get().and_then(|s| match s {
        bootproto::Serial::Ns16550Mmio(m) | bootproto::Serial::Pl011(m) => Some(m),
        bootproto::Serial::Ns16550Port { .. } => None,
    }) {
        let (va, pa, len) = page_span(m.virt, m.phys, m.size);
        map_or_die(&mut kernel, va, pa, len, Attrs::DEVICE);
    }
    if let Some(f) = info.framebuffer.get() {
        let (va, pa, len) = page_span(f.virt, f.phys, f.size);
        map_or_die(&mut kernel, va, pa, len, Attrs::FRAMEBUFFER);
    }

    // Kernel virtual memory gets its top-level tables now, before the
    // firmware table copies the upper half.
    kernel
        .populate_root(&mut mem, VirtAddr::new(KVA_BASE), KVA_SIZE)
        .expect("KVA tables");

    let firmware = firmware_table(&mut mem, &kernel, map);

    // SAFETY: the new table maps the image (code, data, the boot stack),
    // the DMAP (boot info, page tables), and the console devices at the
    // addresses in use now.
    unsafe { arch::mmu::install_kernel_tables(kernel.root()) };
    *KERNEL_MAP.lock() = Some(kernel);
    let used = FRAMES.lock().used;
    kprintln!("page tables: {} KiB in {used} frames", used * 4);

    init_phys(map);
    Tables {
        firmware_root: firmware,
    }
}

/// The domain of pages for objects (`vm_phys` domains, here zones): most of
/// RAM, where single pages come from and go to.
const USER_ZONE: DomainId = DomainId(0);
/// The domain of the kernel's blocks of pages in a row, which nothing takes
/// single pages from, so that they stay whole: an eighth of RAM (at least
/// 32 MiB), at the low end of the first range that holds it.
const KERNEL_ZONE: DomainId = DomainId(1);

/// Builds the buddy allocator over all RAM above [`LOW_RESERVE`] and hands
/// it every free frame the boot allocator has not used.
fn init_phys(map: &[MemoryRegion]) {
    let mut segs = [Segment {
        start: Pfn(0),
        end: Pfn(0),
        domain: DomainId(0),
    }; phys::MAX_SEGMENTS];
    let mut n = 0;
    for (start, end) in ram_ranges(map) {
        let start = Pfn::containing(PhysAddr::new(start.get().max(LOW_RESERVE)));
        let end = Pfn::containing(end);
        if start >= end {
            continue;
        }
        if n == segs.len() {
            kprintln!("phys: more than {n} RAM ranges; ignoring the rest");
            break;
        }
        segs[n] = Segment {
            start,
            end,
            domain: DomainId(0),
        };
        n += 1;
    }
    // The kernel zone, cut from the low end of the first range with room
    // for it and as much again.
    let total: u64 = segs[..n].iter().map(Segment::pages).sum();
    let zone = (total / 8).clamp(8192, total / 4).next_multiple_of(4096);
    if let Some(i) = segs[..n].iter().position(|s| s.pages() >= 2 * zone)
        && n < segs.len()
    {
        segs.copy_within(i..n, i + 1);
        n += 1;
        let whole = segs[i];
        segs[i] = Segment {
            start: whole.start,
            end: whole.start.add(zone),
            domain: KERNEL_ZONE,
        };
        segs[i + 1] = Segment {
            start: whole.start.add(zone),
            end: whole.end,
            domain: USER_ZONE,
        };
    }
    let segs = &segs[..n];
    let entries = phys::pages_needed(segs);
    let array_pages = (entries * size_of::<VmPage>() as u64).div_ceil(4096);

    let mut frames = FRAMES.lock();
    let array = frames
        .carve(array_pages)
        .expect("no room for the page array");
    let va = dmap(array).expect("page array outside the DMAP");
    let count = usize::try_from(entries).expect("page array size");
    let first = va.get() as *mut VmPage;
    for i in 0..count {
        // SAFETY: `carve` reserved `array_pages` pages (free RAM in the
        // DMAP, page aligned) for the `count` entries, which nothing else
        // uses. The memory holds whatever bytes were there, which need
        // not be values of `VmPage` (it has an enumerated field), so each
        // entry is written through the raw pointer before a reference to
        // any is made.
        unsafe { first.add(i).write(VmPage::RESERVED) };
    }
    // SAFETY: `carve` reserved these frames (free RAM in the DMAP) for the
    // array, and the boot allocator is retired below, so nothing else will
    // ever use them. Every entry was just written, so the slice is of
    // values of `VmPage`.
    let pages = unsafe { core::slice::from_raw_parts_mut(first, count) };
    let mut alloc = PhysAllocator::new(pages, segs).expect("buddy allocator setup");
    let carved = (array.get(), array.get() + array_pages * 4096);
    for (i, r) in map.iter().enumerate() {
        let Some((start, end)) = frames.unused_part(i, r) else {
            continue;
        };
        for (s, e) in [(start, end.min(carved.0)), (start.max(carved.1), end)] {
            if s < e {
                alloc.add_free(
                    Pfn::containing(PhysAddr::new(s)),
                    Pfn::containing(PhysAddr::new(e)),
                );
            }
        }
    }
    frames.retired = true;
    drop(frames);
    let stats = alloc.stats();
    kprintln!(
        "phys: {} MiB in {n} segments, {} MiB free, page array {} KiB",
        (stats.managed * 4096) >> 20,
        (stats.free * 4096) >> 20,
        array_pages * 4
    );
    let user = alloc.domain_stats(USER_ZONE);
    let _ = THRESHOLDS.set(Thresholds::new(user.managed, user.free));
    publish(&alloc);
    *PHYS.lock() = Some(alloc);
}

/// The places for the objects' reservations, one for each 2 MiB of RAM,
/// unless they are turned off.
static RESERVATIONS: core::sync::atomic::AtomicPtr<reserv::Table> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The table [`reservations_from_env`] made.
pub(crate) fn reservation_table() -> Option<&'static reserv::Table> {
    // SAFETY: null, or the table `reservations_from_env` leaked, stored once
    // and never freed.
    unsafe { RESERVATIONS.load(Ordering::Acquire).as_ref() }
}

/// Turns reservations (`vm_reserv.c`) on, unless the loader or command line
/// sets FreeBSD's tunable for large user mappings to 0 (on is its default
/// there too), and makes their table; a test kernel makes it in any case.
pub(crate) fn reservations_from_env() {
    let name: &[u8] = if cfg!(target_arch = "x86_64") {
        b"vm.pmap.pg_ps_enabled"
    } else {
        b"vm.pmap.superpages_enabled"
    };
    let on = crate::kenv::get(name).is_none_or(|v| v != b"0");
    if !on && !cfg!(feature = "ktest") {
        return;
    }
    // Taken first: making the table allocates.
    let ranges: alloc::vec::Vec<_> = PHYS.lock().as_ref().map_or_else(Default::default, |a| {
        let mut all = alloc::vec::Vec::with_capacity(64);
        all.extend(a.segments().map(|s| s.start..s.end).take(64));
        all
    });
    let table = alloc::boxed::Box::new(reserv::Table::new(ranges));
    RESERVATIONS.store(alloc::boxed::Box::into_raw(table), Ordering::Release);
    if on {
        reserv::set_enabled(true);
        kprintln!("vm: reservations on");
    }
}

/// Frames held unused in reservations: free to whoever needs them, once
/// asked back.
pub(crate) fn reserved_frames() -> u64 {
    let held = space::RESERVED_FRAMES.sum(core::sync::atomic::Ordering::Relaxed);
    u64::try_from(held).unwrap_or(0)
}

/// Free page frames now.
pub(crate) fn free_frames() -> u64 {
    PHYS.lock().as_ref().map_or(0, |a| a.stats().free) + reserved_frames()
}

/// Maps `[va, va + len)` to fresh frames in the kernel table, zeroed. On
/// failure nothing stays mapped.
pub(crate) fn map_fresh(va: VirtAddr, len: u64, attrs: Attrs) -> Result<(), pt::MapError> {
    let mut map = KERNEL_MAP.lock();
    let table = map.as_mut().expect("kernel map");
    let mut done = 0;
    while done < len {
        let r = Frames
            .alloc_frame_checked()
            .ok_or(pt::MapError::OutOfMemory)
            .and_then(|pa| {
                table
                    .map(&mut Frames, va + done, pa, 4096, attrs)
                    .inspect_err(|_| {
                        free_pages(pa, Order::ZERO);
                    })
            });
        if let Err(e) = r {
            unmap_locked(table, va, done);
            return Err(e);
        }
        done += 4096;
    }
    arch::mmu::sync_new_mappings();
    Ok(())
}

/// The kernel virtual memory arena: stacks and device mappings.
pub(crate) static KVA: SpinLock<Vmem<1024>> = SpinLock::new(Vmem::new(KVA_BASE, KVA_SIZE, 4096));

/// Why a device could not be mapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeviceMapError {
    /// No kernel virtual memory.
    Address(VmemError),
    /// The page tables could not be extended.
    Map(pt::MapError),
}

/// Maps the device registers at `[pa, pa + len)` (uncached) into kernel
/// virtual memory for the life of the kernel, returning the address of
/// `pa`.
pub(crate) fn map_device(pa: PhysAddr, len: u64) -> Result<VirtAddr, DeviceMapError> {
    map_device_with(pa, len, Attrs::DEVICE)
}

/// [`map_device`], write-combining: for a prefetchable aperture (video
/// memory), including one the kernel's console already maps that way.
pub(crate) fn map_device_wc(pa: PhysAddr, len: u64) -> Result<VirtAddr, DeviceMapError> {
    map_device_with(pa, len, Attrs::FRAMEBUFFER)
}

fn map_device_with(pa: PhysAddr, len: u64, attrs: Attrs) -> Result<VirtAddr, DeviceMapError> {
    let off = pa.get() % 4096;
    let span =
        addr::align_up(len + off, 4096).ok_or(DeviceMapError::Map(pt::MapError::Misaligned))?;
    let va = VirtAddr::new(
        KVA.lock()
            .alloc(span, 4096)
            .map_err(DeviceMapError::Address)?,
    );
    let mut map = KERNEL_MAP.lock();
    let table = map.as_mut().expect("kernel map");
    if let Err(e) = table.map(&mut Frames, va, pa - off, span, attrs) {
        // Mappings made before an out-of-memory failure stay, and the
        // address range is leaked with them rather than reused.
        return Err(DeviceMapError::Map(e));
    }
    arch::mmu::sync_new_mappings();
    Ok(va + off)
}

/// Unmaps `[va, va + len)` from the kernel table, removes the stale
/// translations from every CPU, and frees the frames. Call from thread
/// context with interrupts enabled (the shootdown waits for other CPUs).
/// Undoes [`map_device`]: unmaps the registers (the frames are the
/// device's, not freed) and returns the address range.
pub(crate) fn unmap_device(va: VirtAddr, len: u64) {
    let off = va.get() % 4096;
    let Some(span) = addr::align_up(len + off, 4096) else {
        return;
    };
    let base = va - off;
    {
        let mut map = KERNEL_MAP.lock();
        map.as_mut()
            .expect("kernel map")
            .unmap(&mut Frames, base, span, |_| {})
            .unwrap_or_else(|e| panic!("unmapping device {va:?}+{len:#x}: {e:?}"));
    }
    crate::smp::shootdown_kernel(base, span);
    let _ = KVA.lock().free(base.get(), span);
}

pub(crate) fn unmap_and_free(va: VirtAddr, len: u64) {
    let mut freed = alloc::vec::Vec::new();
    {
        let mut map = KERNEL_MAP.lock();
        map.as_mut()
            .expect("kernel map")
            .unmap(&mut Frames, va, len, |pa| freed.push(pa))
            .unwrap_or_else(|e| panic!("unmapping {va:?}+{len:#x}: {e:?}"));
    }
    crate::smp::shootdown_kernel(va, len);
    for pa in freed {
        free_pages(pa, Order::ZERO);
    }
}

/// Unmaps a range nobody has used yet (a failed `map_fresh`): no other
/// CPU can have cached it, so no shootdown.
fn unmap_locked(table: &mut PageTable<Format>, va: VirtAddr, len: u64) {
    table
        .unmap(&mut Frames, va, len, |pa| free_pages(pa, Order::ZERO))
        .unwrap_or_else(|e| panic!("unmapping {va:?}+{len:#x}: {e:?}"));
    flush_range(va, len);
}

/// Drops this CPU's translations for `[va, va + len)` (every CPU's on
/// aarch64, where TLBI broadcasts).
pub(crate) fn flush_range(va: VirtAddr, len: u64) {
    let mut off = 0;
    while off < len {
        arch::mmu::flush_page(va + off);
        off += 4096;
    }
}

/// The kernel page table's root, for loading on other CPUs.
pub(crate) fn kernel_root() -> PhysAddr {
    KERNEL_MAP.lock().as_ref().expect("kernel map").root()
}

/// A page table identity-mapping `[pa, pa + len)` (executable), for CPUs
/// turning their MMU on. Built from buddy frames; never freed.
#[cfg(target_arch = "aarch64")]
pub(crate) fn identity_table(pa: PhysAddr, len: u64) -> PhysAddr {
    let mut t =
        PageTable::<Format>::new(&mut Frames, arch::mmu::max_leaf()).expect("identity root");
    let start = pa.align_down(2 << 20);
    let end = addr::align_up(pa.get() + len, 2 << 20).expect("identity range");
    t.map(
        &mut Frames,
        VirtAddr::new(start.get()),
        start,
        end - start.get(),
        Attrs::IDENTITY,
    )
    .expect("identity map");
    t.root()
}

/// `n` contiguous free pages below 1 MiB (which the buddy allocator never
/// manages), for the x86 start-up trampoline. Reserved for good.
#[cfg(target_arch = "x86_64")]
pub(crate) fn low_pages(n: u64) -> Option<PhysAddr> {
    static TAKEN: SpinLock<u64> = SpinLock::new(0);
    let mut taken = TAKEN.lock();
    if *taken != 0 {
        return None;
    }
    let bytes = n * 4096;
    let found = crate::boot::memory_map().iter().rev().find_map(|r| {
        let range = r.range();
        let end = range.end.get().min(LOW_RESERVE);
        // Page 0 holds the real-mode IVT; keep away from it.
        let start = range.start.get().max(0x1000);
        (r.kind == MemoryKind::Free && end >= start + bytes).then(|| end - bytes)
    })?;
    *taken = found;
    Some(PhysAddr::new(found))
}

impl Frames {
    /// A zeroed frame from the buddy allocator only (no boot fallback).
    fn alloc_frame_checked(&mut self) -> Option<PhysAddr> {
        let pa = alloc_pages(Order::ZERO)?;
        pt::Memory::frame(self, pa).fill(0);
        Some(pa)
    }
}

/// Copies the kernel's half of the live kernel root (entries 256 to 511)
/// into `root`, the root of a table being built, so that the new table
/// shares the kernel's tables (x86_64; aarch64 has a root of its own for
/// the upper half).
#[cfg(target_arch = "x86_64")]
pub(super) fn copy_kernel_half(root: PhysAddr) {
    let from = dmap(kernel_root()).expect("kernel root outside the DMAP");
    let to = dmap(root).expect("page-table frame outside the DMAP");
    let (from, to) = (from.get() as *const u64, to.get() as *mut u64);
    for i in 256..512 {
        // SAFETY: both are page-table frames of 512 entries, RAM in the
        // DMAP. `root` is a new table's, which only the caller reaches.
        // The kernel root is live, and another CPU may hold a reference
        // to it under the kernel map's lock, so none is made here: each
        // entry is read through the raw pointer. The upper entries are
        // set before the first address space is made and never change,
        // so the read races no write.
        unsafe { to.add(i).write(from.add(i).read_volatile()) };
    }
}

/// Looks up `va` in the live kernel tables.
#[cfg_attr(not(feature = "ktest"), allow(dead_code))]
pub(crate) fn translate(va: VirtAddr) -> Option<pt::Translation> {
    KERNEL_MAP.lock().as_ref()?.translate(&mut Frames, va)
}

/// Calls `f` for every leaf of the live kernel tables, the direct map
/// included (`PageTable::for_each_leaf`). The kernel map's lock is held:
/// `f` must not map or allocate.
#[cfg(feature = "ktest")]
pub(crate) fn kernel_leaves(f: &mut dyn FnMut(u64, pt::PageSize, Attrs)) {
    if let Some(map) = KERNEL_MAP.lock().as_ref() {
        map.for_each_leaf(&mut Frames, f);
    }
}

/// The page-aligned span covering `[virt, virt + size)`.
fn page_span(virt: VirtAddr, phys: PhysAddr, size: u64) -> (VirtAddr, PhysAddr, u64) {
    let off = virt.get() % 4096;
    let len = addr::align_up(size + off, 4096).unwrap_or(4096);
    (virt - off, phys - off, len)
}

/// RAM ranges, adjacent regions merged.
fn ram_ranges(map: &[MemoryRegion]) -> impl Iterator<Item = (PhysAddr, PhysAddr)> + '_ {
    let mut it = map
        .iter()
        .filter(|r| r.kind.is_ram())
        .map(MemoryRegion::range)
        .peekable();
    core::iter::from_fn(move || {
        let first = it.next()?;
        let mut end = first.end;
        while let Some(next) = it.next_if(|n| n.start == end) {
            end = next.end;
        }
        Some((first.start, end))
    })
}

/// The table UEFI runtime calls run under: the runtime regions (and the
/// MMIO firmware needs at runtime) mapped 1:1, sharing the kernel's upper
/// half. On x86_64 that means copying the kernel's upper PML4 entries into
/// a second root; on aarch64 the upper half is TTBR1 and needs nothing.
fn firmware_table(mem: &mut Frames, kernel: &PageTable<Format>, map: &[MemoryRegion]) -> PhysAddr {
    use pt::Memory;
    let mut t = PageTable::<Format>::new(mem, arch::mmu::max_leaf()).expect("firmware root");
    if cfg!(target_arch = "x86_64") {
        let upper: Frame = *mem.frame(kernel.root());
        mem.frame(t.root())[256..].copy_from_slice(&upper[256..]);
    }
    const EFI_MEMORY_RUNTIME: u64 = 1 << 63;
    for r in map {
        let attrs = match r.kind {
            // Runtime code regions often mix code and data.
            MemoryKind::RuntimeCode => Attrs::IDENTITY,
            MemoryKind::RuntimeData => Attrs {
                exec: false,
                ..Attrs::IDENTITY
            },
            MemoryKind::Mmio | MemoryKind::Reserved
                if r.firmware_attributes & EFI_MEMORY_RUNTIME != 0 =>
            {
                Attrs {
                    global: false,
                    ..Attrs::DEVICE
                }
            }
            _ => continue,
        };
        let range = r.range();
        t.map(
            mem,
            VirtAddr::new(range.start.get()),
            range.start,
            range.len(),
            attrs,
        )
        .unwrap_or_else(|e| panic!("firmware mapping {range:?}: {e:?}"));
    }
    t.root()
}
