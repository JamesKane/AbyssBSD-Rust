// SPDX-License-Identifier: MIT
// Copyright 2011 Advanced Micro Devices, Inc.
// Copyright 2012 Advanced Micro Devices, Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright 2021 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! Power management's sequences (stage S2d): starting it, and switching the
//! GPU to a planned state. Every register access is in the reference's order;
//! the test replays the machine's trace in lockstep, so a step out of order,
//! missing or extra fails it.
//!
//! [`Design::prepare`] does everything that can fail without the hardware
//! before [`Design::enable`] writes anything. After that there is one call for
//! each thing that can change: [`Design::displays_changed`],
//! [`Design::platform_limit_changed`] and [`Design::gpu_heat_changed`]. Each
//! decides whether to switch, with the others as they were last said.
//! [`Design::disable`] shuts it down.
//!
//! Omitted, because nothing here has what they need: the ultra-low-voltage
//! state's messages (the reference disables it on Tahiti), video clocks,
//! link speed and width changes (the link keeps the speed and width it booted
//! with), the switch to the platform's power manager, and the display
//! watermarks of an active display controller (S3).

use alloc::vec::Vec;

use super::activity::{self, Field};
use super::arbitration::{self, RegisterSet};
use super::clocks::{self, ClockRegisters, Clocks};
use super::estimation;
use super::firmware;
use super::firmware_info::BootDefaults;
use super::memory_registers::{self, MemoryRegisters};
use super::policy::{self, Displays, Heat, Plan, VoltageSteps};
use super::powerplay::{CLASS_BOOT, Level, PowerPlay};
use super::smc::{self, Controller, Forced, Message};
use super::state::{self, Board, Builder};
use super::survey;
use super::tables::{self, PowerLimits, StateTable, VoltageTables, layout};
use super::voltage::Millivolts;
use super::voltage_objects::PinTable;
use crate::atom;
use crate::regs::Window;
use crate::vbios::Image;

/// Dword indices of the registers the sequences program.
mod reg {
    pub(super) const GENERAL_POWER: usize = 0x1e0;
    pub(super) const TRANSITION_POINT: usize = 0x1e1;
    pub(super) const ENGINE_POWER: usize = 0x1e2;
    pub(super) const VOLTAGE_RESPONSE: usize = 0x1ef;
    pub(super) const TREND_COUNTERS: usize = 0x1f0;
    pub(super) const ACTIVITY_SAMPLE: usize = 0x1ff;
    pub(super) const INPUT_TIMING: usize = 0x201;
    pub(super) const SAMPLE_TIMING: usize = 0x203;
    pub(super) const DISPLAY_GAP: usize = 0x20a;
    pub(super) const DISPLAY_SLOW_SELECT: usize = 0x13f;
    pub(super) const MISC_CLOCK: usize = 0x19c;
    pub(super) const PLL_AUTOSCALE: usize = 0x18b;
    pub(super) const THERMAL_CONTROL: usize = 0x1c0;
    pub(super) const THERMAL_INTERRUPT: usize = 0x1c2;
    pub(super) const THERMAL_SOURCE: usize = 0x1c4;
    pub(super) const FAN_DUTY: usize = 0x1d6;
    pub(super) const FAN_CONTROL: usize = 0x1d7;
    pub(super) const FAN_TACHOMETER: usize = 0x1dc;
    pub(super) const PLL_SPREAD: usize = 0x188;
}

/// [`reg::GENERAL_POWER`].
const POWER_ON: u32 = 1 << 0;
const STATIC_POWER_MANAGEMENT: u32 = 1 << 1;
const THERMAL_PROTECTION_OFF: u32 = 1 << 2;
const VOLTAGE_CONTROL: u32 = 1 << 10;
const SPREAD_SPECTRUM: u32 = 1 << 23;
/// [`reg::ENGINE_POWER`].
const ENGINE_CONTROL_OFF: u32 = 1 << 0;
const TREND_FORCED: u32 = 1 << 5;

/// The up and down trend counts, one register for each of 15 steps.
const TREND_STEPS: usize = 15;
const FIRST_TREND: u32 = 0x24 | (0x24 << 10);
const LATER_TREND: u32 = 0x22 | (0x22 << 10);
const INPUT_TIMING: u32 = 0x200;
const TRANSITION_POINT: u32 = 0x200;
const SAMPLE_TIMING: u32 = 0x00c8;
const VOLTAGE_RESPONSE: u32 = 0x00c0_00b3;

/// Display gap modes: wait for a vertical blank or watermark, a vertical
/// blank, or do not wait.
const GAP_BLANK_OR_WATERMARK: u32 = 0;
const GAP_BLANK: u32 = 1;
const GAP_NONE: u32 = 3;

