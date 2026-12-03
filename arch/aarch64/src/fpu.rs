// SPDX-License-Identifier: BSD-2-Clause
//! FP/SIMD state: the 32 vector registers with FPSR/FPCR, or with SVE the
//! scalable Z registers, P registers, and FFR at the largest vector length
//! the boot CPU offers (every CPU runs at that one length).
//!
//! The kernel is built soft-float and never touches these registers, so
//! the scheduler saves and restores them only for threads that use them.
//!
//! User mode's SVE starts trapped (`CPACR_EL1.ZEN`): a thread's first SVE
//! instruction starts SVE for it ([`start_sve`], FreeBSD's
//! `sve_restore_state`), and only a thread that has started it gets an
//! SVE context in its signal frames. Whether the thread has is kept in
//! its save area: [`save`] records it and [`restore`] puts it back.
//! Kernel mode's SVE is never trapped, so the save area is the same for
//! every thread.
//!
//! Behavior reference: sys/arm64/arm64/vfp.c (Arm ARM for SVE).

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::cpu::read_sysreg;

/// SVE vector length in bytes (0 without SVE).
static VL: AtomicUsize = AtomicUsize::new(0);

/// Set when a CPU other than the boot CPU cannot run SVE at [`VL`]. A
/// flag of its own, only ever set, that orders nothing else: `Relaxed`.
static VL_MISMATCH: AtomicBool = AtomicBool::new(false);

/// `CPACR_EL1.ZEN`: `0b01` traps SVE from EL0 only, `0b11` from nowhere.
const CPACR_ZEN: u64 = 3 << 16;
const CPACR_ZEN_EL1: u64 = 1 << 16;

/// Whether the CPU implements SVE (`ID_AA64PFR0_EL1.SVE`).
#[must_use]
pub fn has_sve() -> bool {
    (read_sysreg!("id_aa64pfr0_el1") >> 32) & 0xf != 0
}

/// Enables FP/SIMD (and, for the kernel, SVE) on this CPU. User mode's
/// SVE stays trapped.
///
/// The boot CPU takes its largest vector length, which every save area
/// is then laid out for. Every other CPU is given that same length, not
/// its own largest: [`save`] stores at the CPU's live length, so a CPU
/// left at a longer one would write past the end of an area sized for the
/// boot CPU's. FreeBSD uses one length on every CPU too (`sve_init` in
/// sys/arm64/arm64/vfp.c takes the shortest of the CPUs' largest, before
/// any SVE buffer exists; here the areas exist before the other CPUs
/// start, so the boot CPU's is the one). A CPU that cannot run at the boot
/// CPU's length (it has no SVE, or only shorter or other lengths) is
/// recorded: see [`vector_length_matches`].
///
/// # Safety
///
/// Call once per CPU, before any thread with FP state runs on it; the
/// boot CPU (`boot`) first.
pub unsafe fn init_cpu(boot: bool) {
    let mut cpacr = read_sysreg!("cpacr_el1") | (3 << 20);
    if has_sve() {
        cpacr = (cpacr & !CPACR_ZEN) | CPACR_ZEN_EL1;
    }
    let want = vector_length();
    // SAFETY: enabling FP/SIMD and SVE access at EL1 changes no memory.
    unsafe {
        asm!("msr cpacr_el1, {}", "isb", in(reg) cpacr, options(nostack));
    }
    if !has_sve() {
        if !boot && want != 0 {
            // The save and restore paths would use SVE instructions this
            // CPU does not have.
            VL_MISMATCH.store(true, Ordering::Relaxed);
        }
        return;
    }
    // ZCR_EL1.LEN: the vector length is (LEN + 1) × 16 bytes, and the CPU
    // gives the longest length it supports that is no longer than that.
    // All ones asks for the CPU's largest (the boot CPU); the others ask
    // for the boot CPU's. With no SVE on the boot CPU, the others keep
    // the shortest: nothing uses it (`vector_length` is 0).
    let len: u64 = if boot {
        0x1ff
    } else {
        u64::try_from((want / 16).saturating_sub(1)).unwrap_or(0)
    };
    let vl: usize;
    // SAFETY: ZCR_EL1 exists (SVE does) and EL1's SVE is enabled above;
    // setting the length and reading it back changes no memory.
    unsafe {
        asm!("msr S3_0_C1_C2_0, {}", "isb", in(reg) len, options(nostack));
        asm!(".arch_extension sve", "rdvl {}, #1", out(reg) vl, options(nomem, nostack));
    }
    if boot {
        VL.store(vl, Ordering::Relaxed);
    } else if want != 0 && vl != want {
        // Never longer than asked, so [`save`] stays inside its area, but
        // a state saved here is not laid out as the other CPUs' is.
        VL_MISMATCH.store(true, Ordering::Relaxed);
    }
}

