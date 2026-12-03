// SPDX-License-Identifier: BSD-2-Clause
//! Bringing up the other CPUs, and cross-CPU TLB shootdowns.
//!
//! CPUs come from the MADT (enabled local APIC / x2APIC / GICC entries).
//! Each gets a logical number in start-up order, which is FreeBSD's: the
//! MADT's on arm64, APIC ID order on amd64
//! ([`acpi_tables::cpu_order`]), a kernel stack, and its
//! arch per-CPU block; it then initializes its interrupt controller and
//! becomes an idle thread in the scheduler.
//!
//! Behavior reference: sys/x86/x86/mp_x86.c, sys/arm64/arm64/mp_machdep.c,
//! sys/x86/x86/mp_x86.c (smp_targeted_tlb_shootdown).

use alloc::alloc::{Layout, alloc_zeroed};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use sched::PreemptGuard;

use acpi_tables::madt::HwId;
use addr::VirtAddr;
use hal::{CpuId, MAX_CPUS};

use crate::arch;
use crate::mm::kstack::KernelStack;

/// How long to wait for a started CPU to check in.
const START_TIMEOUT_NS: u64 = 1_000_000_000;

/// Set by each started CPU once it is running the scheduler.
static ONLINE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// A zeroed `T` on the heap, leaked: for per-CPU blocks too large to
/// build on a kernel stack.
///
/// # Safety
///
/// `T` is not zero-sized, and all-zero bytes are a valid value of it.
unsafe fn leak_zeroed<T>() -> &'static mut T {
    let layout = Layout::new::<T>();
    // SAFETY: `T` is not zero-sized (the caller's contract).
    let p = unsafe { alloc_zeroed(layout) }.cast::<T>();
    assert!(!p.is_null(), "out of memory for a per-CPU block");
    // SAFETY: freshly allocated, never freed, and zeroed, which is a
    // value of `T` by the caller's contract.
    unsafe { &mut *p }
}

/// Starts every other enabled CPU. Returns how many CPUs are online.
pub(crate) fn start_cpus() -> usize {
    // The boot CPU takes part in shootdowns like the rest.
    ONLINE[CpuId::BOOT.index()].store(true, Ordering::Release);
    let madt = crate::acpi::find(*b"APIC").and_then(|t| acpi_tables::madt::parse(&t).ok());
    let Some(madt) = madt else {
        kprintln!("smp: no MADT; running on one CPU");
        return 1;
    };
    let boot = crate::intc::hw_id(CpuId::BOOT);
    let mut next = 1u32;
    let mut failed = 0;
    let ids: Vec<u64> = madt
        .cpus()
        .filter(|c| c.enabled)
        .filter_map(|c| match c.hw_id {
            HwId::Apic(id) => Some(u64::from(id)),
            HwId::Mpidr(m) => Some(m),
            HwId::GicCpuInterface(_) => None,
        })
        .collect();
    for hw in in_number_order(ids, boot) {
        if Some(hw) == boot {
            continue;
        }
        if next as usize >= MAX_CPUS {
            kprintln!("smp: more than {MAX_CPUS} CPUs; ignoring the rest");
            break;
        }
        match start(CpuId(next), hw) {
            Started::Online => next += 1,
            // It never ran: its number and the trampoline are free.
            Started::Not => failed += 1,
            Started::Lost => {
                // It was started and may still come up, as `next`, on the
                // stack and with the per-CPU block it was given: neither
                // that number nor (on x86) the one trampoline page, whose
                // stack and argument it may not have read yet, can go to
                // another CPU. A hole in the numbers is not possible
                // either (the scheduler counts CPUs as they join), so
                // the rest stay off. (FreeBSD's `start_all_aps` panics
                // here: "AP #%d (PHY# %d) failed!".)
                failed += 1;
                kprintln!("smp: not starting the CPUs after it");
                break;
            }
        }
    }
    let online = sched::online_cpus();
    // A CPU that failed to check in might still come up and take a
    // broadcast it is not counted for.
    BROADCAST.store(failed == 0, Ordering::Release);
    kprintln!(
        "smp: {online} CPUs online{}",
        if failed > 0 {
            " (some failed to start)"
        } else {
            ""
        }
    );
    online
}

