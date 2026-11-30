// SPDX-License-Identifier: MIT
// Copyright 2006-2007 Advanced Micro Devices, Inc.
// Copyright 2007-8 Advanced Micro Devices, Inc.
// Copyright 2008 Red Hat Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The video BIOS's `VoltageObjectInfo` table (data table 32), format 3.1:
//! how each of the GPU's voltages is set. Southern Islands sets a voltage
//! either through general-purpose pins, with a table from pin settings to
//! millivolts, or over the regulator's serial interface (`SVID2`). Separate
//! objects list the voltage of each leakage bin.

use alloc::vec::Vec;

use super::voltage::Millivolts;
use crate::vbios::Image;

const VOLTAGE_OBJECT_INFO: usize = 32;
/// The most rows a pin table has (the reference's limit).
const MAX_ENTRIES: usize = 32;
/// The table's header, before the first object.
const FIRST_OBJECT: usize = 4;

/// Which voltage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rail {
    /// The core.
    Vddc,
    /// The memory chips.
    Mvddc,
    /// The memory interface.
    Vddci,
}

impl Rail {
    fn code(self) -> u8 {
        match self {
            Self::Vddc => 1,
            Self::Mvddc => 2,
            Self::Vddci => 4,
        }
    }
}

const MODE_GPIO_LUT: u8 = 0;
const MODE_PHASE_LUT: u8 = 4;
const MODE_SVID2: u8 = 7;

/// A row of a pin table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinSetting {
    /// The voltage, or for a phase table the phase setting.
    pub level: Millivolts,
    /// The pin values that select it.
    pub pins: u32,
}

/// A voltage, or the regulator's phases, set through pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinTable {
    /// Which pins take part.
    pub mask: u32,
    /// Microseconds a change of phases takes.
    pub phase_delay: u8,
    pub settings: Vec<PinSetting>,
}

/// One leakage bin: the voltage of dies whose leakage value is no more than
/// `leakage_limit` (and more than the row before it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeakageBin {
    pub level: Millivolts,
    pub leakage_limit: u16,
}

/// Why the table was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Absent, or not format 3.1.
    Revision,
    /// An object or a row past its bounds, an object of size zero, or too
    /// many rows.
    Malformed,
}

/// The table.
#[derive(Clone, Copy, Debug)]
pub struct VoltageObjects<'a>(&'a [u8]);

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    let w = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([w[0], w[1]]))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from(u16_at(b, at)?) | (u32::from(u16_at(b, at.checked_add(2)?)?) << 16))
}

impl<'a> VoltageObjects<'a> {
    /// The image's table.
    ///
    /// # Errors
    ///
    /// [`Error`] if it is absent, of another revision, or past the image.
    pub fn new(image: &'a Image) -> Result<Self, Error> {
        let at = image
            .data_table(VOLTAGE_OBJECT_INFO)
            .ok_or(Error::Revision)?;
        let rest = image.bytes.get(at..).ok_or(Error::Malformed)?;
        if rest.get(2..4) != Some(&[3, 1]) {
            return Err(Error::Revision);
        }
        let size = usize::from(u16_at(rest, 0).ok_or(Error::Malformed)?);
        rest.get(..size).map(Self).ok_or(Error::Malformed)
    }

