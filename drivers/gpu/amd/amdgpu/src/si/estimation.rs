// SPDX-License-Identifier: MIT
// Copyright 2012 Advanced Micro Devices, Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The tables the controller estimates the GPU's power and temperature from:
//! the thermal estimation filter's constants, and the activity-based power
//! estimate's configuration with its leakage lookup (leakage power at each of
//! 16 temperatures and 32 core voltages).
//!
//! The constants are the reference's for Tahiti XT (`1002:6798`, the D700);
//! the die's leakage current is the video BIOS's.

use alloc::vec::Vec;

use super::fixed::Fixed;
use super::powerplay::PowerPlay;
use super::voltage::Millivolts;
use crate::regs::Window;

/// The register that sets the power estimate's averaging window (dword
/// index), and its window field.
const ACTIVITY_CONTROL: usize = 0x22e;
const WINDOW: u32 = 0x00ff_ffff;
/// The window the Tahiti constants ask: 27027 clocks, once.
const TAHITI_WINDOW: u32 = (1 << 16) | 27_027;

/// The soft register for the timer clock's ticks per microsecond.
pub const SOFT_TICKS_PER_US: u32 = 0xa8;

/// The configuration table's bytes: the leakage lookup, then its settings.
pub const CONFIGURATION: usize = 1064;
const TEMPERATURES: usize = 16;
const VOLTAGES: usize = 32;
const LOOKUP: usize = TEMPERATURES * VOLTAGES * 2;
/// The lookup's lowest temperature and step, in degrees.
const FIRST_TEMPERATURE: u32 = 60;
const TEMPERATURE_STEP: u32 = 4;
/// The share, in percent, below the lowest leakage voltage that the lookup
/// reaches.
const VOLTAGE_MARGIN_PERCENT: u32 = 12;

/// The leakage coefficients (hundred-millionths, but the last in degrees).
const AV: i32 = 4_521_550;
const BV: i32 = 309_631_529;
const T_SLOPE: i32 = -1_270_850;
const T_INTERCEPT: i32 = 4_513_710;
const T_REFERENCE: i32 = 40;
/// Their scale.
const SCALE: i64 = 100_000_000;

const LONG_TERM_AVERAGE_WINDOW: u32 = 6;
const LONG_TERM_AVERAGE_TRUNCATE: u8 = 0;
const SHIFT_N: u8 = 4;
const OPERATING_TEMPERATURE: u8 = 95;
const CALCULATION_REPEATS: u32 = 2;
const POWER_GATED_LEAKAGE_SCALE: u8 = 12;
/// The load line's fraction bits.
const LOAD_LINE_SHIFT: u32 = 12;

/// The thermal estimation table's bytes.
pub const THERMAL: usize = 204;
const STAGES: usize = 5;
const ZONES: usize = 16;

/// The thermal estimation constants for the D700.
struct Thermal {
    tau: [u32; STAGES],
    resistance: [u32; STAGES],
    stages: u32,
    start_temperature: u32,
    max_temperature: u32,
    window: u8,
    temperature_source: u8,
    mode: u8,
    limits: &'static [u8],
    zone_tau: [u32; ZONES],
    zone_resistance: [u32; ZONES],
    threshold: u32,
}

const TAHITI_XT: Thermal = Thermal {
    tau: [1_159_409, 0, 0, 0, 0],
    resistance: [777, 0, 0, 0, 0],
    stages: 2,
    start_temperature: 54_000,
    max_temperature: 127_000,
    window: 25,
    temperature_source: 2,
    mode: 10,
    limits: &[27, 31, 35, 39, 43, 47, 54, 61, 67, 74, 81, 88, 95],
    zone_tau: [
        240_888_759,
        221_057_860,
        235_370_597,
        162_287_531,
        158_510_299,
        131_423_027,
        116_673_180,
        103_067_515,
        87_941_937,
        76_209_048,
        68_209_175,
        64_090_048,
        58_301_890,
        0,
        0,
        0,
    ],
    zone_resistance: [
        12_024, 11_189, 11_451, 8_411, 7_939, 6_666, 5_681, 4_905, 4_241, 3_720, 3_354, 3_122,
        2_890, 0, 0, 0,
    ],
    threshold: 85,
};

/// Why a table cannot be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No leakage rows or limits, or voltages that make no range.
    Leakage,
    /// The window register or the timer clock is zero.
    Window,
}

