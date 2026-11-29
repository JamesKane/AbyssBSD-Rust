// SPDX-License-Identifier: MIT
// Copyright (c) 2016 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The survey: what the GPU's registers hold before anything here has
//! written one, for the log. On the Mac Pro it is compared with what the
//! reference read there before its power management wrote anything, so a
//! first run that would start from another state is seen beforehand.
//!
//! The list is what the reference reads before power management starts
//! (the trace's first 53 lines on each GPU), then what it reads later that
//! sets what is written, three registers the trace did not log, and what
//! shows whether the setup the reference does before power management starts
//! is already there (docs/GRAPHICS.md section 18.22). Two of
//! the reference's early reads are not made: the PCI Express port register
//! and `MC_SEQ_IO_DEBUG_DATA` are each reached only by writing an index
//! register first.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::regs::Window;

/// The strap register with the chip's revision.
pub const REVISION_STRAP: u32 = 0x1559;
/// The video BIOS's note of the memory module.
pub const BIOS_SCRATCH_4: u32 = 0x5cd;

/// Each display controller's registers, from its own base.
const DISPLAY: [u32; 4] = [0x1b9c, 0x1b80, 0x1b87, 0x1b8d];
/// The six display controllers' bases, from the first's.
pub const DISPLAY_OFFSETS: [u32; 6] = [0, 0x300, 0x2600, 0x2900, 0x2c00, 0x2f00];

/// The memory controller's engine: its control, and its training's state.
pub const MEMORY_ENGINE: u32 = 0xa32;
pub const MEMORY_TRAINING: u32 = 0xa3a;
/// The graphics block's run list controller.
pub const RUN_LIST_CONTROL: u32 = 0x30c0;
/// The interrupt ring's control.
pub const INTERRUPT_RING_CONTROL: u32 = 0xf80;

/// The registers that are not a display controller's: dword indices.
#[rustfmt::skip]
const PLAIN: [u32; 38] = [
    // The memory's type and shape.
    0xa80, 0x9d8,
    // The engine and memory clocks' settings.
    0x180, 0x181, 0x182, 0x183, 0x188, 0x189,
    0xae9, 0xae8, 0xaf0, 0xaf1, 0xaed, 0xaee, 0xaef, 0xaf3, 0xaf4,
    // Power management's control.
    0x1e0,
    // Leakage, the memory module and size, the memory's timing.
    0x5d, BIOS_SCRATCH_4, 0x150a, 0x9dd, 0x9de, 0xa02,
    // The memory's sequencer and the first controller's stutter.
    0xa99, 0xa95, 0xa96, 0x1b35,
    // Not in the trace: the timer clock's pins and the revision.
    0x198, 0x199, REVISION_STRAP,
    // What earlier setup leaves: the deep sleep clock's register, one of the
    // golden clock gating values (`CB_CGTT_SCLK_CTRL`), and the engines.
    0x19c, 0x2698,
    MEMORY_ENGINE, MEMORY_TRAINING, RUN_LIST_CONTROL, INTERRUPT_RING_CONTROL,
    // `IH_CNTL`, the interrupts' other enable.
    0xf86,
];

/// The survey's registers, as dword indices.
pub fn registers() -> impl Iterator<Item = u32> {
    PLAIN.into_iter().chain(
        DISPLAY_OFFSETS
            .into_iter()
            .flat_map(|offset| DISPLAY.map(|register| register + offset)),
    )
}

/// Reads the survey. It writes nothing.
pub fn read(window: &dyn Window) -> Vec<(u32, u32)> {
    registers()
        .map(|r| (r, window.read32(r as usize * 4)))
        .collect()
}

/// What a line of the survey starts with, before the GPU's PCI bus number.
const PREFIX: &str = "si survey ";
const PER_LINE: usize = 6;

/// The survey of the GPU on PCI bus `bus` as log lines:
/// `si survey <bus>: <register>=<value> ...`, in hexadecimal but for the bus.
pub fn lines(bus: u8, values: &[(u32, u32)]) -> impl Iterator<Item = String> {
    values.chunks(PER_LINE).map(move |chunk| {
        let mut line = alloc::format!("{PREFIX}{bus}:");
        for (register, value) in chunk {
            // Writing to a string does not fail.
            let _ = write!(line, " {register:x}={value:08x}");
        }
        line
    })
}