/// Whether every CPU started so far runs SVE at the boot CPU's vector
/// length (always, without SVE on the boot CPU). `false` once some CPU
/// could not: that CPU must not run threads with FP/SIMD state, since a
/// state it saves has another layout than [`area_size`] and [`restore`]
/// on the other CPUs assume (or, with no SVE at all, [`save`] is an
/// undefined instruction there).
#[must_use]
pub fn vector_length_matches() -> bool {
    !VL_MISMATCH.load(Ordering::Relaxed)
}

/// SVE vector length in bytes, 0 without SVE.
#[must_use]
pub fn vector_length() -> usize {
    VL.load(Ordering::Relaxed)
}

/// Bytes in a save area: Z (32 × VL), P (16 × VL/8), FFR (VL/8), then
/// FPSR and FPCR, then whether the thread has started SVE; without SVE,
/// 32 × 16 bytes of V registers instead.
#[must_use]
pub fn area_size() -> usize {
    let vl = vector_length();
    let regs = if vl == 0 {
        32 * 16
    } else {
        32 * vl + 17 * (vl / 8)
    };
    regs.next_multiple_of(16) + 32
}

/// What the save area holds, for diagnostics.
#[must_use]
pub fn describe() -> (&'static str, usize) {
    if vector_length() == 0 {
        ("FP/SIMD", 128)
    } else {
        ("SVE", vector_length() * 8)
    }
}

/// Fills `area` with the initial FP/SIMD state (all zero).
///
/// # Safety
///
/// `area` is [`area_size`] writable bytes, 16-byte aligned.
pub unsafe fn init_area(area: *mut u8) {
    // SAFETY: per the contract.
    unsafe { core::ptr::write_bytes(area, 0, area_size()) };
}

fn control_offset() -> usize {
    area_size() - 32
}

/// Where a save area says whether its thread has started SVE (8 bytes).
fn started_offset() -> usize {
    area_size() - 16
}

/// Whether the current thread has started SVE: user mode's SVE is not
/// trapped. Only a user thread's answer means anything (a kernel thread
/// runs with whatever the CPU's last user thread left).
#[must_use]
pub fn sve_started() -> bool {
    vector_length() != 0 && read_sysreg!("cpacr_el1") & CPACR_ZEN == CPACR_ZEN
}

/// Traps user mode's SVE on this CPU, or stops trapping it.
fn trap_sve(trap: bool) {
    let cpacr = read_sysreg!("cpacr_el1");
    let want = (cpacr & !CPACR_ZEN) | if trap { CPACR_ZEN_EL1 } else { CPACR_ZEN };
    if want != cpacr {
        // SAFETY: only EL0's access to SVE changes; the kernel's stays.
        unsafe { asm!("msr cpacr_el1, {}", "isb", in(reg) want, options(nostack)) };
    }
}

