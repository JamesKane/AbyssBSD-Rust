// SPDX-License-Identifier: BSD-2-Clause
//! The AbyssBSD kernel.
//!
//! Phase 1: take over from the loader, bring up the consoles, ingest the
//! memory map, switch to the kernel's own W^X page tables, and power off.
//! Built with the `ktest` feature it runs the in-kernel tests instead,
//! ending with a deliberate fatal page fault to prove the trap reporting.
//!
//! This crate is glue and init order; subsystems live in their own crates
//! (docs/ARCHITECTURE.md §2).

#![no_std]
#![no_main]

extern crate alloc;

#[cfg(target_arch = "aarch64")]
use arch_aarch64 as arch;
#[cfg(target_arch = "x86_64")]
use arch_x86_64 as arch;

#[macro_use]
mod console;
mod acpi;
mod acpi_bus;
mod aio;
mod beep;
#[cfg(not(feature = "ktest"))]
mod bench;
mod boot;
mod cam;
mod capsicum;
mod coredump;
#[cfg(target_arch = "x86_64")]
mod coretemp;
mod cpuset;
mod cred;
mod devctl;
mod devices;
mod devstat;
mod drm;
mod efidev;
mod efirtc;
mod errata;
mod event;
mod exec;
mod fido;
mod firmware;
mod firmware_call;
mod firmware_files;
mod firstuse;
mod fs;
mod geom_ctl;
mod geom_kern;
mod gopkms;
#[cfg(target_arch = "x86_64")]
mod hwpstate_amd;
#[cfg(target_arch = "aarch64")]
mod idregs;
mod iic;
mod init;
mod intc;
#[cfg(target_arch = "aarch64")]
mod its;
mod kenv;
mod kinfo;
mod klog;
mod ktrace;
mod md;
mod mdisk;
mod memdev;
mod mib;
mod mitigations;
mod mm;
mod net;
mod ntp;
mod panic;
mod pci;
mod pciio;
mod power;
mod prison;
mod proc;
mod prof;
mod ptrace;
mod qemu;
mod random;
mod rtc;
mod shared_page;
mod shutdown;
mod signal;
mod smp;
mod softclock;
mod sound;
mod sound_native;
mod statclock;
#[cfg(not(feature = "ktest"))]
mod stress;
mod swap;
mod symbols;
mod syscall;
mod sysctl;
mod sysv;
#[cfg(feature = "ktest")]
mod tests;
mod threads;
mod time;
mod timecounter;
mod timers;
mod topology;
mod tty;
mod uaccess;
mod ugen;
mod uidinfo;
mod umtx;
mod uthread;
mod uuid;
mod vmmeter;
mod vtcons;

use addr::PhysAddr;

arch::kernel_hooks!(
    main = kmain,
    ap_main = smp::ap_main,
    fatal_trap = panic::fatal_trap,
    interrupt = intc::dispatch,
    page_fault = mm::space::page_fault,
    syscall = syscall::entry,
    user_trap = syscall::user_trap,
    user_return = signal::user_return,
    nmi = panic::nmi,
);

