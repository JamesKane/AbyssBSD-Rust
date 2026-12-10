# Architecture Decision Records

Each significant, hard-to-reverse decision gets a short record: context, decision, consequences.
Records are numbered and never deleted. A reversed decision is marked **Superseded by ADR-NNNN**.

Status values: **Proposed** (awaiting owner confirmation) · **Accepted** · **Superseded**.

| # | Title | Status |
|---|---|---|
| [0001](0001-record-architecture-decisions.md) | Record architecture decisions | Accepted |
| [0002](0002-dependency-policy.md) | Dependency policy: `core` + `alloc` in kernel, `std` on host, no external crates | Accepted |
| [0003](0003-stable-rust-builtin-targets.md) | Pinned stable Rust with built-in targets only | Accepted |
| [0004](0004-abi-target.md) | FreeBSD 15.x native 64-bit userland as the primary ABI target | Accepted |
| [0005](0005-monolithic-static-kernel.md) | Monolithic, statically linked kernel | Accepted; amended by 0021 |
| [0006](0006-uefi-acpi-only-own-loader-and-acpi.md) | UEFI + ACPI only, with our own loader and our own ACPI/AML implementation | Accepted |
| [0007](0007-license-and-clean-implementation.md) | BSD-2-Clause, with FreeBSD as specification rather than source | Accepted |
| [0008](0008-arm64-reference-board-orange-pi-6-plus.md) | Orange Pi 6 Plus as the ARM64 physical reference board | Accepted |
| [0009](0009-amd64-reference-machine-ryzen-x870e.md) | Ryzen 9 7900X / X870E AORUS ELITE WIFI7 as the AMD64 physical reference machine | Accepted |
| [0010](0010-qemu-first-development.md) | QEMU-first development; physical machines gate from P8 | Accepted; amended 2026-10-27, 2026-10-29 |
| [0011](0011-performance-parity.md) | Performance parity with FreeBSD is an exit criterion | Accepted; amended by 0014 |
| [0012](0012-driver-model.md) | Driver model: FreeBSD's userland view, framework-owned lifecycle, dependency graph, typed grants | Accepted |
| [0013](0013-vfs.md) | VFS and file systems: typed references, generic-layer protocol, one page cache, engines in `lib/` | Accepted |
| [0014](0014-performance-parity-per-component.md) | Performance parity is judged per component; benchmarks are diagnostics | Accepted |
| [0015](0015-usb-input-vt.md) | USB, input, and virtual terminals: xHCI only, transfers completed once, `hidbus`, one input class, `vt` over a pure emulator, `umass` without CAM | Accepted |
| [0016](0016-multi-user.md) | FreeBSD multi-user: FreeBSD's boot as the test plan, processes split into threads, host-tested umtx, one readiness type under poll and kqueue, a protocol-neutral socket layer, typed privilege and Capsicum rights, no networking until P7 | Accepted; amended 2026-10-29 |
| [0017](0017-rv64-reference-board-bpi-sm10.md) | Banana Pi BPI-SM10 (SpacemiT K3) as the RV64 physical reference board, booted UEFI with ACPI through SpacemiT's edk2 port | Accepted |
| [0018](0018-desktop-architecture.md) | The desktop is the AbyssBSD desktop (Rust since 2026-10-31), run unmodified as FreeBSD userland; this repository builds the kernel beneath it | Superseded by 0026 |
| [0019](0019-networking.md) | Networking: the wire as the specification (differential captures), per-VNET state from the start, host-tested packet, TCP, and crypto crates, lock-free lookups in a network epoch, FreeBSD 15.1's default TCP, `vtnet` on the `EtherQueues` class, in-tree kernel TLS | Accepted |
| [0020](0020-platform-crates.md) | Platform knowledge in per-SoC crates behind one interface; the ACPI bus names no vendor | Accepted; refined by 0021 |
| [0021](0021-driver-selection-and-modules.md) | Drivers selected per ISA at build time; large drivers as same-build loadable modules that import no kernel symbols | Accepted |
| [0022](0022-smmuv3-in-p9.md) | The SMMUv3 in Phase 9, in FreeBSD's split: `smmu` units under `acpi0`, a framework and a third DMA backend, a domain per requester with strict invalidation, and a settle edge | Accepted |
| [0023](0023-hardware-scope-consumer-decade.md) | Hardware scope is what consumers could buy in the last decade, where we have a machine; the AMD64 firmware floor is 64-bit EFI 1.10 | Accepted |
| [0024](0024-zones-as-exact-layout-classes.md) | Zones are exact-layout classes of the one heap, declared at build time; `Zone<T>` and `ZBox<T>` are not built | Accepted |
| [0025](0025-graphics-abi-and-native-drivers.md) | Graphics: the Direct Rendering Manager interface as FreeBSD's ports see it, implemented natively, with no LinuxKPI | Accepted |
| [0026](0026-desktop-scoria.md) | The desktop is Scoria, a Rust tiling Wayland desktop built in this workspace; ADR-0002 amended for C libraries in `desk/` | Accepted; amended 2026-11-23 |
| [0027](0027-platform-osi-and-device-properties.md) | Platforms may change `_OSI` before the DSDT loads and supply typed device properties; firmware identity includes SMBIOS (amends ADR-0020) | Accepted |
| [0028](0028-x870e-p10-exit-syscall-and-p3.md) | The X870E's P10 performance exit accepts `syscall` (1.043) and exempts `p3` (amends ADR-0011 and ADR-0014 for that exit only) | Accepted |
| [0029](0029-source-layout-by-taxonomy.md) | Drivers by class of hardware, vendors' SoC and board support under `platform/`, a package's kinds of hardware in subdirectories; only directories move | Accepted |
| [0030](0030-kernel-text-dumps.md) | Panics are kept as FreeBSD text dumps on a disk, written by a polled NVMe queue of their own | Accepted |
| [0031](0031-self-hosting-toolchain-rustup.md) | AbyssBSD builds itself with the pinned toolchain, installed by FreeBSD's `rustup-init` package | Accepted |
| [0032](0032-v1-scope-and-performance.md) | v1.0's scope, and full performance compliance at its exit | Accepted |
| [0033](0033-release-2-scope.md) | Release 2: graphics, OpenZFS, a desktop from packages, sound, an installer, and RV64 | Accepted |
| [0034](0034-v1-closed.md) | v1.0 is closed on `dc057fd`: no physical ARM64 run, and 3 runs a side on the X870E, accepted | Accepted |
| [0035](0035-sound-engine.md) | Sound: one engine with two faces, FreeBSD 15.1 as recorded, true reported delay, rerouting of `sound(4)` streams only on request | Proposed |

Template:

```markdown
# ADR-NNNN: Title
- Status: Proposed | Accepted | Superseded by ADR-XXXX
- Date: YYYY-MM-DD

## Context
## Decision
## Consequences
```