/// The thermal trip range, in degrees: throttling begins above the top.
const TRIP_LOW: u32 = 90;
const TRIP_HIGH: u32 = 120;
/// The thermal interrupt's two masks.
const THERMAL_MASKS: u32 = 3 << 24;
/// The thermal source of events: the GPU's digital sensor.
const DIGITAL_SENSOR: u32 = 2;
const TACHOMETER_RESPONSE: u32 = 0x28;
/// The fan table's cycle delay and the fan's static mode.
const FAN_CYCLE_DELAY: u64 = 100_000;
const FAN_STATIC: u32 = 1;
/// The fan control's mode (bits 11 to 13) and minimum (bits 0 to 7).
const FAN_MODE: u32 = 7 << 11;
const FAN_MINIMUM: u32 = 0xff;
/// The engine clock's spread spectrum is on.
const ENGINE_SPREAD_ON: u32 = 1 << 0;

/// Soft registers (offsets from where the firmware keeps them).
const SOFT_MEMORY_VOLTAGE_TIME: u32 = 0x60;
const SOFT_DISPLAY_CONTROLLER: u32 = 0xc4;
const SOFT_VOLTAGE_DELAY: u32 = 0x0c;
const SOFT_ACPI_DELAY: u32 = 0x28;
const SOFT_MEMORY_TIMEOUT: u32 = 0x00;
const SOFT_MEMORY_BLOCK_DELAY: u32 = 0x98;
const ACPI_DELAY_US: u64 = 15_000;
const BLANK_TIMEOUT_US: u64 = 100_000;
const DEFAULT_VOLTAGE_TIME_US: u64 = 1_000;

/// Why a sequence stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The controller already runs.
    AlreadyRunning,
    /// The controller's table names no memory arbiter register set.
    UnknownRegisterSet(u8),
    /// The GPU names another memory module than the one prepared for.
    MemoryModule(u8),
    Controller(smc::Error),
    State(state::Error),
    Tables(tables::Error),
    Clocks(clocks::Error),
    MemoryRegisters(memory_registers::Error),
    Timing(arbitration::Error),
    Estimation(estimation::Error),
    Policy(policy::Error),
}

macro_rules! from_error {
    ($($from:ty => $variant:ident),+) => {
        $(impl From<$from> for Error {
            fn from(e: $from) -> Self {
                Self::$variant(e)
            }
        })+
    };
}

from_error!(
    smc::Error => Controller,
    state::Error => State,
    tables::Error => Tables,
    clocks::Error => Clocks,
    memory_registers::Error => MemoryRegisters,
    arbitration::Error => Timing,
    estimation::Error => Estimation,
    policy::Error => Policy
);

/// What is known before power management starts: the video BIOS and what the
/// GPU said.
#[derive(Debug)]
pub struct Design<'a> {
    pub image: &'a Image,
    pub power: &'a PowerPlay<Millivolts>,
    pub voltages: &'a VoltageTables,
    pub clocks: &'a Clocks<'a>,
    pub board: Board,
    pub boot: BootDefaults,
    /// The memory module's index (`BIOS_SCRATCH_4` bits 16 to 23).
    pub memory_module: u8,
    /// The chip's revision, which sets the deep sleep's clock divider.
    pub revision: u8,
}

/// The pieces made before the first write.
#[derive(Debug)]
pub struct Prepared<'a> {
    firmware: firmware::Smc<'a>,
    boot_level: Level<Millivolts>,
    state_table: StateTable,
    engine_table: Vec<u8>,
}

/// The fan control's mode and minimum as they were before the controller
/// took the fan over, in place.
#[derive(Clone, Copy, Debug)]
struct FanDefaults {
    mode: u32,
    minimum: u32,
}

/// Power management running.
#[derive(Debug)]
pub struct Running {
    tables: smc::Tables,
    registers_table: MemoryRegisters,
    /// Whether the controller's activity accounting is on (it is turned off
    /// around a switch only once it is).
    accounting: bool,
    /// Whether the controller keeps the long-term average: until it refuses.
    long_term_average: bool,
    /// The displays and the heat as last said.
    heads: Heads,
    heat: Heat,
    /// The levels the controller was last switched to and allowed as
    /// planned. `None` from the start, where it runs the boot state's one
    /// level, and after a switch that failed.
    current: Option<Vec<Level<Millivolts>>>,
    /// The running state's level count.
    levels: u32,
    /// `None` if the fan was left to the hardware.
    fan: Option<FanDefaults>,
}

/// The displays scanning out. A controller counts only with a mode set,
/// which gives it a blank to measure (and the reference its line time).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Heads {
    /// The display controllers that are on, a bit each.
    pub controllers: u32,
    /// The first of those' vertical blank, in microseconds.
    pub blank_us: u32,
}

impl Heads {
    /// How many are on.
    #[must_use]
    pub fn count(self) -> u32 {
        self.controllers.count_ones()
    }

    /// The same, as the policy takes it.
    fn displays(self) -> Displays {
        match self.count() {
            0 => Displays::Off,
            count => Displays::On {
                count,
                blank_us: self.blank_us,
            },
        }
    }
}

/// What a change led to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// The levels to run are the ones running: nothing but the displays was
    /// said.
    Unchanged,
    /// Switched to the video BIOS's state `state`.
    Switched { state: usize, low_only: bool },
}