/// The MADT's CPUs (`ids`, their hardware IDs, with the boot CPU's, `boot`,
/// among them) in the order FreeBSD numbers them: on amd64 by APIC ID.
#[cfg(target_arch = "x86_64")]
fn in_number_order(ids: Vec<u64>, boot: Option<u64>) -> Vec<u64> {
    let Some(boot) = boot.and_then(|b| u32::try_from(b).ok()) else {
        return ids;
    };
    let mut apic: Vec<u32> = ids.iter().filter_map(|&i| u32::try_from(i).ok()).collect();
    let (core_shift, package_shift) = crate::topology::apic_shifts();
    acpi_tables::cpu_order::freebsd_amd64_order(&mut apic, boot, core_shift, package_shift);
    apic.into_iter().map(u64::from).collect()
}

/// As FreeBSD/arm64 numbers them: in the MADT's order.
#[cfg(target_arch = "aarch64")]
fn in_number_order(ids: Vec<u64>, _boot: Option<u64>) -> Vec<u64> {
    ids
}

/// How [`start`] went.
enum Started {
    /// Checked in and in the scheduler.
    Online,
    /// The start itself failed: the CPU runs none of our code.
    Not,
    /// Started, but it did not check in in time; it may yet.
    Lost,
}

/// Starts one CPU as logical `cpu`; waits until it is up.
fn start(cpu: CpuId, hw: u64) -> Started {
    let stack = KernelStack::new(crate::threads::STACK_PAGES).expect("AP stack");
    let top = stack.top().get();
    // The stack becomes the CPU's idle thread stack for good.
    core::mem::forget(stack);
    crate::intc::set_hw_id(cpu, hw);
    if !arch_start(cpu, hw, top) {
        kprintln!("smp: cpu{} (id {hw:#x}) did not start", cpu.0);
        return Started::Not;
    }
    let deadline = crate::time::now_ns() + START_TIMEOUT_NS;
    // Checked in, then joined the scheduler (which publishes it).
    while !ONLINE[cpu.index()].load(Ordering::Acquire) || sched::online_cpus() <= cpu.index() {
        if crate::time::now_ns() > deadline {
            kprintln!("smp: cpu{} (id {hw:#x}) did not check in", cpu.0);
            return Started::Lost;
        }
        core::hint::spin_loop();
    }
    Started::Online
}

/// The first kernel code on a started CPU (from the arch AP entry).
pub(crate) fn ap_main(_arg: usize) -> ! {
    let cpu = hal::cpu_id();
    crate::intc::init_ap(cpu);
    crate::time::init_cpu();
    crate::prof::start_cpu();
    crate::statclock::start_cpu();
    crate::threads::init_fpu(false);
    arch::user::init_cpu();
    crate::topology::record_this_cpu(cpu);
    ONLINE[cpu.index()].store(true, Ordering::Release);
    // SAFETY: a started CPU arrives here once, with interrupts masked
    // since its first instruction, on the stack its start-up leaked for
    // it, and has no scheduler block yet.
    unsafe { sched::run_idle() }
}

#[cfg(target_arch = "x86_64")]
fn arch_start(cpu: CpuId, hw: u64, stack_top: u64) -> bool {
    use arch::smp;

    /// The trampoline page and four table pages, below 1 MiB.
    static LOW: sync::Once<addr::PhysAddr> = sync::Once::new();
    if LOW.get().is_none() {
        let Some(low) = crate::mm::low_pages(5) else {
            kprintln!("smp: no free memory below 1 MiB for the trampoline");
            return false;
        };
        prepare_trampoline(low);
        let _ = LOW.set(low);
    }
    let low = *LOW.get().expect("set above");
    let page = bootproto::layout::dmap(low).expect("low memory in the DMAP");
    // SAFETY: the per-CPU block is large, and made of integers, raw
    // pointers and arrays of them, of which all zeros are values.
    let block = unsafe { leak_zeroed::<arch::CpuBlock>() };
    let start = Box::leak(Box::new(smp::ApStart {
        cpu: cpu.0,
        block,
        arg: 0,
    }));
    let put = |off: usize, v: u64| {
        // SAFETY: the trampoline page is ours (reserved low memory, in the
        // DMAP); `off` is within its data area. No started CPU can still
        // read it: every earlier one checked in (it runs on its own stack,
        // past the trampoline) or was never sent a startup message, since
        // `start_cpus` starts no CPU after one that was lost.
        unsafe { ((page.get() + off as u64) as *mut u64).write_volatile(v) };
    };
    put(smp::DATA_STACK, stack_top);
    put(smp::DATA_ARG, core::ptr::from_mut(start) as u64);

    let apic = u32::try_from(hw).unwrap_or(u32::MAX);
    let vector = u8::try_from(low.get() >> 12).unwrap_or(0);
    // SAFETY: `apic` is a CPU this start-up has not started yet (it runs
    // no kernel code), and `vector` names the page the trampoline was
    // copied to above, identity mapped for the CPU's first instructions.
    unsafe {
        arch::apic::send_init(apic);
        crate::time::spin_ns(10_000_000);
        arch::apic::send_startup(apic, vector);
        crate::time::spin_ns(200_000);
        arch::apic::send_startup(apic, vector);
    }
    true
}

