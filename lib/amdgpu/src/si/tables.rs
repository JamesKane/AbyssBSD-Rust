// SPDX-License-Identifier: MIT
// Copyright 2012 Advanced Micro Devices, Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The tables the GPU's system management controller runs from (stage S2c).
//! So far: how voltages are written in them, the power limits, and each
//! level's power containment values.
//!
//! The layouts are `sislands_smc.h`'s, packed and big-endian. Their offsets
//! are the C compiler's own, printed from that header ([`layout`]).
//!
//! Left out, since the D700 has none of them or nothing here asks for it:
//! serial regulator control, regulator phase shedding, raising the power limit
//! above the video BIOS's (overdrive) and the platform power manager.

use alloc::vec::Vec;

use super::powerplay::{Clock10Khz, Level, PowerPlay};
use super::voltage::Millivolts;
use super::voltage_objects::{self, PinTable, Rail, VoltageObjects};

/// Sizes and byte offsets, from `sislands_smc.h` compiled.
pub mod layout {
    pub const STATE_TABLE: usize = 3012;
    pub const LEVEL: usize = 148;
    /// In a level.
    pub const LEVEL_VDDC: usize = 84;
    pub const LEVEL_MVDD: usize = 88;
    pub const LEVEL_VDDCI: usize = 92;
    pub const LEVEL_STD_VDDC: usize = 96;
    pub const LEVEL_DPM2: usize = 132;
    /// In a level's power containment part.
    pub const DPM2_MAX_PS: usize = 0;
    pub const DPM2_NEAR_TDP_DEC: usize = 5;
    pub const DPM2_ABOVE_SAFE_INC: usize = 6;
    pub const DPM2_BELOW_SAFE_INC: usize = 7;
    pub const DPM2_EFFICIENCY: usize = 10;
    /// In the state table.
    pub const MAX_VDDC_INDEX: usize = 2;
    pub const LOW_PINS: usize = 4;
    pub const PIN_MASKS: usize = 132;
    pub const POWER_LIMITS: usize = 164;
    pub const INITIAL_STATE: usize = 184;
    pub const ACPI_STATE: usize = 336;
    pub const ULV_STATE: usize = 488;
    pub const DRIVER_STATE: usize = 640;
    /// The driver state's levels, after its four bytes of header.
    pub const DRIVER_LEVELS: usize = 644;
}

/// The most steps a voltage has in the state table.
pub const MAX_STEPS: usize = 32;
/// The state table's places for the pin masks.
const MASK_VDDC: usize = 0;
const MASK_MVDD: usize = 1;
const MASK_VDDCI: usize = 2;
/// A memory clock at or below this (10 kHz) takes the memory's low voltage.
const MEMORY_VOLTAGE_SPLIT: u32 = 30_000;
/// The platform capability: the leakage table's rows go with the rows of the
/// core-voltage-by-engine-clock table, found by voltage.
const CAP_CAC_BY_VOLTAGE: u32 = 0x0004_0000;

/// Containment: the most clock pulses the controller may skip, of this many.
const MAX_PULSE_SKIP: u64 = 256;
/// The share of the level below a level's clock may be skipped down to, in
/// percent (the second level may go all the way down to the first).
const MAX_SKIP_PERCENT: u32 = 99;
const NEAR_TDP_DEC: u8 = 10;
const ABOVE_SAFE_INC: u8 = 5;
const BELOW_SAFE_INC: u8 = 20;
/// Added to a level's power efficiency ratio, in tenths of a percent.
const EFFICIENCY_MARGIN: u64 = 10;
/// The safe power limit as a percentage of the near one.
const SAFE_LIMIT_PERCENT: u32 = 80;

/// Why a table cannot be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The video BIOS's voltage objects are not sound.
    Objects(voltage_objects::Error),
    /// A voltage this code needs is not set through pins, or has no steps,
    /// or more than the table holds (the reference trims those).
    Control(Rail),
    /// No step reaches this voltage.
    NoStep(Rail, Millivolts),
    /// The levels are not in rising order of engine clock, or one is zero.
    Levels,
    /// The video BIOS has no power limits, or ones that make no sense.
    Limits,
}

/// A voltage as a table writes it: a value and the pin step that gives it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoltageValue {
    pub millivolts: u16,
    pub index: u8,
}

impl VoltageValue {
    /// The four bytes: the value (big-endian), the step and the phase setting
    /// (0 without phase shedding).
    #[must_use]
    pub fn bytes(self) -> [u8; 4] {
        let [high, low] = self.millivolts.to_be_bytes();
        [high, low, self.index, 0]
    }
}

/// A level's four voltages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LevelVoltages {
    pub core: VoltageValue,
    /// The voltage the controller's power estimate assumes for `core`.
    pub standard: VoltageValue,
    pub interface: VoltageValue,
    pub memory: VoltageValue,
}

/// How the GPU's three voltages are set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoltageTables {
    pub core: PinTable,
    pub interface: PinTable,
    pub memory: PinTable,
}

