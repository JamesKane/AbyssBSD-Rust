// SPDX-License-Identifier: MIT
// Copyright 2006-2007 Advanced Micro Devices, Inc.
// Copyright 2007-8 Advanced Micro Devices, Inc.
// Copyright 2008 Red Hat Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The memory register table: for each memory clock, the settings of the
//! memory controller's sequencer registers, which the controller writes when
//! it changes the memory clock to a level that names the set.
//!
//! The registers and their values per clock come from the video BIOS's
//! `VRAM_Info` table, for the board's memory module (an index the BIOS leaves
//! in a scratch register). The reference changes them in two ways before
//! they go to the controller: each is paired with the register the
//! controller writes through while the memory is running slowly, and some
//! registers bring along others that hold the memory's mode settings, taken
//! partly from the live GPU. Only columns whose value differs between clocks
//! are sent. Only `GDDR5`.

use alloc::vec::Vec;

use crate::regs::Window;
use crate::vbios::Image;

const VRAM_INFO: usize = 28;
/// The register block's per-clock patch list, as `VRAM_Info` 2.1 points to
/// it, and its count of memory modules.
const CLOCK_PATCH: usize = 6;
const MODULES: usize = 16;
/// An address list entry that ends the list.
const PLACEHOLDER: u8 = 0x80;
/// How an entry's value comes: read from the data block, or the previous
/// register's again.
const FROM_TABLE: u8 = 4;
const AS_PREVIOUS: u8 = 0;
/// The limits: registers a BIOS lists, clock ranges the controller keeps, and
/// registers in the controller's table (and sets in it).
const BIOS_REGISTERS: usize = 32;
const CLOCK_RANGES: usize = 16;
pub const COLUMNS: usize = 16;
pub const SETS: usize = 20;

/// The controller's table: the count of columns, three bytes, 16 register
/// pairs, then 20 sets of 16 words.
pub const TABLE: usize = 4 + 4 * COLUMNS + SETS * 4 * COLUMNS;
/// Where its sets start.
pub const FIRST_SET: usize = 4 + 4 * COLUMNS;
/// A set's bytes.
pub const SET: usize = 4 * COLUMNS;

/// The sets: the initial, ACPI and ultra-low-voltage states' and the first of
/// the driver state's.
pub const INITIAL_SET: usize = 0;
pub const ACPI_SET: usize = 1;
pub const ULTRA_LOW_SET: usize = 2;
pub const DRIVER_SET: usize = 3;

/// The soft register that must read 1 once the table is used.
pub const SOFT_SEQUENCE_INDEX: u32 = 0x5c;

/// Dword indices of the registers the table names.
pub mod reg {
    pub const AUTO_CMD: u16 = 0xa34;
    pub const RAS_TIMING: u16 = 0xa28;
    pub const CAS_TIMING: u16 = 0xa29;
    pub const MISC_TIMING: u16 = 0xa2a;
    pub const MISC_TIMING2: u16 = 0xa2b;
    pub const PMG_TIMING: u16 = 0xa2c;
    pub const RD_CTL_D0: u16 = 0xa2d;
    pub const RD_CTL_D1: u16 = 0xa2e;
    pub const WR_CTL_D0: u16 = 0xa2f;
    pub const WR_CTL_D1: u16 = 0xa30;
    pub const MISC1: u16 = 0xa81;
    pub const RESERVE_M: u16 = 0xa82;
    pub const CMD_EMRS: u16 = 0xa83;
    pub const CMD_MRS: u16 = 0xaab;
    pub const CMD_MRS1: u16 = 0xad1;
    pub const CMD_MRS2: u16 = 0xad7;
    pub const WR_CTL_2: u16 = 0xad5;
    pub const RAS_TIMING_LP: u16 = 0xa9b;
    pub const CAS_TIMING_LP: u16 = 0xa9c;
    pub const MISC_TIMING_LP: u16 = 0xa9d;
    pub const MISC_TIMING2_LP: u16 = 0xa9e;
    pub const WR_CTL_D0_LP: u16 = 0xa9f;
    pub const WR_CTL_D1_LP: u16 = 0xaa0;
    pub const CMD_EMRS_LP: u16 = 0xaa1;
    pub const CMD_MRS_LP: u16 = 0xaa2;
    pub const RD_CTL_D0_LP: u16 = 0xac7;
    pub const RD_CTL_D1_LP: u16 = 0xac8;
    pub const CMD_MRS1_LP: u16 = 0xad2;
    pub const PMG_TIMING_LP: u16 = 0xad3;
    pub const WR_CTL_2_LP: u16 = 0xad6;
    pub const CMD_MRS2_LP: u16 = 0xad8;
}

