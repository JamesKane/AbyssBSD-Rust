# Architecture

This document describes how the AbyssBSD kernel is structured. FreeBSD is the behavioral
specification. The internal design is ours, and it is shaped by Rust's ownership model.

## 1. Overall shape

- **Monolithic, statically linked kernel.** It is a single ELF image. Drivers and file systems are
  compiled in, from one driver table per ISA in `kernel/table`. Large, rarely present drivers
  (GPUs) become same-build loadable modules after v1.0 ([ADR-0005](adr/0005-monolithic-static-kernel.md),
  [ADR-0021](adr/0021-driver-selection-and-modules.md), [MODULES.md](MODULES.md)).
- **SMP and fully preemptible** from Phase 2. There is no "giant lock" stage.
- **Higher-half kernel with a physical direct map (DMAP)** on all architectures, as FreeBSD does.
  User space occupies the lower half.
- **Workspace of many small crates.** Layering is enforced by the crate dependency graph, not by
  convention. Pure-logic crates build for the host so they can use `cargo test` and Miri.

```
            ┌──────────────────────────────────────────────────────────────┐
 user       │  FreeBSD userland (libc, rtld, libthr, base utilities)       │
────────────┼──────────────────────────────────────────────────────────────┤
 syscall    │  abi::<arch>  →  syscall dispatch (generated from            │
 boundary   │  syscalls.master)  →  copyin/copyout (UserPtr<T>)            │
            ├──────────────────────────────────────────────────────────────┤
 kernel     │ proc/thread  signals  exec  sysctl  kqueue  tty  umtx  jail   │
 services   │ vfs(namecache, vnode) ── ufs2  msdosfs  tmpfs  devfs          │
            │ net(ifnet, ether, ip/ip6, tcp/udp, unix, rtsock, netlink)     │
            │ storage(disk, gpt, bio)                                        │
            ├──────────────────────────────────────────────────────────────┤
 core       │ vm(map, object, page, fault, pager) ── slab allocator         │
            │ sched(ULE-like)  sync(spin, mutex, rw, sx, epoch)  time       │
            ├──────────────────────────────────────────────────────────────┤
 device     │ bus model ── acpi(tables, AML) ── pci(ECAM, MSI-X) ── iommu   │
 framework  │ drivers: nvme ahci virtio xhci uart fb nic …                  │
            ├──────────────────────────────────────────────────────────────┤
 HAL        │ arch::x86_64 │ arch::aarch64 │ (arch::riscv64, Day 2)        │
            │ cpu, mmu/pmap, traps, irq ctrl, timers, smp, context switch    │
            └──────────────────────────────────────────────────────────────┘
 firmware      UEFI (boot services → runtime services), ACPI tables
```

## 2. Repository / crate layout (target)

Drivers, libraries and platforms are laid out as in
[ADR-0029](adr/0029-source-layout-by-taxonomy.md); `sys/` and `arch/` also show what is planned.

```
AbyssBSD-Rust/
├── Cargo.toml                 # workspace
├── rust-toolchain.toml        # pinned stable toolchain + targets
├── xtask/                     # host build orchestration (std allowed)
├── boot/
│   ├── bootproto/             # loader→kernel handoff types (no_std, versioned)
│   └── loader-efi/            # our UEFI application (PE/COFF)
├── kernel/                    # the kernel binary crate: glue + init order only
├── arch/
│   ├── hal/                   # arch-neutral CPU primitives, bound at link time
│   ├── x86_64/
│   ├── aarch64/
│   └── riscv64/               # Day 2
├── lib/                       # pure, host-testable no_std libraries, by kind (ADR-0029)
│   ├── base/                  # abi, addr, regs, intmap, radix, logring, ktest
│   ├── data/                  # crc, crypto, guid, gpt, elf, ustar, demangle, font
│   ├── fs/                    # ufs, fat, cd9660, geom (formats and engines, no devices)
│   ├── firmware/              # acpi-tables, aml, acpi-platform, acpi-corpus, devtree, smbios
│   ├── cpu/                   # pt, iommu, idregs
│   └── protocol/              # usb, hid, scsi, vtterm
├── sys/                       # kernel subsystems (no_std, kernel-only)
│   ├── sync/  vm/  sched/  time/  proc/  signal/  exec/  syscall/
│   ├── sysctl/  kqueue/  tty/  umtx/  cred/  jail/  capsicum/
│   ├── vfs/   fs-ufs/  fs-msdos/  fs-tmpfs/  fs-devfs/
│   ├── storage/  net/
│   └── bus/   irq/   acpi/  pci/  virtio/  usb/  iommu/
├── drivers/                   # by class of hardware (ADR-0029); a driver's pure logic sits
│   │                          # beside it, in `<driver>/hw` where both are named for it
│   ├── block/  net/  input/  sound/  char/  bus/  gpio/  iommu/
│   ├── usb/                   # xhci/{hw,driver}, umass, rts5453
│   ├── gpu/                   # drmn, vgapci, common/, and by maker: amd/ nvidia/ arm/ cix/
│   │                          # (and firmware/: over the firmware's framebuffer)
│   └── time/  watchdog/  monitoring/
├── platform/                  # vendors' SoC and board support (ADR-0020, ADR-0029)
│   ├── cix/sky1/              # description/ (data only), and clk/ pd/ pinctrl/ reset/ ...
│   └── apple/mac/             # description/ and smc/
├── tools/
│   ├── syscallgen/            # syscalls.master → Rust tables
│   └── (abi-check lives in xtask; layouts come from lib/base/abi::layout)
├── tests/                     # QEMU-driven integration and compatibility tests
└── docs/
```

