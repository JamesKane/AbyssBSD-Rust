// SPDX-License-Identifier: MIT
// Copyright 2007-8 Advanced Micro Devices, Inc.
// Copyright 2012 Advanced Micro Devices, Inc.
// Copyright 2008 Red Hat Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The memory arbiter's timing sets. The controller keeps sixteen: for each,
//! the memory controller's two timing registers, a refresh rate and a burst
//! time, which it loads when it changes the memory clock to a level that
//! names the set.
//!
//! The timings come from the video BIOS. Its `DynamicMemorySettings` table,
//! given a level's two clocks, **programs the memory controller's live
//! timing registers**, and they are then read back. So building a set writes
//! the hardware. While the arbiter runs from its first set of registers
//! these are the ones in use; [`switch_to_second_registers`] moves it to the
//! second set before any set is built, as the reference does.

use crate::atom;
use crate::regs::Window;
use crate::vbios::Image;

/// `DynamicMemorySettings`.
const MEMORY_SETTINGS: usize = 63;
/// The table's request: the engine clock's flag.
const ENGINE_CLOCK: u32 = 2;

/// Dword indices of the registers.
pub mod reg {
    pub const RAM_CONFIGURATION: u32 = 0x9d8;
    pub const TIMING: u32 = 0x9dd;
    pub const TIMING_2: u32 = 0x9de;
    pub const SECOND_TIMING: u32 = 0x9fc;
    pub const SECOND_TIMING_2: u32 = 0x9ff;
    pub const BURST_TIME: u32 = 0xa02;
    pub const CLOCK_GATING_CONFIG: u32 = 0x96f;
    pub const CLOCK_GATING_REQUEST: u32 = 0x9fa;
    pub const SEQUENCER_MISC0: u32 = 0xa80;
}

/// The first set's burst time in [`reg::BURST_TIME`], and the second's.
const FIRST_BURST: u32 = 0x1f;
const SECOND_BURST: u32 = 0x1f << 5;
/// The rows field of the memory configuration.
const ROWS: u32 = 0x38;
/// The controller's name for the second set of arbiter registers.
pub const SECOND_REGISTERS: u8 = 0x0b;

/// The bytes of one set in the controller's memory, and where set 0 starts in
/// the timing table (after the current set's byte and three more).
pub const SET: usize = 12;
pub const FIRST_SET: usize = 4;
/// How many sets there are.
pub const SETS: usize = 16;

/// Why a set cannot be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The BIOS table did not run.
    Atom(atom::Error),
}

/// The refresh rate the memory needs at `engine` (10 kHz), from the number of
/// rows and the refresh period the memory's registers give.
fn refresh_rate(configuration: u32, misc0: u32, engine: u32) -> u8 {
    let rows_field = (configuration & ROWS) >> 3;
    let rows: u32 = if rows_field >= 4 {
        16_384
    } else {
        1 << (rows_field + 10)
    };
    let period: u32 = 1 << ((misc0 & 3) + 3);
    let rate = (engine.wrapping_mul(10).wrapping_mul(period) / rows).wrapping_sub(32) / 64;
    // The field is a byte, as the reference's is.
    rate.to_le_bytes()[0]
}

/// Builds the set for a level's clocks (10 kHz): runs the BIOS's table,
/// which programs the timing registers through `io`, and reads them back. The
/// answer is the 12 bytes of the set, big-endian.
///
/// # Errors
///
/// [`Error`].
pub fn timing_set<I: atom::Io>(
    image: &Image,
    registers: &dyn Window,
    bios: &I,
    engine: u32,
    memory: u32,
) -> Result<[u8; SET], Error> {
    let read = |index: u32| registers.read32(index as usize * 4);
    let configuration = read(reg::RAM_CONFIGURATION);
    let rate = refresh_rate(configuration, read(reg::SEQUENCER_MISC0), engine);
    let mut parameters = [0u32; 16];
    parameters[0] = (ENGINE_CLOCK << 24) | (engine & 0x00ff_ffff);
    parameters[1] = memory & 0x00ff_ffff;
    atom::Interpreter::new(image, bios)
        .run(MEMORY_SETTINGS, &mut parameters)
        .map_err(Error::Atom)?;
    let timing = read(reg::TIMING);
    let timing_2 = read(reg::TIMING_2);
    let burst = read(reg::BURST_TIME) & FIRST_BURST;

    let mut set = [0; SET];
    set[..4].copy_from_slice(&timing.to_be_bytes());
    set[4..8].copy_from_slice(&timing_2.to_be_bytes());
    set[8] = rate;
    set[9] = burst.to_le_bytes()[0];
    Ok(set)
}

/// Copies the timings in use to the second set of arbiter registers and tells
/// the arbiter to use it, so that building sets does not disturb the memory
/// in use.
pub fn switch_to_second_registers<I: atom::Io>(io: &I) {
    let timing = io.read(reg::TIMING);
    let timing_2 = io.read(reg::TIMING_2);
    let burst = io.read(reg::BURST_TIME) & FIRST_BURST;
    io.write(reg::SECOND_TIMING, timing);
    io.write(reg::SECOND_TIMING_2, timing_2);
    let others = io.read(reg::BURST_TIME) & !SECOND_BURST;
    io.write(reg::BURST_TIME, others | (burst << 5));
    let config = io.read(reg::CLOCK_GATING_CONFIG) | 0xf;
    io.write(reg::CLOCK_GATING_CONFIG, config);
    let request = io.read(reg::CLOCK_GATING_REQUEST) & !0xff;
    io.write(
        reg::CLOCK_GATING_REQUEST,
        request | u32::from(SECOND_REGISTERS),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_refresh_rate_is_the_machines_arithmetic() {
        // 0x262's rows field is 4 (16384 rows); the D700's period is 32.
        assert_eq!(refresh_rate(0x262, 0x5000_66aa, 45_000), 13);
        // A rows field below 4 counts from 1024.
        assert_eq!(refresh_rate(0, 0, 45_000), 54);
    }
}