/// Starts SVE for the current thread, on its first SVE instruction (the
/// trap of one from user mode): what SVE adds to the V registers starts
/// clear, as FreeBSD's fresh `pcb_svesaved` does, and user mode's SVE is
/// no longer trapped. `false` without SVE: the instruction is undefined.
#[must_use]
pub fn start_sve() -> bool {
    let vl = vector_length();
    if vl == 0 {
        return false;
    }
    // SAFETY: the registers are the current thread's, which could not
    // have changed what is cleared here (its SVE was trapped). A switch
    // in between saves and restores them as they are.
    unsafe {
        if vl > 16 {
            // Writing a V register clears its Z register's other bits.
            asm!(
                ".arch_extension fp",
                ".arch_extension simd",
                "mov v0.16b, v0.16b",
                "mov v1.16b, v1.16b",
                "mov v2.16b, v2.16b",
                "mov v3.16b, v3.16b",
                "mov v4.16b, v4.16b",
                "mov v5.16b, v5.16b",
                "mov v6.16b, v6.16b",
                "mov v7.16b, v7.16b",
                "mov v8.16b, v8.16b",
                "mov v9.16b, v9.16b",
                "mov v10.16b, v10.16b",
                "mov v11.16b, v11.16b",
                "mov v12.16b, v12.16b",
                "mov v13.16b, v13.16b",
                "mov v14.16b, v14.16b",
                "mov v15.16b, v15.16b",
                "mov v16.16b, v16.16b",
                "mov v17.16b, v17.16b",
                "mov v18.16b, v18.16b",
                "mov v19.16b, v19.16b",
                "mov v20.16b, v20.16b",
                "mov v21.16b, v21.16b",
                "mov v22.16b, v22.16b",
                "mov v23.16b, v23.16b",
                "mov v24.16b, v24.16b",
                "mov v25.16b, v25.16b",
                "mov v26.16b, v26.16b",
                "mov v27.16b, v27.16b",
                "mov v28.16b, v28.16b",
                "mov v29.16b, v29.16b",
                "mov v30.16b, v30.16b",
                "mov v31.16b, v31.16b",
                options(nomem, nostack),
            );
        }
        asm!(
            ".arch_extension sve",
            "pfalse p0.b",
            "pfalse p1.b",
            "pfalse p2.b",
            "pfalse p3.b",
            "pfalse p4.b",
            "pfalse p5.b",
            "pfalse p6.b",
            "pfalse p7.b",
            "pfalse p8.b",
            "pfalse p9.b",
            "pfalse p10.b",
            "pfalse p11.b",
            "pfalse p12.b",
            "pfalse p13.b",
            "pfalse p14.b",
            "pfalse p15.b",
            "wrffr p0.b",
            options(nomem, nostack),
        );
    }
    trap_sve(false);
    true
}

/// Puts the current thread back to before its first SVE instruction: a
/// new thread, which does not inherit its creator's having started
/// (FreeBSD's `vfp_new_thread`). What SVE adds is cleared when it starts.
pub fn stop_sve() {
    if vector_length() != 0 {
        trap_sve(true);
    }
}

/// Sets whether the thread whose state `area` holds has started SVE.
pub fn set_started(area: &mut [u8], started: bool) {
    let at = started_offset();
    area[at..at + 8].copy_from_slice(&u64::from(started).to_ne_bytes());
}

/// Where V register `n` (Z register `n`'s low 128 bits, with SVE) starts
/// in a save area.
#[must_use]
pub fn vreg_offset(n: usize) -> usize {
    n * vector_length().max(16)
}

/// Where FPSR and FPCR are in a save area (8 bytes each).
#[must_use]
pub fn status_offsets() -> (usize, usize) {
    (control_offset(), control_offset() + 8)
}

/// Clears what SVE adds to the V registers in a save area (the Z
/// registers' upper bits, the P registers, FFR), as writing the V
/// registers does architecturally.
pub fn clear_sve_extra(area: &mut [u8]) {
    let vl = vector_length();
    if vl == 0 {
        return;
    }
    for n in 0..32 {
        area[n * vl + 16..(n + 1) * vl].fill(0);
    }
    area[32 * vl..32 * vl + 17 * (vl / 8)].fill(0);
}

