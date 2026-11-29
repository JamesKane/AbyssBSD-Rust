// SPDX-License-Identifier: MIT
// Copyright 2006-2007 Advanced Micro Devices, Inc.
// Copyright 2007-8 Advanced Micro Devices, Inc.
// Copyright 2008 Red Hat Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The engine and memory clocks as the controller's tables hold them: the
//! phase-locked loops' register values for a clock, found with the video
//! BIOS's divider tables, with spread spectrum from its spread spectrum
//! table; and the memory's settings that go with a memory clock. Only
//! `GDDR5` memory, which is the D700's.
//!
//! Each value starts from the registers as the GPU held them before power
//! management ([`ClockRegisters`]); only the divider and spread fields are
//! replaced.

use alloc::vec::Vec;

use crate::atom;
use crate::regs::Window;
use crate::vbios::Image;

/// `ComputeMemoryEnginePLL` and `ComputeMemoryClockParam`: both only
/// calculate.
const ENGINE_DIVIDERS: usize = 60;
const MEMORY_DIVIDERS: usize = 70;
const SPREAD_SPECTRUM_INFO: usize = 26;
const FIRMWARE_INFO: usize = 4;
/// The engine divider table's request for the engine clock.
const ENGINE_PLL: u32 = 2;
/// The spread spectrum table's names for the two clocks.
const MEMORY_SS: u8 = 1;
const ENGINE_SS: u8 = 2;
/// `FirmwareInfo`'s capability bits for each.
const MEMORY_SS_SUPPORTED: u16 = 0x0008;
const ENGINE_SS_SUPPORTED: u16 = 0x0010;
/// A memory clock (10 kHz) at or below this runs the memory in strobe mode.
const STROBE_BELOW: u32 = 40_000;
/// At or below this, with at most two displays, the memory controller may let
/// the memory rest between uses, if the display's stutter is on.
const STUTTER_BELOW: u32 = 40_000;
/// Above this, the memory checks its data for errors.
const ERROR_DETECTION_ABOVE: u32 = 40_000;

/// The level's memory flags.
pub const MC_ERROR_DETECT_READ: u8 = 0x01;
pub const MC_ERROR_DETECT_WRITE: u8 = 0x02;
pub const MC_STUTTER: u8 = 0x08;
/// In the strobe byte: strobe mode is on.
pub const STROBE_ENABLE: u8 = 0x10;

/// The engine clock table's entries, and the step between them (10 kHz).
const TABLE_ENTRIES: u32 = 256;
const TABLE_STEP: u32 = 512;

/// Why a clock cannot be worked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A table is absent or of another revision.
    Revision,
    /// A table is past the image.
    Malformed,
    /// A divider table did not run.
    Atom(atom::Error),
    /// A divider table touched the hardware, which the D700's do not.
    Hardware,
    /// A value that does not make sense (a zero divisor, or a divider too
    /// wide for its field).
    Value,
}

macro_rules! register_set {
    ($(#[$doc:meta])* $name:ident { $($field:ident = $at:expr),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct $name {
            $(pub $field: u32),+
        }

        impl $name {
            /// The registers' dword indices.
            pub const INDICES: &[u32] = &[$($at),+];

            /// Reads them. No writes.
            pub fn read(registers: &dyn Window) -> Self {
                Self {
                    $($field: registers.read32($at * 4)),+
                }
            }
        }
    };
}

register_set!(
    /// The clock registers as they were before power management.
    ClockRegisters {
        spll_func_cntl = 0x180,
        spll_func_cntl_2 = 0x181,
        spll_func_cntl_3 = 0x182,
        spll_func_cntl_4 = 0x183,
        spll_spread = 0x188,
        spll_spread_2 = 0x189,
        dll_cntl = 0xae9,
        mclk_pwrmgt_cntl = 0xae8,
        mpll_ad_func_cntl = 0xaf0,
        mpll_dq_func_cntl = 0xaf1,
        mpll_func_cntl = 0xaed,
        mpll_func_cntl_1 = 0xaee,
        mpll_func_cntl_2 = 0xaef,
        mpll_ss1 = 0xaf3,
        mpll_ss2 = 0xaf4,
    }
);