/// Each live register and the one the controller writes it through while the
/// memory runs slowly, in the order the reference first copies them.
const SHADOWS: [(u16, u16); 14] = [
    (reg::RAS_TIMING, reg::RAS_TIMING_LP),
    (reg::CAS_TIMING, reg::CAS_TIMING_LP),
    (reg::MISC_TIMING, reg::MISC_TIMING_LP),
    (reg::MISC_TIMING2, reg::MISC_TIMING2_LP),
    (reg::CMD_EMRS, reg::CMD_EMRS_LP),
    (reg::CMD_MRS, reg::CMD_MRS_LP),
    (reg::CMD_MRS1, reg::CMD_MRS1_LP),
    (reg::WR_CTL_D0, reg::WR_CTL_D0_LP),
    (reg::WR_CTL_D1, reg::WR_CTL_D1_LP),
    (reg::RD_CTL_D0, reg::RD_CTL_D0_LP),
    (reg::RD_CTL_D1, reg::RD_CTL_D1_LP),
    (reg::PMG_TIMING, reg::PMG_TIMING_LP),
    (reg::CMD_MRS2, reg::CMD_MRS2_LP),
    (reg::WR_CTL_2, reg::WR_CTL_2_LP),
];

/// The register the controller writes `register` through, or itself.
fn shadow(register: u16) -> u16 {
    SHADOWS
        .iter()
        .find(|(live, _)| *live == register)
        .map_or(register, |(_, shadow)| *shadow)
}

/// Why the table cannot be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No `VRAM_Info` table, or not revision 2.1.
    Revision,
    /// A list or a block past the table, or without its end.
    Malformed,
    /// The memory module the board says it has is not in the table.
    Module,
    /// More registers or clock ranges than there are places.
    TooMany,
}

/// Copies the memory controller's live timing registers to the ones it writes
/// through while running slowly, which the reference does before reading the
/// table. Writes hardware.
pub fn copy_to_shadows(registers: &dyn Window) {
    for (live, shadow) in SHADOWS {
        let value = registers.read32(usize::from(live) * 4);
        registers.write32(usize::from(shadow) * 4, value);
    }
}

/// A clock range: the highest memory clock (10 kHz) it is for, and each
/// column's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Range {
    pub highest_clock: u32,
    pub values: Vec<u32>,
}

/// The table as the reference holds it before it goes to the controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryRegisters {
    /// Each column's register, and the one the controller writes.
    addresses: Vec<(u16, u16)>,
    ranges: Vec<Range>,
    /// The columns whose value differs between ranges.
    sent: u32,
}

