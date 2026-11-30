// SPDX-License-Identifier: MIT
// Copyright 2011 Advanced Micro Devices, Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright 2021 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! What power management decides, with no hardware: which of the video BIOS's
//! power states to run, what its levels become, and whether the controller
//! may use all of them. [`plan`] is a pure function of what it is told, so
//! whatever is true when it is first asked is applied then. A power limit the
//! Mac's controller raised before the GPU's driver loaded is one such thing
//! (the fork's `e90c912900`).
//!
//! The reference is `drm-kmod` with the fork's changes for the Mac Pro:
//! - no display-clock voltage floor (`3aadfdfe05`). The reference's floor used
//!   the video BIOS's default display clock, never the one in use, and raised
//!   every level of both D700s to 900 mV or more;
//! - while the machine's power limit is on, the thermal state is asked for
//!   and only its lowest level allowed (`6730343fad`). The D700's BIOS has no
//!   thermal state, so this lands on its 300 MHz battery state.
//!
//! Other differences:
//! - the rules for running on battery are left out (the machine has none);
//! - so are video decoding and encoding clocks (stage S5);
//! - when the displays' state is not known, memory clock switching is off;
//!   the reference always knows it.

use alloc::vec::Vec;

use super::powerplay::{
    CLASS_ACPI, CLASS_THERMAL, CLASS_UI_BATTERY, CLASS_UI_MASK, CLASS_UI_PERFORMANCE, Dependency,
    Level, PowerPlay, SINGLE_DISPLAY_ONLY, State,
};
use super::voltage::Millivolts;

/// A memory clock above this many times the engine clock raises the engine's.
const MEMORY_TO_ENGINE_RATIO: u32 = 4;
/// An engine clock this far above the memory clock (10 kHz) raises the
/// memory's.
const ENGINE_OVER_MEMORY: u32 = 15_000;
/// The most the core and memory-interface voltages may differ, in mV.
const VOLTAGE_GAP: u16 = 200;
/// A vertical blank shorter than this (in microseconds) is too short to
/// change the speed of `GDDR5` memory in without disturbing the picture.
const SHORTEST_BLANK_US: u32 = 450;

/// What the GPU's displays are doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Displays {
    /// None is scanning out.
    Off,
    /// This many are, the first with this vertical blank.
    On { count: u32, blank_us: u32 },
    /// Nobody has looked: assume the memory clock must not change.
    Unknown,
}

impl Displays {
    /// Whether the memory clock must stay as it is.
    fn memory_switching_off(self) -> bool {
        match self {
            Self::Off => false,
            Self::On { count, blank_us } => count > 1 || blank_us < SHORTEST_BLANK_US,
            Self::Unknown => true,
        }
    }
}

/// Why the GPU should hold back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Heat {
    /// The Mac's system management controller has its power limit on
    /// (`asmc`'s `platform_limit()`).
    pub platform_limit: bool,
    /// The GPU's own temperature is past its trip point.
    pub gpu_too_hot: bool,
}

impl Heat {
    fn any(self) -> bool {
        self.platform_limit || self.gpu_too_hot
    }
}

/// The pin tables' voltages, lowest first.
#[derive(Clone, Copy, Debug)]
pub struct VoltageSteps<'a> {
    pub core: &'a [Millivolts],
    /// The memory interface's, where it is set through pins.
    pub interface: &'a [Millivolts],
}

/// What to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The index of the state in the table.
    pub state: usize,
    /// Its levels, adjusted.
    pub levels: Vec<Level<Millivolts>>,
    /// Whether only the lowest level is allowed.
    pub low_only: bool,
}

/// Why nothing can be planned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No state fits.
    NoState,
    /// The table has no performance state to take the limits from.
    NoLimits,
}

/// What the table may be asked for, in the order each falls back.
#[derive(Clone, Copy)]
enum Wanted {
    Thermal,
    Acpi,
    Battery,
    Performance,
}

/// The state to run: the performance state, or, hot, the thermal state, else
/// the ACPI state, else the battery state, else the performance state again.
fn pick(states: &[State<Millivolts>], hot: bool, one_display: bool) -> Option<usize> {
    let mut wanted = if hot {
        Wanted::Thermal
    } else {
        Wanted::Performance
    };
    loop {
        let fits = |s: &State<Millivolts>| {
            let kind = |k| {
                s.class & CLASS_UI_MASK == k && (s.caps & SINGLE_DISPLAY_ONLY == 0 || one_display)
            };
            !s.levels.is_empty()
                && match wanted {
                    Wanted::Thermal => s.class & CLASS_THERMAL != 0,
                    Wanted::Acpi => s.class & CLASS_ACPI != 0,
                    Wanted::Battery => kind(CLASS_UI_BATTERY),
                    Wanted::Performance => kind(CLASS_UI_PERFORMANCE),
                }
        };
        if let Some(i) = states.iter().position(fits) {
            return Some(i);
        }
        wanted = match wanted {
            Wanted::Thermal => Wanted::Acpi,
            Wanted::Acpi => Wanted::Battery,
            Wanted::Battery => Wanted::Performance,
            Wanted::Performance => return None,
        };
    }
}

/// The limits on mains power: the last level of the performance state.
fn limits(table: &PowerPlay<Millivolts>) -> Option<Level<Millivolts>> {
    table
        .states
        .iter()
        .rfind(|s| s.class & CLASS_UI_MASK == CLASS_UI_PERFORMANCE)
        .and_then(|s| s.levels.last().copied())
}

