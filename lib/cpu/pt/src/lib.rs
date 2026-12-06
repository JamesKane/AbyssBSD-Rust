// SPDX-License-Identifier: BSD-2-Clause
//! Four-level page tables with 4 KiB granules, for x86_64 and aarch64, and
//! the aarch64 format as an SMMUv3 walks it for devices ([`smmu`]).
//!
//! The walk is the same on both architectures (9 index bits per level,
//! 4 KiB / 2 MiB / 1 GiB leaves); only the entry encodings differ, and those
//! live behind [`Format`]. [`PageTable`] builds and queries a table through
//! a [`Memory`] implementation that owns the frames, so the same code serves
//! the loader (frames from UEFI, identity mapped), the kernel (frames from
//! the physical allocator, reached through the DMAP), and host tests
//! (frames in a `Vec`).
//!
//! This crate only builds tables. Loading them into the MMU, and TLB
//! maintenance, belong to the architecture code.

#![no_std]
#![forbid(unsafe_code)]

pub mod aarch64;
pub mod smmu;
pub mod x86_64;

use core::marker::PhantomData;

pub use addr::{PhysAddr, VirtAddr};

/// Entries per table.
pub const ENTRIES: usize = 512;

/// One page-table frame.
pub type Frame = [u64; ENTRIES];

/// Leaf sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageSize {
    /// 4 KiB, a level-1 leaf (x86 PTE, Arm level 3 page).
    Size4K,
    /// 2 MiB, a level-2 leaf (x86 PDE with PS, Arm level 2 block).
    Size2M,
    /// 1 GiB, a level-3 leaf (x86 PDPTE with PS, Arm level 1 block).
    Size1G,
}

impl PageSize {
    /// Size in bytes.
    #[must_use]
    pub const fn bytes(self) -> u64 {
        match self {
            Self::Size4K => 1 << 12,
            Self::Size2M => 1 << 21,
            Self::Size1G => 1 << 30,
        }
    }

    /// The table level a leaf of this size lives in (1 = last level).
    #[must_use]
    pub const fn level(self) -> Level {
        match self {
            Self::Size4K => Level(1),
            Self::Size2M => Level(2),
            Self::Size1G => Level(3),
        }
    }

    const fn at_level(level: Level) -> Option<Self> {
        match level.0 {
            1 => Some(Self::Size4K),
            2 => Some(Self::Size2M),
            3 => Some(Self::Size1G),
            _ => None,
        }
    }
}

/// A table level, counted from the leaves: 1 is the last level, 4 the root.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Level(u8);

impl Level {
    /// The root level.
    pub const ROOT: Self = Self(4);

    /// The level number.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// The bytes one entry at this level covers.
    #[must_use]
    pub const fn span(self) -> u64 {
        1 << (12 + 9 * (self.0 as u32 - 1))
    }

    /// The table index `va` selects at this level.
    #[must_use]
    pub const fn index(self, va: VirtAddr) -> usize {
        let shift = 12 + 9 * (self.0 as u32 - 1);
        ((va.get() >> shift) & 0x1ff) as usize
    }
}

/// Memory type of a mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cache {
    /// Normal memory, write-back cacheable.
    WriteBack,
    /// Normal memory, uncached but write-combining (framebuffers).
    WriteCombining,
    /// Device registers: uncached, no speculation, no combining.
    Device,
}

/// Access rights and memory type of a mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attrs {
    /// Writable.
    pub write: bool,
    /// Executable (at the privilege level that owns it).
    pub exec: bool,
    /// Accessible from user mode.
    pub user: bool,
    /// Shared by every address space (not tagged with an ASID/PCID).
    pub global: bool,
    /// Memory type.
    pub cache: Cache,
}

impl Attrs {
    /// Kernel code.
    pub const KERNEL_RX: Self = Self::kernel(false, true, Cache::WriteBack);
    /// Kernel read-only data.
    pub const KERNEL_RO: Self = Self::kernel(false, false, Cache::WriteBack);
    /// Kernel data.
    pub const KERNEL_RW: Self = Self::kernel(true, false, Cache::WriteBack);
    /// Device registers.
    pub const DEVICE: Self = Self::kernel(true, false, Cache::Device);
    /// A framebuffer.
    pub const FRAMEBUFFER: Self = Self::kernel(true, false, Cache::WriteCombining);
    /// The loader's temporary identity map. The only W+X mapping, gone once
    /// the kernel installs its own tables.
    pub const IDENTITY: Self = Self {
        write: true,
        exec: true,
        user: false,
        global: false,
        cache: Cache::WriteBack,
    };

    const fn kernel(write: bool, exec: bool, cache: Cache) -> Self {
        Self {
            write,
            exec,
            user: false,
            global: true,
            cache,
        }
    }
}

/// An architecture's page-table entry encoding.
pub trait Format {
    /// Whether a valid entry may only become one of another block size
    /// through an invalid entry, with its translations flushed between
    /// (Arm's break-before-make).
    const BREAK_BEFORE_MAKE: bool;
    /// A pointer to a next-level table.
    fn table(next: PhysAddr) -> u64;
    /// A leaf mapping `pa` with `attrs`.
    fn leaf(pa: PhysAddr, size: PageSize, attrs: Attrs) -> u64;
    /// Whether the entry is valid at all.
    fn is_valid(entry: u64) -> bool;
    /// Whether a valid entry at `level` (above 1) points to a table rather
    /// than being a leaf.
    fn is_table(entry: u64, level: Level) -> bool;
    /// The address a valid entry points to (table or leaf base).
    fn address(entry: u64, level: Level) -> PhysAddr;
    /// Decodes a valid leaf's attributes.
    fn attrs(entry: u64, level: Level) -> Attrs;
    /// Whether `va` is a well-formed address for this architecture.
    fn is_canonical(va: VirtAddr) -> bool;
    /// Whether the hardware, or a fault the kernel took, marked the leaf
    /// as used since it was last cleared (x86's accessed bit, Arm's access
    /// flag). A new leaf is made referenced.
    fn referenced(entry: u64) -> bool;
    /// The leaf with its referenced bit set to `on`.
    fn with_referenced(entry: u64, on: bool) -> u64;
}

/// Frames that page tables live in.
pub trait Memory {
    /// Allocates a zeroed frame, or `None` when out of memory.
    fn alloc_frame(&mut self) -> Option<PhysAddr>;
    /// The frame at `pa`, which an earlier [`Memory::alloc_frame`] returned.
    fn frame(&mut self, pa: PhysAddr) -> &mut Frame;
    /// Returns a table frame [`PageTable::free_tables`] took out of use.
    fn free_frame(&mut self, pa: PhysAddr);
    /// The leaf that maps `va` was just made invalid on the way to being
    /// replaced ([`Format::BREAK_BEFORE_MAKE`]): no CPU's TLB holds a
    /// translation of it once this returns.
    fn invalidate_broken(&mut self, va: VirtAddr);
    /// [`Self::invalidate_broken`] for every page of `[va, va + len)`,
    /// which were just made invalid together.
    fn invalidate_broken_range(&mut self, va: VirtAddr, len: u64) {
        for off in (0..len).step_by(4096) {
            self.invalidate_broken(va + off);
        }
    }
    /// A 2 MiB leaf was replaced by a table of small ones (for counting).
    fn demoted(&mut self) {}
}

/// Why a mapping failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// Addresses or length are not 4 KiB aligned.
    Misaligned,
    /// The virtual range is not canonical or wraps.
    BadAddress(VirtAddr),
    /// Part of the range is already mapped.
    AlreadyMapped(VirtAddr),
    /// No frame for an intermediate table.
    OutOfMemory,
}

/// Why an unmapping failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnmapError {
    /// Address or length are not 4 KiB aligned.
    Misaligned,
    /// Part of the range is not mapped.
    NotMapped(VirtAddr),
    /// Part of the range is mapped by a 2 MiB or 1 GiB leaf.
    LargePage(VirtAddr),
}

/// What [`PageTable::each_leaf`] comes upon.
#[derive(Clone, Copy, Debug)]
enum Visit {
    /// A 4 KiB leaf: its address and entry.
    Small(VirtAddr, u64),
    /// A 2 MiB user leaf at `first`, of which `[from, to)` is in the range.
    Large {
        first: VirtAddr,
        entry: u64,
        from: u64,
        to: u64,
        whole: bool,
    },
    /// A 2 MiB user leaf at `0`, mapping from `1`, removed whole because
    /// it could not be demoted.
    Aborted(VirtAddr, PhysAddr),
}

