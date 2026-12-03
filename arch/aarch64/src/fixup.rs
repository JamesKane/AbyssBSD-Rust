// SPDX-License-Identifier: BSD-2-Clause
//! Fault recovery: instructions allowed to fault, and where to resume.
//!
//! Assembly that may touch a bad address records `(fault_pc, fixup_pc)` in
//! the `abyss_extable` section. The exception handler resumes a same-EL data
//! abort at the fixup instead of treating it as fatal. This is the mechanism
//! `copyin`/`copyout` will use; for now it backs [`probe_read`].

use core::arch::global_asm;

global_asm!(
    r#"
    .section .text.abyss_probe, "ax"
    .global abyss_probe_read_u64
abyss_probe_read_u64:
    .global abyss_probe_read_fault
abyss_probe_read_fault:
1:  ldr x0, [x0]
    mov x1, #0
    ret
2:  mov x0, #0
    mov x1, #1
    ret

    // Calls the code at `x0`. If its first instruction cannot be
    // fetched, the exception handler finds the link register's address
    // below in the table and resumes at the fixup.
    .global abyss_probe_exec
abyss_probe_exec:
    stp x29, x30, [sp, #-16]!
    mov x29, sp
    blr x0
3:  mov x0, #0
    ldp x29, x30, [sp], #16
    ret
4:  mov x0, #1
    ldp x29, x30, [sp], #16
    ret

    .pushsection abyss_extable, "aw"
    .balign 8
    .quad 1b, 2b
    .quad 3b, 4b
    .popsection
    "#
);

#[repr(C)]
struct Probe {
    value: u64,
    faulted: u64,
}

unsafe extern "C" {
    fn abyss_probe_read_u64(addr: u64) -> Probe;
    fn abyss_probe_exec(addr: u64) -> u64;
    static abyss_probe_read_fault: u8;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Entry {
    fault: u64,
    fixup: u64,
}

unsafe extern "C" {
    static __start_abyss_extable: Entry;
    static __stop_abyss_extable: Entry;
}

/// The fixup for a fault at `pc`, if `pc` is allowed to fault.
pub(crate) fn lookup(pc: u64) -> Option<u64> {
    let start = &raw const __start_abyss_extable;
    let stop = &raw const __stop_abyss_extable;
    let len = (stop as usize - start as usize) / size_of::<Entry>();
    // SAFETY: the linker places every `Entry` the assembly emits between
    // the two symbols, and the loader relocated their addresses.
    let entries = unsafe { core::slice::from_raw_parts(start, len) };
    entries.iter().find(|e| e.fault == pc).map(|e| e.fixup)
}

/// Whether `pc` is [`probe_read`]'s load. A probe asks what is there now:
/// its fault is never resolved (a page brought in, or a copy made), only
/// reported, which is also what makes it fail on a user page the kernel
/// may not read (PAN).
pub(crate) fn is_probe(pc: u64) -> bool {
    pc == (&raw const abyss_probe_read_fault) as u64
}

/// For an abort fetching the instruction at the address the kernel
/// branched to: where [`probe_exec`] resumes, if the branch was its own
/// (the link register's address is in the table).
pub(crate) fn exec_fixup(link: u64) -> Option<u64> {
    lookup(link)
}

/// Calls the code at `addr` at EL1, returning [`Fault`] instead of
/// crashing if its first instruction may not be fetched (not mapped, or
/// not executable by the kernel: every user page is, with `PXN`).
///
/// # Safety
///
/// If the fetch succeeds the code runs: it must be a function of no
/// arguments that returns to its caller and keeps the kernel's
/// conventions.
pub unsafe fn probe_exec(addr: u64) -> Result<(), Fault> {
    // SAFETY: a fetch abort at `addr` resumes at the fixup, which restores
    // the frame the probe pushed; the caller vouches for the code itself.
    let faulted = unsafe { abyss_probe_exec(addr) };
    if faulted == 0 { Ok(()) } else { Err(Fault) }
}

/// A fault taken while probing memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault;

/// Reads the 8-byte value at `addr`, returning [`Fault`] instead of
/// crashing if the address is not mapped readable.
///
/// # Safety
/// `addr` must be ordinary memory if it is mapped at all (the backtrace
/// walker's frame pointers, tests): a mapped address is really read, with
/// no regard to who writes it. It must not be a device register: the
/// read may have effects, and an external abort from it arrives as a
/// system error interrupt, which no fixup covers.
pub unsafe fn probe_read(addr: u64) -> Result<u64, Fault> {
    if !addr.is_multiple_of(8) {
        return Err(Fault);
    }
    // SAFETY: the probe's only memory access is covered by a fixup entry,
    // so an unmapped address returns `faulted` instead of trapping
    // fatally. A mapped one is read: harmless for memory, which is what
    // this function's contract keeps callers to.
    let p = unsafe { abyss_probe_read_u64(addr) };
    if p.faulted == 0 {
        Ok(p.value)
    } else {
        Err(Fault)
    }
}
