// SPDX-License-Identifier: BSD-2-Clause
//! The local APIC (x2APIC through MSRs, or xAPIC through MMIO), its timer,
//! and the I/O APICs.
//!
//! Vector plan: 0x20–0x2f unused (legacy PIC range, masked), 0x30–0xef
//! device interrupts, 0xf0 local timer, 0xf1–0xfd IPIs, 0xfe APIC error,
//! 0xff spurious.
//!
//! Behavior reference: sys/x86/x86/local_apic.c, sys/x86/x86/io_apic.c
//! (Intel SDM Vol. 3A ch. 11 for the registers).

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::cpu::{self, outb, rdmsr, wrmsr};

/// The local timer's vector.
pub const TIMER_VECTOR: u8 = 0xf0;
/// The first IPI vector.
pub const IPI_BASE: u8 = 0xf1;
/// The APIC error vector.
pub const ERROR_VECTOR: u8 = 0xfe;
/// The spurious-interrupt vector.
pub const SPURIOUS_VECTOR: u8 = 0xff;

const MSR_APIC_BASE: u32 = 0x1b;
const MSR_TSC_DEADLINE: u32 = 0x6e0;
const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_X2APIC: u64 = 1 << 10;

// Register offsets (xAPIC MMIO; x2APIC MSR = 0x800 + offset / 16).
const REG_ID: u32 = 0x20;
const REG_TPR: u32 = 0x80;
const REG_EOI: u32 = 0xb0;
const REG_SVR: u32 = 0xf0;
const REG_ESR: u32 = 0x280;
const REG_ICR_LOW: u32 = 0x300;
const REG_ICR_HIGH: u32 = 0x310;
const REG_LVT_TIMER: u32 = 0x320;
const REG_LVT_LINT0: u32 = 0x350;
const REG_LVT_LINT1: u32 = 0x360;
const REG_LVT_ERROR: u32 = 0x370;
const REG_TIMER_INITIAL: u32 = 0x380;
const REG_TIMER_CURRENT: u32 = 0x390;
const REG_TIMER_DIVIDE: u32 = 0x3e0;

const LVT_MASKED: u32 = 1 << 16;
const LVT_TSC_DEADLINE: u32 = 0b10 << 17;

/// How the local APIC is reached. Set once on the boot CPU.
static X2APIC: AtomicBool = AtomicBool::new(false);
/// The xAPIC register window (a kernel virtual address), when not x2APIC.
static XAPIC_BASE: AtomicU64 = AtomicU64::new(0);
static TSC_DEADLINE: AtomicBool = AtomicBool::new(false);
/// Local timer ticks per TSC tick, scaled by 2^32, for one-shot mode.
static TIMER_PER_TSC: AtomicU64 = AtomicU64::new(0);

/// Which register interface is in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// MSR access, 32-bit IDs.
    X2Apic,
    /// MMIO access, 8-bit IDs.
    XApic,
}

/// Whether the CPU supports x2APIC mode.
#[must_use]
pub fn x2apic_supported() -> bool {
    core::arch::x86_64::__cpuid(1).ecx & (1 << 21) != 0
}

/// Whether the local timer supports TSC-deadline mode.
#[must_use]
pub fn tsc_deadline_supported() -> bool {
    core::arch::x86_64::__cpuid(1).ecx & (1 << 24) != 0
}

/// The physical address of the xAPIC window, from `IA32_APIC_BASE`.
#[must_use]
pub fn xapic_phys() -> u64 {
    // SAFETY: the MSR exists on every x86_64 CPU.
    unsafe { rdmsr(MSR_APIC_BASE) & 0x000f_ffff_ffff_f000 }
}

/// Chooses the register interface for every CPU. `xapic_va` maps the
/// xAPIC window and is used only if x2APIC is unavailable.
///
/// The safe functions of this module read and write the registers through
/// what this chose: none of them may be called before it.
///
/// # Panics
///
/// If the CPU has no x2APIC and `xapic_va` is `None` (or zero): there is
/// then no way to reach the registers. `None` is for a CPU with x2APIC.
///
/// # Safety
///
/// Call once on the boot CPU before any other function here; `xapic_va`
/// must map [`xapic_phys`] uncached for the kernel's lifetime.
pub unsafe fn init(xapic_va: Option<u64>) -> Mode {
    if x2apic_supported() {
        X2APIC.store(true, Ordering::Relaxed);
        TSC_DEADLINE.store(tsc_deadline_supported(), Ordering::Relaxed);
        Mode::X2Apic
    } else {
        let base = xapic_va.unwrap_or(0);
        // Boot-time configuration, not input: without a window every
        // register access below would go to the addresses near zero.
        assert!(base != 0, "apic: no x2APIC and no xAPIC window");
        XAPIC_BASE.store(base, Ordering::Relaxed);
        TSC_DEADLINE.store(tsc_deadline_supported(), Ordering::Relaxed);
        Mode::XApic
    }
}

