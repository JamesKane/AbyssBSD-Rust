# ADR-0029: Drivers, libraries and platforms laid out by taxonomy

- Status: Accepted (the owner, 2026-11-29: "looks right, go ahead with the directory moves")
- Amends: [ADR-0020](0020-platform-crates.md), in where an SoC's drivers live

## Context

`drivers/` holds 51 packages side by side, `lib/` 41 and `platform/` 2. Ethernet cards sit beside
one SoC's reset controller. The hardware logic of a driver is in `lib/` under the same name as the
driver in `drivers/` (`xhci`, `hda`, `panthor`), among file systems and checksums. The owner asked
for a layout by taxonomy, along these lines: drivers by class of hardware, and vendors' SoC and
board support together. Where one driver serves two kinds of hardware, as `amdgpu` does, each
one's files go in a subdirectory of the driver.

## Decision

1. **`drivers/<class>/`** holds the drivers by what the hardware is: `block`, `net`, `usb`, `gpu`,
   `sound`, `input`, `char`, `bus`, `gpio`, `iommu`, `time`, `watchdog` and `monitoring`. A driver
   is classed by what it does, not by who made the chip. Under `gpu`, where makers share a lot, they
   come next (`gpu/amd`, `gpu/nvidia`, `gpu/arm`, `gpu/cix`).
2. **A driver's hardware logic sits beside it.** The pure, host-tested crate that today is in
   `lib/` moves next to its driver, as `<driver>/hw` and `<driver>/driver` where there are both. It
   keeps `lib/`'s rules: no `unsafe`, no kernel dependencies.
3. **`platform/<vendor>/<soc or board>/`** is vendor SoC and board support (the sketch's `soc/`;
   the name `platform/` is kept, since ADR-0020 and the policy check use it). It holds the platform
   **description** crate, in `description/`, under ADR-0020's rules unchanged (data only, no
   `unsafe`, no kernel dependencies), and beside it, as crates of their own, the drivers for blocks
   that **exist only in that SoC or board**: clocks, power domains, pins, resets, system
   registers, timers, mailboxes; Apple's management controller. A block licensed to many chips stays
   under `drivers/<class>` (the Cadence I2C and GPIO controllers, Arm's SMMU and display
   processor). A display or USB block stays in its class even when only one SoC has it.
4. **`lib/<kind>/`** keeps only what is not one driver's hardware logic: `base`, `data`, `fs`,
   `firmware`, `cpu` and `protocol`.
5. **Within a package, one subdirectory for each kind of hardware it serves.** What is shared is at
   the top, and nothing there names one kind's registers.
6. **Package names, crate names and what depends on what stay as they are.** Splitting a package
   (item 5) does change module paths: its callers are changed to the new ones, and nothing is
   re-exported under an old one.
7. **`sys/`, `kernel/`, `arch/`, `boot/`, `tools/` and `xtask/` are not part of this.**

### Within packages

**`amdgpu`** (`drivers/gpu/amd/amdgpu/src/`):

| Place | Holds |
|---|---|
| top (shared) | `atom`, `vbios`; `regs`, now only the register window trait; `gcfw`, now only what every firmware file starts with: its common header and why a file is refused |
| `si/` | Southern Islands, as it is |
| `rdna2/` | `ddc`, `discovery`, `display`, `display_regs`, `dmcub`, `doorbell`, `flip`, `gc`, `gc_tables`, `gmc`, `hdmi`, `hpd`, `ih`, `info`, `kiq`, `memory`, `memory_regs`, `modeset`, `mqd`, `pm4`, `psp`, `scanout`, `sdma`, `smu`, `timing`, `uapi`, `vm`; the rest of `regs.rs` and of `gcfw.rs` |

`regs.rs` and `gcfw.rs` were split, since each mixed what both generations use with Raphael's own.
Southern Islands uses only `atom`, `vbios`, `regs` and `gcfw` from outside `si/`.

**`drmn`** (`drivers/gpu/drmn/src/`):

