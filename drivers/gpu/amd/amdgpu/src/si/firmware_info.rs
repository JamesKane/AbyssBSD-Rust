// SPDX-License-Identifier: MIT
// Copyright 2006-2007 Advanced Micro Devices, Inc.
// Copyright 2007-8 Advanced Micro Devices, Inc.
// Copyright 2008 Red Hat Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The video BIOS's `FirmwareInfo` table (data table 4), content revision
//! 2.2: the clocks and voltages the GPU boots with.

use super::voltage::Millivolts;
use crate::vbios::Image;

const FIRMWARE_INFO: usize = 4;

/// The boot clocks and voltages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootDefaults {
    /// Engine clock, 10 kHz.
    pub engine: u32,
    /// Memory clock, 10 kHz.
    pub memory: u32,
    pub vddc: Millivolts,
    pub vddci: Millivolts,
    pub mvdd: Millivolts,
}

/// Why the table was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Absent, or not format 2, content 2.
    Revision,
    /// Shorter than the fields this reads.
    Short,
}

impl BootDefaults {
    /// Reads the image's table.
    ///
    /// # Errors
    ///
    /// [`Error`] if it is absent, of another revision, or short.
    pub fn read(image: &Image) -> Result<Self, Error> {
        let at = image.data_table(FIRMWARE_INFO).ok_or(Error::Revision)?;
        let t = image.bytes.get(at..).ok_or(Error::Short)?;
        let u16_at = |o: usize| -> Result<u16, Error> {
            let b = t.get(o..o + 2).ok_or(Error::Short)?;
            Ok(u16::from_le_bytes([b[0], b[1]]))
        };
        let u32_at = |o: usize| -> Result<u32, Error> {
            Ok(u32::from(u16_at(o)?) | (u32::from(u16_at(o + 2)?) << 16))
        };
        if t.get(2..4) != Some(&[2, 2]) {
            return Err(Error::Revision);
        }
        // The size must cover the last field read.
        if usize::from(u16_at(0)?) < 94 {
            return Err(Error::Short);
        }
        Ok(Self {
            engine: u32_at(8)?,
            memory: u32_at(12)?,
            vddc: Millivolts(u16_at(46)?),
            vddci: Millivolts(u16_at(78)?),
            mvdd: Millivolts(u16_at(92)?),
        })
    }
}
