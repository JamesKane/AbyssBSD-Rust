// SPDX-License-Identifier: BSD-2-Clause
//! AArch64 architecture support: kernel entry from the loader (leaving EL2
//! if firmware ran there), exception vectors, MMU control, and the system
//! registers the rest of the kernel needs.
//!
//! The kernel crate uses this crate's modules directly (`arch-x86_64`
//! mirrors them name for name); the primitives arch-neutral crates need are
//! exported through the `arch/hal` hooks at the end of this file.
//!
//! Only [`cache`] builds for the UEFI target too; the loader uses it to make
//! the kernel image visible to instruction fetch before jumping to it.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

// The kernel's `memcpy` and `memset`: linked for its symbols.
use mem as _;

pub mod cache;

#[cfg(target_os = "none")]
pub mod backtrace;
#[cfg(target_os = "none")]
mod context;
#[cfg(target_os = "none")]
pub mod cpu;
#[cfg(target_os = "none")]
pub mod crypto;
#[cfg(target_os = "none")]
mod entry;
#[cfg(target_os = "none")]
pub mod fixup;
#[cfg(target_os = "none")]
pub mod fpu;
#[cfg(target_os = "none")]
pub mod gic;
#[cfg(target_os = "none")]
pub mod mmu;
#[cfg(target_os = "none")]
pub mod smp;
#[cfg(target_os = "none")]
pub mod timer;
#[cfg(target_os = "none")]
pub mod trap;
#[cfg(target_os = "none")]
pub mod user;

pub use addr::{PhysAddr, VirtAddr};
#[cfg(target_os = "none")]
pub use cpu::cpu_id;
#[cfg(target_os = "none")]
pub use entry::booted_at_el2;
pub use hal::{FaultAccess, PageFault};
#[cfg(target_os = "none")]
pub use trap::{Interrupt, TrapReport};

/// The architecture name FreeBSD uses (`uname -m`).
pub const NAME: &str = "arm64";

/// Defines the kernel's entry point and fatal-trap handler.
///
/// ```ignore
/// arch::kernel_hooks!(
///     main = kmain,
///     ap_main = ap_main,
///     fatal_trap = on_fatal_trap,
///     interrupt = on_irq,
/// );
/// fn kmain(boot_info: arch::PhysAddr) -> ! { … }
/// fn ap_main(arg: usize) -> ! { … }
/// fn on_fatal_trap(report: &arch::TrapReport) -> ! { … }
/// fn on_irq(irq: arch::Interrupt) { … }
/// ```
#[macro_export]
macro_rules! kernel_hooks {
    (main = $main:path, ap_main = $ap:path, fatal_trap = $trap:path, interrupt = $irq:path, page_fault = $pf:path, syscall = $sc:path, user_trap = $ut:path, user_return = $ur:path, nmi = $nmi:path $(,)?) => {
        #[unsafe(no_mangle)]
        fn abyss_kernel_main(boot_info: $crate::PhysAddr) -> ! {
            $main(boot_info)
        }

        #[unsafe(no_mangle)]
        fn abyss_ap_main(arg: usize) -> ! {
            $ap(arg)
        }

        #[unsafe(no_mangle)]
        fn abyss_fatal_trap(report: &$crate::TrapReport) -> ! {
            $trap(report)
        }

        #[unsafe(no_mangle)]
        fn abyss_interrupt(irq: $crate::Interrupt) {
            $irq(irq)
        }

        #[unsafe(no_mangle)]
        fn abyss_page_fault(fault: &$crate::PageFault) -> bool {
            $pf(fault)
        }

        #[unsafe(no_mangle)]
        fn abyss_syscall(frame: &mut $crate::trap::TrapFrame) {
            $sc(frame)
        }

        #[unsafe(no_mangle)]
        fn abyss_user_trap(report: &$crate::TrapReport, frame: &mut $crate::trap::TrapFrame) {
            $ut(report, frame)
        }

        #[unsafe(no_mangle)]
        fn abyss_user_return(frame: &mut $crate::trap::TrapFrame) -> bool {
            $ur(frame)
        }

        // arm64 takes no NMI; the hook is x86_64's, and checked here.
        const _: fn(&$crate::TrapReport) = $nmi;
    };
}

