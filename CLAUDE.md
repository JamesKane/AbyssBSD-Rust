# AbyssBSD: working notes for Claude

A from-scratch Rust reimplementation of modern 64-bit FreeBSD kernel subsystems (UEFI + ACPI only)
that runs unmodified FreeBSD userland. Read `docs/ROADMAP.md` for the current phase, and
`docs/ENGINEERING.md` before writing code. Development is **QEMU first** through P5 (ADR-0010).

## Hard rules

- **No external crates.** Kernel/loader: `core` + `alloc` only. Host tools/tests: `std` allowed.
  Every Cargo dependency must be a `path =` inside the workspace (ADR-0002).
- Pinned **stable** Rust, edition 2024, built-in targets only. No nightly, no `-Zbuild-std` (ADR-0003).
- Every change must build for **both** `x86_64` and `aarch64`.
- Algebraic types: enums for states, newtypes for addresses/IDs/units, typestate for lifecycles,
  `Result<_, Errno>` on syscall paths, no panics on untrusted input.
- Every `unsafe` block has a `// SAFETY:` comment. Inline asm only in `arch/*`.
- **Don't touch the physical machines** (no ssh, no captures, no boots) until FreeBSD userland
  runs end to end in QEMU (P6, ADR-0010).
- **Performance parity** (ADR-0011, ADR-0014): from P2 on, each component a phase measures must be,
  overall (the geometric mean of its benchmarks), no more than 2% slower than stock FreeBSD 15.1 on
  the same machine, and ideally faster. Single microbenchmarks are diagnostics, not gates. See
  `docs/PERFORMANCE.md`.
- FreeBSD source is a behavioral **reference**, not something to transliterate. Never consult GPL
  code. MIT-licensed sources may be used as BSD-licensed ones are; files derived from them carry
  `SPDX-License-Identifier: MIT` instead of BSD-2-Clause, and keep the original copyright notice
  for attribution, with the AbyssBSD Project's listed after the originator's.
- Drivers with no FreeBSD counterpart are written from the clean-room specifications in
  `~/Projects/OS/chinese-wall/specs/` (`panthor`, `linlon-dpu`, `sky1-soc`, `sky1-dp-tx`, ...).

## Environment

- FreeBSD reference source: `../freebsd-src` (16.0-CURRENT). The ABI target is FreeBSD 15.x
  userland (ADR-0004).
- Build/test server: `ssh abyss-build` (alias in ~/.ssh/config, currently 192.168.0.14; FreeBSD 15.1 amd64, 20 threads, 128 GiB, `doas`). Used
  for UFS2 images (`makefs`), `fsck_ffs`, `abi-check`, bhyve, kyua, and differential tests.
- Local: Rust 1.99, `qemu-system-{x86_64,aarch64}`, edk2 firmware under `/usr/share/edk2/`.
- ARM64 reference board: **Orange Pi 6 Plus** (CIX P1/Sky1), at `192.168.0.19` (DHCP; it moves after a router reset) in Ubuntu or FreeBSD
  (key login as `jkane`; Ubuntu has passwordless `sudo`, FreeBSD `su`). FreeBSD 16-CURRENT is on the same NVMe. Board
  facts: `docs/HARDWARE.md` §4. Prior bring-up notes are in the sibling project
  `../AbyssBSD/docs/boards/orangepi-6-plus/`, plus `../AbyssBSD/docs/boards/radxa-dragon-q8b/lessons.md`.
  - **Read before experimenting on the board.** Hangs cost power cycles.
  - Don't write to its boot NVMe (Crucial P3: the ESP, Ubuntu, FreeBSD, which stays the default boot).
    AbyssBSD lives on the Samsung 990 PRO (`nda1`, serial S7LANU0Y715456L: ESP `abyssefi`, root
    `abyssroot`), booted as EFI `Boot0007` by BootNext from FreeBSD; root `ssh` by key. Never read
    `/dev/mem` under FreeBSD (it panics).
    Its ground truth (FreeBSD and Linux, captured 2026-11-09) is in `tests/corpus/opi6p/`.
  - "Nothing special": no board-specific config knobs. A board setting means a driver bug.
- AMD64 reference machine: **Ryzen 9 7900X / Gigabyte X870E AORUS ELITE WIFI7**, Fedora 44 at
  `192.168.0.16` (key login; `sudo` needs the user's password, so root steps go through a script
  the user runs). Board facts: `docs/HARDWARE.md` §5.
  - AbyssBSD may write **only to the second NVMe** (the media disk), identified by serial number.
    The Samsung 980 PRO is Fedora's system disk. The WD 8 TB ×2 (`md0`) and HGST 6 TB (`md1`) hold
    user data. Never touch those disks, the Fedora ESP, or Fedora's boot entry.
  - There is no serial console. Use the framebuffer, the persistent log the loader saves to the
    ESP, and the watchdog.
- RV64 reference board: **Banana Pi BPI-SM10** (SpacemiT K3), arriving late 2026. Board facts:
  `docs/HARDWARE.md` §6, ADR-0017; SoC spec in `~/Projects/OS/chinese-wall/specs/spacemit-k3/`.
  - Untouched until FreeBSD riscv64 userland runs end to end in QEMU (P12).
  - Ships with U-Boot and a devicetree only; AbyssBSD needs SpacemiT's edk2 port (UEFI + ACPI).
    Dump the SPI NOR and save the U-Boot environment before changing anything.
- Entry point for everything: `cargo xtask …` (see `docs/BUILD-AND-TEST.md`).

## Common commands

```sh
cargo xtask test --tier unit          # host unit tests (bare `cargo test` does the same)
cargo xtask test --tier boot          # test loader + kernel in QEMU: x86_64; aarch64 only builds (BUILD-AND-TEST.md §4)
cargo xtask --remote test --tier boot --arch x86_64   # the same on the server, plus bhyve
cargo xtask test --tier stress --duration 600   # P2 stress test, 64 threads on -smp 8 (aarch64 off for now)
cargo xtask --remote perf --suite p2  # benchmarks vs FreeBSD 15.1 in bhyve (PERFORMANCE.md §6)
cargo xtask run --arch aarch64        # interactive QEMU (Ctrl-A X quits); --cmdline abyss.halt=1 keeps it up
cargo xtask check                     # fmt, clippy for host and UEFI targets, policy
cargo xtask syscallgen --check        # generated syscall table matches FreeBSD 15.1's list (in the tree)
cargo xtask abi-check                 # lib/base/abi layouts vs FreeBSD headers (on the build server)
cargo xtask --remote test --tier unit # anything, on the build server
```

`lib/base/abi/src/syscall/generated.rs` is generated; edit `tools/syscallgen` instead.