/// Why [`PageTable::promote`] left a table of small mappings as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Declined {
    /// There is no table there, or an entry of it maps nothing yet.
    NotFilled,
    /// Its mappings are not of consecutive frames from one aligned to
    /// 2 MiB, all user memory alike.
    Unlike,
}

/// A page-table hierarchy rooted at one top-level frame.
#[derive(Debug)]
pub struct PageTable<F: Format> {
    root: PhysAddr,
    max_leaf: PageSize,
    /// Tables out of use since their leaves became one large one, kept
    /// for demotions (`pmap_insert_pt_page`): the newest, whose first word
    /// is the next one's address, or 0.
    aside: Option<PhysAddr>,
    _format: PhantomData<F>,
}

/// A successful lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    /// The physical address `va` maps to.
    pub pa: PhysAddr,
    /// Size of the leaf that maps it.
    pub size: PageSize,
    /// The leaf's attributes.
    pub attrs: Attrs,
}

impl<F: Format> PageTable<F> {
    /// Allocates an empty root. Mappings use leaves up to `max_leaf`.
    pub fn new(mem: &mut impl Memory, max_leaf: PageSize) -> Result<Self, MapError> {
        let root = mem.alloc_frame().ok_or(MapError::OutOfMemory)?;
        Ok(Self {
            root,
            max_leaf,
            aside: None,
            _format: PhantomData,
        })
    }

    /// A handle on an existing hierarchy rooted at `root`, for lookups and
    /// further mappings. The leaf limit is the 4 KiB minimum.
    #[must_use]
    pub const fn from_root(root: PhysAddr) -> Self {
        Self {
            root,
            max_leaf: PageSize::Size4K,
            aside: None,
            _format: PhantomData,
        }
    }

    /// The root frame, for loading into the MMU.
    #[must_use]
    pub const fn root(&self) -> PhysAddr {
        self.root
    }

    /// Maps `[va, va + len)` to `[pa, pa + len)`, using the largest leaves
    /// that alignment and `max_leaf` allow.
    ///
    /// On error, mappings made before the failure stay in place.
    pub fn map(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        pa: PhysAddr,
        len: u64,
        attrs: Attrs,
    ) -> Result<(), MapError> {
        let small = PageSize::Size4K.bytes();
        if !va.is_aligned(small) || !pa.is_aligned(small) || !len.is_multiple_of(small) {
            return Err(MapError::Misaligned);
        }
        if len == 0 {
            return Ok(());
        }
        let last = va.checked_add(len - 1).ok_or(MapError::BadAddress(va))?;
        if !F::is_canonical(va) || !F::is_canonical(last) || (va.get() ^ last.get()) >> 47 != 0 {
            return Err(MapError::BadAddress(va));
        }
        let mut done = 0;
        while done < len {
            let (v, p) = (va + done, pa + done);
            let size = self.leaf_size(v, p, len - done);
            self.map_one(mem, v, p, size, attrs)?;
            done += size.bytes();
        }
        Ok(())
    }

    fn leaf_size(&self, va: VirtAddr, pa: PhysAddr, left: u64) -> PageSize {
        [PageSize::Size1G, PageSize::Size2M]
            .into_iter()
            .find(|s| {
                *s <= self.max_leaf
                    && va.is_aligned(s.bytes())
                    && pa.is_aligned(s.bytes())
                    && left >= s.bytes()
            })
            .unwrap_or(PageSize::Size4K)
    }

    fn map_one(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        pa: PhysAddr,
        size: PageSize,
        attrs: Attrs,
    ) -> Result<(), MapError> {
        let mut table = self.root;
        let mut level = Level::ROOT;
        while level != size.level() {
            let i = level.index(va);
            let e = mem.frame(table)[i];
            table = if !F::is_valid(e) {
                let next = mem.alloc_frame().ok_or(MapError::OutOfMemory)?;
                mem.frame(table)[i] = F::table(next);
                next
            } else if F::is_table(e, level) {
                F::address(e, level)
            } else {
                return Err(MapError::AlreadyMapped(va));
            };
            level = Level(level.0 - 1);
        }
        let i = level.index(va);
        let slot = &mut mem.frame(table)[i];
        if F::is_valid(*slot) {
            return Err(MapError::AlreadyMapped(va));
        }
        *slot = F::leaf(pa, size, attrs);
        Ok(())
    }

    /// Gives every root entry covering `[va, va + len)` a next-level
    /// table, so that roots which copy this root's entries (the firmware
    /// table, later address spaces) see mappings added there afterwards.
    pub fn populate_root(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        len: u64,
    ) -> Result<(), MapError> {
        let span = 1u64 << 39;
        let mut v = va.align_down(span);
        let end = va.checked_add(len).ok_or(MapError::BadAddress(va))?;
        while v < end {
            let i = Level::ROOT.index(v);
            let e = mem.frame(self.root)[i];
            if !F::is_valid(e) {
                let next = mem.alloc_frame().ok_or(MapError::OutOfMemory)?;
                mem.frame(self.root)[i] = F::table(next);
            } else if !F::is_table(e, Level::ROOT) {
                return Err(MapError::AlreadyMapped(v));
            }
            match v.checked_add(span) {
                Some(n) => v = n,
                None => break,
            }
        }
        Ok(())
    }

    /// Removes the 4 KiB mappings covering `[va, va + len)`, passing each
    /// unmapped physical page to `f`. Intermediate tables stay in place.
    ///
    /// The range must be mapped entirely with 4 KiB leaves; on error,
    /// pages before the failure are already unmapped. The caller flushes
    /// the TLB.
    pub fn unmap(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        len: u64,
        mut f: impl FnMut(PhysAddr),
    ) -> Result<(), UnmapError> {
        let small = PageSize::Size4K.bytes();
        if !va.is_aligned(small) || !len.is_multiple_of(small) {
            return Err(UnmapError::Misaligned);
        }
        let mut done = 0;
        while done < len {
            let v = va + done;
            let mut table = self.root;
            let mut level = Level::ROOT;
            while level.0 > 1 {
                let e = mem.frame(table)[level.index(v)];
                if !F::is_valid(e) {
                    return Err(UnmapError::NotMapped(v));
                }
                if !F::is_table(e, level) {
                    return Err(UnmapError::LargePage(v));
                }
                table = F::address(e, level);
                level = Level(level.0 - 1);
            }
            let slot = &mut mem.frame(table)[level.index(v)];
            if !F::is_valid(*slot) {
                return Err(UnmapError::NotMapped(v));
            }
            let pa = F::address(*slot, level);
            *slot = 0;
            f(pa);
            done += small;
        }
        Ok(())
    }

    /// The level-1 table covering `va`, creating the tables on the way if
    /// `create`; a 2 MiB user leaf there is demoted. `Err` if another
    /// larger leaf covers it.
    fn leaf_table(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        create: bool,
    ) -> Result<Option<PhysAddr>, MapError> {
        let mut table = self.root;
        let mut level = Level::ROOT;
        while level.0 > 1 {
            let i = level.index(va);
            let e = mem.frame(table)[i];
            table = if F::is_valid(e) {
                if F::is_table(e, level) {
                    F::address(e, level)
                } else if Self::is_user_large(e, level) {
                    Self::demote_at(mem, &mut self.aside, table, i, va)
                        .ok_or(MapError::OutOfMemory)?
                } else {
                    return Err(MapError::AlreadyMapped(va));
                }
            } else if create {
                let next = mem.alloc_frame().ok_or(MapError::OutOfMemory)?;
                mem.frame(table)[i] = F::table(next);
                next
            } else {
                return Ok(None);
            };
            level = Level(level.0 - 1);
        }
        Ok(Some(table))
    }

    /// Maps the 4 KiB page at `va` to `pa`, replacing any 4 KiB mapping
    /// there; returns the replaced one. The caller flushes the TLB if
    /// something was replaced.
    pub fn set(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        pa: PhysAddr,
        attrs: Attrs,
    ) -> Result<Option<Translation>, MapError> {
        let small = PageSize::Size4K.bytes();
        if !va.is_aligned(small) || !pa.is_aligned(small) {
            return Err(MapError::Misaligned);
        }
        if !F::is_canonical(va) {
            return Err(MapError::BadAddress(va));
        }
        let table = self
            .leaf_table(mem, va, true)?
            .ok_or(MapError::OutOfMemory)?;
        let slot = &mut mem.frame(table)[Level(1).index(va)];
        let old = F::is_valid(*slot).then(|| Translation {
            pa: F::address(*slot, Level(1)),
            size: PageSize::Size4K,
            attrs: F::attrs(*slot, Level(1)),
        });
        *slot = F::leaf(pa, PageSize::Size4K, attrs);
        Ok(old)
    }

