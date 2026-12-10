// SPDX-License-Identifier: BSD-2-Clause
//! Memory: `mmap` (anonymous memory, guards, stacks that grow down,
//! files, and `/dev/zero`),
//! `munmap`, `mprotect`, `minherit`, and `madvise`.
//!
//! A file is mapped privately: its pages are shared until written, then
//! copied. That is also what `MAP_SHARED` gives, since no file can be
//! open for writing yet, so no shared mapping can be writable.
//!
//! Behavior reference: sys/vm/vm_mmap.c.

use alloc::sync::Arc;

use abi::errno::Errno;
use abi::mman::*;
use addr::VirtAddr;
use sched::Sleepable;
use vm::PAGE_SIZE;
use vm::map::{Inherit, MapError, Prot};

use super::{SysResult, int};
use crate::mm::space::{AddressSpace, Anon, AnonKind, Prefault, SpaceError, USER_END, USER_START};
use crate::proc::Process;

fn map_error(e: SpaceError) -> Errno {
    match e {
        SpaceError::OutOfMemory | SpaceError::Map(MapError::NoSpace) => Errno::ENOMEM,
        SpaceError::Map(MapError::NotMapped) => Errno::ENOMEM,
        SpaceError::Map(MapError::Protection) => Errno::EACCES,
        SpaceError::Map(_) => Errno::EINVAL,
        SpaceError::Io => Errno::EIO,
    }
}

/// `msync(addr, len, flags)`: the dirty pages of the files mapped there go
/// back (FreeBSD's `kern_msync`). `MS_INVALIDATE` drops nothing: pages are
/// kept coherent with the file anyway.
pub(super) fn msync(s: &Sleepable, addr: u64, len: u64, flags: u64) -> SysResult {
    let flags = u32::try_from(flags).map_err(|_| Errno::EINVAL)?;
    if flags & (MS_ASYNC | MS_INVALIDATE) == MS_ASYNC | MS_INVALIDATE {
        return Err(Errno::EINVAL);
    }
    let start = addr & !(PAGE_SIZE - 1);
    let end = addr
        .checked_add(len)
        .and_then(|e| e.checked_next_multiple_of(PAGE_SIZE))
        .ok_or(Errno::EINVAL)?;
    if start == end {
        return Ok(0);
    }
    let (start, end) = pages(start, end - start).map_err(|_| Errno::ENOMEM)?;
    in_space(|space| space.msync(s, start..end))?;
    Ok(0)
}

/// `PROT_*` bits as rights, and the `PROT_MAX` if there is one, which
/// must allow them; anything else is invalid.
fn prots(bits: u64) -> Result<(Prot, Option<Prot>), Errno> {
    let bits = u32::try_from(bits).map_err(|_| Errno::EINVAL)?;
    let prot = Prot::from_bits(bits & 0xffff).ok_or(Errno::EINVAL)?;
    let max = Prot::from_bits(bits >> PROT_MAX_SHIFT).ok_or(Errno::EINVAL)?;
    if max == Prot::NONE {
        return Ok((prot, None));
    }
    if !max.contains(prot) {
        return Err(Errno::ENOTSUP);
    }
    Ok((prot, Some(max)))
}

/// `[addr, addr + len)` widened to pages, if it is a user range.
fn pages(addr: u64, len: u64) -> Result<(VirtAddr, VirtAddr), Errno> {
    let start = addr & !(PAGE_SIZE - 1);
    let end = addr
        .checked_add(len)
        .and_then(|e| e.checked_next_multiple_of(PAGE_SIZE))
        .ok_or(Errno::EINVAL)?;
    if start < USER_START || end > USER_END {
        return Err(Errno::EINVAL);
    }
    Ok((VirtAddr::new(start), VirtAddr::new(end)))
}

