// SPDX-License-Identifier: BSD-2-Clause
//! User mode: entering it (traps and `svc` come back through `trap`), the
//! thread pointer, and user address spaces: loading their tables (TTBR0,
//! tagged with an ASID), flushing their TLB entries, keeping the kernel
//! out of them (PAN), and copying across the boundary.
//!
//! The copy routines and the single-word accesses are the only kernel
//! code that touches user memory. They use the unprivileged `ldtr`/`sttr`
//! forms, which access memory with EL0's permissions, so PAN needs no
//! lifting around them; compare-and-swap, which has no unprivileged form,
//! lifts it for its loop. Each such
//! instruction has a fixup entry: the trap handler first offers the fault
//! to the VM (a page not yet faulted in), and only if that fails resumes
//! at the fixup, which reports [`Fault`].

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, Ordering};

use addr::PhysAddr;

/// `sigreturn`'s and `exit`'s system-call numbers, which the trampoline
/// makes.
pub const SYS_SIGRETURN: u64 = 417;
pub const SYS_EXIT: u64 = 1;
/// Where `struct sigframe` keeps the context (`sf_uc`).
pub const SIGF_UC: u64 = 80;

// The signal trampoline, copied into the shared page (FreeBSD's
// `sigcode`). The kernel enters it with `sp` at the signal frame, the
// handler in `x8`, and its arguments in `x0`-`x2`; it calls the handler,
// then `sigreturn` with the frame's context, and exits if that fails.
global_asm!(
    ".section .rodata.sigcode, \"a\"",
    ".balign 16",
    ".global abyss_sigcode",
    "abyss_sigcode:",
    "blr x8",
    "mov x0, sp",
    "add x0, x0, #{uc}",
    "1: mov x8, #{sigreturn}",
    "svc 0",
    "mov x8, #{exit}",
    "svc 0",
    "b 1b",
    ".global abyss_sigcode_end",
    "abyss_sigcode_end:",
    uc = const SIGF_UC,
    sigreturn = const SYS_SIGRETURN,
    exit = const SYS_EXIT,
);

unsafe extern "C" {
    static abyss_sigcode: u8;
    static abyss_sigcode_end: u8;
}

/// The signal trampoline's code.
#[must_use]
pub fn sigcode() -> &'static [u8] {
    let start = &raw const abyss_sigcode;
    let end = &raw const abyss_sigcode_end;
    // SAFETY: the two symbols bracket the trampoline in read-only data,
    // which lives as long as the kernel.
    unsafe { core::slice::from_raw_parts(start, end.offset_from_unsigned(start)) }
}

/// The end of the user half: TTBR0's 48-bit range.
pub const USER_END: u64 = 0x0001_0000_0000_0000;

/// ASIDs available with the 8-bit ASIDs `TCR_EL1.AS = 0` selects; ASID 0
/// is left to the kernel.
pub const ASIDS: u16 = 256;

/// A user access that faulted and could not be resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault;

/// `TCR_EL1.EPD0`.
const TCR_EPD0: u64 = 1 << 7;
/// `TCR_EL1.E0PD1`: EL0 accesses to the TTBR1 half fault without a walk.
const TCR_E0PD1: u64 = 1 << 56;

/// Whether this CPU has FEAT_E0PD (`ID_AA64MMFR2_EL1.E0PD`).
#[must_use]
pub fn has_e0pd() -> bool {
    crate::cpu::id_register(7, 2) >> 60 != 0
}

/// Whether `TCR_EL1.E0PD1` is set on this CPU.
#[must_use]
pub fn e0pd1() -> bool {
    crate::cpu::read_sysreg!("tcr_el1") & TCR_E0PD1 != 0
}

/// Whether this CPU has FEAT_PAN (`ID_AA64MMFR1_EL1.PAN`): the kernel
/// cannot read or write user pages but through the unprivileged loads and
/// stores.
#[must_use]
pub fn has_pan() -> bool {
    (crate::cpu::id_register(7, 1) >> 20) & 0xf != 0
}

/// `SCTLR_EL1.SPAN`: when clear, taking an exception to EL1 sets PAN.
const SCTLR_SPAN: u64 = 1 << 23;
/// `SCTLR_EL1.MSCEn`: the FEAT_MOPS instructions are enabled at EL0.
const SCTLR_MSCEN: u64 = 1 << 33;

