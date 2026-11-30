// SPDX-License-Identifier: MIT
// Copyright 2011 Advanced Micro Devices, Inc.
// Copyright 2012 Advanced Micro Devices, Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright 2015 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! Whole power levels and states, as the controller's memory holds them: the
//! state table it is given when power management starts, and the driver state
//! each later switch uploads.
//!
//! A level is 148 bytes: which arbitration and memory register sets it uses,
//! its activity thresholds, its clocks ([`super::clocks`]) and voltages
//! ([`super::tables`]), throttling and power containment.
//!
//! Left out, as nothing on this machine uses them: video decoding, the
//! stand-alone ACPI power state a video BIOS may list (the D700's does not,
//! and such a table is refused), the ultra-low-voltage state (the reference
//! disables it on Tahiti, and gives the controller the initial state in its
//! place), deeper PCI Express speed changes.

use alloc::vec::Vec;

use super::clocks::{self, ClockRegisters, Clocks, EngineClock, MemoryClock};
use super::firmware_info::BootDefaults;
use super::powerplay::{CLASS_ACPI, CLASS_BOOT, Level, PowerPlay};
use super::tables::{
    self, Containment, LevelVoltages, StateTable, VoltageTables, VoltageValue, layout,
};
use super::voltage::Millivolts;
use crate::regs::Window;

/// The clock pins' control registers (dword indices).
const CLOCK_PINS: usize = 0x198;
const CLOCK_PINS_2: usize = 0x199;
/// In the second: the reference is the PCI Express clock.
const REFERENCE_IS_PCIE: u32 = 1 << 8;
/// In the first: the reference is divided by four.
const REFERENCE_DIVIDED: u32 = 1 << 1;
/// The PCI Express reference clock's tenth (10 kHz units).
const PCIE_TENTH: u32 = 1_000;

/// The two activity windows the thresholds count in.
const ACTIVITY: u32 = 1_000;
const ACTIVITY_TOP: u32 = 400_000;
/// The most a threshold field holds, and what a level starts from.
const FIELD_MAX: u32 = 0xffff;
/// The activity percentage the thresholds are spread about.
const HYSTERESIS: u32 = 5;
/// The threshold's step, in hundredths, per level.
const THRESHOLD_STEP: u32 = 1_000;

/// The first arbitration timing set of a driver state's levels; the initial
/// state's is the first of all.
const DRIVER_ARBITRATION: u8 = 3;
/// And the first memory register set.
const DRIVER_MEMORY_SLOT: u8 = 3;

/// A level's engine may only go to sleep by skipping, not by throttling.
const DEEP_SLEEP_BYPASS: u8 = 0x40;
/// The state may run on battery power, which on this board is every state.
const STATE_ON_BATTERY: u8 = 0x01;

/// Throttling the shader sequencer's power at or above the video BIOS's
/// threshold clock, and not below it.
const THROTTLE: [u32; 2] = [
    // The most and least power.
    (0x3fff << 16) | 0x12,
    // The most change, the short window and the long ratio.
    0x15 | (0x1e << 16) | (0xf << 27),
];
const UNTHROTTLED: [u32; 2] = [
    (0x3fff << 16) | 0x3fff,
    0x3fff | (0x3ff << 16) | (0xf << 27),
];

/// The platform capability bits the system flags follow.
const CAP_HARDWARE_DC: u32 = 0x0000_0020;
const CAP_STEP_VDDC: u32 = 0x0000_0080;
const CAP_REGULATOR_HOT: u32 = 0x0001_0000;
const CAP_REVERT_GPIO5: u32 = 0x0008_0000;
const CAP_HOT_PIN_CONFIGURABLE: u32 = 0x0020_0000;
const FLAG_GPIO_DC: u8 = 0x01;
const FLAG_STEP_VDDC: u8 = 0x02;
const FLAG_GDDR5: u8 = 0x04;
const FLAG_REGULATOR_HOT: u8 = 0x10;
const FLAG_HOT_PIN_PROGRAMMED: u8 = 0x40;
const EXTRA_GPIO5_HIGH: u8 = 0x02;
/// Thermal controller types in the video BIOS: the GPU's own, one with its
/// own and a fan chip beside it.
const SENSOR_SOUTHERN_ISLANDS: u8 = 16;
const SENSOR_EMC2103_WITH_INTERNAL: u8 = 0x8d;
const PROTECT_INTERNAL: u8 = 0x00;
const PROTECT_EXTERNAL: u8 = 0x01;
const PROTECT_NONE: u8 = 0xff;