/// The hardware the sequences run on.
pub struct Hardware<'a, B: atom::Io> {
    /// The register window.
    pub registers: &'a dyn Window,
    /// The registers as the video BIOS's tables see them (on a GPU, the same
    /// window).
    pub bios: &'a B,
    pub delay_us: &'a dyn Fn(u64),
}

impl<B: atom::Io> core::fmt::Debug for Hardware<'_, B> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Hardware").finish_non_exhaustive()
    }
}

impl<B: atom::Io> Hardware<'_, B> {
    fn controller(&self) -> Controller<'_> {
        Controller::new(self.registers, self.delay_us)
    }

    fn read(&self, index: usize) -> u32 {
        self.registers.read32(index * 4)
    }

    fn write(&self, index: usize, value: u32) {
        self.registers.write32(index * 4, value);
    }

    /// Replaces the bits of `mask` with those of `value` (already in place).
    fn modify(&self, index: usize, mask: u32, value: u32) {
        let now = self.read(index);
        self.write(index, (now & !mask) | (value & mask));
    }

    fn set(&self, index: usize, bits: u32) {
        self.modify(index, bits, bits);
    }

    fn clear(&self, index: usize, bits: u32) {
        self.modify(index, bits, 0);
    }
}

/// Reads the clock registers and turns static power management on: what the
/// reference does before power management starts.
pub fn set_up<B: atom::Io>(hw: &Hardware<'_, B>) -> ClockRegisters {
    let clocks = ClockRegisters::read(hw.registers);
    hw.set(reg::GENERAL_POWER, STATIC_POWER_MANAGEMENT);
    clocks
}

/// The registers the power estimate's counters are configured through: one
/// read-modify-write for each field, in the controller's indirect space.
fn configure<B: atom::Io>(hw: &Hardware<'_, B>, fields: &[Field]) {
    for field in fields {
        let at = activity::INDIRECT_BASE + field.register;
        hw.registers.write32(smc::reg::INDEX, at);
        let now = hw.registers.read32(smc::reg::DATA);
        let value = (now & !field.mask) | ((field.value << field.shift) & field.mask);
        hw.registers.write32(smc::reg::INDEX, at);
        hw.registers.write32(smc::reg::DATA, value);
    }
}