/// What a descriptor maps as.
enum Backing {
    /// Zero-filled memory (`/dev/zero`), as `MAP_ANON` gives.
    Zeros,
    /// A file's object, from a page on; counted among its write mappings
    /// if so marked (shared memory a write seal must wait out), and what
    /// the mapping keeps (a file in use). Last, what of its resident pages
    /// the new mapping gets at once.
    Object(
        Arc<vm::object::Object>,
        u64,
        bool,
        Option<vm::map::Keep>,
        Prefault,
    ),
}

/// What a descriptor maps as, for `mmap` at page-aligned `pos`, and the
/// most rights the mapping may have (FreeBSD's `vn_mmap`).
fn file_object(
    s: &Sleepable,
    fd: u64,
    pos: u64,
    len: u64,
    prot: Prot,
    flags: u32,
) -> Result<(Backing, Prot), Errno> {
    use crate::fs::file::FileKind;
    use abi::fcntl::{FREAD, FWRITE};
    // `kern_mmap`'s rights: `CAP_MMAP`, with `CAP_MMAP_R` to read,
    // `CAP_MMAP_W` to write a shared mapping, `CAP_MMAP_X` to execute.
    let mut need = crate::capsicum::rights::MMAP;
    if prot.contains(Prot::READ) {
        need = need.with(abi::capsicum::CAP_MMAP_R);
    }
    if flags & abi::mman::MAP_SHARED != 0 && prot.contains(Prot::WRITE) {
        need = need.with(abi::capsicum::CAP_MMAP_W);
    }
    if prot.contains(Prot::EXEC) {
        need = need.with(abi::capsicum::CAP_MMAP_X);
    }
    let f = super::io::current_file(s, fd, &need)?;
    // What a file's or shared memory's mapping gets of the pages already
    // there (`vm_mmap_object`). A device's and a dma-buf's get none: those
    // fault in.
    let resident = if flags & abi::mman::MAP_PREFAULT_READ != 0 {
        Prefault::All
    } else {
        Prefault::Partial
    };
    // `path_fileops` has no `fo_mmap`.
    if f.is_path() {
        return Err(Errno::ENODEV);
    }
    if let FileKind::Shm(m) = f.kind() {
        let (object, max, writecnt) = m.mmap(s, f.flags(), flags, prot)?;
        // Offsets are `off_t`s (`shm_mmap`).
        let size = len.next_multiple_of(PAGE_SIZE);
        if pos > i64::MAX.cast_unsigned() - size {
            return Err(Errno::EINVAL);
        }
        return Ok((
            Backing::Object(object, pos / PAGE_SIZE, writecnt, None, resident),
            max,
        ));
    }
    // A dma-buf maps as memory the buffer's pages, from its first page on;
    // like a device it is shared, never private.
    if let FileKind::DmaBuf(d) = f.kind() {
        let mut max = Prot::EXEC;
        if f.flags() & FREAD != 0 {
            max = max.union(Prot::READ);
        } else if prot.contains(Prot::READ) {
            return Err(Errno::EACCES);
        }
        if f.flags() & FWRITE != 0 {
            max = max.union(Prot::WRITE);
        } else if prot.contains(Prot::WRITE) {
            return Err(Errno::EACCES);
        }
        if flags & abi::mman::MAP_PRIVATE != 0 {
            return Err(Errno::EINVAL);
        }
        let (object, first) = d.mapping(pos / PAGE_SIZE, len.div_ceil(PAGE_SIZE))?;
        return Ok((
            Backing::Object(object, first, false, None, Prefault::None),
            max,
        ));
    }
    let FileKind::Vnode(vf) = f.kind() else {
        return Err(Errno::ENODEV);
    };
    if let Some(d) = &vf.device {
        // `devfs_mmap_f`'s rights, then `vm_mmap_cdev`: devices have no
        // private mappings, but `/dev/zero` (`D_MMAP_ANON`), which maps
        // as anonymous memory once the descriptor's rights allow it.
        let mut max = Prot::EXEC;
        if f.flags() & FREAD != 0 {
            max = max.union(Prot::READ);
        } else if prot.contains(Prot::READ) {
            return Err(Errno::EACCES);
        }
        if flags & MAP_SHARED == 0 || f.flags() & FWRITE != 0 {
            max = max.union(Prot::WRITE);
        } else if prot.contains(Prot::WRITE) {
            return Err(Errno::EACCES);
        }
        if d.ops.maps_as_zeros() {
            // `vm_mmap_cdev`: `VM_PROT_ALL` from here on.
            return Ok((Backing::Zeros, Prot::ALL));
        }
        if flags & MAP_PRIVATE != 0 {
            return Err(Errno::EINVAL);
        }
        let page = pos / PAGE_SIZE;
        let object = d.ops.mmap(page, len.div_ceil(PAGE_SIZE))?;
        return Ok((
            Backing::Object(object, page, false, None, Prefault::None),
            max,
        ));
    }
    let v = vf.vnode.vnode();
    match v.kind() {
        vfs::Kind::Regular => {
            let mut max = Prot::EXEC;
            if f.flags() & FREAD != 0 {
                max = max.union(Prot::READ);
            } else if prot.contains(Prot::READ) {
                return Err(Errno::EACCES);
            }
            if flags & MAP_SHARED == 0 || f.flags() & FWRITE != 0 {
                max = max.union(Prot::WRITE);
            } else if prot.contains(Prot::WRITE) {
                return Err(Errno::EACCES);
            }
            // Offsets are `off_t`s: no negative ones, no wrapping past the
            // largest.
            let size = len.next_multiple_of(PAGE_SIZE);
            if pos > i64::MAX.cast_unsigned() - size {
                return Err(Errno::EINVAL);
            }
            let (object, keep) = crate::fs::mapped(s, v).ok_or(Errno::ENODEV)?;
            // A shared mapping that is or may become writable is counted
            // (`writemappings`): while any is, the pages it has written
            // stay dirty. One that could not become writable now never
            // can, so none is missed.
            let writecnt = flags & MAP_SHARED != 0 && max.contains(Prot::WRITE);
            Ok((
                Backing::Object(object, pos / PAGE_SIZE, writecnt, Some(keep), resident),
                max,
            ))
        }
        vfs::Kind::CharDevice => Err(Errno::ENODEV),
        _ => Err(Errno::EINVAL),
    }
}