| Place | Holds |
|---|---|
| top (shared) | `lib.rs`: the driver, which picks the side by the PCI maker and chip, and the firmware reader; `sysctls`, the write-to-run triggers both makers' stages use |
| `amd/rdna2/` | `mod.rs` (was `amd.rs`), `debug`, `reset`, `dmcub`, `gart`, `gcload`, `gcring`, `hotplug`, `interrupt`, `kms`, `psp`, `render`, `sink`, `vram` |
| `amd/si/` | `mod.rs` (was `si.rs`), `power` (was `si_power.rs`) |
| `nvidia/` | `control` (the rest of `control.rs`); `mod.rs`, what was NVIDIA's in `lib.rs` |

`rge` serves three Realtek chips in shared files, with no file of one chip's own. It stays as it is.

## What else the moves touch

- the workspace's members and every `path =` dependency;
- the policy check: its vendor-free paths (`lib/devtree`, `lib/acpi-platform`) and its message
  naming `platform/<soc>`;
- `abi-check`'s `lib/abi/` prefix and the generated system call table's path (`syscallgen`, and
  `CLAUDE.md`);
- paths written in comments and documents (about 190 files name a `drivers/` or `lib/` path).
  Earlier ADRs and dated records keep the paths they were written with.

## How it is done

**Progress:** step 1, the moves, is done (2026-11-29). The dependency graph and `Cargo.lock` are
unchanged, every relative path the code reads reaches the file it reached, and each rule that names
a directory still reports a violation planted under the new one. Step 2, the documents and comments,
is done too: paths give the new places, rules once stated by directory now name the pure and driver
crates, and every relative link in the documents resolves. Records keep their paths: earlier ADRs,
captured data and results. A crate a document only plans (`lib/dp`, `lib/kapi`, `lib/collections`
and others) keeps the name it was planned with; it is placed by this ADR when it is made. Step 3,
`amdgpu`'s split, is done: but for one helper now visible across the crate, every statement before
it is a statement after it, and the same tests run under each of the three Mac Pro captures. Step
4, `drmn`'s split, is done too: apart from the paths and the call that is now `nvidia::attach`, its
statements and every string are unchanged. No QEMU case has either maker's GPU, so what attach does
with one is proved by those comparisons and the build, not by running it. All four steps are done.

Four steps, each its own commit, each passing the unit tests, `cargo xtask check` and an `x86_64`
and an `aarch64` boot case: the directory moves with the manifests and the tools' paths; the
documents; `amdgpu`'s split; `drmn`'s split. The first is renames only, so that history follows the
files.

**Timing.** A branch that edits a moved file still merges, since Git follows renames. A file added
under an old directory is placed in the new one and reported as a conflict ("file location") to be
confirmed (tried with Git 2.56). What merges without a word is a **relative path written for the old
depth**: a test that skips when its file is missing then passes. So after such a merge, check that
every relative path reaches something. A file that was split does not carry another branch's edits to
what left it: those conflict, or need to be moved by hand. And where a directory was split, the place
Git suggests for a new file is only where most of the files went: one added at the top of
`amdgpu`'s old sources is suggested for `rdna2/`, whatever it serves, so choose its place by item 5.
The moves are best merged when no other branch has drivers or
libraries in progress.

## The mapping

**drivers/block: storage**

| Package | Now | Proposed |
|---|---|---|
| `ahci` | `drivers/ahci` | `drivers/block/ahci` |
| `nvme` | `drivers/nvme` | `drivers/block/nvme` |
| `virtio-blk` | `drivers/virtio-blk` | `drivers/block/virtio-blk` |

**drivers/net: Ethernet**

| Package | Now | Proposed |
|---|---|---|
| `bge` | `drivers/bge` | `drivers/net/bge` |
| `igc` | `drivers/igc` | `drivers/net/igc` |
| `rge` | `drivers/rge` | `drivers/net/rge` |
| `virtio-net` | `drivers/virtio-net` | `drivers/net/virtio-net` |
| `nicwatch` | `lib/nicwatch` | `drivers/net/nicwatch` |

**drivers/usb: host controllers, class drivers, Type-C**

| Package | Now | Proposed |
|---|---|---|
| `xhci` | `lib/xhci` | `drivers/usb/xhci/hw` |
| `xhci-driver` | `drivers/xhci` | `drivers/usb/xhci/driver` |
| `umass` | `drivers/umass` | `drivers/usb/umass` |
| `rts5453` | `drivers/rts5453` | `drivers/usb/rts5453` |

**drivers/gpu: display and graphics, by maker**