### Layering rules

1. **Pure crates** must not depend on `sys/*`, `arch/*` or a driver crate: they run on the host for
   tests. They are everything under `lib/`; the pure crates beside drivers (`drivers/usb/xhci/hw`,
   `drivers/sound/hda/hw`, `drivers/gpu/arm/panthor/hw`, `drivers/gpu/amd/amdgpu`,
   `drivers/gpu/nvidia/nvgpu`, `drivers/gpu/common/*`, `drivers/net/nicwatch`); and the platform
   description crates (`platform/*/*/description`).
2. **Driver crates** (the others under `drivers/` and `platform/`) depend on `sys/bus`, `sys/sync`,
   `sys/vm` (DMA), and `arch/hal` traits. They never depend on a concrete `arch/<isa>` crate.
3. Only `arch/<isa>` crates may contain inline assembly. Only `arch/*`, `lib/base/regs`, and the DMA/MMIO
   parts of `sys/vm` may perform raw pointer MMIO.
4. `kernel/` is the only crate that names a concrete architecture. It wires the HAL implementation
   into everything else.

## 3. The architecture seam (HAL)

AMD64 and ARM64 differ in almost every privileged mechanism. The seam is defined in `arch/hal` as
traits and associated types, with one implementation per ISA. Selection is compile-time (static
dispatch) and costs nothing at runtime.

**As built (Phase 2).** `arch/hal` declares `extern "Rust"` hooks that the one linked
`arch/<isa>` crate defines (each definition is checked against a function-pointer type in
`hal`). They cover what arch-neutral crates need today: interrupt masking, the CPU number, the
kernel's per-CPU pointer, context creation and switching (`hal::Context`, 16 words),
waiting for an interrupt, and FP/SIMD save areas (`hal::fpu`). On the host the hooks are inert,
so `sys/*` crates still run their unit tests. The kernel crate reaches everything else (page
tables, trap frames, interrupt controllers, timers, SMP start-up) through the concrete arch
crate's modules, which `arch-x86_64` and `arch-aarch64` mirror name for name. The trait sketch
below remains the shape the seam grows into as more of it is shared.

```rust
pub trait Arch: 'static {
    type Pmap: Pmap;                 // page-table management for one address space
    type TrapFrame: TrapFrame;       // saved user/kernel register state
    type FpuState: FpuState;         // lazily or eagerly saved FP/SIMD
    type IrqController: IrqController;
    type CpuLocal;                   // per-CPU data reachable via GS / TPIDR_EL1 / tp

    const PAGE_SIZES: &'static [PageSize];
    const USER_VA: Range<VirtAddr>;
    const KERNEL_BASE: VirtAddr;

    fn current_cpu() -> CpuId;
    fn interrupts() -> &'static dyn InterruptState;   // enable/disable/save/restore
    fn halt_until_interrupt();
    unsafe fn switch_context(from: &mut Context, to: &Context);
    fn enter_user(frame: &Self::TrapFrame) -> !;
}
```