/// Runs `f` on the current address space, borrowed.
fn in_space<R>(f: impl FnOnce(&AddressSpace) -> Result<R, SpaceError>) -> Result<R, Errno> {
    AddressSpace::with_current(f)
        .ok_or(Errno::EINVAL)?
        .map_err(map_error)
}

/// `mmap(addr, len, prot, flags, fd, pos)`.
pub(super) fn mmap(
    s: &Sleepable,
    addr: u64,
    len: u64,
    prot: u64,
    flags: u64,
    fd: u64,
    pos: u64,
) -> SysResult {
    // The two reserved flags are dropped, as FreeBSD does.
    let flags =
        u32::try_from(flags).map_err(|_| Errno::EINVAL)? & !(MAP_RESERVED0020 | MAP_RESERVED0040);
    let (prot, max_prot) = prots(prot)?;
    let max_prot = max_prot.unwrap_or_else(|| implied_max(prot));
    let known = MAP_SHARED
        | MAP_PRIVATE
        | MAP_FIXED
        | MAP_HASSEMAPHORE
        | MAP_STACK
        | MAP_NOSYNC
        | MAP_ANON
        | MAP_GUARD
        | MAP_EXCL
        | MAP_NOCORE
        | MAP_PREFAULT_READ
        | MAP_32BIT
        | MAP_ALIGNMENT_MASK;
    if flags & !known != 0 || len == 0 {
        return Err(Errno::EINVAL);
    }
    if flags & (MAP_SHARED | MAP_PRIVATE) == MAP_SHARED | MAP_PRIVATE {
        return Err(Errno::EINVAL);
    }
    let stack = flags & MAP_STACK != 0;
    if stack && (int(fd) != -1 || !prot.contains(Prot::RW)) {
        return Err(Errno::EINVAL);
    }
    let (flags, pos) = if stack {
        (flags | MAP_ANON, 0)
    } else {
        (flags, pos)
    };
    let guard = flags & MAP_GUARD != 0;
    if guard
        && (prot != Prot::NONE
            || flags & !(MAP_GUARD | MAP_FIXED | MAP_EXCL | MAP_32BIT | MAP_ALIGNMENT_MASK) != 0
            || int(fd) != -1)
    {
        return Err(Errno::EINVAL);
    }
    let mut max_prot = max_prot;
    // A file's mapping starts at a page; the result keeps `pos`'s offset
    // into it.
    let mut pageoff = 0;
    let object = if guard || flags & MAP_ANON != 0 {
        if int(fd) != -1 || pos != 0 {
            return Err(Errno::EINVAL);
        }
        Backing::Zeros
    } else {
        if flags & (MAP_SHARED | MAP_PRIVATE) == 0 {
            return Err(Errno::EINVAL);
        }
        pageoff = pos & (PAGE_SIZE - 1);
        let (object, file_max) = file_object(s, fd, pos - pageoff, len, prot, flags)?;
        max_prot = Prot::from_bits(max_prot.bits() & file_max.bits()).unwrap_or(Prot::NONE);
        if !max_prot.contains(prot) {
            return Err(Errno::EACCES);
        }
        object
    };
    let len = len.checked_add(pageoff).ok_or(Errno::ENOMEM)?;
    let addr = if flags & MAP_FIXED != 0 {
        addr.wrapping_sub(pageoff)
    } else {
        addr
    };
    let align = match (flags & MAP_ALIGNMENT_MASK) >> MAP_ALIGNMENT_SHIFT {
        0 => PAGE_SIZE,
        // A superpage: 2 MiB on both architectures.
        1 => 2 << 20,
        n if (12..64).contains(&n) => 1 << n,
        _ => return Err(Errno::EINVAL),
    };
    let fixed = flags & MAP_FIXED != 0;
    // A fixed address need only be a page's (FreeBSD's `kern_mmap`; the
    // alignment is for choosing one).
    if fixed && !addr.is_multiple_of(PAGE_SIZE) {
        return Err(Errno::EINVAL);
    }
    let (start, end) = pages(
        if addr == 0 && !fixed {
            USER_START
        } else {
            addr
        },
        len,
    )?;
    let len = end.get() - start.get();
    if let Some(r) = AddressSpace::with_current(|a| wx_check(a, prot)) {
        r?;
    }
    // The whole map is held to `RLIMIT_VMEM` (`vm_mmap_object`).
    let vmem = Process::with_current(|p| p.limit_cur(abi::resource::rlimit::VMEM))
        .unwrap_or(abi::resource::RLIM_INFINITY);
    if vmem != abi::resource::RLIM_INFINITY
        && AddressSpace::with_current(|a| a.size(s))
            .unwrap_or(0)
            .saturating_add(len)
            > vmem
    {
        return Err(Errno::ENOMEM);
    }
    // In the low 2 GiB: a fixed range must be there, and a hint that is
    // not is replaced by the bottom.
    let low = flags & MAP_32BIT != 0;
    if low && fixed && end.get() > MAP_32BIT_MAX_ADDR {
        return Err(Errno::EINVAL);
    }
    let a = Anon {
        prefault: match &object {
            Backing::Object(_, _, _, _, how) => *how,
            Backing::Zeros => Prefault::None,
        },
        fixed: fixed.then_some(start),
        exclusive: flags & MAP_EXCL != 0,
        // Like FreeBSD, an address without MAP_FIXED is only a hint.
        hint: if low && (addr == 0 || end.get() > MAP_32BIT_MAX_ADDR) {
            VirtAddr::new(USER_START)
        } else if fixed || addr == 0 {
            VirtAddr::new(Process::with_current(Process::mmap_base).ok_or(Errno::EINVAL)?)
        } else {
            start
        },
        below: low.then_some(VirtAddr::new(MAP_32BIT_MAX_ADDR)),
        len,
        align,
        prot,
        max_prot: if guard { Prot::NONE } else { max_prot },
        inherit: if flags & MAP_SHARED != 0 {
            Inherit::Share
        } else {
            Inherit::Copy
        },
        kind: if guard {
            AnonKind::Guard
        } else if stack {
            AnonKind::Stack {
                guard: Process::with_current(|p| {
                    crate::exec::stack_guard(
                        p.layout().fctl0,
                        p.flag2.load(core::sync::atomic::Ordering::Relaxed),
                    )
                })
                .ok_or(Errno::EINVAL)?,
            }
        } else {
            AnonKind::Memory
        },
    };
    if a.exclusive && !fixed {
        return Err(Errno::EINVAL);
    }
    // After `mlockall(MCL_FUTURE)`, new memory comes wired, within
    // `RLIMIT_MEMLOCK` (`vm_mmap_object`'s `MAP_WIREFUTURE`).
    let future = AddressSpace::with_current(|sp| {
        if !sp.wires() {
            return None;
        }
        let w = sp.wired();
        w.future.then_some(w.count)
    })
    .flatten();
    if let Some(have) = future {
        let limit = Process::with_current(|p| p.limit_cur(abi::resource::rlimit::MEMLOCK))
            .unwrap_or(abi::resource::RLIM_INFINITY);
        if have.saturating_mul(PAGE_SIZE).saturating_add(len) > limit {
            return Err(Errno::ENOMEM);
        }
    }
    let at = in_space(|space| match object {
        Backing::Object(object, page, writecnt, keep, _) => {
            space.map_object(s, &a, object, page, writecnt, keep)
        }
        Backing::Zeros => space.map_anon(s, &a),
    })?;
    if future.is_some() {
        let _ = AddressSpace::with_current(|sp| sp.wire(s, at..VirtAddr::new(at.get() + len)));
    }
    Ok(at.get() + pageoff)
}