/// Copies the trampoline to `low` and builds its temporary page table
/// (the trampoline page identity mapped, plus the kernel's upper half) in
/// the four pages after it.
#[cfg(target_arch = "x86_64")]
fn prepare_trampoline(low: addr::PhysAddr) {
    use arch::smp;
    let dmap = |pa: addr::PhysAddr| bootproto::layout::dmap(pa).expect("low memory").get();
    let page = dmap(low);
    let code = smp::trampoline();
    assert!(code.len() <= smp::DATA_GDT, "trampoline overlaps its data");
    // SAFETY: the five low pages are reserved for us and mapped in the
    // DMAP; we are the only CPU touching them until the SIPI.
    unsafe {
        core::ptr::write_bytes(page as *mut u8, 0, 5 * 4096);
        core::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
        let w64 = |off: usize, v: u64| ((page + off as u64) as *mut u64).write_volatile(v);
        let w32 = |off: usize, v: u32| ((page + off as u64) as *mut u32).write_unaligned(v);
        for (i, d) in smp::TRAMPOLINE_GDT.iter().enumerate() {
            w64(smp::DATA_GDT + 8 * i, *d);
        }
        let base = u32::try_from(low.get()).expect("low memory");
        // GDT pointer: 16-bit limit, 32-bit base.
        ((page + smp::DATA_GDT_PTR as u64) as *mut u16).write_volatile(31);
        w32(
            smp::DATA_GDT_PTR + 2,
            base + u32::try_from(smp::DATA_GDT).expect("small offset"),
        );
        for (operand, target) in smp::jump_patches() {
            w32(operand, base + u32::try_from(target).expect("small offset"));
        }

        // Tables: PML4 at +1 page, then PDPT, PD, PT.
        let table = |i: u64| low + i * 4096;
        let pml4 = dmap(table(1)) as *mut u64;
        let kernel = dmap(crate::mm::kernel_root()) as *const u64;
        for i in 256..512 {
            pml4.add(i).write(kernel.add(i).read());
        }
        // Present | writable for the identity path; the trampoline page
        // itself is a 4 KiB leaf.
        let link = |pa: addr::PhysAddr| pa.get() | 0b11;
        let idx = |shift: u32| usize::try_from((low.get() >> shift) & 0x1ff).expect("index");
        pml4.add(idx(39)).write(link(table(2)));
        (dmap(table(2)) as *mut u64)
            .add(idx(30))
            .write(link(table(3)));
        (dmap(table(3)) as *mut u64)
            .add(idx(21))
            .write(link(table(4)));
        (dmap(table(4)) as *mut u64).add(idx(12)).write(link(low));

        w64(smp::DATA_TEMP_CR3, table(1).get());
        w64(smp::DATA_KERNEL_CR3, crate::mm::kernel_root().get());
        w64(smp::DATA_ENTRY, smp::abyss_ap_entry64 as *const () as u64);
    }
}