| Package | Now | Proposed |
|---|---|---|
| `drmn` | `drivers/drmn` | `drivers/gpu/drmn` |
| `vgapci` | `drivers/vgapci` | `drivers/gpu/vgapci` |
| `amdgpu` | `lib/amdgpu` | `drivers/gpu/amd/amdgpu` |
| `amd-kms` | `drivers/amd-kms` | `drivers/gpu/amd/kms` |
| `nvgpu` | `lib/nvgpu` | `drivers/gpu/nvidia/nvgpu` |
| `panthor` | `lib/panthor` | `drivers/gpu/arm/panthor/hw` |
| `panthor-driver` | `drivers/panthor` | `drivers/gpu/arm/panthor/driver` |
| `linlondp` | `drivers/linlondp` | `drivers/gpu/arm/linlondp` |
| `sky1-dp` | `drivers/sky1-dp` | `drivers/gpu/cix/sky1-dp` |
| `sky1-dp-tx` | `drivers/sky1-dp-tx` | `drivers/gpu/cix/sky1-dp-tx` |
| `sky1-usbdp-phy` | `drivers/sky1-usbdp-phy` | `drivers/gpu/cix/sky1-usbdp-phy` |
| `gop-kms` | `drivers/gop-kms` | `drivers/gpu/firmware/gop-kms` |
| `fb-console` | `drivers/fb-console` | `drivers/gpu/firmware/fb-console` |
| `kms-check` | `lib/kms-check` | `drivers/gpu/common/kms-check` |
| `edid` | `lib/edid` | `drivers/gpu/common/edid` |
| `drm-fourcc` | `lib/drm-fourcc` | `drivers/gpu/common/drm-fourcc` |

**drivers/sound**

| Package | Now | Proposed |
|---|---|---|
| `hda` | `lib/hda` | `drivers/sound/hda/hw` |
| `hda-driver` | `drivers/hda` | `drivers/sound/hda/driver` |

**drivers/input**

| Package | Now | Proposed |
|---|---|---|
| `hkbd` | `drivers/hkbd` | `drivers/input/hkbd` |
| `hms` | `drivers/hms` | `drivers/input/hms` |
| `hcons` | `drivers/hcons` | `drivers/input/hcons` |
| `hsctrl` | `drivers/hsctrl` | `drivers/input/hsctrl` |
| `virtio-input` | `drivers/virtio-input` | `drivers/input/virtio-input` |

**drivers/char: serial lines and entropy**

| Package | Now | Proposed |
|---|---|---|
| `uart` | `drivers/uart` | `drivers/char/uart` |
| `uart-16550` | `drivers/uart-16550` | `drivers/char/uart-16550` |
| `uart-pl011` | `drivers/uart-pl011` | `drivers/char/uart-pl011` |
| `virtio-random` | `drivers/virtio-random` | `drivers/char/virtio-random` |

**drivers/bus: bus controllers and bridges**

| Package | Now | Proposed |
|---|---|---|
| `isa` | `drivers/isa` | `drivers/bus/isa` |
| `cdnc-i2c` | `drivers/cdnc-i2c` | `drivers/bus/i2c/cdnc-i2c` |

**drivers/gpio**

| Package | Now | Proposed |
|---|---|---|
| `cdns-gpio` | `drivers/cdns-gpio` | `drivers/gpio/cdns-gpio` |

**drivers/iommu**

| Package | Now | Proposed |
|---|---|---|
| `smmu` | `drivers/smmu` | `drivers/iommu/smmu` |

**drivers/time: clocks and timers**

| Package | Now | Proposed |
|---|---|---|
| `atrtc` | `drivers/atrtc` | `drivers/time/atrtc` |
| `rx8803` | `drivers/rx8803` | `drivers/time/rx8803` |
| `timers` | `drivers/timers` | `drivers/time/timers` |

**drivers/watchdog**

| Package | Now | Proposed |
|---|---|---|
| `amdsbwd` | `drivers/amdsbwd` | `drivers/watchdog/amdsbwd` |
| `ichwd` | `drivers/ichwd` | `drivers/watchdog/ichwd` |
| `sbsa-gwdt` | `drivers/sbsa-gwdt` | `drivers/watchdog/sbsa-gwdt` |

**drivers/monitoring: sensors and hardware errors**

