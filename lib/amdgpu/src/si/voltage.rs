// SPDX-License-Identifier: MIT
// Copyright 2006-2007 Advanced Micro Devices, Inc.
// Copyright 2007-8 Advanced Micro Devices, Inc.
// Copyright 2008 Red Hat Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! Core voltages and their leakage bins.
//!
//! A Tahiti video BIOS names some core voltages not in millivolts but by a
//! "virtual" ID, `0xff01` and up. What each ID stands for depends on how much
//! the particular die leaks, which the chip's fuses record. The BIOS's own
//! `SetVoltage` command table (revision 1.3) reads the fuses and answers in
//! millivolts. Two D700s with nearly the same BIOS can therefore run the same
//! level at different voltages: on the measured Mac Pro, `0xff01` and `0xff02`
//! are 893 and 1062 mV on one GPU and 881 and 1043 mV on the other.

use crate::atom::{self, Interpreter};
use crate::vbios::Image;

/// A voltage in millivolts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Millivolts(pub u16);

/// The first virtual voltage ID.
const FIRST_VIRTUAL: u16 = 0xff01;
/// How many virtual voltage IDs a Southern Islands chip has.
const VIRTUAL_IDS: usize = 4;

/// A virtual voltage ID: one of `0xff01..=0xff04`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualId(u16);

impl VirtualId {
    fn index(self) -> usize {
        usize::from(self.0 - FIRST_VIRTUAL)
    }

    /// The ID as the tables write it.
    #[must_use]
    pub fn raw(self) -> u16 {
        self.0
    }
}

/// A voltage as a table writes it, before the leakage bins are applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Voltage {
    Fixed(Millivolts),
    Virtual(VirtualId),
}

impl Voltage {
    /// Reads a table's 16-bit voltage. A value in `0xff00..=0xffff` that is
    /// not a virtual ID this generation has is refused: taken for millivolts
    /// it would be some 65 volts.
    #[must_use]
    pub fn from_raw(raw: u16) -> Option<Self> {
        match raw {
            0..0xff00 => Some(Self::Fixed(Millivolts(raw))),
            _ => {
                let index = usize::from(raw.checked_sub(FIRST_VIRTUAL)?);
                (index < VIRTUAL_IDS).then_some(Self::Virtual(VirtualId(raw)))
            }
        }
    }
}

/// The command table that sets and reports voltages.
const SET_VOLTAGE: usize = 67;
/// Its parameter: the core voltage.
const VOLTAGE_TYPE_VDDC: u32 = 1;
/// Its parameter: what level a virtual ID stands for.
const GET_VOLTAGE_LEVEL: u32 = 6;

/// Why the leakage voltages could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The `SetVoltage` table is absent or not content revision 3.
    Revision,
    /// The table did not run.
    Atom(atom::Error),
}

/// What each virtual voltage ID stands for on one GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeakageVoltages([Option<Millivolts>; VIRTUAL_IDS]);

impl LeakageVoltages {
    /// Asks the video BIOS what each virtual ID stands for on this GPU. An ID
    /// the BIOS answers with zero or with the ID itself has no voltage.
    ///
    /// # Errors
    ///
    /// [`Error`] if the table is not the revision this reads, or fails.
    pub fn read<I: atom::Io>(image: &Image, io: &I) -> Result<Self, Error> {
        let table = image.command_table(SET_VOLTAGE).ok_or(Error::Revision)?;
        // The table header: size (2 bytes), format and content revisions.
        if image.bytes.get(table + 3) != Some(&3) {
            return Err(Error::Revision);
        }
        let mut found = [None; VIRTUAL_IDS];
        let mut interpreter = Interpreter::new(image, io);
        for (id, slot) in (FIRST_VIRTUAL..).zip(found.iter_mut()) {
            // SET_VOLTAGE_PARAMETERS_V1_3: type, mode, then the level.
            let mut ps = [0u32; 16];
            ps[0] = VOLTAGE_TYPE_VDDC | (GET_VOLTAGE_LEVEL << 8) | (u32::from(id) << 16);
            interpreter.run(SET_VOLTAGE, &mut ps).map_err(Error::Atom)?;
            #[allow(clippy::cast_possible_truncation, reason = "the upper half")]
            let level = (ps[0] >> 16) as u16;
            if level != 0 && level != id {
                *slot = Some(Millivolts(level));
            }
        }
        Ok(Self(found))
    }

    /// Bins for tests.
    #[cfg(test)]
    pub(crate) fn from_array(bins: [Option<u16>; VIRTUAL_IDS]) -> Self {
        Self(bins.map(|b| b.map(Millivolts)))
    }

    /// The voltage of the virtual ID `0xff01 + index`, for tests.
    #[cfg(test)]
    pub(crate) fn virtual_level(&self, index: usize) -> Option<Millivolts> {
        self.0.get(index).copied().flatten()
    }

    /// The voltage `v` stands for on this GPU; `None` for a virtual ID the
    /// BIOS gave no voltage.
    #[must_use]
    pub fn resolve(&self, v: Voltage) -> Option<Millivolts> {
        match v {
            Voltage::Fixed(mv) => Some(mv),
            Voltage::Virtual(id) => self.0[id.index()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raw_voltage_is_millivolts_or_a_virtual_id() {
        assert_eq!(
            Voltage::from_raw(825),
            Some(Voltage::Fixed(Millivolts(825)))
        );
        assert_eq!(
            Voltage::from_raw(0xff01),
            Some(Voltage::Virtual(VirtualId(0xff01)))
        );
        assert_eq!(
            Voltage::from_raw(0xff04),
            Some(Voltage::Virtual(VirtualId(0xff04)))
        );
        assert_eq!(Voltage::from_raw(0xff00), None);
        assert_eq!(Voltage::from_raw(0xff05), None);
    }

    #[test]
    fn a_virtual_id_without_a_bin_does_not_resolve() {
        let bins = LeakageVoltages::from_array([Some(893), None, None, None]);
        let v = |raw| Voltage::from_raw(raw).unwrap();
        assert_eq!(bins.resolve(v(825)), Some(Millivolts(825)));
        assert_eq!(bins.resolve(v(0xff01)), Some(Millivolts(893)));
        assert_eq!(bins.resolve(v(0xff02)), None);
    }
}