#[cfg(target_arch = "aarch64")]
fn arch_start(cpu: CpuId, hw: u64, stack_top: u64) -> bool {
    use arch::smp;
    static IDENTITY: sync::Once<addr::PhysAddr> = sync::Once::new();
    let info = crate::boot::info();
    if IDENTITY.get().is_none() {
        let _ = IDENTITY.set(crate::mm::identity_table(
            info.kernel.phys,
            info.kernel.size,
        ));
    }
    // SAFETY: the per-CPU block is not zero-sized, and is made of
    // integers and raw pointers, of which all zeros are values.
    let block = unsafe { leak_zeroed::<arch::cpu::CpuBlock>() };
    let start = Box::leak(Box::new(smp::ApStart {
        cpu: cpu.0,
        block,
        arg: 0,
    }));
    let boot = Box::leak(Box::new(smp::ApBoot {
        kernel_root: crate::mm::kernel_root().get(),
        identity_root: IDENTITY.get().expect("set above").get(),
        stack_top,
        arg: core::ptr::from_mut(start) as u64,
    }));
    let boot_va = core::ptr::from_mut(boot) as usize;
    // The CPU reads this with its caches off.
    arch::cache::clean_to_poc(boot_va, size_of::<smp::ApBoot>());
    let boot_pa =
        bootproto::layout::dmap_to_phys(VirtAddr::new(boot_va as u64)).expect("heap in the DMAP");
    let entry = info.kernel.phys.get() + (smp::entry_point() - info.kernel.virt.get());
    // SAFETY: `entry` is the physical address of the start-up entry point
    // in the loaded image, and `boot_pa` that of the leaked `ApBoot`
    // above, cleaned to the point of coherency.
    let r = unsafe { smp::psci_cpu_on(psci_conduit(), hw, entry, boot_pa.get()) };
    if r != 0 {
        kprintln!("smp: PSCI CPU_ON for {hw:#x} failed: {r}");
    }
    r == 0
}

/// The pending cross-call: a TLB range to flush (empty for a ping) and its
/// generation. Read-only for the targets, so every one reads the line
/// shared, without bouncing it among them.
#[repr(align(64))]
struct Call {
    busy: AtomicBool,
    va: AtomicU64,
    len: AtomicU64,
    generation: AtomicU64,
}

static CALL: Call = Call {
    busy: AtomicBool::new(false),
    va: AtomicU64::new(0),
    len: AtomicU64::new(0),
    generation: AtomicU64::new(0),
};

/// A target's answer: the generation of the last call it finished, on a
/// line of its own. A shared counter that every target decrements makes
/// them take turns on one line (a transfer each, tens of nanoseconds across
/// core complexes, times the CPUs); one line each lets them answer at once
/// and the initiator read the lines in turn (FreeBSD's `smp_tlb_done`).
#[repr(align(64))]
struct Ack(AtomicU64);

static ACKS: [Ack; hal::MAX_CPUS] = [const { Ack(AtomicU64::new(0)) }; hal::MAX_CPUS];

/// Whether a cross-call to every other CPU may use one broadcast IPI: true
/// once every CPU the firmware listed (and we could take) is online.
static BROADCAST: AtomicBool = AtomicBool::new(false);

/// Which CPUs a cross-call interrupts.
#[derive(Clone, Copy)]
enum Targets {
    AllOthers,
    One(CpuId),
    /// A set of CPUs, one bit each, never this one.
    Mask(u64),
}

/// Removes the stale kernel translations for `[va, va + len)` from every
/// CPU, this one included, and waits until the others have. Call with
/// interrupts enabled and no spin locks held: other initiators must be able
/// to interrupt the wait.
///
/// On aarch64 this CPU's TLBI instructions broadcast, so there is no call.
pub(crate) fn shootdown_kernel(va: VirtAddr, len: u64) {
    let pinned = sched::preempt_disable();
    crate::mm::flush_range(va, len);
    if cfg!(target_arch = "aarch64") || sched::online_cpus() <= 1 {
        return;
    }
    cross_call(&pinned, va, len, Targets::AllOthers);
}

/// Removes the translations for `[va, va + len)` from the CPUs in `mask`
/// (one bit per CPU; this CPU's is ignored): those a user address space is
/// loaded on. The caller flushes its own CPU under the same `pinned`.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))] // TLBI broadcasts there
pub(crate) fn shootdown_cpus(pinned: &PreemptGuard, va: VirtAddr, len: u64, mask: u64) {
    let mask = mask & !(1 << hal::cpu_id().0);
    if cfg!(target_arch = "aarch64") || mask == 0 {
        return;
    }
    cross_call(pinned, va, len, Targets::Mask(mask));
}

