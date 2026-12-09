# AbyssBSD

**AbyssBSD** is a FreeBSD-compatible operating system kernel written from scratch in Rust for
modern 64-bit UEFI/ACPI hardware. It keeps FreeBSD's proven architecture and stable userland ABI,
drops thirty years of legacy hardware and compatibility baggage, and uses Rust's ownership and
type system to rule out whole classes of kernel bugs.

Unmodified FreeBSD 15.x binaries run directly on AbyssBSD—giving it a complete base system, package
ecosystem, and differential test oracle from day one—while every kernel subsystem (virtual memory,
ULE-style SMP scheduling, ACPI and AML interpreter, device framework, PCIe/MSI-X, NVMe/AHCI/xHCI,
VFS, and UFS2 with soft updates) is built in-house on stable Rust with **zero external crate
dependencies** (`core` and `alloc` only). AMD64 (`x86_64`) and ARM64 (`aarch64`) are developed side
by side as first-class targets, and every phase is gated on matching or beating stock FreeBSD 15.1's
performance on the same hardware. Once the kernel is self-hosting on real AMD64 and ARM64 machines,
the project extends to RV64 (`riscv64gc`), a Rust userland, and Scoria, a Rust tiling Wayland
desktop that runs as FreeBSD userland ([ADR-0026](docs/adr/0026-desktop-scoria.md)).

## Documents

| Document | Purpose |
|---|---|
| [docs/VISION.md](docs/VISION.md) | Goals, non-goals, scope, and what "modern 64-bit subsystems" means |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Kernel structure, crate layout, architecture seams, subsystem map |
| [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md) | The FreeBSD userland ABI contract and how we verify it |
| [docs/compat-deviations.md](docs/compat-deviations.md) | Documented deviations from FreeBSD behavior and why they exist |
| [docs/DRIVER-MODEL.md](docs/DRIVER-MODEL.md) | Device framework, buses, bindings, grants, DMA, and interrupts |
| [docs/DRIVER-ONBOARDING.md](docs/DRIVER-ONBOARDING.md) | Onboarding guide for writing and porting drivers, plus clean-room reverse engineering |
| [docs/VFS.md](docs/VFS.md) | VFS, vnodes, name cache, page and buffer caches, write-back, and file systems |
| [docs/DUMP.md](docs/DUMP.md) | Kernel text dumps: keeping a panic's log on disk (designed, not built) |
| [docs/USB.md](docs/USB.md) | xHCI, USB bus and hubs, HID and input (`kbd`, `evdev`), `vt` terminals, and `umass` |
| [docs/MULTIUSER.md](docs/MULTIUSER.md) | Phase 6 design: dynamic linking, threads, umtx, kqueue, sockets, ptys, security, and `init` |
| [docs/NETWORKING.md](docs/NETWORKING.md) | Phase 7 design: mbufs, interfaces, IPv4/IPv6, TCP, UDP, netlink, kernel TLS, and virtio-net |
| [docs/IOMMU.md](docs/IOMMU.md) | The IOMMU framework and the SMMUv3 driver |
| [docs/GRAPHICS.md](docs/GRAPHICS.md) | Graphics design (DRM interface, `gop-kms`, Sky1 display stack) and board findings |
| [docs/MODULES.md](docs/MODULES.md) | Driver selection and modules |
| [docs/DRIVER-MODEL-SURVEY.md](docs/DRIVER-MODEL-SURVEY.md) | How current operating systems structure drivers: the evidence behind the driver model |
| [docs/DESKTOP.md](docs/DESKTOP.md), [docs/INSTALLER.md](docs/INSTALLER.md) | Draft designs: Scoria, the desktop, and the graphical loader, live medium, and installer |
| [docs/AUDIO.md](docs/AUDIO.md), [docs/BOOTSPLASH.md](docs/BOOTSPLASH.md), [docs/MANUALS.md](docs/MANUALS.md) | Draft designs: sound, the boot splash and boot time, and the system's own manuals |
| [docs/BHYVE.md](docs/BHYVE.md), [docs/LINUXULATOR.md](docs/LINUXULATOR.md), [docs/WINDOWS-GAMES.md](docs/WINDOWS-GAMES.md), [docs/macos-personality-design.md](docs/macos-personality-design.md) | Forward designs: the `vmm` hypervisor, and the Linux, Windows, and (exploratory) macOS personalities |
| [docs/PERFORMANCE.md](docs/PERFORMANCE.md) | The 2% performance parity gate, methodology, fairness rules, and benchmark suites |
| [docs/ENGINEERING.md](docs/ENGINEERING.md) | Rust conventions: algebraic types, `unsafe` policy, errors, style |
| [docs/BUILD-AND-TEST.md](docs/BUILD-AND-TEST.md) | Toolchain, `xtask`, QEMU/bhyve, the build server, the test pyramid |
| [docs/HARDWARE.md](docs/HARDWARE.md) | Platform requirements, supported hardware, and the driver matrix |
| [docs/ROADMAP.md](docs/ROADMAP.md) | Phased roadmap with deliverables and exit criteria |
| [docs/adr/](docs/adr/) | Architecture Decision Records |
| [MANIFESTO.md](MANIFESTO.md) | What AbyssBSD is for and what it will not trade away |

## Status

**Release 1 (v1.0) is live** (closed 2026-12-08, [ADR-0034](docs/adr/0034-v1-closed.md)). Unmodified
FreeBSD 15.1 userland runs multi-user and networked on both architectures in QEMU and bhyve, on the
Orange Pi 6 Plus (CIX Sky1, ARM64) and on the Ryzen 9 7900X / X870E (AMD64), and AbyssBSD builds
itself on amd64 and boots what it built. Every phase was gated on matching or beating stock FreeBSD
15.1's performance. The phase-by-phase record, with evidence, is in [docs/ROADMAP.md](docs/ROADMAP.md);
to install it, see [docs/INSTALL.md](docs/INSTALL.md).

**Next: [Release 2](docs/RELEASE2.md)**, which is under way: graphics (stock Sway runs on the
Sky1, the Radeon 610M, and `virtio-gpu` in QEMU), desktops, sound, an installer, and more hardware.

## License

BSD-2-Clause (see [ADR-0007](docs/adr/0007-license-and-clean-implementation.md)).
