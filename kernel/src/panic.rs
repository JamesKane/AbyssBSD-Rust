// SPDX-License-Identifier: BSD-2-Clause
//! Panics and fatal traps: the other CPUs stopped, a report with a
//! symbolized backtrace, then a reboot after `kern.panic_reboot_wait_time`
//! (FreeBSD's `panic`, `shutdown_panic`, and `shutdown_reset`).

use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crate::arch;
use crate::symbols::Symbolized;

static PANICKING: AtomicBool = AtomicBool::new(false);
/// A dump is being written: a panic or fault now goes straight to the reset (docs/DUMP.md §5).
static DUMPING: AtomicBool = AtomicBool::new(false);
/// A dump was begun (once, set before the first register access).
static DUMP_BEGUN: AtomicBool = AtomicBool::new(false);
/// The CPU that panicked first.
static PANIC_CPU: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);

/// `kern.panic_reboot_wait_time`: seconds from a panic's report to the
/// reboot; 0 reboots at once, -1 never (FreeBSD's `PANIC_REBOOT_WAIT_TIME`
/// is 15).
static REBOOT_WAIT: AtomicI32 = AtomicI32::new(15);

/// How long a panic waits for the other CPUs to stop.
const STOP_WAIT_NS: u64 = 1_000_000_000;

/// Set by the test that deliberately takes a fatal fault, which then counts
/// as a pass.
pub(crate) static EXPECT_FATAL_TRAP: AtomicBool = AtomicBool::new(false);

/// Set by the warm-reset case's first boot before it panics on purpose:
/// no verdict then (no failure marker, no QEMU exit), only the reboot.
pub(crate) static EXPECT_PANIC_RESET: AtomicBool = AtomicBool::new(false);

