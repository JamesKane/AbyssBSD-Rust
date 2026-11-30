// SPDX-License-Identifier: MIT
// Copyright 2000 VA Linux Systems, Inc., Sunnyvale, California.
// Copyright 2008 Advanced Micro Devices, Inc.
// Copyright 2008 Red Hat Inc.
// Copyright 2009 Jerome Glisse.
// Copyright 2015 Advanced Micro Devices, Inc.
// Copyright (C) 2016 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! Southern Islands (the first Graphics Core Next generation), without
//! hardware: the Mac Pro 2013's two `FirePro` D700s (docs/GRAPHICS.md section 18).
//!
//! The reference is AMD's MIT-licensed driver as the `../AbyssBSD` fork runs
//! it (`kmod/drm` at `e90c912900`: stock `drm-kmod` and the fork's four
//! changes for this machine), read directly.
//!
//! Southern Islands shares little with the RDNA2 modules beside this one: it
//! has no IP discovery table, no security processor and no display
//! microcontroller, and its video BIOS uses the older ATOM table layouts. The
//! AtomBIOS interpreter ([`crate::atom`]) and the image reader
//! ([`crate::vbios`]) are common to both.

pub mod activity;
pub mod arbitration;
pub mod bring_up;
pub mod clocks;
pub mod display;
pub mod dpm;
pub mod estimation;
pub mod firmware;
pub mod firmware_info;
pub mod fixed;
pub mod golden;
mod golden_tables;
pub mod leakage_access;
pub mod memory_engine;
pub mod memory_registers;
pub mod policy;
pub mod powerplay;
pub mod smc;
pub mod state;
pub mod survey;
pub mod tables;
pub mod thermal;
pub mod voltage;
pub mod voltage_objects;

use crate::regs::Window;

#[cfg(test)]
mod bring_up_tests;
#[cfg(test)]
mod capture_tests;
#[cfg(test)]
mod disable_tests;
#[cfg(test)]
mod dpm_tests;
#[cfg(test)]
mod early_tests;
#[cfg(test)]
mod replay_tests;
#[cfg(test)]
mod rom_tests;
#[cfg(test)]
mod smc_tests;

/// The PCI BAR of the register window (BAR 5 from Sea Islands on).
pub const REGISTER_BAR: u8 = 2;
/// The PCI BAR of the video memory window.
pub const VRAM_BAR: u8 = 0;

/// `CONFIG_MEMSIZE` (dword `0x150a`): the video memory's size in MiB, set
/// when the video BIOS has initialised the GPU.
pub const CONFIG_MEMSIZE: usize = 0x150a * 4;

/// The register that holds the die's leakage value (dword `0x5d`, bits 4 to
/// 13), which the video BIOS's `SetVoltage` table reads.
pub const LEAKAGE: usize = 0x5d * 4;

/// The least the register window can be (the D700's is 256 KiB).
pub const REGISTER_WINDOW_MIN: u64 = 0x4_0000;

/// What a first read of the GPU finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// Reads answer all ones: nothing is there to talk to.
    Silent,
    /// The firmware did not initialise it (the video BIOS's `ASIC_Init`
    /// would have to run).
    NotPosted,
    /// Initialised, with this much video memory.
    Posted { vram_mib: u32 },
}

/// Reads whether the GPU answers and whether firmware initialised it, as the
/// reference does for chips before Sea Islands. One read, no writes.
pub fn presence(registers: &dyn Window) -> Presence {
    match registers.read32(CONFIG_MEMSIZE) {
        u32::MAX => Presence::Silent,
        0 => Presence::NotPosted,
        vram_mib => Presence::Posted { vram_mib },
    }
}

/// `MC_SEQ_MISC0` (dword `0xa80`): the memory's type in bits 28 to 31.
pub const MEMORY_TYPE: usize = 0xa80 * 4;

/// The PCI Express port register (an index in the port's own space) with the
/// link's current data rate.
pub const PCIE_SPEED_CONTROL: u32 = 0xa4;

/// Whether the memory is `GDDR5`, from [`MEMORY_TYPE`]'s contents. Nothing
/// here handles other memory.
#[must_use]
pub fn is_gddr5(memory_type: u32) -> bool {
    memory_type >> 28 == 5
}

/// The link's speed as the power tables number it (0, 1 or 2 for 2.5, 5 or
/// 8 GT/s), from [`PCIE_SPEED_CONTROL`]'s contents.
#[must_use]
pub fn pcie_speed(control: u32) -> u8 {
    ((control >> 13) & 3).to_le_bytes()[0]
}

/// The same numbering from a PCI Express capability's link status register,
/// whose bits 0 to 3 count from 1: what [`PCIE_SPEED_CONTROL`] says, found
/// without writing the port's index register.
#[must_use]
pub fn pcie_speed_from_status(link_status: u16) -> Option<u8> {
    match link_status & 0xf {
        speed @ 1..=3 => Some((speed - 1).to_le_bytes()[0]),
        _ => None,
    }
}

/// The die's leakage value as the `SetVoltage` table takes it from the
/// register's contents.
#[must_use]
pub fn leakage_value(register: u32) -> u16 {
    #[allow(clippy::cast_possible_truncation, reason = "ten bits")]
    let value = ((register >> 4) & 0x3ff) as u16;
    value
}

/// The chips this code knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chip {
    /// Tahiti: the XT part is the `FirePro` D700.
    Tahiti,
}

impl Chip {
    /// The chip with PCI device ID `device` (vendor 0x1002), if it is one this
    /// code knows. Only the D700's is listed: another board is added when one
    /// is here to check it on.
    #[must_use]
    pub fn from_device_id(device: u16) -> Option<Self> {
        match device {
            0x6798 => Some(Self::Tahiti),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A register window where only `CONFIG_MEMSIZE` reads something, and a
    /// write fails the test.
    struct Memsize(u32);

    impl Window for Memsize {
        fn read32(&self, offset: usize) -> u32 {
            assert_eq!(offset, CONFIG_MEMSIZE);
            self.0
        }

        fn write32(&self, offset: usize, _: u32) {
            panic!("identification wrote register {offset:#x}");
        }
    }

    #[test]
    fn presence_is_one_read_of_the_memory_size() {
        assert_eq!(presence(&Memsize(u32::MAX)), Presence::Silent);
        assert_eq!(presence(&Memsize(0)), Presence::NotPosted);
        assert_eq!(
            presence(&Memsize(6144)),
            Presence::Posted { vram_mib: 6144 }
        );
    }

    #[test]
    fn the_memorys_type_and_the_links_speed_are_the_machines() {
        assert!(is_gddr5(0x5000_66aa));
        assert!(!is_gddr5(0x3000_0000));
        assert_eq!(pcie_speed(0x077c_4d23), 2);
        assert_eq!(pcie_speed(0), 0);
        assert_eq!(pcie_speed_from_status(0x1083), Some(2));
        assert_eq!(pcie_speed_from_status(0x1081), Some(0));
        assert_eq!(pcie_speed_from_status(0), None);
        assert_eq!(pcie_speed_from_status(4), None);
    }

    #[test]
    fn the_leakage_value_is_ten_bits_of_its_register() {
        assert_eq!(leakage_value(0x2900), 656);
        assert_eq!(leakage_value(0xffff_c00f), 0);
    }

    #[test]
    fn the_d700_is_tahiti_and_the_rdna2_parts_are_not_southern_islands() {
        assert_eq!(Chip::from_device_id(0x6798), Some(Chip::Tahiti));
        assert_eq!(Chip::from_device_id(0x164e), None);
        assert_eq!(Chip::from_device_id(0x73df), None);
    }
}
