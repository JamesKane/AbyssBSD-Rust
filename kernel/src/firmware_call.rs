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

/// Whether the 128 bytes at `offset` in page `page` overlap no memory the memory map lists as
/// RAM or as persistent memory.
#[cfg(target_arch = "aarch64")]
fn window_outside_ram(page: u64, offset: u64) -> bool {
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
    !crate::boot::memory_map().iter().any(|r| {
        let range = r.range();
        (r.kind.is_ram() || r.kind == bootproto::MemoryKind::Persistent)
            && range.start.get() < end
            && start < range.end.get()
    })
}
