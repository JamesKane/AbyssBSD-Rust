# Hardware Support

## 1. Platform requirements

AbyssBSD supports machines that provide:

| Requirement | AMD64 | ARM64 | RV64 (Day 2) |
|---|---|---|---|
| Firmware | 64-bit **EFI 1.10+** with GOP. A CSM may be present; it is never used ([ADR-0023](adr/0023-hardware-scope-consumer-decade.md)) | UEFI 2.7+, **Arm SystemReady (SR/ES/IR-with-ACPI) or SBSA/BSA-conformant** | UEFI + ACPI (RVI BRS) |
| ACPI | 2.0+ layout: RSDP 2.0/XSDT, MADT, FADT, MCFG, DSDT, at any later table revision | 6.3+: MADT (GICC/GICD/GICR/ITS), GTDT, MCFG, SPCR, IORT, PPTT | 6.6+: RHCT, MADT (RINTC/IMSIC/APLIC) |
| CPU | x86-64-v2 minimum (SSE4.2, POPCNT, CMPXCHG16B). xAPIC **and** x2APIC (firmware may leave x2APIC disabled, as on the X870E) | Armv8.1-A minimum (LSE atomics, PAN, VHE) | RV64GC + Zicsr/Zifencei, Sstc preferred |
| Interrupts | x2APIC + IOAPIC, MSI/MSI-X | GICv3 + ITS (GICv2 only as a stretch for RPi4) | AIA (IMSIC + APLIC) |
| Storage boot | GPT disk with an ESP | GPT disk with an ESP | GPT disk with an ESP |

Machines that provide only a device tree (most hobby ARM SBCs without SystemReady firmware) are
out of scope for Day 1.

**Scope and support lifecycle.** AbyssBSD targets UEFI + ACPI machines that were purchasable new
within the last 10 years—even if the model launched earlier (e.g., the Mac Pro 2013, sold new
through 2019)—assuming maintainers have access to that hardware
([ADR-0023](adr/0023-hardware-scope-consumer-decade.md)). Once hardware lands as **Supported** here,
AbyssBSD plans to keep it maintained for **10–15 years** from that point—potentially longer
depending on how long the underlying components remain actively in the market—again assuming
maintainers have access to that hardware.

The AMD64 floor is what the loader and kernel use: EFI 1.10's boot and runtime services, GOP, and
an ACPI 2.0 RSDP. Anything newer (the RNG protocol, SMBIOS 3) is optional and has a fallback. Out of
scope until we have such a machine: 32-bit EFI on 64-bit CPUs, and T2 Macs.

## 2. Reference platforms