/// Where each controller soft register the state table needs goes.
pub const SOFT_WATERMARK_THRESHOLD: u32 = 0x78;
pub const SOFT_REGULATOR_HOT_PIN: u32 = 0x100;

/// Why a state cannot be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Clocks(clocks::Error),
    Tables(tables::Error),
    /// No boot state, or one with no level.
    NoBootState,
    /// No levels, or more than the hardware has.
    Levels,
    /// A video BIOS with an ACPI state of its own.
    Unsupported,
    /// A driver state asked for before the memory timing and memory register
    /// sets its levels would name are in place.
    NoMemoryTables,
}

impl From<clocks::Error> for Error {
    fn from(e: clocks::Error) -> Self {
        Self::Clocks(e)
    }
}

impl From<tables::Error> for Error {
    fn from(e: tables::Error) -> Self {
        Self::Tables(e)
    }
}

/// What the running GPU said before power management changed it, read once.
/// (The memory's sequencer and stutter settings are read again at every state:
/// setting a display mode changes the stutter.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Board {
    pub clocks: ClockRegisters,
    /// The reference clock the activity timers count (10 kHz).
    pub timer_clock: u32,
    /// The PCI Express link's speed, as the tables number it: 0 for 2.5 GT/s.
    pub pcie_speed: u8,
}

/// The clock the activity timers count, from the BIOS's engine reference and
/// the clock pins' settings. Reads only.
#[must_use]
pub fn timer_clock(registers: &dyn Window, reference: u32) -> u32 {
    if registers.read32(CLOCK_PINS_2 * 4) & REFERENCE_IS_PCIE != 0 {
        PCIE_TENTH
    } else if registers.read32(CLOCK_PINS * 4) & REFERENCE_DIVIDED != 0 {
        reference / 4
    } else {
        reference
    }
}

/// The activity timers' period and unit, as one register: the interval of
/// `activity` microseconds in the timer clock, with a unit that keeps the
/// period in 16 bits.
fn timer(activity: u32, clock: u32) -> (u32, u32) {
    let ticks = u64::from(activity) * u64::from(clock) / 100;
    let bits = 64 - (ticks >> 16).leading_zeros();
    let unit = bits.div_ceil(2);
    let period = ticks >> (2 * unit);
    // The period is within 16 bits by the unit's choice.
    (u32::try_from(period).unwrap_or(FIELD_MAX), unit)
}

/// The sample registers of the two activity timers, for a timer clock: the
/// ordinary levels' and the top level's.
#[must_use]
pub fn activity_samples(clock: u32) -> (u32, u32) {
    let sample = |(period, unit): (u32, u32)| period | (unit << 16);
    (
        sample(timer(ACTIVITY, clock)),
        sample(timer(ACTIVITY_TOP, clock)),
    )
}

/// The two thresholds about `middle`, for a step from `low` to `high` clock.
fn thresholds(middle: u32, high: u32, low: u32) -> Option<(u32, u32)> {
    if low == 0 || high == 0 || low > high {
        return None;
    }
    let ratio = 100u32.checked_mul(high)? / low;
    let spread = middle.checked_mul(ratio - 100)?;
    let a = 1000u32.checked_mul(100 * (100 * HYSTERESIS) + spread)? / (10_000 + spread / 100);
    let a = (a + 5) / 10;
    let above = (a.checked_mul(middle)? + 5_000) / 10_000;
    let below = a.checked_sub(above)?;
    Some((middle + below, middle.checked_sub(above)?))
}