/// The first of a table's steps that reaches `voltage`.
fn step(table: &PinTable, rail: Rail, voltage: Millivolts) -> Result<VoltageValue, Error> {
    (0u8..)
        .zip(&table.settings)
        .find(|(_, s)| voltage <= s.level)
        .map(|(index, s)| VoltageValue {
            millivolts: s.level.0,
            index,
        })
        .ok_or(Error::NoStep(rail, voltage))
}

impl VoltageTables {
    /// The video BIOS's pin tables.
    ///
    /// # Errors
    ///
    /// [`Error`] unless all three voltages are set through pins.
    pub fn read(objects: &VoltageObjects<'_>) -> Result<Self, Error> {
        let table = |rail| {
            objects
                .gpio(rail)
                .map_err(Error::Objects)?
                .filter(|t| (1..=MAX_STEPS).contains(&t.settings.len()))
                .ok_or(Error::Control(rail))
        };
        Ok(Self {
            core: table(Rail::Vddc)?,
            interface: table(Rail::Vddci)?,
            memory: table(Rail::Mvddc)?,
        })
    }

    /// Writes the state table's pin values and masks, and the step of the
    /// highest core voltage any level of the video BIOS asks for.
    pub fn write(&self, state_table: &mut StateTable, highest: Millivolts) {
        let mut pins = [0u32; MAX_STEPS];
        for (table, mask) in [
            (&self.core, MASK_VDDC),
            (&self.interface, MASK_VDDCI),
            (&self.memory, MASK_MVDD),
        ] {
            // The three share each row.
            for (row, setting) in pins.iter_mut().zip(&table.settings) {
                *row |= setting.pins;
            }
            state_table.put32(layout::PIN_MASKS + 4 * mask, table.mask);
        }
        for (i, row) in pins.iter().enumerate() {
            state_table.put32(layout::LOW_PINS + 4 * i, *row);
        }
        if let Some((index, _)) = (0u8..)
            .zip(&self.core.settings)
            .find(|(_, s)| highest <= s.level)
        {
            state_table.0[layout::MAX_VDDC_INDEX] = index;
        }
    }

    /// The core voltage's first step at or above `voltage`.
    ///
    /// # Errors
    ///
    /// [`Error::NoStep`].
    pub fn core_value(&self, voltage: Millivolts) -> Result<VoltageValue, Error> {
        step(&self.core, Rail::Vddc, voltage)
    }

    /// The memory voltage's first step at or above `voltage`.
    ///
    /// # Errors
    ///
    /// [`Error::NoStep`].
    pub fn memory_value(&self, voltage: Millivolts) -> Result<VoltageValue, Error> {
        step(&self.memory, Rail::Mvddc, voltage)
    }

    /// A level's voltages.
    ///
    /// # Errors
    ///
    /// [`Error::NoStep`].
    pub fn level(
        &self,
        power: &PowerPlay<Millivolts>,
        level: &Level<Millivolts>,
    ) -> Result<LevelVoltages, Error> {
        let core = step(&self.core, Rail::Vddc, level.vddc)?;
        let memory = if level.memory <= Clock10Khz(MEMORY_VOLTAGE_SPLIT) {
            0
        } else {
            self.memory.settings.len() - 1
        };
        Ok(LevelVoltages {
            core,
            standard: VoltageValue {
                millivolts: standard_voltage(power, core).0,
                index: core.index,
            },
            interface: step(&self.interface, Rail::Vddci, level.vddci)?,
            memory: VoltageValue {
                millivolts: self.memory.settings[memory].level.0,
                // Within 32 steps.
                index: u8::try_from(memory).unwrap_or(0),
            },
        })
    }
}

/// The voltage the controller's power estimate takes for `core`: the leakage
/// table's, for the row of the core-voltage table that matches it. A voltage
/// with no row of its own takes the first row above it. So the D700's 881 mV
/// level, whose rows say 880, takes the 893 mV row's.
pub fn standard_voltage(power: &PowerPlay<Millivolts>, core: VoltageValue) -> Millivolts {
    let value = Millivolts(core.millivolts);
    let leakage = &power.cac_leakage;
    if leakage.is_empty() {
        return value;
    }
    if power.platform_caps & CAP_CAC_BY_VOLTAGE == 0 {
        return leakage
            .get(usize::from(core.index))
            .map_or(value, |row| row.voltage);
    }
    let rows = &power.vddc_on_engine;
    rows.iter()
        .position(|r| r.voltage == value)
        .or_else(|| rows.iter().position(|r| value <= r.voltage))
        .and_then(|i| leakage.get(i).or(leakage.last()))
        .map_or(value, |row| row.voltage)
}

/// The three power limits the controller is given, in milliwatts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerLimits {
    pub limit: u32,
    pub near_limit: u32,
    pub safe_limit: u32,
}

impl PowerLimits {
    /// The video BIOS's limits, as they are.
    ///
    /// # Errors
    ///
    /// [`Error::Limits`] without them, or with a near limit of 0 or above the
    /// limit.
    pub fn read(power: &PowerPlay<Millivolts>) -> Result<Self, Error> {
        let l = power.limits.ok_or(Error::Limits)?;
        if l.near_tdp == 0 || l.near_tdp > l.tdp {
            return Err(Error::Limits);
        }
        let milliwatts = |watts: u32| watts.checked_mul(1000).ok_or(Error::Limits);
        Ok(Self {
            limit: milliwatts(l.tdp)?,
            near_limit: milliwatts(l.near_tdp)?,
            safe_limit: milliwatts(
                l.near_tdp
                    .checked_mul(SAFE_LIMIT_PERCENT)
                    .ok_or(Error::Limits)?
                    / 100,
            )?,
        })
    }