fn x2apic() -> bool {
    // Relaxed: written once before other CPUs or interrupts exist.
    X2APIC.load(Ordering::Relaxed)
}

fn read(reg: u32) -> u32 {
    if x2apic() {
        // SAFETY: x2APIC mode is enabled on this CPU (`init_cpu`), so the
        // register MSRs exist; reads have no side effects here.
        let v = unsafe { rdmsr(0x800 + reg / 16) };
        // The registers are 32 bits wide (the ICR is not read here).
        u32::try_from(v & 0xffff_ffff).unwrap_or(0)
    } else {
        let p = (XAPIC_BASE.load(Ordering::Relaxed) + u64::from(reg)) as *const u32;
        // SAFETY: the window maps the xAPIC registers uncached: `init`
        // stored it, and refuses to go on without one in this mode. Its
        // contract has it called before anything here.
        unsafe { p.read_volatile() }
    }
}

fn write(reg: u32, v: u32) {
    if x2apic() {
        // SAFETY: as in `read`.
        unsafe { wrmsr(0x800 + reg / 16, u64::from(v)) };
    } else {
        let p = (XAPIC_BASE.load(Ordering::Relaxed) + u64::from(reg)) as *mut u32;
        // SAFETY: as in `read`.
        unsafe { p.write_volatile(v) };
    }
}

/// Enables and configures this CPU's local APIC: software enable with the
/// spurious vector, everything masked except the error interrupt.
///
/// # Safety
///
/// Call once per CPU, after [`init`], with interrupts masked.
pub unsafe fn init_cpu() {
    // SAFETY: enabling the APIC (and x2APIC mode when chosen) is what the
    // caller asked for; the base address stays as firmware set it.
    unsafe {
        let mut base = rdmsr(MSR_APIC_BASE) | APIC_BASE_ENABLE;
        if x2apic() {
            base |= APIC_BASE_X2APIC;
        }
        wrmsr(MSR_APIC_BASE, base);
    }
    write(REG_TPR, 0);
    write(REG_LVT_TIMER, LVT_MASKED | u32::from(TIMER_VECTOR));
    write(REG_LVT_LINT0, LVT_MASKED);
    write(REG_LVT_LINT1, LVT_MASKED);
    write(REG_LVT_ERROR, u32::from(ERROR_VECTOR));
    // Clear stale errors (the ESR is write-then-read).
    write(REG_ESR, 0);
    write(REG_ESR, 0);
    write(REG_SVR, 0x100 | u32::from(SPURIOUS_VECTOR));
    eoi();
}

/// This CPU's APIC ID.
#[must_use]
pub fn id() -> u32 {
    let v = read(REG_ID);
    if x2apic() { v } else { v >> 24 }
}

/// Signals the end of the interrupt being serviced.
pub fn eoi() {
    write(REG_EOI, 0);
}

/// Reads the ICR low half (for measuring register access cost).
pub fn probe_read() -> u32 {
    read(REG_ICR_LOW)
}

/// Writes the task priority (0, its normal value) (for measuring register
/// access cost).
pub fn probe_write() {
    write(REG_TPR, 0);
}

/// Sends a fixed IPI with `vector` to the CPU with APIC ID `dest`.
pub fn send_ipi(dest: u32, vector: u8) {
    send_icr(dest, u32::from(vector));
}

/// Sends `vector` to every CPU but this one (the "all excluding self"
/// shorthand: one register write instead of one per CPU).
pub fn send_ipi_all_but_self(vector: u8) {
    send_icr(0, u32::from(vector) | (0b11 << 18));
}

/// Sends an NMI to the CPU with APIC ID `dest` (FreeBSD's
/// `lapic_ipi_vectored` with `APIC_DELMODE_NMI`).
pub fn send_nmi(dest: u32) {
    send_icr(dest, 0b100 << 8);
}

/// Sends INIT to `dest` (SMP start-up).
///
/// # Safety
/// INIT resets the CPU it reaches: `dest` must be a CPU that is not
/// running kernel code yet (the start-up of the other processors).
pub unsafe fn send_init(dest: u32) {
    // INIT, level assert, edge.
    send_icr(dest, 0x0000_4500);
}

