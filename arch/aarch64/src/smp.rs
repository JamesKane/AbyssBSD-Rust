// SPDX-License-Identifier: BSD-2-Clause
//! Starting the other CPUs with PSCI `CPU_ON`.
//!
//! A started CPU begins at `abyss_ap_start`'s physical address with its
//! MMU off, at EL2 or EL1 like the boot CPU, with `x0` = the physical
//! address of an [`ApBoot`]. It takes the same path as the boot CPU (EL2
//! stub, MMU on under an identity map of the image plus the kernel's upper
//! half), then calls [`ap_start`] on its own stack.
//!
//! Behavior reference: sys/arm64/arm64/mp_machdep.c, sys/dev/psci/psci.c
//! (Arm DEN0022 for PSCI).

use core::arch::asm;

use crate::cpu::CpuBlock;

/// Read by the entry assembly with caches off, at fixed offsets.
#[repr(C)]
#[derive(Debug)]
pub struct ApBoot {
    /// The kernel's upper-half root (TTBR1).
    pub kernel_root: u64,
    /// A table identity-mapping the kernel image (TTBR0), for the moment
    /// the MMU comes on.
    pub identity_root: u64,
    /// The CPU's initial stack pointer (kernel virtual).
    pub stack_top: u64,
    /// The [`ApStart`] address (kernel virtual).
    pub arg: u64,
}

/// What a starting CPU needs once running at kernel addresses.
#[repr(C)]
#[derive(Debug)]
pub struct ApStart {
    /// The logical CPU number to take.
    pub cpu: u32,
    /// The CPU's `TPIDR_EL1` block (leaked by the kernel).
    pub block: *mut CpuBlock,
    /// Passed to the kernel's AP hook.
    pub arg: usize,
}

unsafe extern "C" {
    fn abyss_ap_start();
}

/// The virtual address of the entry point; the kernel converts it to
/// physical for PSCI.
#[must_use]
pub fn entry_point() -> u64 {
    abyss_ap_start as *const () as u64
}

/// The first Rust code on a started CPU.
pub(crate) extern "C" fn ap_start(start: u64) -> ! {
    // SAFETY: the kernel keeps `start` and the block alive and dedicated
    // to this CPU; we run once, with interrupts masked, at kernel
    // addresses, so the identity map can go.
    unsafe {
        let s = &*(start as *const ApStart);
        crate::mmu::disable_lower_half();
        crate::cpu::init_cpu(&mut *s.block, s.cpu);
        crate::cpu::report_lse(false);
        crate::trap::init_boot_cpu();
        crate::abyss_ap_main(s.arg)
    }
}

/// How PSCI calls reach firmware (FADT `PSCI_USE_HVC`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conduit {
    /// Secure monitor call.
    Smc,
    /// Hypervisor call.
    Hvc,
}

/// A PSCI call: function `fid` with three arguments, returning `x0`.
///
/// # Safety
///
/// `fid` must be a PSCI function whose effects the caller accepts
/// (starting a CPU, powering the machine off).
pub unsafe fn psci_call(conduit: Conduit, fid: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    let ret: i64;
    // SAFETY: a firmware call with the PSCI calling convention, whose
    // effects the caller vouched for. The SMC Calling Convention 1.0 lets
    // the callee change x4-x17 as well as the result registers x0-x3
    // (1.1 and later preserve x4-x17), so all of x0-x17 are declared
    // changed; FreeBSD makes the call from an out-of-line function
    // (`arm_smccc_invoke`), where those registers are the caller's to save
    // anyway. x18-x30 and the stack pointer are preserved by every version.
    unsafe {
        match conduit {
            Conduit::Smc => asm!(
                "smc #0",
                inout("x0") fid => ret,
                inout("x1") a1 => _,
                inout("x2") a2 => _,
                inout("x3") a3 => _,
                lateout("x4") _, lateout("x5") _, lateout("x6") _, lateout("x7") _,
                lateout("x8") _, lateout("x9") _, lateout("x10") _, lateout("x11") _,
                lateout("x12") _, lateout("x13") _, lateout("x14") _, lateout("x15") _,
                lateout("x16") _, lateout("x17") _,
                options(nostack),
            ),
            Conduit::Hvc => asm!(
                "hvc #0",
                inout("x0") fid => ret,
                inout("x1") a1 => _,
                inout("x2") a2 => _,
                inout("x3") a3 => _,
                lateout("x4") _, lateout("x5") _, lateout("x6") _, lateout("x7") _,
                lateout("x8") _, lateout("x9") _, lateout("x10") _, lateout("x11") _,
                lateout("x12") _, lateout("x13") _, lateout("x14") _, lateout("x15") _,
                lateout("x16") _, lateout("x17") _,
                options(nostack),
            ),
        }
    }
    ret
}

/// PSCI `CPU_ON` (64-bit): starts the CPU with affinity `mpidr` at
/// physical `entry` with `x0` = `context`. Returns the PSCI status (0 is
/// success).
///
/// The CPU runs whatever is at `entry`, with the MMU off. Only the
/// start-up of the other processors may call this, with the physical
/// address of `abyss_ap_start` and of an `ApBoot` cleaned to the point of
/// coherency; the function is safe only because that is its one caller.
pub fn psci_cpu_on(conduit: Conduit, mpidr: u64, entry: u64, context: u64) -> i64 {
    const CPU_ON: u64 = 0xc400_0003;
    // SAFETY: CPU_ON changes nothing on this CPU; the one it starts runs
    // at `entry`, which is the entry code by the rule in this function's
    // comment.
    unsafe { psci_call(conduit, CPU_ON, mpidr, entry, context) }
}

/// PSCI `SYSTEM_OFF`. Returns only if firmware refuses.
pub fn psci_system_off(conduit: Conduit) {
    // SAFETY: powering off is what the caller asked for.
    let _ = unsafe { psci_call(conduit, 0x8400_0008, 0, 0, 0) };
}

/// PSCI `SYSTEM_RESET`. Returns only if firmware refuses.
pub fn psci_system_reset(conduit: Conduit) {
    // SAFETY: resetting is what the caller asked for.
    let _ = unsafe { psci_call(conduit, 0x8400_0009, 0, 0, 0) };
}
