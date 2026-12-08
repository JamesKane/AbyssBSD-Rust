# Supported hardware

What AbyssBSD is known to run on, and how that is known. [HARDWARE.md](HARDWARE.md) has the full
driver matrix, the boards' details, and what is planned. Its status column is about each driver's
maturity; this list says only what has been seen to work, and on what.

A machine needs 64-bit UEFI (EFI 1.10 or later on x86) with a framebuffer, and ACPI
([HARDWARE.md §1](HARDWARE.md#1-platform-requirements)). x86 processors need x86-64-v2; Arm
processors need Armv8.1-A and a GICv3. Machines that offer only a device tree are not supported.

Evidence is one of:

- **CI:** a boot case of `cargo xtask test --tier boot`.
- **Machine, date:** run on that physical machine, last seen working then. These are not rerun on
  every change.

## Machines

| Machine | State | Evidence |
|---|---|---|
| QEMU `q35` with OVMF (x86) | Supported | CI: `x86_64`, `x86_64-shell`, `x86_64-multiuser`, `x86_64-net` |
| bhyve with UEFI (x86) | Supported | CI: the `x86_64-bhyve*` cases |
| QEMU `virt` with edk2 (Arm; QEMU 11 or later for the tests) | Supported | CI: `aarch64`, `aarch64-shell`, `aarch64-multiuser`, `aarch64-net`, `aarch64-el2`, `aarch64-smmu` |
| Ryzen 9 7900X, Gigabyte X870E AORUS ELITE WIFI7 | Supported | Installed on an NVMe; performance suites, 2026-12-07; device tree and network, 2026-12-08 |
| Orange Pi 6 Plus (CIX P1) | Supported | Installed on an NVMe; performance suites, November 2026, and kyua, 2026-12-03. Not part of v1.0's exit runs: the board is lent out |
| Core i7-12700KF, MSI PRO Z690-A | Partly | Boots from a SATA SSD with the network up, 2026-11-25. Not part of any suite. Its Radeon card needs `hw.drmn.kms=0` |
| Ryzen 7 9700X, ASRock B650E Taichi Lite | Not verified | Surveyed from Linux only |
| Mac Pro (Late 2013) | Not supported | Bring-up is parked ([MACPRO.md](MACPRO.md)) |
| Other UEFI and ACPI machines | Untested | The drivers match by class where the hardware has one (PCI, NVMe, AHCI, xHCI, HD Audio) |

## Devices

### Storage

| Device | Driver | Evidence |
|---|---|---|
| NVMe | `nvme` (`nda`) | CI; the root disk on the X870E and the Orange Pi |
| SATA (AHCI) | `ahci` (`ada`) | CI; Z690-A, 2026-11-25 (its root) |
| virtio-blk | `vtblk` (`vtbd`) | CI |
| USB mass storage (bulk-only and UAS) | `umass` (`da`) | CI. Physical USB media is in no suite |

### Network

| Device | Driver | Evidence |
|---|---|---|
| virtio-net | `vtnet` | CI |
| Realtek RTL8126 (5 GbE) | `rge` | Orange Pi, the board's network |
| Realtek RTL8125D, revision 1 (2.5 GbE) | `rge` | X870E, 2026-12-08 (2.5 Gb, DHCP) |
| Realtek RTL8125D, revision 2 | `rge` | Host tests only |
| Intel I225 and I226 (2.5 GbE) | `igc` | Z690-A (I225-V), 2026-11-25: link, DHCP, ping. One queue, no offloads |

Other Realtek parts (RTL8125, RTL8125B, RTL8127), Intel 1 GbE, and Wi-Fi have no driver.

### Console, input, USB

| Device | Driver | Evidence |
|---|---|---|
| UEFI framebuffer console and virtual terminals | `vt`, `fb-console` | CI; X870E |
| Serial ports (16550, PL011) | `uart` | CI; the Orange Pi's debug header |
| USB 3 host controllers (xHCI, on PCI or in ACPI) | `xhci` | CI (PCI); X870E (PCI); Orange Pi (ACPI) |
| USB hubs, keyboards, mice | `uhub`, `hkbd`, `hms` | CI; X870E, 2026-12-08 |
| A keyboard's media and power keys | `hcons`, `hsctrl` | Not verified on a device |
| virtio input | `vtinput` | CI |

USB4 and Thunderbolt tunneling have no driver.

### Graphics and audio

| Device | Driver | Evidence |
|---|---|---|
| Any machine's UEFI framebuffer, as `/dev/dri/card0` | `gop-kms` | Sway runs on it in a virtual machine (by hand, not in CI) |
| Sky1 display (DisplayPort) | `linlondp`, `sky1-dp-tx` | Orange Pi, 4K60 under Sway. No built-in panel, one output |
| Sky1 GPU (Immortalis-G720) | `panthor` | Orange Pi, Sway with GLES using a test build of `libdrm`. Not usable with stock packages |
| Radeon 610M in the Ryzen 7000 (display) | `drmn` | X870E, video modes on the KMS card. Experimental |
| NVIDIA cards | `drmn` | Identified only. The framebuffer console works |
| HD Audio controllers | `hdac` | CI; X870E. The codec is found; **there is no sound yet** |

### Platform

| Function | State |
|---|---|
| Power off, reset, power button | Supported (CI) |
| CPU frequency | Supported on AMD (X870E) and through ACPI CPPC (Orange Pi). Not on Intel |
| CPU idle states deeper than a halt | Not supported |
| Suspend and resume | Not supported |
| Watchdog | Intel TCO (CI). AMD and Arm SBSA watchdogs are experimental |
| IOMMU | Arm SMMUv3 translates PCIe DMA on the Orange Pi. Intel VT-d and AMD-Vi are not used |
| Temperature sensors | AMD (X870E) |
| Real-time clock | CMOS, UEFI, and the Orange Pi's RX8900 |