/// Saves this CPU's FP/SIMD registers to `area`, and whether the current
/// thread has started SVE.
///
/// The registers are left as they were (with SVE the first-fault register
/// is read through `p0`, which is then loaded again): a caller may go on
/// running the thread without a [`restore`], as fork and signal delivery
/// do.
///
/// # Safety
///
/// As for [`init_area`]; FP/SIMD is enabled on this CPU.
pub unsafe fn save(area: *mut u8) {
    let vl = vector_length();
    // SAFETY: per the contract; offsets stay within the area.
    unsafe {
        if vl == 0 {
            asm!(
                ".arch_extension fp", ".arch_extension simd",
                "stp q0, q1, [{a}, #0]", "stp q2, q3, [{a}, #32]",
                "stp q4, q5, [{a}, #64]", "stp q6, q7, [{a}, #96]",
                "stp q8, q9, [{a}, #128]", "stp q10, q11, [{a}, #160]",
                "stp q12, q13, [{a}, #192]", "stp q14, q15, [{a}, #224]",
                "stp q16, q17, [{a}, #256]", "stp q18, q19, [{a}, #288]",
                "stp q20, q21, [{a}, #320]", "stp q22, q23, [{a}, #352]",
                "stp q24, q25, [{a}, #384]", "stp q26, q27, [{a}, #416]",
                "stp q28, q29, [{a}, #448]", "stp q30, q31, [{a}, #480]",
                a = in(reg) area,
                options(nostack),
            );
        } else {
            let p = area.add(32 * vl);
            asm!(
                ".arch_extension sve",
                "str z0, [{z}, #0, mul vl]", "str z1, [{z}, #1, mul vl]",
                "str z2, [{z}, #2, mul vl]", "str z3, [{z}, #3, mul vl]",
                "str z4, [{z}, #4, mul vl]", "str z5, [{z}, #5, mul vl]",
                "str z6, [{z}, #6, mul vl]", "str z7, [{z}, #7, mul vl]",
                "str z8, [{z}, #8, mul vl]", "str z9, [{z}, #9, mul vl]",
                "str z10, [{z}, #10, mul vl]", "str z11, [{z}, #11, mul vl]",
                "str z12, [{z}, #12, mul vl]", "str z13, [{z}, #13, mul vl]",
                "str z14, [{z}, #14, mul vl]", "str z15, [{z}, #15, mul vl]",
                "str z16, [{z}, #16, mul vl]", "str z17, [{z}, #17, mul vl]",
                "str z18, [{z}, #18, mul vl]", "str z19, [{z}, #19, mul vl]",
                "str z20, [{z}, #20, mul vl]", "str z21, [{z}, #21, mul vl]",
                "str z22, [{z}, #22, mul vl]", "str z23, [{z}, #23, mul vl]",
                "str z24, [{z}, #24, mul vl]", "str z25, [{z}, #25, mul vl]",
                "str z26, [{z}, #26, mul vl]", "str z27, [{z}, #27, mul vl]",
                "str z28, [{z}, #28, mul vl]", "str z29, [{z}, #29, mul vl]",
                "str z30, [{z}, #30, mul vl]", "str z31, [{z}, #31, mul vl]",
                "str p0, [{p}, #0, mul vl]", "str p1, [{p}, #1, mul vl]",
                "str p2, [{p}, #2, mul vl]", "str p3, [{p}, #3, mul vl]",
                "str p4, [{p}, #4, mul vl]", "str p5, [{p}, #5, mul vl]",
                "str p6, [{p}, #6, mul vl]", "str p7, [{p}, #7, mul vl]",
                "str p8, [{p}, #8, mul vl]", "str p9, [{p}, #9, mul vl]",
                "str p10, [{p}, #10, mul vl]", "str p11, [{p}, #11, mul vl]",
                "str p12, [{p}, #12, mul vl]", "str p13, [{p}, #13, mul vl]",
                "str p14, [{p}, #14, mul vl]", "str p15, [{p}, #15, mul vl]",
                // FFR goes through p0, which is already saved and is
                // loaded again afterwards.
                "rdffr p0.b",
                "str p0, [{p}, #16, mul vl]",
                "ldr p0, [{p}, #0, mul vl]",
                z = in(reg) area,
                p = in(reg) p,
                options(nostack),
            );
        }
        let ctl = area.add(control_offset()).cast::<u64>();
        let (fpsr, fpcr): (u64, u64);
        // FPSR and FPCR by encoding (the names need the FP extension).
        asm!("mrs {}, S3_3_C4_C4_1", "mrs {}, S3_3_C4_C4_0", out(reg) fpsr, out(reg) fpcr, options(nomem, nostack));
        ctl.write(fpsr);
        ctl.add(1).write(fpcr);
        ctl.add(2).write(u64::from(sve_started()));
    }
}