| Concern | AMD64 | ARM64 | RV64 (Day 2) |
|---|---|---|---|
| Firmware handoff | UEFI → our loader | UEFI → our loader. Entry may be at **EL2** (Sky1: VHE-capable): install an EL2 stub, drop to EL1 | UEFI → our loader |
| Per-CPU pointer | `GS_BASE` / `swapgs` | `TPIDR_EL1` | `tp` + `sscratch` |
| Paging | 4-level (LA57 later), PCID | 4 KiB granule, 48-bit VA, TTBR0/TTBR1, ASID | Sv48 (Sv57 later), ASID |
| Syscall entry | `syscall`/`sysret` | `svc #0` → EL1 sync vector | `ecall` → S-mode trap |
| Interrupt controller | x2APIC/xAPIC + IOAPIC (MADT) | GICv3 + ITS (MADT GICC/GICD/GICR/ITS) | AIA: IMSIC + APLIC (MADT) |
| Timer | TSC-deadline / LAPIC; HPET for calibration | Generic Timer (GTDT) | SBI timer / Sstc |
| SMP bring-up | INIT-SIPI-SIPI (MADT) | PSCI `CPU_ON` (FADT/MADT) | SBI HSM |
| Power off / reset | ACPI S5 via AML, FADT reset reg | PSCI `SYSTEM_OFF`/`RESET` | SBI SRST |
| Early console | 16550 (SPCR) + GOP fb | PL011 / SBSA UART (SPCR, else DBG2) + GOP fb | 16550 (SPCR) + GOP fb |
| FP/SIMD state | x87/SSE/AVX/AVX-512 via XSAVE | FP/NEON + **SVE** (and SME later), vector length restored after power-down | V extension |
| Errata | CPUID-keyed table | MIDR-keyed table (e.g. GIC erratum 2941627 on Sky1) | `mvendorid`/`marchid`-keyed table |
| IOMMU (later) | VT-d (DMAR) / AMD-Vi (IVRS) | SMMUv3 (IORT) | RISC-V IOMMU (RIMT) |
| Kernel hardening | SMEP, SMAP, NX, CET-IBT (later) | PAN, PXN/UXN, PAC, BTI (later) | Smepmp, SUM discipline |

Exercising both ISAs from the start keeps x86 assumptions out of the HAL. Examples of what must not
leak: port I/O, `cli`/`sti` semantics, a strongly ordered memory model, and fixed 4 KiB pages.

## 4. Boot flow

1. **`loader-efi`** (Rust UEFI app, `x86_64-unknown-uefi` / `aarch64-unknown-uefi`):
   - reads the kernel ELF from `\EFI\ABYSS\KERNEL` and the command line from
     `\EFI\ABYSS\CMDLINE` on the volume it was loaded from (FAT32 via UEFI SimpleFileSystem; 8.3
     names until `lib/fs/fat` writes long names). Later it can read the kernel from UFS2 directly,
     using `lib/fs/ufs`.
   - places the kernel (a static PIE linked at `0xffff_ffff_8000_0000`) at a random 2 MiB-aligned
     slide, seeded from `EFI_RNG_PROTOCOL`, else `RDRAND`, else timer jitter, and applies its
     RELATIVE relocations. On aarch64 it cleans the image to the point of coherency.
   - gathers the memory map, RSDP (ACPI 2.0+ only), GOP framebuffer, SMBIOS, UEFI runtime services
     table, command line, the kernel's ELF symbol table (for backtraces), and entropy. From SMBIOS
     it sets the kernel environment's `hint.smbios.0.mem` and `smbios.*` variables as FreeBSD's
     loader does (`lib/firmware/smbios`), handed over as `BootInfo::env`. It finds
     the serial console through SPCR, then DBG2 (COM1 on x86 when neither exists).
   - sets up the persistent log ring. Its address is kept in an NV variable; if the ring survived
     a reset, the previous boot's log is saved to `\EFI\ABYSS\PREVLOG.TXT`.
   - builds the initial page tables: every RAM range identity-mapped and in the DMAP, the kernel
     segments W^X at their slid addresses, and the console devices in the device window.
   - `ExitBootServices`, then calls the kernel's entry point at its physical address with
     `(BootInfo, kernel_root, identity_root)`.