/// `CNTKCTL_EL1`: EL0 may read the virtual count (`EL0VCTEN`), and nothing
/// else of the timers (`EL0PCTEN`, `EL0VTEN`, `EL0PTEN` clear).
const CNTKCTL_EL0VCTEN: u64 = 1 << 1;
const CNTKCTL_EL0_BITS: u64 = 0b11 << 8 | 0b11;

/// Prepares this CPU for user mode: lets user code read the virtual count
/// (libc's `clock_gettime` reads it through the shared page's timehands)
/// and use FEAT_MOPS where the CPU has it, closes the kernel half to EL0
/// with FEAT_E0PD, and turns on PAN (no kernel access to user pages except
/// through the unprivileged loads and stores) where the CPU has it,
/// keeping it on across exceptions. Call on every CPU.
pub fn init_cpu() {
    // The OS lock comes up locked, holding off debug exceptions; it
    // opens so that a debugger's software steps trap (FreeBSD's
    // `dbg_init`). Nothing else of the debug state changes.
    // SAFETY: OSLAR_EL1 only gates debug exceptions, none of which the
    // kernel arms for itself.
    unsafe { asm!("msr oslar_el1, xzr", "isb", options(nostack)) };
    // Kernel debug (`MDSCR_EL1.KDE`, bit 13) stays off whatever the firmware left, so that no
    // watchpoint a user thread sets can take an exception in the kernel.
    // SAFETY: clears one bit of MDSCR_EL1; no kernel debug exception is wanted.
    unsafe {
        asm!(
            "mrs {v}, mdscr_el1",
            "bic {v}, {v}, #(1 << 13)",
            "msr mdscr_el1, {v}",
            "isb",
            v = out(reg) _,
            options(nostack)
        )
    };
    // SAFETY: this CPU's timer access controls for EL0; the kernel's own
    // timer use is unaffected.
    unsafe {
        asm!(
            "mrs {v}, cntkctl_el1",
            "bic {v}, {v}, {clear}",
            "orr {v}, {v}, {set}",
            "msr cntkctl_el1, {v}",
            "isb",
            v = out(reg) _,
            clear = in(reg) CNTKCTL_EL0_BITS,
            set = in(reg) CNTKCTL_EL0VCTEN,
            options(nostack),
        );
    }
    // FEAT_MOPS: user mode may use the memory copy and set instructions,
    // which libc's string functions pick when `AT_HWCAP2` has them
    // (FreeBSD's `mops_enable`).
    if (crate::cpu::id_register(6, 2) >> 16) & 0xf != 0 {
        // SAFETY: MSCEn only stops the instructions from being UNDEFINED
        // at EL0.
        unsafe {
            asm!(
                "mrs {s}, sctlr_el1",
                "orr {s}, {s}, {mscen}",
                "msr sctlr_el1, {s}",
                "isb",
                s = out(reg) _,
                mscen = in(reg) SCTLR_MSCEN,
                options(nostack),
            );
        }
    }
    // FEAT_E0PD: an EL0 access to the kernel half faults at once, with no
    // TLB lookup and no table walk (FreeBSD's `tcr_set_e0pd1`). Without
    // it a Cortex-A520 whose instruction TLB had filled took 2 to 4
    // instruction-TLB refills of some 230 cycles each in every system
    // call, one of them at EL0: half as much time again for a short
    // call. Measured; the likely cause is EL0's wrong-path fetches of
    // kernel addresses being translated.
    if has_e0pd() {
        // SAFETY: only EL0's view of the kernel half changes, and EL0 has
        // no access there in any case.
        unsafe {
            asm!(
                "mrs {t}, tcr_el1",
                "orr {t}, {t}, {e0pd1}",
                "msr tcr_el1, {t}",
                "isb",
                t = out(reg) _,
                e0pd1 = in(reg) TCR_E0PD1,
                options(nostack),
            );
        }
    }
    let mmfr1: u64;
    // SAFETY: reading an ID register.
    unsafe { asm!("mrs {}, id_aa64mmfr1_el1", out(reg) mmfr1, options(nomem, nostack)) };
    if (mmfr1 >> 20) & 0xf == 0 {
        return;
    }
    PAN.store(true, Ordering::Relaxed);
    // SAFETY: PAN only restricts privileged access to EL0-accessible
    // pages, which the kernel makes only through `ldtr`/`sttr` (and
    // compare-and-swap, which lifts it). The
    // instruction is `msr pan, #1`, encoded by hand for assemblers that
    // target ARMv8.0.
    unsafe {
        asm!(
            "mrs {s}, sctlr_el1",
            "bic {s}, {s}, {span}",
            "msr sctlr_el1, {s}",
            "isb",
            ".inst 0xd500419f",
            s = out(reg) _,
            span = in(reg) SCTLR_SPAN,
            options(nostack),
        );
    }
}