/// `munmap(addr, len)`.
pub(super) fn munmap(s: &Sleepable, addr: u64, len: u64) -> SysResult {
    if !addr.is_multiple_of(PAGE_SIZE) || len == 0 {
        return Err(Errno::EINVAL);
    }
    let (start, end) = pages(addr, len)?;
    in_space(|space| space.unmap(s, start..end))?;
    Ok(0)
}

/// `mprotect(addr, len, prot)`.
pub(super) fn mprotect(s: &Sleepable, addr: u64, len: u64, prot: u64) -> SysResult {
    let (prot, max) = prots(prot)?;
    if len == 0 {
        return Ok(0);
    }
    let (start, end) = pages(addr, len)?;
    AddressSpace::with_current(|space| wx_check(space, prot)).ok_or(Errno::EINVAL)??;
    // Swap for memory made writable that is refused is `KERN_RESOURCE_SHORTAGE`, `ENOMEM`.
    let done = AddressSpace::with_current(|space| space.protect(s, start..end, prot, max))
        .ok_or(Errno::EINVAL)?;
    match done {
        Err(SpaceError::Map(MapError::NoReserve)) => return Err(Errno::ENOMEM),
        other => other.map_err(map_error)?,
    }
    Ok(0)
}

/// Under W^X (`PROC_WXMAP_CTL`), memory both writable and executable is
/// refused (`vm_map_insert`'s and `vm_map_protect`'s
/// `KERN_PROTECTION_FAILURE`, `EACCES`).
fn wx_check(space: &AddressSpace, prot: Prot) -> Result<(), Errno> {
    if space.wxorx() && prot.contains(Prot::WRITE) && prot.contains(Prot::EXEC) {
        return Err(Errno::EACCES);
    }
    Ok(())
}