2. **Kernel early init** (single CPU, no allocator): the entry stub enables NX and the PAT (x86)
   or leaves EL2 through a resident EL2 stub, then programs MAIR/TCR/TTBRn (arm64). It switches
   to the loader's tables and jumps to the linked address. Rust code then installs the GDT, TSS
   and IDT (x86) or the EL1 vectors (arm64) and the per-CPU pointer, validates the handoff,
   starts the serial and framebuffer consoles, ingests the memory map, and builds and switches to
   the kernel's own tables. Those have the DMAP, a W^X image in 2 MiB leaves (its segments are
   2 MiB-aligned for that, as FreeBSD maps its kernel) with an unmapped boot-stack guard page,
   and no identity map. UEFI runtime services are called in physical mode under a separate
   table that maps the runtime regions 1:1 and shares the kernel half (as FreeBSD's `efirt`
   does).
3. **Core init**: slab allocator, ACPI static tables (MADT, MCFG, SPCR, FADT, HPET/GTDT, SRAT/SLIT),
   interrupt controller, timers, SMP bring-up, scheduler start.
4. **Device init**: AML namespace load (DSDT/SSDTs), `_OSC`, bus enumeration (ACPI + PCIe), driver
   attach.
5. **Mount root** (UFS2 by GPT partition UUID/label, or a memory disk). Then `exec("/sbin/init")`.

The kernel virtual layout is the same on both architectures (`bootproto::layout`): DMAP at
`0xffff_8000_0000_0000` (64 TiB), kernel virtual memory from `0xffff_c000_0000_0000`, the device
window at `0xffff_f000_0000_0000`, and the kernel image at `0xffff_ffff_8000_0000` plus the slide.

`bootproto` is a separate crate with explicit versioning, so the loader and kernel can evolve
independently and the kernel can reject handoffs it does not understand.

## 5. Core subsystems

### 5.1 Synchronization (`sys/sync`)

Modeled on FreeBSD's lock classes, with Rust guards and lock ordering checked in the type system:

| Primitive | FreeBSD analogue | Notes |
|---|---|---|
| `SpinLock<T>` | `mtx` (spin) | Disables interrupts/preemption; for IRQ-shared state |
| `Mutex<T>` | `mtx` (default) | Adaptive spin, then turnstile with priority propagation |
| `RwLock<T>` | `rwlock` | Turnstile-based, non-sleepable holders |
| `SxLock<T>` | `sx` | Sleepable shared/exclusive |
| `Epoch` / `Rcu<T>` | `epoch(9)` | Read-mostly structures (ifnet lists, routing, namecache) |
| `Atomic*`, `SeqLock` | `atomic(9)`, `seqc` | Timekeeping, stats |
| `WaitQueue`, `Condvar` | `sleepqueue`, `cv` | Sleep/wakeup with signal interruptibility as a typed result |

**As built (Phase 2).** `SpinLock` (interrupt-masking ticket lock) and `Once` live in
`sys/sync`. The blocking locks (`Mutex`, `RwLock`, `SxLock`, `Epoch`) and `WaitQueue` live in
`sys/sched` (`sched::lock`), because they are built on the scheduler. Each lock belongs to a
`LockClass` with a declared level and sleep rule. The witness checks every acquisition and every
sleep at runtime in debug builds (release builds compile it out, as FreeBSD's `GENERIC` omits
`WITNESS`). Uncontended `Mutex`, `RwLock`, and `SxLock` operations are one compare-and-swap.
Contended waiters spin while the owner runs and sleep otherwise. A release wakes the sleepers to
compete, as FreeBSD does; it doesn't hand the lock to one of them. Context tokens are built
(P3.1): everything that can block takes a `sched::Sleepable`, which each thread's entry function
receives, while timer callbacks get a `sched::IrqCx` that cannot produce one. The compile-time
level tokens below are not built yet.

- **Lock levels as types.** Each lock is declared with a level (`Mutex<L3, T>`). Acquiring a lock
  requires a token proving that only lower levels are held. Most ordering bugs fail at compile time.
- **Runtime witness** (`WITNESS` equivalent) in debug builds catches what the types cannot, such as
  dynamically chosen locks and sleeping with a spinlock held.
- **Context typing.** Functions that may sleep take a `&Sleepable` context token. Interrupt
  handlers receive an `IrqContext` that cannot produce one.

### 5.2 Memory (`sys/vm`)

We follow FreeBSD's Mach-derived design, adapted to Rust ownership:

- **Physical**: buddy allocator over per-NUMA-domain free lists (`vm_phys`). Page metadata lives
  in a `VmPage` array. `Pfn`, `PhysAddr`, and `VirtAddr` are distinct newtypes.
