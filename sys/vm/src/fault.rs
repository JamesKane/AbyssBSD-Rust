// SPDX-License-Identifier: BSD-2-Clause
//! Page-fault resolution (`vm_fault`): what to map at a faulting address,
//! or why nothing may be.
//!
//! [`resolve`] walks from the map entry down the object chain and returns
//! the page and the rights to map it with. Copy-on-write happens here: a
//! write to a shared entry first gives it a shadow, and a write to a page
//! the chain supplies from below copies it up into that shadow. A read of
//! such a page maps it without write rights, so the later write faults
//! again and copies.
//!
//! The caller holds the map's lock across the call and the page-table
//! update that follows, so a concurrent `munmap` cannot slip in between.
//! A page a pager has not read yet is not read under that lock (reading
//! may sleep on the file system): [`resolve`] returns [`Outcome::Fill`],
//! and the caller fills the page with the lock released and resolves
//! again.
//!
//! A shared mapping of an object whose pages go back to a pager maps a
//! clean page without write rights, so the first write faults, marks it
//! dirty, and maps it writable (dirty tracking without the hardware's
//! dirty bits).
//!
//! An access to the gap below a stack that grows down first grows it
//! ([`VmMap::grow_stack`]), as `vm_map_lookup` does.
//!
//! Behavior reference: sys/vm/vm_fault.c, `vm_map_lookup` in
//! sys/vm/vm_map.c.

use alloc::sync::Arc;

use crate::map::{Prot, Role, VmMap};
use crate::object::{Evicted, Found, Held, LookupError, MemAttr, Object, PageIndex};
use crate::{PAGE_SIZE, Pfn, VirtAddr};

/// The kind of access that faulted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Execute,
    /// A debugger's write (`VM_PROT_COPY | VM_PROT_READ`): readable is
    /// enough, and a private mapping gets its own copy of the page first
    /// even if it may not be written, as a write would.
    Copy,
}

impl Access {
    const fn needs(self) -> Prot {
        match self {
            Self::Read | Self::Copy => Prot::READ,
            Self::Write => Prot::WRITE,
            Self::Execute => Prot::EXEC,
        }
    }
}

/// Why a fault cannot be resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultError {
    /// Nothing is mapped there (`SIGSEGV`, `SEGV_MAPERR`).
    NotMapped,
    /// The mapping does not allow the access (`SIGSEGV`, `SEGV_ACCERR`).
    Protection,
    /// No memory for the page; the caller may wait and retry.
    OutOfMemory,
    /// Past the end of the object a file mapping reaches (`SIGBUS`).
    PastEnd,
}

/// What to map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// The faulting page.
    pub page: VirtAddr,
    /// The physical page to map there.
    pub pfn: Pfn,
    /// The rights to map it with: the entry's, without write if the page
    /// still belongs to an object below the entry's own.
    pub prot: Prot,
    /// How to map it: a device's memory as the device says.
    pub attr: MemAttr,
}

/// What a fault needs.
#[derive(Debug)]
pub enum Outcome {
    /// Map this.
    Map(Resolved),
    /// Read page `PageIndex` of this pager object first (no map lock
    /// held), then resolve again.
    Fill(Arc<Object>, PageIndex),
    /// The write copied the page into an object that other mappings share
    /// (a shadow two processes share after `minherit(INHERIT_SHARE)` and
    /// a fork): they may still map the older page from the object below,
    /// and would go on reading it. Remove every mapping of that page (the
    /// `pfn` here) reached through the object (no map lock held), then
    /// resolve again. FreeBSD's `vm_fault_cow`: `pmap_remove_all` of the
    /// copied page unless the first object has one mapping. The page is
    /// still in its object below: it is not to be freed.
    Shared(Evicted),
}

