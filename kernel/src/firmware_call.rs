// SPDX-License-Identifier: BSD-2-Clause
//! The firmware calls drivers are granted (DRIVER-MODEL.md §8.7). Drivers cannot issue an SMC or
//! HVC themselves; each grant here makes one call, with the argument shape it takes.
//!
//! - `sky1_pd`: SiP function `0xC2000001`, the Sky1's SCMI power-domain agent in Trusted
//!   Firmware (Sky1 SoC specification 01 §1.3.2), with the shared memory's page number and
//!   offset. The firmware reads and writes only that 128-byte window, which the UEFI memory map
//!   reserves and the bus grants the driver.

/// Gives the drivers their grants, before drivers start.
pub(crate) fn grant() {
    #[cfg(target_arch = "aarch64")]
    sky1_pd::set_conduit(&Sky1Scmi);
}

#[cfg(target_arch = "aarch64")]
struct Sky1Scmi;

#[cfg(target_arch = "aarch64")]
impl sky1_pd::Conduit for Sky1Scmi {
    fn scmi_smc(&self, page: u64, offset: u64) -> i64 {
        const SCMI_SMC: u64 = 0xC200_0001;
        /// SMCCC's "invalid parameter".
        const INVALID_PARAMETER: i64 = -3;
        // The firmware reads and writes the 128 bytes the two values name. They are passed on
        // only when that window holds no memory the kernel uses: the agent's shared memory is
        // reserved by the UEFI map, not RAM.
        if !window_outside_ram(page, offset) {
            return INVALID_PARAMETER;
        }
        // SAFETY: a fast SiP call to Trusted Firmware through the PSCI conduit. Its only memory
        // effect is on the 128 bytes `page` and `offset` name, which overlap no RAM of the
        // memory map (checked above), so no memory the kernel uses is touched; registers are
        // as SMCCC says.
        unsafe {
            crate::arch::smp::psci_call(crate::smp::psci_conduit(), SCMI_SMC, page, offset, 0)
        }
    }
}

/// Whether the 128 bytes at `offset` in page `page` overlap no memory that is the kernel's to
/// use: free memory, the kernel's image, the loader's data, the log ring, reclaimable ACPI
/// tables, persistent memory. Memory the map gives to the firmware (reserved, its runtime
/// services', ACPI's non-volatile storage) may hold the window, and on the Orange Pi 6 Plus
/// does (a first form of this check refused everything the direct map covers, and the board's
/// power domains with it): the firmware writes such memory whenever it likes, and the kernel
/// never allocates from it.
#[cfg(target_arch = "aarch64")]
fn window_outside_ram(page: u64, offset: u64) -> bool {
    use bootproto::MemoryKind as K;
    const WINDOW: u64 = 128;
    if offset >= 4096 {
        return false;
    }
    let Some(start) = page.checked_mul(4096).and_then(|p| p.checked_add(offset)) else {
        return false;
    };
    let Some(end) = start.checked_add(WINDOW) else {
        return false;
    };
    let ours = crate::boot::memory_map().iter().find(|r| {
        let range = r.range();
        matches!(
            r.kind,
            K::Free | K::Kernel | K::BootData | K::LogRing | K::AcpiReclaimable | K::Persistent
        ) && range.start.get() < end
            && start < range.end.get()
    });
    if let Some(r) = ours {
        // Said once a call: a driver that gets "invalid parameter" has this to go by.
        kprintln!(
            "firmware call refused: the window at {start:#x} is in memory of the kernel's ({:?})",
            r.kind
        );
    }
    ours.is_none()
}

#[cfg(all(feature = "ktest", target_arch = "aarch64"))]
mod ktests {
    use bootproto::MemoryKind as K;
    use ktest::ktest;

    ktest! {
        /// The window may lie in memory the map gives the firmware (where the Orange Pi 6
        /// Plus has it), and not in memory that is the kernel's.
        fn the_scmi_window_may_be_the_firmwares_memory_but_not_ours() {
            let map = crate::boot::memory_map();
            let first = |k: K| map.iter().find(|r| r.kind == k).map(|r| r.range().start.get());
            for ours in [K::Free, K::Kernel, K::BootData] {
                let at = first(ours).expect("the map has one");
                assert!(!super::window_outside_ram(at >> 12, 0), "{ours:?} at {at:#x}");
            }
            let mut seen = 0;
            for theirs in [K::RuntimeData, K::RuntimeCode, K::AcpiNvs, K::Reserved, K::Mmio] {
                if let Some(at) = first(theirs) {
                    assert!(super::window_outside_ram(at >> 12, 0), "{theirs:?} at {at:#x}");
                    seen += 1;
                }
            }
            assert!(seen > 0, "no firmware memory in the map");
            // Not a window: an offset outside the page, an address that wraps.
            assert!(!super::window_outside_ram(0, 4096));
            assert!(!super::window_outside_ram(u64::MAX, 0));
        }
    }
}