/// `minherit(addr, len, inherit)`.
pub(super) fn minherit(s: &Sleepable, addr: u64, len: u64, inherit: u64) -> SysResult {
    let inherit = match u32::try_from(inherit).map_err(|_| Errno::EINVAL)? {
        INHERIT_SHARE => Inherit::Share,
        INHERIT_COPY => Inherit::Copy,
        INHERIT_NONE => Inherit::None,
        INHERIT_ZERO => Inherit::Zero,
        _ => return Err(Errno::EINVAL),
    };
    if len == 0 {
        return Ok(0);
    }
    let (start, end) = pages(addr, len)?;
    in_space(|space| space.set_inherit(s, start..end, inherit))?;
    Ok(0)
}

/// `madvise(addr, len, behav)`: advice is taken (and so far ignored).
pub(super) fn madvise(addr: u64, len: u64, behav: u64) -> SysResult {
    if behav > u64::from(MADV_PROTECT) {
        return Err(Errno::EINVAL);
    }
    if len > 0 {
        pages(addr, len)?;
    }
    Ok(0)
}

/// `mincore(addr, len, vec)` (`kern_mincore`, with FreeBSD's default
/// `vm.mincore_mapped`: this process's mappings, not other processes'
/// pages): a byte per page of `[addr, addr + len)`, which must be mapped
/// throughout (`ENOMEM`), `MINCORE_INCORE` where a page is mapped, with
/// the page size's index in `MINCORE_SUPER`, `MINCORE_REFERENCED` (and
/// `_OTHER`) as the entry's accessed bit says, and `MINCORE_MODIFIED`
/// (and `_OTHER`) where it is writable, which the hardware's dirty bit,
/// always set here, does not narrow (docs/compat-deviations.md).
pub(super) fn mincore(s: &Sleepable, addr: u64, len: u64, vec: u64) -> SysResult {
    let first = addr & !(PAGE_SIZE - 1);
    let end = addr
        .checked_add(len)
        .and_then(|e| e.checked_next_multiple_of(PAGE_SIZE))
        .ok_or(Errno::ENOMEM)?;
    if end > USER_END || end < first {
        return Err(Errno::ENOMEM);
    }
    let space = Process::current().ok_or(Errno::EINVAL)?.space();
    if first < USER_START
        || !space.mapped_throughout(s, VirtAddr::new(first), VirtAddr::new(end.max(first + 1)))
    {
        return Err(Errno::ENOMEM);
    }
    let mut chunk = [0u8; 512];
    let mut at = first;
    while at < end {
        let n = usize::try_from(((end - at) / PAGE_SIZE).min(chunk.len() as u64)).unwrap_or(0);
        for (i, b) in chunk[..n].iter_mut().enumerate() {
            let va = VirtAddr::new(at + i as u64 * PAGE_SIZE);
            *b = space.mapping(va).map_or(0, mincore_bits);
        }
        let out = vec + (at - first) / PAGE_SIZE;
        crate::uaccess::copy_out(out, &chunk[..n])?;
        at += n as u64 * PAGE_SIZE;
    }
    Ok(0)
}