/// Loads this CPU's FP/SIMD registers from `area`, and traps user mode's
/// SVE unless the area's thread has started it.
///
/// # Safety
///
/// As for [`save`]; `area` holds a state from [`save`] or [`init_area`].
pub unsafe fn restore(area: *const u8) {
    let vl = vector_length();
    // SAFETY: per the contract.
    unsafe {
        if vl == 0 {
            asm!(
                ".arch_extension fp", ".arch_extension simd",
                "ldp q0, q1, [{a}, #0]", "ldp q2, q3, [{a}, #32]",
                "ldp q4, q5, [{a}, #64]", "ldp q6, q7, [{a}, #96]",
                "ldp q8, q9, [{a}, #128]", "ldp q10, q11, [{a}, #160]",
                "ldp q12, q13, [{a}, #192]", "ldp q14, q15, [{a}, #224]",
                "ldp q16, q17, [{a}, #256]", "ldp q18, q19, [{a}, #288]",
                "ldp q20, q21, [{a}, #320]", "ldp q22, q23, [{a}, #352]",
                "ldp q24, q25, [{a}, #384]", "ldp q26, q27, [{a}, #416]",
                "ldp q28, q29, [{a}, #448]", "ldp q30, q31, [{a}, #480]",
                a = in(reg) area,
                options(nostack, readonly),
            );
        } else {
            let p = area.add(32 * vl);
            asm!(
                ".arch_extension sve",
                "ldr z0, [{z}, #0, mul vl]", "ldr z1, [{z}, #1, mul vl]",
                "ldr z2, [{z}, #2, mul vl]", "ldr z3, [{z}, #3, mul vl]",
                "ldr z4, [{z}, #4, mul vl]", "ldr z5, [{z}, #5, mul vl]",
                "ldr z6, [{z}, #6, mul vl]", "ldr z7, [{z}, #7, mul vl]",
                "ldr z8, [{z}, #8, mul vl]", "ldr z9, [{z}, #9, mul vl]",
                "ldr z10, [{z}, #10, mul vl]", "ldr z11, [{z}, #11, mul vl]",
                "ldr z12, [{z}, #12, mul vl]", "ldr z13, [{z}, #13, mul vl]",
                "ldr z14, [{z}, #14, mul vl]", "ldr z15, [{z}, #15, mul vl]",
                "ldr z16, [{z}, #16, mul vl]", "ldr z17, [{z}, #17, mul vl]",
                "ldr z18, [{z}, #18, mul vl]", "ldr z19, [{z}, #19, mul vl]",
                "ldr z20, [{z}, #20, mul vl]", "ldr z21, [{z}, #21, mul vl]",
                "ldr z22, [{z}, #22, mul vl]", "ldr z23, [{z}, #23, mul vl]",
                "ldr z24, [{z}, #24, mul vl]", "ldr z25, [{z}, #25, mul vl]",
                "ldr z26, [{z}, #26, mul vl]", "ldr z27, [{z}, #27, mul vl]",
                "ldr z28, [{z}, #28, mul vl]", "ldr z29, [{z}, #29, mul vl]",
                "ldr z30, [{z}, #30, mul vl]", "ldr z31, [{z}, #31, mul vl]",
                // FFR first, through p0, which is loaded last.
                "ldr p0, [{p}, #16, mul vl]",
                "wrffr p0.b",
                "ldr p0, [{p}, #0, mul vl]", "ldr p1, [{p}, #1, mul vl]",
                "ldr p2, [{p}, #2, mul vl]", "ldr p3, [{p}, #3, mul vl]",
                "ldr p4, [{p}, #4, mul vl]", "ldr p5, [{p}, #5, mul vl]",
                "ldr p6, [{p}, #6, mul vl]", "ldr p7, [{p}, #7, mul vl]",
                "ldr p8, [{p}, #8, mul vl]", "ldr p9, [{p}, #9, mul vl]",
                "ldr p10, [{p}, #10, mul vl]", "ldr p11, [{p}, #11, mul vl]",
                "ldr p12, [{p}, #12, mul vl]", "ldr p13, [{p}, #13, mul vl]",
                "ldr p14, [{p}, #14, mul vl]", "ldr p15, [{p}, #15, mul vl]",
                z = in(reg) area,
                p = in(reg) p,
                options(nostack, readonly),
            );
        }
        let ctl = area.add(control_offset()).cast::<u64>();
        asm!("msr S3_3_C4_C4_1, {}", "msr S3_3_C4_C4_0, {}", in(reg) ctl.read(), in(reg) ctl.add(1).read(), options(nostack));
        if vl != 0 {
            trap_sve(ctl.add(2).read() == 0);
        }
    }
}