/// Everything a level is built from.
#[derive(Debug)]
pub struct Builder<'a> {
    pub power: &'a PowerPlay<Millivolts>,
    pub voltages: &'a VoltageTables,
    pub clocks: &'a Clocks<'a>,
    pub board: Board,
    pub boot: BootDefaults,
    /// Whether the controller has the memory arbitration timing sets and the
    /// memory register sets that driver states name. Without them a switch
    /// would program the memory controller from memory nothing wrote, so no
    /// driver state is built. (The reference can instead leave the register
    /// sets out of use; that is not built here.)
    pub memory_tables: bool,
}

/// A level's fields, before they are laid out.
#[derive(Clone, Copy, Debug)]
struct Fields {
    memory_slot: u8,
    watermark: u8,
    pcie_speed: u8,
    mode_strobe: u8,
    mode_flags: u8,
    activity: u32,
    sample: u32,
    engine: EngineClock,
    memory: MemoryClock,
    voltages: LevelVoltages,
    state_flags: u8,
    arbitration: u8,
    throttle: [u32; 2],
    containment: Containment,
}

impl Fields {
    fn bytes(&self) -> [u8; layout::LEVEL] {
        let mut out = [0; layout::LEVEL];
        out[0] = self.memory_slot;
        out[1] = self.watermark;
        out[2] = self.pcie_speed;
        out[5] = self.mode_strobe;
        out[6] = self.mode_flags;
        let mut put = |at: usize, words: &[u32]| {
            for (i, w) in words.iter().enumerate() {
                out[at + 4 * i..at + 4 * i + 4].copy_from_slice(&w.to_be_bytes());
            }
        };
        put(8, &[self.activity, self.sample]);
        put(16, &self.engine.0);
        put(44, &self.memory.0);
        put(104, &self.throttle);
        out[102] = self.state_flags;
        out[103] = self.arbitration;
        tables::write_level(&mut out, &self.voltages, &self.containment);
        out
    }
}

/// A state as the controller reads it: its flags and level count, then its
/// levels.
fn state(flags: u8, levels: &[[u8; layout::LEVEL]]) -> Vec<u8> {
    let count = u8::try_from(levels.len()).unwrap_or(0);
    let mut out = alloc::vec![flags, count, 0, 0];
    for l in levels {
        out.extend_from_slice(l);
    }
    out
}