/// The user thread pointer (`TPIDR_EL0`).
pub fn tls() -> u64 {
    let v: u64;
    // SAFETY: reading a system register.
    unsafe { asm!("mrs {}, tpidr_el0", out(reg) v, options(nomem, nostack)) };
    v
}

/// arm64 has one user thread register: the second is always 0.
#[must_use]
pub fn tls2() -> u64 {
    0
}

/// Nothing to set (see [`tls2`]).
///
/// # Safety
///
/// None needed; `unsafe` for the HAL's signature.
pub unsafe fn set_tls2(_v: u64) {}

/// Sets the user thread pointer.
///
/// # Safety
///
/// The kernel must not rely on `TPIDR_EL0` (it does not).
pub unsafe fn set_tls(v: u64) {
    // SAFETY: per the caller; only user mode uses the register.
    unsafe { asm!("msr tpidr_el0, {}", in(reg) v, options(nomem, nostack)) };
}

/// A frame that enters user mode (EL0t, interrupts unmasked) at `entry`
/// with stack `sp` and `arg` in `x0`.
#[must_use]
pub fn user_frame(entry: u64, sp: u64, arg: u64) -> crate::trap::TrapFrame {
    let mut f = crate::trap::TrapFrame::default();
    f.x[0] = arg;
    f.elr = entry;
    // EL0t, nothing masked.
    f.spsr = 0;
    f.sp = sp;
    // A synchronous exception from EL0, for anything that looks.
    f.slot = 8;
    f
}

/// Leaves the kernel for user mode with `frame`'s registers.
///
/// # Safety
///
/// The thread must run in a user address space where `frame` makes
/// sense; its kernel stack above the caller is abandoned (`SP_EL1` ends
/// where the frame did). Interrupts must be masked. `frame` must be at a
/// 16-byte aligned address (the type asks only for 8): it becomes the
/// stack pointer, here and for every later exception, and a misaligned
/// one is a stack alignment fault in the kernel.
pub unsafe fn enter_user(frame: &crate::trap::TrapFrame) -> ! {
    // SAFETY: per the caller's contract; the exception return path pops
    // `frame`, sets SP_EL0, and `eret`s to EL0.
    unsafe {
        asm!(
            "mov sp, {}",
            "b abyss_el1_exit",
            in(reg) core::ptr::from_ref(frame),
            options(noreturn),
        );
    }
}

/// Loads the user tables rooted at `root`, tagged `asid`, and enables
/// lower-half walks.
///
/// # Safety
///
/// `root` must be a valid table hierarchy for the lower half, and no
/// stale entries may be cached under `asid` for other tables.
pub unsafe fn activate(root: PhysAddr, asid: u16) {
    // SAFETY: per the caller's contract; only the lower half changes.
    unsafe {
        asm!(
            "msr ttbr0_el1, {ttbr}",
            "mrs {tcr}, tcr_el1",
            "bic {tcr}, {tcr}, {epd0}",
            "msr tcr_el1, {tcr}",
            "isb",
            ttbr = in(reg) root.get() | (u64::from(asid) << 48),
            tcr = out(reg) _,
            epd0 = in(reg) TCR_EPD0,
            options(nostack),
        );
    }
}

/// Drops every CPU's TLB entry for user page `va` under `asid` (the
/// broadcast form; no IPIs needed).
pub fn flush_page(va: u64, asid: u16) {
    let arg = ((va >> 12) & ((1 << 44) - 1)) | (u64::from(asid) << 48);
    // SAFETY: TLB invalidation has no effect on memory contents.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi vae1is, {}",
            "dsb ish",
            "isb",
            in(reg) arg,
            options(nostack),
        );
    }
}

/// Drops every CPU's TLB entries tagged `asid`, before the ASID is reused.
pub fn flush_asid(asid: u16) {
    // SAFETY: TLB invalidation has no effect on memory contents.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi aside1is, {}",
            "dsb ish",
            "isb",
            in(reg) u64::from(asid) << 48,
            options(nostack),
        );
    }
}