| Package | Now | Proposed |
|---|---|---|
| `amdsmn` | `drivers/amdsmn` | `drivers/monitoring/amdsmn` |
| `amdtemp` | `drivers/amdtemp` | `drivers/monitoring/amdtemp` |
| `apei` | `drivers/apei` | `drivers/monitoring/apei` |

**platform: vendor SoCs and boards**

| Package | Now | Proposed |
|---|---|---|
| `cix-sky1` | `platform/cix-sky1` | `platform/cix/sky1/description` |
| `sky1-clk` | `drivers/sky1-clk` | `platform/cix/sky1/clk` |
| `sky1-pd` | `drivers/sky1-pd` | `platform/cix/sky1/pd` |
| `sky1-pinctrl` | `drivers/sky1-pinctrl` | `platform/cix/sky1/pinctrl` |
| `sky1-reset` | `drivers/sky1-reset` | `platform/cix/sky1/reset` |
| `sky1-syscon` | `drivers/sky1-syscon` | `platform/cix/sky1/syscon` |
| `sky1-gpt` | `drivers/sky1-gpt` | `platform/cix/sky1/gpt` |
| `cix-mbox` | `drivers/cix-mbox` | `platform/cix/sky1/mbox` |
| `apple-mac` | `platform/apple-mac` | `platform/apple/mac/description` |
| `asmc` | `drivers/asmc` | `platform/apple/mac/smc` |

**lib/base: types and utilities everything uses**

| Package | Now | Proposed |
|---|---|---|
| `abi` | `lib/abi` | `lib/base/abi` |
| `addr` | `lib/addr` | `lib/base/addr` |
| `regs` | `lib/regs` | `lib/base/regs` |
| `intmap` | `lib/intmap` | `lib/base/intmap` |
| `radix` | `lib/radix` | `lib/base/radix` |
| `logring` | `lib/logring` | `lib/base/logring` |
| `ktest` | `lib/ktest` | `lib/base/ktest` |

**lib/data: checksums, ciphers and file formats**

| Package | Now | Proposed |
|---|---|---|
| `crc` | `lib/crc` | `lib/data/crc` |
| `crypto` | `lib/crypto` | `lib/data/crypto` |
| `guid` | `lib/guid` | `lib/data/guid` |
| `gpt` | `lib/gpt` | `lib/data/gpt` |
| `elf` | `lib/elf` | `lib/data/elf` |
| `ustar` | `lib/ustar` | `lib/data/ustar` |
| `demangle` | `lib/demangle` | `lib/data/demangle` |
| `font` | `lib/font` | `lib/data/font` |

**lib/fs: file systems**

| Package | Now | Proposed |
|---|---|---|
| `ufs` | `lib/ufs` | `lib/fs/ufs` |
| `fat` | `lib/fat` | `lib/fs/fat` |
| `cd9660` | `lib/cd9660` | `lib/fs/cd9660` |
| `geom` | `lib/geom` | `lib/fs/geom` |

**lib/firmware: firmware tables and languages**

| Package | Now | Proposed |
|---|---|---|
| `acpi-tables` | `lib/acpi-tables` | `lib/firmware/acpi-tables` |
| `aml` | `lib/aml` | `lib/firmware/aml` |
| `acpi-platform` | `lib/acpi-platform` | `lib/firmware/acpi-platform` |
| `acpi-corpus` | `lib/acpi-corpus` | `lib/firmware/acpi-corpus` |
| `devtree` | `lib/devtree` | `lib/firmware/devtree` |
| `smbios` | `lib/smbios` | `lib/firmware/smbios` |

**lib/cpu: page tables and processor features**

| Package | Now | Proposed |
|---|---|---|
| `pt` | `lib/pt` | `lib/cpu/pt` |
| `iommu` | `lib/iommu` | `lib/cpu/iommu` |
| `idregs` | `lib/idregs` | `lib/cpu/idregs` |

**lib/protocol: device and terminal protocols, as data**

| Package | Now | Proposed |
|---|---|---|
| `usb` | `lib/usb` | `lib/protocol/usb` |
| `hid` | `lib/hid` | `lib/protocol/hid` |
| `scsi` | `lib/scsi` | `lib/protocol/scsi` |
| `vtterm` | `lib/vtterm` | `lib/protocol/vtterm` |