    /// Maps the 2 MiB at `va` (aligned to it) to `pa` (aligned too) with
    /// one leaf, where nothing is mapped yet.
    pub fn set_large(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        pa: PhysAddr,
        attrs: Attrs,
    ) -> Result<(), MapError> {
        let size = PageSize::Size2M;
        if !va.is_aligned(size.bytes()) || !pa.is_aligned(size.bytes()) {
            return Err(MapError::Misaligned);
        }
        if !F::is_canonical(va) {
            return Err(MapError::BadAddress(va));
        }
        self.map_one(mem, va, pa, size, attrs)
    }

    /// Calls `f` for every 2 MiB leaf of user memory inside `[va, va + len)`:
    /// its address, the frame it maps and its attributes. The tables of
    /// small leaves are not looked into, nor the empty parts of the range.
    pub fn large_leaves(
        &self,
        mem: &mut impl Memory,
        va: VirtAddr,
        len: u64,
        f: &mut dyn FnMut(VirtAddr, PhysAddr, Attrs),
    ) {
        let end = va.get().saturating_add(len);
        Self::large_below(mem, self.root, Level::ROOT, 0, va.get(), end, f);
    }

    fn large_below(
        mem: &mut impl Memory,
        table: PhysAddr,
        level: Level,
        base: u64,
        start: u64,
        end: u64,
        f: &mut dyn FnMut(VirtAddr, PhysAddr, Attrs),
    ) {
        let span = level.span();
        let slots = ENTRIES as u64;
        let first = (start.max(base) - base) / span;
        let last = (end.min(base.saturating_add(span * slots)) - base)
            .div_ceil(span)
            .min(slots);
        for i in first..last {
            let i = usize::try_from(i).unwrap_or(ENTRIES);
            let e = mem.frame(table)[i];
            if !F::is_valid(e) {
                continue;
            }
            let va = base + span * i as u64;
            if level.0 > 2 && F::is_table(e, level) {
                Self::large_below(
                    mem,
                    F::address(e, level),
                    Level(level.0 - 1),
                    va,
                    start,
                    end,
                    f,
                );
            } else if Self::is_user_large(e, level) && va >= start && va + span <= end {
                f(VirtAddr::new(va), F::address(e, level), F::attrs(e, level));
            }
        }
    }

    /// Whether the valid entry at `level` is a 2 MiB leaf of user memory,
    /// the kind the range operations act on and demote. (The kernel's
    /// large leaves are never changed in part: its code may be running
    /// through one.)
    fn is_user_large(e: u64, level: Level) -> bool {
        level.0 == 2 && !F::is_table(e, level) && F::attrs(e, level).user
    }

    /// Replaces the table of small leaves for the 2 MiB around `va` with
    /// one large leaf, if the 512 of them are user memory mapped alike to
    /// consecutive frames from one aligned to 2 MiB (`pmap_promote_pde`);
    /// the large leaf counts as referenced only if all were. Returns the
    /// table, out of use. The caller flushes the whole 2 MiB, so that no
    /// CPU keeps a small translation or the way to the table, and only
    /// then gives it to [`Self::set_aside`].
    pub fn promote(&mut self, mem: &mut impl Memory, va: VirtAddr) -> Result<PhysAddr, Declined> {
        let span = PageSize::Size2M.bytes();
        let first = VirtAddr::new(va.get() & !(span - 1));
        let mut table = self.root;
        let mut level = Level::ROOT;
        while level.0 > 2 {
            let e = mem.frame(table)[level.index(first)];
            if !F::is_valid(e) || !F::is_table(e, level) {
                return Err(Declined::NotFilled);
            }
            table = F::address(e, level);
            level = Level(level.0 - 1);
        }
        let i = level.index(first);
        let e = mem.frame(table)[i];
        if !F::is_valid(e) || !F::is_table(e, level) {
            return Err(Declined::NotFilled);
        }
        let small = F::address(e, level);
        let one = Level(1);
        let head = mem.frame(small)[0];
        if !F::is_valid(head) {
            return Err(Declined::NotFilled);
        }
        let (base, attrs) = (F::address(head, one), F::attrs(head, one));
        if !base.is_aligned(span) || !attrs.user {
            return Err(Declined::Unlike);
        }
        let mut referenced = F::referenced(head);
        // From the end: a table filled from its start fails at once.
        for n in (1..ENTRIES).rev() {
            let e = mem.frame(small)[n];
            if !F::is_valid(e) {
                return Err(Declined::NotFilled);
            }
            if F::address(e, one) != base + n as u64 * PageSize::Size4K.bytes()
                || F::attrs(e, one) != attrs
            {
                return Err(Declined::Unlike);
            }
            referenced &= F::referenced(e);
        }
        let large = F::with_referenced(F::leaf(base, PageSize::Size2M, attrs), referenced);
        if F::BREAK_BEFORE_MAKE {
            mem.frame(table)[i] = 0;
            mem.invalidate_broken_range(first, span);
        }
        mem.frame(table)[i] = large;
        Ok(small)
    }

    /// Keeps `table`, which [`Self::promote`] returned and whose 2 MiB the
    /// caller has flushed since, for a later demotion.
    pub fn set_aside(&mut self, mem: &mut impl Memory, table: PhysAddr) {
        mem.frame(table)[0] = self.aside.map_or(0, PhysAddr::get);
        self.aside = Some(table);
    }

    /// Whether any table is set aside: as long as a promoted mapping lasts.
    #[must_use]
    pub const fn has_aside(&self) -> bool {
        self.aside.is_some()
    }

    /// The newest table set aside, taken off the list.
    fn take_aside(mem: &mut impl Memory, aside: &mut Option<PhysAddr>) -> Option<PhysAddr> {
        let table = (*aside)?;
        let next = mem.frame(table)[0];
        *aside = (next != 0).then(|| PhysAddr::new(next));
        Some(table)
    }

    /// Replaces the 2 MiB leaf at index `i` of `table`, which maps `va`,
    /// with a table of 512 small leaves that map the same, referenced if
    /// it was (`pmap_demote_pde`), and returns the table: one set aside,
    /// or else a new one. `None` with no frame for it: the leaf is as it
    /// was. The caller flushes `va`'s translation along with whatever it
    /// changes.
    fn demote_at(
        mem: &mut impl Memory,
        aside: &mut Option<PhysAddr>,
        table: PhysAddr,
        i: usize,
        va: VirtAddr,
    ) -> Option<PhysAddr> {
        let small = Self::take_aside(mem, aside).or_else(|| mem.alloc_frame())?;
        let e = mem.frame(table)[i];
        let level = PageSize::Size2M.level();
        let (base, attrs) = (F::address(e, level), F::attrs(e, level));
        let referenced = F::referenced(e);
        for (n, slot) in (0u64..).zip(mem.frame(small).iter_mut()) {
            let leaf = F::leaf(base + n * PageSize::Size4K.bytes(), PageSize::Size4K, attrs);
            *slot = F::with_referenced(leaf, referenced);
        }
        if F::BREAK_BEFORE_MAKE {
            mem.frame(table)[i] = 0;
            mem.invalidate_broken(va);
        }
        mem.frame(table)[i] = F::table(small);
        mem.demoted();
        Some(small)
    }

    /// `f` with each small page of the 2 MiB mapping of `base` at `start`.
    fn each_page(base: PhysAddr, start: VirtAddr, f: &mut impl FnMut(VirtAddr, PhysAddr)) {
        let small = PageSize::Size4K.bytes();
        for n in 0..ENTRIES as u64 {
            f(start + n * small, base + n * small);
        }
    }

    /// Visits what is mapped in `[va, va + len)`; `f` returns each entry's
    /// new value (0 to clear it), or `None` for a 2 MiB leaf to have it
    /// demoted and its pages in the range visited. Absent tables are
    /// skipped whole at every level, so a sparse range costs what is
    /// mapped in it; leaves larger than 2 MiB, and the kernel's of 2 MiB,
    /// are left alone.
    fn each_leaf(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        len: u64,
        mut f: impl FnMut(Visit) -> Option<u64>,
    ) {
        let end = va.get().saturating_add(len);
        Self::walk(
            mem,
            &mut self.aside,
            self.root,
            Level::ROOT,
            va.get(),
            end,
            &mut f,
        );
    }