/// Self-test support: loads V0-V31 (the low 128 bits of each Z register)
/// from `pattern`, calls `between`, and stores them to `out`. With SVE,
/// also loads Z0-Z31 at full length first and compares those in `sve_*`.
///
/// # Safety
///
/// FP/SIMD state must be enabled for the calling thread (the scheduler
/// saves it across `between`). `sve_pattern` and `sve_out` hold 32 ×
/// [`vector_length`] bytes when SVE exists.
pub unsafe fn load_call_store(
    pattern: &[u8; 512],
    out: &mut [u8; 512],
    sve_pattern: &[u8],
    sve_out: &mut [u8],
    between: extern "C" fn(),
) {
    let vl = vector_length();
    // SAFETY: per the contract; `between` is soft-float kernel code.
    unsafe {
        if vl != 0 {
            asm!(
                ".arch_extension sve",
                "ldr z0, [{z}, #0, mul vl]", "ldr z1, [{z}, #1, mul vl]",
                "ldr z2, [{z}, #2, mul vl]", "ldr z3, [{z}, #3, mul vl]",
                "ldr z4, [{z}, #4, mul vl]", "ldr z5, [{z}, #5, mul vl]",
                "ldr z6, [{z}, #6, mul vl]", "ldr z7, [{z}, #7, mul vl]",
                "ldr z8, [{z}, #8, mul vl]", "ldr z9, [{z}, #9, mul vl]",
                "ldr z10, [{z}, #10, mul vl]", "ldr z11, [{z}, #11, mul vl]",
                "ldr z12, [{z}, #12, mul vl]", "ldr z13, [{z}, #13, mul vl]",
                "ldr z14, [{z}, #14, mul vl]", "ldr z15, [{z}, #15, mul vl]",
                "ldr z16, [{z}, #16, mul vl]", "ldr z17, [{z}, #17, mul vl]",
                "ldr z18, [{z}, #18, mul vl]", "ldr z19, [{z}, #19, mul vl]",
                "ldr z20, [{z}, #20, mul vl]", "ldr z21, [{z}, #21, mul vl]",
                "ldr z22, [{z}, #22, mul vl]", "ldr z23, [{z}, #23, mul vl]",
                "ldr z24, [{z}, #24, mul vl]", "ldr z25, [{z}, #25, mul vl]",
                "ldr z26, [{z}, #26, mul vl]", "ldr z27, [{z}, #27, mul vl]",
                "ldr z28, [{z}, #28, mul vl]", "ldr z29, [{z}, #29, mul vl]",
                "ldr z30, [{z}, #30, mul vl]", "ldr z31, [{z}, #31, mul vl]",
                z = in(reg) sve_pattern.as_ptr(),
                options(nostack, readonly),
            );
            between();
            asm!(
                ".arch_extension sve",
                "str z0, [{z}, #0, mul vl]", "str z1, [{z}, #1, mul vl]",
                "str z2, [{z}, #2, mul vl]", "str z3, [{z}, #3, mul vl]",
                "str z4, [{z}, #4, mul vl]", "str z5, [{z}, #5, mul vl]",
                "str z6, [{z}, #6, mul vl]", "str z7, [{z}, #7, mul vl]",
                "str z8, [{z}, #8, mul vl]", "str z9, [{z}, #9, mul vl]",
                "str z10, [{z}, #10, mul vl]", "str z11, [{z}, #11, mul vl]",
                "str z12, [{z}, #12, mul vl]", "str z13, [{z}, #13, mul vl]",
                "str z14, [{z}, #14, mul vl]", "str z15, [{z}, #15, mul vl]",
                "str z16, [{z}, #16, mul vl]", "str z17, [{z}, #17, mul vl]",
                "str z18, [{z}, #18, mul vl]", "str z19, [{z}, #19, mul vl]",
                "str z20, [{z}, #20, mul vl]", "str z21, [{z}, #21, mul vl]",
                "str z22, [{z}, #22, mul vl]", "str z23, [{z}, #23, mul vl]",
                "str z24, [{z}, #24, mul vl]", "str z25, [{z}, #25, mul vl]",
                "str z26, [{z}, #26, mul vl]", "str z27, [{z}, #27, mul vl]",
                "str z28, [{z}, #28, mul vl]", "str z29, [{z}, #29, mul vl]",
                "str z30, [{z}, #30, mul vl]", "str z31, [{z}, #31, mul vl]",
                z = in(reg) sve_out.as_mut_ptr(),
                options(nostack),
            );
        }
        asm!(
            ".arch_extension fp", ".arch_extension simd",
            "ldp q0, q1, [{a}, #0]", "ldp q2, q3, [{a}, #32]",
            "ldp q4, q5, [{a}, #64]", "ldp q6, q7, [{a}, #96]",
            "ldp q8, q9, [{a}, #128]", "ldp q10, q11, [{a}, #160]",
            "ldp q12, q13, [{a}, #192]", "ldp q14, q15, [{a}, #224]",
            "ldp q16, q17, [{a}, #256]", "ldp q18, q19, [{a}, #288]",
            "ldp q20, q21, [{a}, #320]", "ldp q22, q23, [{a}, #352]",
            "ldp q24, q25, [{a}, #384]", "ldp q26, q27, [{a}, #416]",
            "ldp q28, q29, [{a}, #448]", "ldp q30, q31, [{a}, #480]",
            a = in(reg) pattern.as_ptr(),
            options(nostack, readonly),
        );
        between();
        asm!(
            ".arch_extension fp", ".arch_extension simd",
            "stp q0, q1, [{a}, #0]", "stp q2, q3, [{a}, #32]",
            "stp q4, q5, [{a}, #64]", "stp q6, q7, [{a}, #96]",
            "stp q8, q9, [{a}, #128]", "stp q10, q11, [{a}, #160]",
            "stp q12, q13, [{a}, #192]", "stp q14, q15, [{a}, #224]",
            "stp q16, q17, [{a}, #256]", "stp q18, q19, [{a}, #288]",
            "stp q20, q21, [{a}, #320]", "stp q22, q23, [{a}, #352]",
            "stp q24, q25, [{a}, #384]", "stp q26, q27, [{a}, #416]",
            "stp q28, q29, [{a}, #448]", "stp q30, q31, [{a}, #480]",
            a = in(reg) out.as_mut_ptr(),
            options(nostack),
        );
    }
}