/// Sends a start-up IPI pointing at real-mode page `page` (SMP start-up).
///
/// # Safety
/// The CPU starts executing at `page << 12` in real mode: `dest` must be
/// a CPU [`send_init`] reset that is not running kernel code, and `page`
/// the page that holds the start-up trampoline, complete and mapped for
/// that CPU's first instructions.
pub unsafe fn send_startup(dest: u32, page: u8) {
    send_icr(dest, 0x0000_4600 | u32::from(page));
}

fn send_icr(dest: u32, low: u32) {
    if x2apic() {
        // Writing an x2APIC register does not serialize: without the
        // fences the interrupt can reach its target before what the
        // sender stored for it is visible there (FreeBSD's
        // `lapic_write_icr`, `lapic_write32`; the Intel manual, volume
        // 3, "x2APIC register access").
        // SAFETY: fences have no operands and no effect but ordering.
        unsafe { core::arch::asm!("mfence", "lfence", options(nostack)) };
        // SAFETY: x2APIC mode; the ICR is one 64-bit MSR.
        unsafe { wrmsr(0x830, (u64::from(dest) << 32) | u64::from(low)) };
    } else {
        // The ICR is two registers, the destination and then the command.
        // An interrupt between them that sends an IPI of its own leaves
        // its destination there, and this one goes to the wrong CPU
        // (FreeBSD's `lapic_write_icr` masks interrupts too).
        let enabled = cpu::save_disable_interrupts();
        // Wait for an earlier IPI to leave (bit 12, send pending) before
        // reusing the register, rather than after each send: under a
        // hypervisor every access is an exit, and delivery is usually done.
        while read(REG_ICR_LOW) & (1 << 12) != 0 {
            core::hint::spin_loop();
        }
        // A destination shorthand ignores the high half.
        if low & (0b11 << 18) == 0 {
            write(REG_ICR_HIGH, dest << 24);
        }
        #[cfg(feature = "ktest")]
        icr_gap::run();
        write(REG_ICR_LOW, low);
        if enabled {
            cpu::enable_interrupts();
        }
    }
}

/// A test's hook between the xAPIC ICR's two writes, to force whatever
/// could come between them.
#[cfg(feature = "ktest")]
pub mod icr_gap {
    use core::sync::atomic::{AtomicPtr, Ordering};

    static HOOK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

    /// Sets or clears the hook.
    pub fn set(hook: Option<fn()>) {
        let p = hook.map_or(core::ptr::null_mut(), |f| f as *mut ());
        HOOK.store(p, Ordering::Release);
    }

    pub(super) fn run() {
        let p = HOOK.load(Ordering::Acquire);
        if !p.is_null() {
            // SAFETY: only `set` stores here, a `fn()`.
            let f: fn() = unsafe { core::mem::transmute::<*mut (), fn()>(p) };
            f();
        }
    }

    /// Whether IPIs go through the xAPIC's two registers.
    #[must_use]
    pub fn reachable() -> bool {
        !super::x2apic()
    }
}

/// Calibrates the local timer against the TSC for one-shot mode: `wait`
/// must busy-wait a known interval and return the TSC ticks it took.
///
/// # Safety
///
/// Call on the boot CPU after [`init_cpu`], with interrupts masked.
pub unsafe fn calibrate_timer(wait: impl FnOnce() -> u64) {
    if TSC_DEADLINE.load(Ordering::Relaxed) {
        return;
    }
    write(REG_TIMER_DIVIDE, 0b1011); // divide by 1
    write(REG_LVT_TIMER, LVT_MASKED | u32::from(TIMER_VECTOR));
    write(REG_TIMER_INITIAL, u32::MAX);
    let tsc = wait();
    let elapsed = u64::from(u32::MAX - read(REG_TIMER_CURRENT));
    write(REG_TIMER_INITIAL, 0);
    if let Some(ratio) = (elapsed << 32).checked_div(tsc) {
        TIMER_PER_TSC.store(ratio, Ordering::Relaxed);
    }
}

/// Puts this CPU's timer in its working mode (TSC-deadline, or one-shot
/// counting at divide-by-1), so arming it is then a single register write.
/// Call once per CPU after [`calibrate_timer`] ran on the boot CPU.
pub fn configure_timer() {
    if TSC_DEADLINE.load(Ordering::Relaxed) {
        write(REG_LVT_TIMER, LVT_TSC_DEADLINE | u32::from(TIMER_VECTOR));
    } else {
        write(REG_TIMER_INITIAL, 0);
        write(REG_TIMER_DIVIDE, 0b1011);
        write(REG_LVT_TIMER, u32::from(TIMER_VECTOR));
    }
}