    /// [`Self::each_leaf`] within `table` (at `level`) for `[start, end)`.
    fn walk(
        mem: &mut impl Memory,
        aside: &mut Option<PhysAddr>,
        table: PhysAddr,
        level: Level,
        start: u64,
        end: u64,
        f: &mut impl FnMut(Visit) -> Option<u64>,
    ) {
        let span = level.span();
        let mut v = start;
        while v < end {
            // The next boundary of this level's entries, or `end`.
            let next = (v | (span - 1)).saturating_add(1).min(end);
            let i = level.index(VirtAddr::new(v));
            let e = mem.frame(table)[i];
            if F::is_valid(e) {
                if level.0 == 1 {
                    if let Some(new) = f(Visit::Small(VirtAddr::new(v), e)) {
                        mem.frame(table)[i] = new;
                    }
                } else if F::is_table(e, level) {
                    let below = F::address(e, level);
                    Self::walk(mem, aside, below, Level(level.0 - 1), v, next, f);
                } else if Self::is_user_large(e, level) {
                    let first = VirtAddr::new(v & !(span - 1));
                    let whole = v == first.get() && next - v == span;
                    let large = Visit::Large {
                        first,
                        entry: e,
                        from: v,
                        to: next,
                        whole,
                    };
                    if let Some(new) = f(large) {
                        mem.frame(table)[i] = new;
                        // A mapping gone needs no table to come apart into.
                        if new == 0
                            && let Some(spare) = Self::take_aside(mem, aside)
                        {
                            mem.free_frame(spare);
                        }
                    } else if let Some(small) = Self::demote_at(mem, aside, table, i, first) {
                        Self::walk(mem, aside, small, Level(1), v, next, f);
                    } else {
                        // `pmap_demote_pde_abort`: the whole mapping goes.
                        mem.frame(table)[i] = 0;
                        let base = F::address(e, level);
                        let _ = f(Visit::Aborted(first, base));
                    }
                }
            }
            if next == u64::MAX {
                break;
            }
            v = next;
        }
    }

    /// Removes the mappings in `[va, va + len)`, skipping holes, and
    /// passes each removed 4 KiB page to `f`: all 512 of a 2 MiB user
    /// mapping the range covers. One it covers in part is demoted first,
    /// or, with no frame for that, removed whole (the pages outside the
    /// range fault back in). The caller flushes the TLB.
    pub fn clear(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        len: u64,
        mut f: impl FnMut(VirtAddr, PhysAddr),
    ) {
        self.each_leaf(mem, va, len, |visit| {
            match visit {
                Visit::Small(v, e) => f(v, F::address(e, Level(1))),
                Visit::Large {
                    first,
                    entry,
                    whole: true,
                    ..
                } => Self::each_page(F::address(entry, Level(2)), first, &mut f),
                Visit::Large { .. } => return None,
                Visit::Aborted(first, base) => Self::each_page(base, first, &mut f),
            }
            Some(0)
        });
    }

    /// Reads and clears the referenced bit of each 4 KiB page mapped in
    /// `[va, va + len)` (`pmap_ts_referenced`): `f` gets the address, the
    /// page's physical address, and whether it was referenced since the
    /// last time. The pages of a 2 MiB mapping share one bit, which is
    /// cleared only when the range holds the one page of it that the
    /// address and the table's root pick, and the mapping is never
    /// demoted for this. Nothing is flushed: as FreeBSD does on x86, a TLB
    /// entry that still holds the old bit hides the next access until it
    /// is evicted, which ageing tolerates.
    pub fn age(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        len: u64,
        mut f: impl FnMut(VirtAddr, PhysAddr, bool),
    ) {
        let root = self.root.get() >> 12;
        self.each_leaf(mem, va, len, |visit| match visit {
            Visit::Small(v, e) => {
                f(v, F::address(e, Level(1)), F::referenced(e));
                Some(F::with_referenced(e, false))
            }
            Visit::Large {
                first,
                entry,
                from,
                to,
                ..
            } => {
                let small = PageSize::Size4K.bytes();
                let base = F::address(entry, Level(2));
                let picked = ((first.get() >> 21) ^ root) % ENTRIES as u64;
                let mut clear = false;
                for at in (from..to).step_by(4096) {
                    let n = (at - first.get()) / small;
                    f(VirtAddr::new(at), base + n * small, F::referenced(entry));
                    clear |= n == picked;
                }
                Some(if clear {
                    F::with_referenced(entry, false)
                } else {
                    entry
                })
            }
            // Never asked for.
            Visit::Aborted(..) => Some(0),
        });
    }

    /// Rewrites the attributes of the mappings in `[va, va + len)` with
    /// `f`, calling `changed` for each mapping that changed (once, with
    /// its first address, for a 2 MiB user one the range covers). A 2 MiB
    /// mapping covered in part, whose attributes `f` would change, is
    /// demoted first; with no frame for that it is removed whole, its
    /// pages passed to `removed` (and `changed`). The caller flushes the
    /// TLB.
    pub fn protect(
        &mut self,
        mem: &mut impl Memory,
        va: VirtAddr,
        len: u64,
        f: impl Fn(Attrs) -> Attrs,
        mut changed: impl FnMut(VirtAddr),
        mut removed: impl FnMut(VirtAddr, PhysAddr),
    ) {
        self.each_leaf(mem, va, len, |visit| match visit {
            Visit::Small(v, e) => {
                let old = F::attrs(e, Level(1));
                let new = f(old);
                if new == old {
                    return Some(e);
                }
                changed(v);
                Some(F::leaf(F::address(e, Level(1)), PageSize::Size4K, new))
            }
            Visit::Large {
                first,
                entry,
                whole,
                ..
            } => {
                let old = F::attrs(entry, Level(2));
                let new = f(old);
                if new == old {
                    Some(entry)
                } else if whole {
                    changed(first);
                    Some(F::leaf(F::address(entry, Level(2)), PageSize::Size2M, new))
                } else {
                    None
                }
            }
            Visit::Aborted(first, base) => {
                Self::each_page(base, first, &mut |v, pa| {
                    changed(v);
                    removed(v, pa);
                });
                Some(0)
            }
        });
    }

    /// Frees the tables below the root entries covering `[va, va + len)`
    /// and clears those entries, and frees the tables set aside. The leaves' pages are the caller's; it
    /// clears them first and flushes the TLB after.
    pub fn free_tables(&mut self, mem: &mut impl Memory, va: VirtAddr, len: u64) {
        let span = 1u64 << 39;
        let end = va.get().saturating_add(len);
        let mut v = va.get() & !(span - 1);
        while v < end {
            let i = Level::ROOT.index(VirtAddr::new(v));
            let e = mem.frame(self.root)[i];
            if F::is_valid(e) && F::is_table(e, Level::ROOT) {
                Self::free_below(mem, F::address(e, Level::ROOT), Level(3));
                mem.frame(self.root)[i] = 0;
            }
            v = match v.checked_add(span) {
                Some(n) => n,
                None => break,
            };
        }
        while let Some(spare) = Self::take_aside(mem, &mut self.aside) {
            mem.free_frame(spare);
        }
    }

    fn free_below(mem: &mut impl Memory, table: PhysAddr, level: Level) {
        if level.0 > 1 {
            // One entry at a time: a copy of the table would put 4 KiB on
            // the kernel stack at each level.
            for i in 0..mem.frame(table).len() {
                let e = mem.frame(table)[i];
                if F::is_valid(e) && F::is_table(e, level) {
                    Self::free_below(mem, F::address(e, level), Level(level.0 - 1));
                }
            }
        }
        mem.free_frame(table);
    }

    /// Looks up the mapping for `va`.
    pub fn translate(&self, mem: &mut impl Memory, va: VirtAddr) -> Option<Translation> {
        let mut table = self.root;
        let mut level = Level::ROOT;
        loop {
            let e = mem.frame(table)[level.index(va)];
            if !F::is_valid(e) {
                return None;
            }
            if level.0 > 1 && F::is_table(e, level) {
                table = F::address(e, level);
                level = Level(level.0 - 1);
                continue;
            }
            let size = PageSize::at_level(level)?;
            let offset = va.get() & (size.bytes() - 1);
            return Some(Translation {
                pa: F::address(e, level) + offset,
                size,
                attrs: F::attrs(e, level),
            });
        }
    }