/// A log line of [`lines`]', if `text` holds one: the bus and its values.
#[must_use]
pub fn parse_line(text: &str) -> Option<(u8, Vec<(u32, u32)>)> {
    let rest = &text[text.find(PREFIX)? + PREFIX.len()..];
    let (bus, values) = rest.split_once(':')?;
    let values = values
        .split_whitespace()
        .map(|pair| {
            let (register, value) = pair.split_once('=')?;
            Some((
                u32::from_str_radix(register, 16).ok()?,
                u32::from_str_radix(value, 16).ok()?,
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    Some((bus.parse().ok()?, values))
}

/// Which of the GPU's engines the reference would have started are running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Engines {
    /// The memory controller's own, with its firmware.
    pub memory: bool,
    /// Both memory channels report their training done.
    pub memory_trained: bool,
    pub run_list: bool,
    pub interrupt_ring: bool,
}

impl Engines {
    /// From the four registers' contents. `None` if any reads all ones,
    /// which is no answer, and would otherwise say that everything runs.
    #[must_use]
    pub fn from_registers(
        memory: u32,
        training: u32,
        run_list: u32,
        interrupts: u32,
    ) -> Option<Self> {
        if [memory, training, run_list, interrupts].contains(&u32::MAX) {
            return None;
        }
        Some(Self {
            memory: memory & 1 != 0,
            memory_trained: training >> 30 == 3,
            run_list: run_list & 1 != 0,
            interrupt_ring: interrupts & 1 != 0,
        })
    }
}

/// The register naming the power level the controller runs
/// (`TARGET_AND_CURRENT_PROFILE_INDEX`), and the one with the GPU's
/// temperature (`CG_MULT_THERMAL_STATUS`).
pub const CURRENT_LEVEL: u32 = 0x1e6;
pub const TEMPERATURE: u32 = 0x1c5;

/// The level the controller runs, counting from 0, from [`CURRENT_LEVEL`].
#[must_use]
pub fn current_level(register: u32) -> u8 {
    ((register >> 4) & 0xf).to_le_bytes()[0]
}

/// The GPU's temperature in degrees Celsius, from [`TEMPERATURE`]
/// (`si_dpm_get_temp`; its test for a tenth bit never fires, the field being
/// nine).
#[must_use]
pub fn temperature_c(register: u32) -> u16 {
    let value = (register >> 9) & 0x1ff;
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// The chip's revision, from [`REVISION_STRAP`].
#[must_use]
pub fn revision(strap: u32) -> u8 {
    (strap >> 28).to_le_bytes()[0]
}

/// The memory module's index, from [`BIOS_SCRATCH_4`].
#[must_use]
pub fn memory_module(scratch: u32) -> u8 {
    (scratch >> 16).to_le_bytes()[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each register reads as its own index; a write fails the test.
    struct Echo;

    impl Window for Echo {
        fn read32(&self, offset: usize) -> u32 {
            u32::try_from(offset / 4).unwrap()
        }
        fn write32(&self, offset: usize, _: u32) {
            panic!("the survey wrote register {offset:#x}");
        }
    }

    #[test]
    fn the_survey_reads_each_register_once_and_writes_none() {
        let values = read(&Echo);
        assert!(values.iter().all(|(r, v)| r == v));
        let mut seen: Vec<u32> = values.iter().map(|v| v.0).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), values.len());
        // All within the register window.
        assert!(
            seen.iter()
                .all(|r| u64::from(r * 4) < super::super::REGISTER_WINDOW_MIN)
        );
    }

    #[test]
    fn the_surveys_lines_read_back() {
        let values = read(&Echo);
        let mut back = Vec::new();
        for line in lines(6, &values) {
            let logged = alloc::format!("Nov 29 host kernel: drmn1: {line}");
            let (bus, more) = parse_line(&logged).unwrap();
            assert_eq!(bus, 6);
            back.extend(more);
        }
        assert_eq!(back, values);
        assert_eq!(parse_line("drmn1: AMD Tahiti"), None);
        assert_eq!(parse_line("si survey 2: 180=zz"), None);
    }

    /// The values the machine's own sensor query read, in its trace.
    #[test]
    fn the_level_and_temperature_are_the_machines() {
        assert_eq!(current_level(0x0800_0000), 0);
        assert_eq!(current_level(0x0800_0030), 3);
        assert_eq!(temperature_c(0x7a3d), 61);
    }

    #[test]
    fn the_engines_are_bits() {
        let all = Engines::from_registers(1, 0xc000_0000, 1, 1).unwrap();
        assert!(all.memory && all.memory_trained && all.run_list && all.interrupt_ring);
        let none = Engines::from_registers(!1, 0x8000_0000, !1, !1).unwrap();
        assert!(!none.memory && !none.memory_trained && !none.run_list && !none.interrupt_ring);
        let half = Engines::from_registers(0, 0x4000_0000, 0, 0).unwrap();
        assert!(!half.memory_trained);
        for silent in 0..4 {
            let mut read = [1; 4];
            read[silent] = u32::MAX;
            let [a, b, c, d] = read;
            assert_eq!(Engines::from_registers(a, b, c, d), None);
        }
    }

    #[test]
    fn the_revision_and_the_module_are_fields() {
        assert_eq!(revision(0x1abc_0000), 1);
        assert_eq!(memory_module(0x0002_0000), 2);
    }
}
