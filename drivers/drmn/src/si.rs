// SPDX-License-Identifier: BSD-2-Clause
//! Southern Islands under `drmn` (docs/GRAPHICS.md section 18): for now, the
//! GPU is identified and what its power management will start from is logged.
//! Only reads: no register is written, bus mastering stays off and no
//! interrupt is asked for, so the firmware's display (which `gop-kms` shows)
//! is left as it is. The hardware knowledge is in `amdgpu::si`.

use alloc::vec::Vec;

use amdgpu::regs::Window;
use amdgpu::si::powerplay::PowerPlay;
use amdgpu::si::{Chip, Presence};
use amdgpu::vbios::{self, Image};
use bus::AttachError;
use vgapci::Aperture;

/// The register window. A read outside it answers all ones, as a read of
/// nothing does; nothing here writes.
struct Registers<'a>(&'a Aperture);

impl Window for Registers<'_> {
    fn read32(&self, offset: usize) -> u32 {
        self.0.read32(offset).unwrap_or(u32::MAX)
    }

    fn write32(&self, _: usize, _: u32) {}
}

/// The video BIOS the firmware's `VFCT` table holds for this function.
fn vbios_image(gpu: &Aperture) -> Option<Vec<u8>> {
    let vfct = bus::manager().acpi_table(*b"VFCT")?;
    let a = gpu.pci().function.addr;
    let ident = gpu.pci().function.header.ident;
    vbios::vfct_image(
        &vfct,
        vbios::Function {
            vendor: ident.vendor,
            device: ident.device,
            bus: u32::from(a.bus),
            dev: u32::from(a.slot),
            func: u32::from(a.function),
        },
    )
    .ok()
}

/// Identifies the GPU.
///
/// # Errors
///
/// [`AttachError::Decline`] for a GPU that does not answer.
pub(crate) fn identify(
    gpu: &Aperture,
    chip: Chip,
    log: &dyn Fn(core::fmt::Arguments<'_>),
) -> Result<(), AttachError> {
    let registers = Registers(gpu);
    let ident = gpu.pci().function.header.ident;
    let posted = match amdgpu::si::presence(&registers) {
        Presence::Silent => {
            log(format_args!("AMD GPU does not answer"));
            return Err(AttachError::Decline);
        }
        Presence::NotPosted => "not initialised by firmware".into(),
        Presence::Posted { vram_mib } => alloc::format!("{vram_mib} MiB of video memory"),
    };
    // The leakage value picks the voltages of the BIOS's virtual voltage IDs.
    let leakage = amdgpu::si::leakage_value(registers.read32(amdgpu::si::LEAKAGE));
    log(format_args!(
        "AMD {chip:?} 1002:{:04x} (revision {:02x}), {posted}, leakage value {leakage}; no \
         driver beyond this yet",
        ident.device, ident.revision,
    ));
    // The BIOS is only decoded: running its tables waits for the driver.
    match vbios_image(gpu).map(Image::parse) {
        Some(Ok(image)) => match PowerPlay::parse(&image) {
            Ok(table) => log(format_args!(
                "video BIOS from VFCT: {} power states{}",
                table.states.len(),
                match table.limits {
                    Some(l) => alloc::format!(", {} W limit", l.tdp),
                    None => alloc::string::String::new(),
                },
            )),
            Err(e) => log(format_args!("video BIOS: power states not read: {e:?}")),
        },
        Some(Err(e)) => log(format_args!("video BIOS refused: {e:?}")),
        None => log(format_args!("no video BIOS in VFCT for this function")),
    }
    Ok(())
}