register_set!(
    /// What a level's memory settings are decided from.
    MemorySettings {
        sequencer_misc5 = 0xa95,
        sequencer_misc6 = 0xa96,
        sequencer_misc7 = 0xa99,
        stutter_control = 0x1b35,
    }
);

/// The BIOS's reference clocks and capabilities, from `FirmwareInfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reference {
    /// The engine loop's reference (10 kHz).
    pub core: u32,
    /// The memory loop's.
    pub memory: u32,
    pub capability: u16,
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    let w = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([w[0], w[1]]))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from(u16_at(b, at)?) | (u32::from(u16_at(b, at.checked_add(2)?)?) << 16))
}

/// Spread spectrum for one clock up to a loop frequency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spread {
    /// The amount, in hundredths (or thousandths) of a percent.
    pub percentage: u32,
    /// The modulation rate, in kHz.
    pub rate: u32,
}

/// The two kinds of command table argument block: sixteen words.
type Parameters = [u32; 16];

/// An interpreter's view of no hardware: the divider tables touch none, and
/// one that did would be a table this code does not understand.
#[derive(Default)]
struct NoHardware(core::cell::Cell<bool>);

impl atom::Io for NoHardware {
    fn read(&self, _: u32) -> u32 {
        self.0.set(true);
        0
    }
    fn write(&self, _: u32, _: u32) {
        self.0.set(true);
    }
    fn delay_us(&self, _: u64) {}
}

/// The clock calculations of one video BIOS.
#[derive(Clone, Debug)]
pub struct Clocks<'a> {
    image: &'a Image,
    pub reference: Reference,
    /// The spread spectrum table's entries.
    entries: &'a [u8],
}

/// An engine clock's seven words, in the level's order: the loop's four
/// control registers, its two spread spectrum registers and the clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineClock(pub [u32; 7]);

/// A memory clock's ten words: the loop's three, its address and data
/// controls, the power control, the delay-locked loop, spread spectrum's two
/// and the clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryClock(pub [u32; 10]);

/// How the memory is run at a memory clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryMode {
    /// The frequency ratio, with [`STROBE_ENABLE`] in strobe mode.
    pub strobe: u8,
    /// The `MC_*` flags.
    pub flags: u8,
    /// Whether the memory's delay-locked loops stay on.
    pub dll_on: bool,
}

/// Replaces the bits of `mask` in `word` with `value` shifted to the mask's
/// lowest bit.
fn field(word: u32, mask: u32, value: u32) -> u32 {
    (word & !mask) | ((value << mask.trailing_zeros()) & mask)
}

/// The frequency ratio the memory's settings are indexed by (`GDDR5`).
fn frequency_ratio(memory: u32, strobe: bool) -> u8 {
    let (low, high, from, step) = if strobe {
        (12_500, 47_500, 10_000, 2_500)
    } else {
        (65_000, 135_000, 60_000, 5_000)
    };
    if memory < low {
        0
    } else if memory > high {
        0x0f
    } else {
        // At most 15 within the two bounds.
        u8::try_from((memory - from) / step).unwrap_or(0x0f)
    }
}

/// The strobe byte for a memory clock.
#[must_use]
pub fn strobe(memory: u32) -> u8 {
    let strobing = memory <= STROBE_BELOW;
    frequency_ratio(memory, strobing) | if strobing { STROBE_ENABLE } else { 0 }
}

/// The error detection flags for a memory clock.
#[must_use]
pub fn error_detection(memory: u32) -> u8 {
    if memory > ERROR_DETECTION_ABOVE {
        MC_ERROR_DETECT_READ | MC_ERROR_DETECT_WRITE
    } else {
        0
    }
}

/// The memory's mode at `memory` as [`memory_mode`] gives it, reading only
/// the registers each case needs, in the reference's order.
pub fn read_memory_mode(registers: &dyn Window, memory: u32, displays: u32) -> MemoryMode {
    let read = |index: u32| registers.read32(index as usize * 4);
    let mut settings = MemorySettings::default();
    if memory <= STUTTER_BELOW {
        settings.stutter_control = read(0x1b35);
    }
    if memory <= STROBE_BELOW {
        settings.sequencer_misc7 = read(0xa99);
        let threshold = (settings.sequencer_misc7 >> 16) & 0xf;
        if u32::from(frequency_ratio(memory, true)) >= threshold {
            settings.sequencer_misc5 = read(0xa95);
        } else {
            settings.sequencer_misc6 = read(0xa96);
        }
    }
    memory_mode(&settings, memory, displays)
}

