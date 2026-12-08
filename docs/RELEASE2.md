# Release 2

- Status: **Scope ruled** ([ADR-0033](adr/0033-release-2-scope.md), 2026-12-08). Order, exits and the
  open questions in §8 are proposals
- Date: 2026-12-08
- Follows: v1.0 ([PHASE11.md](PHASE11.md))

Release 2 makes AbyssBSD a system a person can install and use at a desktop, and adds the third
architecture:

1. **Graphics** (ROADMAP M-G).
2. **OpenZFS** (ROADMAP M-Z).
3. **A desktop from FreeBSD's packages**, set up with configuration files to come close to what
   [DESKTOP.md](DESKTOP.md) designs.
4. **An installer.**
5. **RV64** (ROADMAP Phase 12).

Scoria, the desktop written in this workspace (M-D, [ADR-0026](adr/0026-desktop-scoria.md)), is not
part of Release 2. Its design stands.

## 1. Graphics (M-G)

[GRAPHICS.md](GRAPHICS.md) §14 has the steps and their exits. Each display step exits with a capture
of Sway from stock packages. Much was built alongside v1.0; no step is recorded here as closed that
has not been checked against its exit.

| Step | State on 2026-12-08 | Left |
|---|---|---|
| M-G.1: the core, `gop-kms` | Built. Captures on `gop-kms` for both architectures (`tests/graphics/`) | Check the exit's list: both reference machines |
| M-G.2: fences, buffer sharing, `virtio-gpu` 2D | Synchronization objects, sync files and dma-buf are in `sys/drm` | The `virtio-gpu` driver; the graphics test suite (igt) |
| M-G.3: `virtio-gpu` 3D | Not started | All of it |
| M-G.4: the Orange Pi's display | Mode setting runs; Sway at 4K60 | Hotplug and backlight against the exit. Needs the board |
| M-G.5: the Orange Pi's GPU (`panthor`) | Sway draws with OpenGL ES on it, using a test build of `libdrm` | **Not met with stock packages**: FreeBSD's `libdrm` does not find a GPU that is not on PCI. No Vulkan driver for it in 15.1's Mesa package. Needs the board |
| M-G.6: AMD RDNA2 | On the X870E's Radeon 610M: display, video modes, and Sway with OpenGL ES | The Vulkan capture; parity with FreeBSD's `drm-kmod`; the Z690-A's card |

The desktop (§3) depends on M-G.1 for software rendering, and on M-G.6 or M-G.5 for acceleration on
a machine.

## 2. OpenZFS (M-Z)

As ROADMAP M-Z has it: the upstream OpenZFS code on a porting layer, with stock `zpool` and `zfs`.

- **First, an ADR.** It brings C into the kernel build (against ADR-0002 and ADR-0003) and
  CDDL-licensed code into the tree, in a directory of its own, linked at build time (ADR-0005).
- **The loader must read ZFS too**, for a ZFS root: the kernel and its environments are read from
  the pool ([INSTALLER.md](INSTALLER.md) §9 decision 1, step I.2).
- **Exit (proposed):** the ZFS tests in FreeBSD's kyua suite are triaged as v1.0's were; a pool
  written by FreeBSD 15.1 imports and the reverse; a ZFS root boots; and a ZFS component joins the
  performance suite under [ADR-0014](adr/0014-performance-parity-per-component.md).

## 3. The desktop, from packages

Off-the-shelf FreeBSD packages, unmodified, with a set of configuration files ("dot files") kept in
this repository and installed for a new user. It is a profile, not new programs.

| DESKTOP.md's piece | Package | Version in 15.1's amd64 repository, 2026-12-08 |
|---|---|---|
| Compositor, `scoriad` | `sway` (or `niri`, §8 question 1) | 1.12 (`niri` 26.04) |
| Bar | `waybar` | 0.15.0 |
| Launcher | `fuzzel` | 1.15.0 |
| Notifications | `mako` or `swaync` | 1.11.0, 0.12.6 |
| Lock and idle | `swaylock`, `swayidle` | 1.8.6, 1.9.1 |
| Terminal | `foot` | 1.28.0 |
| Wallpaper, outputs, night light | `swaybg`, `kanshi`, `wlsunset` | 1.2.2, 1.9.0, 0.4.0 |
| Screenshots and recording | `grim`, `slurp`, `wf-recorder`, `obs-studio` with `xdg-desktop-portal-wlr` | present |
| Clipboard history | `wl-clipboard`, `cliphist` | present |
| Games | `gamescope` | 3.13.8 |
| Seat access | `seatd` | 0.9.3 |
| Login | `ly` or `sddm` (§8 question 3) | 1.4.1, 0.21.0 |