/// Interrupts `cpu` and waits until it has acknowledged (an IPI round
/// trip). Same calling rules as [`shootdown_kernel`].
#[cfg_attr(feature = "ktest", allow(dead_code))]
pub(crate) fn ping(cpu: CpuId) {
    let pinned = sched::preempt_disable();
    if cpu != hal::cpu_id() {
        cross_call(&pinned, VirtAddr::new(0), 0, Targets::One(cpu));
    }
}

/// Makes every CPU in `mask` (one bit each) execute a full memory
/// barrier, and waits until each has (`membarrier`'s
/// `smp_rendezvous_cpus`): the cross-call interrupt, whose handler
/// fences, and whose return synchronizes the instruction stream too
/// (`cpu_sync_core`). This CPU fences itself. Same calling rules as
/// [`shootdown_kernel`].
pub(crate) fn barrier_cpus(mask: u64) {
    // The CPU that fences itself is the one left out of the call.
    let pinned = sched::preempt_disable();
    core::sync::atomic::fence(Ordering::SeqCst);
    let others = mask & !(1 << hal::cpu_id().0);
    if others != 0 && sched::online_cpus() > 1 {
        cross_call(&pinned, VirtAddr::new(0), 0, Targets::Mask(others));
    }
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Sends the cross-call IPI to `targets`, asking each to flush
/// `[va, va + len)`, and waits for all to acknowledge.
///
/// With preemption held off (`pinned`), as FreeBSD's
/// `smp_targeted_tlb_shootdown` runs in a critical section, from before the
/// caller looks at which CPU it is on. A holder of the one call slot
/// switched out leaves every other initiator spinning for it, and one of a
/// better priority on its CPU never lets it back. One moved to another CPU
/// waits for that CPU's answer, which a call to all but itself never asks
/// for; and a caller moved between flushing its own CPU and leaving "this
/// one" out of the call leaves a CPU with the old translation.
fn cross_call(_pinned: &PreemptGuard, va: VirtAddr, len: u64, targets: Targets) {
    // With interrupts masked this CPU cannot answer another initiator's
    // call while it waits for CALL.busy: both stop forever.
    if !arch::cpu::interrupts_enabled() {
        sched::lock::report(format_args!("smp: cross-call with interrupts masked"));
    }
    while CALL
        .busy
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    CALL.va.store(va.get(), Ordering::Relaxed);
    CALL.len.store(len, Ordering::Relaxed);
    let me = hal::cpu_id();
    let selected = |c: CpuId| match targets {
        Targets::AllOthers => c != me,
        Targets::One(t) => c == t,
        Targets::Mask(m) => c != me && m & (1 << c.0) != 0,
    };
    let online = || {
        (0..sched::online_cpus())
            .filter_map(|i| u32::try_from(i).ok().map(CpuId))
            .filter(|&c| selected(c) && ONLINE[c.index()].load(Ordering::Acquire))
    };
    // The CPUs to wait for, one bit each. A ping or a one-CPU barrier is
    // the common case: no walk of the CPUs.
    let waiting = match targets {
        Targets::One(t) => u64::from(ONLINE[t.index()].load(Ordering::Acquire)) << t.0,
        _ => online().fold(0u64, |m, c| m | 1 << c.0),
    };
    // Release: the range is visible to targets before they see the new
    // generation (and the interrupt follows).
    let generation = CALL.generation.load(Ordering::Relaxed) + 1;
    CALL.generation.store(generation, Ordering::Release);
    #[cfg(target_arch = "x86_64")]
    if matches!(targets, Targets::AllOthers) && BROADCAST.load(Ordering::Acquire) {
        crate::intc::send_call_all_but_self();
    } else {
        online().for_each(crate::intc::send_call);
    }
    #[cfg(target_arch = "aarch64")]
    match targets {
        Targets::One(t) if waiting.is_power_of_two() => crate::intc::send_call(t),
        _ => online().for_each(crate::intc::send_call),
    }
    let mut left = waiting;
    while left != 0 {
        let c = left.trailing_zeros() as usize;
        if ACKS[c].0.load(Ordering::Acquire) == generation {
            left &= left - 1;
        } else {
            core::hint::spin_loop();
        }
    }
    CALL.busy.store(false, Ordering::Release);
}

/// Set by a panic: every other CPU stops at its next cross-call
/// interrupt (FreeBSD's `stop_cpus_hard`).
static STOPPING: AtomicBool = AtomicBool::new(false);
/// Whether a panic has asked the other CPUs to stop ([`stop_others`] has
/// run): the console's lock may be broken only then.
pub(crate) fn stopping() -> bool {
    STOPPING.load(Ordering::Acquire)
}

/// How many CPUs have stopped for a panic.
static STOPPED: AtomicU32 = AtomicU32::new(0);

/// Stops every other CPU, as FreeBSD's `panic` does with
/// `stop_cpus_hard`: each halts, interrupts masked, where the cross-call
/// interrupt finds it, so nothing goes on running (and patting a
/// watchdog) beside a panic. Waits up to `wait_ns` for them; returns how
/// many stopped of how many were asked. A CPU spinning with interrupts
/// masked does not stop; its wait for a lock panics in time, and halts.
/// Takes no lock and allocates nothing.
pub(crate) fn stop_others(wait_ns: u64) -> (u32, u32) {
    STOPPING.store(true, Ordering::Release);
    let me = hal::cpu_id();
    let mut asked = 0;
    for cpu in (0..sched::online_cpus()).filter_map(|i| u32::try_from(i).ok().map(CpuId)) {
        if cpu != me && ONLINE[cpu.index()].load(Ordering::Acquire) {
            crate::intc::send_call(cpu);
            asked += 1;
        }
    }
    let start = crate::time::now_ns();
    // Bounded by spins too: the clock reads 0 before it is set up.
    for _ in 0..1_000_000_000u64 {
        if STOPPED.load(Ordering::Acquire) >= asked
            || crate::time::now_ns().saturating_sub(start) > wait_ns
        {
            break;
        }
        core::hint::spin_loop();
    }
    (STOPPED.load(Ordering::Acquire), asked)
}

/// The cross-call IPI arrived: flush the range and acknowledge (or stop,
/// for a panic).
pub(crate) fn on_call_ipi() {
    if STOPPING.load(Ordering::Acquire) {
        STOPPED.fetch_add(1, Ordering::AcqRel);
        arch::cpu::halt_forever();
    }
    let generation = CALL.generation.load(Ordering::Acquire);
    let va = VirtAddr::new(CALL.va.load(Ordering::Acquire));
    let len = CALL.len.load(Ordering::Acquire);
    if len == 0 {
        // A full barrier for `membarrier`'s callers (and a ping), before
        // the answer.
        core::sync::atomic::fence(Ordering::SeqCst);
    }
    // The request is read; answer before invalidating, as FreeBSD's
    // `invlop_handler` does: this CPU runs nothing else until the handler
    // returns (interrupts are masked; only an NMI preempts it, and that
    // touches neither the range nor user tables), so the initiator may go
    // on while the flush finishes.
    ACKS[hal::cpu_id().index() % hal::MAX_CPUS]
        .0
        .store(generation, Ordering::Release);
    if len > 64 * 4096 {
        // A user range needs only the user entries gone.
        #[cfg(target_arch = "x86_64")]
        if va.get() < crate::mm::space::USER_END {
            arch::user::flush_user();
        } else {
            arch::mmu::flush_all();
        }
        #[cfg(target_arch = "aarch64")]
        arch::mmu::flush_all();
    } else if len > 0 {
        crate::mm::flush_range(va, len);
    }
}

/// How PSCI calls reach firmware: the FADT's `PSCI_USE_HVC`, else SMC.
#[cfg(target_arch = "aarch64")]
pub(crate) fn psci_conduit() -> arch::smp::Conduit {
    crate::acpi::find(*b"FACP")
        .and_then(|t| acpi_tables::fadt::parse(&t).ok())
        .and_then(|f| f.arm_boot_arch())
        .map_or(arch::smp::Conduit::Smc, |a| {
            if a.psci_use_hvc() {
                arch::smp::Conduit::Hvc
            } else {
                arch::smp::Conduit::Smc
            }
        })
}