/// What `mincore` says of a mapped page (`pmap_mincore`).
fn mincore_bits(t: pt::Translation) -> u8 {
    // The leaf's index among the page sizes: amd64's 2 MiB and 1 GiB are
    // 1 and 2, arm64's 2 and 3 (a contiguous 4 KiB run there is 1).
    let psind: u8 = match t.size {
        pt::PageSize::Size4K => 0,
        pt::PageSize::Size2M if cfg!(target_arch = "x86_64") => 1,
        pt::PageSize::Size2M => 2,
        pt::PageSize::Size1G if cfg!(target_arch = "x86_64") => 2,
        pt::PageSize::Size1G => 3,
    };
    // Leaves are made accessed and, on amd64, dirty: writable is modified.
    let mut v = MINCORE_INCORE
        | ((psind << MINCORE_PSIND_SHIFT) & MINCORE_SUPER)
        | MINCORE_REFERENCED
        | MINCORE_REFERENCED_OTHER;
    if t.attrs.write {
        v |= MINCORE_MODIFIED | MINCORE_MODIFIED_OTHER;
    }
    v
}

/// `break(nsize)` (`kern_break`, amd64 only: arm64's is `ENOSYS`): moves
/// the end of the program's data segment to `nsize`, rounded up to a
/// page, within `RLIMIT_DATA` (only to grow), `RLIMIT_VMEM`, and after
/// `mlockall(MCL_FUTURE)` `RLIMIT_MEMLOCK`; an address below the segment
/// moves nothing and returns where it ends (libc's first `sbrk`).
#[cfg(target_arch = "x86_64")]
pub(super) fn obreak(s: &Sleepable, nsize: u64) -> SysResult {
    use abi::resource::rlimit;
    let p = Process::current().ok_or(Errno::EINVAL)?;
    let limits = *p.limits.lock();
    let cur = |w: u32| limits[w as usize].rlim_cur;
    let new = nsize
        .checked_next_multiple_of(PAGE_SIZE)
        .ok_or(Errno::ENOMEM)?;
    let space = p.space();
    let (base, size) = space.data_segment();
    let old = base + size;
    if new < base {
        return Ok(old);
    }
    if new > USER_END || (new - base > cur(rlimit::DATA) && new > old) {
        return Err(Errno::ENOMEM);
    }
    let wired = space.wired();
    let lock_limit_hit = wired.future
        && wired
            .count
            .saturating_mul(PAGE_SIZE)
            .saturating_add(new.saturating_sub(old))
            > cur(rlimit::MEMLOCK);
    drop(wired);
    if lock_limit_hit {
        return Err(Errno::ENOMEM);
    }
    space
        .set_break(s, new, |old, total| {
            new <= old || total.saturating_add(new - old) <= cur(rlimit::VMEM)
        })
        .map_err(|_| Errno::ENOMEM)?;
    Ok(new)
}

