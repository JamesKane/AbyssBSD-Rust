// SPDX-License-Identifier: BSD-2-Clause
//! Southern Islands under `drmn` (docs/GRAPHICS.md section 18): for now, the
//! GPU is identified and what its power management will start from is logged,
//! with a survey of its registers to compare with the reference's reads.
//! Attach only reads: no register is written, bus mastering stays off and no
//! interrupt is asked for, so the firmware's display (which `gop-kms` shows)
//! is left as it is. Starting power management is asked for later, by the
//! sysctls of `si_power`. The hardware knowledge is in `amdgpu::si`.

pub(crate) mod power;

use alloc::vec::Vec;

use amdgpu::regs::Window;
use amdgpu::si::powerplay::PowerPlay;
use amdgpu::si::{Chip, Presence, golden, survey};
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
pub(crate) fn vbios_image(gpu: &Aperture) -> Option<Vec<u8>> {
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

/// The reads attach logs, which a run logs again when it is done: the
/// survey, the golden settings not yet made and the link. Reads only.
pub(crate) fn log_registers(gpu: &Aperture, log: &dyn Fn(core::fmt::Arguments<'_>)) {
    let bus = gpu.pci().function.addr.bus;
    let registers = Registers(gpu);
    log_survey(bus, &registers, log);
    log_golden(bus, &registers, log);
    log_link(gpu, log);
}

/// Logs the power level the controller runs and the GPU's temperature. Reads
/// only.
pub(crate) fn log_sensors(gpu: &Aperture, log: &dyn Fn(core::fmt::Arguments<'_>)) {
    let registers = Registers(gpu);
    let read = |r: u32| registers.read32(r as usize * 4);
    let level = read(survey::CURRENT_LEVEL);
    let temperature = read(survey::TEMPERATURE);
    log(format_args!(
        "power level {} ({level:#010x}), {} C ({temperature:#010x})",
        survey::current_level(level),
        survey::temperature_c(temperature),
    ));
}

/// Logs the registers power management starts from, and what it would make
/// of them.
fn log_survey(bus: u8, registers: &Registers<'_>, log: &dyn Fn(core::fmt::Arguments<'_>)) {
    let values = survey::read(registers);
    for line in survey::lines(bus, &values) {
        log(format_args!("{line}"));
    }
    let value = |register: u32| {
        values
            .iter()
            .find(|v| v.0 == register)
            .map_or(u32::MAX, |v| v.1)
    };
    log(format_args!(
        "revision {}, memory module {}, {}",
        survey::revision(value(survey::REVISION_STRAP)),
        survey::memory_module(value(survey::BIOS_SCRATCH_4)),
        if amdgpu::si::is_gddr5(value(0xa80)) {
            "GDDR5"
        } else {
            "memory that is not GDDR5"
        },
    ));
    let engines = survey::Engines::from_registers(
        value(survey::MEMORY_ENGINE),
        value(survey::MEMORY_TRAINING),
        value(survey::RUN_LIST_CONTROL),
        value(survey::INTERRUPT_RING_CONTROL),
    );
    match engines {
        Some(engines) => log(format_args!("{engines:?}")),
        None => log(format_args!("the engines' state was not read")),
    }
}

/// Logs which of the golden settings the firmware has not made, of those
/// that can be previewed. Reads only.
fn log_golden(bus: u8, registers: &Registers<'_>, log: &dyn Fn(core::fmt::Arguments<'_>)) {
    let (differences, checked) = golden::preview(registers, golden::tahiti());
    log(format_args!(
        "golden settings: {} of {checked} previewed not yet made",
        differences.len()
    ));
    for d in differences {
        log(format_args!("{}", golden::line(bus, &d)));
    }
}

/// The PCI Express capability's ID, and its link status register's offset
/// in it.
const EXPRESS_CAPABILITY: u8 = 0x10;
const LINK_STATUS: u16 = 0x12;

/// The PCI Express capability's link status register.
pub(crate) fn link_status(gpu: &Aperture) -> Option<u16> {
    let pci = gpu.pci();
    pci.function
        .caps
        .iter()
        .find(|c| c.id == EXPRESS_CAPABILITY)
        .map(|c| pci.read16(u16::from(c.offset) + LINK_STATUS))
}

/// Logs the link's speed as the power tables number it.
fn log_link(gpu: &Aperture, log: &dyn Fn(core::fmt::Arguments<'_>)) {
    match link_status(gpu).and_then(amdgpu::si::pcie_speed_from_status) {
        Some(speed) => log(format_args!("PCI Express link speed {speed} (2 is 8 GT/s)")),
        None => log(format_args!("PCI Express link speed not read")),
    }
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
    let presence = amdgpu::si::presence(&registers);
    let powered = matches!(presence, Presence::Posted { .. });
    let posted = match presence {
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
    if powered {
        log_registers(gpu, log);
    }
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