macro_rules! out {
    ($($t:tt)*) => { $crate::console::print_panic(format_args!($($t)*)) };
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    arch::cpu::disable_interrupts();
    // A panic inside an NMI's report is a panic: it may force the lock.
    NMI_REPORT[hal::cpu_id().index()].store(false, Ordering::Relaxed);
    // The first to panic names itself; one that panics in the same
    // moment leaves the name alone.
    let _ = PANIC_CPU.compare_exchange(
        u32::MAX,
        hal::cpu_id().0,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
    if PANICKING.swap(true, Ordering::Relaxed) {
        out!("\nnested panic: {info}\n");
        failed_while_dumping();
        arch::cpu::halt_forever();
    }
    let stopped = crate::smp::stop_others(STOP_WAIT_NS);
    // A display driver that shows its own buffers shows the console again.
    drm::panic_restore();
    out!("\npanic: {info}\n");
    out!("cpuid = {}\n", hal::cpu_id().0);
    report_stop(stopped);
    backtrace(arch::backtrace::here());
    crate::mm::zone_report();
    dump(format_args!("{}", info.message()));
    if !EXPECT_PANIC_RESET.load(Ordering::Relaxed) {
        out!("{}\n", ktest::FAIL_MARKER);
    }
    stop(false)
}

/// How long the whole dump may take, and so how long the watchdog is armed for besides the
/// reboot wait.
const DUMP_NS: u64 = 60_000_000_000;

/// A `fmt::Write` into a fixed buffer, cut at a character boundary.
struct Fixed<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> core::fmt::Write for Fixed<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let mut n = s.len().min(N - self.len);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// A panic or fault while the dump was being written: the dump is lost, so reset at once rather
/// than halt for good (a halt on the board needs a power cycle).
fn failed_while_dumping() {
    if DUMPING.load(Ordering::Relaxed) {
        out!("panic while writing the dump: resetting\n");
        crate::power::reset_saying(&|a| out!("{a}\n"));
    }
}

/// Writes the textdump to the configured dump device, if there is one (docs/DUMP.md §5): once,
/// with nothing that sleeps, allocates or waits for a lock, and ending by [`DUMP_NS`]. The
/// watchdog is armed first for the dump and the reboot wait, so that a hang in it still resets.
fn dump(why: core::fmt::Arguments<'_>) {
    use core::fmt::Write as _;
    if DUMP_BEGUN.swap(true, Ordering::Relaxed) {
        return;
    }
    DUMPING.store(true, Ordering::Relaxed);
    let wait = REBOOT_WAIT.load(Ordering::Relaxed).max(0).unsigned_abs();
    if let Some(w) = watchdog::try_first() {
        let ms = (DUMP_NS / 1_000_000) + u64::from(wait) * 1000 + 30_000;
        match w.try_arm(ms) {
            Some(Ok(_)) => {}
            Some(Err(e)) => out!("dump: watchdog {} not armed: {e:?}\n", w.name()),
            None => out!("dump: watchdog {} not armed (a lock is held)\n", w.name()),
        }
    }
    let mut panic = Fixed::<175> {
        buf: [0; 175],
        len: 0,
    };
    let _ = panic.write_fmt(why);
    // Cut at a boundary, so valid text.
    let panic = core::str::from_utf8(&panic.buf[..panic.len]).unwrap_or("");
    let mut version = Fixed::<192> {
        buf: [0; 192],
        len: 0,
    };
    let _ = write!(
        version,
        "AbyssBSD {} ({}, {} ABI)",
        env!("CARGO_PKG_VERSION"),
        arch::NAME,
        abi::sysctl::identity::OSRELEASE
    );
    let version = core::str::from_utf8(&version.buf[..version.len]).unwrap_or("");
    let mut messages = crate::console::PanicMessages::new();
    // The storage layer's clock is the platform counter itself (`sched::now_ns`), which counts from
    // power-on and so reads far above the kernel's own time since boot: take the start from it.
    let started = sched::now_ns();
    let deadline = if started == 0 { 0 } else { started + DUMP_NS };
    // A dump allocates nothing: the test kernel's allocator panics if it is asked to.
    #[cfg(feature = "ktest")]
    crate::mm::NO_ALLOC.store(true, Ordering::Relaxed);
    let result = storage::dump::try_with(|d| {
        out!("dumping to {}\n", d.name());
        if crate::boot::value("abyss.test.dump_fault") == Some("panic") {
            panic!("deliberate panic inside the dump");
        }
        // The test kernel's allocator turns this into a panic (and so a reset): the proof that
        // it would catch an allocation in the dump.
        #[cfg(feature = "ktest")]
        if crate::boot::value("abyss.test.dump_fault") == Some("alloc") {
            core::hint::black_box(alloc::boxed::Box::new(0u64));
        }
        d.write(
            textdump::Dump {
                media_size: 0,
                header: textdump::Header {
                    architecture: ARCH,
                    length: 0,
                    time: crate::time::realtime_ns().map_or(0, |n| n / 1_000_000_000),
                    hostname: "",
                    version,
                    panic,
                },
                messages: &mut messages,
            },
            deadline,
        )
    });
    #[cfg(feature = "ktest")]
    crate::mm::NO_ALLOC.store(false, Ordering::Relaxed);
    match result {
        None => out!("dump: no dump device, or its lock is held\n"),
        Some(Ok(s)) => out!("dump complete: {} bytes\n", s.length),
        Some(Err(e)) => {
            out!("dump failed: {e:?}\n");
            struct Panic;
            impl core::fmt::Write for Panic {
                fn write_str(&mut self, s: &str) -> core::fmt::Result {
                    out!("{s}");
                    Ok(())
                }
            }
            out!("dump: the last error was a ");
            storage::dump::last_error(&mut Panic);
            out!("\n");
        }
    }
    DUMPING.store(false, Ordering::Relaxed);
}

#[cfg(target_arch = "aarch64")]
const ARCH: (&str, u32) = textdump::ARCH_AARCH64;
#[cfg(target_arch = "x86_64")]
const ARCH: (&str, u32) = textdump::ARCH_AMD64;

/// How long a CPU may wait for a spinning lock before the kernel gives up:
/// FreeBSD's `_mtx_lock_indefinite_check` panics after 10 s.
const SPIN_LIMIT_NS: u64 = 10_000_000_000;

/// `sync`'s look at a long wait for lock `lock` begun at `since`: a panic,
/// with this CPU's backtrace, once it has gone on too long ("spin lock
/// held too long"), rather than a machine that hangs in silence.
pub(crate) fn spin_stuck(lock: usize, since: &mut u64) {
    let now = crate::time::now_ns();
    if now == 0 {
        return;
    }
    if *since == 0 {
        *since = now;
    } else if now.saturating_sub(*since) > SPIN_LIMIT_NS {
        panic!(
            "spin lock {lock:#x} ({}) held too long on cpu {}",
            Symbolized::pc(lock as u64),
            hal::cpu_id().0
        );
    }
}

/// The arch trap code's report of an exception the kernel cannot handle.
pub(crate) fn fatal_trap(report: &arch::TrapReport) -> ! {
    arch::cpu::disable_interrupts();
    NMI_REPORT[hal::cpu_id().index()].store(false, Ordering::Relaxed);
    // The first to panic names itself; one that panics in the same
    // moment leaves the name alone.
    let _ = PANIC_CPU.compare_exchange(
        u32::MAX,
        hal::cpu_id().0,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
    if PANICKING.swap(true, Ordering::Relaxed) {
        out!("\nfatal trap while panicking:\n{report}");
        failed_while_dumping();
        arch::cpu::halt_forever();
    }
    let stopped = crate::smp::stop_others(STOP_WAIT_NS);
    drm::panic_restore();
    out!("\nfatal trap:\n{report}");
    out!("cpuid = {}\n", hal::cpu_id().0);
    report_stop(stopped);
    out!("at {}\n", Symbolized::pc(report.pc()));
    backtrace(report.frame_pointer());
    dump(format_args!(
        "fatal trap at {}",
        Symbolized::pc(report.pc())
    ));
    if EXPECT_FATAL_TRAP.load(Ordering::Relaxed) {
        out!("ktest: deliberate fatal fault reported\n");
        out!("{}\n", ktest::PASS_MARKER);
        stop(true)
    }
    out!("{}\n", ktest::FAIL_MARKER);
    stop(false)
}

/// NMIs a kernel test is about to send itself, and those taken.
#[cfg(feature = "ktest")]
pub(crate) static EXPECTED_NMIS: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
#[cfg(feature = "ktest")]
pub(crate) static TEST_NMIS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// An NMI (`bhyvectl --inject-nmi`, QEMU's `nmi`): where this CPU is,
/// then back to it, so a hung machine can be asked CPU by CPU.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
pub(crate) fn nmi(report: &arch::TrapReport) {
    // A kernel test's own NMIs are counted and say nothing.
    #[cfg(feature = "ktest")]
    if EXPECTED_NMIS
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
        .is_ok()
    {
        TEST_NMIS.fetch_add(1, Ordering::Relaxed);
        return;
    }
    // During a panic only the panicking CPU reports: another CPU's report
    // would print through the console's lock while the panic forces it.
    if PANICKING.load(Ordering::Relaxed) && PANIC_CPU.load(Ordering::Relaxed) != hal::cpu_id().0 {
        return;
    }
    // One CPU's report at a time: an NMI sent to all of them lands at
    // once. Only NMIs take it, and they do not nest.
    static PRINTING: AtomicBool = AtomicBool::new(false);
    // Acquire: pairs with the store below.
    while PRINTING
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let cpu = hal::cpu_id().index();
    NMI_REPORT[cpu].store(true, Ordering::Relaxed);
    nmi_report(report);
    NMI_REPORT[cpu].store(false, Ordering::Relaxed);
    // Release: this report is out before the next starts.
    PRINTING.store(false, Ordering::Release);
}

/// Each CPU: whether it is printing an NMI's report. Such a report never
/// breaks the console's lock, even during a panic: the NMI may have
/// interrupted the panicking CPU while it holds the lock, or have woken a
/// stopped CPU while the panicking one prints.
static NMI_REPORT: [AtomicBool; hal::MAX_CPUS] = [const { AtomicBool::new(false) }; hal::MAX_CPUS];

/// Whether this CPU is inside an NMI's report (see [`NMI_REPORT`]).
pub(crate) fn in_nmi_report() -> bool {
    NMI_REPORT[hal::cpu_id().index()].load(Ordering::Relaxed)
}

fn nmi_report(report: &arch::TrapReport) {
    out!(
        "\nNMI on cpu {}: at {}\n",
        hal::cpu_id().0,
        Symbolized::pc(report.pc())
    );
    // A user-mode PC is a lower-half address, and its frames are not ours.
    if report.pc() >> 63 != 0 {
        backtrace(report.frame_pointer());
    }
    // CPU 0 also says what every thread waits for (a hang with all
    // CPUs idle is a lost wakeup or a lock cycle).
    if hal::cpu_id().0 == 0 {
        crate::mm::pageout::debug_state();
        crate::mm::zone_report();
        // The NMI may have landed inside a look at a lock's owner, which
        // a thread's last reference waits for when it is dropped: then no
        // reference taken here (a thread's, or a process's, which owns
        // its threads') is dropped; they are leaked.
        let in_section = sched::in_lock_owner_section();
        for p in crate::proc::all() {
            p.each_thread(|ut| {
                if let Some(t) = ut.sched() {
                    let r = t.report();
                    out!(
                        "  pid {} tid {} {:?} {:?} wmesg {:?} wchan {:#x}\n",
                        p.pid(),
                        ut.tid(),
                        ut.name(),
                        r.state,
                        r.wmesg,
                        r.wchan
                    );
                    if in_section {
                        core::mem::forget(t);
                    }
                }
                true
            });
            if in_section {
                core::mem::forget(p);
            }
        }
    }
}

/// Prints this thread's backtrace (witness reports).
pub(crate) fn backtrace_here() {
    backtrace(arch::cpu::frame_pointer());
}

fn backtrace(fp: u64) {
    out!("backtrace:\n");
    // SAFETY: every caller passes the frame pointer register of this
    // stack: its own, or that of the kernel code a trap on this CPU
    // interrupted, which does not run again while this handler does.
    // Interrupted code may have had another value in the register (it is
    // a frame pointer only by convention): the walk reads through fault
    // probes and never a user address, and what is left, a read of a
    // device's register that such a value happens to name, is accepted
    // on the way to a panic's halt or in an NMI's report.
    for (i, ret) in unsafe { arch::backtrace::walk(fp) }.enumerate() {
        out!("  #{i:<2} {}\n", Symbolized::ret(ret));
    }
}

/// Says so when some other CPU did not stop (it spins with interrupts
/// masked: FreeBSD's "timeout stopping cpus").
fn report_stop((stopped, asked): (u32, u32)) {
    if stopped < asked {
        out!(
            "panic: {} of {asked} other CPUs did not stop\n",
            asked - stopped
        );
    }
}

/// `kern.panic_reboot_wait_time`, from the command line (`TUNABLE_INT`).
pub(crate) fn init(s: &sched::Sleepable) {
    if let Some(n) = crate::boot::value("kern.panic_reboot_wait_time").and_then(|v| v.parse().ok())
    {
        REBOOT_WAIT.store(n, Ordering::Relaxed);
    }
    crate::sysctl::with(s, |t| {
        let kern = t.child(t.root(), "kern").expect("kern node");
        t.add_writable(
            kern,
            sysctl::Number::Auto,
            "panic_reboot_wait_time",
            "Seconds to wait before rebooting after a panic",
            abi::sysctl::ctlflag::TUN,
            sysctl::Value::Int(Box::new(|| REBOOT_WAIT.load(Ordering::Relaxed))),
            sysctl::int_writer(|n| {
                REBOOT_WAIT.store(n, Ordering::Relaxed);
                Ok(())
            }),
        )
        .expect("kern.panic_reboot_wait_time");
    });
}

/// Ends the run: report to QEMU if asked, power off after a pass, and
/// after a failure reboot once `kern.panic_reboot_wait_time` is up, as
/// FreeBSD does (an unattended machine comes back; -1 keeps the report on
/// the screen). `abyss.test.poweroff` skips QEMU's report so a pass powers
/// off for real; [`EXPECT_PANIC_RESET`] so a panic reboots for real.
fn stop(passed: bool) -> ! {
    if !crate::boot::flag("abyss.test.poweroff") && !EXPECT_PANIC_RESET.load(Ordering::Relaxed) {
        crate::qemu::exit(passed);
    }
    if passed {
        crate::power::off()
    }
    let wait = REBOOT_WAIT.load(Ordering::Relaxed);
    if wait < 0 {
        arch::cpu::halt_forever()
    }
    if wait > 0 {
        out!("Automatic reboot in {wait} seconds\n");
        delay_s(wait.unsigned_abs());
    }
    out!("Rebooting...\n");
    crate::power::reset_saying(&|a| out!("{a}\n"))
}

/// Waits `s` seconds, interrupts masked, by the clock (or by spinning
/// before it is set up).
fn delay_s(s: u32) {
    let start = crate::time::now_ns();
    let ns = u64::from(s) * 1_000_000_000;
    if start == 0 {
        for _ in 0..u64::from(s) * 1_000_000_000 {
            core::hint::spin_loop();
        }
        return;
    }
    while crate::time::now_ns().saturating_sub(start) < ns {
        core::hint::spin_loop();
    }
}