/// The most a mapping without `PROT_MAX` may become (`kern_mmap_maxprot`):
/// everything, unless the process forced implied maxima on
/// (`PROC_PROTMAX_CTL`; `vm.imply_prot_max` is 0), when it is what was
/// asked for. A binary's or the process's opt-out wins.
fn implied_max(prot: Prot) -> Prot {
    use crate::proc::p2;
    let (f2, fctl0) = Process::with_current(|p| {
        (
            p.flag2.load(core::sync::atomic::Ordering::Relaxed),
            p.layout().fctl0,
        )
    })
    .unwrap_or((0, 0));
    if f2 & p2::PROTMAX_DISABLE != 0 || fctl0 & abi::exec::fctl::PROTMAX_DISABLE != 0 {
        return Prot::ALL;
    }
    if f2 & p2::PROTMAX_ENABLE != 0 && prot != Prot::NONE {
        return prot;
    }
    Prot::ALL
}

/// `mlock(addr, len)` (`kern_mlock`): with `PRIV_VM_MLOCK` (anyone, by
/// default), within `RLIMIT_MEMLOCK` (`ENOMEM`) and `vm.max_user_wired`
/// (`EAGAIN`), over memory mapped throughout (`ENOMEM`). Every page here
/// is resident, so wiring only counts.
pub(super) fn mlock(s: &Sleepable, addr: u64, len: u64) -> SysResult {
    let p = Process::current().ok_or(Errno::EINVAL)?;
    mlock_in(s, &p, addr, len)?;
    Ok(0)
}