/// The first step that reaches `voltage`, else the highest.
fn step_for(steps: &[Millivolts], voltage: Millivolts) -> Option<Millivolts> {
    steps
        .iter()
        .find(|s| voltage <= **s)
        .or(steps.last())
        .copied()
}

/// A `voltage` short of what the table's first row at or above `clock` asks
/// becomes what it asks, or `most` if that is less (which can lower it, as in
/// the reference). A clock above every row gets at least `most`.
fn at_least(
    rows: &[Dependency<Millivolts>],
    clock: u32,
    most: Millivolts,
    voltage: &mut Millivolts,
) {
    if rows.is_empty() {
        return;
    }
    match rows.iter().find(|r| clock <= r.clock.0) {
        Some(r) => {
            if *voltage < r.voltage {
                *voltage = r.voltage.min(most);
            }
        }
        None => *voltage = (*voltage).max(most),
    }
}

/// The highest clock a table has a row for.
fn top_clock(rows: &[Dependency<Millivolts>]) -> Option<u32> {
    rows.iter().map(|r| r.clock.0).max().filter(|c| *c != 0)
}

/// The adjustment rules, on a state's levels.
fn adjust(
    levels: &mut [Level<Millivolts>],
    table: &PowerPlay<Millivolts>,
    steps: VoltageSteps<'_>,
    most: Level<Millivolts>,
    displays: Displays,
) {
    let Some(top) = levels.len().checked_sub(1) else {
        return;
    };
    // No level's core voltage above the next one's.
    for i in (0..top).rev() {
        levels[i].vddc = levels[i].vddc.min(levels[i + 1].vddc);
    }
    // No clock past what the voltage tables cover.
    for l in levels.iter_mut() {
        if let Some(c) = top_clock(&table.vddc_on_engine) {
            l.engine.0 = l.engine.0.min(c);
        }
        for rows in [&table.vddci_on_memory, &table.vddc_on_memory] {
            if let Some(c) = top_clock(rows) {
                l.memory.0 = l.memory.0.min(c);
            }
        }
    }
    // With the memory clock fixed, every level runs at the top one's. Either
    // way no level is below the one before it.
    if displays.memory_switching_off() {
        let high = levels[top];
        levels[0].memory = high.memory;
        levels[0].vddci = high.vddci;
        let memory = levels.iter().map(|l| l.memory).max().unwrap_or(high.memory);
        let interface = levels[0].vddci;
        for l in levels.iter_mut() {
            l.memory = memory;
            l.vddci = interface;
        }
    }
    for i in 1..levels.len() {
        let below = levels[i - 1];
        let l = &mut levels[i];
        l.engine = l.engine.max(below.engine);
        l.vddc = l.vddc.max(below.vddc);
        l.memory = l.memory.max(below.memory);
        l.vddci = l.vddci.max(below.vddci);
    }
    for l in levels.iter_mut() {
        // Clocks too far apart drag the lower one up.
        let (engine, memory) = (l.engine.0, l.memory.0);
        if engine != 0 && memory != 0 {
            if memory > engine {
                if memory.div_ceil(engine) > MEMORY_TO_ENGINE_RATIO {
                    l.engine.0 = memory.div_ceil(MEMORY_TO_ENGINE_RATIO).min(most.engine.0);
                }
            } else if engine - memory > ENGINE_OVER_MEMORY {
                l.memory.0 = (engine - ENGINE_OVER_MEMORY).min(most.memory.0);
            }
        }
        // The voltages each clock needs. (Here the reference also applies a
        // floor from the display clock: see the module's note.)
        at_least(&table.vddc_on_engine, l.engine.0, most.vddc, &mut l.vddc);
        at_least(&table.vddci_on_memory, l.memory.0, most.vddci, &mut l.vddci);
        at_least(&table.vddc_on_memory, l.memory.0, most.vddc, &mut l.vddc);
    }
    // The two voltages stay within the gap of each other.
    for l in levels.iter_mut() {
        let (core, interface) = (l.vddc.0, l.vddci.0);
        if core == 0 || interface == 0 || core.abs_diff(interface) <= VOLTAGE_GAP {
            continue;
        }
        if core > interface {
            if let Some(v) = step_for(steps.interface, Millivolts(core - VOLTAGE_GAP)) {
                l.vddci = v.min(most.vddci);
            }
        } else if let Some(v) = step_for(steps.core, Millivolts(interface - VOLTAGE_GAP)) {
            l.vddc = v.min(most.vddc);
        }
    }
}

/// What to run now.
///
/// # Errors
///
/// [`Error`].
pub fn plan(
    table: &PowerPlay<Millivolts>,
    steps: VoltageSteps<'_>,
    displays: Displays,
    heat: Heat,
) -> Result<Plan, Error> {
    let most = limits(table).ok_or(Error::NoLimits)?;
    // A single display whose blank is long enough: the states meant for one
    // display only may be used.
    let one_display = match displays {
        Displays::Off => true,
        Displays::On { .. } => !displays.memory_switching_off(),
        Displays::Unknown => false,
    };
    let state = pick(&table.states, heat.any(), one_display).ok_or(Error::NoState)?;
    let mut levels = table.states[state].levels.clone();
    adjust(&mut levels, table, steps, most, displays);
    Ok(Plan {
        state,
        levels,
        low_only: heat.any(),
    })
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