/// What the video BIOS lists for one memory module: each register and how its
/// value comes, and the clock ranges with values.
fn bios_table(image: &Image, module: u8) -> Result<(Vec<u16>, Vec<Range>), Error> {
    let at = image.data_table(VRAM_INFO).ok_or(Error::Revision)?;
    let rest = image.bytes.get(at..).ok_or(Error::Malformed)?;
    let byte = |i: usize| rest.get(i).copied().ok_or(Error::Malformed);
    let half = |i: usize| Ok::<_, Error>(u16::from_le_bytes([byte(i)?, byte(i + 1)?]));
    let word = |i: usize| Ok::<_, Error>(u32::from(half(i)?) | (u32::from(half(i + 2)?) << 16));
    let size = usize::from(half(0)?);
    if (byte(2)?, byte(3)?) != (2, 1) {
        return Err(Error::Revision);
    }
    if module >= byte(MODULES)? {
        return Err(Error::Module);
    }
    // The register block: the address list's size, a data block's size, the
    // 3-byte address entries, then the data blocks.
    let block = usize::from(half(CLOCK_PATCH)?);
    let list = usize::from(half(block)?);
    let data_block = usize::from(half(block + 2)?);
    let count = (list / 3).checked_sub(1).ok_or(Error::Malformed)?;
    if count > BIOS_REGISTERS {
        return Err(Error::TooMany);
    }
    let mut columns = Vec::new();
    for i in 0..count {
        let entry = block + 4 + 3 * i;
        let how = byte(entry + 2)?;
        if how & PLACEHOLDER != 0 {
            break;
        }
        columns.push((half(entry)?, how & 0xf));
    }

    let mut ranges = Vec::new();
    let mut data = block + 4 + list;
    loop {
        // Bits 24 to 31 name the module, the rest the highest clock; a zero
        // word ends the list.
        let id = word(data)?;
        if id == 0 {
            break;
        }
        if data_block == 0 || data >= size {
            return Err(Error::Malformed);
        }
        if (id >> 24) == u32::from(module) {
            if ranges.len() == CLOCK_RANGES {
                return Err(Error::TooMany);
            }
            let mut values: Vec<u32> = Vec::with_capacity(columns.len());
            let mut next = data + 4;
            for (_, how) in &columns {
                let value = match *how {
                    FROM_TABLE => {
                        let v = word(next)?;
                        next += 4;
                        v
                    }
                    AS_PREVIOUS => values.last().copied().unwrap_or(0),
                    _ => 0,
                };
                values.push(value);
            }
            ranges.push(Range {
                highest_clock: id & 0x00ff_ffff,
                values,
            });
        }
        data += data_block;
    }
    if ranges.is_empty() {
        return Err(Error::Module);
    }
    Ok((columns.into_iter().map(|(r, _)| r).collect(), ranges))
}

impl MemoryRegisters {
    /// The table for the memory module `module`, with the mode registers'
    /// current values from the GPU. Reads only; [`copy_to_shadows`] comes
    /// first.
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn read(image: &Image, module: u8, registers: &dyn Window) -> Result<Self, Error> {
        let (listed, mut ranges) = bios_table(image, module)?;
        let mut addresses: Vec<(u16, u16)> = listed.iter().map(|r| (*r, shadow(*r))).collect();
        let live = |r: u16| registers.read32(usize::from(r) * 4);
        // A register of the list that carries mode settings brings the mode
        // command registers: each takes its upper half from the live GPU and
        // its lower from a half of the listed register's value.
        for (column, register) in listed.iter().enumerate() {
            let brings: &[(u16, u16, bool)] = match *register {
                reg::MISC1 => &[
                    (reg::CMD_EMRS, reg::CMD_EMRS_LP, true),
                    (reg::CMD_MRS, reg::CMD_MRS_LP, false),
                ],
                reg::RESERVE_M => &[(reg::CMD_MRS1, reg::CMD_MRS1_LP, false)],
                _ => &[],
            };
            for (command, through, upper_half) in brings {
                let now = live(*command) & 0xffff_0000;
                addresses.push((*command, *through));
                for range in &mut ranges {
                    let from = range.values[column];
                    let half = if *upper_half {
                        from >> 16
                    } else {
                        from & 0xffff
                    };
                    range.values.push(now | half);
                }
            }
        }
        if addresses.len() > COLUMNS {
            return Err(Error::TooMany);
        }
        let sent = (0..addresses.len()).fold(0u32, |mask, column| {
            let differs = ranges
                .windows(2)
                .any(|pair| pair[0].values[column] != pair[1].values[column]);
            mask | (u32::from(differs) << column)
        });
        Ok(Self {
            addresses,
            ranges,
            sent,
        })
    }