/// The local timer's rate in Hz, for a TSC of `tsc_hz`: the TSC's own in
/// TSC-deadline mode, else the calibrated count rate at divide-by-1.
#[must_use]
pub fn timer_frequency(tsc_hz: u64) -> u64 {
    if TSC_DEADLINE.load(Ordering::Relaxed) {
        return tsc_hz;
    }
    let f = (u128::from(tsc_hz) * u128::from(TIMER_PER_TSC.load(Ordering::Relaxed))) >> 32;
    u64::try_from(f).unwrap_or(u64::MAX)
}

/// Whether the timer uses TSC-deadline mode.
#[must_use]
pub fn uses_tsc_deadline() -> bool {
    TSC_DEADLINE.load(Ordering::Relaxed)
}

/// Arms this CPU's timer to fire once at TSC value `deadline` (at once if
/// it has passed). One register write (each is a VM exit under a
/// hypervisor); [`configure_timer`] set the mode.
pub fn set_deadline(deadline: u64) {
    if TSC_DEADLINE.load(Ordering::Relaxed) {
        // SAFETY: TSC-deadline mode is supported and selected
        // (`configure_timer`); this MSR write arms the timer.
        unsafe { wrmsr(MSR_TSC_DEADLINE, deadline.max(1)) };
    } else {
        let now = cpu::timestamp();
        let delta = deadline.saturating_sub(now).max(1);
        let ticks = (u128::from(delta) * u128::from(TIMER_PER_TSC.load(Ordering::Relaxed))) >> 32;
        let ticks = u32::try_from(ticks).unwrap_or(u32::MAX).max(1);
        write(REG_TIMER_INITIAL, ticks);
    }
}

/// Disarms this CPU's timer.
pub fn cancel_deadline() {
    if TSC_DEADLINE.load(Ordering::Relaxed) {
        // SAFETY: writing 0 disarms the deadline.
        unsafe { wrmsr(MSR_TSC_DEADLINE, 0) };
    } else {
        write(REG_TIMER_INITIAL, 0);
    }
}

/// Masks the legacy 8259 PICs, which firmware may have left programmed.
pub fn mask_legacy_pics() {
    // SAFETY: writing the interrupt mask registers of both PICs only masks
    // their inputs.
    unsafe {
        outb(0x21, 0xff);
        outb(0xa1, 0xff);
    }
}

/// An I/O APIC.
#[derive(Debug)]
pub struct IoApic {
    base: u64,
    /// The first global system interrupt it handles.
    pub gsi_base: u32,
    /// How many inputs it has.
    pub inputs: u32,
}

impl IoApic {
    /// The I/O APIC whose registers are mapped at `va`.
    ///
    /// # Safety
    ///
    /// `va` must map an I/O APIC's register window uncached for the
    /// kernel's lifetime, and nothing else may use it.
    pub unsafe fn new(va: u64, gsi_base: u32) -> Self {
        let mut io = Self {
            base: va,
            gsi_base,
            inputs: 0,
        };
        io.inputs = ((io.read(1) >> 16) & 0xff) + 1;
        io
    }

    fn read(&self, reg: u32) -> u32 {
        // SAFETY: the window is ours (`new`): select, then read.
        unsafe {
            (self.base as *mut u32).write_volatile(reg);
            ((self.base + 0x10) as *const u32).read_volatile()
        }
    }

    fn write(&self, reg: u32, v: u32) {
        // SAFETY: as in `read`.
        unsafe {
            (self.base as *mut u32).write_volatile(reg);
            ((self.base + 0x10) as *mut u32).write_volatile(v);
        }
    }

    /// Masks every input.
    pub fn mask_all(&self) {
        for i in 0..self.inputs {
            self.write(0x10 + 2 * i, LVT_MASKED);
            self.write(0x11 + 2 * i, 0);
        }
    }

    /// Routes input `pin` to `vector` on APIC `dest`, masked or not.
    pub fn route(
        &self,
        pin: u32,
        vector: u8,
        dest: u32,
        level: bool,
        active_low: bool,
        masked: bool,
    ) {
        let mut low = u32::from(vector);
        if active_low {
            low |= 1 << 13;
        }
        if level {
            low |= 1 << 15;
        }
        if masked {
            low |= LVT_MASKED;
        }
        self.write(0x11 + 2 * pin, dest << 24);
        self.write(0x10 + 2 * pin, low);
    }

    /// Masks or unmasks input `pin`, keeping its routing.
    pub fn set_masked(&self, pin: u32, masked: bool) {
        let low = self.read(0x10 + 2 * pin);
        let low = if masked {
            low | LVT_MASKED
        } else {
            low & !LVT_MASKED
        };
        self.write(0x10 + 2 * pin, low);
    }
}