    /// The object for `rail` in `mode`, with its own header.
    fn object(&self, rail: Rail, mode: u8) -> Result<Option<&'a [u8]>, Error> {
        let mut at = FIRST_OBJECT;
        while at < self.0.len() {
            let size = usize::from(u16_at(self.0, at + 2).ok_or(Error::Malformed)?);
            // A size that does not pass the header would not end the walk
            // (the reference's loop would spin).
            if size < 4 {
                return Err(Error::Malformed);
            }
            let object = self.0.get(at..at + size).ok_or(Error::Malformed)?;
            if object[0] == rail.code() && object[1] == mode {
                return Ok(Some(object));
            }
            at += size;
        }
        Ok(None)
    }

    fn pins(&self, rail: Rail, mode: u8) -> Result<Option<PinTable>, Error> {
        let Some(o) = self.object(rail, mode)? else {
            return Ok(None);
        };
        // Control ID, row count, phase delay, reserved, pin mask, then rows
        // of pin values and a level.
        let count = usize::from(*o.get(5).ok_or(Error::Malformed)?);
        if count > MAX_ENTRIES {
            return Err(Error::Malformed);
        }
        let settings = (0..count)
            .map(|i| {
                let row = 12 + 6 * i;
                Some(PinSetting {
                    pins: u32_at(o, row)?,
                    level: Millivolts(u16_at(o, row + 4)?),
                })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(Error::Malformed)?;
        Ok(Some(PinTable {
            mask: u32_at(o, 8).ok_or(Error::Malformed)?,
            phase_delay: *o.get(6).ok_or(Error::Malformed)?,
            settings,
        }))
    }

    /// How `rail` is set through pins, if it is.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`].
    pub fn gpio(&self, rail: Rail) -> Result<Option<PinTable>, Error> {
        self.pins(rail, MODE_GPIO_LUT)
    }

    /// How `rail`'s regulator phases are set through pins, if they are.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`].
    pub fn phases(&self, rail: Rail) -> Result<Option<PinTable>, Error> {
        self.pins(rail, MODE_PHASE_LUT)
    }

    /// Whether `rail` is set over the regulator's serial interface.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`].
    pub fn is_svid2(&self, rail: Rail) -> Result<bool, Error> {
        Ok(self.object(rail, MODE_SVID2)?.is_some())
    }

    /// The leakage bins of `rail`'s object in `mode` (`0x10` to `0x12`),
    /// lowest leakage first; empty without the object.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`].
    pub fn leakage_bins(&self, rail: Rail, mode: u8) -> Result<Vec<LeakageBin>, Error> {
        let Some(o) = self.object(rail, mode)? else {
            return Ok(Vec::new());
        };
        // Control ID, row count, two reserved, the highest voltage, then
        // rows of a voltage, an ID and a leakage limit.
        let count = usize::from(*o.get(5).ok_or(Error::Malformed)?);
        (0..count)
            .map(|i| {
                let row = 12 + 6 * i;
                Some(LeakageBin {
                    level: Millivolts(u16_at(o, row)?),
                    leakage_limit: u16_at(o, row + 4)?,
                })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(Error::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An image whose voltage object table holds the given objects.
    fn image(objects: &[u8]) -> Image {
        let mut b = alloc::vec![0u8; 0x200];
        b[0] = 0x55;
        b[1] = 0xaa;
        b[0x48] = 0x60;
        b[0x64..0x68].copy_from_slice(b"ATOM");
        b[0x7e..0x82].copy_from_slice(&[0, 1, 0x40, 1]);
        b[0x100] = 4;
        b[0x140] = 4 + 2 * 33;
        b[0x144 + 2 * VOLTAGE_OBJECT_INFO + 1] = 2;
        let size = u16::try_from(4 + objects.len()).unwrap().to_le_bytes();
        b.extend_from_slice(&[size[0], size[1], 3, 1]);
        b.extend_from_slice(objects);
        Image::parse(b).unwrap()
    }

    #[test]
    fn a_pin_table_is_found_by_rail_and_mode() {
        let objects = [
            // The memory interface, two rows.
            4, 0, 24, 0, 0, 2, 5, 0, 0x30, 0, 0, 0, 0x10, 0, 0, 0, 0x84, 3, 0x20, 0, 0, 0, 0xe8, 3,
        ];
        let i = image(&objects);
        let o = VoltageObjects::new(&i).unwrap();
        let t = o.gpio(Rail::Vddci).unwrap().unwrap();
        assert_eq!((t.mask, t.phase_delay), (0x30, 5));
        assert_eq!(
            t.settings,
            [
                PinSetting {
                    level: Millivolts(900),
                    pins: 0x10
                },
                PinSetting {
                    level: Millivolts(1000),
                    pins: 0x20
                }
            ]
        );
        assert_eq!(o.gpio(Rail::Vddc), Ok(None));
        assert_eq!(o.phases(Rail::Vddci), Ok(None));
        assert_eq!(o.leakage_bins(Rail::Vddc, 0x10), Ok(Vec::new()));
    }

    #[test]
    fn a_bad_object_ends_the_walk_with_an_error() {
        // Size zero: the walk must not spin.
        let i = image(&[1, 0, 0, 0, 0, 0]);
        let o = VoltageObjects::new(&i).unwrap();
        assert_eq!(o.gpio(Rail::Vddci), Err(Error::Malformed));
        // An object past the table, and rows past the object.
        for objects in [
            &[4u8, 0, 40, 0, 0, 0][..],
            &[4, 0, 12, 0, 0, 3, 0, 0, 0, 0, 0, 0],
        ] {
            let i = image(objects);
            let o = VoltageObjects::new(&i).unwrap();
            assert_eq!(o.gpio(Rail::Vddci), Err(Error::Malformed));
        }
    }
}