    /// Whether the video BIOS has a sound table for `module`, reading no
    /// hardware: what [`MemoryRegisters::read`] would refuse of the BIOS.
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn check(image: &Image, module: u8) -> Result<(), Error> {
        bios_table(image, module).map(|_| ())
    }

    /// The columns sent, in order.
    fn columns(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.addresses.len()).filter(|c| self.sent & (1 << c) != 0)
    }

    /// The range for `clock`: the first reaching it, else the last.
    fn range(&self, clock: u32) -> &Range {
        let found = self.ranges.iter().find(|r| clock <= r.highest_clock);
        // Never empty: `read` refuses a module with no range.
        found.unwrap_or(&self.ranges[self.ranges.len() - 1])
    }

    /// One set's bytes: the sent columns' values in `range`, then zeros.
    fn set(&self, range: &Range) -> [u8; SET] {
        let mut out = [0; SET];
        for (i, column) in self.columns().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&range.values[column].to_be_bytes());
        }
        out
    }

    /// The sets for a driver state's levels at these memory clocks, as they
    /// are uploaded from [`DRIVER_SET`].
    #[must_use]
    pub fn driver_sets(&self, clocks: &[u32]) -> Vec<u8> {
        clocks
            .iter()
            .flat_map(|c| self.set(self.range(*c)))
            .collect()
    }

    /// The whole table as the controller is first given it: the registers, the
    /// boot clock's set as the initial one, the first range's for the ACPI and
    /// ultra-low-voltage states, and the boot clock's again for the driver
    /// state (which starts as the boot state's one level).
    #[must_use]
    pub fn initial_table(&self, boot_clock: u32) -> Vec<u8> {
        let mut out = alloc::vec![0; TABLE];
        let mut count = 0u8;
        for column in self.columns() {
            let (register, through) = self.addresses[column];
            let at = 4 + 4 * usize::from(count);
            // The register the controller writes first, then the one it is.
            out[at..at + 2].copy_from_slice(&through.to_be_bytes());
            out[at + 2..at + 4].copy_from_slice(&register.to_be_bytes());
            count += 1;
        }
        out[0] = count;
        let boot = self.set(self.range(boot_clock));
        let first = self.set(&self.ranges[0]);
        for (slot, set) in [
            (INITIAL_SET, boot),
            (ACPI_SET, first),
            (ULTRA_LOW_SET, first),
            (DRIVER_SET, boot),
        ] {
            let at = FIRST_SET + SET * slot;
            out[at..at + SET].copy_from_slice(&set);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listed_register_is_written_through_its_shadow() {
        assert_eq!(shadow(reg::RAS_TIMING), reg::RAS_TIMING_LP);
        assert_eq!(shadow(reg::AUTO_CMD), reg::AUTO_CMD);
    }

    #[test]
    fn a_clock_takes_the_first_range_that_reaches_it_or_the_last() {
        let range = |highest_clock, v| Range {
            highest_clock,
            values: alloc::vec![v, 7],
        };
        let table = MemoryRegisters {
            addresses: alloc::vec![(1, 11), (2, 2)],
            ranges: alloc::vec![range(100, 1), range(200, 2)],
            // Only the first column differs.
            sent: 1,
        };
        let first_word = |sets: &[u8]| u32::from_be_bytes(sets[..4].try_into().unwrap());
        for (clock, want) in [(50, 1), (100, 1), (101, 2), (900, 2)] {
            let sets = table.driver_sets(&[clock]);
            assert_eq!(first_word(&sets), want, "{clock}");
            assert!(sets[4..].iter().all(|b| *b == 0));
        }
        let whole = table.initial_table(150);
        assert_eq!(whole.len(), TABLE);
        // One column: its shadow, then the register.
        assert_eq!(whole[..8], [1, 0, 0, 0, 0, 11, 0, 1]);
        assert_eq!(first_word(&whole[FIRST_SET..]), 2);
        assert_eq!(first_word(&whole[FIRST_SET + SET * ACPI_SET..]), 1);
    }
}