    /// How many 4 KiB pages of `[va, va + len)` are mapped (a larger leaf
    /// counts the pages of it inside the range): FreeBSD's
    /// `pmap_resident_count` over a range. Walks only the tables that
    /// exist.
    pub fn resident(&self, mem: &mut impl Memory, va: VirtAddr, len: u64) -> u64 {
        let end = va.get().saturating_add(len);
        Self::resident_below(mem, self.root, Level::ROOT, 0, va.get(), end)
    }

    /// The pages mapped in `[start, end)` under `table`, a level-`level`
    /// table covering addresses from `base`.
    fn resident_below(
        mem: &mut impl Memory,
        table: PhysAddr,
        level: Level,
        base: u64,
        start: u64,
        end: u64,
    ) -> u64 {
        let span = level.span();
        // Only the entries the range reaches, read one at a time: a copy
        // of the table per level would not fit a kernel stack.
        let first = start.saturating_sub(base) / span;
        let last = (end.saturating_sub(base).div_ceil(span)).min(512);
        let mut n = 0;
        for i in first..last {
            let Ok(ix) = usize::try_from(i) else { break };
            let e = mem.frame(table)[ix];
            let lo = base + span * i;
            let hi = lo.saturating_add(span);
            if hi <= start || lo >= end || !F::is_valid(e) {
                continue;
            }
            if level.0 > 1 && F::is_table(e, level) {
                n += Self::resident_below(
                    mem,
                    F::address(e, level),
                    Level(level.0 - 1),
                    lo,
                    start,
                    end,
                );
            } else {
                n += (hi.min(end) - lo.max(start)).div_ceil(4096);
            }
        }
        n
    }

    /// Calls `f` for every leaf in the hierarchy: the address its place
    /// in the tables gives it (48 bits, not sign-extended), its size, and
    /// its attributes. For audits of what is mapped how.
    pub fn for_each_leaf(&self, mem: &mut impl Memory, f: &mut dyn FnMut(u64, PageSize, Attrs)) {
        Self::leaves_below(mem, self.root, Level::ROOT, 0, f);
    }

    fn leaves_below(
        mem: &mut impl Memory,
        table: PhysAddr,
        level: Level,
        base: u64,
        f: &mut dyn FnMut(u64, PageSize, Attrs),
    ) {
        // An entry at a time, as in `free_below`.
        for i in 0..ENTRIES {
            let e = mem.frame(table)[i];
            if !F::is_valid(e) {
                continue;
            }
            let va = base + level.span() * i as u64;
            if level.0 > 1 && F::is_table(e, level) {
                Self::leaves_below(mem, F::address(e, level), Level(level.0 - 1), va, f);
            } else if let Some(size) = PageSize::at_level(level) {
                f(va, size, F::attrs(e, level));
            }
        }
    }

    /// Counts the frames the hierarchy uses, root included.
    pub fn frames_used(&self, mem: &mut impl Memory) -> usize {
        Self::count(mem, self.root, Level::ROOT)
    }

    fn count(mem: &mut impl Memory, table: PhysAddr, level: Level) -> usize {
        let mut n = 1;
        if level.0 > 1 {
            // An entry at a time, as in `free_below`.
            for i in 0..mem.frame(table).len() {
                let e = mem.frame(table)[i];
                if F::is_valid(e) && F::is_table(e, level) {
                    n += Self::count(mem, F::address(e, level), Level(level.0 - 1));
                }
            }
        }
        n
    }
}