/// The memory's settings at `memory`, with `displays` scanning out.
#[must_use]
pub fn memory_mode(settings: &MemorySettings, memory: u32, displays: u32) -> MemoryMode {
    let strobing = memory <= STROBE_BELOW;
    let ratio = frequency_ratio(memory, strobing);
    let dll_on = strobing && {
        let threshold = (settings.sequencer_misc7 >> 16) & 0xf;
        let from = if u32::from(frequency_ratio(memory, true)) >= threshold {
            settings.sequencer_misc5
        } else {
            settings.sequencer_misc6
        };
        from & 2 != 0
    };
    let mut flags = 0;
    if memory <= STUTTER_BELOW && settings.stutter_control & 1 != 0 && displays <= 2 {
        flags |= MC_STUTTER;
    }
    if memory > ERROR_DETECTION_ABOVE {
        flags |= MC_ERROR_DETECT_READ | MC_ERROR_DETECT_WRITE;
    }
    MemoryMode {
        strobe: ratio | if strobing { STROBE_ENABLE } else { 0 },
        flags,
        dll_on,
    }
}

impl<'a> Clocks<'a> {
    /// The image's reference clocks and spread spectrum table.
    ///
    /// # Errors
    ///
    /// [`Error`] unless `FirmwareInfo` is revision 2.2 and the spread
    /// spectrum table of format 3.
    pub fn new(image: &'a Image) -> Result<Self, Error> {
        let table = |index: usize| -> Result<&'a [u8], Error> {
            let at = image.data_table(index).ok_or(Error::Revision)?;
            let rest = image.bytes.get(at..).ok_or(Error::Malformed)?;
            let size = usize::from(u16_at(rest, 0).ok_or(Error::Malformed)?);
            rest.get(..size).ok_or(Error::Malformed)
        };
        let info = table(FIRMWARE_INFO)?;
        if info.get(2..4) != Some(&[2, 2]) {
            return Err(Error::Revision);
        }
        let read = |at| u16_at(info, at).ok_or(Error::Malformed);
        let reference = Reference {
            capability: read(80)?,
            core: u32::from(read(82)?),
            memory: u32::from(read(84)?),
        };
        if reference.core == 0 || reference.memory == 0 {
            return Err(Error::Value);
        }
        let spread = table(SPREAD_SPECTRUM_INFO)?;
        if spread.get(2) != Some(&3) {
            return Err(Error::Revision);
        }
        Ok(Self {
            image,
            reference,
            entries: spread.get(4..).ok_or(Error::Malformed)?,
        })
    }

    /// Whether the board spreads the engine's clock.
    #[must_use]
    pub fn engine_is_spread(&self) -> bool {
        self.spread(ENGINE_SS, 0).is_some()
    }

    /// Spread spectrum for `clock_name` at a loop frequency, if the BIOS has
    /// the clock spread and an entry reaching that far.
    fn spread(&self, clock_name: u8, frequency: u32) -> Option<Spread> {
        let supported = match clock_name {
            MEMORY_SS => MEMORY_SS_SUPPORTED,
            _ => ENGINE_SS_SUPPORTED,
        };
        if self.reference.capability & supported == 0 {
            return None;
        }
        // 12 bytes each: the highest frequency, the percentage, the rate in
        // units of 10 Hz, the clock's name, the mode.
        self.entries
            .as_chunks::<12>()
            .0
            .iter()
            .find(|e| e[8] == clock_name && u32_at(*e, 0).is_some_and(|top| frequency <= top))
            .map(|e| Spread {
                percentage: u32::from(u16::from_le_bytes([e[4], e[5]])),
                // The engine and memory entries' rates come a hundredfold.
                rate: u32::from(u16::from_le_bytes([e[6], e[7]])) / 100,
            })
    }

    fn run(&self, table: usize, parameters: &mut Parameters) -> Result<(), Error> {
        let hardware = NoHardware::default();
        atom::Interpreter::new(self.image, &hardware)
            .run(table, parameters)
            .map_err(Error::Atom)?;
        if hardware.0.get() {
            return Err(Error::Hardware);
        }
        Ok(())
    }

    /// The engine clock's words for `clock` (10 kHz).
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn engine(&self, registers: &ClockRegisters, clock: u32) -> Result<EngineClock, Error> {
        let mut p: Parameters = [0; 16];
        p[0] = (ENGINE_PLL << 24) | (clock & 0x00ff_ffff);
        self.run(ENGINE_DIVIDERS, &mut p)?;
        // The reference divider, the post divider and the flags follow the
        // first word.
        let [reference_divider, post_divider, ..] = p[1].to_le_bytes();
        let (reference_divider, post_divider) =
            (u32::from(reference_divider), u32::from(post_divider));
        let divider = 1 + reference_divider;
        let feedback = u64::from(clock) * u64::from(divider) * u64::from(post_divider) * 16_384
            / u64::from(self.reference.core);
        let feedback = u32::try_from(feedback).map_err(|_| Error::Value)?;

        let control = field(registers.spll_func_cntl, 0x3f << 4, reference_divider);
        let control = field(control, 0x7f << 20, post_divider);
        // The engine clock from the loop.
        let control_2 = field(registers.spll_func_cntl_2, 0x1ff, 2);
        // The feedback divider, dithered.
        let control_3 = field(registers.spll_func_cntl_3, 0x03ff_ffff, feedback) | (1 << 28);
        let (mut spread, mut spread_2) = (registers.spll_spread, registers.spll_spread_2);
        if self.spread(ENGINE_SS, 0).is_some()
            && let Some(ss) = self.spread(ENGINE_SS, clock.wrapping_mul(post_divider))
        {
            let steps = divider
                .checked_mul(ss.rate)
                .and_then(|d| (self.reference.core * 5).checked_div(d))
                .ok_or(Error::Value)?;
            // In 32 bits, as the reference's.
            let amount = 4u32
                .wrapping_mul(ss.percentage)
                .wrapping_mul(feedback)
                .checked_div(steps.wrapping_mul(10_000))
                .ok_or(Error::Value)?;
            spread = field(spread, 0xfff << 4, steps) | 1;
            spread_2 = field(spread_2, 0x03ff_ffff, amount);
        }
        Ok(EngineClock([
            control,
            control_2,
            control_3,
            registers.spll_func_cntl_4,
            spread,
            spread_2,
            clock,
        ]))
    }

    /// The memory clock's words for `clock` (10 kHz), run in `mode`.
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn memory(
        &self,
        registers: &ClockRegisters,
        clock: u32,
        mode: MemoryMode,
    ) -> Result<MemoryClock, Error> {
        let mut p: Parameters = [0; 16];
        p[0] = clock;
        // The third byte of the second word asks for strobe mode.
        p[1] = u32::from(mode.strobe & STROBE_ENABLE != 0) << 16;
        self.run(MEMORY_DIVIDERS, &mut p)?;
        // Out: the feedback divider's fraction and whole part, then the delay
        // loop's speed, the post divider, the flags and the bandwidth.
        let fraction = p[0] & 0xffff;
        let whole = p[0] >> 16;
        let [dll_speed, post_divider, flags, bandwidth] = p[1].to_le_bytes();
        let (post_divider, flags) = (u32::from(post_divider), u32::from(flags));

        let func = field(registers.mpll_func_cntl, 0xff << 20, u32::from(bandwidth));
        let func_1 = field(registers.mpll_func_cntl_1, 0xfff << 16, whole);
        let func_1 = field(func_1, 0xfff << 4, fraction);
        // The oscillator's mode is the flags' low two bits.
        let func_1 = field(func_1, 3, flags & 3);
        let address = field(registers.mpll_ad_func_cntl, 7, post_divider);
        // Bit 4: the data clock's source, from the flag that bypasses its
        // loop.
        let data = field(registers.mpll_dq_func_cntl, 1 << 4, (flags >> 2) & 1);
        let data = field(data, 7, post_divider);

        let (mut ss1, mut ss2) = (registers.mpll_ss1, registers.mpll_ss2);
        if self.spread(MEMORY_SS, 0).is_some() {
            // The data rate: four transfers a clock.
            let nominal = clock.checked_mul(4).ok_or(Error::Value)?;
            if let Some(ss) = self.spread(MEMORY_SS, nominal) {
                let ratio = nominal / self.reference.memory;
                let steps = (self.reference.memory * 5)
                    .checked_div(ss.rate)
                    .ok_or(Error::Value)?;
                // In 32 bits, as the reference's.
                let amount = (131u32.wrapping_mul(ss.percentage).wrapping_mul(ss.rate) / 100)
                    .wrapping_mul(ratio.wrapping_mul(ratio))
                    .checked_div(nominal)
                    .ok_or(Error::Value)?;
                ss1 = field(ss1, 0x03ff_ffff, amount);
                ss2 = field(ss2, 0xfff, steps);
            }
        }
        let power = field(registers.mclk_pwrmgt_cntl, 0x1f, u32::from(dll_speed));
        // Both of the memory clock's delay-locked loops.
        let loops = 3 << 8;
        let power = if mode.dll_on {
            power | loops
        } else {
            power & !loops
        };
        Ok(MemoryClock([
            func,
            func_1,
            registers.mpll_func_cntl_2,
            address,
            data,
            power,
            registers.dll_cntl,
            ss1,
            ss2,
            clock,
        ]))
    }

    /// The controller's engine clock table: for each of 256 clocks, 5.12 MHz
    /// apart from 0, its feedback and post dividers, then its spread spectrum
    /// steps and amount. 2048 bytes, big-endian.
    ///
    /// # Errors
    ///
    /// [`Error::Value`] for a value too wide for its field.
    pub fn engine_table(&self, registers: &ClockRegisters) -> Result<Vec<u8>, Error> {
        let mut dividers = Vec::new();
        let mut spreads = Vec::new();
        for i in 0..TABLE_ENTRIES {
            let EngineClock(words) = self.engine(registers, i * TABLE_STEP)?;
            let post = (words[0] >> 20) & 0x7f;
            // The feedback divider without its low 13 bits, then halved.
            let feedback = ((words[2] & 0x03ff_ffff) & !0x1fff) >> 1;
            let steps = (words[4] >> 4) & 0xfff;
            let amount = (words[5] & 0x03ff_ffff) >> 6;
            if feedback > 0x01ff_ffff || amount > 0x000f_ffff {
                return Err(Error::Value);
            }
            dividers.extend_from_slice(&(feedback | (post << 25)).to_be_bytes());
            spreads.extend_from_slice(&(amount | (steps << 20)).to_be_bytes());
        }
        dividers.append(&mut spreads);
        Ok(dividers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_is_replaced_at_the_masks_place_and_no_wider() {
        assert_eq!(field(0xffff_ffff, 0xff << 20, 0x5), 0xf05f_ffff);
        assert_eq!(field(0, 7, 0x1f), 7);
    }

    #[test]
    fn the_memory_mode_follows_the_clock() {
        let settings = MemorySettings {
            sequencer_misc5: 0,
            sequencer_misc6: 2,
            sequencer_misc7: 5 << 16,
            stutter_control: 0x3200,
        };
        // 150 MHz: strobe mode, ratio 2, below the threshold of 5, so the
        // sixth register says the loops stay on.
        let low = memory_mode(&settings, 15_000, 1);
        assert_eq!((low.strobe, low.flags, low.dll_on), (0x12, 0, true));
        // 1370 MHz: past the top ratio, errors detected, loops off.
        let high = memory_mode(&settings, 137_000, 1);
        assert_eq!((high.strobe, high.flags, high.dll_on), (0x0f, 3, false));
        // With the display's stutter on, a low clock may rest, unless three
        // displays scan out.
        let stutter = MemorySettings {
            stutter_control: 1,
            ..settings
        };
        assert_eq!(memory_mode(&stutter, 15_000, 2).flags, MC_STUTTER);
        assert_eq!(memory_mode(&stutter, 15_000, 3).flags, 0);
    }
}