| Tier | AMD64 | ARM64 | RV64 (Day 2, P12) |
|---|---|---|---|
| **Tier 1, virtual** (CI gate) | QEMU q35 + OVMF; bhyve UEFI | QEMU virt (gicv3, acpi=on) + edk2 | QEMU virt (aia=aplic-imsic, acpi=on) + edk2 |
| **Tier 1, physical** (untouched until P6's exit, gating from P8; RV64: untouched until P12's QEMU exit, gating from then) | **Ryzen 9 7900X on Gigabyte X870E AORUS ELITE WIFI7** (dedicated test machine, [§5](#5-board-profile-amd64-ryzen-9-7900x--x870e-aorus-elite-wifi7), [ADR-0009](adr/0009-amd64-reference-machine-ryzen-x870e.md)); **Ryzen 7 9700X on ASRock B650E Taichi Lite** (dev workstation, [§6](#6-board-profile-amd64-ryzen-7-9700x--asrock-b650e-taichi-lite)); **Core i7-12700KF on MSI PRO Z690-A DDR4** (build/test server, [§7](#7-board-profile-amd64-intel-core-i7-12700kf--msi-pro-z690-a-ddr4)) | **Orange Pi 6 Plus** (CIX P1 / Sky1), see [§4](#4-board-profile-orange-pi-6-plus-cix-p1--sky1) and [ADR-0008](adr/0008-arm64-reference-board-orange-pi-6-plus.md) | **Banana Pi BPI-SM10** (SpacemiT K3), see [§8](#8-board-profile-rv64-banana-pi-bpi-sm10-spacemit-k3) and [ADR-0017](adr/0017-rv64-reference-board-bpi-sm10.md). Tier 1 only once it boots UEFI with ACPI |
| **Tier 2, physical (in hand)**: profiled here, booted at milestone exits, not gating merges, no performance gate | **Mac Pro (Late 2013, `MacPro6,1`)**, Apple EFI 1.10, see [§9](#9-board-profile-amd64-mac-pro-late-2013-macpro61) | — | — |
| **Tier 2, best effort** | Other UEFI desktops/laptops | Radxa Orion O6 (same SoC), **Radxa Dragon Q8B** (see below), other SystemReady boards, Raspberry Pi 4/5 with community UEFI+ACPI firmware | Other UEFI+ACPI (RVI BRS) boards |

Release 2 plans work on the Radxa Dragon Q8B, the Mac Pro, and a Dell OptiPlex 3060 Micro (in hand,
not yet surveyed) ([RELEASE2.md](RELEASE2.md) §9).

The three AMD64 reference machines cover both major x86 vendors and microarchitectural families:

- **Ryzen 9 7900X / Gigabyte X870E AORUS ELITE WIFI7** ([§5](#5-board-profile-amd64-ryzen-9-7900x--x870e-aorus-elite-wifi7)): the dedicated AMD64 bare-metal test machine (Zen 4, dual-CCD, dedicated second NVMe for AbyssBSD, Realtek RTL8125 2.5 GbE, ASMedia ASM4242 USB4, RTX 4070 + Radeon 610M).
- **Ryzen 7 9700X / ASRock B650E Taichi Lite** ([§6](#6-board-profile-amd64-ryzen-7-9700x--asrock-b650e-taichi-lite)): the primary development workstation (Zen 5 Granite Ridge, single-CCD, Killer E3000 / RTL8125 2.5 GbE, ASMedia ASM1062 SATA, Intel Maple Ridge Thunderbolt 4, RTX 5070 Ti + Radeon 610M). Boots AbyssBSD from removable USB media.
- **Intel Core i7-12700KF / MSI PRO Z690-A DDR4** ([§7](#7-board-profile-amd64-intel-core-i7-12700kf--msi-pro-z690-a-ddr4)): the FreeBSD 15.1 build/test and `bhyve` benchmark server (`abyss-build`). As a bare-metal USB boot target it exercises Intel-specific paths that the two Ryzen machines lack: hybrid Golden Cove P-cores + Gracemont E-cores, firmware-enabled x2APIC + TSC-deadline LAPIC timer, Intel Speed Shift (HWP), Intel VT-d (DMAR), Intel I225-V (`igc`), and discrete RDNA2 graphics (Radeon RX 6700 XT).

The **Radxa Dragon Q8B** (Qualcomm SC8280XP) runs FreeBSD under ACPI in the sibling project
`../AbyssBSD`: stock GENERIC, root on NVMe, Ethernet, USB, power and thermal, GPU and display. Its
board notes (`../AbyssBSD/docs/boards/radxa-dragon-q8b/`) are our ground truth, and `lessons.md`
there is required reading. Its quirks are driver work, not reasons to exclude it: the kernel runs
at EL1 under Qualcomm's hypervisor, which polices SMMU programming, and ACPI routes clocks and
power through Windows' PEP, so those need native drivers keyed on the SoC. Its GPU, NPU and video
drivers there go through LinuxKPI; here they are rebuilt in Rust ([ROADMAP](ROADMAP.md) open
decision 7).

## 3. Driver matrix

Legend:

- **Status:**
  - **Supported:** Implemented in the tree and passing CI on the virtual Tier 1 platforms (QEMU `q35`, QEMU `virt`, bhyve).
  - **Experimental:** Implemented in the tree (and unit-tested or exercised in QEMU where emulated), awaiting physical-board bring-up and bare-metal verification in **P8** ([ADR-0010](adr/0010-qemu-first-development.md)).
  - **Planned:** Scheduled for a later phase or covered by a clean-room hardware specification in `~/Projects/OS/chinese-wall/specs/`.
- **Phase:** Roadmap phase in which the driver or subsystem is first expected to work.

### Platform and core

| Function / Subsystem | AMD64 | ARM64 | RV64 (Day 2) | Crate / Spec | Status | Phase |
|---|---|---|---|---|---|---|
| Early console & serial terminals | 16550 UART (`uart`, `ttyu*`/`cuau*`, SPCR / COM1) | PL011 / SBSA generic UART (`uart`, SPCR, else **DBG2**) | 16550 UART (32-bit stride, SPCR) | `drivers/char/uart-16550`, `drivers/char/uart-pl011`, `drivers/char/uart` | **Supported** (AMD64/ARM64); **Planned** (RV64) | P1 / P6 / P12 |
| Framebuffer console (`vt`) | GOP framebuffer text (`fb-console`, P1) and virtual terminals (`ttyv0`–`ttyvb`, Track U) | same | same | `drivers/gpu/firmware/fb-console`, `sys/vt` | **Supported** (AMD64/ARM64); **Planned** (RV64) | P1 / P6 / P12 |
| Persistent boot log | Reserved RAM ring that survives warm reset; loader saves it to `\EFI\ABYSS\log\` on next boot | same | same | `lib/base/logring`, `boot/loader-efi` | **Supported** | P1 |
| Interrupt controller | x2APIC / xAPIC, I/O APIC | GICv3 distributor & redistributor | AIA (APLIC MSI mode + S-level IMSIC) | `arch/x86_64`, `arch/aarch64`, `sys/irq` | **Supported** (AMD64/ARM64); **Planned** (RV64) | P2 / P12 |
| MSI / MSI-X | LAPIC message routing | GICv3 ITS | AIA IMSIC | `sys/irq`, `sys/pci`, `arch/aarch64` | **Supported** (AMD64/ARM64); **Planned** (RV64) | P3 / P12 |
| Core timers | TSC (invariant) calibrated against ACPI PM timer (`acpi_timer`), LAPIC timer, 8254 (`attimer`), HPET (`hpet`) | Arm generic timer (virtual/physical) | SBI timer (ACLINT behind firmware, `Sstc`) | `arch/x86_64`, `arch/aarch64`, `drivers/time/timers` | **Supported** (AMD64/ARM64); **Planned** (RV64) | P2 / P3 / P12 |
| Broadcast / wake timer | HPET / LAPIC always-running | Platform timer when generic timer stops in deep idle (Sky1: CIX GPT `CIXH1007`) | — | `specs/sky1-soc` (`03-gpt-timer.md`) | **Planned** | After v1.0 |
| SMP bring-up | INIT-SIPI | PSCI (HVC/SMC per FADT) | SBI HSM | `arch/x86_64`, `arch/aarch64` | **Supported** (AMD64/ARM64); **Planned** (RV64) | P2 / P12 |
| Real-time clock (RTC) | CMOS RTC (`atrtc`, `PNP0B00`, FADT century), UEFI `GetTime` | UEFI `GetTime`; I²C RTC (RX8900, `rx8803`) | UEFI `GetTime`; SpacemiT MMP RTC / RPMI | `drivers/time/atrtc`, `drivers/time/rx8803`, `kernel/src/efirtc.rs`, `sys/clock` | **Supported** (`atrtc`, `efirtc`, read and set, FreeBSD's clock list); **Supported** (`rx8803`: attaches on the board at 0x32 on `iicbus3`); **Planned** (RV64) | P3 / P9 / P12 |
| Watchdog | Intel ICH TCO (`ichwd`); AMD FCH watchdog (`amdsbwd`) | SBSA generic watchdog (`sbsa_gwdt`, GTDT, with Sky1 `WOR`-refresh quirk) | SpacemiT K3/MMP watchdog (`0xD4014000`) | `drivers/watchdog/ichwd` (**Supported**); `drivers/watchdog/amdsbwd`, `drivers/watchdog/sbsa-gwdt` (**Experimental**); `specs/spacemit-k3` (**Planned**) | **Supported** (`ichwd`) / **Experimental** (`amdsbwd`, `sbsa_gwdt`) / **Planned** (RV64) | P3 / P8 / P12 |
| Hardware entropy | `RDRAND` / `RDSEED`, `virtio-random` (`vtrnd`) | `RNDR` (`FEAT_RNG`), `virtio-random` (`vtrnd`); SMCCC TRNG later | `Zkr` (`seed`) / `virtio-random` | `drivers/char/virtio-random`, `sys/random` | **Supported** | P3 |
| System power & events | ACPI S5 (AML `_S5`), FADT reset register, power button (`acpi_button`, SCI/GPE) | PSCI off/reset, ACPI GED (`acpi_ged`) & power button | SBI SRST, ACPI / RPMI power key | `sys/acpi` | **Supported** (AMD64/ARM64); **Planned** (RV64) | P3 / P12 |
| UEFI runtime services | `GetTime`, `GetVariable`/`SetVariable`, `ResetSystem` | same | same | `boot/efi`, `sys/clock` | **Supported** (`GetTime`, `ResetSystem`); **Planned** (`efivar` userland wiring) | P3 |
| Firmware mailbox & transport | — | PCC (PCCT type 2/3 in AML) + SCMI (clocks, resets, power domains, perf) | RPMI over SBI MPXY | `lib/firmware/aml` (PCC region: **Experimental**); `specs/sky1-soc`, `specs/spacemit-k3` (SCMI/RPMI providers: **Planned**) | **Experimental** (AML PCC) / **Planned** (SCMI & RPMI providers) | P3 / P8 / after v1.0 / P12 |
| IOMMU | Intel VT-d (DMAR), AMD-Vi (IVRS) | Arm SMMUv3 (IORT; `drivers/iommu/smmu`, [IOMMU.md](IOMMU.md)), Arm SMMUv2 (SC8280XP) | RISC-V IOMMU (`0xC0F00000`) | `drivers/iommu/smmu`, `sys/iommu`, `lib/cpu/iommu`; `specs/adreno-a690`, `specs/qcom-sc8280xp` | **Experimental** (SMMUv3: attached, not yet translating); **Planned** (the rest) | P9 (SMMUv3, [ADR-0022](adr/0022-smmuv3-in-p9.md)) / after v1.0 (x86, SMMUv2) / Later |
| CPU frequency & idle | ACPI `_CST`/`_PSS`/CPPC (`_CPC`), `MWAIT`, HWP | PSCI `_LPI` idle, ACPI CPPC (`_CPC` with SCMI fastchannel & AMU), Qualcomm EPSS (`QCOM0617`) | ACPI / SBI HSM idle & CPPC | `sys/acpi/src/cppc.rs`, `sys/cpufreq` (CPPC: **Supported** on the Orange Pi 6 Plus), `kernel/src/hwpstate_amd.rs` (AMD CPPC through the MSRs, as FreeBSD's `hwpstate_amd`: **Supported** on the X870E, 2026-11-23); idle states and `_CST`/`_PSS`/HWP: **Planned**; `specs/qcom-sc8280xp` (drivers: **Planned**) | **Supported** (CPPC, ARM64 and AMD64 on AMD); **Planned** (idle, Intel HWP, RV64) | P8.4 / P10 / after v1.0 |
| Temperature sensors | AMD Family 17h/19h/1Ah on-die sensors through the SMN (`amdsmn`, `amdtemp`; `dev.cpu.N.temperature`) | — | — | `drivers/monitoring/amdsmn`, `drivers/monitoring/amdtemp` | **Supported** (on the X870E, 2026-11-23) | P10 |

### Buses and interconnects

| Bus / Controller | Description / Attachment | Crate / Spec | Status | Phase |
|---|---|---|---|---|
| ACPI namespace (`acpi`) | AML interpreter (`lib/firmware/aml`), namespace enumeration, `_STA`/`_CRS`/`_PRT`/`_DEP`, host-PCI bridges (`pcib`), power resources | `sys/acpi`, `lib/firmware/aml` | **Supported** (QEMU/bhyve & Q8B DSDT corpus); **Experimental** (physical board AML) | P3 / P8 |
| PCIe (`pci`, `pcib`) | ECAM (MCFG), PCI-PCI bridges, capability parsing, BAR allocation, MSI/MSI-X | `sys/pci`, `sys/acpi` | **Supported** | P3 |
| ISA / LPC bridge (`isab`, `isa`) | PCI-ISA (LPC) bridge and ISA child bus for chipset peripherals (`ichwd`, `amdsbwd`) | `drivers/bus/isa` | **Supported** | P3 |
| VirtIO PCI (`virtio_pci`) | Modern (`VIRTIO 1.x`) and transitional PCI transport, virtqueues, MSI-X / INTx | `sys/virtio` | **Supported** | P3 |
| USB xHCI (`xhci`) & USB bus (`usbus`, `uhub`) | xHCI 1.2 host controller on PCI (class `0c0330`) and ACPI (`PNP0D10`, Sky1), MSI-X, bulk streams, USB 2.0/3.0 root and external hubs | `drivers/usb/xhci/driver`, `sys/usb`, `drivers/usb/xhci/hw`, `lib/protocol/usb` | **Supported** (PCI in QEMU); **Experimental** (ACPI `PNP0D10` & physical controllers) | Track U (P6) / P8 |
| HID bus (`usbhid`, `hidbus`) | USB HID transport and generic HID report descriptor parser | `sys/hid`, `lib/protocol/hid` | **Supported** | Track U (P6) |
| USB4 / Thunderbolt 3/4 Connection Manager | Software Connection Manager for ASMedia ASM4242 (`174c:2428`, PCI class `0c0340`) on X870E and Intel Maple Ridge Thunderbolt 4 (`8086:1134`) on B650E Taichi Lite: NHI rings, router enumeration, TMU, CLx, PCIe/USB3/DP tunneling | `specs/usb4-cm` | **Planned** | Later |
| Synopsys DWC3 & USB PHYs (SoC glue) | SpacemiT K3 USB2 PHY, USB3/PCIe combo PHY, and DWC3 host/dual-role integration; Qualcomm SC8280XP DWC3 RX threshold quirk | `specs/spacemit-k3` (`07`, `08`), `specs/qcom-sc8280xp` (`01`) | **Planned** | P8 / P12 / Later |
| SpacemiT K3 PCIe (`k3-pcie`) | DesignWare PCIe Gen3 controller and combo PHY (if not fully initialized by UEFI/ECAM) | `specs/spacemit-k3` (`13-pcie.md`) | **Planned** | P12 |

### SoC infrastructure, low-speed peripherals, and hardware monitoring

Drivers planned from the clean-room specifications in `~/Projects/OS/chinese-wall/specs/` for the Tier 1 and Tier 2 boards:

| Device / Subsystem | Target Platform | Description | Spec / Crate | Status | Phase |
|---|---|---|---|---|---|
| CIX Sky1 SoC infrastructure | Orange Pi 6 Plus / Radxa Orion O6 (Sky1) | CIX mailbox (`cix_mbox`), SCMI clocks from the `CLKT` tables (`sky1_clk`), the two S5 reset controllers (`sky1_reset`), the shared register windows (`sky1_syscon`), and the platform tables (`RSTL`/`RSNL`/`DLKL`, `platform/cix/sky1/description`). Power-domain providers, subsystem RCSUs, and CIX GPT (`CIXH1007`) are not written | `platform/cix/sky1/mbox`, `platform/cix/sky1/clk`, `platform/cix/sky1/reset`, `platform/cix/sky1/syscon`, `platform/cix/sky1/description`; `specs/sky1-soc` | **Supported** (mailbox, clocks, resets, shared windows: in use on the board since P8); **Planned** (power-domain providers, RCSUs, GPT) | P8 / after v1.0 |
| CIX Sky1 GPIO, I²C, SPI/XSPI & pinctrl | Orange Pi 6 Plus / Radxa Orion O6 (Sky1) | Cadence GPIO r1p02 (`CIXH1002`, `CIXH1003`) with `gpiobus`/`gpioc`, Cadence I²C r1p14 with `iicbus`/`iic`, and the two pin controllers (`MUX0`, `CIXHA016`). Cadence SPI r1p6 & XSPI flash have no driver | `drivers/gpio/cdns-gpio`, `drivers/bus/i2c/cdnc-i2c`, `platform/cix/sky1/pinctrl`, `sys/gpio`, `sys/iicbus`; `specs/sky1-peripherals` (`01`–`03`, `05`) | **Supported** (GPIO, I²C, pinctrl); **Planned** (SPI, XSPI) | P8 / P9 |
| Realtek RTS5453H USB-C PD controller | Orange Pi 6 Plus / Radxa Orion O6 (Sky1) | I²C USB Type-C Power Delivery controller: port status, data/power role, and DisplayPort Alt-Mode HPD/pin-assignment reporting to the combo PHY and DP-TX | `specs/sky1-peripherals` (`04-usb-pd-rts5453.md`), the sibling port's `rts5453.c` | **Supported** (`drivers/usb/rts5453`: polled status and the sibling's sysctls; attaches on the board at 0x30 and 0x31); **Planned** (feeding the PHY and DP-TX, M-G) | P9 / M-G |
| ITE IT8689E / IT87952E Super I/O & Gigabyte WMI | Ryzen 9 7900X / Gigabyte X870E AORUS ELITE WIFI7 | LPC Super I/O Environment Controller (`0x8689` / `0x8695` / `0x8696`): 16-bit fan tachometers, 6-channel PWM fan control, voltages, PECI/AMD-TSI temperatures, SMBus interlock, and Gigabyte WMI temperature sensor interface | `specs/ite-it87-superio` | **Planned** | Later |
| SpacemiT K3 clocks, resets, pinctrl, GPIO, I²C, SPI, PWM, PDMA, PMIC & thermal | Banana Pi BPI-SM10 (SpacemiT K3) | APBS/MPMU/APBC/APMU/DCIU clocks & resets, pinctrl/GPIO, TWSI I²C, QSPI, PWM, peripheral DMA, P1 PMIC, power domains, and thermal sensors (fallback where not owned by UEFI/ACPI + RPMI) | `specs/spacemit-k3` (`01`, `02`, `04`, `05`, `09`–`11`, `14`, `15`) | **Planned** | P12 / Later |
| Qualcomm SC8280XP core SoC & PEP replacements | Radxa Dragon Q8B (SC8280XP, Tier 2) | QUPv3 GENI UART & I²C, TLMM ACPI GPIO, TrustZone SCM & PAS loader, Command DB, RPMh RSC DRV2 power/clock voting, EPSS CPU DVFS, and TSENS v2 thermal sensors (replacing Windows `PEP0` / `QCOM0617`) | `specs/qcom-sc8280xp` (`01`–`03`) | **Planned** | Tier 2 (P8+) |
| Qualcomm SC8280XP GLINK fabric & PMIC USB-C | Radxa Dragon Q8B (SC8280XP, Tier 2) | TCSR hardware mutex, SMEM v12, IPCC, GLINK native protocol, QRTR, and PMIC GLINK Type-C / DisplayPort Alt-Mode notifications | `specs/qcom-sc8280xp` (`04-smem-ipcc-glink-usbc.md`) | **Planned** | Tier 2 (M-G / Later) |

### Storage

| Driver | Hardware / Interface | Crate / Spec | Status | Phase |
|---|---|---|---|---|
| `vtblk` (`vtbd*`) | VirtIO block device (modern and transitional) | `drivers/block/virtio-blk` | **Supported** | P3 |
| `nvme` (`nda*`) | PCIe NVM Express 1.4/2.0 controllers (admin & per-CPU I/O queues, MSI-X, PRPs) | `drivers/block/nvme` | **Supported** (QEMU/bhyve); **Experimental** (bare-metal NVMe on X870E, B650E, Z690-A & Orange Pi 6 Plus) | P3 / P8 |
| `ahci` / `ahcich` (`ada*`) | SATA AHCI 1.3.1 controllers (NCQ, DMA, MSI-X/MSI/INTx) | `drivers/block/ahci` | **Supported** (QEMU/bhyve); **Experimental** (AMD 600-series AHCI on X870E/B650E, ASMedia ASM1062 on B650E, Intel 600-series AHCI on Z690-A) | P3 / P8 |
| `md` (`md*`) | Memory disks (malloc and swap-backed) | `kernel` (`sys/storage`) | **Supported** | P4 / P5 |
| `umass` (`da*`) | USB mass storage over Bulk-Only Transport (BBB) and USB Attached SCSI (UAS) | `drivers/usb/umass`, `lib/protocol/scsi` | **Supported** (QEMU); **Experimental** (physical USB media in P8) | Track U (P6) / P8 |
| `sdhci_msm` / `k3-sdhci` | Qualcomm SC8280XP SDHCI-MSM v5 and SpacemiT K3 SD/MMC host controller | `specs/qcom-sc8280xp` (`01`), `specs/spacemit-k3` (`03-sdhci.md`) | **Planned** | P12 / Later |
| `k3-ufs` | SpacemiT K3 UFS host controller (128 GB onboard UFS module) | `specs/spacemit-k3` (`17-ufs.md`) | **Planned** | Later |
| `virtio-scsi` | VirtIO SCSI host controller | — | **Planned** | Later |

### Network

| Driver | Hardware / Interface | Crate / Spec | Status | Phase |
|---|---|---|---|---|
| `lo` | Loopback network interface | `sys/net`, `sys/inet` | **Supported** | P6 / P7 |
| `vtnet` | VirtIO network device, published as `vtnetN` | `drivers/net/virtio-net` | **Supported** | P7 |
| `em` (`e1000e`) | Intel I219 / 82574 1 GbE PCIe controllers | — | **Planned** | P8 |
| `igc` | **Intel I225 / I226 2.5 GbE** PCIe controllers (onboard **I225-V** `8086:15f3` on the MSI PRO Z690-A build server) | `drivers/net/igc` | **Experimental** (one queue, MSI, no transmit checksum offload or TSO yet; tested on the host against a model of the register protocol, and run on the Z690-A's I225-V on 2026-11-25: 2500Base-T full duplex, DHCP, 0% loss pinging the router and two hosts, no errors) | P10 |
| `rge` | **Realtek RTL8125 / Killer E3000 (2.5 GbE) & RTL8126 (5 GbE)** PCIe controllers (onboard NICs on the X870E `10ec:8125`, B650E Taichi Lite `10ec:3000`, and Orange Pi 6 Plus: multi-queue RSS, MSI-X, TSO, EEE, PHY microcode patching) | `specs/realtek-rtl8125-delta` | **Supported** (RTL8126, the Orange Pi 6 Plus); **Supported** (RTL8125D revision 1, the X870E's NIC: link, DHCP, ping on 2026-11-23); **Supported, host-tested only** (RTL8125D revision 2); **Planned** (RTL8125, RTL8125B, RTL8127, RSS, TSO) | P8 |
| `dwc_eqos` (`dwmac`) | Synopsys DesignWare EQoS 1 GbE MAC (`0xCAC82000`) with MDIO child bus and Realtek RTL8211F RGMII PHY (onboard NIC on the Banana Pi BPI-SM10) | `specs/spacemit-k3` (`06-dwmac.md`) | **Planned** | P12 |
| `tc956x` | **Toshiba TC9563** PCIe Gen3 switch + dual Synopsys DesignWare XGMAC2 v3.01a 2.5 GbE MACs, XPCS, SerDes PMA, and QCA8081 PHYs (onboard NICs on the Radxa Dragon Q8B) | `specs/tc956x` | **Planned** | Tier 2 (P8+) |

### Human interface (input)

| Driver | Hardware / Interface | Crate / Spec | Status | Phase |
|---|---|---|---|---|
| `hkbd` | USB HID keyboards (`kbd` under `kbdmux`, LED control, key repeat, `evdev`) | `drivers/input/hkbd`, `sys/input`, `sys/evdev` | **Supported** | Track U (P6) |
| `hms` | USB HID mice and absolute pointing devices / tablets (`evdev` `/dev/input/event*` and `/dev/sysmouse`) | `drivers/input/hms`, `sys/evdev` | **Supported** | Track U (P6) |
| `hcons` | USB HID Consumer Control collections on `hidbus` (a keyboard's media keys) | `drivers/input/hcons` | **Supported** | Track U (P6) |
| `hsctrl` | USB HID System Control collections on `hidbus` (a keyboard's power, sleep, and wake keys) | `drivers/input/hsctrl` | **Supported** | Track U (P6) |
| `vtinput` | VirtIO input devices: keyboards, mice, and tablets (`virtio 1.2 §5.8`, `kbdmux` and `evdev`) | `drivers/input/virtio-input`, `sys/evdev` | **Supported** | Track U (P6) |

### Graphics and display (M-G)

See [docs/GRAPHICS.md](GRAPHICS.md) for the DRM/KMS architecture and step order.

| Driver | Hardware / Target | Description | Spec / Crate | Status | Phase |
|---|---|---|---|---|---|
| `gop-kms` | All UEFI platforms (QEMU, bhyve, X870E, B650E, Z690-A, Orange Pi 6 Plus, BPI-SM10) | Simple atomic KMS driver over the UEFI GOP boot framebuffer (`/dev/dri/card0`) with seamless handover to native display drivers | `drivers/gpu/firmware/gop-kms`, `sys/drm`, [GRAPHICS.md §7.5](GRAPHICS.md#75-firmware-handover) | **Supported** (merged to main 2026-11-23) | M-G.1 |
| `vgapci` | Any PCI VGA-compatible function (class 0300h; the X870E's RTX 4070 and Radeon 610M, QEMU and bhyve's VGA) | FreeBSD's generic display attachment: the function's place in the tree and `devinfo` name. It changes nothing (it only maps the register aperture for a `drmn` child), so the firmware's decoding and the GOP framebuffer stay as they are; a native driver attaches as its child, as FreeBSD's `drmn0` does | `drivers/gpu/vgapci` | **Supported** (QEMU; the X870E, 2026-12-08) | P10 |
| `drmn` (`drivers/gpu/drmn`) | NVIDIA (the X870E's GeForce RTX 4070, `AD104`) and AMD (its Radeon 610M, Raphael; the Z690-A's RX 6700 XT, Navi 22, later) GPUs; `drmn` is the name FreeBSD's `drm-kmod` gives a graphics device's node | Child of `vgapci` (`drmn0` under `vgapci0`, as FreeBSD's). NVIDIA: identifies the chip, reads its Video BIOS and firmware files, and on request runs the firmware security microcode's FRTS command (`dev.drmn.N.{flush_page,gsp_reset,frts}`). AMD: reads two fixed registers at attach and, on request, the IP discovery table (`discover`) and the display state the firmware left (`display`, 224 reads, no writes) | `drivers/gpu/drmn`, `drivers/gpu/nvidia/nvgpu`, `drivers/gpu/amd/amdgpu`; `specs/nvidia-nova`, `specs/amd-rdna2` | **Experimental** (NVIDIA: `AD104` rev a.1 identified, FRTS run once on the X870E 2026-11-24, protected region 2 created and cleared by a warm reboot; AMD: Raphael attaches, discovery table and GOP display state read on the X870E 2026-11-24); **Planned** (the AMD display adoption and flips, the PSP, the engines: GRAPHICS.md section 16; the NVIDIA GSP boot) | M-G.6 |
| `virtio-gpu` | QEMU (`x86_64`, `aarch64`, `riscv64`) | VirtIO GPU 2D KMS and 3D (Venus / virglrenderer) with host-visible blob memory, fences, and `dma-buf` | [GRAPHICS.md §9](GRAPHICS.md#9-drivers-and-order) | **Planned** | M-G.2 / M-G.3 |
| `linlondp` + `sky1-dp-tx` | Orange Pi 6 Plus / Radxa Orion O6 (CIX Sky1) | Arm China **Linlon-D6** (Mali-D71 / Komeda family) DPU (`CIXH5010`) + 5× **Trilinear DPTX** DisplayPort 1.4 transmitters (`CIXH502F`), USB-C/DP combo PHY, eDP panel (`CIXH5040`), and backlight (`CIXH5041`) | `drivers/gpu/arm/linlondp`, `drivers/gpu/cix/sky1-dp-tx`, `drivers/gpu/cix/sky1-dp`, `drivers/gpu/cix/sky1-usbdp-phy`; `specs/linlon-dpu`, `specs/sky1-dp-tx` | **Supported** on the board (Sway on the DPU, 4K60 over DisplayPort; merged to main 2026-11-23); **Planned** (eDP panel `CIXH5040`, backlight `CIXH5041`, the second pipeline, hot-plug retraining: [GRAPHICS.md §15](GRAPHICS.md)) | M-G.4 |
| `panthor` | Orange Pi 6 Plus / Radxa Orion O6 (CIX Sky1) & RK3588 | Arm **Immortalis-G720** (and Mali-G610) CSF GPU (`CIXH5000`): MCU firmware loader, Command Stream Frontend (CSF) scheduler, GPU MMU (`IoAddressSpace`), tiler heap, and DRM render node for Mesa `panvk` | `specs/panthor` | **Planned** | M-G.5 |
| `amdgpu` / native AMD64 GPU | X870E, B650E Taichi Lite, Z690-A | AMD Radeon 610M (RDNA2 iGPU on 7900X & 9700X), AMD Radeon RX 6700 XT (RDNA2 Navi 22 `1002:73df` on Z690-A), NVIDIA RTX 4070 (Ada `10de:2786` on X870E), or NVIDIA RTX 5070 Ti (Blackwell `10de:2c05` on B650E) native DRM/KMS and render driver | [GRAPHICS.md §9](GRAPHICS.md#9-drivers-and-order) | **Planned** | M-G.6 |
| `msm` (MDSS DPU1 + DP) | Radxa Dragon Q8B (Qualcomm SC8280XP, Tier 2) | Dual-MDSS v8.1 / DPU1 display processor (`0x0ae00000`), 4× DP/eDP controllers, `DISP_CC_0`, and QMP V5 5nm USB4/USB3/DP combo PHYs | `specs/qcom-mdss-dpu` | **Planned** | Tier 2 (M-G) |
| `msm` (Adreno 690) | Radxa Dragon Q8B (Qualcomm SC8280XP, Tier 2) | Qualcomm **Adreno 690** 3D/compute GPU (`QCOM0636` / `0x03d00000`), Cortex-M3 GMU (`a660_gmu.bin`), HFI DVFS, GPUCC, per-process SMMUv2 (`0x03da0000`), and TrustZone PAS 13 Zap shader for Mesa Turnip | `specs/adreno-a690` | **Planned** | Tier 2 (M-G) |
| `k3-display` & PowerVR `pvr` | Banana Pi BPI-SM10 (SpacemiT K3) | SpacemiT K3 DPU (DisplayPort 1.2 / MIPI DSI) and Imagination **PowerVR BXM-4-64** Rogue GPU (`rogue_36.56.104.183_v1.fw`) | `specs/spacemit-k3` (`16-display.md`) | **Planned** | Later |

### Video codecs, NPUs, and audio (Post-Day 1)

| Driver | Hardware / Target | Description | Spec / Crate | Status | Phase |
|---|---|---|---|---|---|
| `linlon-vpu` | Orange Pi 6 Plus / Radxa Orion O6 (CIX Sky1) & SpacemiT K3 | Arm China **Linlon v52_v76** (Mali-V lineage, `CIXH3010`) multi-core stateful video decoder/encoder: session MMU, firmware RPC queues, and V4L2 M2M ABI | `specs/linlon-vpu`, `specs/spacemit-k3` (`18-vpu.md`) | **Planned** | Later |
| `zhouyi-npu` | Orange Pi 6 Plus / Radxa Orion O6 (CIX Sky1) | Arm China **Zhouyi X2 (v3)** NPU (`CIXH4000` at `0x14260000`): TSM, command pools, TCB chains, and `/dev/aipu` ABI | `specs/zhouyi-npu` | **Planned** | Later |
| `hdac` / `hdacc` / `hdaa` | Intel High Definition Audio controllers on PCI (class 0403h): QEMU `ich9-intel-hda`, the X870E's three (`10de:22bc`, `1002:1640`, `1022:15e3`), the Z690-A's | The controller (link reset, command and response rings, codec discovery), each codec, and its audio function group's widget graph, as FreeBSD's `snd_hda` names them. No streams, mixer or `pcmN` yet (docs/AUDIO.md, A2) | `drivers/sound/hda/driver`, `drivers/sound/hda/hw` | **Supported** (QEMU, both architectures: `x86_64-audio`, `aarch64-audio`; on the X870E since 2026-11-24 all three controllers attach, with the Realtek ALC1220 on the Ryzen one); **Planned** (streams, the engine) | P10 / A2 |
| `sky1-audio` | Orange Pi 6 Plus / Radxa Orion O6 (CIX Sky1) | Audio clock/reset unit (`CIXHA018`), IPbloq HD-Audio controller (`CIXH6020`, ALC269VC codec), 5× DP multi-channel I²S controllers, Arm DMA-350, and HiFi5 DSP | `specs/sky1-audio` | **Planned** | M-D / Later |
| `qcom-iris-vpu` | Radxa Dragon Q8B (Qualcomm SC8280XP, Tier 2) | Qualcomm **Iris / Venus VPU 2.0** (`0x0aa00000`): PAS 9 firmware boot, `videocc` Lucid 5LPE PLL & GDSCs, HFI Gen2 queues, and V4L2 M2M stateful H.264/HEVC/VP9 codec | `specs/qcom-iris-vpu` | **Planned** | Tier 2 (Later) |
| `qcom-fastrpc` | Radxa Dragon Q8B (Qualcomm SC8280XP, Tier 2) | Qualcomm **Hexagon CDSP / NSP0** (v68 HVX + HMX): PAS 18 boot, GLINK RPC transport, 14 Apps SMMU context banks, and `/dev/fastrpc-cdsp*` ABI | `specs/qcom-fastrpc` | **Planned** | Tier 2 (Later) |
| `qcom-audioreach` | Radxa Dragon Q8B (Qualcomm SC8280XP, Tier 2) | Qualcomm LPASS AudioReach (GPR, APM/PRM over ADSP GLINK), SoundWire controllers, and WCD9385 codec | `specs/qcom-sc8280xp` (`05-audioreach-soundwire-wcd9385.md`) | **Planned** | Tier 2 (Later) |
| `spacemit-i2s` | Banana Pi BPI-SM10 (SpacemiT K3) | SpacemiT K3 I²S audio controller | `specs/spacemit-k3` (`12-i2s.md`) | **Planned** | Later |

## 4. Board profile: Orange Pi 6 Plus (CIX P1 / Sky1)

The ARM64 Tier 1 physical machine. The sibling project `../AbyssBSD` brought FreeBSD 16-CURRENT up
on it. Its board notes (`../AbyssBSD/docs/boards/orangepi-6-plus/README.md`) are our ground truth
for this hardware, and its Q8B `lessons.md` has the general bring-up hazards.

| Item | Fact | What it means for AbyssBSD |
|---|---|---|
| SoC | CIX P1 (CD8180, "Sky1"): 12 Armv9.2 cores, 4× A720 @ 2.6 GHz + 4× A720 @ 2.5 GHz + 4× A520; 32 GB. Five PPTT clusters; Linux's capacities: CPUs 0-1 1024, 2-5 (A520) 279, 6-7 905, 8-9 866, 10-11 984. The boot CPU is MPIDR `0xA00` | Three core classes, so the scheduler needs capacity-aware placement (PPTT + `_CPC`). The MADT's efficiency class is 0 on every CPU, so it can't tell them apart. Armv9.2 means PAC, BTI, MTE, and SVE are available |
| Firmware | UEFI, ACPI only (no DT): APIC (MADT), GTDT, IORT, MCFG, PCCT, PPTT, SDEI, DBG2, CSRT, DSDT + 2 SSDTs. **No SPCR** | Early console must fall back to **DBG2** (COM2, `ARMH0011` at `0x40d0000`). No board-specific settings ("nothing special") |
| Exception level | UEFI enters the kernel at **EL2**. VHE capable. No vendor hypervisor | The arm64 entry path must handle EL2: install a minimal EL2 stub and drop to EL1 for Day 1, leaving EL2 available for a future hypervisor |
| FP/SIMD | **SVE** implemented | `FpuState` must save SVE state, `AT_HWCAP`/`AT_HWCAP2` must advertise it correctly, and the SVE vector length must be restored after core power-down |
| Interrupts | GICv3 + ITS (GICv4.1), 512 SPIs. Arm erratum 2941627 applies (Linux works around it) | Errata framework in `arch/aarch64` from P2. Investigate 2941627 before relying on ITS under load |
| Timers | Generic timer at 1 GHz. GTDT has **no memory-mapped timer**. Core timers **stop in `_LPI` power-down states** | Deep idle needs a broadcast event timer: CIX GPT (`CIXH1007`, 25 MHz). Until then, idle uses WFI only |
| Idle / DVFS | `_LPI` (WFI, core off, cluster off) via PSCI. `_CPC` with SystemMemory desired-perf (SCMI fastchannel) and FFixedHW AMU counters | Generic ACPI CPPC driver (`acpi_cppc`, P8.4, working on the board) and `_LPI` (after v1.0). The firmware leaves `_LPI`'s context-lost flag clear, so use the PSCI state-type bit |
| Clocks / power | Power domains as ACPI power resources (`_PR0`/`_PR3`) whose `_ON`/`_OFF` write SoC registers through `SystemMemory` regions. Clocks are **AML methods that speak SCMI themselves**: `\_SB.CCLK` (`CIXHA010`: `GCLK`, `SCLK`, `CLKD`, `CLKC`) calls `\_SB.PMMX`, which writes SCMI messages, under a PCC shared-memory header (signature `0x50434303`), into a `SystemMemory` mailbox at `0x065D0000` that no device's `_CRS` covers, serialized by the AML mutex `MBXM`. The thermal zones' `_TMP` read SCMI sensors the same way. No PCC operation region; the PCCT's one subspace (type 2, shared memory `0x83BF1280`, doorbell in `MBX6`) is separate | The AML interpreter needs `SystemMemory` regions, mutexes, `Sleep`, and power resources (P3); no OS mailbox driver is involved, so these methods depend on nothing the device graph orders. The OS's own SCMI agent (`\_SB.SCMI`, over `MBX6`/`MBX7`) is a separate channel |
| Lookup tables | `\_SB.REST` (`CIXA1019`) marks CIX's AML tables, carried by any device: `CLKT` (183 clock lines, SCMI IDs served through `\_SB.CCLK`), `RSTL` (109 reset lines on `RST0` `CIXHA020`, `RST1` `CIXHA021`, and the audio subsystem's `ADSS.ARST`), `RSNL` (130 resource names; type 0x200 counts memory ranges, 0x400 interrupts), `DLKL` (37 device links, flags all 0), `RSVL` (no-map carveouts for `DMA1` at `0xD0000000`, `HDA` at `0xD0700000`, both 7 MiB, and `DSP` at `0xCDE08000`, 1 MiB). An entry names its consumer: `DMA1`'s `CLKT` holds `DMA0`'s clock | `platform/cix/sky1/description` (ADR-0020) reads them into the platform description (DRIVER-MODEL §5.5) at graph build: clock, reset, and link entries become required edges, so drivers for `CCLK`, `RST0`/`RST1`, and `ADSS.ARST` gate most of the SoC |
| AML quirks | DSDT references nonexistent `I2C0.UXC0`–`UXC3`. "Could not update all GPEs" | Unresolved references must be a logged, non-fatal error, never a panic |
| PCIe | ECAM (MCFG), 3 `PNP0A08` root ports | Generic ECAM host. No quirks known |
| Storage | Two NVMe, behind SMMUv3; relaxed ordering off. **Crucial P3 500 GB** (`CT500P3SSD8`, Micron controller): the ESP, Ubuntu, FreeBSD 16-CURRENT, swap. **Samsung 990 PRO 1 TB** (serial S7LANU0Y715456L): AbyssBSD's since 2026-11-10, a 512 MB ESP (`abyssefi`) and a 255 GB UFS2 root (`abyssroot`), the rest free; booted as EFI `Boot0007` by BootNext from FreeBSD | Without the SMMU (firmware leaves bypass), DMA to the RAM at `0x80_0000_0000` lands elsewhere and hangs the board. AbyssBSD translates its PCIe DMA through the SMMUv3s since 2026-11-10 and uses all the RAM (P9, [IOMMU.md](IOMMU.md) §18, [ADR-0022](adr/0022-smmuv3-in-p9.md)). The Crucial disk isn't written until the reimage |
| Network | 2× **RTL8126 5 GbE** on PCIe | The only wired NIC, so P8 needs an `rge`-class driver for the board's exit |
| USB | 10 xHCI hosts described in ACPI as `PNP0D10` (not PCI) | xHCI must attach via ACPI as well as PCI |
| Watchdog | SBSA generic watchdog (GTDT). Writes to the refresh frame **do not refresh** it; refresh through `WOR` | Bring this up early (P3): it turns hangs into resets instead of power cycles |
| Persistent log | **The log ring in RAM does not survive a reset** (2026-11-30). The firmware gives the loader the same pages back, but they read as zeros, also after a reset straight from AbyssBSD into AbyssBSD with the ring cleaned to the point of coherency (`DC CIVAC`). The same after PSCI's warm reset: the firmware (PSCI 1.1) reports `SYSTEM_RESET2`, and one reset with it, type 0 (architectural warm reset), also left zeros; it was a test kernel only, as the kernel and FreeBSD use `SYSTEM_RESET`. What clears them (the firmware, or a cache beyond that point) is not known. No `ERST` table | No `PREVLOG.TXT` on this board: what is printed after `syslogd` stops, and a panic, are seen only on the serial console |
| Console | 10-pin 3.3 V debug header: UART2 pin 1 TX, pin 3 RX, pin 5 GND. GOP framebuffer 1920×1080 | A USB-TTL adapter is the primary bring-up console. The framebuffer console works from P1 |
| RTC | UEFI `GetTime` works under Linux; FreeBSD's `efirtc0` registered but its first read at boot failed with `EIO` ("Error reading time-of-day clock (5)"). Epson RX8900 (`RX008900`) at 0x32 on I2C3 (400 kHz) | `efirtc` and `rx8803` both register at a one-second resolution, `efirtc` first, so the RX8900 gives the boot time when `GetTime` fails (P9). Its voltage-low flag means a lost time: no time is taken from it until the next set clears it |
| USB-C PD | Two Realtek RTS5453 (`CIXH200D`) at 0x30 (`_UID` 1, port 0) and 0x31 (`_UID` 2, port 1) on I2C7 (100 kHz); one shared, level-low `GpioInt` on S5 GPIO 0 line 7 | `rts5453` polls each (1 s) and acknowledges changes; FreeBSD recorded port 0 as `73 00 02 00 00` (USB 3, reversed, host, sink) and port 1 empty |
| AML regions | No `GenericSerialBus` or `GeneralPurposeIo` regions: `EC0` (`CIXHA015`) drives I2C6's registers through `SystemMemory` itself, which is why firmware hides `I2C6` | The region handlers (P9, DRIVER-MODEL §9.3) serve nothing here; the Q8B's AML is their real user |
| Not Day 1 | Immortalis-G720 GPU (Panthor/CSF), Linlon display, HDA (ALC269VC), Zhouyi NPU, Mali-V codec, USB-C PD/DP alt mode | GPU and display belong to M-G. HDA to audio later |

**Access and workflow**

- The board's Crucial NVMe holds Ubuntu (CIX kernel) and FreeBSD 16-CURRENT, which stays the
  default boot and is not written. AbyssBSD runs from the Samsung 990 PRO (since 2026-11-10),
  booted by BootNext from FreeBSD. The ground truth (`acpidump` tables, `devinfo`, `pciconf`,
  Linux register dumps) is in `tests/corpus/opi6p/`.
- Network: `192.168.0.19` (DHCP: it was `.25` and moves after a router reset), whichever OS is booted (user `jkane`, key login). Ubuntu: passwordless
  `sudo`. FreeBSD: `su` (no root password); root ssh is refused, and the console is `ttyv0` only,
  so the serial header is silent under it.
- **Never read `/dev/mem` on the board under FreeBSD.** Reading ACPI tables that way panicked it
  (2026-11-09). The tables are in `tests/corpus/acpi/opi6p/`, from Linux's sysfs.
- The ground truth is captured (P8.0, 2026-11-09): `tests/corpus/opi6p/` (FreeBSD and Linux) and
  `tests/corpus/acpi/opi6p/`. Firmware details found there: most `_STA` methods read firmware
  variables at `0xFFFE0000` (`GETV`), and the embedded controller (battery, AC) is reached by AML
  driving the I2C6 controller directly, under a hardware mutex (`AMTX`); `I2C6` is hidden from the
  OS (`_STA` 0).
- **Read before experimenting.** Hangs cost power cycles. Every risky step starts from the Linux
  and FreeBSD ground truth (register dumps, ACPI tables), with the serial console attached and the
  watchdog armed once it works.

## 5. Board profile: AMD64 Ryzen 9 7900X / X870E AORUS ELITE WIFI7

The AMD64 Tier 1 physical machine. Surveyed read-only from its Fedora 44 install on 2026-10-17.

| Item | Fact | What it means for AbyssBSD |
|---|---|---|
| CPU | AMD Ryzen 9 7900X (Zen 4): 12 cores / 24 threads, 2 CCDs. AVX-512, FSGSBASE, INVPCID, SMEP, SMAP, UMIP, PKU, RDSEED, SHA, VAES, CPPC. **No LA57.** **No TSC-deadline** | 4-level paging. XSAVE state includes AVX-512. The LAPIC timer runs in one-shot mode, calibrated against HPET/TSC. Two CCDs with separate L3 caches, so topology (CPUID leaf `0x8000001E`/`0x80000026`, PPTT absent) matters for scheduling |
| Memory | 96 GB DDR5 | — |
| Firmware | AMI UEFI F2 (2024-08-14), 64-bit. **Secure Boot disabled, setup mode**. Boot entry `Boot0001` Fedora only | Our unsigned loader boots. AbyssBSD adds its own boot entry and never edits Fedora's |
| Firmware quirk | `ExitBootServices` **never returns** when the memory map holds an OS-defined memory type (`0x8000_0000` and up). Found 2026-11-23 on the first boot of the install USB: the firmware runs its exit-time events, then stops, with no exception and nothing for a sampler to see. Linux's EFI stub, which uses only standard types, passes on the same stick and port | The loader allocates **only `EfiLoaderData`** (and `EfiLoaderCode` for the kernel image) and relabels its handoff data and log ring by address range in the map it hands the kernel (`boot/loader-efi/src/tracked.rs`). Do not reintroduce OS-defined types |
| Firmware quirk: file writes | `EFI_FILE_PROTOCOL.Write` of some large buffers (seen: about 180 KB from `0xcbee00040` in one call) returns **`EFI_UNSUPPORTED`** with 0 bytes taken, after allocating the whole file and writing part of it; after `Close` the directory entry stays at size 0 and the clusters are lost (2026-11-30). 32 KiB calls from the same buffer, and one call from a page-aligned copy below 4 GiB, succeeded | The loader writes in 32 KiB pieces and deletes a file not written whole. What exactly is refused is not known ([ROADMAP.md](ROADMAP.md), P10's carried item) |
| ACPI | APIC (MADT), FACP, FACS, DSDT, **15 SSDTs**, HPET, MCFG, IVRS, BGRT, TPM2, VFCT, WDRT, WSMT, FPDT, FIDT. **No SPCR** | A large AML corpus from AMD and AMI firmware. WDRT gives the watchdog. IVRS describes AMD-Vi for after v1.0 |
| Interrupts | Firmware leaves the APIC in **xAPIC** mode (CPUID shows no x2APIC). IOAPIC. MSI/MSI-X | The APIC driver must support xAPIC MMIO as well as x2APIC MSRs |
| Timers | Invariant TSC (`constant_tsc`, `nonstop_tsc`), HPET, LAPIC | TSC is the timecounter. HPET is used for calibration |
| CPU frequency | `amd-pstate-epp` under Linux (MSR-based CPPC; the firmware's `_CPC` is all fixed-hardware MSRs, `0xC00102B0`-`B4`). Highest performance of CPU0: 196 | `hwpstate_amd` (as FreeBSD's): enables CPPC on all 24 cores and programs the request as FreeBSD does (EPP 0, minimum = lowest, maximum = desired = highest); `dev.cpu.N.freq` is measured with APERF/MPERF (4.4-5.6 GHz seen), `dev.hwpstate_amd.N.{epp,minimum_performance,maximum_performance,desired_performance}` change it (verified: a maximum of 100 gives 3.4 GHz, 60 gives 2.0 GHz) |
| Temperatures | Linux: `k10temp` (Tctl and per-CCD) through the SMN; ACPI offers only a dummy thermal zone (`TZ10`, a constant 17 °C) | `amdsmn` and `amdtemp`, children of `hostb0` as on FreeBSD (2026-11-23): `dev.amdtemp.0.core0.sensor0` (Tctl), `dev.amdtemp.0.ccd0`/`ccd1`, and `dev.cpu.N.temperature` on all 24 CPUs. Seen: idle Tctl 51 °C with the dies at 40 °C, 95 °C within 14 s of an all-core load |
| Display | Boot VGA (UEFI GOP) is the **NVIDIA RTX 4070** (`10de:2786`). The iGPU (Radeon 610M) is also present | The GOP framebuffer console is the primary bring-up console. Native GPU drivers belong to M-G |
| Storage | NVMe 0: Samsung 980 PRO 2 TB, **Fedora system disk**. **Second NVMe (`nda1`): AbyssBSD media**, a WD PC SN740 256 GB (serial `24413C804394`): a 512 MiB ESP (`abyssefi`), a 118 GiB UFS2 root (`abyssroot`), and the rest unallocated; installed 2026-11-23, booted by BootNext (`Boot0003`). AMD 600-series AHCI ×2 | AbyssBSD owns only the second NVMe. AHCI is exercised by the P3 driver |
| Data disks | **2× WD 8 TB (Linux RAID 0, `md0`) and 1× HGST 6 TB (`md1` member), user data** | Never written. The storage stack attaches them read-only through v1.0, and `xtask deploy` refuses any target other than the designated media NVMe |
| Network | **Realtek RTL8125D 2.5 GbE** (`10ec:8125` rev `0c`; Linux: RTL8125D, XID 688, hardware revision `0x68800000`, `MAC_R25D_1` in FreeBSD's `rge(4)`), MediaTek MT7925 Wi-Fi 7 | `rge`-family driver, shared with the RTL8126 on the Orange Pi 6 Plus: **RTL8125D_1 is programmed** (2026-11-23, from FreeBSD's `rge(4)`; link, DHCP and ping verified on the board; `_2` is host-tested only). Wi-Fi is out of scope for Day 1 |
| USB | AMD 800-series chipset xHCI ×2, CPU xHCI ×3, ASMedia ASM4242 USB4 host router + xHCI | xHCI on PCI. USB4/Thunderbolt tunneling is out of scope for Day 1 |
| Serial | No SPCR. ACPI lists FCH UARTs (`AMDI0020` ×5) and Super I/O ports (`PNP0500` ×4), but no rear-panel COM port is known | **No serial console.** See the console strategy below |
| Other | TPM 2.0, AMD PSP/CCP, HD Audio ×3, I²C (`AMDI0010`), GPIO (`AMDI0030`) | Not Day 1 |

**Console strategy without serial.**

1. **GOP framebuffer console** from P1 (on the RTX 4070's output).
2. **Persistent log ring** in a loader-reserved RAM region that survives a warm reset. On the next
   boot the loader saves the previous boot's log to `\EFI\ABYSS\log\` on the media NVMe's ESP, where
   Linux (or `xtask`) can read it.
3. **AMD FCH watchdog** (from WDRT) in P3, so hangs become warm resets and the log survives.
4. Optional: a polled transmit-only UDP log over the RTL8125 (shared code with the P8 driver), or
   a PCIe 16550 serial card that the loader finds through UEFI PCI I/O and passes to the kernel.
   The serial card is a cheap hardware addition worth considering.
5. USB keyboard input arrives with the USB track (needed for interactive login by P6).

**Access and workflow.**

- Fedora 44 at `192.168.0.16` (user `jkane`, key login; `sudo` requires the user's password, so
  root steps go through a script the user runs).
- Fedora stays as the Linux ground truth (ACPI dumps, `lspci`, register state).
- AbyssBSD is installed onto the **second NVMe**, with its own ESP and its own UEFI boot entry,
  selected with `BootNext` (`efibootmgr -n`) from Fedora so a failed boot falls back to Fedora on
  reset.

## 6. Board profile: AMD64 Ryzen 7 9700X / ASRock B650E Taichi Lite

The primary AMD64 development workstation (`192.168.0.15`, Fedora Linux 44). Surveyed read-only on
2026-10-28.

| Item | Fact | What it means for AbyssBSD |
|---|---|---|
| CPU | AMD Ryzen 7 9700X (Zen 5, Granite Ridge, Family `0x1a` Model `0x44` Stepping 0): 8 cores / 16 threads, single CCD (32 MiB L3). Full-width AVX-512 (`avx512f`/`dq`/`ifma`/`cd`/`bw`/`vl`/`bf16`/`vbmi`/`vbmi2`/`vnni`/`bitalg`/`vpopcntdq`/`vp2intersect`), FSGSBASE, INVPCID, SMEP, SMAP, UMIP, PKU, RDSEED, SHA, VAES, GFNI, MOVDIRI/MOVDIR64B, CPPC, AVIC/x2AVIC. **No LA57** (48-bit physical/virtual). **No TSC-deadline** | 4-level paging. XSAVE state includes AVX-512. Single CCD means uniform L3 topology across all 16 threads (contrasting with the dual-CCD 7900X). LAPIC timer runs in one-shot mode calibrated against HPET/TSC |
| Memory | 48 GB DDR5 (~46 GiB usable after Radeon 610M UMA carveout) | — |
| Firmware | AMI UEFI 3.20 (2025-02-21), 64-bit. **Secure Boot disabled, setup mode** | Our unsigned UEFI loader boots directly from removable USB media |
| ACPI | APIC (MADT), BGRT, DSDT (~471 KB), FACP, FACS, FIDT, FPDT, HPET, IVRS, MCFG, **14 SSDTs**, TPM2, VFCT, WSMT. **No SPCR, no WDRT** | Second large AMD/AMI AML corpus (`ASRock` / Granite Ridge). Unlike the X870E, firmware omits `WDRT`, so `amdsbwd` must also support probing via the FCH LPC/PMIO registers or ACPI resources |
| Interrupts | Firmware leaves the APIC in **xAPIC** mode (`extd_apicid`, no `x2apic` advertised in CPUID). IOAPIC, MSI/MSI-X | Exercises the same xAPIC MMIO path as the X870E |
| Timers | Invariant TSC (`constant_tsc`, `nonstop_tsc`), HPET, ACPI PM timer, LAPIC | TSC is the timecounter; HPET/ACPI PM timer calibrate TSC and LAPIC |
| CPU frequency | `amd-pstate-epp` under Linux (ACPI CPPC) | Generic ACPI CPPC driver (`acpi_cppc`, P8.4) |
| Display | Boot VGA (UEFI GOP) is the **NVIDIA GeForce RTX 5070 Ti** (Blackwell GB203, `10de:2c05`). The Granite Ridge iGPU (**Radeon 610M**, `1002:13c0`) is also active | GOP framebuffer console on the RTX 5070 Ti for early bring-up; Radeon 610M and Blackwell GPU drivers belong to M-G |
| Storage | NVMe 0: WD Blue SN570 1 TB (`15b7:501a`, `nvme0n1`, **Fedora 44 system disk**). NVMe 1: Samsung 990 PRO 4 TB (`144d:a80c`, `nvme1n1`, **NTFS data**). SATA: AMD 600-series AHCI (`1022:43f6`) + 2× **ASMedia ASM1061/ASM1062** AHCI (`1b21:0612`), with Samsung 840 EVO 250 GB (`sda`, NTFS) | **All internal NVMe and SATA drives hold host OS or user data and are never written.** AbyssBSD boots from removable USB media (`umass` / `da*`) and attaches internal disks read-only |
| Network | **Realtek Killer E3000 2.5 GbE** (`10ec:3000` rev 06, RTL8125B family), Intel Wi-Fi 6E AX210 (`8086:2725`) | Covered by the `rge` driver (P8) once PCI ID `10ec:3000` is included alongside `10ec:8125` and `10ec:8126`. Wi-Fi is out of scope for Day 1 |
| USB & Thunderbolt | AMD 600-series chipset xHCI (`1022:43f7`), Granite Ridge CPU xHCI ×3 (`1022:15b6`, `15b7`, `15b8`), **Intel Maple Ridge Thunderbolt 4** bridge (`8086:1133`), NHI (`8086:1134`), and xHCI (`8086:1135`), plus 2× external ASMedia ASM1074 USB 3.0 hubs (`174c:2074`/`3074`) | Exercises multi-controller PCI xHCI, external hub trees, and provides a discrete Intel Thunderbolt 4 host router alongside the X870E's ASMedia ASM4242 USB4 router |
| Serial | No SPCR. ACPI lists FCH UART (`AMDI0020`) and `PNP0500`. Host carries an FTDI FT232 USB-UART adapter (`0403:6001`) used to drive serial consoles on target boards | Bring-up uses the GOP framebuffer console and persistent RAM log ring on the USB ESP |
| Other | TPM 2.0 (`MSFT0101`), AMD Family 19h PSP/CCP (`1022:1649`), HD Audio ×3 (`10de:22bc`, `1002:1640`, `1022:15e3`), FCH SMBus (`1022:790b`) with DDR5 SPD5118 sensors, I²C (`AMDI0010`), GPIO (`AMDI0030`) | Not Day 1 |

## 7. Board profile: AMD64 Intel Core i7-12700KF / MSI PRO Z690-A DDR4

The FreeBSD 15.1-RELEASE build, test, and `bhyve` benchmark server (`abyss-build` at
`192.168.0.14`), and the Intel hybrid-core bare-metal reference platform. Surveyed read-only on
2026-10-28.

| Item | Fact | What it means for AbyssBSD |
|---|---|---|
| Board | Micro-Star International **PRO Z690-A DDR4 (MS-7D25)** v1.0 | Standard Intel 600-series desktop ATX platform |
| CPU | 12th Gen Intel Core i7-12700KF (Alder Lake, Family `0x6` Model `0x97` Stepping 2): **12 cores / 20 threads** — **8 Golden Cove P-cores** (CPU 0–15, 2-way SMT) + **4 Gracemont E-cores** (CPU 16–19, no SMT), 25 MiB shared L3. AVX2, FSGSBASE, INVPCID, SMEP, SMAP, UMIP, PKU, WAITPKG, GFNI, VAES, VPCLMULQDQ, RDPID, MOVDIRI/MOVDIR64B, RDSEED, SHA, IBT, `IA32_ARCH_CAPS` (`RDCL_NO`, `IBRS_ALL`, `MDS_NO`, `TAA_NO`), VT-x (EPT, UG, VPID, Posted Interrupts). **No AVX-512** | Primary x86 testbed for **hybrid P/E core topology** (CPUID leaf `0x1A` native model ID + leaf `0x1F` V2 extended topology) and asymmetric capacity scheduling. `RDCL_NO` allows skipping Meltdown PTI on bare metal ([PERFORMANCE.md](PERFORMANCE.md)) |
| Memory | 128 GiB DDR4 (`137,434,759,168` bytes physical) | Large physical memory map (>64 GiB) |
| Firmware | AMI UEFI 1.00 (2021-09-14, SMBIOS 3.4), 64-bit UEFI boot (`VT(efifb)` 1024×768) | Boots unsigned UEFI loaders from removable USB media |
| ACPI | XSDT, FACP (rev 6), DSDT (~508 KB), **10 SSDTs** (`CpuRef`/`CpuSsdt`, `SaSsdt`, `IgfxSsdt`, `Ther_Rvp`, `PtidDevc`, `TbtTypeC`, `xh_adls3`, `SocGpe`, `SocCmn`, `ADebTabl`), FIDT, HPET, APIC (MADT rev 5), MCFG, UEFI, NHLT, LPIT, DBGP, DBG2, **DMAR** (Intel VT-d), VFCT, TPM2, BGRT, PHAT, WSMT, FPDT. **No SPCR** | Exercises Intel client AML (`\_SB_.PC00`, Alder Lake power management `INT33A1` PEPD, `LPIT` low-power idle table) and **DMAR** for Intel VT-d IOMMU support after v1.0 |
| Interrupts | Firmware enables **x2APIC** and **TSC-deadline (`TSCDLT`)**. IOAPIC (`ioapic0`, IRQs 0–119), MSI/MSI-X | Exercises the hardware x2APIC MSR + TSC-deadline LAPIC timer path on real silicon (unlike the two Ryzen boards, which boot in xAPIC mode without TSC-deadline) |
| Timers | Invariant TSC (`TSC-low`, ~1.80 GHz ×2), TSC-deadline LAPIC timer, **19.2 MHz HPET** (8 comparators), 3.58 MHz ACPI-fast timer, i8254 (`attimer0`), CMOS RTC (`atrtc`, `PNP0B00`) + UEFI `efirtc0` | Note the 19.2 MHz Intel crystal HPET frequency (vs 14.318 MHz on AMD) |
| CPU frequency | **Intel Speed Shift (`hwpstate_intel` / HWP)** + `acpi_perf` | Exercises native Intel HWP MSRs (`IA32_PM_ENABLE`, `IA32_HWP_CAPABILITIES`, `IA32_HWP_REQUEST`) after v1.0 |
| Watchdog | Intel 600-series TCO / WDT (`INTC1099` `CWDT` on `LPCB`, SMBus `8086:7aa3`) | Exercises `drivers/watchdog/ichwd` on physical Intel 600-series silicon |
| Display | Discrete **AMD Radeon RX 6700 XT** (RDNA2 Navi 22, `1002:73df`, behind PCIe switch `1002:1478`/`1479`). The `-KF` CPU has no integrated GPU | UEFI GOP framebuffer (`1024×768`) for early console; discrete RDNA2 target for `amdgpu` in M-G.6 |
| Storage | `nvme0` (`nda0`): WD Black SN850X 1 TB (`15b7:5030`, NVMe 1.4, Windows). `nvme1` (`nda1`): Samsung 990 PRO 1 TB (`144d:a80c`, NVMe 2.0, **FreeBSD 15.1-RELEASE `zroot` ZFS pool**). `ahci0`: Intel Z690 AHCI (`8086:7ae2`, 8 ports, AHCI 1.31) with Intel 240 GB SATA SSD (`ada0`, NTFS) and optical drive (`cd0`) | **Internal drives host the CI/build server and are never written.** Bare-metal AbyssBSD runs boot strictly from a dedicated USB flash drive (`umass` / `da*`) with internal disks attached read-only |
| Network | **Intel Ethernet Controller I225-V 2.5 GbE** (`8086:15f3` rev 03, `igc0`, 4 TX/RX queues, 5 MSI-X vectors) | Primary physical target for the `igc` 2.5 GbE driver in P8 |
| USB | Intel 600-series USB 3.2 Gen 2x2 (20 Gbps) xHCI (`8086:7ae0`, 32-byte context, 64-bit DMA), USB HID keyboard (`hkbd0`) and mouse (`hms0`) | Exercises Intel PCH xHCI and USB boot media |
| Other | Intel Z690 eSPI (`isab0`, `8086:7a84`), SMBus (`ichsmb0`, `8086:7aa3`), SPI flash (`8086:7aa4`), Intel HDA (`8086:7ad0`, Realtek ALC897 codec) + Navi 21/23 HDMI/DP HDA (`1002:ab28`), Gaussian & Neural Accelerator (`8086:464f`), Intel PMT (`8086:467d`), CSME HECI (`8086:7ae8`) | Not Day 1 |

**Access and workflow.**

- Runs FreeBSD 15.1-RELEASE at `192.168.0.14` (ssh alias `abyss-build`, user `jkane`, `doas`).
- Hosts the self-hosted CI pipeline, `bhyve` virtual Tier 1 gate, P2–P6 performance gate (pinned to
  P-cores), and FreeBSD differential/filesystem reference tooling ([BUILD-AND-TEST.md](BUILD-AND-TEST.md)).
- Bare-metal testing on this machine is occasional (manual USB boot outside CI windows) to validate
  Intel-specific kernel paths without disturbing the FreeBSD ZFS pool on `nda1`.
- It is also a metal target of the desktop ([ADR-0026](adr/0026-desktop-scoria.md),
  [DESKTOP.md](DESKTOP.md) §13). The monorepo desktop's plan named the card an RX 6750 XT; both
  cards are Navi 22 (`1002:73df`). Desktop runs boot from USB. Installs go to a spare NVMe, fitted once it is freed
  after the CIX board (the Orange Pi 6 Plus) is running; the internal drives above stay untouched.

## 8. Board profile: RV64 Banana Pi BPI-SM10 (SpacemiT K3)

The RV64 Tier 1 physical machine ([ADR-0017](adr/0017-rv64-reference-board-bpi-sm10.md)), on
order as of 2026-10-27. Facts come from the clean-room specification
(`~/Projects/OS/chinese-wall/specs/spacemit-k3/README.md`), not yet from the board. Nothing here
has been checked on hardware.

| Item | Fact | What it means for AbyssBSD |
|---|---|---|
| Board | SpacemiT **K3-CoM260** module on the "K3-COM260 KIT" carrier (schematic V2.0, March 2026). Module EEPROM `product_name` `k3_com260_ifx` | Record the carrier revision on arrival: V1.0 swapped the console's TX and RX |
| CPU | Harts 0–7: **X100**, RV64 with V (256-bit vectors), H, and AIA (`smaia`/`ssaia`), two four-core clusters. Harts 8–15: **A100** AI cores, 1024-bit vectors, no H | Use harts 0–7 only. Vector state is sized per hart class if the A100s are ever used |
| Memory | 8, 16, or 32 GB LPDDR5 depending on the module, at `0x1_0000_0000` | Take the size from the UEFI memory map, never from a constant |
| Firmware (shipped) | Boot ROM → SPL → OpenSBI (SBI v2.0, RPMI services) → U-Boot with a devicetree, in an 8 MiB SPI NOR. **No UEFI firmware.** A recovery (flashing) pin on the carrier's button header | Not usable as shipped ([ADR-0006](adr/0006-uefi-acpi-only-own-loader-and-acpi.md)). Dump the SPI NOR and save the U-Boot environment before changing anything |
| Firmware (needed) | SpacemiT's K3 edk2 port (`spacemit-com/edk2-platforms`, branch `k3`): UEFI with ACPI (DSDT, MADT, RHCT, MCFG, PPTT, SPCR) | How it reaches the board (SPI NOR, or a payload from SD) is a P12 decision. Its ACPI tables join the corpus as `tests/corpus/acpi/bpi-sm10/` |
| Interrupts | Supervisor APLIC (`0xE0804000`, 512 sources) delivering **only in MSI mode** through the S-level IMSIC (`0xE0400000`) | APLIC MSI mode plus IMSIC, from the AIA specification. FreeBSD's APLIC driver supports only direct mode |
| Timer, IPI, SMP, reset | SBI (timer, IPI, HSM, SRST), ACLINT behind firmware | The standard SBI path, as on QEMU `virt` |
| Firmware services | RPMI over SBI MPXY: some regulators, the RTC, the power key | On ACPI, firmware owns clocks, resets, pads, and power (ADR-0017). An RPMI provider backs `PowerDomain` and friends (DRIVER-MODEL.md §9.3) |
| Console | UART0 (`0xD4017000`), ns16550-compatible with a 32-bit register stride, 115200 8N1, 3.3 V on the carrier's 12-pin button header (pin 3 RX, pin 4 TX) | The existing 16550 driver, with SPCR's access width |
| Storage | 128 GB UFS on the module; SD slot (card detect on GPIO 4); M.2 M-key 2280 (PCIe Gen3 x4) and 2230 (x1) | NVMe in the 2280 slot is the boot disk: no UFS driver needed to start |
| Network | One GbE port: RTL8211F PHY (RGMII, MDIO address 1) on a Synopsys DW EQoS MAC at `0xCAC82000`. RTL8852BE Wi-Fi in the M.2 E-key slot | A DW EQoS driver with an MDIO child bus (DRIVER-MODEL.md §16, P7). Wi-Fi is out of scope |
| USB | VL817 USB 3 hub on USB3 port B (shares a lane with PCIe); USB-C dual-role port with an FUSB301 at I2C0 `0x25` | DWC3 in host mode as xHCI. Whether firmware describes the hub's reset and port-power GPIOs in ACPI is to check |
| PCIe | ECAM in MCFG | The generic ECAM host bridge, if firmware has trained the links |
| IOMMU | A standard RISC-V IOMMU at `0xC0F00000`, left disabled by the vendor devicetree | Later, from the public specification |
| Display, GPU, video | DisplayPort 1.2 (DP1), MIPI DSI header; PowerVR **BXM-4-64** (BVNC 36.56.104.183, firmware `powervr/rogue_36.56.104.183_v1.fw`); Linlon video codec (Sky1's family) | M-G and later ([GRAPHICS.md](GRAPHICS.md)). GOP framebuffer console if the edk2 port drives DP |
| Other | Watchdog (`0xD4014000`, K1/MMP IP), RTC (`0xD4010000`, MMP IP; also via RPMI), carrier EEPROM at I2C1 `0x50`, CAN-FD, a fan header, a power-sequencing MCU | Watchdog early, as on the other machines. The rest is later |

**FreeBSD on this board.** FreeBSD's riscv64 kernel is devicetree-only (`options FDT`) and has no
APLIC MSI mode, so it does not run here today. There is no FreeBSD ground truth to capture and no
FreeBSD performance baseline on the board (ADR-0017). Linux on the shipped firmware is the
reference for what the hardware does, used as observation only.


## 9. Board profile: AMD64 Mac Pro (Late 2013, `MacPro6,1`)

The first Tier 2 physical machine ([ADR-0023](adr/0023-hardware-scope-consumer-decade.md)), owned
and on hand as of 2026-11-10. The rows are from Apple's published specifications and public
knowledge of the model unless marked **measured**. Measured rows come from the FreeBSD-fork project's
runs of FreeBSD 16-CURRENT and macOS 12.7.6 on this unit (2026-11-26 and 27), summarized in
[MACPRO.md §2](MACPRO.md#2-what-is-already-measured). The bring-up plan is [MACPRO.md](MACPRO.md).
AbyssBSD runs from a dedicated USB stick booted through the Startup Manager (MACPRO.md MP4; its
serial number recorded at its first boot); the internal SSD holds macOS and is never written.

| Item | Expected | What it means for AbyssBSD |
|---|---|---|
| Model | Mac Pro (Late 2013), `MacPro6,1`, A1481. SMBIOS maker `Apple Inc.` | `platform/apple/mac/description` matches the maker, as FreeBSD's `acpi_apple_darwin_osi` does |
| CPU | **Measured:** Xeon E5-2697 v2 (Ivy Bridge-EP, 12 cores, 24 threads), TjMax 99 °C; 64 GB. (Other configurations: E5-1620 v2, 1650 v2, 1680 v2.) AVX, no AVX2. x2APIC-capable; **measured:** the firmware leaves x2APIC mode on | x86-64-v2 holds. Single socket, so no NUMA |
| Memory | Four DDR3 ECC RDIMM slots | Size from the memory map |
| Firmware | Apple EFI, 64-bit, system table revision **EFI 1.10** with GOP added. CSM present (Boot Camp). No Secure Boot, no T2. Boot ROM updated only by macOS installers; **measured** `481.0.0.0.0` (2023-10-07) with macOS 12.7.6 | The EFI 1.10 floor of §1. The Option key opens the Startup Manager, which lists a FAT ESP's `\EFI\BOOT\BOOTX64.EFI` as "EFI Boot" |
| Boot selection | Apple's own variables (`efi-boot-device`, set by `bless`); standard `BootOrder`/`Boot####`/`BootNext` largely ignored | Installer and `efibootmgr` behavior to check on the machine. The Startup Manager works for every test boot meanwhile |
| ACPI | **Measured:** XSDT (OEM `APPLE`/`Apple00`) with 14 tables, FACP revision 4. `\_SB.PCI0._INI` sets `OSYS` = 10000 for `_OSI("Darwin")`, and 296 places check `OSDW()`; with `hw.acpi.apple_darwin_osi=0` all three Thunderbolt 2 controllers (21 PCI functions) disappear | The first pre-ACPI-5.0 corpus (`tests/corpus/macpro61/`). `_OSI` answers `Darwin` per ADR-0023 §4 |
| Chipset | Intel C602J (Patsburg) PCH | `ichwd` has Patsburg's LPC IDs, but **measured:** FreeBSD finds the watchdog "disabled in BIOS or hardware" and does not attach. There is no hardware watchdog to reset a hung kernel |
| Timers | Invariant TSC, HPET, ACPI PM timer, LAPIC (TSC-deadline capable) | Existing paths |
| Display | **Measured:** two FirePro D700 (Tahiti XT `1002:6798`): `pci0:2:0:0` subsystem `106b:0128` (compute, none connected) and `pci0:6:0:0` `106b:0127` (display), each with its own VBIOS. GCN 1, "Southern Islands". Outputs on six Thunderbolt 2 ports and one HDMI 1.4 port | GOP framebuffer console. **Measured:** the boot display is on Thunderbolt (not HDMI), and GOP offers one mode, 2560×1440×32. Native graphics is Southern Islands under M-G (FreeBSD: drm-kmod's `amdgpu` with `si_support=1` and `si_dpm`, measured) |
| Storage | Apple PCIe SSD on a proprietary connector, **AHCI** (not NVMe) | `ahci` matches by class. **macOS 12.7.6 lives on it: never written.** AbyssBSD runs from a dedicated USB stick (MACPRO.md §1, MP4) |
| Network | **Measured:** two BCM57762 (`14e4:1682`, CHIP ID 0x57766000, PHY OUI 0x001be9 model 0x24). Broadcom BCM4360 802.11ac, Bluetooth 4.0 | `bge` (57765 family, host-tested; MACPRO.md MP3). Wi-Fi is out of scope |
| USB | **Measured:** the four rear USB 3 ports are on a Fresco Logic FL1100 xHCI (one did not respond); Patsburg's EHCI carries only the internal Bluetooth | `xhci`; no EHCI driver needed |
| Thunderbolt | Three Intel Thunderbolt 2 controllers, six ports | Powered and enumerated only under the Darwin `_OSI`. Hot plug is later work |
| Console | No serial port | As on the X870E: framebuffer, the loader's log on the ESP, the watchdog |
| SMC and cooling | **Measured:** SMC 2.20f18 at `APP0001`, MMIO at `0xfef00000` and ports `0x300-0x31f`. One fan for the CPU and both GPUs (790 to 2600 rpm). No ACPI `_TZ`. From a cold boot the SMC's curve reacts late; it throttles the CPU by PROCHOT under combined load, never the GPUs | **Day 1:** `asmc` with the fan floor policy before any sustained load (MACPRO.md §3) |
| Other | HDA audio | Not Day 1 |

**Capture before the first AbyssBSD boot** (read-only). The FreeBSD-fork project already runs
FreeBSD 16-CURRENT on the machine from its own stick, so the capture is asked of it: the list is
[MACPRO.md §5, MP0](MACPRO.md#mp0-ground-truth-no-abyssbsd-code). The results go to
`tests/corpus/macpro61/` and replace the remaining "Expected" rows above.