impl<'a> Design<'a> {
    fn builder(&self, memory_tables: bool) -> Builder<'a> {
        Builder {
            power: self.power,
            voltages: self.voltages,
            clocks: self.clocks,
            board: self.board,
            boot: self.boot,
            memory_tables,
        }
    }

    /// Everything that can fail without the hardware.
    ///
    /// # Errors
    ///
    /// [`Error`].
    pub fn prepare<'f>(&self, firmware: &'f [u8]) -> Result<Prepared<'f>, Error> {
        let firmware =
            firmware::Smc::parse(firmware).map_err(|_| Error::Controller(smc::Error::Header(0)))?;
        let boot_level = self
            .power
            .states
            .iter()
            .find(|s| s.class & CLASS_BOOT != 0)
            .and_then(|s| s.levels.first().copied())
            .ok_or(Error::State(state::Error::NoBootState))?;
        let state_table = self.builder(false).initial_table()?;
        let engine_table = self.clocks.engine_table(&self.board.clocks)?;
        MemoryRegisters::check(self.image, self.memory_module)?;
        PowerLimits::read(self.power)?;
        estimation::configuration_table(self.power, 1)?;
        Ok(Prepared {
            firmware,
            boot_level,
            state_table,
            engine_table,
        })
    }

    /// Starts power management. The display controllers' count is told to
    /// the controller as none; the first [`Design::switch`] tells it the
    /// truth.
    ///
    /// # Errors
    ///
    /// [`Error`]; the controller may be left stopped or running part set up.
    pub fn enable<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        prepared: &Prepared<'_>,
    ) -> Result<Running, Error> {
        if hw.controller().is_running() {
            return Err(Error::AlreadyRunning);
        }
        hw.set(reg::GENERAL_POWER, VOLTAGE_CONTROL);
        let module = survey::memory_module(hw.read(survey::BIOS_SCRATCH_4 as usize));
        if module != self.memory_module {
            return Err(Error::MemoryModule(module));
        }
        memory_registers::copy_to_shadows(hw.registers);
        let registers_table = MemoryRegisters::read(self.image, self.memory_module, hw.registers)?;
        self.program_timers(hw);

        hw.controller().load(&prepared.firmware);
        let tables = hw.controller().tables()?;
        arbitration::switch_to_second_registers(&RegisterIo {
            registers: hw.registers,
            delay_us: hw.delay_us,
        });
        self.upload_start(hw, prepared, &tables, &registers_table)?;
        self.upload_estimation(hw, &tables)?;
        self.program_delays(hw, &tables)?;

        hw.controller().start()?;
        hw.controller().send(Message::NoDisplay)?;
        // Hand the engine's clock to the controller, and start it.
        hw.clear(reg::ENGINE_POWER, ENGINE_CONTROL_OFF);
        hw.set(reg::GENERAL_POWER, POWER_ON);
        // Throttle on the digital sensor's events.
        hw.modify(reg::THERMAL_CONTROL, 7, DIGITAL_SENSOR);
        hw.clear(reg::GENERAL_POWER, THERMAL_PROTECTION_OFF);
        let fan = self.start_thermal(hw, &tables)?;
        Ok(Running {
            fan,
            tables,
            registers_table,
            accounting: false,
            long_term_average: true,
            heads: Heads::default(),
            heat: Heat::default(),
            current: None,
            levels: 1,
        })
    }

    /// The activity and trend timers, spread spectrum, thermal protection
    /// and the display gaps.
    fn program_timers<B: atom::Io>(&self, hw: &Hardware<'_, B>) {
        if self.clocks.engine_is_spread() {
            hw.set(reg::GENERAL_POWER, SPREAD_SPECTRUM);
        }
        hw.clear(reg::GENERAL_POWER, THERMAL_PROTECTION_OFF);
        let (sample, _) = state::activity_samples(self.board.timer_clock);
        hw.write(reg::ACTIVITY_SAMPLE, sample);
        hw.modify(reg::INPUT_TIMING, 0xffff, INPUT_TIMING);
        for step in 0..TREND_STEPS {
            let value = if step == 0 { FIRST_TREND } else { LATER_TREND };
            hw.write(reg::TREND_COUNTERS + step, value);
        }
        // The trend is the hardware's own to judge.
        hw.clear(reg::ENGINE_POWER, TREND_FORCED);
        hw.write(reg::TRANSITION_POINT, TRANSITION_POINT);
        hw.write(reg::SAMPLE_TIMING, SAMPLE_TIMING);
        // The first display waits for its blank to change the memory clock;
        // nothing else waits.
        let gaps = GAP_NONE | (GAP_NONE << 2) | (GAP_BLANK << 24) | (GAP_NONE << 26);
        hw.modify(reg::DISPLAY_GAP, 0x0f00_000f, gaps);
        hw.write(reg::VOLTAGE_RESPONSE, VOLTAGE_RESPONSE);
    }

    /// The state table and what goes with it, as the reference uploads them.
    fn upload_start<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        prepared: &Prepared<'_>,
        tables: &smc::Tables,
        registers_table: &MemoryRegisters,
    ) -> Result<(), Error> {
        let builder = self.builder(false);
        if let Some(pin) = builder.regulator_hot_pin() {
            hw.controller()
                .write(tables.soft_registers + state::SOFT_REGULATOR_HOT_PIN, pin)?;
        }
        let boot = prepared.boot_level;
        self.upload_timing_set(hw, tables, 0, &boot)?;
        hw.controller()
            .copy(tables.state, &prepared.state_table.0)?;
        hw.controller()
            .copy(tables.engine_pll, &prepared.engine_table)?;
        // The controller runs from the second arbiter registers.
        let current = hw.controller().read(tables.memory_arbitration)?;
        hw.controller().write(
            tables.memory_arbitration,
            (current & 0x00ff_ffff) | (u32::from(arbitration::SECOND_REGISTERS) << 24),
        )?;
        hw.controller().write(
            tables.soft_registers + memory_registers::SOFT_SEQUENCE_INDEX,
            1,
        )?;
        hw.controller().copy(
            tables.memory_registers,
            &registers_table.initial_table(boot.memory.0),
        )?;
        Ok(())
    }

    fn upload_timing_set<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        tables: &smc::Tables,
        index: usize,
        level: &Level<Millivolts>,
    ) -> Result<(), Error> {
        let set = arbitration::timing_set(
            self.image,
            hw.registers,
            hw.bios,
            level.engine.0,
            level.memory.0,
        )?;
        let at = arbitration::FIRST_SET + arbitration::SET * index;
        // Within the table's sixteen sets.
        let at = u32::try_from(at).unwrap_or(u32::MAX);
        hw.controller()
            .copy(tables.memory_arbitration.saturating_add(at), &set)?;
        Ok(())
    }

    /// The power and temperature estimates' tables and counters, and the
    /// power limits.
    fn upload_estimation<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        tables: &smc::Tables,
    ) -> Result<(), Error> {
        let window = estimation::set_window(hw.registers, self.board.timer_clock)?;
        let configuration = estimation::configuration_table(self.power, window)?;
        hw.controller().copy(tables.cac, &configuration)?;
        hw.controller().write(
            tables.soft_registers + estimation::SOFT_TICKS_PER_US,
            self.board.timer_clock / 100,
        )?;
        configure(hw, activity::LOCAL);
        configure(hw, activity::OVERRIDE);
        configure(hw, activity::WEIGHTS);
        hw.controller()
            .copy(tables.thermal_estimation, &estimation::thermal_table())?;
        self.upload_limits(hw, tables)
    }

    /// The power limits: the three, and the two lower ones again as the
    /// reference does.
    fn upload_limits<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        tables: &smc::Tables,
    ) -> Result<(), Error> {
        let mut image = StateTable::default();
        PowerLimits::read(self.power)?.write(&mut image);
        let at = u32::try_from(layout::POWER_LIMITS).unwrap_or(0);
        let limits = &image.0[layout::POWER_LIMITS..layout::POWER_LIMITS + 12];
        hw.controller().copy(tables.state + at, limits)?;
        hw.controller().copy(tables.state + at + 4, &limits[4..])?;
        Ok(())
    }

    /// The controller's delays, and the engine's deep sleep.
    fn program_delays<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        tables: &smc::Tables,
    ) -> Result<(), Error> {
        let clock = u64::from(self.board.timer_clock);
        let voltage_us = match u64::from(self.power.voltage_time_us) {
            0 => DEFAULT_VOLTAGE_TIME_US,
            us => us,
        };
        let ticks = |us: u64| u32::try_from(us * clock / 100).unwrap_or(u32::MAX);
        for (register, value) in [
            (SOFT_MEMORY_VOLTAGE_TIME, 1),
            (SOFT_VOLTAGE_DELAY, ticks(voltage_us)),
            (SOFT_ACPI_DELAY, ticks(ACPI_DELAY_US)),
            (SOFT_MEMORY_TIMEOUT, ticks(BLANK_TIMEOUT_US)),
            (SOFT_MEMORY_BLOCK_DELAY, 0xaa),
        ] {
            hw.controller()
                .write(tables.soft_registers + register, value)?;
        }
        // Tahiti's first revision takes a slower deep sleep clock.
        let divider = if self.revision == 0 { 0x10 } else { 0x01 };
        hw.modify(reg::MISC_CLOCK, 0xff, divider);
        hw.set(reg::PLL_AUTOSCALE, 1 << 9);
        Ok(())
    }

    /// The thermal controller: its trip range, its alert, and the GPU's fan
    /// table. (The Mac Pro's fan is its own controller's; the reference
    /// loads the GPU's table all the same.)
    fn start_thermal<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        tables: &smc::Tables,
    ) -> Result<Option<FanDefaults>, Error> {
        if let Some(pulses) = u32::from(self.power.fan_pulses_per_turn).checked_sub(1) {
            hw.modify(reg::FAN_TACHOMETER, 7, pulses);
        }
        hw.modify(reg::FAN_CONTROL, 0x7f << 25, TACHOMETER_RESPONSE << 25);
        arm_thermal_alert(hw)?;

        let Some(fan) = self.power.fan else {
            return Ok(None);
        };
        hw.controller().halt()?;
        let duty = hw.read(reg::FAN_DUTY) & 0xff;
        if duty != 0 {
            let source = (hw.read(reg::THERMAL_SOURCE) >> 20) & 0xff;
            let table = fan_table(&fan, duty, self.board.timer_clock, source);
            hw.controller().copy(tables.fan, &table)?;
        }
        hw.controller().resume()?;
        // A fan of no maximum duty is left to the hardware.
        if duty == 0 {
            return Ok(None);
        }
        ignore_refusal(hw.controller().send(Message::StartFanControl))?;
        // The mode and the minimum to restore, each read as the reference
        // reads it.
        let defaults = FanDefaults {
            mode: hw.read(reg::FAN_CONTROL) & FAN_MODE,
            minimum: hw.read(reg::FAN_CONTROL) & FAN_MINIMUM,
        };
        hw.clear(reg::FAN_CONTROL, FAN_MINIMUM);
        hw.modify(reg::FAN_CONTROL, FAN_MODE, FAN_STATIC << 11);
        Ok(Some(defaults))
    }

    /// Sets the thermal trip range again and re-arms the alert, as the
    /// reference does once more, after the first switch
    /// (`si_dpm_late_init`).
    ///
    /// # Errors
    ///
    /// [`Error::Controller`].
    pub fn renew_thermal_range<B: atom::Io>(&self, hw: &Hardware<'_, B>) -> Result<(), Error> {
        hw.set(reg::THERMAL_INTERRUPT, THERMAL_MASKS);
        arm_thermal_alert(hw)
    }

    /// Shuts power management down (`si_dpm_disable`): the fan back to the
    /// hardware, the controller's work turned off, the controller reset and
    /// its clock stopped, and the memory arbiter back on its first
    /// registers. A controller that does not run is left alone.
    ///
    /// `running` is `None` after an [`Design::enable`] that failed, which
    /// returns none: what needs it (the fan's own settings, and turning off
    /// activity accounting, which only a switch turns on) is left out. The
    /// reference does not shut down after a failed start at all.
    ///
    /// Golden settings, the memory engine and the clock and voltage tables
    /// stay as they are: this does not bring back the state the firmware
    /// left.
    ///
    /// # Errors
    ///
    /// Every step is tried whatever came before, as the reference, which
    /// looks at no result here: the controller is stopped even if it refuses
    /// or does not answer. The failures are returned afterwards, in order.
    pub fn disable<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        running: Option<Running>,
    ) -> Result<(), Vec<Error>> {
        if !hw.controller().is_running() {
            return Ok(());
        }
        let mut failures = Vec::new();
        let mut send = |message| {
            if let Err(e) = hw.controller().send(message) {
                failures.push(Error::Controller(e));
            }
        };

        if !self.power.no_fan {
            if let Some(fan) = running.as_ref().and_then(|r| r.fan) {
                hw.modify(reg::FAN_CONTROL, FAN_MODE, fan.mode);
                hw.modify(reg::FAN_CONTROL, FAN_MINIMUM, fan.minimum);
            }
            send(Message::StopFanControl);
        }
        // (No ultra-low-voltage state to turn off: the reference never
        // supports it on this chip.)
        hw.write(reg::VOLTAGE_RESPONSE, 0);
        if self.power.thermal_controller != 0 {
            hw.set(reg::GENERAL_POWER, THERMAL_PROTECTION_OFF);
        }
        send(Message::PowerClampingInactive);
        if let Some(r) = running.as_ref().filter(|r| r.accounting) {
            send(Message::DisableThermalEstimation);
            send(Message::DisableActivityAccounting);
            if r.long_term_average {
                send(Message::DisableLongTermAverage);
            }
        }
        // Spread spectrum off, whether it was on or not.
        hw.clear(reg::PLL_SPREAD, ENGINE_SPREAD_ON);
        hw.clear(reg::GENERAL_POWER, SPREAD_SPECTRUM);
        // No more throttling on the sensor's events: the reference sets the
        // protection bit again here.
        hw.set(reg::GENERAL_POWER, THERMAL_PROTECTION_OFF);
        hw.clear(reg::GENERAL_POWER, POWER_ON);
        send(Message::ResetToDefaults);
        hw.controller().stop();

        if let Err(e) = self.first_arbiter_registers(hw, running.as_ref()) {
            failures.push(e);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures)
        }
    }

    /// Puts the memory arbiter back on its first registers, from whichever
    /// the stopped controller's table says it last used.
    fn first_arbiter_registers<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        running: Option<&Running>,
    ) -> Result<(), Error> {
        let tables = match running {
            Some(r) => r.tables,
            None => hw.controller().tables()?,
        };
        let [current, ..] = hw
            .controller()
            .read(tables.memory_arbitration)?
            .to_be_bytes();
        let current = RegisterSet::from_byte(current).ok_or(Error::UnknownRegisterSet(current))?;
        if current != RegisterSet::First {
            arbitration::copy_and_switch(
                &RegisterIo {
                    registers: hw.registers,
                    delay_us: hw.delay_us,
                },
                current,
                RegisterSet::First,
            );
        }
        Ok(())
    }

    /// The displays are now `heads`: at first, and whenever they change.
    ///
    /// # Errors
    ///
    /// [`Error`], as for the other two changes: after a switch that failed
    /// the controller may be left halted, and the next change switches
    /// again, where the reference would take the failed state to be running.
    pub fn displays_changed<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        running: &mut Running,
        heads: Heads,
    ) -> Result<Change, Error> {
        running.heads = heads;
        self.update(hw, running)
    }

    /// The Mac's power limit is now on or off (`asmc`'s `platform_limit()`).
    /// For one already on at the start, the reference makes the first switch
    /// without it and applies it next (`si_dpm_hw_init`).
    ///
    /// # Errors
    ///
    /// As [`Design::displays_changed`].
    pub fn platform_limit_changed<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        running: &mut Running,
        on: bool,
    ) -> Result<Change, Error> {
        running.heat.platform_limit = on;
        self.update(hw, running)
    }

    /// The GPU's own temperature is now past its trip point, or back.
    ///
    /// # Errors
    ///
    /// As [`Design::displays_changed`].
    pub fn gpu_heat_changed<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        running: &mut Running,
        too_hot: bool,
    ) -> Result<Change, Error> {
        running.heat.gpu_too_hot = too_hot;
        self.update(hw, running)
    }

    /// After any change: the controller is always told of the displays. It
    /// is switched, and its levels allowed, only if the levels to run have
    /// changed, as the reference decides
    /// (`amdgpu_dpm_change_power_state_locked`, `si_check_state_equal`): the
    /// first time after [`Design::enable`] it always switches. Then, hot,
    /// only the lowest level is allowed.
    ///
    /// The reference also compares the two states' video clocks. Nothing
    /// here plans a video state yet (stage S5), whose levels differ anyway.
    fn update<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        running: &mut Running,
    ) -> Result<Change, Error> {
        let levels = |pins: &PinTable| -> Vec<Millivolts> {
            pins.settings.iter().map(|s| s.level).collect()
        };
        let core = levels(&self.voltages.core);
        let interface = levels(&self.voltages.interface);
        let steps = VoltageSteps {
            core: &core,
            interface: &interface,
        };
        let (heads, heat) = (running.heads, running.heat);
        // Planned first, so a plan that cannot be made sends nothing.
        let plan = policy::plan(self.power, steps, heads.displays(), heat)?;
        self.tell_displays(hw, heads)?;
        self.apply(hw, running, &plan, heads)
    }

    /// Switches to `plan` and allows its levels, unless its levels are the
    /// ones running.
    ///
    /// # Errors
    ///
    /// As [`Design::displays_changed`].
    pub(super) fn apply<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        running: &mut Running,
        plan: &Plan,
        heads: Heads,
    ) -> Result<Change, Error> {
        if running.current.as_ref() == Some(&plan.levels) {
            return Ok(Change::Unchanged);
        }
        running.current = None;
        self.switch(hw, running, plan, heads)?;
        self.allow(hw, running, plan.low_only)?;
        running.current = Some(plan.levels.clone());
        Ok(Change::Switched {
            state: plan.state,
            low_only: plan.low_only,
        })
    }

    /// Tells the controller how many displays are scanning out, as the
    /// reference does on every change. A controller that refuses the notice
    /// is no error: the reference does not look.
    ///
    /// # Errors
    ///
    /// [`Error::Controller`] if it does not run or does not answer.
    pub(super) fn tell_displays<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        heads: Heads,
    ) -> Result<(), Error> {
        let first = if heads.count() > 0 {
            GAP_BLANK_OR_WATERMARK
        } else {
            GAP_NONE
        };
        let second = if heads.count() > 1 {
            GAP_BLANK_OR_WATERMARK
        } else {
            GAP_NONE
        };
        hw.modify(reg::DISPLAY_GAP, 0xf, first | (second << 2));
        let select = hw.read(reg::DISPLAY_SLOW_SELECT);
        if heads.count() > 0 && heads.controllers & (1 << (select & 7)) == 0 {
            // The first controller that is on.
            let first_on = heads.controllers.trailing_zeros() & 7;
            hw.write(reg::DISPLAY_SLOW_SELECT, (select & !7) | first_on);
        }
        let notice = if heads.count() > 0 {
            Message::HasDisplay
        } else {
            Message::NoDisplay
        };
        ignore_refusal(hw.controller().send(notice))?;
        Ok(())
    }

    /// Switches to `plan`'s state. The controller is left held to its lowest
    /// level: [`Design::allow`] follows.
    ///
    /// With displays on, the controller is also told the first one's index.
    /// The reference means to give it that display's two watermarks as well,
    /// but never does: its soft register write answers 0 for success, which
    /// its caller (`si_upload_smc_data`) takes for a failure of the
    /// controller's (`PPSMC_Result_OK` is 1), so it stops after the first.
    /// The machine's trace shows that one write, and this does the same.
    ///
    /// # Errors
    ///
    /// [`Error`]; the controller may be left halted.
    pub(super) fn switch<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        running: &mut Running,
        plan: &Plan,
        heads: Heads,
    ) -> Result<(), Error> {
        let tables = running.tables;
        let count = u32::try_from(plan.levels.len()).unwrap_or(0);
        hw.controller().restrict_before_switch()?;
        hw.controller().send(Message::PowerClampingInactive)?;
        if running.accounting {
            // The reference does not look at these three's results.
            for message in [
                Message::DisableThermalEstimation,
                Message::DisableActivityAccounting,
            ] {
                ignore_refusal(hw.controller().send(message))?;
            }
            running.accounting = false;
            if running.long_term_average {
                ignore_refusal(hw.controller().send(Message::DisableLongTermAverage))?;
            }
        }

        hw.controller().halt()?;
        let (driver_state, threshold) =
            self.builder(true)
                .driver_state(hw.registers, &plan.levels, heads.count())?;
        hw.controller().write(
            tables.soft_registers + state::SOFT_WATERMARK_THRESHOLD,
            threshold / 512,
        )?;
        let at = u32::try_from(layout::DRIVER_STATE).unwrap_or(0);
        hw.controller().copy(tables.state + at, &driver_state)?;
        if heads.count() > 0 {
            hw.controller().write(
                tables.soft_registers + SOFT_DISPLAY_CONTROLLER,
                heads.controllers.trailing_zeros(),
            )?;
        }
        let clocks: Vec<u32> = plan.levels.iter().map(|l| l.memory.0).collect();
        let sets = running.registers_table.driver_sets(&clocks);
        let first =
            memory_registers::FIRST_SET + memory_registers::SET * memory_registers::DRIVER_SET;
        let first = u32::try_from(first).unwrap_or(0);
        hw.controller()
            .copy(tables.memory_registers + first, &sets)?;
        for (i, level) in plan.levels.iter().enumerate() {
            self.upload_timing_set(hw, &tables, 3 + i, level)?;
        }
        hw.controller().resume()?;
        hw.controller().send(Message::SwitchToSoftwareState)?;

        // A controller that refuses the long-term average goes without.
        if running.long_term_average {
            match hw.controller().send(Message::EnableLongTermAverage) {
                Err(smc::Error::Refused(..)) => running.long_term_average = false,
                other => other?,
            }
        }
        hw.controller().send(Message::EnableActivityAccounting)?;
        running.accounting = true;
        hw.controller().send(Message::EnableThermalEstimation)?;
        hw.controller().send(Message::PowerClampingActive)?;

        // The power limits again, with the controller halted.
        hw.controller().restrict_before_switch()?;
        hw.controller().halt()?;
        self.upload_limits(hw, &tables)?;
        hw.controller().resume()?;
        hw.controller().send(Message::SwitchToSoftwareState)?;
        running.levels = count;
        Ok(())
    }

    /// Allows the running state's levels, all or only the lowest.
    ///
    /// # Errors
    ///
    /// [`Error::Controller`].
    pub(super) fn allow<B: atom::Io>(
        &self,
        hw: &Hardware<'_, B>,
        running: &Running,
        low_only: bool,
    ) -> Result<(), Error> {
        let forced = if low_only { Forced::Low } else { Forced::Auto };
        hw.controller().force(forced, running.levels)?;
        Ok(())
    }
}