    /// Writes them into the state table.
    pub fn write(&self, state_table: &mut StateTable) {
        for (i, v) in [self.limit, self.near_limit, self.safe_limit]
            .into_iter()
            .enumerate()
        {
            state_table.put32(layout::POWER_LIMITS + 4 * i, v);
        }
    }
}

/// A level's power containment values: how far the controller may skip clock
/// pulses to stay in its power limit, and how much more power the level takes
/// than the one below.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Containment {
    /// The most pulses skipped, of 256.
    pub max_pulse_skip: u8,
    pub near_tdp_dec: u8,
    pub above_safe_inc: u8,
    pub below_safe_inc: u8,
    /// The power ratio to the level below, in 1024ths.
    pub efficiency: u16,
}

/// The ratio of the power at `current` volts to that at `previous`, in
/// 1024ths, with the margin; 0 if it cannot be said.
fn efficiency_ratio(previous: u16, current: u16) -> u16 {
    if previous == 0 || current == 0 {
        return 0;
    }
    let (p, c) = (u64::from(previous), u64::from(current));
    let n = 1024 * c * c * (1000 + EFFICIENCY_MARGIN) / 1000;
    u16::try_from(n / (p * p)).unwrap_or(0)
}

/// Each level's containment values; the first level's are all zero.
///
/// # Errors
///
/// [`Error::Levels`] for no levels, a falling or zero engine clock, or a
/// [`Error::NoStep`] voltage.
pub fn containment(
    voltages: &VoltageTables,
    power: &PowerPlay<Millivolts>,
    levels: &[Level<Millivolts>],
) -> Result<Vec<Containment>, Error> {
    let first = levels.first().ok_or(Error::Levels)?.engine.0;
    let standard: Vec<u16> = levels
        .iter()
        .map(|l| Ok(voltages.level(power, l)?.standard.millivolts))
        .collect::<Result<_, Error>>()?;
    let mut out = alloc::vec![Containment::default()];
    for i in 1..levels.len() {
        let (below, clock) = (levels[i - 1].engine.0, levels[i].engine.0);
        if below > clock {
            return Err(Error::Levels);
        }
        let lowest = if below == clock {
            clock
        } else if i == 1 {
            below
        } else {
            u32::try_from(u64::from(below) * u64::from(MAX_SKIP_PERCENT) / 100)
                .map_err(|_| Error::Levels)?
        }
        .max(first);
        if lowest == 0 || lowest > clock {
            return Err(Error::Levels);
        }
        let skip = MAX_PULSE_SKIP * u64::from(clock - lowest) / u64::from(clock);
        out.push(Containment {
            // The field is a byte, as the reference's is.
            max_pulse_skip: skip.to_le_bytes()[0],
            near_tdp_dec: NEAR_TDP_DEC,
            above_safe_inc: ABOVE_SAFE_INC,
            below_safe_inc: BELOW_SAFE_INC,
            efficiency: efficiency_ratio(standard[i - 1], standard[i]),
        });
    }
    Ok(out)
}

/// The state table's image, as it will be copied to the controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateTable(pub Vec<u8>);

impl Default for StateTable {
    fn default() -> Self {
        Self(alloc::vec![0; layout::STATE_TABLE])
    }
}

impl StateTable {
    fn put32(&mut self, at: usize, value: u32) {
        self.0[at..at + 4].copy_from_slice(&value.to_be_bytes());
    }
}

/// Writes a level's voltages and containment values into the 148 bytes of a
/// level.
pub fn write_level(
    level: &mut [u8; layout::LEVEL],
    voltages: &LevelVoltages,
    containment: &Containment,
) {
    for (at, v) in [
        (layout::LEVEL_VDDC, voltages.core),
        (layout::LEVEL_MVDD, voltages.memory),
        (layout::LEVEL_VDDCI, voltages.interface),
        (layout::LEVEL_STD_VDDC, voltages.standard),
    ] {
        level[at..at + 4].copy_from_slice(&v.bytes());
    }
    let dpm2 = &mut level[layout::LEVEL_DPM2..];
    dpm2[layout::DPM2_MAX_PS] = containment.max_pulse_skip;
    dpm2[layout::DPM2_NEAR_TDP_DEC] = containment.near_tdp_dec;
    dpm2[layout::DPM2_ABOVE_SAFE_INC] = containment.above_safe_inc;
    dpm2[layout::DPM2_BELOW_SAFE_INC] = containment.below_safe_inc;
    dpm2[layout::DPM2_EFFICIENCY..layout::DPM2_EFFICIENCY + 2]
        .copy_from_slice(&containment.efficiency.to_be_bytes());
}

#[cfg(test)]
#[path = "tables_tests.rs"]
mod tests;