/// `kern_mlock` for process `p`, from any thread (`aio_mlock`'s worker
/// too): its credential and limits, its address space.
pub(crate) fn mlock_in(s: &Sleepable, p: &Process, addr: u64, len: u64) -> Result<(), Errno> {
    p.priv_check(crate::cred::Priv::VmMlock)?;
    let last = addr.checked_add(len).ok_or(Errno::EINVAL)?;
    let start = addr & !(PAGE_SIZE - 1);
    let end = last
        .checked_next_multiple_of(PAGE_SIZE)
        .ok_or(Errno::EINVAL)?;
    let npages = (end - start) / PAGE_SIZE;
    if npages > max_user_wired() {
        return Err(Errno::ENOMEM);
    }
    let limit = p.limits.lock()[abi::resource::rlimit::MEMLOCK as usize].rlim_cur;
    let space = p.space();
    let have = space.wired().count;
    if npages.saturating_add(have).saturating_mul(PAGE_SIZE) > limit {
        return Err(Errno::ENOMEM);
    }
    if crate::mm::space::USER_WIRED
        .load(core::sync::atomic::Ordering::Relaxed)
        .saturating_add(npages)
        > max_user_wired()
    {
        return Err(Errno::EAGAIN);
    }
    space
        .wire(s, VirtAddr::new(start)..VirtAddr::new(end))
        .ok_or(Errno::ENOMEM)?;
    Ok(())
}

/// `munlock(addr, len)`: with `PRIV_VM_MUNLOCK`, over memory mapped
/// throughout (`ENOMEM`).
pub(super) fn munlock(s: &Sleepable, addr: u64, len: u64) -> SysResult {
    let p = Process::current().ok_or(Errno::EINVAL)?;
    p.priv_check(crate::cred::Priv::VmMunlock)?;
    let last = addr.checked_add(len).ok_or(Errno::EINVAL)?;
    let start = addr & !(PAGE_SIZE - 1);
    let end = last
        .checked_next_multiple_of(PAGE_SIZE)
        .ok_or(Errno::EINVAL)?;
    p.space()
        .unwire_mapped(s, VirtAddr::new(start)..VirtAddr::new(end))
        .ok_or(Errno::ENOMEM)?;
    Ok(0)
}

/// `mlockall(how)`: `MCL_CURRENT` wires what is mapped (all of it within
/// `RLIMIT_MEMLOCK`), `MCL_FUTURE` what will be.
pub(super) fn mlockall(s: &Sleepable, how: u64) -> SysResult {
    const MCL_CURRENT: u64 = 1;
    const MCL_FUTURE: u64 = 2;
    if how == 0 || how & !(MCL_CURRENT | MCL_FUTURE) != 0 {
        return Err(Errno::EINVAL);
    }
    let p = Process::current().ok_or(Errno::EINVAL)?;
    p.priv_check(crate::cred::Priv::VmMlock)?;
    let space = p.space();
    let limit = p.limits.lock()[abi::resource::rlimit::MEMLOCK as usize].rlim_cur;
    if how & MCL_CURRENT != 0 && space.size(s) > limit {
        return Err(Errno::ENOMEM);
    }
    if how & MCL_FUTURE != 0 {
        space.wire_future();
    }
    if how & MCL_CURRENT != 0 {
        let ranges = space.mapped_ranges(s);
        for r in ranges {
            let _ = space.wire(s, r);
        }
    }
    Ok(0)
}

/// `munlockall()`.
pub(super) fn munlockall() -> SysResult {
    let p = Process::current().ok_or(Errno::EINVAL)?;
    p.priv_check(crate::cred::Priv::VmMunlock)?;
    p.space().unwire_all();
    Ok(0)
}

/// `vm.max_user_wired`, in pages.
fn max_user_wired() -> u64 {
    crate::mm::space::MAX_USER_WIRED.load(core::sync::atomic::Ordering::Relaxed)
}