#[cfg(target_os = "none")]
unsafe extern "Rust" {
    /// Defined by [`kernel_hooks!`].
    fn abyss_kernel_main(boot_info: PhysAddr) -> !;
    /// Defined by [`kernel_hooks!`].
    fn abyss_ap_main(arg: usize) -> !;
    /// Defined by [`kernel_hooks!`].
    fn abyss_fatal_trap(report: &TrapReport) -> !;
    /// Defined by [`kernel_hooks!`].
    fn abyss_interrupt(irq: Interrupt);
    /// Defined by [`kernel_hooks!`]: whether the VM resolved the fault.
    fn abyss_page_fault(fault: &hal::PageFault) -> bool;
    /// Defined by [`kernel_hooks!`]: a system call from user mode, with
    /// interrupts masked; returns with them masked.
    fn abyss_syscall(frame: &mut trap::TrapFrame);
    /// Defined by [`kernel_hooks!`]: a trap from user mode the kernel did
    /// not resolve (a signal, once there are signals). Interrupts masked.
    fn abyss_user_trap(report: &TrapReport, frame: &mut trap::TrapFrame);
    /// Defined by [`kernel_hooks!`]: the last word before `frame` returns
    /// to user mode, on every path but NMIs, double faults, and machine
    /// checks (pending signals, FreeBSD's `ast`). Interrupts masked, and
    /// masked again on return. Returns whether it rewrote the frame (which
    /// then needs a full restore).
    fn abyss_user_return(frame: &mut trap::TrapFrame) -> bool;
}

#[cfg(target_os = "none")]
/// Wraps a value that is only touched on the boot CPU before SMP, or under
/// its own discipline documented at each use.
#[repr(transparent)]
pub(crate) struct Racy<T>(core::cell::UnsafeCell<T>);

#[cfg(target_os = "none")]
// SAFETY: every `Racy` documents at its use why its accesses do not race
// (the one use, `cpu::CPU0`, is touched only by the CPU whose `TPIDR_EL1`
// points at it). The impl has no `T: Send` bound: the type is private to
// this crate, and that use holds nothing that would need one checked.
unsafe impl<T> Sync for Racy<T> {}

#[cfg(target_os = "none")]
impl<T> Racy<T> {
    pub(crate) const fn new(v: T) -> Self {
        Self(core::cell::UnsafeCell::new(v))
    }

    pub(crate) fn get(&self) -> *mut T {
        self.0.get()
    }
}

/// The `arch/hal` hooks.
#[cfg(target_os = "none")]
mod hal_hooks {
    const _: hal::IrqDisableFn = abyss_hal_irq_disable;
    const _: hal::IrqEnableFn = abyss_hal_irq_enable;
    const _: hal::IrqMaskFn = abyss_hal_irq_mask;
    const _: hal::CpuIdFn = abyss_hal_cpu_id;
    const _: hal::ContextInitFn = abyss_hal_context_init;
    const _: hal::CpuLocalFn = abyss_hal_cpu_local;
    const _: hal::SetCpuLocalFn = abyss_hal_set_cpu_local;
    const _: hal::WaitForInterruptFn = abyss_hal_wait_for_interrupt;
    const _: hal::CurrentThreadFn = abyss_hal_current_thread;
    const _: hal::CriticalEnterFn = abyss_hal_critical_enter;
    const _: hal::CriticalExitFn = abyss_hal_critical_exit;
    const _: hal::CriticalDepthFn = abyss_hal_critical_depth;
    const _: hal::OwePreemptFn = abyss_hal_owe_preempt;
    const _: hal::PreemptOwedFn = abyss_hal_preempt_owed;
    const _: hal::InterruptNestFn = abyss_hal_interrupt_nest;
    const _: hal::SetCurrentThreadFn = abyss_hal_set_current_thread;
    const _: hal::FpuSizeFn = abyss_hal_fpu_size;
    const _: hal::FpuAreaFn = abyss_hal_fpu_init;
    const _: hal::FpuAreaFn = abyss_hal_fpu_save;
    const _: hal::FpuRestoreFn = abyss_hal_fpu_restore;
    const _: hal::FpuTsFn = abyss_hal_fpu_ts;
    const _: hal::CryptoAvailableFn = abyss_hal_crypto_available;
    const _: hal::SetU64Fn = abyss_hal_set_kernel_stack;
    const _: hal::GetU64Fn = abyss_hal_user_tls;
    const _: hal::SetU64Fn = abyss_hal_set_user_tls;
    const _: hal::GetU64Fn = abyss_hal_user_tls2;
    const _: hal::SetU64Fn = abyss_hal_set_user_tls2;