global_asm!(
    r#"
    .section .text.abyss_user, "ax"

    /*
     * The copies move 64 bytes a round, then words, then bytes. Every
     * access to user memory is an unprivileged load or store (LDTR, STTR:
     * there is no unprivileged pair), so a kernel address faults whatever
     * the caller checked, and PAN stays set. Each may fault: the macros
     * record it in the fixup table, landing on abyss_copy_fault.
     */
    .macro uld reg, off
100: ldtr \reg, [x1, #\off]
    .pushsection abyss_extable, "aw"
    .balign 8
    .quad 100b, abyss_copy_fault
    .popsection
    .endm
    .macro ust reg, off
100: sttr \reg, [x0, #\off]
    .pushsection abyss_extable, "aw"
    .balign 8
    .quad 100b, abyss_copy_fault
    .popsection
    .endm
    .macro uldb reg
100: ldtrb \reg, [x1]
    .pushsection abyss_extable, "aw"
    .balign 8
    .quad 100b, abyss_copy_fault
    .popsection
    .endm
    .macro ustb reg
100: sttrb \reg, [x0]
    .pushsection abyss_extable, "aw"
    .balign 8
    .quad 100b, abyss_copy_fault
    .popsection
    .endm

    /* x0 = dst (kernel), x1 = src (user), x2 = len; 0, or 1 on a fault. */
    .global abyss_copy_from_user
    .type abyss_copy_from_user, @function
abyss_copy_from_user:
    cmp x2, #64
    b.lo 2f
1:  uld x3, 0
    uld x4, 8
    uld x5, 16
    uld x6, 24
    uld x7, 32
    uld x8, 40
    uld x9, 48
    uld x10, 56
    stp x3, x4, [x0]
    stp x5, x6, [x0, #16]
    stp x7, x8, [x0, #32]
    stp x9, x10, [x0, #48]
    add x0, x0, #64
    add x1, x1, #64
    sub x2, x2, #64
    cmp x2, #64
    b.hs 1b
2:  cmp x2, #8
    b.lo 4f
3:  uld x3, 0
    str x3, [x0], #8
    add x1, x1, #8
    sub x2, x2, #8
    cmp x2, #8
    b.hs 3b
4:  cbz x2, 6f
5:  uldb w3
    strb w3, [x0], #1
    add x1, x1, #1
    subs x2, x2, #1
    b.ne 5b
6:  mov x0, #0
    ret
    .size abyss_copy_from_user, . - abyss_copy_from_user

    /* x0 = dst (user), x1 = src (kernel), x2 = len. */
    .global abyss_copy_to_user
    .type abyss_copy_to_user, @function
abyss_copy_to_user:
    cmp x2, #64
    b.lo 2f
1:  ldp x3, x4, [x1]
    ldp x5, x6, [x1, #16]
    ldp x7, x8, [x1, #32]
    ldp x9, x10, [x1, #48]
    ust x3, 0
    ust x4, 8
    ust x5, 16
    ust x6, 24
    ust x7, 32
    ust x8, 40
    ust x9, 48
    ust x10, 56
    add x0, x0, #64
    add x1, x1, #64
    sub x2, x2, #64
    cmp x2, #64
    b.hs 1b
2:  cmp x2, #8
    b.lo 4f
3:  ldr x3, [x1], #8
    ust x3, 0
    add x0, x0, #8
    sub x2, x2, #8
    cmp x2, #8
    b.hs 3b
4:  cbz x2, 6f
5:  ldrb w3, [x1], #1
    ustb w3
    add x0, x0, #1
    subs x2, x2, #1
    b.ne 5b
6:  mov x0, #0
    ret

abyss_copy_fault:
    mov x0, #1
    ret
    .size abyss_copy_to_user, . - abyss_copy_to_user
    "#
);

unsafe extern "C" {
    fn abyss_copy_from_user(dst: *mut u8, src: u64, len: usize) -> u64;
    fn abyss_copy_to_user(dst: u64, src: *const u8, len: usize) -> u64;
}

/// Copies `len` bytes from user address `src` to `dst`.
///
/// # Safety
///
/// `dst` must be valid for writes of `len` bytes, and `[src, src + len)`
/// must lie below [`USER_END`].
pub unsafe fn copy_from_user(dst: *mut u8, src: u64, len: usize) -> Result<(), Fault> {
    // SAFETY: per the caller's contract; user accesses have fixups.
    let faulted = unsafe { abyss_copy_from_user(dst, src, len) };
    if faulted == 0 { Ok(()) } else { Err(Fault) }
}

/// Copies `len` bytes from `src` to user address `dst`.
///
/// # Safety
///
/// `src` must be valid for reads of `len` bytes, and `[dst, dst + len)`
/// must lie below [`USER_END`].
pub unsafe fn copy_to_user(dst: u64, src: *const u8, len: usize) -> Result<(), Fault> {
    // SAFETY: per the caller's contract; user accesses have fixups.
    let faulted = unsafe { abyss_copy_to_user(dst, src, len) };
    if faulted == 0 { Ok(()) } else { Err(Fault) }
}

// Single-word user accesses for `_umtx_op`: one load or store each, so
// atomic, unlike the copy routines' byte loops. Each returns the value
// (or the word's previous value) in x0 and 1 in x1 on a fault. There is
// no unprivileged exclusive access, so compare-and-swap lifts PAN for its
// loop (FreeBSD's `casueword32` does the same); the `_pan` forms do that,
// for CPUs that have it. An exception taken in the loop sets PAN on entry
// and puts it back as it was on return.
macro_rules! user_words {
    ($suffix:literal, $open:literal, $close:literal) => {
        global_asm!(concat!(
            r#"
    .section .text.abyss_user, "ax"

    /* x0 = addr */
    .global abyss_user_load32"#,
            $suffix,
            r#"
abyss_user_load32"#,
            $suffix,
            r#":
1:  ldtr w0, [x0]
    mov x1, #0
    ret

    .global abyss_user_load64"#,
            $suffix,
            r#"
abyss_user_load64"#,
            $suffix,
            r#":
2:  ldtr x0, [x0]
    mov x1, #0
    ret

    /* x0 = addr, x1 = value */
    .global abyss_user_store32"#,
            $suffix,
            r#"
abyss_user_store32"#,
            $suffix,
            r#":
3:  sttr w1, [x0]
    mov x0, #0
    mov x1, #0
    ret

    /* x0 = addr, x1 = expected, x2 = new */
    .global abyss_user_cas32"#,
            $suffix,
            r#"
abyss_user_cas32"#,
            $suffix,
            r#":
    "#,
            $open,
            r#"
4:  ldaxr w3, [x0]
    cmp w3, w1
    b.ne 6f
5:  stlxr w4, w2, [x0]
    cbnz w4, 4b
    b 7f
6:  clrex
7:  "#,
            $close,
            r#"
    mov x0, x3
    mov x1, #0
    ret

    .global abyss_user_cas64"#,
            $suffix,
            r#"
abyss_user_cas64"#,
            $suffix,
            r#":
    "#,
            $open,
            r#"
8:  ldaxr x3, [x0]
    cmp x3, x1
    b.ne 10f
9:  stlxr w4, x2, [x0]
    cbnz w4, 8b
    b 11f
10: clrex
11: "#,
            $close,
            r#"
    mov x0, x3
    mov x1, #0
    ret

12: "#,
            $close,
            r#"
    mov x0, #0
    mov x1, #1
    ret

    .pushsection abyss_extable, "aw"
    .balign 8
    .quad 1b, 12b
    .quad 2b, 12b
    .quad 3b, 12b
    .quad 4b, 12b
    .quad 5b, 12b
    .quad 8b, 12b
    .quad 9b, 12b
    .popsection
    "#
        ));
    };
}
// `msr pan, #0` and `msr pan, #1`, encoded by hand for assemblers that
// target ARMv8.0.
user_words!("", "", "");
user_words!("_pan", ".inst 0xd500409f", ".inst 0xd500419f");

/// Whether PAN is on (so compare-and-swap must lift it).
static PAN: AtomicBool = AtomicBool::new(false);

/// What a single-word access returns: the value, and whether it faulted.
#[repr(C)]
struct Word {
    value: u64,
    faulted: u64,
}

unsafe extern "C" {
    fn abyss_user_load32(addr: u64) -> Word;
    fn abyss_user_load64(addr: u64) -> Word;
    fn abyss_user_store32(addr: u64, v: u64) -> Word;
    fn abyss_user_cas32(addr: u64, old: u64, new: u64) -> Word;
    fn abyss_user_cas64(addr: u64, old: u64, new: u64) -> Word;
    fn abyss_user_cas32_pan(addr: u64, old: u64, new: u64) -> Word;
    fn abyss_user_cas64_pan(addr: u64, old: u64, new: u64) -> Word;
}

fn word(w: Word) -> Result<u64, Fault> {
    if w.faulted == 0 {
        Ok(w.value)
    } else {
        Err(Fault)
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "a 32-bit access leaves the upper half clear"
)]
fn word32(w: Word) -> Result<u32, Fault> {
    word(w).map(|v| v as u32)
}

/// Reads the aligned 32-bit word at user address `addr` atomically.
///
/// # Safety
///
/// `[addr, addr + 4)` must lie below [`USER_END`].
pub unsafe fn load_u32(addr: u64) -> Result<u32, Fault> {
    // SAFETY: the one user access has a fixup.
    word32(unsafe { abyss_user_load32(addr) })
}

/// Reads the aligned 64-bit word at user address `addr` atomically.
///
/// # Safety
///
/// `[addr, addr + 8)` must lie below [`USER_END`].
pub unsafe fn load_u64(addr: u64) -> Result<u64, Fault> {
    // SAFETY: the one user access has a fixup.
    word(unsafe { abyss_user_load64(addr) })
}

/// Writes the aligned 32-bit word at user address `addr` atomically.
///
/// # Safety
///
/// `[addr, addr + 4)` must lie below [`USER_END`].
pub unsafe fn store_u32(addr: u64, v: u32) -> Result<(), Fault> {
    // SAFETY: the one user access has a fixup.
    word(unsafe { abyss_user_store32(addr, u64::from(v)) }).map(|_| ())
}

/// Replaces the aligned 32-bit word at user address `addr` with `new` if
/// it holds `old`, atomically (acquire and release). Returns what it
/// held: `old` exactly when the swap happened.
///
/// # Safety
///
/// `[addr, addr + 4)` must lie below [`USER_END`].
pub unsafe fn cas_u32(addr: u64, old: u32, new: u32) -> Result<u32, Fault> {
    // SAFETY: the loop's user accesses have fixups, and PAN is restored
    // on every way out.
    let w = unsafe {
        if PAN.load(Ordering::Relaxed) {
            abyss_user_cas32_pan(addr, u64::from(old), u64::from(new))
        } else {
            abyss_user_cas32(addr, u64::from(old), u64::from(new))
        }
    };
    word32(w)
}

/// [`cas_u32`] for a 64-bit word.
///
/// # Safety
///
/// `[addr, addr + 8)` must lie below [`USER_END`].
pub unsafe fn cas_u64(addr: u64, old: u64, new: u64) -> Result<u64, Fault> {
    // SAFETY: as for `cas_u32`.
    let w = unsafe {
        if PAN.load(Ordering::Relaxed) {
            abyss_user_cas64_pan(addr, old, new)
        } else {
            abyss_user_cas64(addr, old, new)
        }
    };
    word(w)
}

// A user program for the kernel's tests (no libc): `write(1, "hello\n", 6)`,
// then `kill(0, 1000)` (no such signal), then `exit(w * 1000 + e + c + x)`
// where `w` is what `write` returned, `e` the failed call's error number,
// `c` 5000 if the carry flag (error) was clear, and `x` 7 if `write` left
// its second result register (x1, which held the buffer) nonzero. A
// correct kernel exits with 6022 (EINVAL).
global_asm!(
    r#"
    .section .rodata.abyss_user_test, "a"
    .global abyss_user_test_start
abyss_user_test_start:
    mov x8, #4
    mov x0, #1
    adr x1, 2f
    mov x2, #6
    svc #0
    mov x19, x0
    mov x22, #0
    cbz x1, 3f
    mov x22, #7
3:  mov x8, #37
    mov x0, #0
    mov x1, #1000
    svc #0
    mov x20, x0
    mov x21, #0
    b.cs 1f
    mov x21, #5000
1:  mov x9, #1000
    mul x0, x19, x9
    add x0, x0, x20
    add x0, x0, x21
    add x0, x0, x22
    mov x8, #1
    svc #0
    brk #0
2:  .ascii "hello\n"
    .global abyss_user_test_end
abyss_user_test_end:
    "#
);

unsafe extern "C" {
    static abyss_user_test_start: u8;
    static abyss_user_test_end: u8;
}

/// The test program's position-independent machine code.
#[must_use]
pub fn test_program() -> &'static [u8] {
    let start = &raw const abyss_user_test_start;
    let end = &raw const abyss_user_test_end;
    // SAFETY: the two labels bracket the program's bytes in read-only
    // data, which lives as long as the kernel.
    unsafe { core::slice::from_raw_parts(start, end as usize - start as usize) }
}

/// `MDSCR_EL1.MDE`: breakpoint and watchpoint debug events are enabled.
const MDSCR_MDE: u64 = 1 << 15;

/// `ID_AA64DFR0_EL1`: debug version, and how many breakpoints and watchpoints the hardware has.
pub fn debug_features() -> (u8, u8, u8) {
    let v: u64;
    // SAFETY: reading an ID register changes nothing.
    unsafe { asm!("mrs {}, id_aa64dfr0_el1", out(reg) v, options(nomem, nostack)) };
    // Each field is four bits, so the counts (plus one) fit a byte.
    let field = |shift: u32| u8::try_from(v >> shift & 0xf).unwrap_or(0);
    (field(8), field(12) + 1, field(20) + 1)
}

/// Writes `DBGB{V,C}R<n>_EL1` (`kind` 0 value, 1 control) and `DBGW{V,C}R<n>_EL1` (2, 3).
///
/// # Safety
///
/// `n` is below the number the hardware has, and `MDSCR_EL1.MDE` is clear.
unsafe fn write_debug_reg(kind: u8, n: usize, v: u64) {
    // SAFETY: per the contract; these registers take effect only for EL0 and only with MDE.
    unsafe {
        match (kind, n) {
            (0, 0) => asm!("msr dbgbvr0_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 1) => asm!("msr dbgbvr1_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 2) => asm!("msr dbgbvr2_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 3) => asm!("msr dbgbvr3_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 4) => asm!("msr dbgbvr4_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 5) => asm!("msr dbgbvr5_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 6) => asm!("msr dbgbvr6_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 7) => asm!("msr dbgbvr7_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 8) => asm!("msr dbgbvr8_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 9) => asm!("msr dbgbvr9_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 10) => asm!("msr dbgbvr10_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 11) => asm!("msr dbgbvr11_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 12) => asm!("msr dbgbvr12_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 13) => asm!("msr dbgbvr13_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 14) => asm!("msr dbgbvr14_el1, {}", in(reg) v, options(nomem, nostack)),
            (0, 15) => asm!("msr dbgbvr15_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 0) => asm!("msr dbgbcr0_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 1) => asm!("msr dbgbcr1_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 2) => asm!("msr dbgbcr2_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 3) => asm!("msr dbgbcr3_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 4) => asm!("msr dbgbcr4_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 5) => asm!("msr dbgbcr5_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 6) => asm!("msr dbgbcr6_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 7) => asm!("msr dbgbcr7_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 8) => asm!("msr dbgbcr8_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 9) => asm!("msr dbgbcr9_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 10) => asm!("msr dbgbcr10_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 11) => asm!("msr dbgbcr11_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 12) => asm!("msr dbgbcr12_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 13) => asm!("msr dbgbcr13_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 14) => asm!("msr dbgbcr14_el1, {}", in(reg) v, options(nomem, nostack)),
            (1, 15) => asm!("msr dbgbcr15_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 0) => asm!("msr dbgwvr0_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 1) => asm!("msr dbgwvr1_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 2) => asm!("msr dbgwvr2_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 3) => asm!("msr dbgwvr3_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 4) => asm!("msr dbgwvr4_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 5) => asm!("msr dbgwvr5_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 6) => asm!("msr dbgwvr6_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 7) => asm!("msr dbgwvr7_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 8) => asm!("msr dbgwvr8_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 9) => asm!("msr dbgwvr9_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 10) => asm!("msr dbgwvr10_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 11) => asm!("msr dbgwvr11_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 12) => asm!("msr dbgwvr12_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 13) => asm!("msr dbgwvr13_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 14) => asm!("msr dbgwvr14_el1, {}", in(reg) v, options(nomem, nostack)),
            (2, 15) => asm!("msr dbgwvr15_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 0) => asm!("msr dbgwcr0_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 1) => asm!("msr dbgwcr1_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 2) => asm!("msr dbgwcr2_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 3) => asm!("msr dbgwcr3_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 4) => asm!("msr dbgwcr4_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 5) => asm!("msr dbgwcr5_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 6) => asm!("msr dbgwcr6_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 7) => asm!("msr dbgwcr7_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 8) => asm!("msr dbgwcr8_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 9) => asm!("msr dbgwcr9_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 10) => asm!("msr dbgwcr10_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 11) => asm!("msr dbgwcr11_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 12) => asm!("msr dbgwcr12_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 13) => asm!("msr dbgwcr13_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 14) => asm!("msr dbgwcr14_el1, {}", in(reg) v, options(nomem, nostack)),
            (3, 15) => asm!("msr dbgwcr15_el1, {}", in(reg) v, options(nomem, nostack)),
            _ => {}
        }
    }
}

/// Loads the user's hardware breakpoints and watchpoints (`struct dbreg`'s words, as the kernel
/// validated them) and turns `MDSCR_EL1.MDE` on when any is enabled; the software step bit stays
/// as it is.
///
/// # Safety
///
/// Interrupts are masked.
pub unsafe fn load_debug(w: &[u64; 65]) {
    let (_, nb, nw) = debug_features();
    let mut any = false;
    // SAFETY: MDE goes off before the registers change, so nothing half set can fire.
    unsafe { set_mde(false) };
    for i in 0..usize::from(nb).min(16) {
        let (addr, ctrl) = (w[1 + 2 * i], w[2 + 2 * i] & 0xffff_ffff);
        // SAFETY: `i` is below the hardware's count and MDE is clear.
        unsafe {
            write_debug_reg(1, i, 0);
            write_debug_reg(0, i, addr);
            write_debug_reg(1, i, ctrl);
        }
        any |= ctrl & 1 != 0;
    }
    for i in 0..usize::from(nw).min(16) {
        let (addr, ctrl) = (w[33 + 2 * i], w[34 + 2 * i] & 0xffff_ffff);
        // SAFETY: as above.
        unsafe {
            write_debug_reg(3, i, 0);
            write_debug_reg(2, i, addr);
            write_debug_reg(3, i, ctrl);
        }
        any |= ctrl & 1 != 0;
    }
    // SAFETY: the registers hold what was validated.
    unsafe { set_mde(any) };
}

/// Turns every breakpoint and watchpoint off (FreeBSD's `dbg_monitor_exit`).
///
/// # Safety
///
/// Interrupts are masked.
pub unsafe fn clear_debug() {
    // SAFETY: per the contract; zeroed control registers disable each one.
    unsafe { load_debug(&[0; 65]) }
}

/// Sets or clears `MDSCR_EL1.MDE`, leaving the other bits.
///
/// # Safety
///
/// Interrupts are masked.
unsafe fn set_mde(on: bool) {
    // SAFETY: MDE gates only EL0's breakpoints and watchpoints (KDE stays clear, so EL1 takes no
    // debug exceptions).
    unsafe {
        asm!(
            "mrs {v}, mdscr_el1",
            "bic {v}, {v}, {mde}",
            "orr {v}, {v}, {on}",
            "msr mdscr_el1, {v}",
            "isb",
            v = out(reg) _,
            mde = in(reg) MDSCR_MDE,
            on = in(reg) if on { MDSCR_MDE } else { 0 },
            options(nostack),
        );
    }
}

/// `MDSCR_EL1.SS`: software step.
const MDSCR_SS: u64 = 1;
/// `SPSR_EL1.SS`: the step's state for the instruction returned to.
const PSR_SS: u64 = 1 << 21;

/// The CPUs that have `MDSCR_EL1.SS` set, one bit each.
static STEPPING: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Before returning to user mode with `spsr`: software step is on for
/// this CPU exactly when the thread steps (FreeBSD's `PCB_SINGLE_STEP`,
/// set per thread as it runs). Software step from EL0 traps after one
/// instruction when both `MDSCR_EL1.SS` and `SPSR.SS` are set, and at
/// once when only `MDSCR_EL1.SS` is, so it must not stay on for the next
/// thread. Called with interrupts masked.
pub fn sync_step(spsr: u64) {
    let want = spsr & PSR_SS != 0;
    if !want && STEPPING.load(core::sync::atomic::Ordering::Relaxed) == 0 {
        return;
    }
    let bit = 1u64 << (crate::cpu::cpu_id() % 64);
    let have = STEPPING.load(core::sync::atomic::Ordering::Relaxed) & bit != 0;
    if want == have {
        return;
    }
    // SAFETY: MDSCR_EL1.SS affects only EL0's execution after the next
    // return there (KDE is clear, so EL1 takes no debug exceptions).
    unsafe {
        asm!(
            "mrs {v}, mdscr_el1",
            "bic {v}, {v}, {ss}",
            "orr {v}, {v}, {on}",
            "msr mdscr_el1, {v}",
            "isb",
            v = out(reg) _,
            ss = in(reg) MDSCR_SS,
            on = in(reg) if want { MDSCR_SS } else { 0 },
            options(nostack),
        );
    }
    if want {
        STEPPING.fetch_or(bit, core::sync::atomic::Ordering::Relaxed);
    } else {
        STEPPING.fetch_and(!bit, core::sync::atomic::Ordering::Relaxed);
    }
}