- **Kernel allocation**: slab/zone allocator (UMA-equivalent) with per-CPU caches, which also backs
  `alloc::GlobalAlloc`. Zones (FreeBSD's `uma` zones: `Files`, `pipe`) are classes of that heap
  for one exact layout each, declared at build time, so a hot type's objects lie together
  whatever else of their size comes and goes ([ADR-0024](adr/0024-zones-as-exact-layout-classes.md));
  `vmstat -z` lists them.
- **Address spaces**: `VmMap` (an ordered map of `VmEntry`), `VmObject` (anonymous, vnode,
  device, physical), and shadow chains for COW. `Pmap` is the per-arch page-table backend behind
  the HAL trait.
- **Fault handling**: `vm_fault` resolves through the map and object chain, using `Result` types
  that separate "retry", "signal SIGSEGV/SIGBUS", and "kernel bug".
- **User memory access**: only through `UserPtr<T>` / `UserSlice<T>`, which can be consumed solely
  by fallible `copyin`/`copyout` using arch fault-recovery tables. Kernel code cannot dereference
  user pointers by construction.
- **Unified buffer/page cache** for file data (FreeBSD's VMIO model). Metadata is cached through a
  small buffer cache API used by UFS2 and msdosfs.
- **Instruction cache coherence** (arm64). A page mapped executable is
  synced first (`sync_icache`: clean to the point of unification unless `CTR_EL0.IDC`, then
  invalidate unless `CTR_EL0.DIC`). A fault syncs its page and its prefaulted neighbors as one
  batch, and past 32 KiB invalidates the whole instruction cache once (`IC IALLUIS`), as FreeBSD's
  `arm64_idc_pipt_icache_sync_range` does. On the Orange Pi 6 Plus (IDC, no DIC) the syncs are
  still about 45% of an `exec`: every exec maps the same text pages again and syncs each. FreeBSD
  stopped doing that in `ce0268cc1e` (2026-09-25, `PGA_ICACHE_SYNCED`, after the board's
  FreeBSD and after 15.1). AbyssBSD has no pmap PV lists to hang FreeBSD's per-page rule on (set
  while a page has a mapping and none writable; cleared when a writable mapping is created or the
  last mapping goes), so the same idea is kept per VM object, where the page cache already tracks
  dirty pages and writable shared mappings:
  - A bit per page of a **vnode object** (one whose written pages go back to a pager), kept with
    the page in the object's page map (`vm::object`'s `Page`): the instruction cache holds
    nothing older than the page's contents. The fault finds the object holding the page along the
    entry's chain (`Object::code_page`). Anonymous memory (tmpfs files included) and
    copy-on-write copies have no bit and are synced on every executable mapping.
  - **Set** after syncing the page for an executable mapping, with the object locked, if the page
    is not dirty and the object has no writable shared mapping (`writemappings == 0`).
  - **Skip** the sync only if the bit is set and `writemappings == 0`.
  - **Clear** it wherever the contents can change: in the lookups a writer takes a page with
    (`page_for_write`, `page_for_overwrite`, `page_filled`'s held page), where a page is marked
    dirty (`write(2)`, and the first write fault through a shared mapping), where truncation or
    `deallocate` zeroes pages in place and the page cache zeroes the tail of the last page, and
    for every page of the object when `writemappings` goes from 0 to 1. A page that leaves the
    object (freed, reclaimed, replaced) takes its bit with it; a refilled page arrives without one
    (every fill goes into fresh pages).
  - Stricter than FreeBSD's rule in one way: a `write(2)` into a text page that stays mapped
    makes the next executable mapping sync again (FreeBSD keeps the bit while any mapping
    remains). `ptrace` writes go to a private copy (`Access::Copy`) and sync it themselves.
  - Tests: `vm`'s `icache_synced_bit_follows_the_contents`, and `tests/user/icache.c` (code
    rewritten with `write(2)` with and without a mapping kept, and written through a shared
    writable mapping, each run from a new executable mapping). On the board's big cores, from a
    clean file on UFS: `proc.exec` 194 to 122 µs (FreeBSD 108), `proc.vfork_exec` 193 to 133 µs
    (169), `proc.fork` 48 to 32 µs (45). A binary just written is dirty until the syncer writes it
    back, and synced on every mapping meanwhile.
