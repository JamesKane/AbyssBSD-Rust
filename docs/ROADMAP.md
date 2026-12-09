# Roadmap

The roadmap is a sequence of **phases with hard exit criteria**. A phase is done when its exit
criteria pass in CI on **both AMD64 and ARM64**, not when the code is written. Sizes are relative
(S < M < L < XL) rather than calendar estimates.

**Performance parity** ([ADR-0011](adr/0011-performance-parity.md),
[ADR-0014](adr/0014-performance-parity-per-component.md)). From P2 on, every exit criterion includes
the phase's benchmark suite: each component it measures is, overall, **no more than 2% slower**
than stock FreeBSD 15.1 on the same machine and configuration, and the goal is to be faster. Suites are cumulative and run nightly after the phase that introduces them. Method,
fairness rules, and the full benchmark list: [PERFORMANCE.md](PERFORMANCE.md). Before P8 the
gating platform is bhyve (amd64). aarch64 numbers are recorded, but only gate from P8, when real
ARM64 hardware is in the loop.

**QEMU first** ([ADR-0010](adr/0010-qemu-first-development.md)). Through P5, development and every
exit criterion run under QEMU (plus bhyve for amd64). **No physical hardware is touched until
FreeBSD userland runs end to end in QEMU**: no smoke checks, no table captures. That is P6's
exit. P7 adds networking, still in QEMU and bhyve, so the machines come up with `ssh` and `scp`;
P8 brings up the Orange Pi 6 Plus, P9 hardens it, and P10 brings up the X870E; each machine is
**gating** from its bring-up on.

```
P0 Foundations ─► P1 Boot ─► P2 Core kernel ─► P3 Devices & ACPI ─► P4 First userspace
                                                      │                    │
                                                      │                    ▼
                                                      │             P5 VFS & file systems
                                                      │                    │
                                                      ├─(parallel)─► USB/HID track
                                                      ▼                    ▼
                                                 P6 FreeBSD multi-user ◄──┘
                                                      │
                                                      ▼
                                                 P7 Networking
                                                      │
                                                      ▼
                                                 P8 Board bring-up (Sky1) ─► P9 Sky1 hardening ─► P10 X870E bring-up
                                                                                                         │
                                                                                                         ▼
                                                                        P11 Self-hosting & hardening = v1.0 (Day 1)
                                                                                │
                                                                                ▼
                                                                         P12 RV64 (Day 2)
                                                                                │
                                              ┌─────────────────────────────────┼──────────────────┐
                                              ▼                                 ▼                  ▼
                                    M-U Userland milestone        M-G Graphics milestone   M-D Desktop milestone
```

---

## Phase 0: Foundations (S) — done 2026-10-17

**Goal:** an empty but complete engineering loop.

- Cargo workspace, `rust-toolchain.toml` (pinned stable, edition 2024, the four targets), lint
  configuration, `rustfmt.toml`, and CI policy checks (no external deps, `SAFETY:` comments).
- `xtask` skeleton: `build`, `run`, `test`, `image` (FAT32 ESP via our own `lib/fs/fat` writer),
  and `--remote` execution on the build server.
- `tools/syscallgen` producing `lib/base/abi` syscall tables from `../freebsd-src/sys/kern/syscalls.master`.
- `cargo xtask abi-check` pipeline proven on a handful of structs (`timespec`, `stat`, `sigaction`).
- Build server provisioned (rustup, qemu, edk2, bare git repo, CI hook).
- In-house test harness for kernel tests (`#[ktest]` collection via linker section).

**Exit:** `cargo xtask test --tier unit` passes on both hosts. `cargo xtask run --arch {x86_64,aarch64}`
boots a stub UEFI app that prints "AbyssBSD" on QEMU.

## Phase 1: Boot to Rust on both architectures (M) — done 2026-10-18

**Goal:** our loader hands off to our kernel, which owns the machine.

- `loader-efi`: file loading from the ESP, ELF loading with KASLR, memory map, GOP, RSDP, SMBIOS,
  runtime services table, `bootproto::BootInfo` v1, initial page tables, `ExitBootServices`.
- Kernel entry per arch: stack, BSS, per-CPU block, trap/exception vectors (with full register
  dumps), early serial (16550 / PL011 from SPCR, or DBG2 when there is no SPCR) and framebuffer
  text console. On arm64, EL2 entry with an EL2 stub and a drop to EL1.
- Panic handler with a symbolized backtrace. Kernel `log!` facility, mirrored into a persistent RAM ring
  that the loader saves to the ESP on the next boot (the X870E has no serial port).
- Physical memory map ingestion. Kernel's own page tables with the DMAP. W^X kernel mappings.
- `#[ktest]` runner, and QEMU exit-code signalling.

**Exit:** both arches boot in QEMU to a kernel banner on serial and framebuffer, run kernel unit
tests, deliberately take and report a page fault, and exit cleanly. Boot also works on bhyve.

## Phase 2: Core kernel (L) — done 2026-10-18

**Goal:** SMP, preemptive, timed, and memory-managed.

- Physical allocator (buddy, NUMA-aware data structures even if single-node). Slab/zone allocator
  with per-CPU caches, used as `GlobalAlloc`.
- Kernel virtual memory: `kmem` arena, guard-paged kernel stacks.
- ACPI static tables: MADT, FADT, MCFG, SPCR, HPET, GTDT, SRAT, SLIT, PPTT.
- Interrupt controllers: x2APIC/IOAPIC; GICv3 distributor and redistributors.
- Timekeeping: timecounters (TSC / generic counter), event timers, callouts, tickless idle.
- SMP bring-up (INIT-SIPI / PSCI), per-CPU data, IPIs, TLB shootdown.
- Synchronization: spin, mutex (turnstiles with priority propagation), rw, sx, epoch, wait
  queues. Lock-level types and runtime witness.
- Scheduler v1 (ULE-like, kernel threads only), preemption, CPU topology including asymmetric
  capacities (the Orange Pi 6 Plus has three core classes).
- CPU errata framework (MIDR/CPUID-keyed). Investigate GIC erratum 2941627 for Sky1.
- FP/SIMD context switching including SVE.

**Exit:** a stress test of 64 kernel threads doing lock ping-pong, allocator churn, and sleeps with
timeouts runs for 10 minutes on `-smp 8` on both arches, with no witness violations and no leaks
(allocator accounting balances). The P2 performance suite (context switch, locks, zone and page
allocators, callouts, IPIs and TLB shootdown) is within 2% of FreeBSD's `kbench` module on bhyve.

**As delivered.** `cargo xtask test --tier stress` runs the exit test on both architectures
(10 minutes, 8 CPUs, 64 threads). The threads do lock ping-pong, ordered multi-lock
contention, sx locking, allocator churn, timed sleeps, and FP/SIMD register checks. The run
passes with no witness violations and with heap, page, and kernel-stack accounting balanced.
Where Phase 2 departs from the plan above:

- **Lock order:** levels are declared per lock class and enforced by the runtime witness on
  every acquisition, in all builds. Compile-time level tokens are not built yet.
- **NUMA:** the allocator keeps per-domain free lists, but domains from the SRAT are not wired
  in yet. Every machine so far is one node.
- **Interrupt controllers:** the GICv3 ITS and I/O APIC routing come with MSI and devices in
  Phase 3. HPET is parsed but unused; the TSC is calibrated against the ACPI PM timer.
- **CPU capacities:** set by core type until CPPC (`_CPC`, Phase 3) supplies real performance
  levels.
- **GIC erratum 2941627:** the errata framework and the GICD_IIDR boot log are in place. The
  erratum itself is to be assessed against Arm's published errata notice at Sky1 bring-up
  (P6), since only that hardware can confirm it.
- **Performance (measured in P3.0).** `cargo xtask perf` compares the P2 suite with FreeBSD
  15.1's `kbench` module in identical pinned bhyve VMs, 10 runs per side. No benchmark exceeds
  the bound: 16 are faster with a confidence interval below 1.0, 2 tie, and the geometric mean
  ratio is 0.63. 18 contended or latency benchmarks vary by more than 1% from run to run on the
  FreeBSD side (up to 11%), so by PERFORMANCE.md's rule they cannot resolve 2%. One of those,
  `rw.rd.t4`, has a median ratio above 1.02 (1.036, with a confidence interval spanning 1.0).
  Getting there took a round of fixes:
  - critical sections in place of interrupt masking;
  - depot magazines in the heap and per-CPU page caches;
  - caller-owned timers with no allocation;
  - lazy timer reprogramming;
  - lock-word rw/sx locks and FreeBSD-style mutex spinning;
  - ULE's idle spin.
  The aarch64 numbers are not yet recorded.

## Phase 3: Device framework, PCIe, ACPI AML, storage (L/XL) — done 2026-10-19

**Goal:** discover and drive real hardware through the driver model of
[DRIVER-MODEL.md](DRIVER-MODEL.md) ([ADR-0012](adr/0012-driver-model.md)).

**Scope.** Everything in DRIVER-MODEL.md §16's P3 row, plus the AML interpreter, platform services,
and the storage drivers below. Two items move earlier than DRIVER-MODEL.md §16 placed them: the
threaded-only interrupt domain for ACPI GED (the aarch64 power button needs it), and the kernel
sysctl tree (`hw.bus.*` and `dev.*` need a home before the `__sysctl` syscall arrives in P4).

**Reference machines.** Every step is tested on the same device configurations:
- **x86_64:** QEMU `q35`.
- **aarch64:** QEMU `virt`.
- **bhyve:** on the build server.

Each configuration has virtio-blk, two NVMe controllers (one with two namespaces), an AHCI disk, and
virtio-rng. FreeBSD 15.1 guests on the build server, in bhyve and QEMU with the same configurations,
supply two things: `kbench` baselines, and recorded `devinfo -rv`, `sysctl dev`, `pciconf -lv`, and
devd event logs for differential tests.

### Milestones

What each milestone delivered, with its measurements and the fixes made on the way, is in git
(`git log`; this file as of `ad67714` holds the full record) and in the design documents
named above.

**Exit:** on both arches:
- The kernel enumerates PCIe through the device manager and attaches NVMe, AHCI, and virtio-blk
  with FreeBSD's device names and units, matching the FreeBSD recordings.
- It reads the GPT and dumps partition tables.
- It sustains a multi-queue random-read stress test.
- It passes the detach stress test with balanced ledgers.
- It powers off via ACPI or PSCI when the power button is pressed (QEMU `system_powerdown`), after
  quiescing devices in reverse dependency order.

Also required:
- The AML corpus and `lib/firmware/devtree` pass on the host.
- CI runs with the verifier on.
- The P3 performance suite is within 2% of FreeBSD on bhyve.