/// Resolves a fault at `va` for `access`.
pub fn resolve(map: &mut VmMap, va: VirtAddr, access: Access) -> Result<Outcome, FaultError> {
    let pages = map.pages;
    let page = va.align_down(PAGE_SIZE);
    // An access to a stack's gap grows the stack down to it, if it may.
    if map
        .entry(page)
        .is_some_and(|e| matches!(e.role, Role::StackGap { .. }))
    {
        map.grow_stack(page).map_err(|_| FaultError::Protection)?;
    }
    let entry = map.entry_mut(page).ok_or(FaultError::NotMapped)?;
    if !entry.prot.contains(access.needs()) {
        return Err(FaultError::Protection);
    }
    // A debugger writes only where a write could ever go, or into a
    // copy-on-write mapping (`vm_map_lookup`'s `VM_PROT_COPY` test).
    if access == Access::Copy && !entry.max_prot().contains(Prot::WRITE) && !entry.needs_copy {
        return Err(FaultError::Protection);
    }
    let write = matches!(access, Access::Write | Access::Copy);
    let object = entry
        .object
        .get_or_insert_with(|| Held::new(Object::process_anonymous(pages)));
    if write && entry.needs_copy {
        // The entry's own copy: a shadow over the shared object, from
        // this entry's offset on.
        *object = Held::new(Object::shadow(Arc::clone(object), entry.offset));
        entry.offset = 0;
        entry.needs_copy = false;
    }
    let entry = &*entry;
    // Made above.
    let Some(object) = &entry.object else {
        return Err(FaultError::NotMapped);
    };
    let index = entry.index_of(page);
    // Past the end of a sized object it maps (a write to a private
    // mapping has its own shadow by now, which has no end).
    if index >= object.limit() {
        return Err(FaultError::PastEnd);
    }
    let read_only = entry.prot.without(Prot::WRITE);
    // If our object is ours alone, the lookup folds away what only it
    // still reaches.
    let found = object
        .lookup(index, !entry.needs_copy, false)
        .map_err(|e| match e {
            LookupError::OutOfMemory => FaultError::OutOfMemory,
            LookupError::PastEnd | LookupError::Io => FaultError::PastEnd,
        })?;
    let (pfn, prot) = match found {
        Found::Fill(o, i) => return Ok(Outcome::Fill(o, i)),
        Found::Top(pfn) if entry.needs_copy => (pfn, read_only),
        // A shared mapping of a written-back object: writable once dirty.
        Found::Top(pfn) if object.tracks_dirty() => {
            if write {
                // Its pages are held dirty until the counted mappings go:
                // an uncounted one would be let go while it still wrote.
                debug_assert!(
                    entry.counts_writes(),
                    "a writable shared mapping of a file that is not counted"
                );
                object.mark_mapped_writable(index);
                (pfn, entry.prot)
            } else {
                (pfn, read_only)
            }
        }
        // Read back from swap and still unwritten: the first write faults.
        Found::Top(pfn) if object.keeps_copy(index, write) => (pfn, read_only),
        Found::Top(pfn) => (pfn, entry.prot),
        Found::Backing(pfn) if write => {
            let copy = object
                .insert_new(index, Some(pfn))
                .ok_or(FaultError::OutOfMemory)?;
            if object.has_other_mappers() {
                return Ok(Outcome::Shared(Evicted {
                    object: Arc::clone(object),
                    index,
                    pfn,
                }));
            }
            (copy, entry.prot)
        }
        Found::Backing(pfn) => (pfn, read_only),
        Found::Absent => {
            let pfn = object
                .insert_new(index, None)
                .ok_or(FaultError::OutOfMemory)?;
            // A zero page in a still-shared object is shared too.
            (
                pfn,
                if entry.needs_copy {
                    read_only
                } else {
                    entry.prot
                },
            )
        }
    };
    let attr = object.memattr();
    Ok(Outcome::Map(Resolved {
        page,
        pfn,
        prot,
        attr,
    }))
}

/// The page at `index` of a mapping of `object` that some object of its
/// chain holds, for mapping ahead of a fault. None past the object's end,
/// where a fault would find none: a shared memory object cut short while
/// mapped keeps the pages that were cut off.
fn held_within(object: &Object, index: PageIndex) -> Option<Pfn> {
    if index >= object.limit() {
        return None;
    }
    object.resident_page(index)
}

