// SPDX-License-Identifier: MIT
// Copyright 2000 VA Linux Systems, Inc., Sunnyvale, California.
// Copyright 2008 Advanced Micro Devices, Inc.
// Copyright 2008 Red Hat Inc.
// Copyright 2009 Jerome Glisse.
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

pub mod powerplay;
pub mod voltage;

#[cfg(test)]
mod rom_tests;

/// The PCI BAR of the register window (BAR 5 from Sea Islands on).
pub const REGISTER_BAR: u8 = 2;
/// The PCI BAR of the video memory window.
pub const VRAM_BAR: u8 = 0;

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

    #[test]
    fn the_d700_is_tahiti_and_the_rdna2_parts_are_not_southern_islands() {
        assert_eq!(Chip::from_device_id(0x6798), Some(Chip::Tahiti));
        assert_eq!(Chip::from_device_id(0x164e), None);
        assert_eq!(Chip::from_device_id(0x73df), None);
    }
}