**As delivered.** Every exit criterion runs in CI on both architectures (`cargo xtask test --tier
boot`, local QEMU and the build server's bhyve, verifier on in every case):
- PCIe enumeration attaches `nvme`, `ahci`, and `vtblk` under FreeBSD's names and units, and the
  differential tests match the bhyve recordings line for line.
- GPT tables are read and dumped for every disk.
- Every disk takes 256 concurrent requests across the per-CPU queues, and the detach stress test
  (vtblk1 and nvme0 detached under random reads) passes with balanced ledgers.
- `system_powerdown` runs `_PTS(5)`, quiesces devices in reverse dependency order, and powers off
  through ACPI S5 or PSCI.
- The AML corpus and `lib/firmware/devtree` pass on the host.
- The P3 suite: all 17 benchmarks faster than FreeBSD on bhyve (geometric mean 0.34, P3.9).

Carried into P4.0: the aarch64 P2 and P3 numbers (recorded under TCG, not gating) are still not
recorded, and the two known issues of P3.9 stay open.


## Phase 4: First userspace: `/rescue/sh` (L) — done 2026-10-19

**Goal:** an unmodified, statically linked FreeBSD binary runs.

- VM: `VmMap`/`VmObject`/COW shadow chains, page-fault handler, `mmap`/`munmap`/`mprotect`/`madvise`,
  user-copy primitives (`UserPtr<T>`), and ASLR.
- Processes and threads: `fork` (COW), `execve` (ELF64, FreeBSD branding, auxv, shared page,
  ps_strings), `exit`/`wait4`, sessions and process groups.
- Syscall entry per arch with generated dispatch. Tier A syscall set
  ([COMPATIBILITY.md §2.1](COMPATIBILITY.md#21-system-calls)).
- Signals: delivery, frames, `sigreturn`, masks, default actions.
- Minimal VFS over a **memory disk** (preloaded image) with a read-only in-memory FS, plus devfs
  with `console`, `null`, `zero`, and `random`.
- TTY layer v1 on the serial console (line discipline, termios, job control signals).

**Reference configuration.** The P3 machines (QEMU `q35` and `virt`, bhyve). Userland is
FreeBSD 15.1's `base.txz` for each architecture, fetched and unpacked on the build server; its
`/rescue` (one static, hard-linked binary) goes into a memory-disk image that the loader preloads.

### Milestones

What each milestone delivered, with its measurements and the fixes made on the way, is in git
(`git log`; this file as of `ad67714` holds the full record) and in the design documents
named above.

**Exit:** both arches boot to an interactive `/rescue/sh` (from FreeBSD 15.1 `base.txz`) on the
serial console. Pipelines, job control (`^Z`, `fg`), `ls`, `cat`, `sysctl kern.ostype`, and
`/rescue/ps` work. A boot-to-shell expect test is in CI. The P4 performance suite (syscall, process,
VM-fault, signal, and pipe microbenchmarks, run as the same static binaries on both kernels) is
within 2% of FreeBSD.

## Phase 5: VFS and file systems (L) — done 2026-10-23

**Goal:** real persistent storage.

- Full VFS: vnode lifecycle, namecache (with negative entries), mount table, `nmount`, permissions
  and ACL hooks, `stat`/`statfs`/`getdirentries` fidelity, and file locking (`flock`, `fcntl`
  advisory locks).
- Unified buffer/page cache, write-back with a syncer thread, and `fsync` semantics.
- Storage stack: `BlockDevice`, GPT providers, FreeBSD device naming (`nda*`, `ada*`, `vtbd*`).
- **tmpfs** and **devfs** (complete).
- **msdosfs** read/write (FAT12/16/32, LFN). Mount the ESP at `/boot/efi`.
- **UFS2** read, then write (without soft updates; clean unmount required), then **soft updates**.
  **SU+J** follows in Phase 11.
- Validation: images written by AbyssBSD must pass FreeBSD `fsck_ffs -f` and `fsck_msdosfs` on the
  build server with zero errors, under a randomized-workload stress test.

**Exit:** both arches boot with the root on UFS2 on NVMe and `/rescue/sh` as init. A file-system
stress workload (fsx-style, run unmodified from FreeBSD's tests) completes, and the image passes
`fsck_ffs` afterwards. The loader can read the kernel from UFS2. The P5 performance suite (namecache,
directory, UFS2 and tmpfs I/O, `fsync`, `base.txz` extraction) is within 2% of FreeBSD for each file
system overall ([ADR-0014](adr/0014-performance-parity-per-component.md)).

**Design.** [VFS.md](VFS.md) ([ADR-0013](adr/0013-vfs.md)): typed memory and use references to
vnodes, the protocol in the generic layer, one page cache for file data, a buffer cache for
metadata, and the on-disk engines in host-tested `lib/` crates.

**Reference configuration.** The P4 machines (QEMU `q35` and `virt`, bhyve), each with an NVMe disk
holding a GPT with a FAT ESP and a UFS2 partition made on the build server with `makefs`/`newfs`.
The FreeBSD 15.1 guests use the same disks for the baselines.

### Milestones

What each milestone delivered, with its measurements and the fixes made on the way, is in git
(`git log`; this file as of `ad67714` holds the full record) and in the design documents
named above.

## Track: USB and input (parallel, starts after P3) (M) — in progress

**Goal:** the machine can be used from its own screen and keyboard, and boots or mounts from a USB
disk.

- xHCI (rings, contexts, MSI-X), hub driver, device enumeration, HID boot protocol, then report
  parser (keyboard, mouse), USB mass storage (BBB, then UAS), and virtio-input.
- Framebuffer virtual terminals (`ttyv*`) with a `vt(4)`-compatible keyboard layer.

**Exit (merges into P6):** a physical machine without a serial port can be driven entirely from the
GOP console and a USB keyboard. Physical machines stay untouched until FreeBSD userland runs end to
end in QEMU ([ADR-0010](adr/0010-qemu-first-development.md)), so the track exits in two steps:
- **In QEMU, now:** on both arches, `/rescue/sh` on `ttyv0` is driven entirely by a USB keyboard
  (keystrokes injected over QMP, the result read back from the screen), with a USB mouse and a
  virtio keyboard present and working. A UFS2 file system on a USB disk (`da0`) passes fsx and then
  `fsck_ffs`, over BBB and over UAS. The amd64 bhyve configuration (`xhci,tablet`) attaches cleanly.
- **On hardware, at P6 bring-up:** the sentence above, on both reference machines, with the X870E's
  PCI xHCIs and the Sky1's ACPI (`PNP0D10`) ones.

**Design.** [USB.md](USB.md) ([ADR-0015](adr/0015-usb-input-vt.md)): xHCI rings whose types say who
owns each slot, transfers completed exactly once, interfaces as the children drivers match, HID as
a bus, one input class under kbd and evdev, and `vt` over a pure terminal emulator.

**Behavior references.** FreeBSD's `sys/dev/usb` (controller/xhci.c, usb_hub.c, input/usbhid.c,
storage/umass.c), `sys/dev/hid` (hidbus.c, hkbd.c, hms.c), `sys/dev/vt` with `sys/teken`, `sys/dev/kbd` and `sys/dev/kbdmux`, and
`sys/dev/evdev`. FreeBSD has no virtio-input driver and no UAS: there, the specifications (virtio
1.2 §5.8, T10 UAS-2) are the reference, and the user interface is the same `kbd`/evdev one.

### Milestones

What each milestone delivered, with its measurements and the fixes made on the way, is in git
(`git log`, tag `exit/u6`; this file as of `ad67714` holds the full record) and in the design documents
named above.

Status: the QEMU exit is met (U.4 and U.5 done 2026-10-24; `ugen`, `hidraw`, `hcons` and `hsctrl`
came with P9). The hardware step is P8's on the Sky1 and P10's on the X870E.

## Track: Mac Pro, Tier 2 (parallel to P10/P11) (M) — parked 2026-11-27

**Goal:** FreeBSD multi-user on the Mac Pro (Late 2013, `MacPro6,1`), from a USB stick, kept
thermally safe ([ADR-0023](adr/0023-hardware-scope-consumer-decade.md), HARDWARE.md §9). Plan,
milestones and what is already measured: [MACPRO.md](MACPRO.md).

- QEMU and host tests first: an Ivy Bridge boot case, the loader's EFI 1.10 tests,
  `platform/apple/mac/description` with the Darwin `_OSI`, `ichwd` for Patsburg, `coretemp`, `asmc` with the
  fan floor policy, `bge` for the BCM57762.
- Then on the machine, when the FreeBSD-fork project's thermal work hands it over: first boot
  through the Startup Manager, the thermal gate (no sustained load before `asmc`'s fan policy runs),
  `bge` and an unattended deploy loop.

Beyond the exit (MP6): Sway, glmark2 and vkmark from packages on the stick, software-rendered on
`gop-kms` until Southern Islands graphics (M-G).

**Exit:** `x86_64-multiuser` from the framebuffer and a USB keyboard; fsx and `fsck_ffs` on the
stick; the device tree against FreeBSD's `devinfo`; 30 minutes of full CPU load with the fan policy.
Correctness only, no performance gate. Southern Islands graphics is M-G's, later.

Parked by the owner on 2026-11-27, before MP4; planned again for Release 2 (2026-12-08). The next step is building the stick image
(MACPRO.md MP4: `ABYSS_ROOT_FREE=16g`, `--root board`) and the owner writing it to a stick of 32 GB
or more.

Status (2026-11-27, merged to `main`):
- **Done:**
  - MP1: the `x86_64-ivybridge` boot case and the EFI 1.10 checks;
  - MP2's interface: Darwin `_OSI` through `platform/apple/mac/description` (ADR-0027);
  - from MP3: `ichwd` for Patsburg, `coretemp`, the device-property applier and `asmc`.
- **Open:**
  - MP0's capture, asked of the FreeBSD-fork project;
  - MP2's corpus tests, which wait for that capture;
  - `bge`.

## Phase 6: FreeBSD multi-user (XL) — done 2026-10-30

**Goal:** stock FreeBSD `/sbin/init` → `rc` → multi-user `login:`.

- Dynamic linking: `rtld` (`ld-elf.so.1`) runs. `mmap` semantics for shared objects, PT_INTERP,
  RELRO, and TLS (`sysarch` FSBASE, `TPIDR_EL0`).
- `libthr`: `thr_new`/`thr_exit`/`thr_kill`, and the full `_umtx_op` set including robust and
  shared-memory mutexes.
- Tier B syscalls, sysctl tree (boot-critical and tooling sets), `kqueue` (all filters used by base),
  pipes, UNIX domain sockets with `SCM_RIGHTS`/`SCM_CREDS`, ptys (`posix_openpt`, `/dev/pts`), and
  `devctl`/`devd` events.
- Credentials (setuid exec, `issetugid`), resource limits, `procctl`, **Capsicum** (capability mode
  and rights), **jails** (basic: `jail_set`/`attach`, path and hostname isolation), and securelevel.
- Shared page `vdso_timehands` (fast `clock_gettime`). `ktrace` (so `kdump` works). `reboot`/
  `shutdown` paths.
- `kinfo_proc`/`kinfo_file`/`procstat` sysctls so `ps`, `top`, `fstat`, and `procstat` work.
- `abi-check` covers every struct crossing the boundary.
- kyua test suite runs nightly, with the baseline recorded.

**Exit:** unmodified FreeBSD 15.1 `base.txz` boots **multi-user** from UFS2 on both arches (QEMU
and bhyve; the physical machines follow in P8). Login works on the serial console and on `ttyv0`.
`syslogd`, `cron`, and `devd` run. The kyua pass rate meets the agreed target for kern/, lib/libc,
bin/, and usr.bin/ in bhyve. The P6 performance suite (boot time, `libthr`/umtx, `kqueue`, UNIX
sockets, ptys, dynamic exec) is within 2% of FreeBSD in bhyve.

**Design.** [MULTIUSER.md](MULTIUSER.md) ([ADR-0016](adr/0016-multi-user.md)): FreeBSD's own boot
recorded as the test plan, processes split into threads as FreeBSD's are, umtx in a host-tested
`sys/umtx`, one readiness type under `poll` and kqueue, a protocol-neutral socket layer with UNIX
domain first, a device trait under the line discipline, typed privilege and Capsicum rights, a
jail tree, and no networking until P7 (`AF_INET` behaves as on a kernel without `INET`).

**Reference configuration.** The P5 machines (QEMU `q35` and `virt`, bhyve) with the USB and input
set, and an NVMe disk holding a GPT with the ESP and a UFS2 root with all of FreeBSD 15.1's
`base.txz`, `/etc` as `bsdinstall` leaves it (`rc.conf` with a hostname, the time zone, `fstab`).
The FreeBSD 15.1 guests boot the same disks for the baselines. The X870E and the Orange Pi 6 Plus
join in P8.

**kyua target** (ADR-0016): for each of `kern/`, `lib/libc/`, `bin/`, and `usr.bin/`, at least 95%
of the test cases that pass on FreeBSD 15.1 in the same machine, with every other failure listed
with its reason.

### Milestones

What each milestone delivered, with its measurements and the fixes made on the way, is in git
(`git log`, tag `exit/p6`; this file as of `ad67714` holds the full record) and in the design documents
named above.

## Phase 7: Networking (XL) — done 2026-11-09

**Goal:** a networked FreeBSD system, in QEMU and bhyve, before the physical machines: board
bring-up (P8) then starts with `ssh`, `scp`, and `pkg` on both of them.

- `ifnet`, packet buffers, Ethernet, ARP, IPv4, ICMP, IPv6 + ND + SLAAC, UDP, TCP (RFC 9293
  baseline, SACK, window scaling, timestamps, NewReno + CUBIC), loopback, `bpf` (for `dhclient`
  and `tcpdump`).
- Socket API completeness for INET/INET6, `sendfile`, multicast basics.
- Kernel TLS in software (`TCP_TXTLS_ENABLE`, `TCP_RXTLS_ENABLE`; TLS 1.0–1.3 records with
  AES-CBC + HMAC, AES-GCM, and ChaCha20-Poly1305, written in-tree) and `sendfile` over it. kyua's
  `sys/kern/ktls_test` rejoins the `sys/kern` target here (ADR-0016).
- Control plane: routing tables (FIB), routing socket, **netlink** (`NETLINK_ROUTE` +
  `NETLINK_GENERIC` as used by 15.x `ifconfig`/`route`/`netstat`), and interface ioctls.
- Drivers: virtio-net (multi-queue, checksum/TSO offload). The physical machines' NICs come with
  them in P8.
- Differential tests against the build server for TCP behavior (packet captures).

**Exit:** in QEMU on both arches and in bhyve, the system obtains an address with `dhclient` and
SLAAC, `sshd` accepts logins, `scp` copies both ways, and `fetch` and
`pkg update && pkg install <curated set>` succeed. Sustained `iperf3` runs complete without stalls
or leaks. The kyua target is met in `sys/kern` with `ktls_test`. The P7 performance suite (TCP/UDP
throughput, request/response latency, connection rate, `sendfile`, CPU per gigabit) is within 2% of
FreeBSD over loopback and virtio-net in bhyve.

**Design.** [NETWORKING.md](NETWORKING.md) ([ADR-0019](adr/0019-networking.md)): the wire
as the specification, checked by differential captures against FreeBSD; all network state per
VNET from the start, with VNET jails and `epair` as the test bed; host-tested crates for packets
(`sys/mbuf`), interfaces and the control plane (`sys/net`), TCP (`sys/tcp`, on a simulated
network), and ciphers (`sys/crypto`); lock-free lookups in a network epoch; FreeBSD 15.1's default
TCP stack and defaults; `vtnet` as the first driver of the `EtherQueues` class; P6's loopback
slice (`sys/inet`) keeping its semantics on real packets.

**Reference configuration.** The P6 reference disk with `bsdinstall`'s lines for a DHCP interface
(`ifconfig_vtnet0="DHCP"`, `ifconfig_vtnet0_ipv6="inet6 accept_rtadv"`) and `sshd` enabled, and a
test overlay with `iperf3` from FreeBSD's packages. QEMU `q35` and `virt` with virtio-net on
user-mode networking; bhyve with virtio-net on a dedicated bridge on the build server, which serves
DHCPv4, router advertisements, and DNS and is the performance peer
(NETWORKING.md §15). The FreeBSD 15.1 guests boot the same disks for the baselines.

**kyua target** (ADR-0019): ADR-0016's target for `sys/net`, `sys/netinet`, `sys/netinet6`,
`sys/netlink`, `sbin/ifconfig`, `sbin/route`, `sbin/ping`, and `sys/kern` with `ktls_test`; test
programs for P7's non-goals (packet filters, tunnels, bridges, VLANs, CARP, SCTP, IPsec) are left
out until their phase.

### Milestones

What each milestone delivered, with its measurements and the fixes made on the way, is in git
(`git log`, tag `exit/p7`; this file as of `ad67714` holds the full record) and in the design documents
named above.

## Phase 8: Board bring-up, Orange Pi 6 Plus (XL) — done 2026-11-10

**Goal:** the P7 system, networked, on the ARM64 reference board, with AbyssBSD's own drivers for
its firmware, SoC, and NIC, and the board gating every phase from here on
([ADR-0010](adr/0010-qemu-first-development.md)). The phase was planned for both physical
machines; on 2026-11-10 the X870E's half moved to its own phase (P10), after the board is hardened
(P9). The items below that name the X870E, and the exit criteria not yet run on the board, moved
with them.

This is the first contact with real firmware. The clean-room specifications
(`~/Projects/OS/chinese-wall/specs/`) and the Q8B experience show that arm64 SoC firmware describes
clocks, resets, and power partly outside standard ACPI, and is sometimes wrong. The driver model
gains what that needs ([DRIVER-MODEL.md §16](DRIVER-MODEL.md#16-phasing)), held to the board
corpus rather than designed in the abstract.

- **Ground truth.** The Orange Pi 6 Plus's Linux and FreeBSD state captured into
  `tests/corpus/opi6p/` (MULTIUSER.md §15) before anything else runs on it; the X870E's tables,
  `pciconf`, and `devinfo` from FreeBSD 15.1 beside Fedora. Both machines' ACPI tables in the AML
  corpus, loading without warnings.
- **Deploy.** The Orange Pi 6 Plus boots AbyssBSD from USB, then its NVMe is reimaged with AbyssBSD
  and a FreeBSD baseline. The X870E: `cargo xtask deploy --machine x870e` onto the media NVMe only,
  by serial number; FreeBSD 15.1 beside it for baselines.
- **Driver-model extensions** (DRIVER-MODEL.md amendments of 2026-10-27), each host-tested against
  the corpus before it touches a board:
  - the platform description (§5.5), with the Sky1 entries (CIX's `CLKT`/`RSTL`/`RSVL` tables) and
    any the X870E needs;
  - the Order and Power edge kinds, and the new edge sources (`_DSD` references, `FixedDMA`, pin
    resources, serial-bus and GPIO operation regions) (§6.1);
  - the `Clock`, `Reset`, and `PowerDomain` provider traits and their first providers, including
    SCMI over whichever transport the Sky1 DSDT uses (§8.5, §9.3, §17 question 7);
  - `PciFunction::acpi_companion`, and firmware-shared and declared-shared ranges (§5.2, §8.1);
  - the firmware store (§8.6), if a P8 driver needs an image.
- **Drivers** for what both machines need to reach multi-user: storage, USB (PCI and ACPI xHCI),
  console, watchdogs, RTC, and their NICs (HARDWARE.md §4, §5; P7's stack over e1000e, igc, and
  Realtek RTL8126, the Orange Pi 6 Plus's only NIC), and the Sky1 controllers (GPIO, I2C, pin
  control) the dependency graph shows they depend on. No node may stay in `Waiting` without a
  named reason.
- The USB track's hardware exit on both machines.
- `cargo xtask perf --platform x870e|opi6p`, and kyua's arm64 baseline on the Orange Pi 6 Plus.
- The Radxa Dragon Q8B is Tier 2: its platform-description entries are welcome but not gating.

**Exit (as planned for both machines):** the `<arch>-multiuser` scenario passes on both machines (on the X870E from the
framebuffer and a USB keyboard alone). fsx with `fsck_ffs` passes on their NVMe and on a USB disk.
Their device trees match FreeBSD's `devinfo` wherever FreeBSD has a driver. The kyua target is met
on the Orange Pi 6 Plus. Every component of every suite so far is within 2% of FreeBSD on bare
metal on both machines (the Orange Pi 6 Plus per core class), P7's over their physical NICs too.

### Milestones

What each milestone delivered, with its measurements and the fixes made on the way, is in git
(`git log`, tag `exit/p8`; this file as of `ad67714` holds the full record) and in the design documents
named above.

**Held on the Sky1 (2026-11-10):** multi-user, networked, from its own NVMe (the Samsung 990 PRO,
EFI `Boot0007` by BootNext from FreeBSD, which stays the default boot), root over `ssh`, the
kernel updated in place; CPU frequency (`acpi_cppc`) and thermal zones as under FreeBSD. kyua,
fsx, the `devinfo` comparison, and the performance gate moved to P9; the X870E to P10.

## Phase 9: Sky1 hardening (L) — done 2026-11-25

**Goal:** the Orange Pi 6 Plus as dependable as FreeBSD on it, before the second machine comes up:
no hangs, no reboot loops, nothing that needs the screen, and P8's remaining exit criteria met.

Met. What was built, how it was checked, and the numbers are in git (`git log` on the paths
named), in [IOMMU.md](IOMMU.md) §18 and §19, in [BUILD-AND-TEST.md](BUILD-AND-TEST.md), and in
`tests/perf/board/results/`: the bring-up defects, the SMMUv3, the rest of the board (GPIO, I2C,
RTC, PD controllers, `hcons`/`hsctrl`, `apei`, `sky1_gpt`), driver selection
([ADR-0021](adr/0021-driver-selection-and-modules.md)), the desktop and development software's
device interfaces, system calls and subsystems, kyua on the board (all four areas met), the board's
performance harness and gate (ten fresh-boot runs of `p2` and `p4` to `p7` against the golden
FreeBSD runs in `tests/perf/board/golden/`: every component passes on every core class), and the
defects the gate and the boot tier found (the TCP reset to a live listener, `77c4e93`; the
`aarch64-el2` NVMe INTx hang, `81b276a`). Defects seen once and not reproduced (the board's reset
failure, the held-key `vt` hang) are recorded in compat-deviations with what a next sighting needs.
Left where they were: graphics (M-G); sound, the MAC framework, ACPI sleep, buttons, the battery,
the AC adapter, `/dev/acpi` (M-D); GELI and `crypto(9)` (M-Z); video codec and NPU (post Day 1).
Not planned: `pf`, `ipfw`, `vlan`, `lagg`, IPsec, NFS, `procfs`, `spigen`, kernel dumps, swap (P11).
(Several of these are taken up later: [RELEASE2.md](RELEASE2.md) §10.)

**Deferred, to pick up when something needs them** (none gates a phase; each is recorded where
named):
- Benchmarks behind inside passing components: `p7` `tcp.rr.lo.p50` (1.40 on the big cores),
  `tcp.lo.s4` (1.17 to 1.27), `tcp.connect.lo` (1.04); `p6` `pty.raw` (1.04, big) and `thr.rwlock.t2`
  (1.23, little); `p2` `page.miss.t1` (1.04 to 1.05), and on the little cores `mtx.t4` (1.26, an unfair
  mutex at four threads: the time is a coin), `rw.wr.t4` (1.15) and `sx.wr.t4` (1.03). Pick up when a
  component's geometric mean nears its 2% gate.
- The little cores' code layout: the linker's placement moves a benchmark 20 to 60% either way.
  Until something controls it, small changes there are compared by instructions executed (PMU event
  `0x08`), not time.
- `kevent.pipe1000` is 7% slower after `p5` in the same boot (each knote's filter is its own
  allocation).
- `apei`'s `hest` (error-source records) when a machine with a HEST arrives; `sky1_gpt` as an event
  timer when an idle state stops the cores' timers; its interrupt (compat-deviations, Device tree).
- nvme(4) under INTx: an admin command that times out, and a queue in recovery (compat-deviations,
  Drivers). Pick up with interrupt-driven admin commands, or when a controller without MSI-X turns up.
- Small gaps (compat-deviations): `ichsmb` names, the old `mount(2)` for cd9660, writing BSD labels,
  `glabel`'s `label/` names, USB isochronous transfers and alternate settings.

## Phase 10: Board bring-up, X870E (L) — done 2026-11-30

**Goal:** the hardened system on the AMD64 reference machine
([ADR-0009](adr/0009-amd64-reference-machine-ryzen-x870e.md), HARDWARE.md §5), gating from then on.
This is P8's X870E half (P8.2), with its ground truth already in the corpus (P8.0).

Done (git, HARDWARE.md §5; 2026-11-23 to 25): AbyssBSD on the media NVMe (WD SN740,
serial 24413C804394), booted unattended by BootNext, with stock FreeBSD 15.1 beside it; `cargo xtask
deploy --machine x870e` for kernels, checked by serial number (BUILD-AND-TEST.md; proved on the
Orange Pi and, 2026-11-25, on the X870E: 30 s to come back with the same hash); the loader's persistent log on the ESP; `hwpstate_amd` (CPPC through
the firmware's FFH registers), `amdsmn` and `amdtemp`; `rge` on the RTL8125D revision 1; `p2` against
stock 15.1. Open:

- **Drivers:** `rge` on the RTL8125D revision 2 (programmed, host-tested only) and the other RTL8125
  revisions; `amdsbwd` on the machine (host-tested only); `acpi_cppc` on amd64 if a machine needs it
  (the X870E's frequency is `hwpstate_amd`'s); and whatever else multi-user needs.
- **Defects:** one dark-screen hang after a reboot (no log; a non-reproducer, not seen in about
  30 reboots since, until it happens again). HD Audio's ring memory was checked on the machine
  2026-11-25 (compat-deviations). The `xhci` `StoppedLengthInvalid` messages were the answers to the driver's own
  Stop Endpoint commands as the USB stack closed its pipes at shutdown: not logged any more.
- **Performance:** `p2` at one clock (both sides at 3000 MHz, `P2_PIN_MHZ`; stock boosts to 5.2 GHz
  and AbyssBSD ran 5465, so unpinned runs compare boost behavior) passes: geometric mean 0.645, every
  component under the bound after `tlb.shootdown` answered before invalidating (1.035 to 0.992).
  `p4` to `p7` (2026-11-26, `tests/perf/x870e/perf-x870e.sh`, 3 runs, both sides at 3000 MHz, `p7` over the
  RTL8125 to the build server): geometric mean 0.835, 12 of 16 components pass. Over the gate: `sig`
  (`sig.deliver` 1.39, 1.23 after loading the handler's clean FPU state from one kept image),
  `syscall` (`getpid` 1.05 to 1.08), `vm` (faults 1.13 to 1.17), `udp` (`udp.tx.small` 1.49). Outliers
  inside passing components: `tcp.cpu.rx/tx` 3.7 to 5.1: real (checked 2026-11-26 with `iperf3`'s own
  `rusage`). Stock's `re0` (the `realtek-re-kmod` port, since 15.1 has no RTL8125D driver) offers `TSO4`,
  `TSO6` and `LRO`. TSO4 is now in `rge` (the delta spec's large-send descriptor; on by default on the
  RTL8125D rev 1, `hw.rge.tso` for the others until each is checked on its hardware): `iperf3`'s send-side
  CPU 1.48 to 0.65 s (stock 0.29), `tcp.cpu.tx` 3.65 to 2.95, `p7` geomean 0.960. What is left is the
  receive path (measured with temporary timers in `service`, the profiler's samples being skid): per
  frame at 1 Gbit/s 2.6 µs in `rx_take`, 0.9 µs in the stack (`deliver`), 0.5 µs a status read and 3.4 of
  them an interrupt; stock's whole stack is 1.3 µs. `rx_take` allocated and zeroed 2 KB every call
  (1.8 µs): fixed, `service` 14.5 to 8.7 µs, but the interrupt rate rose from 26,000 to 37,000 a second
  (less to find at each), so `tcp.cpu.rx` did not move (3,628 ns, stock 806 to 1,061). The cost is per
  interrupt and per call, about one frame each: it needs batching (the status read once an interrupt,
  receive polled while frames keep coming, or the controller's moderation timer, which the spec does not
  describe), and a leaner per-frame path (three copies and two allocations). `udp.tx.small` 1.50 (330 ns a
  packet more on transmit; bhyve profile, flat: the global network lock and its guard's drop 6.6%, `bpf`
  with the DHCP client's reader 10%, privilege checks and credential lookups about 4% (the send path took
  the process credential's lock five times a packet: now the thread's own, 1,042 to 972 ns, 1.41), the
  uptime read, route lookups). Then software LRO.
  **Network lock (2026-11-26):** an Ethernet frame now leaves `ip::send` after the lock is let go, not
  through the lock's frame queue (`output_direct`): `udp.tx.small` 972 to 913 ns, 1.30, `udp` 1.053.
  Sending faster exposed a lost transmit doorbell in `rge`: a frame left in the ring until the next
  `TXSTART` write (a connection attempt's one SYN, a second: `tcp.connect.net` 52 times stock; found with
  a capture on the peer and timers in the driver; the older kernel has the same loss, rarer). The tick
  thread now looks every millisecond while frames are in flight and rings again for one nothing has taken
  (`watch_doorbell`): 10 of 10 runs clean, `tcp.connect.net` 0.935.
  `udp` needs `udp.tx.small` at about 800 ns (1.14: the other three are 1.00, 0.98 and 0.97); it is at
  905 (sender-side `iperf3`, 3000 MHz). On the hardware the profile puts about 300 ns of each packet in
  `rge`'s `tx` spinlock section (the profiler's ticks land after the `sti`): the doorbell is an uncached
  write. Tried: `sfence` for `mfence` before the doorbell, the watch flag tested before it is swapped,
  a push count for a clock read: 914 to 906 ns. Taking transmit-complete interrupts away: 937 (slower; the
  sender must reap), so the interrupt thread is not what holds it. Left: the stack's own small items
  (`bpf` with the DHCP client's reader, route lookups, the uptime read), and sending without a doorbell
  for a frame queued behind another (`xmit_more`).
  **Cached way out (2026-11-27):** timestamp-counter probes through the whole send (one clock read per
  mark, so the slots add up; 3000 MHz, 993 ns a packet with them in) put 740 ns in the kernel's send and
  250 outside it, no stage over 14%: the driver's `bpf` tap 100 ns (the DHCP client's filter ran through
  `Chain::copy_out` a few bytes a load), the network lock with the neighbor search 79, the route lookup
  under the epoch 51, the IP header 40 + 33, the mbuf and headers 88, the socket and PCB locks 56. The
  doorbell is a posted write that the next locked instruction waits for (about 80 ns): ringing it every
  fourth packet raised the rate 10%, but moving it last in the driver only moved the wait to the
  descriptor's reference drop at the system call's exit (stock's `fdrop` has it too), so it is no gain
  without removing every locked instruction after it. The FreeBSD design that does cut the stack's share:
  `udp_send` on a connected socket passes `inp_route` to `ip_output`, which keeps the route and the
  neighbor (`ro_lle`) and checks them against the FIB's and the table's generation. A datagram socket
  now keeps its last way out (`TxRoute`: interface, MTU, offloads, the neighbor's address and expiry, and
  the device) and sends to the same address from it while the tables' generation (counted when a holder
  of the network lock changes them; the way out, which only touches ARP's counts, does not) is the one it
  found and the neighbor is unexpired; the entry's `used` flag, which ARP's timer reads, is set without
  the lock. No route lookup, epoch section, network lock or neighbor search per datagram, and the
  driver's `Arc` clone is gone from that path: `udp.tx.small` 905 to 767 ns (10.4 million datagrams in 8 s).
  TCP's output still takes the full path. A datagram up to 256 bytes is copied in on the stack, and a
  `bpf` program's loads read the first mbuf when the bytes are there: 767 to 735 ns (stock 700 to 860).
  **Receive mitigation (2026-11-27):** `tcp.cpu.rx` was 3631 ns a segment against stock's 803 (4.5x) with
  the `rge` interrupt at about 86,000 a second, one or two frames each. Each interrupt cost about 3 of its
  4.7 us in device register accesses (the status read that acknowledges, the mask, the unmask), not in the
  stack. Stock's `re` gets the same relief from its interrupt moderation timer; `rge` has none that holds
  at this rate, so the driver does what a NAPI-style poller does: when an interrupt arrives within 40 us of
  the last one's end and took frames, the handler leaves the controller masked and looks at the ring every
  30 us (a timed wait, at most 64 rounds, until a round finds nothing), then acknowledges and unmasks.
  Interrupts fell to about 2,000 a second; `tcp.cpu.rx` 3631 to about 1080 ns (1.35x, noisy) and the
  component `tcp` 0.932. A frame that arrives in one slot piece is copied once, from the slot into mbufs
  (was three copies and two allocations). Lessons: (1) the status must be acknowledged again before the
  unmask; skipping that second acknowledge left bits set and the next frame's interrupt was lost until the
  one-second tick (`tcp.connect.net` 4x, 26 ms stalls); (2) the poll period is a latency tax on ACKs: 100 us
  made `sendfile` 1.67x, 30 us with the 40 us gap brought it back to 1.000. Measured only on the RTL8125D;
  the RTL8126, `igc` and `virtio-net` do not poll. Left: software LRO for the per-segment stack cost
  (`tcp.cpu.rx` 1.35x, `tcp.cpu.tx` 1.4 to 1.6x and noisy, `tcp.rr.net.p50` 1.06x).
  **Software LRO (2026-11-27):** stock's `re0` runs `tcp_lro`: at a gigabit it merges 13 segments
  into each TCP input and sends one ACK per 15 segments; we ran TCP on every segment and acknowledged
  every second. `sys/net/src/lro.rs` merges as `tcp_lro_condense` does (IPv4 TCP with checksums the
  device verified, timestamps only, ACK and PSH only, in order, no forwarding), with the merged frame's
  checksums rebuilt from each segment's own; `rge` offers `IFCAP_LRO` (on, as `re`), and since its
  30 µs poll rounds see about 2.5 frames, keeps a connection's frame across rounds for up to 100 µs
  (`tcp_lro_flush_inactive`'s mechanism), sending at each round what carries a PSH. 18 segments a
  merge, one ACK per 23. Pure ACKs were at first not folded: folded, our sends to the build server lost data. The cause was
  `rge` (below), and they are folded now, as FreeBSD does. `p7`
  (3 runs): every component passes, geometric mean 0.849, `tcp.cpu.rx` 1.50 to 0.89.
  **tmpfs storms in the harness (2026-11-28, 2026-11-29):** `fs.tmpfs.create`/`rename`/`unlink` were
  1.07/1.10/1.20 in `p5`; in a probe (fresh tmpfs, steady rounds) ours is level (0.99/0.98/1.04; a
  10,000-entry directory in the same mount adds about 2% to ours only, misses in the mount's vnode table,
  `Mount::vget`). Most of the extra was rc's background fsck: its `sleep 60` ends about 69 s after boot,
  when a run started at 27 s (as the harness started them) reaches the storms, about 10 ms of work.
  AbyssBSD, a fresh boot each (medians of 3): started at 27 s 1205/1377/1077 ns, at 92 s 1094/1247/948; at 20 s
  and 34 s, storms 7 s before and after that end, 1062-1116/1235-1278/945-967 (3 each); at 27 s with the
  waiting shell and `sleep` killed, 1109-1140/1231-1307/942-950. Stock started so its storms ran 1-2 s
  after its own sleep ended showed nothing (3 runs). `perf-run.sh` now waits for the background fsck to
  finish, on both sides. Its `fsck_ufs` starts with `sync()` (traced on AbyssBSD), and `p5` keeps its UFS
  scratch mounted through the tmpfs suite. By hand, with a tree just extracted on that UFS, one `sync` during
  `storm2` on tmpfs made about 25 rounds of 1,000 files around it some 17-22% slower than the run's median on AbyssBSD
  (1154-1198/1301-1350/979-1012 ns; both of 2 runs; none in 1 run with the UFS clean), and no such stretch on
  stock (same binary, 3 dirty runs). Shorter slow stretches came before the `sync` too. So write-back on UFS
  costs AbyssBSD's metadata operations on tmpfs, and stock's not (open: why). That this is what the early
  runs met is inferred: no suite run was traced round by round. The measured clock check of 2026-11-28
  passed without measuring when the `ubench` pushed had no `clock` mode (the build server's
  `~/abyss/perf/ubench`, of 2026-11-26, has none); it now needs its three readings. The early and late runs
  above had no measured clocks either. `p5` after both (clocks measured): `fs.tmpfs` 0.938, `fs.ufs` 0.761;
  `create`/`rename`/`unlink` 1.05/1.07/1.16, and 1.00/1.05/1.09 in a run just before (clocks not measured).
  All their confidence intervals include 1.00. Runs on either side fall near one of two levels (stock about
  980/1130/806 or 1035/1200/885; ours mostly 1095/1245/955, once 1038/1139/862), so the medians of 3 move
  with which level each run took. Next, if taken up: a profile of the storms under UFS write-back; more
  runs, or what picks the level, to measure the rest. The `aarch64` boot case's failure in
  `tests/user/signals.c` (the FP-state check) was the test's, fixed 2026-11-29: it expected a handler to start
  with the initial FP state, as on amd64 (`fpstate_drop`); FreeBSD 15.1's arm64 `sendsig` copies the registers
  into the context and leaves them, as ours does. The `aarch64` and `x86_64` boot cases pass. The check that a
  context the handler changes comes back is still amd64's only.
  **stat (2026-11-28):** against stock's profile the lookup itself was level; the gap was around it. A path
  argument is copied into an uninitialized buffer in the system call's frame (`user_path!`, ccc3e2f; FreeBSD's
  `cn_pnbuf`), not zeroed and returned through a result; a lookup reads whether its process has a root of its
  own with no lock (`ProcRoot`, FreeBSD's `pwd_rdir` under SMR) and makes the usual start in the caller's
  frame (fd179a0). Probe (tmpfs, `a/b/c/file`): hit 282 to 255 ns, miss 227 to 199 (stock 258, 211-218).
  `p5` (3 runs, clocks measured): `fs.tmpfs.stat.hit` 0.964, `.miss` 0.895, `fs.ufs.stat.hit` 0.964, `.miss`
  0.950; fs.tmpfs 0.933, fs.ufs 0.764. Not done: `stat` still builds an `Attr` and then a `Stat` (FreeBSD's
  `VOP_STAT` fills the caller's); tmpfs create/rename/unlink still 1.07-1.20 in the suite.
  **Clock check and unix.rights (2026-11-28):** the x870e runs measure each side's clock (`ubench clock`)
  before and after the suites (bcddaa4): `dev.cpu.0.freq` reads the level cpufreq believes in, and a write
  it thinks changes nothing leaves the package boosting at 5.45 GHz. A by-hand pin wrote 2900, between
  stock's two levels (4700, 3000), and so did nothing: that, not a fast mode of stock's, was its 305 ns
  `unix.rights`. Both sides measured at 2989-2994 MHz: `unix.rights` 1.055 (576 vs 608 ns), the reader
  the bottleneck on both. Its time is spread: the receive path about 75 ns over stock's and close about
  30, against 38 ns stock spends spinning on its contended socket lock; syscall entry and user copies
  even. No one design difference found; left open.
  **tmpfs storms and kevent (2026-11-28):** access checks read a node's permission bits (`Node::perm`), not a
  copy of its whole attributes (9a63d8e, 876b7e1): tmpfs create/rename/unlink per file 1015/1210/900 to
  973/1114/805 ns in isolation (stock 940/1085/766); in the suite both kernels run 9-21% slower than in
  isolation, ours a little more, so those three still read 1.06-1.11 (tried and dropped: a tree-keyed
  tmpfs directory, slower; a larger name cache, no change). `event.kevent`: an object's waiters and a
  kqueue's state under preemption-only locks (62fc843; both are thread-context only, as FreeBSD's sleep
  mutexes), a scan's output buffer not zeroed whole (153c305), and a pipe's times from a coarse clock
  taken at statistics ticks and idle exits (58c1c06, FreeBSD's `getnanotime` in `pipe_timestamp`; 8 ms
  precision where FreeBSD's is 1 ms). `p6` (3 runs): `kevent.pipe1` 1.113 to 0.953, `pipe1000` 1.139 to
  0.961, `poll1000` 0.625, `select1000` 0.589, event 0.744, geometric mean 0.623.
  **fs.ufs write and create paths (2026-11-28):** `seq_write` was waiting on a fixed 16 MiB of writes
  in flight with a wakeup at every finished write; FreeBSD sizes `hirunningspace`/`lorunningspace` from
  RAM (26/17 MiB on 64 GiB) and wakes writers only at the fall to the low mark: adopted (30837e1).
  `extract` was a uniform ~10% of create-path CPU, not leftover work (a 35 s settle changed nothing).
  Profiled by subsystem against stock with DTrace, the shares that differed went one by one: the
  fragment search a word at a time (scanc's cost, d226472), dirhash names in one buffer per directory
  (d0ba099), check-hashes with the crc32 instruction (68f7c7d), soft-update items in a chunked slab
  with generation ids (d792e63; a ring indexed by id first grew to 32 MiB behind a long-lived item and
  panicked). `p5` (3 runs): extract 1.153 to 1.016, seq_write 0.887, create 0.838, rename 0.640,
  `fs.ufs` 0.774, `fs.tmpfs` 0.971. Left: `stat.miss` 1.07, tmpfs rename/unlink/create 1.16-1.28
  (noisy).
  **One status read reverted (2026-11-27):** reading `rge`'s status once a service episode (8ae7352)
  passed the pinned gate, but at full clock it lost receive interrupts: connections to the build server
  took 1 to 100 ms each (a SYN-ACK or a byte waited in the ring until TCP retransmitted), found with
  `ktrace`/`kdump -R` and bisected against saved kernels. The status is read again before each unmask.
  `p7` (3 runs): `tcp.connect.net` 1.061 (was 1.146), `tcp.cpu.tx` 0.91, `udp` 0.996, every component
  passes, geometric mean 0.858; full-clock connects 200 us. Driver changes get a full-clock check too.
  **p7 passes with moderation (2026-11-27):** `rge` now runs the RTL8125D as Realtek's driver does, in
  the per-vector interrupt mapping with moderation word 0x00140014 (`hw.rge.vectored=0` turns it off).
  Sending small datagrams, 140,000 interrupts a second to 11,500 (stock 11,000). `p7` (3 runs):
  `tcp.cpu.tx` 1.38 to 0.60, `udp` 0.993 (`udp.tx.small` steady at 1.010), `tcp.rr.net.p50` 0.943,
  every component passes, geometric mean 0.819. Open: `tcp.connect.net` 0.957 to 1.146 (about 30 us a
  connection, the moderation delay on the handshake), the scheduler's one-CPU-only CPU sets and missing
  periodic balance, and `netstat`'s `Oerrs` not showing the driver's `oerrors`.
  **TSO, ACK folding, interrupts (2026-11-27):** `rge` refused every TSO frame longer than its 9,212-byte
  jumbo frame: the length check came before the TSO branch and the tap, and `netstat` does not show
  the driver's `oerrors`. Sending at a gigabit, 5,600 retransmissions in 10 s and TSO frames of two
  segments; found by capturing both ends. A TSO frame is now held to the large send's limits (64,000
  bytes, 64 segments): no retransmissions, 43 KB frames as stock's. With that, LRO folds pure ACKs
  (434,000 ACK inputs to 147,000 in 10 s). The status register read costs about 3 us over the
  chipset; it is read once per service episode now. `p7` (3 runs): `tcp.cpu.rx` 0.54, `tcp.cpu.tx`
  1.38 (stock's CPU went down with ours), `udp` 1.028 (fails: `udp.tx.small` 1.14, bimodal by
  placement). Open, the cause of both: stock's driver is Realtek's own (`if_re.ko` 1.102.01, from
  `realtek-re-kmod`), which takes 11,000 interrupts a second sending small datagrams where `rge`
  takes 140,000, its task thread on a CPU outside the class (15% of a CPU, ours 45%). It runs the
  RTL8125D in the per-vector interrupt mapping (`INT_CFG0` bit 0, 0xD00 to 0xD18) with moderation
  word 0x00140014 at 0xA00; in `rge`'s single-vector mapping that word does nothing. Also open: the
  scheduler honours a CPU set of one CPU only (`uthread::bound`), and has no periodic balance
  (ULE's `sched_balance`): a busy thread that starts beside the interrupt thread stays there.
  **pty passes (2026-11-27):** `pty.relay` was 1.31. The harness's stdin is at end of file, so the
  relay's `poll` returns at once on both kernels and it never sleeps there; it is the bottleneck,
  100% busy. Profiled (ours `abyss.prof`, stock `lockstat` and DTrace), it spun a third of its time
  on the terminal's lock: the writer took it per 256-byte chunk and, its copy between chunks short,
  took it again before the backing-off relay looked. Stock's writer spins about as often as its
  reader. A writer's output and a master's read now move 1 KB per hold: 8.7 to 6.6 us per 4 KB.
  FreeBSD's granularity (256, a block per read) gave 12.0, and taking blocks off to copy unlocked
  (`ttyoutq_read_uio`) 10.2: each hold is a handoff. Also as FreeBSD: a master's read wakes writers
  once at its end, `poll` on pipes, terminals and masters registers only when nothing is ready (the
  other poll routines still register always), and mirrors notify only on a change. `p6` (3 runs):
  `pty.relay` 1.001, `pty.raw` 0.461, every component passes (pty 0.755).
  **vm passes (2026-11-27):** split in userland on both kernels at 3000 MHz, the gap was in the new
  page's path: not teardown (`munmap` 27 ns a page against stock's 46), not superpages (stock with
  `vm.pmap.pg_ps_enabled=0` scored the same), not the shared fault path (a write fault on a resident
  page matched). Timers with a fence after the zero (else `rep stosb`'s store drain lands on the next
  locked instruction) put the object's `BTreeMap` at 205 cycles a lookup and 371 an insert. An
  object's pages are now in `lib/base/radix`, a 16-way radix tree as FreeBSD's `pctrie`: anonymous fault
  629 to 550 ns (stock 580), copy-on-write 704 to 615 (stock 665). `p4` (3 runs): every component
  passes, `vm` 0.952, geometric mean 0.906. The stock side's pin had been a no-op when cpufreq
  believed it already at 3000 MHz (the package boosted to 5.47 GHz): the runners write another level
  first; older stock columns are suspect unless `getpid` is about 64 ns.
  **sig, syscall, vm (2026-11-26, audited against FreeBSD's source):** `p4` at 3000 MHz went from
  `sig.deliver` 1.23 to 1.13, `getpid` 1.06 to 1.04, `vm.fault.anon` 1.13 to 1.07, `vm.fault.cow` 1.13 to
  1.08, `vm.mmap` 1.06 to 1.05 (frame filled in place, `sigreturn` without a save and a second zeroing,
  one tree walk per insert, a bare `cli` on the syscall exit). The deltas that remain are design
  differences, not tuning: (1) FreeBSD's FPU is lazy (`fpstate_drop` on delivery, a copy and no `xrstor`
  on `sigreturn`, a reload only if user code touches the FPU) where ours loads eagerly both ways
  (60 to 110 ns); (2) an object's pages are a `BTreeMap` walked twice and locked three times per fault,
  where FreeBSD does one `pctrie` descent in one hold, and `munmap` teardown sits in `vm.fault.anon`'s
  timing; a fixed-leaf radix tree would fix both; the copy-on-write chain walk clones an `Arc` and
  relocks per level; (3) the system call's three nested Rust frames, the `Call` struct through memory,
  and the thread pointer chain walked three times (about 8 cycles). The stock side's pin did not hold in
  2 of 3 runs once (36 ns `getpid`): check `freq=` in the logs against the numbers.
  **Lazy FPU (done, same day):** ownership as FreeBSD's `fpu.c` (`sys/sched/src/fpu.rs`): a thread's
  state is live in the registers, in its area, or the initial one (dropped), CR0.TS set unless live, #NM
  loads (`sched::device_not_available`), a switch out saves only live registers, delivery drops the state
  and `sigreturn` copies into the area; exec drops; firmware calls use `sched::simd`; ptrace and core
  dumps materialize the area. `p4` (3 runs): `sig.deliver` 1.13 to 0.878, `getpid` 0.92, `proc` 1.009;
  `vm` 1.046 is the one component left over the gate (`fault.anon` 1.07, `fault.cow` 1.08). Still to
  do for `vm` (measured on the machine with rdtsc probes, since removed): the page tree is not the gap
  (`insert` under the lock 220 cycles of 1400 in `fault::resolve`); allocating the page is 870, of which
  zeroing a cold page 510 (330 hot): the 64 MiB region is freed to the buddy allocator past the 64-page
  per-CPU cache, so pages come back cold. A 1024-page cache (refills and drains of 64) took `fault.anon` 428
  to 406-416 ns unpinned. Copy-on-write fault (`resolve` 1420 cycles: the page copy 840, the insert 217,
  the rest, 365, the lookup through the shadow): the lookup now reads the shadowed object with the shadow's
  lock held (one cycle, no clone). Six pinned runs: `fault.anon` 1.039, `fault.cow` 1.067, `mmap` 1.008, `vm`
  1.037, the one component of `p4` still over the gate; the rest pass (`sig` 0.889, `syscall` 0.993, `proc`
  0.959). Tried and dropped: taking a run from the high end of a merged block (the pages freed last,
  which should be the warm ones): no change (`fault.anon` 409-416 ns, `fault.cow` 453-473), so page reuse
  order is not the gap; a 4096-page cache was no better than 1024. Still to
  do for `sig`: build the frame from the thread's area without the extra copies. `xsaveopt` is not used.
  `fs.ufs.fsx` was 2.5: `ftruncate` zeroed and moved fragments on the disk, synchronously;
  it now clears and carries them in the page cache (`truncate_new`), as FreeBSD's `ffs_truncate` works in
  the buffer cache: 0.75, and `fs.ufs` 0.837. Mapped writes (`msync`) are still twice stock's cost in
  `fsx` itself. `p3` is bhyve's (it reads `vtbd1` and `nda0`): not run here.
- **Exit:** the `x86_64-multiuser` scenario from the framebuffer and a USB keyboard alone; fsx with
  `fsck_ffs` on the media NVMe; the device tree against FreeBSD's `devinfo`, each difference fixed or
  recorded in compat-deviations; every suite so far within 2% of FreeBSD on the machine, P7's over its
  physical NIC (`p3` and `syscall` as [ADR-0028](adr/0028-x870e-p10-exit-syscall-and-p3.md) decides).
- **Exit status: closed 2026-11-30 (the owner), on the kernel of `feb26ffe`,** tagged `exit/p10`.
  Later commits are results, test scripts and documents; the kernel on the machine (`1acc30d4…`) is
  `feb26ffe`'s.
  - **CI:** passes whole (27 boot cases).
  - **`kyua`:** one boot, no hang or panic. The four target areas meet ADR-0016: `bin` 755 of 767
    (98.4%), `lib/libc` 1,725 of 1,738 (99.3%), `sys/kern` 957 of 970 (98.7%), `usr.bin` 1,049 of
    1,057 (99.2%), with no unlisted failure in them (82.2% elsewhere; 708 unlisted there). Not on
    `271f374a`'s list of failures and failing now: `pgrep-t_test` and the `cputime` limits (both
    listed), and, outside the target areas and not investigated, `mdconfig`'s
    `attach_with_specific_unit_number`, `nvmecontrol`'s `devlist` and `netinet6`'s
    `valid_redirect`.
  - **X870E:** `fsx` on the NVMe (12 runs) passed; `fsck_ffs` found the UFS file systems clean, and
    stock's mounted the root. `p2`: all 10 components pass, geometric mean 0.600. `p4`-`p7`: all
    pass but **`syscall`, 1.040**, which
    [ADR-0028](adr/0028-x870e-p10-exit-syscall-and-p3.md) accepts (`getpid` 67.8, 66.8 and 59.8 ns
    against stock's 64.4, 64.2 and 63.9); `p7`: `sendfile` 1.002, `tcp` 0.834, `udp` 0.997. `p3` is
    exempt here (ADR-0028). Reports: `tests/perf/x870e/results/2026-11-30-feb26ff-*`.
  - **bhyve:** `p2`-`p7` pass all components. **`p2` is a second run:** the first failed `tlb`
    (1.253) with outlying samples on both sides, and it passed in the rerun (0.966), where both sides
    still had outliers. Other builds ran on the server off and on during the rerun; they have not
    been matched to samples. `p3` passed in the first run and was not repeated. **`wakeup` is weak
    evidence here:** AbyssBSD's `p99` stays near 9.1 µs while stock's takes about 7.7 or 9.2-9.5 µs
    from run to run, so the component follows stock's level (1.053, failing, on `271f374a`; 1.012
    now). Neither the gate nor the benchmark has been changed.
  - **Found by these runs and fixed before the results above:**
    - **An IPI could go to the wrong CPU in xAPIC mode** (`ba8f80ec`; the code dates from P2). The
      ICR is two registers, written with interrupts on, so an interrupt that sent its own IPI between
      them changed the first one's destination. Seen as a hang in 2 of about 30 bhyve `p2` boots;
      a ktest that sends from an interrupt in that gap hung the old kernel. xAPIC is bhyve's mode
      here; QEMU's cases use x2APIC. The `kyua` hang below was under bhyve too, so `75b89e87` cannot
      be credited with it alone. The x2APIC's write is now fenced as well (by reading only).
    - `vfs.root_mount_hold` was always empty (`feb26ffe`). It lists the holds now, and the shell
      boot case waits for it, so USB attach messages no longer split the output it expects.
  - **Damage on the X870E's ESP, carried past P10: cause found and
    fixed 2026-11-30; the machine has the new loader.** Stock's `fsck_msdosfs` had found 12 lost cluster
    chains there, 11 of old `PREVLOG.TXT` text and 1 of an old `CMDLINE`. (The "`fsck` clean"
    results here and above are of UFS.) Two causes:
    - **The `CMDLINE` chain: a second mount** (the harnesses wrote it through one, with the ESP on
      `/boot/efi`; they no longer do, and it is `EBUSY` now, [VFS.md §11](VFS.md#11-mounting)).
      Reproduced in QEMU: the first mount's unmount writes back its old FAT entries for clusters
      0-1023. The lost `CMDLINE` was at cluster 563. This also damaged the Orange Pi's ESP.
    - **The `PREVLOG.TXT` chains: the firmware refusing the loader's write**
      ([HARDWARE.md §5](HARDWARE.md#5-board-profile-amd64-ryzen-9-7900x--x870e-aorus-elite-wifi7)).
      Reproduced on the machine, AbyssBSD rebooting into itself with console text to size the log.
      With the old loader the second boot's save (about 180 KB) failed in both of two runs; a
      test loader that recorded each call showed the delete succeed, the one `Write` return
      `EFI_UNSUPPORTED` with 0 bytes taken, after all 352 clusters were allocated and part of the
      data written, then `Close` succeed, and the directory entry stay at size 0. Logs of about
      100 KB saved. **Size alone does not decide it:** of the 11 old chains, 6 begin at a boot's
      first line (126 KB and more allocated) and 5 begin inside a line, as the first of a wrapped
      ring's two parts does, one of those only 74 KB.
    - **Two changes to the test loader each saved 12 logs of 27 to 209 KB with nothing lost** (none
      wrapped): writes of at most 32 KiB from the ring, and one write from a page-aligned copy
      (which also moved the buffer below 4 GiB, from `0xcbee00040` to `0x830d5000`; size,
      alignment, address and memory type are not separated). The loader now writes in 32 KiB
      pieces and deletes a file it could not write whole.
    - **The loader as committed then ran on the machine** (2026-11-30, a release build of `a7540409`
      beside the old one, under a temporary boot entry): 14 boots, 8 of them with the ring wrapped
      (the saved log the full 262,080 bytes). Each time `LOGRING.TXT` said the log was saved,
      `PREVLOG.TXT` had that size, its numbered console lines ran in order to the last one
      printed, and `fsck_msdosfs -n` found no lost cluster. Stock's check afterwards was clean.
    - **Not shown there:** the delete after a failed write (no write failed in the 26 boots with
      pieces or the 12 from an aligned copy); a host test covers it against a fake file only. The
      test entry and files were removed.
    - **Installed** the same day as `EFI/BOOT/BOOTX64.EFI` (SHA-256 `78884a47…`), the old one
      kept beside it as `BOOTX64.OLD` (`72ce2be6…`), both checked after a fresh mount and on the
      raw partition. Its first boot through the usual entry saved the previous log (21,126 bytes)
      and left no lost cluster. The Orange Pi's loader was updated before this fix and writes each
      part in one call.
  - **Earlier on 2026-11-30, on `5c6b600f`** (CI passed whole, `fsx` and `fsck_ffs` passed, `p2` and
    `p4`-`p6` passed all components), before the fixes that followed:
  - **`kyua` on `5c6b600f`:** the four target areas meet ADR-0016 (98.6% to 99.3% of FreeBSD's passes, no
    unlisted failure in them), in three boots:
    - **A hang** after `sys/netinet/so_reuseport_lb_test:basic_ipv6`: five CPUs in `cross_call`, one on an
      address space's map lock, two idle. Nothing held a thread on its CPU through a cross-call, so the
      holder of the one call slot could be switched out and never run again behind a spinner (`75b89e87`,
      with a ktest that stopped the old kernel). The same gap let a thread move between flushing its own
      TLB and leaving "this CPU" out of the shootdown, which would leave stale translations to freed
      pages (found by reading; no failure is known to come of it).
    - **A panic any program could cause:** a netlink request ending its datagram off a four-byte boundary
      underflowed the parser's length (`9c1a9893`).
  - **Runs on the X870E, on `a061f574…`:** `p2` all 10 components pass, geometric mean 0.596
    (clocks not measured); `p4`-`p7` all 16 pass, `syscall` 0.967 (`getpid` 62.5, 65.2 and 59.2 ns against
    stock's 64.6, 64.1 and 71.0), clocks measured; `fsx` on the NVMe as below, 12 runs, passed; stock's
    `fsck_ffs` found the scratch partition and the root clean, and stock mounted the root
    (`tests/perf/x870e/results/2026-11-29-*-final-*`).
  - **CI (`test --tier all` on the build server, `f8d0d9c`): fails** (it last ran at `exit/p8`, 2026-11-10).
    The unit tier passes after a fix (`drm`'s tests shared their mock kernel; 43 of 200 parallel runs
    failed). In the boot tier three cases failed; their logs were kept outside the tree.
    - **`fsx` read stale data on UFS** (`ufs_soft_updates_survive_fsck`, `x86_64`): a mapped read found old
      bytes where zeros belong. Seen once in CI's runs. **Found and fixed 2026-11-29.** The kernel's
      `ftruncate` and `write` drop what `lib/fs/ufs`'s allocator gave (`NewSpace`) when the call then fails,
      and `write` also returned before applying it. A call grows the file's old last fragment (into a new
      place, often) and can then find no space for the new last block; the kernel waits for soft updates to
      free some and tries again, and the second try, finding the block grown, says nothing of it. So the
      block's pages were never carried to the new place or zeroed: what the disk held there, another file's
      or an earlier life's bytes, read back as the file's, and file data could be lost. Any file system
      short of space could do it, with soft updates or without. Since 2026-11-26 (`truncate_new`, 4569af8)
      for `ftruncate`; `write` had the same early return. Both now apply it whether or not the call
      succeeded (as `ffs_realloccg` moves the buffer then and there), and `write` carries each moved
      fragment once. Reproduced on the X870E with `fsx`'s seed 3 on a 32 MiB file system beside a `sync(2)`
      loop (runs of 90-150 s): all 16 runs on unfixed kernels without added checks failed, and all 11 on
      fixed ones passed (2,155 replays on the first fixed build, 1,839 on the committed one). A boot test
      (`ufs_workload`) now grows a file by `ftruncate` with one block free, and fails without the fix. Its
      `write` half passes with the old `write` too: **the `write` change is by reading only** (the path
      needs the second try to grow the fragment and then fail).
    - **`aio`: a group's report was lost** (`x86_64`, `tests/user/aio.c`'s `lio_listio(LIO_NOWAIT)`: no
      `EVFILT_LIO` event). **A kernel race, fixed 2026-11-29** (`e1ed106d`): `lio_listio` looked whether every
      request had finished under one hold of the lock and let go of its extra count under another; the last
      request ending between the two left neither side to send the group's kevent or signal. With a 20 ms
      sleep put between the holds the test failed 5 of 5 on the X870E with CI's symptom; fixed, with the same
      sleep, 0 of 20. A host test ends the last request at each point around the submission's end.
    - **`x86_64-bhyve`: two failures, one behind the other**, both fixed. The `devinfo -u` ktest compared
      bhyve's resource managers with QEMU's recording (a test fault, `c5100ad3`). Past it, `pci_bus_children`
      found `amdsmn` under bhyve's host bridge, which FreeBSD's tree has not: **a kernel fault**, `hostb`
      added `amdsmn` and `amdtemp` under every host bridge where FreeBSD's `identify` routines look at the
      bridge's IDs first (`6736f1ab`).
    - **`x86_64-shell`:** not stalls, as this said before: the harness waits for the output a step expects,
      so any other result ends at its time limit. On `8cd60a5` the 900 s one was the `aio` failure. CI's
      was the `gstat` step, a test fault: `gstat` prints `*` for a disk whose statistics it caught being
      updated, as FreeBSD's does (`f53e1957`). Rerunning the case then showed FreeBSD's
      `pthread_tryjoin_test` failing, 2 of 5 runs: **a test fault** of 15.1's, which joins as soon as the
      thread says it is about to exit. Stock 15.1 fails it 3 of 3 with a slow thread-specific destructor
      added (unchanged, 0 of 3); upstream fixed it (`56a490f9c5e6`). It is a `timing:` case now, and
      `tests/user/threads.c` checks `tryjoin` without timing (`180ad579`).
  - **Not run then:** `kyua`, and the bhyve performance suites: held until the kernel stopped changing.
  - **Earlier in the day:**
  - **Framebuffer and USB keyboard: met** (the owner's report, 2026-11-29; it had not been recorded): at the
    machine's screen and USB keyboard they have logged in as root, rebooted and shut down.
  - **fsx and `fsck_ffs`, NVMe: passed.** A new UFS2 with soft updates on the media disk's scratch partition
    (`nda1p6`), FreeBSD's `fsx`, 12 runs, all `A-OK`: seeds 1-4 in turn, `-N 100000`; seeds 5-8 at once,
    `-N 50000 -l 16777216 -o 131072`; seeds 9-12 at once, `-N 50000 -l 4194304 -c 100 -i 100`. 800,000
    operations, 21 s, no new kernel messages. `fsck_ffs -f -n` then found nothing, under AbyssBSD and again
    under stock 15.1, which also found the root (`abyssroot`, unmounted) clean.
  - **fsx and `fsck_ffs`, USB disk: deferred** and taken out of the exit (the owner, 2026-11-29). Not run
    on the machine.
  - **`devinfo` against stock** (`tests/corpus/x870e/`; attached devices as plain `devinfo` lists them:
    stock 243, AbyssBSD 220; matched by PCI address and ACPI handle with `devinfo -rv`): every PCI function
    and ACPI node with a handle that stock attaches a driver to is in AbyssBSD's tree, with the same driver
    but for the NIC (`re0`, stock's `realtek-re-kmod` port; ours `rge0`) and those below. The differences are in compat-deviations, deferred by the owner until a feature
    needs them (2026-11-29). Resources were not compared. **Met.**
  - **CPU numbering (found and fixed 2026-11-29).** AbyssBSD numbered CPUs in the MADT's order: on this
    machine 0-11 the first thread of each of the 12 cores, 12-23 the second. FreeBSD/amd64 numbers them by
    APIC ID, the boot CPU's nodes rotated to the front at each level, so a core's two threads are neighbors
    (`topo_probe`, `assign_cpu_ids`). Ours now does the same (`lib/firmware/acpi-tables/src/cpu_order.rs`, tested on
    this machine's MADT against stock's numbering; the package, core and thread levels, not FreeBSD's cache
    groups); arm64 keeps the MADT's order, as FreeBSD's does. The scheduler's choice of an idle CPU had
    relied on the old order, so it now prefers, of equally loaded CPUs, one whose core's other threads are
    idle (as ULE compares SMT groups' loads). On the machine: the APIC IDs by CPU are identical to stock's,
    the 24 `acpi_cpu` handles have stock's units, and 4, 8 and 12 unbound spinning processes are on 4, 8 and
    11-12 cores, as before. QEMU's and bhyve's MADTs are already in APIC ID order, which is why no test
    saw it.
  - **The X870E's perf results before that fix did not compare like with like.** `perf-run.sh` (`p4`-`p7`:
    CPUs 0,2,...,14) and `p2` (0,2,...,16) take every other CPU to get one thread of each core. On stock
    they do: 8 or 9 cores. On AbyssBSD they were 6 cores, two (`p2`: three) with both threads in use, and
    the fourth CPU of the list was on the other CCD, where stock's was not. A benchmark bound to one CPU ran
    on one thread of one core on both, though not the same core. One that used several was not comparable,
    and which way its ratio moves is not known. Every X870E run from 2026-11-23 to the fix is affected.
  - **Also (found and fixed 2026-11-29):** our UFS mount did not record the mount point and the mount's
    time in the superblock (`fs_fsmnt`, `fs_mtime`), as `ffs_mountfs` does; each read-write mount now does.
    On the machine, `fsck_ffs` reads them: `/` on the root, a new mount's point and time, unchanged by a
    read-only mount, and the point of one upgraded to read-write. The performance runs above are of the
    kernel before this. With both of this day's kernel changes, `x86_64-multiuser`, `x86_64-bhyve-multiuser`
    and `aarch64-multiuser` pass on the build server, each with its UFS root clean after power-off.
  - **Performance after the fix (2026-11-29, the kernel of `8af1c03`, 3 runs a side;
    `tests/perf/x870e/results/2026-11-29-8af1c03-*`):** `p2`: all 10 components pass, geometric mean 0.592.
    Its clocks were not measured: both sides were asked for 3000 MHz (the bench boot's command line has
    `abyss.bench.pin_perf=88`; the `freq=54xx` in its report is read in the unpinned boot after, as on
    11-25). `p4`-`p7`, clocks measured: 15 of 16 components pass; **`syscall` fails, 1.043** (`getpid`, its
    only benchmark: AbyssBSD's runs 67.2, 67.2 and 60.8 ns, stock's 64.4, 64.1 and 64.6; the gate not
    rerun). Eight more runs in one later boot, unpinned, agreed within 2% (37.8-38.6 ns): the level does
    not change from process to process; why a boot would set it is open. `p3` was not run here. All on one kernel. Both are decided by ADR-0028.

## Phase 11: Self-hosting and hardening = **v1.0 / Day 1 complete** (L) — done 2026-12-08

**Closed by the owner on `dc057fd` (tag `exit/p11`),** with no physical ARM64 run and 3 runs a side
on the X870E accepted ([ADR-0034](adr/0034-v1-closed.md)). The evidence is below.

**Left open at the close:**
- A `sync` that overlaps another does not wait for what the other has yet to write (PHASE11.md,
  P11.1).
- From reading the code, not reproduced: an older copy of a page written during a write-back can
  land last (PHASE11.md, P11.1).
- `fs.suj.par_create` (about 3 times FreeBSD's time) and `swap.in` (1.3 to 1.8 times); neither gates.
- The Orange Pi: nothing run there at the exit, and it still has the old loader.

**Plan:** [PHASE11.md](PHASE11.md), with its milestones. It works back from the v1.0 criteria.
Scope is [ADR-0032](adr/0032-v1-scope-and-performance.md)'s.

- **Self-hosting:** AbyssBSD builds itself (amd64 and arm64) with the pinned toolchain from
  FreeBSD's `rustup-init` package ([ADR-0031](adr/0031-self-hosting-toolchain-rustup.md)), boots
  the result, and rebuilds from it.
- **Swap** and memory pressure: page queues, the swap pager on a GPT partition, the
  out-of-memory kill.
- UFS2 **SU+J** and `fsck` on an unclean boot.
- **Hardening:** tests that hold SMEP, SMAP, PAN, KASLR and kernel W^X; speculation mitigations
  to FreeBSD's defaults; the `unsafe` review and the known-bug list. Loader stack canaries and
  arm64 PAC and BTI only if stable Rust provides them.
- **kyua:** every failure triaged.
- **Performance:** the P11 suite, and every gate in full compliance, with no exceptions. Scheduler
  and lock-contention work where a gate needs it.
- **Documents:** an installation guide, the supported-hardware list, compat-deviations.

**Exit (v1.0):** the success criteria in [VISION.md](VISION.md#success-criteria-for-day-1-v10) are
met.

### v1.0 exit evidence (P11.10, 2026-12-08, `dc057fd`)

All runs are of one kernel. The criteria are [VISION.md](VISION.md#success-criteria-for-day-1-v10)'s,
numbered as in [PHASE11.md](PHASE11.md) §1. The Orange Pi 6 Plus is out of scope (owner,
2026-12-06), so nothing below ran on physical ARM64 hardware; what was last measured there stands
under its own date.

| # | Criterion | Evidence |
|---|---|---|
| C1 | Boots on QEMU, bhyve, physical AMD64 and ARM64 | CI 29 of 29 on both architectures, and the stress tier (600 s each); `install-test` boots both (x86_64 in bhyve, aarch64 in QEMU); the Ryzen 9 7900X / X870E runs this kernel. **Physical ARM64 not run:** last on the board in P11.6 (2026-12-03) |
| C2 | `base.txz` multi-user from UFS2 on NVMe, ESP as msdosfs | X870E; `install-test` on both. `fsx` on the X870E had no failure and `fsck_ffs` from stock FreeBSD found the file system clean. `fsck_msdosfs` of its ESP from stock exits 0 with the hint "Next free cluster in FSInfo block not free", which FreeBSD's own allocator leaves too (`chainalloc` sets the hint without testing it) |
| C3 | `sshd` reachable, `pkg install` works | X870E: key login, `pkg bootstrap` and `pkg install` succeed |
| C4 | AbyssBSD builds itself | amd64 in bhyve: the self-built kernel boots and builds a byte-identical one (the loader differs in its four-byte PE time stamp); 286 unit test groups and `check` pass there; its root passes `fsck_ffs -f` (one `soft dependencies left` line, the open overlapping-`sync` item in PHASE11.md). arm64 self-hosting (P11.8) is out of scope |
| C5 | 90% of FreeBSD's kyua suite, every failure triaged | amd64: 8,098 of FreeBSD 15.1's 8,214 passes in supported subsystems (98.6%), no unlisted failure in the target areas. One elsewhere (`libnv`'s `send_many_fds__dgram`) depends on timing, fails on stock FreeBSD too, and is now listed. arm64 kyua runs only on the board: 99.1% there on 2026-12-03 |
| C6 | No known memory-safety bugs; all `unsafe` reviewed | P11.5's review; `cargo xtask check` holds every file's `unsafe` code to its reviewed digest |
| C7 | Every component within 2% of FreeBSD | Every component passes in bhyve and on the X870E (below). The Orange Pi was not measured |

**C7 in detail.** Ratios are a component's geometric mean against stock FreeBSD 15.1; the gate is
1.02. bhyve ran 10 runs a side (`p11`: 3) and the X870E 3 (boot: 10), at a fixed 3000 MHz except
boot, which both systems run unpinned.

| Suite | bhyve: components, worst | X870E: components, worst |
|---|---|---|
| p2 | 10, `wakeup` 0.969 | 10, `callout` 0.994 |
| p3 | 6, `blk` 0.687 | 5, `blk` 0.999 |
| p4 | 6, `syscall` 1.006 | 13 in `p4` to `p6`, `fs.tmpfs` 0.973 |
| p5 | 2, `fs.tmpfs` 0.891 | (above) |
| p6 | 6, `exec` 0.844 | (above) |
| p7 | 3, `udp` 0.932 | 3, `sendfile` 1.001 |
| p11 | 4, `build` 0.990 | 4, `kbuild` 1.018 |
| boot | in `p6` (0.185) | 1, `boot.kernel` 0.855 |

The closest to the gate is the X870E's `kbuild`. Single benchmarks do not gate, but two are far
off in both places and remain open: parallel creation on a journaled file system
(`fs.suj.par_create`, 2.7 times bhyve's FreeBSD, 3.0 on the X870E) and `swap.in` (1.8 and 1.3).
The X870E reports are in `tests/perf/x870e/results/2026-12-08-dc057fd-*`.

**One interruption.** In the first pass of the X870E boot suite, the runner read the machine as
down just after AbyssBSD's fifth boot and stopped. An `sshd` session had sent nothing for the
runner's 5-second connect timeout. A system call trace of the same stall, reproduced later, shows
`sshd-session` waiting for the reverse lookup of the client's address: the lab's router now and then
does not answer, and the resolver waits 5 seconds. The counts are small and point both ways, as
chance would: in short `ssh` logins AbyssBSD stalled 3 times in about 5,800 and stock not once in
6,000; in 4,000 identical queries to the router from each system on this machine, timed, stock had
3 that took 5 seconds or more and AbyssBSD none. Stock meets the lost reply too, so it is not ours.
The runner now asks twice more before it calls the machine down. The suite was resumed and ran to
10 boots a side.

## Release 2

Plan: [RELEASE2.md](RELEASE2.md), under [ADR-0033](adr/0033-release-2-scope.md). After v1.0:
graphics (M-G), OpenZFS (M-Z), a desktop from FreeBSD's packages configured to approximate M-D, sound
([AUDIO.md](AUDIO.md)), an installer, RV64 (Phase 12, below), and eight behaviors brought to FreeBSD's (RELEASE2.md §7), and readiness
for FreeBSD's packaged base system (§8). Three more machines are planned for it (§9): the Radxa
Dragon Q8B, the Mac Pro (Late 2013) and a Dell OptiPlex 3060. Missing features (a firewall, more
network interfaces, disk encryption, FUSE, and what waits until after) are slotted in §10. Scoria (M-D) and M-U come after it.

## Phase 12: RV64, Day 2 (L)

- `arch/riscv64`: S-mode entry from UEFI, Sv48 paging, traps, SBI (timer, IPI, HSM, SRST), and the
  AIA interrupt controllers (IMSIC/APLIC), all from ACPI (RHCT, MADT RINTC/IMSIC/APLIC).
- `abi` for FreeBSD riscv64 (struct layouts, signal frames, and the syscall convention:
  `ecall`, `t0` number, `a0..a7` arguments).
- Boot FreeBSD riscv64 `base.txz` multi-user on QEMU virt (`acpi=on`).
- **Board bring-up** on the Banana Pi BPI-SM10 (SpacemiT K3,
  [ADR-0017](adr/0017-rv64-reference-board-bpi-sm10.md), [HARDWARE.md §8](HARDWARE.md#8-board-profile-rv64-banana-pi-bpi-sm10-spacemit-k3)),
  once the QEMU exit holds, in the order P8 used for the other boards:
  - save the shipped state (SPI NOR dump, U-Boot environment) and Linux's view of the hardware;
  - get SpacemiT's K3 edk2 port running (UEFI with ACPI), and its tables into the AML corpus;
  - boot from NVMe in the M.2 2280 slot, console on UART0;
  - an RPMI provider for the firmware services, and the platform description (DRIVER-MODEL.md §5.5)
    for whatever the K3 tables get wrong.
- A PERFORMANCE.md rule for RV64 parity, since FreeBSD does not run on the board (ADR-0017).

**Exit:** the P6 exit criteria for RV64 on QEMU, and on the BPI-SM10 if its UEFI+ACPI firmware
works (otherwise the board is Tier 2 and the exit is QEMU's alone). Every HAL change the port needed
is recorded as an ADR or follow-up, which tells us how well the seams held.

---

## Later milestones (post Day 1)

### Moved out of Phase 11

[ADR-0032](adr/0032-v1-scope-and-performance.md); not yet scheduled.

- IOMMU on x86 (VT-d, AMD-Vi) with interrupt remapping, and the SC8280XP's SMMUv2, as units of
  the framework P9 built for the SMMUv3 ([ADR-0022](adr/0022-smmuv3-in-p9.md), IOMMU.md §9).
  amd64 FreeBSD leaves them off by default.
- CPU idle states: `_LPI` (with PSCI power-down states and a broadcast event timer, e.g. Sky1's
  CIX GPT) and `_CST`. Intel HWP. SCMI clients over PCC.
- Suspend and resume (S3 / s2idle), runtime power management, hotplug.
- The installed manuals ([MANUALS.md](MANUALS.md)).

### M-U: Userland

- Decide which base components to reimplement in Rust: init/rc replacement, libc (FreeBSD-ABI
  compatible), core utilities, and the pkg toolchain. Keep binary compatibility as the contract so
  stock and new components can mix.
- Rust `std` support for an AbyssBSD target (or keep `x86_64-unknown-freebsd` as the userland
  target, since we are ABI-compatible).

### M-G: Graphics

Forward design: [GRAPHICS.md](GRAPHICS.md) (draft; it proposes the DRM user interface as FreeBSD's
ports see it, implemented natively, and a step order for this milestone).

- Kernel modesetting interface (KMS-equivalent: CRTCs, planes, connectors, atomic commits, dma-buf
  style buffer sharing, sync files). Decide between FreeBSD/Linux DRM ioctl compatibility and a
  new interface. The decision drives which userland GPU stacks can be reused.
- Drivers: GOP-backed simple KMS, then virtio-gpu (2D, then 3D/venus), then a native GPU: AMD
  RDNA2, which all three amd64 Tier 1 machines have
  ([ADR-0018](adr/0018-desktop-architecture.md), [ADR-0025](adr/0025-graphics-abi-and-native-drivers.md)).
- evdev-compatible input interface: done in the USB track.
- Acceptance is **stock Wayland and Sway** from FreeBSD 15.1 packages, unmodified: on `gop-kms`
  with software rendering, then accelerated on virtio-gpu (Venus), then on the Orange Pi 6 Plus
  (`panthor`) and RDNA2. Each step exits with a `grim` screenshot of Sway showing a `foot` window
  running `fastfetch` and, in another window, glmark2's 3D jellyfish scene with its frame rate on
  screen ([GRAPHICS.md](GRAPHICS.md) §14).
- The desktop (M-D) follows on the same kernel: Scoria's `scoriad` is M-D's acceptance, not
  M-G's ([DESKTOP.md](DESKTOP.md) §15).

### M-D: Desktop

Plan: [DESKTOP.md](DESKTOP.md) under [ADR-0026](adr/0026-desktop-scoria.md), which
supersedes [ADR-0018](adr/0018-desktop-architecture.md).

- **The desktop is Scoria**: a tiling Wayland desktop for gaming, ricing, and streaming,
  written in Rust in this workspace (`desk/`). The `scoriad` compositor renders with Vulkan 1.3
  only, `scoria-sup` supervises the session and owns its one libucl configuration, and components
  talk over one typed protocol on `SOCK_SEQPACKET`. No D-Bus, udev daemon, logind, or PipeWire in
  the core session. ADR-0026 amends ADR-0002 for `desk/` only: C libraries from FreeBSD packages
  (libwayland, Mesa, libinput, libseat, libucl, …) through in-house FFI, and still no crates.
- Scoria is ordinary FreeBSD 15.1 userland, shipped as one package that also installs on stock
  FreeBSD 15.1. Its tests and its `desk` benchmarks run on both, compared as kyua and the perf
  suites are.
- Kernel work still to schedule: syncobj timelines with `SYNCOBJ_EVENTFD`, atomic asynchronous
  flips and variable refresh, the MAC framework with `mac_priority`, `sound(4)` (OSS, then HDA),
  game-controller drivers, battery and AC adapter drivers, `cuse` or AUDIO.md's taps for stream audio, ACPI sleep and buttons,
  and ZFS (M-Z) for installs (DESKTOP.md §11.3).
- The headless steps need no graphics, so **M-D.1 can start once P6 exits**, before M-G, and does
  not gate Day 1. First light follows M-G.1, acceleration M-G.3, and metal M-G.6.
- Prerequisites by step: P6 (headless), M-G (display), P7 (the network collector, Firefox), audio, P11 power
  management (sleep), M-Z (ZFS install), INSTALLER.md (the boot loader, greeter, installer, and live medium).

### M-Z: OpenZFS

- Host the upstream **OpenZFS** C code on our kernel rather than rewriting it. A Rust ZFS would
  be a project of its own, and OpenZFS's on-disk format and pool semantics are defined by that
  codebase in practice.
- The work is the plumbing: a Solaris Porting Layer equivalent (memory, locks, condvars, taskqs,
  threads, time, kstats, the `vnode`/`uio` shapes ZPL expects), a VFS adapter so ZPL datasets
  mount like any other file system, a GEOM-style vdev provider over our disk stack, and the
  `/dev/zfs` ioctl interface so stock `zpool`/`zfs` binaries work unmodified.
- Needs its own ADR before work starts: it breaks the no-C rule (ADR-0002/0003 build policy),
  brings CDDL code into a BSD-2-Clause tree (kept in a separate, clearly licensed directory, as
  FreeBSD does), and must fit the static-kernel model (ADR-0005), so it is linked in at build time
  rather than loaded as `zfs.ko`.
- Prerequisites: VFS and buffer/page cache maturity (P5), GEOM-equivalent disk providers (P3),
  and SMP-safe sleep locks.

---

## Key risks

| Risk | Impact | Mitigation |
|---|---|---|
| AML interpreter correctness on real firmware | Devices missing, no power off, hangs | Large `acpidump` corpus, fuzzing, ACPICA-compatible `_OSI` answers, early real-hardware testing |
| Breadth of the FreeBSD ABI (sysctl/ioctl/netlink long tail) | P6/P7 stall on small issues | Syscall/ioctl usage telemetry (log the first use of anything unimplemented), kyua and differential tests to prioritize |
| VM + UFS2 + buffer cache interaction (data corruption) | Lost data, loss of trust | Host-tested on-disk crates, `fsck_ffs` validation on every CI image, crash-consistency tests (kill the VM mid-write) |
| Weak memory ordering bugs only visible on ARM64 | Heisenbugs | Both arches gate every merge, real ARM64 hardware early, Miri/loom-style in-house model checks for lock-free code |
| No external crates means everything is built here | Scope creep | Keep the pure crates minimal and purpose-built, and favor the simplest correct design |
| Rust stable-toolchain gaps (e.g. arm64 branch protection) | Hardening delayed | Track upstream. ADR required for any nightly opt-in |
| Performance below FreeBSD's | AbyssBSD is not a credible replacement | The 2% bound gates every phase from P2 ([ADR-0011](adr/0011-performance-parity.md)), so losses are caught in the layer that causes them. Nightly cumulative suites. Hot-path designs weighed against ARM64 costs before P8 makes arm64 gating |
| Physical hardware variety | Slow v1.0 | A small set of Tier 1 machines, SystemReady-only on ARM64 |
| The X870E holds user data (Fedora NVMe, RAID array) | Catastrophic data loss | Non-designated disks attach read-only until P11. `xtask deploy` identifies the media NVMe by serial number. AbyssBSD never writes the Fedora ESP or boot entries |
| No serial console on the X870E | Blind debugging of early hangs | Framebuffer console, persistent RAM log saved by the loader, FCH watchdog, an optional PCIe serial card or polled network log |
| Bring-up on the Orange Pi 6 Plus costs power cycles | Slow iteration | QEMU first. Serial console from day one, the watchdog in P3. Capture the Linux/FreeBSD ground truth (ACPI dumps, register state) before the board is reimaged, and read it before experimenting |
| The desktop is a large userland program written here | M-D competes with the kernel for time; C libraries widen what `desk/` depends on | Steps follow M-G, so no desktop work waits on graphics that is not there. The `desk/` inventory bounds the C libraries, and their parsers run only in the Capsicum worker (ADR-0026) |

## Open decisions

Decided items are struck through. Each decision is recorded as an ADR.

1. ~~Physical reference machines~~: decided. ARM64 is the Orange Pi 6 Plus
   ([ADR-0008](adr/0008-arm64-reference-board-orange-pi-6-plus.md)). AMD64 is the Ryzen 9 7900X /
   X870E ([ADR-0009](adr/0009-amd64-reference-machine-ryzen-x870e.md)). Remaining: install the
   AMD64 machine's second NVMe, and decide whether to add a PCIe serial card to it.
2. ~~`alloc` in the kernel, `std` in host tooling~~: accepted ([ADR-0002](adr/0002-dependency-policy.md)).
3. ~~Primary ABI target~~: accepted, FreeBSD 15.x until 16.0-RELEASE ([ADR-0004](adr/0004-abi-target.md)).
4. ~~Disk space on the Orange Pi 6 Plus~~: decided. The board is reimaged for AbyssBSD when its
   hardware phase arrives.
5. **Hosting / forge**: self-hosted on the build server initially, with public hosting later.
6. ~~Graphics ABI~~: decided. The Direct Rendering Manager interface as FreeBSD's ports see it, implemented natively ([ADR-0025](adr/0025-graphics-abi-and-native-drivers.md)).
7. ~~Drivers ported from Linux~~: decided against ([ADR-0025](adr/0025-graphics-abi-and-native-drivers.md)). The lean was: against adopting FreeBSD's LinuxKPI compatibility layer
   (and so against porting `drm-kmod`, `iwlwifi`, and similar). Instead, rebuild each driver in
   Rust for our kernel's semantics. Vendor firmware blobs are treated as part of the hardware:
   loaded and talked to, never reimplemented. Drivers are written from published specifications,
   with clean-room reverse engineering where none exist (observing the device and documenting it,
   never reading GPL driver source, per [ADR-0007](adr/0007-license-and-clean-implementation.md)).
   Support a limited set of hardware and expand organically, driven by the reference machines.
8. ~~Desktop~~: decided. Scoria, a Rust tiling Wayland desktop built in this workspace as FreeBSD
   15.1 userland ([ADR-0026](adr/0026-desktop-scoria.md)), replacing the AbyssBSD
   monorepo desktop of [ADR-0018](adr/0018-desktop-architecture.md).