The arm64 and riscv64 repositories have not been checked.

**What the approximation does not give.** One configuration that reloads atomically with a timed
revert; contrast floors; windows redacted from or private to a capture; the lock and privacy
guarantees as tested requirements; a command palette of every binding; and DESKTOP.md's interaction
rules as tests. Some of these packages also bring D-Bus and PipeWire, which Scoria's core session
does without. All of that remains Scoria's.

**Exit (proposed):** on a machine installed by §4's installer, a new user logs in to the profile
and has a terminal, a browser, the bar, the launcher, notifications, screen lock, a screenshot and
a recording, accelerated on the X870E; the same profile runs on FreeBSD 15.1 with `drm-kmod`, and
differences are listed.

## 4. The installer

v1.0 ships a guide of commands ([INSTALL.md](INSTALL.md)). Release 2 replaces the typing with an
installer on a medium that boots the machine to be installed.

[INSTALLER.md](INSTALLER.md) designs a graphical installer as Scoria components, which Release 2
does not have, so what the installer is made of is open (§8 question 2). Whatever it is:

- **A live medium** built by `cargo xtask`, booting on both architectures.
- **Layouts:** UFS first, then ZFS once M-Z allows, then encrypted (`geom_eli`, not yet written).
- **The same result as the guide:** FreeBSD's own layout and configuration, so FreeBSD's tools
  manage what it made.
- **Tested like the guide:** a scripted install onto an empty disk that then boots, as
  `cargo xtask install-test` does today.

**Exit (proposed):** each layout installs in QEMU on both architectures and on the X870E's second
NVMe, and the installed system boots to §3's login.

## 5. RV64

ROADMAP Phase 12, unchanged: `arch/riscv64`, FreeBSD's riscv64 userland multi-user in QEMU, then
the Banana Pi BPI-SM10 ([ADR-0017](adr/0017-rv64-reference-board-bpi-sm10.md)) if its UEFI and ACPI
firmware works, and a performance rule for a board FreeBSD does not run on. It depends on none of
§1 to §4. Release 2 proposes no graphics or desktop for RV64.

## 6. Order

```
v1.0 ─┬─► M-G (rest) ──► desktop profile ──┐
      ├─► M-Z: ADR, kernel ──► loader ZFS ─┼─► installer: UFS ──► ZFS ──► encrypted ──► Release 2
      └─► RV64 (P12) ──────────────────────┘
```

The installer's UFS layout needs only the desktop profile, so it need not wait for M-Z.

## 7. Hardware it depends on

- **Orange Pi 6 Plus:** M-G.4's and M-G.5's exits. It is lent to another project.
- **Z690-A:** M-G.6's second card. It is also the build server, so running AbyssBSD on it stops CI.
- **Banana Pi BPI-SM10:** RV64's board, not yet arrived.

## 8. Open questions

For the owner.

1. **Which compositor does the profile use?** Sway is what M-G is accepted on and already runs here.
   `niri` tiles by scrolling, which is Scoria's default layout, but has not been run here.
   **Proposed:** Sway, with a `niri` profile later.
2. **What is the installer?** (a) FreeBSD's `bsdinstall`, from the base system, taught to install
   AbyssBSD's loader and kernel (not tried); (b) a text installer of our own; (c) INSTALLER.md's
   graphical one, with a toolkit that Release 2 otherwise does not build. **Proposed:** (a).
3. **Login:** `ly` (text) or `sddm` (graphical)? No `greetd` package was found.
4. **Sound.** Not named for Release 2, and there is none today: `sound(4)` is not written
   ([AUDIO.md](AUDIO.md)). A desktop without it is hard to call one. **Proposed:** add AUDIO.md's
   first steps (the OSS devices, then HD Audio).
5. **What else a desktop machine wants** and v1.0 deferred
   ([ADR-0032](adr/0032-v1-scope-and-performance.md)): suspend and resume, CPU idle states, Wi-Fi,
   a battery driver. **Proposed:** none of them in Release 2; say so in its hardware list.
6. **Does Scoria's work start during Release 2?** M-D.1 needs no graphics.