/// Sign-extension check shared by both 48-bit formats.
const fn is_canonical_48(va: VirtAddr) -> bool {
    let top = va.get() >> 47;
    top == 0 || top == 0x1_ffff
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::boxed::Box;
    use std::vec::Vec;

    use super::*;

    /// Frames in a vector; "physical" addresses are `(index + 1) * 4096` so
    /// that zero is never a valid frame.
    #[derive(Default)]
    pub(crate) struct VecMemory {
        frames: Vec<Box<Frame>>,
        pub(crate) limit: Option<usize>,
        freed: usize,
        broken: Vec<u64>,
    }

    impl Memory for VecMemory {
        fn alloc_frame(&mut self) -> Option<PhysAddr> {
            if self.limit.is_some_and(|l| self.frames.len() >= l) {
                return None;
            }
            self.frames.push(Box::new([0; ENTRIES]));
            Some(PhysAddr::new(self.frames.len() as u64 * 4096))
        }

        fn frame(&mut self, pa: PhysAddr) -> &mut Frame {
            &mut self.frames[usize::try_from(pa.get() / 4096 - 1).unwrap()]
        }

        fn invalidate_broken(&mut self, va: VirtAddr) {
            self.broken.push(va.get());
        }

        fn free_frame(&mut self, pa: PhysAddr) {
            let frame = self.frame(pa);
            assert!(frame[0] != FREED, "table frame {pa:?} freed twice");
            frame.fill(0);
            frame[0] = FREED;
            self.freed += 1;
        }
    }

    /// Marks a freed frame (never a valid entry: bit 0 clear).
    const FREED: u64 = 0xdead_0000;

    fn user_tables<F: Format>() {
        let mut mem = VecMemory::default();
        let mut pt = PageTable::<F>::new(&mut mem, PageSize::Size4K).unwrap();
        let user = Attrs {
            write: true,
            exec: false,
            user: true,
            global: false,
            cache: Cache::WriteBack,
        };
        let va = VirtAddr::new(0x7fff_ffe0_0000);
        for i in 0..4 {
            assert_eq!(
                pt.set(
                    &mut mem,
                    va + i * 0x1000,
                    PhysAddr::new(0x10_0000 + i * 0x1000),
                    user
                ),
                Ok(None)
            );
        }
        // A page in another 2 MiB region and another root entry.
        pt.set(
            &mut mem,
            VirtAddr::new(0x1000),
            PhysAddr::new(0x50_0000),
            user,
        )
        .unwrap();
        // Replacing returns what was there.
        let old = pt
            .set(
                &mut mem,
                va,
                PhysAddr::new(0x40_0000),
                Attrs {
                    write: false,
                    ..user
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!((old.pa, old.attrs), (PhysAddr::new(0x10_0000), user));
        // Five pages mapped, three of them in the middle range.
        assert_eq!(pt.resident(&mut mem, VirtAddr::ZERO, 1 << 47), 5);
        assert_eq!(pt.resident(&mut mem, va + 0x1000, 0x3000), 3);
        assert_eq!(pt.resident(&mut mem, VirtAddr::new(0x2000), 0x1000), 0);
        let t = pt.translate(&mut mem, va).unwrap();
        assert_eq!(
            (t.pa, t.attrs.write, t.attrs.user),
            (PhysAddr::new(0x40_0000), false, true)
        );

        // Ageing reads and clears the referenced bit, and leaves the rest.
        let mut seen = Vec::new();
        pt.age(&mut mem, va, 0x10_0000, |v, pa, r| {
            seen.push((v.get(), pa.get(), r))
        });
        assert_eq!(seen.len(), 4);
        assert!(
            seen.iter().all(|&(_, _, r)| r),
            "a new mapping is referenced"
        );
        let mut again = Vec::new();
        pt.age(&mut mem, va, 0x10_0000, |_, _, r| again.push(r));
        assert_eq!(again, [false; 4]);
        let t = pt.translate(&mut mem, va).unwrap();
        assert_eq!((t.pa, t.attrs.user), (PhysAddr::new(0x40_0000), true));
        // The hardware sets it again on an access.
        let e = pt.translate(&mut mem, va + 0x1000).unwrap();
        assert!(e.attrs.user);

        // Protect reports only what changed.
        let mut changed = Vec::new();
        pt.protect(
            &mut mem,
            va,
            0x10_0000,
            |a| Attrs { write: false, ..a },
            |v| changed.push(v.get()),
            |_, _| panic!("nothing to remove"),
        );
        assert_eq!(
            changed,
            [0x7fff_ffe0_1000, 0x7fff_ffe0_2000, 0x7fff_ffe0_3000]
        );
        assert!(!pt.translate(&mut mem, va + 0x3000).unwrap().attrs.write);

        // Clear skips holes and missing tables.
        let mut cleared = Vec::new();
        pt.clear(&mut mem, VirtAddr::ZERO, 0x8000_0000_0000, |v, pa| {
            cleared.push((v.get(), pa.get()));
        });
        assert_eq!(cleared.len(), 5);
        assert_eq!(cleared[0], (0x1000, 0x50_0000));
        assert_eq!(pt.translate(&mut mem, va + 0x1000), None);

        // Free the lower half's tables: two root entries, each with three
        // levels below.
        let used = pt.frames_used(&mut mem);
        pt.free_tables(&mut mem, VirtAddr::ZERO, 0x8000_0000_0000);
        assert_eq!(mem.freed, used - 1);
        assert_eq!(pt.frames_used(&mut mem), 1);
    }

    #[test]
    fn canonical_ranges() {
        use crate::aarch64::Aarch64;
        use crate::x86_64::X86_64;
        let top_user = VirtAddr::new(0x0000_ffff_ffff_f000);
        assert!(Aarch64::is_canonical(top_user));
        assert!(!X86_64::is_canonical(top_user));
        assert!(X86_64::is_canonical(VirtAddr::new(0x0000_7fff_ffff_f000)));
        assert!(Aarch64::is_canonical(VirtAddr::new(0xffff_0000_0000_0000)));
        assert!(!Aarch64::is_canonical(VirtAddr::new(0x0001_0000_0000_0000)));
        assert!(X86_64::is_canonical(VirtAddr::new(0xffff_8000_0000_0000)));
        assert!(!X86_64::is_canonical(VirtAddr::new(0xffff_0000_0000_0000)));
    }

    const LARGE: u64 = 2 << 20;

    /// Two 2 MiB user mappings side by side, and one small page after them.
    fn large_mappings<F: Format>() -> (VecMemory, PageTable<F>, VirtAddr) {
        let mut mem = VecMemory::default();
        let mut pt = PageTable::<F>::new(&mut mem, PageSize::Size2M).unwrap();
        let user = Attrs {
            write: true,
            exec: false,
            user: true,
            global: false,
            cache: Cache::WriteBack,
        };
        let va = VirtAddr::new(0x4000_0000);
        pt.map(&mut mem, va, PhysAddr::new(0x80_0000), 2 * LARGE, user)
            .unwrap();
        pt.map(
            &mut mem,
            va + 2 * LARGE,
            PhysAddr::new(0x1000),
            0x1000,
            user,
        )
        .unwrap();
        assert_eq!(pt.translate(&mut mem, va).unwrap().size, PageSize::Size2M);
        (mem, pt, va)
    }

    fn size_at<F: Format>(
        pt: &PageTable<F>,
        mem: &mut VecMemory,
        va: VirtAddr,
    ) -> Option<PageSize> {
        pt.translate(mem, va).map(|t| t.size)
    }

    fn clears_large<F: Format>() {
        // Covered whole: every page reported, nothing demoted.
        let (mut mem, mut pt, va) = large_mappings::<F>();
        let used = pt.frames_used(&mut mem);
        let mut gone = Vec::new();
        pt.clear(&mut mem, va, LARGE, |v, pa| gone.push((v.get(), pa.get())));
        assert_eq!(gone.len(), 512);
        assert_eq!(
            gone[511],
            (va.get() + LARGE - 0x1000, 0x80_0000 + LARGE - 0x1000)
        );
        assert_eq!(size_at(&pt, &mut mem, va), None);
        assert_eq!(size_at(&pt, &mut mem, va + LARGE), Some(PageSize::Size2M));
        assert_eq!(pt.frames_used(&mut mem), used);
        assert!(mem.broken.is_empty());

        // Covered in part, across the two: both demoted.
        let (mut mem, mut pt, va) = large_mappings::<F>();
        let mut gone = Vec::new();
        pt.clear(&mut mem, va + LARGE - 0x2000, 0x4000, |v, pa| {
            gone.push((v.get(), pa.get()));
        });
        assert_eq!(gone.len(), 4);
        assert_eq!(
            gone[0],
            (va.get() + LARGE - 0x2000, 0x80_0000 + LARGE - 0x2000)
        );
        let t = pt.translate(&mut mem, va + 0x5000).unwrap();
        assert_eq!((t.pa.get(), t.size), (0x80_5000, PageSize::Size4K));
        assert!(t.attrs.write && t.attrs.user);
        assert_eq!(pt.resident(&mut mem, va, 3 * LARGE), 2 * 512 - 4 + 1);
        assert_eq!(mem.broken.len(), if F::BREAK_BEFORE_MAKE { 2 } else { 0 });

        // No frame to demote with: the whole mapping goes, all reported.
        let (mut mem, mut pt, va) = large_mappings::<F>();
        mem.limit = Some(mem.frames.len());
        let mut gone = Vec::new();
        pt.clear(&mut mem, va + 0x3000, 0x1000, |v, _| gone.push(v.get()));
        assert_eq!(gone.len(), 512);
        assert_eq!(size_at(&pt, &mut mem, va), None);
        assert_eq!(size_at(&pt, &mut mem, va + LARGE), Some(PageSize::Size2M));
    }

    fn protects_large<F: Format>() {
        let ro = |a| Attrs { write: false, ..a };
        // Covered whole: one change, still large.
        let (mut mem, mut pt, va) = large_mappings::<F>();
        let mut changed = Vec::new();
        pt.protect(
            &mut mem,
            va,
            2 * LARGE,
            ro,
            |v| changed.push(v.get()),
            |_, _| panic!("nothing to remove"),
        );
        assert_eq!(changed, [va.get(), va.get() + LARGE]);
        let t = pt.translate(&mut mem, va + 0x1234).unwrap();
        assert_eq!(
            (t.size, t.attrs.write, t.pa.get()),
            (PageSize::Size2M, false, 0x80_1234)
        );

        // Covered in part with nothing to change: left large.
        pt.protect(
            &mut mem,
            va + 0x1000,
            0x1000,
            ro,
            |_| panic!("no change"),
            |_, _| panic!("nothing to remove"),
        );
        assert_eq!(size_at(&pt, &mut mem, va), Some(PageSize::Size2M));

        // Covered in part: demoted, only the range changed.
        let (mut mem, mut pt, va) = large_mappings::<F>();
        let mut changed = Vec::new();
        pt.protect(
            &mut mem,
            va + 0x1000,
            0x2000,
            ro,
            |v| changed.push(v.get()),
            |_, _| panic!("nothing to remove"),
        );
        assert_eq!(changed, [va.get() + 0x1000, va.get() + 0x2000]);
        for (page, write) in [(0, true), (1, false), (2, false), (3, true)] {
            let t = pt.translate(&mut mem, va + page * 0x1000).unwrap();
            assert_eq!((t.size, t.attrs.write), (PageSize::Size4K, write));
        }

        // No frame: removed whole.
        let (mut mem, mut pt, va) = large_mappings::<F>();
        mem.limit = Some(mem.frames.len());
        let (mut changed, mut gone) = (0, 0);
        pt.protect(
            &mut mem,
            va + 0x1000,
            0x1000,
            ro,
            |_| changed += 1,
            |_, _| gone += 1,
        );
        assert_eq!((changed, gone), (512, 512));
        assert_eq!(size_at(&pt, &mut mem, va), None);
    }

    fn ages_and_sets_large<F: Format>() {
        let (mut mem, mut pt, va) = large_mappings::<F>();
        let picked = ((va.get() >> 21) ^ (pt.root().get() >> 12)) % 512;
        let other = va + ((picked + 1) % 512) * 0x1000;
        // Asked about another page: read, and the shared bit stays.
        for _ in 0..2 {
            let mut seen = Vec::new();
            pt.age(&mut mem, other, 0x1000, |v, pa, r| {
                seen.push((v, pa.get(), r))
            });
            assert_eq!(seen, [(other, 0x80_0000 + (other.get() - va.get()), true)]);
        }
        // About the one picked: cleared, for all of them; still large.
        for want in [true, false] {
            let mut seen = Vec::new();
            pt.age(&mut mem, va + picked * 0x1000, 0x1000, |_, _, r| {
                seen.push(r)
            });
            assert_eq!(seen, [want]);
        }
        let mut seen = Vec::new();
        pt.age(&mut mem, other, 0x1000, |_, _, r| seen.push(r));
        assert_eq!(seen, [false]);
        assert_eq!(size_at(&pt, &mut mem, va), Some(PageSize::Size2M));

        // Setting one page demotes; the others map as before, still
        // unreferenced.
        let user = pt.translate(&mut mem, va).unwrap().attrs;
        let old = pt
            .set(&mut mem, va + 0x7000, PhysAddr::new(0x55_5000), user)
            .unwrap()
            .unwrap();
        assert_eq!((old.pa.get(), old.size), (0x80_7000, PageSize::Size4K));
        assert_eq!(
            pt.translate(&mut mem, va + 0x8000).unwrap().pa.get(),
            0x80_8000
        );
        let mut seen = Vec::new();
        pt.age(&mut mem, va + 0x8000, 0x1000, |_, _, r| seen.push(r));
        assert_eq!(seen, [false]);

        // With no frame, `set` fails and leaves the mapping.
        let (mut mem, mut pt, va) = large_mappings::<F>();
        mem.limit = Some(mem.frames.len());
        assert_eq!(
            pt.set(&mut mem, va, PhysAddr::new(0x1000), user),
            Err(MapError::OutOfMemory)
        );
        assert_eq!(size_at(&pt, &mut mem, va), Some(PageSize::Size2M));
    }

    /// The kernel's 2 MiB leaves are not changed in part, or at all.
    fn kernel_large_stays<F: Format>() {
        let mut mem = VecMemory::default();
        let mut pt = PageTable::<F>::new(&mut mem, PageSize::Size2M).unwrap();
        let va = VirtAddr::new(0xffff_8000_0020_0000);
        pt.map(
            &mut mem,
            va,
            PhysAddr::new(0x80_0000),
            LARGE,
            Attrs::KERNEL_RW,
        )
        .unwrap();
        assert_eq!(
            pt.set(
                &mut mem,
                va + 0x1000,
                PhysAddr::new(0x1000),
                Attrs::KERNEL_RW
            ),
            Err(MapError::AlreadyMapped(va + 0x1000))
        );
        pt.clear(&mut mem, va, 0x1000, |_, _| panic!("left alone"));
        pt.protect(
            &mut mem,
            va,
            LARGE,
            |a| Attrs { write: false, ..a },
            |_| panic!("left alone"),
            |_, _| panic!("left alone"),
        );
        let t = pt.translate(&mut mem, va).unwrap();
        assert_eq!((t.size, t.attrs), (PageSize::Size2M, Attrs::KERNEL_RW));
        assert!(mem.broken.is_empty());
    }

    /// 512 user pages from `va`, frames from `pa`, in their own table.
    fn filled<F: Format>(pa: u64) -> (VecMemory, PageTable<F>, VirtAddr, Attrs) {
        let mut mem = VecMemory::default();
        let mut pt = PageTable::<F>::new(&mut mem, PageSize::Size4K).unwrap();
        let user = Attrs {
            write: true,
            exec: false,
            user: true,
            global: false,
            cache: Cache::WriteBack,
        };
        let va = VirtAddr::new(0x4000_0000);
        for n in 0..ENTRIES as u64 {
            pt.set(&mut mem, va + n * 4096, PhysAddr::new(pa + n * 4096), user)
                .unwrap();
        }
        (mem, pt, va, user)
    }

    fn promotes<F: Format>() {
        let (mut mem, mut pt, va, user) = filled::<F>(0x80_0000);
        let table = pt.promote(&mut mem, va + 0x5000).expect("alike");
        pt.set_aside(&mut mem, table);
        let t = pt.translate(&mut mem, va + 0x1234).unwrap();
        assert_eq!(
            (t.size, t.pa, t.attrs),
            (PageSize::Size2M, PhysAddr::new(0x80_1234), user)
        );
        let broken = if F::BREAK_BEFORE_MAKE { ENTRIES } else { 0 };
        assert_eq!(mem.broken.len(), broken);
        assert_eq!(
            pt.promote(&mut mem, va),
            Err(Declined::NotFilled),
            "already large"
        );
        // A page replaced takes it apart into the table set aside, with no
        // frame to be had.
        mem.limit = Some(mem.frames.len());
        let old = pt
            .set(&mut mem, va + 0x3000, PhysAddr::new(0x9000), user)
            .unwrap()
            .unwrap();
        assert_eq!(old.pa, PhysAddr::new(0x80_3000));
        let t = pt.translate(&mut mem, va + 0x4000).unwrap();
        assert_eq!((t.size, t.pa), (PageSize::Size4K, PhysAddr::new(0x80_4000)));
        assert_eq!(pt.aside, None);
        assert_eq!(
            pt.promote(&mut mem, va),
            Err(Declined::Unlike),
            "one page elsewhere"
        );

        // A mapping removed whole, or with its space, lets the table go.
        for whole in [true, false] {
            let (mut mem, mut pt, va, _) = filled::<F>(0x80_0000);
            let table = pt.promote(&mut mem, va).unwrap();
            pt.set_aside(&mut mem, table);
            if whole {
                let mut n = 0;
                pt.clear(&mut mem, va, LARGE, |_, _| n += 1);
                assert_eq!((n, mem.freed, pt.aside), (ENTRIES, 1, None));
            }
            pt.free_tables(&mut mem, va, LARGE);
            assert_eq!(pt.aside, None);
            assert_eq!(mem.freed, mem.frames.len() - 1, "all but the root");
        }
    }

    fn promotes_only_what_is_alike<F: Format>() {
        // Frames not aligned to 2 MiB.
        let (mut mem, mut pt, va, _) = filled::<F>(0x80_1000);
        assert_eq!(pt.promote(&mut mem, va), Err(Declined::Unlike));
        // One read-only, one missing, one elsewhere: the first, a middle
        // and the last.
        for at in [0, 7, ENTRIES as u64 - 1] {
            let (mut mem, mut pt, va, user) = filled::<F>(0x80_0000);
            let page = va + at * 4096;
            let pa = PhysAddr::new(0x80_0000 + at * 4096);
            let read_only = Attrs {
                write: false,
                ..user
            };
            pt.set(&mut mem, page, pa, read_only).unwrap();
            assert_eq!(pt.promote(&mut mem, va), Err(Declined::Unlike));
            pt.set(&mut mem, page, PhysAddr::new(0x1000), user).unwrap();
            assert_eq!(pt.promote(&mut mem, va), Err(Declined::Unlike));
            pt.clear(&mut mem, page, 4096, |_, _| {});
            assert_eq!(pt.promote(&mut mem, va), Err(Declined::NotFilled));
            pt.set(&mut mem, page, pa, user).unwrap();
            assert!(pt.promote(&mut mem, va).is_ok());
        }
        // Nothing there at all.
        let (mut mem, mut pt, va, _) = filled::<F>(0x80_0000);
        assert_eq!(pt.promote(&mut mem, va + LARGE), Err(Declined::NotFilled));
    }

    /// A table's large leaves, copied to another table, map the same.
    fn copies_large<F: Format>() {
        let (mut mem, mut pt, va, user) = filled::<F>(0x80_0000);
        let table = pt.promote(&mut mem, va).unwrap();
        pt.set_aside(&mut mem, table);
        let mut found = Vec::new();
        pt.large_leaves(&mut mem, va, 4 << 20, &mut |v, p, a| found.push((v, p, a)));
        assert_eq!(found, [(va, PhysAddr::new(0x80_0000), user)]);
        let mut other = PageTable::<F>::new(&mut mem, PageSize::Size4K).unwrap();
        let (v, p, a) = found[0];
        other.set_large(&mut mem, v, p, a).unwrap();
        let t = other.translate(&mut mem, va + 0x1234).unwrap();
        assert_eq!((t.size, t.pa), (PageSize::Size2M, PhysAddr::new(0x80_1234)));
        assert_eq!(
            other.set_large(&mut mem, v, p, a),
            Err(MapError::AlreadyMapped(va))
        );
        assert_eq!(
            other.set_large(&mut mem, va + 0x1000, p, a),
            Err(MapError::Misaligned)
        );
        let mut none = 0;
        PageTable::<F>::new(&mut mem, PageSize::Size4K)
            .unwrap()
            .large_leaves(&mut mem, va, 4 << 20, &mut |_, _, _| none += 1);
        assert_eq!(none, 0);
    }

    #[test]
    fn large_leaves_are_copied_both_formats() {
        copies_large::<crate::x86_64::X86_64>();
        copies_large::<crate::aarch64::Aarch64>();
    }

    #[test]
    fn promotion_both_formats() {
        promotes::<crate::x86_64::X86_64>();
        promotes::<crate::aarch64::Aarch64>();
        promotes_only_what_is_alike::<crate::x86_64::X86_64>();
        promotes_only_what_is_alike::<crate::aarch64::Aarch64>();
    }

    #[test]
    fn large_user_mappings_both_formats() {
        kernel_large_stays::<crate::x86_64::X86_64>();
        kernel_large_stays::<crate::aarch64::Aarch64>();
        clears_large::<crate::x86_64::X86_64>();
        clears_large::<crate::aarch64::Aarch64>();
        protects_large::<crate::x86_64::X86_64>();
        protects_large::<crate::aarch64::Aarch64>();
        ages_and_sets_large::<crate::x86_64::X86_64>();
        ages_and_sets_large::<crate::aarch64::Aarch64>();
    }

    #[test]
    fn user_tables_both_formats() {
        user_tables::<crate::x86_64::X86_64>();
        user_tables::<crate::aarch64::Aarch64>();
    }

    fn unmaps<F: Format>() {
        let mut mem = VecMemory::default();
        let mut pt = PageTable::<F>::new(&mut mem, PageSize::Size1G).unwrap();
        let va = VirtAddr::new(0xffff_c000_0000_0000);
        pt.map(
            &mut mem,
            va,
            PhysAddr::new(0x10_0000),
            0x3000,
            Attrs::KERNEL_RW,
        )
        .unwrap();
        let mut freed = Vec::new();
        pt.unmap(&mut mem, va + 0x1000, 0x2000, |pa| freed.push(pa.get()))
            .unwrap();
        assert_eq!(freed, [0x10_1000, 0x10_2000]);
        assert!(pt.translate(&mut mem, va).is_some());
        assert_eq!(pt.translate(&mut mem, va + 0x1000), None);
        assert_eq!(
            pt.unmap(&mut mem, va + 0x1000, 0x1000, |_| {}),
            Err(UnmapError::NotMapped(va + 0x1000))
        );
        // Remapping the freed range works.
        pt.map(
            &mut mem,
            va + 0x1000,
            PhysAddr::new(0x20_0000),
            0x1000,
            Attrs::KERNEL_RW,
        )
        .unwrap();
        let big = VirtAddr::new(0xffff_8000_0000_0000);
        pt.map(&mut mem, big, PhysAddr::ZERO, 2 << 20, Attrs::KERNEL_RW)
            .unwrap();
        assert_eq!(
            pt.unmap(&mut mem, big, 0x1000, |_| {}),
            Err(UnmapError::LargePage(big))
        );
    }

    #[test]
    fn populates_root_entries() {
        let mut mem = VecMemory::default();
        let mut pt = PageTable::<crate::x86_64::X86_64>::new(&mut mem, PageSize::Size4K).unwrap();
        let va = VirtAddr::new(0xffff_c000_0000_0000);
        pt.populate_root(&mut mem, va, 3 << 39).unwrap();
        assert_eq!(pt.frames_used(&mut mem), 4);
        // Idempotent, and mappings land in the populated tables.
        pt.populate_root(&mut mem, va, 3 << 39).unwrap();
        pt.map(
            &mut mem,
            va,
            PhysAddr::new(0x1000),
            0x1000,
            Attrs::KERNEL_RW,
        )
        .unwrap();
        assert_eq!(pt.frames_used(&mut mem), 6);
    }

    #[test]
    fn unmap_both_formats() {
        unmaps::<crate::x86_64::X86_64>();
        unmaps::<crate::aarch64::Aarch64>();
    }

    fn exercise<F: Format>() {
        let mut mem = VecMemory::default();
        let mut pt = PageTable::<F>::new(&mut mem, PageSize::Size1G).unwrap();

        // 4 KiB head, 2 MiB middle, 4 KiB tail.
        let va = VirtAddr::new(0xffff_ffff_801f_f000);
        let pa = PhysAddr::new(0x41ff_f000);
        let len = 0x1000 + (2 << 20) + 0x3000;
        pt.map(&mut mem, va, pa, len, Attrs::KERNEL_RX).unwrap();
        let t = pt.translate(&mut mem, va + 0x123).unwrap();
        assert_eq!(t.pa, pa + 0x123);
        assert_eq!(t.size, PageSize::Size4K);
        assert_eq!(t.attrs, Attrs::KERNEL_RX);
        let t = pt.translate(&mut mem, va + 0x1000 + 0x1_2345).unwrap();
        assert_eq!(t.size, PageSize::Size2M);
        assert_eq!(t.pa, pa + 0x1000 + 0x1_2345);
        assert_eq!(
            pt.translate(&mut mem, va + len - 1).unwrap().pa,
            pa + len - 1
        );
        assert_eq!(pt.translate(&mut mem, va + len), None);

        // 1 GiB leaves for an aligned DMAP-style range.
        let dmap = VirtAddr::new(0xffff_8000_0000_0000);
        pt.map(&mut mem, dmap, PhysAddr::ZERO, 4 << 30, Attrs::KERNEL_RW)
            .unwrap();
        let t = pt.translate(&mut mem, dmap + (3 << 30) + 5).unwrap();
        assert_eq!(t.size, PageSize::Size1G);
        assert_eq!(t.pa, PhysAddr::new((3 << 30) + 5));
        assert_eq!(t.attrs, Attrs::KERNEL_RW);

        // Every memory type and permission round-trips.
        for (i, attrs) in [
            Attrs::KERNEL_RO,
            Attrs::DEVICE,
            Attrs::FRAMEBUFFER,
            Attrs::IDENTITY,
            Attrs {
                write: true,
                exec: false,
                user: true,
                global: false,
                cache: Cache::WriteBack,
            },
            Attrs {
                write: false,
                exec: true,
                user: true,
                global: false,
                cache: Cache::WriteBack,
            },
        ]
        .into_iter()
        .enumerate()
        {
            let v = VirtAddr::new(0x10_0000 + i as u64 * 0x1000);
            pt.map(&mut mem, v, PhysAddr::new(0x5000), 0x1000, attrs)
                .unwrap();
            assert_eq!(pt.translate(&mut mem, v).unwrap().attrs, attrs);
        }

        // Overlaps are refused, at a leaf and under a large leaf.
        assert_eq!(
            pt.map(&mut mem, va, pa, 0x1000, Attrs::KERNEL_RO),
            Err(MapError::AlreadyMapped(va))
        );
        assert!(matches!(
            pt.map(&mut mem, dmap + 0x1000, pa, 0x1000, Attrs::KERNEL_RO),
            Err(MapError::AlreadyMapped(_))
        ));
        // Bad input.
        assert_eq!(
            pt.map(&mut mem, va + 1, pa, 0x1000, Attrs::KERNEL_RO),
            Err(MapError::Misaligned)
        );
        // Outside both formats' halves.
        let hole = VirtAddr::new(0x0001_0000_0000_0000);
        assert_eq!(
            pt.map(&mut mem, hole, pa, 0x1000, Attrs::KERNEL_RO),
            Err(MapError::BadAddress(hole))
        );
        let below = VirtAddr::new(0x0000_7fff_ffff_f000);
        assert_eq!(
            pt.map(&mut mem, below, pa, 0x2000, Attrs::KERNEL_RO),
            Err(MapError::BadAddress(below))
        );
    }

    #[test]
    fn x86_64_tables() {
        exercise::<x86_64::X86_64>();
    }

    #[test]
    fn aarch64_tables() {
        exercise::<aarch64::Aarch64>();
    }

    #[test]
    fn max_leaf_is_respected() {
        let mut mem = VecMemory::default();
        let mut pt = PageTable::<x86_64::X86_64>::new(&mut mem, PageSize::Size2M).unwrap();
        pt.map(
            &mut mem,
            VirtAddr::new(1 << 30),
            PhysAddr::new(1 << 30),
            1 << 30,
            Attrs::KERNEL_RW,
        )
        .unwrap();
        let t = pt.translate(&mut mem, VirtAddr::new(1 << 30)).unwrap();
        assert_eq!(t.size, PageSize::Size2M);
        // Root, one PDPT, one PD.
        assert_eq!(pt.frames_used(&mut mem), 3);
    }

    #[test]
    fn out_of_memory_is_reported() {
        let mut mem = VecMemory {
            limit: Some(2),
            ..VecMemory::default()
        };
        let mut pt = PageTable::<aarch64::Aarch64>::new(&mut mem, PageSize::Size1G).unwrap();
        assert_eq!(
            pt.map(
                &mut mem,
                VirtAddr::new(0x1000),
                PhysAddr::new(0x1000),
                0x1000,
                Attrs::KERNEL_RW
            ),
            Err(MapError::OutOfMemory)
        );
    }

    #[test]
    fn indices() {
        let va = VirtAddr::new(0xffff_ffff_8020_3000);
        assert_eq!(Level(4).index(va), 511);
        assert_eq!(Level(3).index(va), 510);
        assert_eq!(Level(2).index(va), 1);
        assert_eq!(Level(1).index(va), 3);
    }
}