fn put32(out: &mut [u8], at: usize, value: u32) {
    out[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

/// The thermal estimation table.
#[must_use]
pub fn thermal_table() -> Vec<u8> {
    let t = &TAHITI_XT;
    let mut out = alloc::vec![0u8; THERMAL];
    let zones = t.limits.len();
    // With temperature zones, the last filter stage is theirs.
    let stages = (t.stages as usize).min(STAGES) - usize::from(zones > 0);
    for i in 0..stages {
        put32(&mut out, 4 * i, t.tau[i]);
        put32(&mut out, 20 + 4 * i, t.resistance[i]);
    }
    put32(&mut out, 40, t.stages);
    put32(&mut out, 44, t.start_temperature);
    put32(&mut out, 48, t.max_temperature);
    out[52] = t.window;
    // At most 16.
    out[53] = zones.to_le_bytes()[0];
    out[54] = t.temperature_source;
    out[55] = t.mode;
    out[56..56 + zones].copy_from_slice(t.limits);
    for i in 0..zones {
        put32(&mut out, 72 + 4 * i, t.zone_tau[i]);
        put32(&mut out, 136 + 4 * i, t.zone_resistance[i]);
    }
    put32(&mut out, 200, t.threshold);
    out
}

/// Sets the power estimate's averaging window and gives its length in
/// microseconds of the timer clock (10 kHz units). Writes hardware.
///
/// # Errors
///
/// [`Error::Window`].
pub fn set_window(registers: &dyn Window, timer_clock: u32) -> Result<u32, Error> {
    let at = ACTIVITY_CONTROL * 4;
    let value = (registers.read32(at) & !WINDOW) | TAHITI_WINDOW;
    registers.write32(at, value);
    let field = registers.read32(at) & WINDOW;
    (field >> 16)
        .checked_mul(field & 0xffff)
        .and_then(|clocks| clocks.checked_mul(100))
        .and_then(|clocks| clocks.checked_div(timer_clock))
        .filter(|us| *us != 0)
        .ok_or(Error::Window)
}

/// The leakage power at `voltage` (mV) and `temperature` (thousandths of a
/// degree) for a die of `current` leakage current (hundredths).
fn leakage(voltage: u16, temperature: i32, current: u32) -> u32 {
    let current = Fixed::ratio(i32::try_from(current).unwrap_or(i32::MAX), 100);
    let vddc = Fixed::ratio(i32::from(voltage), 1000);
    let temperature = Fixed::ratio(temperature, 1000);
    let t_slope = Fixed::ratio(T_SLOPE, SCALE);
    let t_intercept = Fixed::ratio(T_INTERCEPT, SCALE);
    let av = Fixed::ratio(AV, SCALE);
    let bv = Fixed::ratio(BV, SCALE);

    let exponent = t_slope.times(vddc).plus(t_intercept);
    let kt = exponent
        .times(temperature)
        .exp()
        .over(exponent.times(Fixed::whole(T_REFERENCE)).exp());
    let kv = av.times(bv.times(vddc).exp());
    let watts = current.times(kt).times(kv).times(vddc);
    // In milliwatts, rounded down; the reference's answer is 32 bits.
    u32::try_from(Fixed(watts.0.wrapping_mul(1000)).floor()).unwrap_or(0)
}

/// The power estimate's configuration table, for the board's leakage rows
/// and limits, with the averaging window's length from [`set_window`].
///
/// # Errors
///
/// [`Error::Leakage`].
pub fn configuration_table(
    power: &PowerPlay<Millivolts>,
    window_us: u32,
) -> Result<Vec<u8>, Error> {
    let limits = power.limits.ok_or(Error::Leakage)?;
    let voltages = power.cac_leakage.iter().map(|r| u32::from(r.voltage.0));
    let top = voltages.clone().max().ok_or(Error::Leakage)?;
    let bottom = voltages.min().ok_or(Error::Leakage)?;
    let bottom = bottom * (100 - VOLTAGE_MARGIN_PERCENT) / 100;
    if bottom == 0 || bottom > top {
        return Err(Error::Leakage);
    }
    let steps = u32::try_from(VOLTAGES).unwrap_or(32);
    let step = (top - bottom).div_ceil(steps);
    // The lowest voltage the 32 steps reach from the top.
    let bottom = top.checked_sub(step * (steps - 1)).ok_or(Error::Leakage)?;

    let mut out = alloc::vec![0u8; CONFIGURATION];
    for i in 0..TEMPERATURES {
        let temperature =
            1000 * (FIRST_TEMPERATURE + TEMPERATURE_STEP * u32::try_from(i).unwrap_or(0));
        let temperature = i32::try_from(temperature).map_err(|_| Error::Leakage)?;
        for j in 0..steps {
            let voltage = u16::try_from(top - step * j).map_err(|_| Error::Leakage)?;
            let quarter = leakage(voltage, temperature, limits.cac_leakage) / 4;
            let value = u16::try_from(quarter).unwrap_or(u16::MAX);
            // The lowest voltage first.
            let column = VOLTAGES - 1 - j as usize;
            let at = 2 * (VOLTAGES * i + column);
            out[at..at + 2].copy_from_slice(&value.to_be_bytes());
        }
    }
    put32(&mut out, LOOKUP, bottom);
    put32(&mut out, LOOKUP + 4, step);
    put32(&mut out, LOOKUP + 8, window_us);
    let load_line = (u32::from(limits.load_line_slope) << LOAD_LINE_SHIFT) / 100;
    put32(&mut out, LOOKUP + 12, load_line);
    put32(&mut out, LOOKUP + 16, CALCULATION_REPEATS);
    put32(&mut out, LOOKUP + 20, LONG_TERM_AVERAGE_WINDOW);
    // No fixed activity power.
    out[LOOKUP + 28] = LONG_TERM_AVERAGE_TRUNCATE;
    out[LOOKUP + 29] = SHIFT_N;
    out[LOOKUP + 30] = POWER_GATED_LEAKAGE_SCALE;
    out[LOOKUP + 31] = OPERATING_TEMPERATURE;
    put32(&mut out, LOOKUP + 32, FIRST_TEMPERATURE);
    put32(&mut out, LOOKUP + 36, TEMPERATURE_STEP);
    Ok(out)
}