    #[unsafe(no_mangle)]
    fn abyss_hal_irq_disable() -> bool {
        crate::cpu::save_disable_interrupts()
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_irq_mask() {
        crate::cpu::disable_interrupts();
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_irq_enable() {
        crate::cpu::enable_interrupts();
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_cpu_id() -> u32 {
        crate::cpu_id()
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_context_init(
        c: &mut hal::Context,
        stack_top: u64,
        entry: hal::ThreadEntry,
        arg: usize,
    ) {
        crate::context::init(c.words_mut(), stack_top, entry, arg);
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_cpu_local() -> *mut () {
        crate::cpu::cpu_local()
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_set_cpu_local(p: *mut ()) {
        crate::cpu::set_cpu_local(p);
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_current_thread() -> *const () {
        crate::cpu::current_thread()
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_critical_enter() {
        crate::cpu::critical_enter();
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_critical_exit() -> bool {
        crate::cpu::critical_exit()
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_critical_depth() -> u32 {
        crate::cpu::critical_depth()
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_owe_preempt(owed: bool) {
        crate::cpu::owe_preempt(owed);
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_preempt_owed() -> bool {
        crate::cpu::preempt_owed()
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_interrupt_nest(delta: i32) -> u32 {
        crate::cpu::interrupt_nest(delta)
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_set_current_thread(p: *const ()) {
        // SAFETY: the hook is reached only through
        // `hal::set_current_thread`, an `unsafe fn` whose contract is
        // the one this function asks for.
        unsafe { crate::cpu::set_current_thread(p) };
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_wait_for_interrupt() {
        crate::cpu::wait_for_interrupt();
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_fpu_size() -> usize {
        crate::fpu::area_size()
    }

    /// # Safety
    ///
    /// See `hal::fpu::init`.
    #[unsafe(no_mangle)]
    unsafe fn abyss_hal_fpu_init(area: *mut u8) {
        // SAFETY: the hal's contract is the arch function's.
        unsafe { crate::fpu::init_area(area) }
    }

    /// # Safety
    ///
    /// See `hal::fpu::save`.
    #[unsafe(no_mangle)]
    unsafe fn abyss_hal_fpu_save(area: *mut u8) {
        // SAFETY: as above.
        unsafe { crate::fpu::save(area) }
    }

    /// # Safety
    ///
    /// See `hal::fpu::restore`.
    #[unsafe(no_mangle)]
    unsafe fn abyss_hal_fpu_restore(area: *const u8) {
        // SAFETY: as above.
        unsafe { crate::fpu::restore(area) }
    }

    /// arm64 keeps its registers loaded (`hal::fpu::LAZY` is false).
    #[unsafe(no_mangle)]
    fn abyss_hal_fpu_ts(_on: bool) {}

    #[unsafe(no_mangle)]
    fn abyss_hal_crypto_available() -> bool {
        crate::crypto::available()
    }

    /// # Safety
    ///
    /// See `hal::user::set_kernel_stack`.
    #[unsafe(no_mangle)]
    unsafe fn abyss_hal_set_kernel_stack(top: u64) {
        let _ = top;
    }

    #[unsafe(no_mangle)]
    fn abyss_hal_user_tls() -> u64 {
        crate::user::tls()
    }

    /// # Safety
    ///
    /// See `hal::user::set_tls`.
    #[unsafe(no_mangle)]
    unsafe fn abyss_hal_set_user_tls(v: u64) {
        // SAFETY: the hal's contract is the arch function's.
        unsafe { crate::user::set_tls(v) }
    }
    /// # Safety
    ///
    /// See `hal::user::load_debug`: `words` points at `DEBUG_WORDS` words.
    #[unsafe(no_mangle)]
    unsafe fn abyss_hal_load_debug(words: *const u64) {
        // SAFETY: the hal's contract is the arch function's.
        unsafe { crate::user::load_debug(&*words.cast::<[u64; 65]>()) }
    }

    /// # Safety
    ///
    /// See `hal::user::clear_debug`.
    #[unsafe(no_mangle)]
    unsafe fn abyss_hal_clear_debug() {
        // SAFETY: the hal's contract is the arch function's.
        unsafe { crate::user::clear_debug() }
    }
    #[unsafe(no_mangle)]
    fn abyss_hal_user_tls2() -> u64 {
        crate::user::tls2()
    }

    /// # Safety
    ///
    /// See `hal::user::set_tls2`.
    #[unsafe(no_mangle)]
    unsafe fn abyss_hal_set_user_tls2(v: u64) {
        // SAFETY: the hal's contract is the arch function's.
        unsafe { crate::user::set_tls2(v) }
    }
}