/// Pages around a fault worth mapping with it (FreeBSD's
/// `vm_fault_prefault`): up to `around` pages each side of `va` within its
/// entry, in an outward spiral, that some object of the entry's chain
/// already holds. The first one missing ends the search. Each is to be
/// mapped read-only (the first write still faults, for copy-on-write and
/// dirtiness) and only where nothing is mapped yet.
#[must_use]
pub fn prefault(map: &VmMap, va: VirtAddr, around: u64) -> alloc::vec::Vec<Resolved> {
    let mut out = alloc::vec::Vec::new();
    let page = va.align_down(PAGE_SIZE);
    let Some(entry) = map.entry(page) else {
        return out;
    };
    let Some(object) = &entry.object else {
        return out;
    };
    let prot = entry.prot.without(Prot::WRITE);
    if prot == Prot::NONE {
        return out;
    }
    for i in 0..2 * around {
        let step = (i / 2 + 1) * PAGE_SIZE;
        let addr = if i % 2 == 0 {
            page.get().checked_sub(step)
        } else {
            page.get().checked_add(step)
        };
        let Some(addr) = addr.map(VirtAddr::new) else {
            continue;
        };
        if addr < entry.start() || addr >= entry.end() {
            continue;
        }
        match held_within(object, entry.index_of(addr)) {
            Some(pfn) => out.push(Resolved {
                page: addr,
                pfn,
                prot,
                attr: object.memattr(),
            }),
            None => break,
        }
    }
    out
}

/// What a new address space maps at `pages`, where its parent has pages
/// mapped (FreeBSD's `pmap_copy`, from `fork`): the page its own entry
/// there holds now, to be mapped read-only as [`prefault`]'s are. The
/// parent's tables only say where to look. Nothing for an address with no
/// entry or object, an entry that allows no read or execution, a device's
/// memory, or a page not held.
#[must_use]
pub fn resident_at(map: &VmMap, pages: &[VirtAddr]) -> alloc::vec::Vec<Resolved> {
    pages
        .iter()
        .filter_map(|&page| {
            let entry = map.entry(page)?;
            let object = entry.object.as_ref()?;
            let prot = entry.prot.without(Prot::WRITE);
            if prot == Prot::NONE || object.is_device() {
                return None;
            }
            Some(Resolved {
                page,
                pfn: held_within(object, entry.index_of(page))?,
                prot,
                attr: object.memattr(),
            })
        })
        .collect()
}

/// The pages `object` itself holds that fall in `window` of its mapping at
/// `start`, from its page `offset` on: at most `limit`, in address order,
/// each to be mapped read-only as [`prefault`]'s are (FreeBSD's
/// `vm_map_pmap_enter`, which looks at the mapped object and no other).
/// Nothing where the entry allows no read or execution, or for a device's
/// memory.
#[must_use]
pub fn resident_in(
    map: &VmMap,
    object: &Object,
    offset: PageIndex,
    start: VirtAddr,
    window: core::ops::Range<VirtAddr>,
    limit: usize,
) -> alloc::vec::Vec<Resolved> {
    let Some(entry) = map.entry(window.start) else {
        return alloc::vec::Vec::new();
    };
    let prot = entry.prot.without(Prot::WRITE);
    if prot == Prot::NONE || object.is_device() {
        return alloc::vec::Vec::new();
    }
    let attr = object.memattr();
    let index = |va: VirtAddr| offset + (va.get() - start.get()) / PAGE_SIZE;
    let end = window.end.min(entry.end());
    object
        .held_in(index(window.start)..index(end).min(object.limit()), limit)
        .into_iter()
        .map(|(i, pfn)| Resolved {
            page: VirtAddr::new(start.get() + (i - offset) * PAGE_SIZE),
            pfn,
            prot,
            attr,
        })
        .collect()
}

/// The pages of `start..end` (page-aligned, within one entry) that some
/// object of the entry's chain already holds, at most `limit` of them in
/// address order, each to be mapped read-only as [`prefault`]'s are
/// (FreeBSD's `vm_map_pmap_enter`, for `MAP_PREFAULT` and
/// `MAP_PREFAULT_PARTIAL`). Nothing for a device's mapping: its pages are
/// the device's, mapped as faults ask.
#[must_use]
pub fn resident_run(
    map: &VmMap,
    start: VirtAddr,
    end: VirtAddr,
    limit: usize,
) -> alloc::vec::Vec<Resolved> {
    let mut out = alloc::vec::Vec::new();
    let Some(entry) = map.entry(start) else {
        return out;
    };
    let Some(object) = &entry.object else {
        return out;
    };
    let prot = entry.prot.without(Prot::WRITE);
    if prot == Prot::NONE || object.is_device() {
        return out;
    }
    let end = end.min(entry.end());
    let mut addr = start.align_down(PAGE_SIZE);
    while addr < end && out.len() < limit {
        if let Some(pfn) = held_within(object, entry.index_of(addr)) {
            out.push(Resolved {
                page: addr,
                pfn,
                prot,
                attr: object.memattr(),
            });
        }
        addr = VirtAddr::new(addr.get() + PAGE_SIZE);
    }
    out
}