fn kmain(boot_info: PhysAddr) -> ! {
    let Ok(info) = boot::take(boot_info) else {
        // Without a valid handoff there is no console to complain on.
        arch::cpu::halt_forever();
    };
    console::init(info);
    // Where the image is goes to the console only in a test kernel: the
    // message buffer is open to every user (`dmesg`,
    // `security.bsd.unprivileged_read_msgbuf`), and the address is the
    // loader's random slide (KASLR). The loader says it on the firmware's
    // console, and a panic's report has it.
    if cfg!(feature = "ktest") {
        kprintln!(
            "\nAbyssBSD {} ({}) kernel at {:#x}, slide {:#x}",
            env!("CARGO_PKG_VERSION"),
            arch::NAME,
            info.kernel.virt,
            info.kernel.slide
        );
    } else {
        kprintln!(
            "\nAbyssBSD {} ({}) kernel",
            env!("CARGO_PKG_VERSION"),
            arch::NAME
        );
    }
    #[cfg(target_arch = "aarch64")]
    if arch::booted_at_el2() {
        kprintln!("entered at EL2; EL2 stub installed, running at EL1");
    }
    kprintln!("command line: {:?}", boot::cmdline());
    #[cfg(target_arch = "x86_64")]
    {
        if boot::flag("abyss.idle.hlt") {
            arch::cpu::set_idle_halt();
        }
        kprintln!("idle: idle CPUs wait with {}", arch::cpu::idle_method());
    }
    symbols::init(info);
    md::init(info);

    let tables = mm::init(info);
    firmware::init(info, tables.firmware_root);
    kprintln!("kernel page tables live (W^X, DMAP, no identity map)");
    intc::init_boot_cpu();
    intc::init_dispatch();
    threads::init_fpu(true);
    arch::user::init_cpu();
    threads::init();
    time::init_cpu();
    // A lock awaited too long panics rather than hanging in silence.
    sync::set_stuck_check(panic::spin_stuck);
    prof::start_cpu();
    statclock::start_cpu();
    shared_page::init();
    sysctl::init();
    beep::init();
    topology::record_this_cpu(hal::CpuId::BOOT);
    hal::irq::enable();
    // SAFETY: kmain is now a thread (`threads::init`) with interrupts
    // enabled, holding no locks: it may sleep.
    let s = unsafe { sched::Sleepable::assume() };
    // The loader's variables, before any bus or driver attaches: FreeBSD
    // has its static environment from early boot (`init_static_kenv`), and
    // `acpi` reads `smbios.system.maker` and its tunables as it attaches
    // (ADR-0027).
    kenv::init();
    mm::reservations_from_env();
    random::init();
    sync::set_possible(smp::start_cpus());
    sync::set_delay_cpus(sched::online_cpus());
    #[cfg(target_arch = "aarch64")]
    idregs::finish();
    topology::summarize();
    pci::init();
    devstat::init(&s);
    rtc::init();
    devices::init(&s);
    random::start_harvester();
    // After the clock is set, as FreeBSD mounts root once devices attach.
    fs::init();
    fs::sysctl_init(&s);
    exec::sysctl_init(&s);
    kinfo::init(&s);
    ktrace::sysctl_init(&s);
    signal::sysctl_init(&s);
    ptrace::sysctl_init(&s);
    coredump::sysctl_init(&s);
    geom_kern::init(&s);
    init::sysctl_init(&s);
    console::sysctl_init(&s);
    mib::sysctl_init(&s);
    random::sysctl_init(&s);
    shutdown::sysctl_init(&s);
    fido::sysctl_init(&s);
    sound::sysctl_init(&s);
    // `snd_dummy_load="YES"` (loader.conf's, on the command line): loaded once the face is
    // watching the registry and devfs exists.
    if boot::value("snd_dummy_load").is_some_and(|v| v.eq_ignore_ascii_case("yes")) {
        snd_dummy::set_loaded(&s, devices::nexus(), true);
    }
    vmmeter::init(&s);
    sync::meter::set_source(&uidinfo::SOURCE);
    ntp::sysctl_init(&s);
    rtc::sysctl_init(&s);
    mitigations::init(&s);
    timecounter::sysctl_init(&s);
    aio::sysctl_init(&s);
    statclock::start_loadav();
    prison::sysctl_init(&s);
    sysctl::features_init(&s);
    net::init(&s);
    sysctl::mark_capability_readable(&s);

    #[cfg(feature = "ktest")]
    tests::run(&s);

    #[cfg(not(feature = "ktest"))]
    {
        let (phys, heap) = (mm::phys_stats(), mm::heap_stats());
        kprintln!(
            "memory: {} MiB free of {} MiB; heap {} objects in {} slabs, {} large pages",
            (phys.free * 4096) >> 20,
            (phys.managed * 4096) >> 20,
            heap.live_objects,
            heap.slabs,
            heap.large_pages
        );
        if let Some(secs) = boot::value("abyss.stress").and_then(|v| v.parse().ok()) {
            let passed = stress::run(&s, secs);
            qemu::exit(passed);
            power_off(&s)
        }
        if boot::flag("abyss.acpidump") {
            acpi::dump();
            power_off(&s)
        }
        if let Some(suite) = boot::value("abyss.bench") {
            let ran = bench::run(&s, suite);
            qemu::exit(ran);
            // A board with no serial console reads the results from the
            // kernel log over the network: `abyss.bench.boot` carries on
            // to multi-user after the suite, which ran before init.
            if !boot::flag("abyss.bench.boot") {
                // A board that cannot be powered on again from afar resets
                // instead (`abyss.bench.reboot`): its default boot follows.
                if boot::flag("abyss.bench.reboot") {
                    fs::shutdown(&s);
                    devices::shutdown(&s);
                    power::reset()
                }
                power_off(&s)
            }
        }
        if boot::flag("abyss.halt") {
            kprintln!("Phase 1 kernel: nothing more to do yet. Halted (abyss.halt).");
            arch::cpu::halt_forever();
        }
        if !boot::flag("abyss.shell")
            && let Some(init) = init::start(&s)
        {
            // `exit1`: init may not exit.
            let how = init.wait(&s);
            panic!("Going nowhere without my init! ({how:?})");
        }
        run_shell(&s);
        power_off(&s)
    }
}

/// The shell the boot tier's shell cases get (`abyss.shell`), and the
/// fallback when no init executes: base's
/// dynamic `/bin/sh` from a full root, else `/rescue/sh` (the memory disk
/// holds only /rescue), as a login shell (`-sh`) leading its own session,
/// with the console as its controlling terminal; each is tried in turn, as
/// FreeBSD's `kern.init_path`. Returns when it exits.
#[cfg(not(feature = "ktest"))]
fn run_shell(s: &sched::Sleepable) {
    const SHELLS: &[(&[u8], &[&[u8]])] = &[
        // FreeBSD's `_PATH_STDPATH`.
        (
            b"/bin/sh",
            &[b"HOME=/", b"PATH=/usr/bin:/bin:/usr/sbin:/sbin"],
        ),
        (b"/rescue/sh", &[b"HOME=/", b"PATH=/rescue"]),
    ];
    let console = tty::console();
    if console.is_none() {
        kprintln!("shell: the console cannot be typed at; starting it anyway");
    }
    for &(path, env) in SHELLS {
        let name = core::str::from_utf8(path).unwrap_or("?");
        match proc::Process::spawn_session(s, path, &[b"-sh"], env, None, console.as_deref()) {
            Ok(p) => {
                // The multi-user boot test gives up on this line.
                kprintln!("shell: {name} started (no init)");
                let how = p.wait(s);
                kprintln!("shell: exited ({how:?})");
                return;
            }
            Err(e) => kprintln!("shell: cannot start {name}: {e:?}"),
        }
    }
}

/// An orderly power-off: the file systems are unmounted, firmware is told
/// (`\_PTS`), the devices stop, then the machine powers off.
pub(crate) fn power_off(s: &sched::Sleepable) -> ! {
    fs::shutdown(s);
    power::prepare(s);
    devices::shutdown(s);
    power::off()
}