impl Builder<'_> {
    /// The timers every level samples activity with, and the top level's.
    fn timers(&self) -> ((u32, u32), (u32, u32)) {
        (
            timer(ACTIVITY, self.board.timer_clock),
            timer(ACTIVITY_TOP, self.board.timer_clock),
        )
    }

    /// The sample register for a timer.
    fn sample((period, unit): (u32, u32)) -> u32 {
        period | (unit << 16)
    }

    /// The boot state's level.
    fn boot_level(&self) -> Result<Level<Millivolts>, Error> {
        self.power
            .states
            .iter()
            .find(|s| s.class & CLASS_BOOT != 0)
            .and_then(|s| s.levels.first().copied())
            .ok_or(Error::NoBootState)
    }

    /// The initial state's level: the boot state's clocks and voltages, with
    /// the clock registers as they are.
    fn initial(&self) -> Result<Fields, Error> {
        let level = self.boot_level()?;
        let r = &self.board.clocks;
        // The memory's voltage at boot is the one `FirmwareInfo` gives.
        let mut voltages = self.voltages.level(self.power, &level)?;
        voltages.memory = self.voltages.memory_value(self.boot.mvdd)?;
        Ok(Fields {
            memory_slot: 0,
            watermark: 0,
            pcie_speed: self.board.pcie_speed,
            mode_strobe: clocks::strobe(level.memory.0),
            // No stutter at the start: only the error detection.
            mode_flags: clocks::error_detection(level.memory.0),
            activity: FIELD_MAX,
            sample: Self::sample(self.timers().0),
            engine: EngineClock([
                r.spll_func_cntl,
                r.spll_func_cntl_2,
                r.spll_func_cntl_3,
                r.spll_func_cntl_4,
                r.spll_spread,
                r.spll_spread_2,
                level.engine.0,
            ]),
            memory: MemoryClock([
                r.mpll_func_cntl,
                r.mpll_func_cntl_1,
                r.mpll_func_cntl_2,
                r.mpll_ad_func_cntl,
                r.mpll_dq_func_cntl,
                r.mclk_pwrmgt_cntl,
                r.dll_cntl,
                r.mpll_ss1,
                r.mpll_ss2,
                level.memory.0,
            ]),
            voltages,
            state_flags: 0,
            arbitration: 0,
            throttle: UNTHROTTLED,
            containment: Containment::default(),
        })
    }

    /// The level for the machine's low-power ACPI states: the initial one at
    /// the lowest core voltage, with the memory clock held in reset and the
    /// engine run from the bus clock.
    fn acpi(&self, initial: &Fields) -> Result<Fields, Error> {
        if self.power.states.iter().any(|s| s.class & CLASS_ACPI != 0) {
            return Err(Error::Unsupported);
        }
        let mut level = *initial;
        // The reference's lowest voltage in the table starts at 0 and never
        // rises, so it asks the first step.
        let core = self.voltages.core_value(Millivolts(0))?;
        level.voltages.core = core;
        level.voltages.standard = VoltageValue {
            millivolts: tables::standard_voltage(self.power, core).0,
            index: core.index,
        };
        level.voltages.memory = self.voltages.memory_value(Millivolts(0))?;

        let MemoryClock(memory) = &mut level.memory;
        // Both memory clocks in reset, their delay loops off.
        memory[5] = (memory[5] | (3 << 16)) & !(3 << 8);
        // Neither delay loop bypassed.
        memory[6] &= !(3 << 24);
        memory[9] = 0;
        let EngineClock(engine) = &mut level.engine;
        engine[1] = (engine[1] & !0x1ff) | 4;
        engine[6] = 0;
        Ok(level)
    }

    /// The driver state for `levels` (as `policy::plan` gives them), with
    /// `displays` scanning out: its bytes, and the engine clock above which
    /// the displays are given their high watermarks, which goes in the
    /// [`SOFT_WATERMARK_THRESHOLD`] soft register in units of 5.12 MHz.
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn driver_state(
        &self,
        registers: &dyn Window,
        levels: &[Level<Millivolts>],
        displays: u32,
    ) -> Result<(Vec<u8>, u32), Error> {
        if !self.memory_tables {
            return Err(Error::NoMemoryTables);
        }
        let top = levels.last().ok_or(Error::Levels)?.engine.0;
        if levels.len() > 5 {
            return Err(Error::Levels);
        }
        let containment = tables::containment(self.voltages, self.power, levels)?;
        let threshold = self
            .power
            .limits
            .map(|l| l.sq_ramping_threshold)
            .filter(|t| *t != 0);
        let (sample, top_sample) = self.timers();
        let activity = activity_thresholds(levels, sample.0, top_sample.0);
        let mut out = Vec::new();
        for (i, level) in levels.iter().enumerate() {
            let step = u8::try_from(i).map_err(|_| Error::Levels)?;
            let engine = self.clocks.engine(&self.board.clocks, level.engine.0)?;
            let mode = clocks::read_memory_mode(registers, level.memory.0, displays);
            let fields = Fields {
                memory_slot: DRIVER_MEMORY_SLOT + step,
                watermark: u8::from(level.engine.0 >= top),
                // The link keeps the speed it booted at.
                pcie_speed: self.board.pcie_speed,
                mode_strobe: mode.strobe,
                mode_flags: mode.flags,
                activity: activity[i],
                sample: Self::sample(if i + 1 == levels.len() {
                    top_sample
                } else {
                    sample
                }),
                engine,
                memory: self
                    .clocks
                    .memory(&self.board.clocks, level.memory.0, mode)?,
                voltages: self.voltages.level(self.power, level)?,
                state_flags: if i == 0 { DEEP_SLEEP_BYPASS } else { 0 },
                arbitration: DRIVER_ARBITRATION + step,
                throttle: if threshold.is_some_and(|t| level.engine.0 >= t) {
                    THROTTLE
                } else {
                    UNTHROTTLED
                },
                containment: containment[i],
            };
            out.push(fields.bytes());
        }
        // Every level fits under the limits' voltage, so all may run on
        // battery (the D700 has no limits for battery power of its own).
        Ok((state(STATE_ON_BATTERY, &out), top))
    }

    /// The system flags: thermal protection, the board's signals and the
    /// memory's kind, and the extra flags.
    fn flags(&self) -> [u8; 4] {
        let caps = self.power.platform_caps;
        let protect = match self.power.thermal_controller {
            SENSOR_SOUTHERN_ISLANDS | SENSOR_EMC2103_WITH_INTERNAL => PROTECT_INTERNAL,
            0 => PROTECT_NONE,
            _ => PROTECT_EXTERNAL,
        };
        let mut system = FLAG_GDDR5;
        for (cap, flag) in [
            (CAP_HARDWARE_DC, FLAG_GPIO_DC),
            (CAP_STEP_VDDC, FLAG_STEP_VDDC),
            (CAP_REGULATOR_HOT, FLAG_REGULATOR_HOT),
            (CAP_HOT_PIN_CONFIGURABLE, FLAG_HOT_PIN_PROGRAMMED),
        ] {
            if caps & cap != 0 {
                system |= flag;
            }
        }
        let extra = if caps & CAP_REVERT_GPIO5 != 0 {
            EXTRA_GPIO5_HIGH
        } else {
            0
        };
        // The third byte, the highest voltage's step, is the voltages'.
        [protect, system, 0, extra]
    }

    /// The regulator-hot signal's pin, if the board's is programmable: it
    /// goes in the [`SOFT_REGULATOR_HOT_PIN`] soft register.
    #[must_use]
    pub fn regulator_hot_pin(&self) -> Option<u32> {
        (self.power.platform_caps & CAP_HOT_PIN_CONFIGURABLE != 0)
            .then(|| u32::from(self.power.backbias_time_or_hot_pin))
    }

    /// The whole state table as it is first uploaded: the voltages, the
    /// initial, ACPI and ultra-low-voltage states, and the initial one again
    /// as the driver state. The power limits are zero: they follow, on their
    /// own ([`PowerLimits`]).
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn initial_table(&self) -> Result<StateTable, Error> {
        let mut table = StateTable::default();
        table.0[..4].copy_from_slice(&self.flags());
        let highest = self.power.max_level_vddc.ok_or(Error::Levels)?;
        self.voltages.write(&mut table, highest);

        let initial = self.initial()?;
        let acpi = self.acpi(&initial)?;
        let initial_state = state(STATE_ON_BATTERY, &[initial.bytes()]);
        for (at, bytes) in [
            (layout::INITIAL_STATE, &initial_state),
            (layout::ACPI_STATE, &state(0, &[acpi.bytes()])),
            (layout::ULV_STATE, &initial_state),
            (layout::DRIVER_STATE, &initial_state),
        ] {
            table.0[at..at + bytes.len()].copy_from_slice(bytes);
        }
        Ok(table)
    }
}