/// The thermal trip range, then the alert unmasked and the controller told.
/// The GPU's interrupt is not routed yet (stage S4), so heat is polled.
fn arm_thermal_alert<B: atom::Io>(hw: &Hardware<'_, B>) -> Result<(), Error> {
    hw.modify(reg::THERMAL_INTERRUPT, 0xff << 8, TRIP_HIGH << 8);
    hw.modify(reg::THERMAL_INTERRUPT, 0xff << 16, TRIP_LOW << 16);
    hw.modify(reg::THERMAL_CONTROL, 0xff << 14, TRIP_HIGH << 14);
    hw.clear(reg::THERMAL_INTERRUPT, THERMAL_MASKS);
    hw.controller().send(Message::EnableThermalInterrupt)?;
    Ok(())
}

/// A message whose result the reference ignores: a refusal passes. (A
/// controller that does not run or answer is still an error.)
fn ignore_refusal(sent: Result<(), smc::Error>) -> Result<(), smc::Error> {
    match sent {
        Err(smc::Error::Refused(..)) => Ok(()),
        other => other,
    }
}

/// The GPU's fan table, 36 bytes, from the video BIOS's: the temperatures in
/// degrees and the two slopes of duty over temperature, in the fan
/// controller's units.
fn fan_table(fan: &super::powerplay::Fan, duty: u32, clock: u32, source: u32) -> [u8; 36] {
    let degrees = |hundredths: u16| u32::from(hundredths).wrapping_add(50) / 100;
    let slope = |duty_step: u16, temperature_step: u16| {
        let rise = 16 * u64::from(duty) * u64::from(duty_step);
        let per = rise.checked_div(u64::from(temperature_step)).unwrap_or(0);
        u32::try_from((50 + per) / 100).unwrap_or(0)
    };
    let lowest = u64::from(fan.duty_min) * u64::from(duty) / 10_000;
    let slope1 = slope(
        fan.duty_mid.saturating_sub(fan.duty_min),
        fan.temperature_mid.saturating_sub(fan.temperature_min),
    );
    let slope2 = slope(
        fan.duty_high.saturating_sub(fan.duty_mid),
        fan.temperature_high.saturating_sub(fan.temperature_mid),
    );
    let refresh = FAN_CYCLE_DELAY * u64::from(clock) / 1600;

    let mut out = [0u8; 36];
    let mut half = |at: usize, value: u32| {
        // The fields are 16 bits.
        let b = value.to_be_bytes();
        out[at..at + 2].copy_from_slice(&b[2..]);
    };
    half(2, degrees(fan.temperature_min));
    half(4, degrees(fan.temperature_mid));
    half(6, degrees(fan.temperature_max));
    half(8, slope1);
    half(10, slope2);
    half(12, u32::try_from(lowest).unwrap_or(0));
    // Up and the slope's hysteresis, then down.
    half(14, 1);
    half(16, u32::from(fan.hysteresis));
    half(18, 1);
    half(20, 5);
    half(32, duty);
    out[28..32].copy_from_slice(&u32::try_from(refresh).unwrap_or(0).to_be_bytes());
    out[34] = source.to_le_bytes()[0];
    out
}

/// A register window as the BIOS tables' kind of access, for the steps that
/// share code with them.
pub struct RegisterIo<'a> {
    pub(super) registers: &'a dyn Window,
    pub(super) delay_us: &'a dyn Fn(u64),
}

impl core::fmt::Debug for RegisterIo<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RegisterIo").finish_non_exhaustive()
    }
}

impl atom::Io for RegisterIo<'_> {
    fn read(&self, index: u32) -> u32 {
        self.registers.read32(index as usize * 4)
    }
    fn write(&self, index: u32, value: u32) {
        self.registers.write32(index as usize * 4, value);
    }
    fn delay_us(&self, us: u64) {
        (self.delay_us)(us);
    }
}