- **Free pages** (`vm::pageout`, `kernel/src/mm/pageout.rs`), as FreeBSD keeps them:
  - FreeBSD's thresholds, from `vm_pageout_init_domain`'s formulas: `v_free_reserved`,
    `v_free_min`, `v_free_severe`, `v_free_target`, and the wakeup mark, 90% of the target.
  - Allocation classes, as in `_vm_domain_allocate`. Object pages (the page cache, anonymous
    memory: `VM_ALLOC_NORMAL`) stop at `v_free_reserved`, and so does refilling a CPU's page
    cache (`vm_page_zone_import`). The kernel's own pages (the heap, page tables, kernel stacks,
    DMA: `VM_ALLOC_SYSTEM`) may go down to `v_interrupt_free_min`, and interrupt handlers may take
    the last page. However much the page cache grows, the kernel keeps the pages it needs to give
    the cache back. The counts are the buddy allocator's free pages, without those in the CPUs'
    caches (`vmd_free_count`).
  - The page daemon (`vm_pageout_worker`). An object-page allocation that leaves fewer free pages
    than the wakeup mark wakes it (`pagedaemon_wakeup`); otherwise it looks every 100 ms. It
    frees clean file pages nothing maps, oldest objects first, until `v_free_target` pages are
    free. While short, it trims the heap's caches every 10 s (`vm_pageout_lowmem`) and drains
    them below `v_free_severe`. `v_pdwakeups`, `v_pdpages`, `v_dfree`, and `v_pdshortfalls` count
    what it does.
  - Synchronous reclaim instead of `vm_wait`. FreeBSD's allocations sleep for the page daemon.
    Here an object-page allocation at the reserve reclaims clean file pages itself, then has the
    heap give back its caches. A heap allocation the buddy allocator cannot serve drains the
    heap's depots, then reclaims clean pages in rounds (at least 256 pages, or four times the
    block) until the block is free or nothing more can be reclaimed. Each round returns this CPU's
    page cache to the buddy allocator so the freed pages can merge. Reclaiming never waits for a
    lock, so it is safe wherever the allocation is made, and interrupt handlers never reclaim.
    The heap's blocks are physically contiguous, as `kmem`'s are not, which is why an order-4
    request may take several rounds (compat-deviations.md).
  - Correctness does not depend on the daemon: the classes and the allocators' own reclaim are
    what keep the kernel from running out. The daemon keeps allocations off that slow path, and it
    frees large batches, which gives the buddy allocator whole blocks back.
  - Dirty pages are bounded apart from all this. A writer that finds more than a tenth of memory
    dirty writes its own file back (`hidirtybuffers`' role, VFS.md §9.3), and the syncer writes the
    rest. A synced page is clean and so can be reclaimed.
- **Paging out / swap**: Phase 6+. The design leaves room for it from the start (pager trait on
  `VmObject`). Anonymous memory and dirty pages are not paged out.

### 5.3 Scheduling (`sys/sched`)

**As built (Phase 2):**

- **Run queues:** one per CPU, 64 FIFO levels with a bitmap. Idle CPUs steal from the busiest
  CPU. A woken thread goes to its last CPU, or to the least-loaded CPU, preferring higher
  capacity.
- **Priority classes:** fixed priorities below 120 (interrupt, real-time, kernel).
  Time-sharing threads, from 120 up, take their priority from decayed CPU usage plus a waiting
  bonus, which bounds how long any of them can starve. The idle class is at the bottom.
- **Preemption:** time slices are 10 ms on the per-CPU one-shot timer, and an idle CPU stops
  its timer (tickless). The timer is reprogrammed only to move a deadline earlier, so context
  switches touch no timer hardware.
- **Idle:** a CPU that has been switching often spins before halting, and wakers skip the IPI to
  a spinning idle CPU (ULE's idle spin). Interrupts served from idle count as switches.
- **Critical sections:** `hal::critical` holds off preemption with a per-CPU counter changed in
  one instruction (FreeBSD's `critical_enter`); an interrupt that wants to preempt inside one
  leaves a flag the outermost exit acts on. The heap's and page allocator's per-CPU caches use
  it instead of masking interrupts, and code running in interrupt context bypasses those caches.
- **Timers:** `time::Timer` is caller-owned and pinned, like `struct callout`. Each CPU keeps
  its armed timers in a binary heap, and arming or stopping one allocates nothing.
- **Switching rule:** a thread is queued only once it has left its CPU, so a switching CPU
  never waits on another.
- **Topology:** read from the PPTT or CPUID, with capacities set by core type.

- A ULE-inspired design: per-CPU run queues, interactivity scoring, timeshare/realtime/idle classes,
  and topology-aware load balancing.
- **Heterogeneous cores are first-class.** The topology (from ACPI PPTT, CPPC/`_CPC`, and on x86
  CPUID hybrid leaves/HFI) feeds capacity-aware placement.
- Tickless idle and high-resolution event timers (FreeBSD `eventtimers` + `callout` semantics).
- Threads are kernel objects. Processes are containers (address space, file table, credentials,
  signal state), as in FreeBSD.

### 5.4 Time (`sys/time`)

- A `timecounter` abstraction (TSC, ARM generic counter, HPET fallback), driven by NTP-disciplined
  `timehands`: each second the timehands pass goes to `clock::ntp`'s FreeBSD PLL/FLL, whose
  adjustment rescales the counter (MULTIUSER.md §7.5).
- The **shared page** exports `vdso_timehands` so FreeBSD libc's userspace `clock_gettime` fast
  path works.

## 6. Device model (`sys/bus`)

The driver model is specified in [DRIVER-MODEL.md](DRIVER-MODEL.md)
([ADR-0012](adr/0012-driver-model.md)), and the survey behind it is
[DRIVER-MODEL-SURVEY.md](DRIVER-MODEL-SURVEY.md). In summary:

- **FreeBSD's userland view, byte for byte.** Device names and units, `hw.bus.*`, `dev.*`,
  `/dev/devctl` events, `/dev/devctl2` ioctls, `/dev/pci`, and the pnpinfo and location strings
  that devd rules match on.
- **The framework owns the lifecycle.** Drivers implement `attach` (claim resources, build the
  instance), `start` (install handlers, publish), and `stop` (quiesce the hardware). Detach is a
  fixed framework sequence: revoke publications, stop, tear down async sources, drop, check the
  ledger. Every way into a driver is created through its binding, so detach can drain all of them.
- **Three lifetimes**: the device node (`DeviceRef`), the binding (owned by the manager), and
  user-visible handles (cdevs, disks, ifnets), which reach the driver only through a revocation
  `Gate`.
- **Matching is `const` data** with FreeBSD's `BUS_PROBE_*` ranks. A build fails if two drivers
  match the same device at equal rank. Each bus gives drivers a typed child view in place of ivars.
- **One dependency graph** built from ACPI (`_DEP`, `_CRS` resource sources, power resources, PCC,
  IORT) orders attach, shutdown, suspend, and resume, replacing bus passes. Early devices
  (consoles, interrupt controllers, timers) are initialized before the tree and adopted into it.
- **Declared concurrency**: drivers are serialized by default and concurrent by opt-in. Context
  tokens (`IrqCx`, `ThreadCx`) separate filters from sleepable code. Nothing on the data path hops
  threads.
- **Resources are typed grants** from a platform broker: `Mmio<R>` register blocks, `IrqLine` and
  MSI-X vectors from an `IrqDomain` hierarchy (MSI → ITS → GIC, MSI → LAPIC), and DMA tags with
  direct, bounce, and IOMMU backends. `DmaCoherent<T: DeviceShared>`, a `Mapped` ownership
  typestate, and pre-mapped pools keep DMA safe and fast. Driver crates are
  `#![forbid(unsafe_code)]`.
- **Classes** (storage, net, tty, console, input) own protocol logic and user interfaces behind
  batch-first, queue-shaped driver traits. Requests are completed exactly once, by move.

### ACPI

We write our own ACPI implementation (no ACPICA):

- `lib/firmware/acpi-tables`: zero-copy, validated parsing of RSDP/XSDT, MADT, FADT, MCFG, SPCR, DBG2, HPET,
  GTDT, SRAT, SLIT, PPTT, PCCT, IORT, DMAR, IVRS, BGRT, and later RHCT/RIMT for RISC-V.
- `lib/firmware/aml`: an AML interpreter (parser, namespace, method execution, operation regions, `Notify`,
  mutexes, events). It is host-testable against DSDT/SSDT dumps collected from real machines
  (`acpidump` on FreeBSD). Operation-region spaces are a trait implemented by the kernel:
  SystemMemory, SystemIO, PCI_Config, EmbeddedControl, GenericSerialBus, and
  **PlatformCommChannel (PCC)**. PCC matters because on Sky1 the clock methods talk to the SCMI
  firmware through PCC mailboxes. Firmware bugs such as references to nonexistent objects
  produce typed, logged errors, never panics. The interpreter recurses over nested terms with
  its stack use measured and bounded, so `sys/acpi` evaluates AML on a dedicated thread with a
  32–64 KiB stack rather than on an ordinary 16 KiB kernel stack.
- `sys/acpi`: OS services glue (`_OSC`, `_OSI`, power button via GPE/SCI or GED, S5 shutdown,
  power resources `_PRx`/`_PSx`, EC, PCC channels from PCCT). Later: `_LPI`, CPPC, and thermal
  zones.

The AML interpreter is one of the highest-risk components, so it gets its own fuzzing and corpus.

## 7. Process model and syscalls

Phase 6's threads, umtx, events, sockets, terminals, and security model are specified in
[MULTIUSER.md](MULTIUSER.md) ([ADR-0016](adr/0016-multi-user.md)).

- `syscalls.master` is the source of truth. `tools/syscallgen` generates the syscall number enum,
  argument structs, and a dispatch table. Unimplemented entries return `ENOSYS`, and the first
  use of each is logged.
- Syscall handlers have the signature `fn(&mut ThreadCtx, Args) -> SysResult<Ret>`, where `Errno` is
  an enum with FreeBSD's numeric values. The arch layer encodes success and failure into the native
  convention (carry flag + `rax`/`x0`).
- `exec`: an ELF64 image activator with FreeBSD branding checks (`NT_FREEBSD_ABI_TAG`, `ELFOSABI`),
  PT_INTERP (`/libexec/ld-elf.so.1`), auxv, ps_strings, the shared page, and ASLR.
- Signals: FreeBSD `sigframe`/`ucontext_t` layouts per arch, `sigreturn`, alternate stacks, and
  `SA_RESTART` semantics.
- Credentials, jails, Capsicum, and resource limits are first-class from Phase 6. Many base
  utilities enter capability mode.

## 8. Storage and file systems

The VFS and the file systems are specified in [VFS.md](VFS.md) ([ADR-0013](adr/0013-vfs.md)).

- `sys/storage`: a small GEOM replacement. A `BlockDevice` trait provides async `Bio` requests,
  GPT partition providers, and `/dev` nodes named FreeBSD-style (`nda0p2`, `ada0p1`, `vtbd0p3`) so
  stock `fstab` conventions and tools work.
- `sys/vfs`: vnodes as refcounted `Arc<Vnode>` with a typed `VnodeKind` enum, a namecache with
  negative entries, mount points, and a FreeBSD-compatible `struct stat`, `statfs`, and `dirent`.
- File systems: **devfs**, **tmpfs**, **msdosfs** (FAT12/16/32 + VFAT LFN), and **UFS2** (read →
  write → soft updates → SU+J). On-disk formats live in host-testable `lib/` crates. For UFS2 we
  check against FreeBSD's `fsck_ffs` on images round-tripped through the build server.

## 9. Networking

- `ifnet` with an epoch-protected interface list, mbuf-equivalent packet buffers (`Packet` with
  typed headroom), and Ethernet, ARP, IPv4, IPv6/ND, ICMP, UDP, TCP (NewReno + CUBIC), and loopback.
- Sockets: UNIX domain (stream/dgram/seqpacket, SCM_RIGHTS, SCM_CREDS) early, because base daemons
  need them. INET/INET6 come later.
- Control plane: routing socket (`PF_ROUTE`) and **netlink** (FreeBSD 14+ `ifconfig`/`route` use
  it), plus the `ioctl` set used by `ifconfig`.
- Drivers: virtio-net first, then Intel e1000e (I219), igc (I225/I226), and later ixgbe/ice or
  Realtek, depending on target hardware.

## 10. Debugging and observability

- Serial console from the first instruction after the loader. Panic dumps include a symbolized
  backtrace (embedded symbol table generated by `xtask`).
- A GDB remote stub over serial, plus the QEMU gdbstub during bring-up.
- An in-kernel debugger (DDB-like) with commands for threads, locks, VM maps, and the device tree.
- `ktrace`-compatible syscall tracing (FreeBSD `kdump` works unmodified), and later a DTrace-like
  facility.
- Kernel statistics exported via sysctl so `top`, `vmstat`, `systat`, and `netstat` work.