/// Each level's activity thresholds: when its load is above the one half it
/// steps up, below the other down. The lowest never steps down and the top
/// never up.
fn activity_thresholds(levels: &[Level<Millivolts>], period: u32, top_period: u32) -> Vec<u32> {
    let up = |word: u32| word & FIELD_MAX;
    let mut out = alloc::vec![0u32; levels.len()];
    if levels.len() < 2 {
        if let Some(only) = out.first_mut() {
            *only = FIELD_MAX;
        }
        return out;
    }
    let steps = levels.len() - 1;
    for i in 0..steps {
        // Fifths of the range, one for each level the hardware has.
        let rank = u32::try_from(i).unwrap_or(0) + 1;
        let middle = (50 / 5) * 100 * rank;
        let (low, high) =
            thresholds(middle, levels[i + 1].engine.0, levels[i].engine.0).unwrap_or((
                rank * THRESHOLD_STEP + 50 * HYSTERESIS,
                rank * THRESHOLD_STEP - 50 * HYSTERESIS,
            ));
        let scale = |t: u32, p: u32| u32::try_from(u64::from(t) * u64::from(p) / 20_000);
        let low = scale(low, period).unwrap_or(FIELD_MAX);
        out[i] = (out[i] & !FIELD_MAX) | up(low);
        let top = if i + 1 == steps { top_period } else { period };
        let high = scale(high, top).unwrap_or(FIELD_MAX);
        out[i + 1] = FIELD_MAX | (high << 16);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::si::powerplay::Clock10Khz;

    #[test]
    fn the_timers_are_the_machines_for_a_27_mhz_clock() {
        // The D700s' sample registers: 0x6978, and 0x4a4cb for the top level.
        let (p, u) = timer(ACTIVITY, 2_700);
        assert_eq!(p | (u << 16), 0x6978);
        let (p, u) = timer(ACTIVITY_TOP, 2_700);
        assert_eq!(p | (u << 16), 0x0004_a4cb);
    }

    #[test]
    fn the_d700s_performance_thresholds_are_the_machines() {
        let level = |engine| Level {
            engine: Clock10Khz(engine),
            memory: Clock10Khz(137_000),
            vddc: Millivolts(893),
            vddci: Millivolts(800),
            pcie_gen: 2,
        };
        let levels = [30_000, 45_000, 65_000, 85_000].map(level);
        let (sample, top) = (timer(ACTIVITY, 2_700), timer(ACTIVITY_TOP, 2_700));
        // The activity words of its first four-level switch.
        assert_eq!(
            activity_thresholds(&levels, sample.0, top.0),
            [0x0000_09ca, 0x04c5_0fe4, 0x0935_148f, 0x158b_ffff]
        );
    }

    /// Clock pin registers as given; a write fails the test.
    struct Pins(u32, u32);

    impl Window for Pins {
        fn read32(&self, offset: usize) -> u32 {
            match offset {
                o if o == CLOCK_PINS * 4 => self.0,
                o if o == CLOCK_PINS_2 * 4 => self.1,
                o => panic!("read {o:#x}"),
            }
        }
        fn write32(&self, offset: usize, _: u32) {
            panic!("wrote {offset:#x}");
        }
    }

    #[test]
    fn the_timer_clock_follows_the_clock_pins() {
        assert_eq!(timer_clock(&Pins(0, 0), 2_700), 2_700);
        assert_eq!(timer_clock(&Pins(REFERENCE_DIVIDED, 0), 2_700), 675);
        // The PCI Express clock wins over the divider.
        let pcie = Pins(REFERENCE_DIVIDED, REFERENCE_IS_PCIE);
        assert_eq!(timer_clock(&pcie, 2_700), 1_000);
    }

    #[test]
    fn thresholds_are_refused_for_a_falling_clock() {
        assert_eq!(thresholds(1_000, 100, 200), None);
        assert_eq!(thresholds(1_000, 100, 0), None);
    }

    #[test]
    fn a_single_level_never_leaves_itself() {
        let level = Level {
            engine: Clock10Khz(30_000),
            memory: Clock10Khz(15_000),
            vddc: Millivolts(800),
            vddci: Millivolts(800),
            pcie_gen: 0,
        };
        assert_eq!(activity_thresholds(&[level], 1, 1), [FIELD_MAX]);
    }
}
