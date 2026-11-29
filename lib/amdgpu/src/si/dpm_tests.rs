// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! The sequences' branches the machine never took, against the controller
//! model: refusals, another revision or fan, and the cases refused before
//! anything is sent. They need the Mac Pro's ROM (`AMDGPU_SI_VBIOS_DIR`) and
//! the controller's firmware (`AMDGPU_SI_FIRMWARE_DIR`).

use core::cell::RefCell;

use std::collections::BTreeMap;
use std::vec::Vec;

use super::clocks::{ClockRegisters, Clocks};
use super::dpm::{Change, Design, Error, Hardware, Heads, Running};
use super::firmware;
use super::firmware_info::BootDefaults;
use super::policy::{self, Displays, Heat, Plan, VoltageSteps};
use super::powerplay::PowerPlay;
use super::smc::{self, Message, reg};
use super::smc_tests::{Event, Model};
use super::state::Board;
use super::tables::VoltageTables;
use super::voltage::{LeakageVoltages, Millivolts};
use super::voltage_objects::{PinTable, VoltageObjects};
use crate::atom;
use crate::regs::Window;
use crate::vbios::Image;

/// Dword indices.
const SLOW_SELECT: usize = 0x13f;
const MISC_CLOCK: usize = 0x19c;
const FAN_DUTY: usize = 0x1d6;
const FAN_CONTROL: usize = 0x1d7;
const BIOS_SCRATCH_4: usize = 0x5cd;
const MEMORY_MODULE: u8 = 2;
/// A controller's answer that is not done.
const FAILED: u32 = 0xff;

/// The BIOS timing table's registers.
#[derive(Default)]
pub(super) struct Registers(RefCell<BTreeMap<u32, u32>>);

impl atom::Io for Registers {
    fn read(&self, index: u32) -> u32 {
        self.0.borrow().get(&index).copied().unwrap_or(0)
    }
    fn write(&self, index: u32, value: u32) {
        self.0.borrow_mut().insert(index, value);
    }
    fn delay_us(&self, _: u64) {}
}

struct Leakage;

impl atom::Io for Leakage {
    fn read(&self, _: u32) -> u32 {
        0x2ad2
    }
    fn write(&self, _: u32, _: u32) {}
    fn delay_us(&self, _: u64) {}
}

pub(super) struct Mac {
    pub(super) image: Image,
    pub(super) power: PowerPlay<Millivolts>,
    voltages: VoltageTables,
    boot: BootDefaults,
    pub(super) firmware: Vec<u8>,
}

impl Mac {
    pub(super) fn read() -> Option<Self> {
        let roms = std::env::var("AMDGPU_SI_VBIOS_DIR").ok()?;
        let files = std::env::var("AMDGPU_SI_FIRMWARE_DIR").ok()?;
        let rom = std::fs::read(std::format!("{roms}/vbios-gpu0.rom")).unwrap();
        let image = Image::parse(rom).unwrap();
        let bins = LeakageVoltages::read(&image, &Leakage).unwrap();
        let boot = BootDefaults::read(&image).unwrap();
        let power = PowerPlay::parse(&image)
            .unwrap()
            .resolve(&bins, &boot)
            .unwrap();
        let voltages = VoltageTables::read(&VoltageObjects::new(&image).unwrap()).unwrap();
        let firmware = std::fs::read(std::format!("{files}/{}", firmware::file::SMC)).unwrap();
        Some(Self {
            image,
            power,
            voltages,
            boot,
            firmware,
        })
    }

    pub(super) fn design<'a>(&'a self, clocks: &'a Clocks<'a>, revision: u8) -> Design<'a> {
        Design {
            image: &self.image,
            power: &self.power,
            voltages: &self.voltages,
            clocks,
            board: Board {
                clocks: ClockRegisters::default(),
                timer_clock: clocks.reference.core,
                pcie_speed: 2,
            },
            boot: self.boot,
            memory_module: MEMORY_MODULE,
            revision,
        }
    }

    fn plan(&self) -> Plan {
        let pins = |t: &PinTable| t.settings.iter().map(|s| s.level).collect::<Vec<_>>();
        let (core, interface) = (pins(&self.voltages.core), pins(&self.voltages.interface));
        let steps = VoltageSteps {
            core: &core,
            interface: &interface,
        };
        policy::plan(&self.power, steps, Displays::Off, Heat::default()).unwrap()
    }
}

/// A model GPU that names the memory module.
pub(super) fn model() -> Model {
    let model = Model::new();
    model.write32(BIOS_SCRATCH_4 * 4, u32::from(MEMORY_MODULE) << 16);
    model
}

fn messages(model: &Model) -> Vec<u32> {
    model
        .trace
        .borrow()
        .iter()
        .filter_map(|e| match e {
            Event::Message(m, _) => Some(*m),
            _ => None,
        })
        .collect()
}

pub(super) fn start(
    design: &Design<'_>,
    mac: &Mac,
    hw: &Hardware<'_, Registers>,
) -> Result<Running, Error> {
    let prepared = design.prepare(&mac.firmware)?;
    design.enable(hw, &prepared)
}

/// Runs `test` with the Mac's design on a model GPU.
pub(super) fn on_model(
    revision: u8,
    test: impl FnOnce(&Mac, &Design<'_>, &Model, &Hardware<'_, Registers>),
) {
    let Some(mac) = Mac::read() else {
        return;
    };
    let clocks = Clocks::new(&mac.image).unwrap();
    let design = mac.design(&clocks, revision);
    let model = model();
    let bios = Registers::default();
    let delay = |_| {};
    let hw = Hardware {
        registers: &model,
        bios: &bios,
        delay_us: &delay,
    };
    test(&mac, &design, &model, &hw);
}

#[test]
fn the_first_revision_sleeps_on_a_slower_clock() {
    for (revision, divider) in [(0, 0x10), (1, 0x01)] {
        on_model(revision, |mac, design, model, hw| {
            start(design, mac, hw).unwrap();
            assert_eq!(model.read32(MISC_CLOCK * 4) & 0xff, divider);
        });
    }
}

#[test]
fn a_fan_of_no_duty_is_left_to_the_hardware() {
    for duty in [0, 0xff] {
        on_model(1, |mac, design, model, hw| {
            model.write32(FAN_DUTY * 4, duty);
            let prepared = design.prepare(&mac.firmware).unwrap();
            design.enable(hw, &prepared).unwrap();
            let fan = smc::Controller::new(model, hw.delay_us)
                .tables()
                .unwrap()
                .fan;
            // The table's maximum duty, where the loaded firmware has other
            // bytes.
            assert_eq!(model.word(fan + 32) >> 16 == 0xff, duty != 0, "duty {duty}");
            let started = messages(model).contains(&(Message::StartFanControl as u32));
            assert_eq!(started, duty != 0, "duty {duty}");
            // The static mode, in the fan control's bits 11 to 13.
            let mode = (model.read32(FAN_CONTROL * 4) >> 11) & 7;
            assert_eq!(mode == 1, duty != 0, "duty {duty}");
        });
    }
}

#[test]
fn nothing_starts_on_another_memory_module_or_a_running_controller() {
    on_model(1, |mac, design, model, hw| {
        model.write32(BIOS_SCRATCH_4 * 4, 3 << 16);
        assert_eq!(start(design, mac, hw).err(), Some(Error::MemoryModule(3)));
        assert_eq!(*model.trace.borrow(), []);
    });
    on_model(1, |mac, design, model, hw| {
        smc::Controller::new(model, hw.delay_us).start().unwrap();
        model.trace.borrow_mut().clear();
        assert_eq!(start(design, mac, hw).err(), Some(Error::AlreadyRunning));
        assert_eq!(*model.trace.borrow(), []);
    });
}

#[test]
fn the_slow_clock_moves_only_off_a_dark_controller() {
    on_model(1, |mac, design, model, hw| {
        let mut running = start(design, mac, hw).unwrap();
        let mut update = |controllers| {
            let heads = Heads {
                controllers,
                blank_us: 461,
            };
            design.displays_changed(hw, &mut running, heads).unwrap();
        };
        // Controller 5 is on: it keeps the slow clock. Higher bits stay.
        model.write32(SLOW_SELECT * 4, 0x105);
        update(0b10_0001);
        assert_eq!(model.read32(SLOW_SELECT * 4), 0x105);
        update(0b00_0100);
        assert_eq!(model.read32(SLOW_SELECT * 4), 0x102);
        // With no display, it stays where it is.
        update(0);
        assert_eq!(model.read32(SLOW_SELECT * 4), 0x102);
    });
}

#[test]
fn a_refused_display_notice_passes_and_a_silent_controller_does_not() {
    on_model(1, |mac, design, model, hw| {
        let mut running = start(design, mac, hw).unwrap();
        model.refuse.set(Some(Message::NoDisplay as u32));
        design
            .displays_changed(hw, &mut running, Heads::default())
            .unwrap();
        model.answer.set(0);
        model.refuse.set(None);
        assert_eq!(
            design.displays_changed(hw, &mut running, Heads::default()),
            Err(Error::Controller(smc::Error::Timeout(Message::NoDisplay)))
        );
    });
}

#[test]
fn a_refused_fan_start_does_not_stop_the_start() {
    on_model(1, |mac, design, model, hw| {
        model.write32(FAN_DUTY * 4, 0xff);
        model.refuse.set(Some(Message::StartFanControl as u32));
        start(design, mac, hw).unwrap();
        assert_eq!((model.read32(FAN_CONTROL * 4) >> 11) & 7, 1);
    });
}

#[test]
fn a_switch_with_a_display_names_its_controller() {
    on_model(1, |mac, design, model, hw| {
        let mut running = start(design, mac, hw).unwrap();
        let soft = smc::Controller::new(model, hw.delay_us)
            .tables()
            .unwrap()
            .soft_registers;
        // The display controller's index and the two watermarks' words.
        let [index, low, high] = [0xc4, 0xc8, 0xcc].map(|at| soft + at);
        for word in [index, low, high] {
            model.set_word(word, 0xdead_beef);
        }
        design
            .displays_changed(hw, &mut running, Heads::default())
            .unwrap();
        assert_eq!(model.word(index), 0xdead_beef);
        // Hot first, so that the displays' change makes a switch.
        design
            .platform_limit_changed(hw, &mut running, true)
            .unwrap();
        model.set_word(index, 0xdead_beef);
        let heads = Heads {
            controllers: 0b10_0100,
            blank_us: 461,
        };
        design.displays_changed(hw, &mut running, heads).unwrap();
        // Hot, the levels are the same: nothing is switched.
        assert_eq!(model.word(index), 0xdead_beef);
        design
            .platform_limit_changed(hw, &mut running, false)
            .unwrap();
        assert_eq!(
            [index, low, high].map(|w| model.word(w)),
            [2, 0xdead_beef, 0xdead_beef]
        );
    });
}

/// A change to say.
#[derive(Clone, Copy)]
enum Say {
    Displays(Heads),
    Limit(bool),
    GpuHot(bool),
}

fn say(
    design: &Design<'_>,
    hw: &Hardware<'_, Registers>,
    running: &mut Running,
    what: Say,
) -> Result<Change, Error> {
    match what {
        Say::Displays(heads) => design.displays_changed(hw, running, heads),
        Say::Limit(on) => design.platform_limit_changed(hw, running, on),
        Say::GpuHot(hot) => design.gpu_heat_changed(hw, running, hot),
    }
}

/// Whether the last message left only the lowest level enabled.
fn held_low(model: &Model) -> bool {
    model.trace.borrow().iter().rev().find_map(|e| match e {
        Event::Message(m, argument) if *m == Message::SetEnabledLevels as u32 => Some(*argument),
        _ => None,
    }) == Some(1)
}

#[test]
fn only_a_change_of_levels_switches() {
    on_model(1, |mac, design, model, hw| {
        let mut running = start(design, mac, hw).unwrap();
        let mut step = |what| {
            model.trace.borrow_mut().clear();
            let change = say(design, hw, &mut running, what).unwrap();
            (change, messages(model))
        };
        let switched = |change| matches!(change, Change::Switched { .. });
        // The first always switches; the same again only tells the displays.
        assert!(switched(step(Say::Displays(Heads::default())).0));
        let notice = std::vec![Message::NoDisplay as u32];
        assert_eq!(
            step(Say::Displays(Heads::default())),
            (Change::Unchanged, notice)
        );
        // A display whose blank is long enough leaves the levels as they are.
        let long = Heads {
            controllers: 1,
            blank_us: 450,
        };
        let notice = std::vec![Message::HasDisplay as u32];
        assert_eq!(step(Say::Displays(long)), (Change::Unchanged, notice));
        // With a shorter one the memory clock may not change: new levels.
        let short = Heads {
            blank_us: 449,
            ..long
        };
        assert!(switched(step(Say::Displays(short)).0));
        // Hot, only the lowest level; staying hot says nothing more.
        let (change, _) = step(Say::Limit(true));
        assert!(matches!(change, Change::Switched { low_only: true, .. }));
        assert!(held_low(model));
        assert_eq!(step(Say::Limit(true)).0, Change::Unchanged);
        let (change, _) = step(Say::Limit(false));
        assert!(matches!(
            change,
            Change::Switched {
                low_only: false,
                ..
            }
        ));
        assert!(!held_low(model));
    });
}

#[test]
fn one_change_does_not_lift_what_another_said() {
    on_model(1, |mac, design, model, hw| {
        let mut running = start(design, mac, hw).unwrap();
        let mut step = |what| say(design, hw, &mut running, what).unwrap();
        // A limit on before anything else is said holds from the first
        // switch.
        assert!(matches!(
            step(Say::Limit(true)),
            Change::Switched { low_only: true, .. }
        ));
        // Neither the displays nor the GPU's own temperature lifts it.
        let display = Heads {
            controllers: 1,
            blank_us: 461,
        };
        for what in [
            Say::Displays(display),
            Say::GpuHot(false),
            Say::GpuHot(true),
            Say::Limit(false),
        ] {
            assert_eq!(step(what), Change::Unchanged);
            assert!(held_low(model));
        }
        // The GPU is still hot until it says otherwise.
        assert!(matches!(
            step(Say::GpuHot(false)),
            Change::Switched {
                low_only: false,
                ..
            }
        ));
    });
}

#[test]
fn a_switch_that_failed_is_made_again() {
    on_model(1, |mac, design, model, hw| {
        let mut running = start(design, mac, hw).unwrap();
        let mut again = || design.displays_changed(hw, &mut running, Heads::default());
        // Refused in the switch itself, then in the level setting after it.
        for refused in [Message::SwitchToSoftwareState, Message::SetForcedLevels] {
            model.refuse.set(Some(refused as u32));
            assert_eq!(
                again(),
                Err(Error::Controller(smc::Error::Refused(refused, FAILED)))
            );
        }
        model.refuse.set(None);
        assert!(matches!(again(), Ok(Change::Switched { .. })));
    });
}

/// The messages of one switch that must succeed.
fn switch_messages(
    mac: &Mac,
    design: &Design<'_>,
    model: &Model,
    hw: &Hardware<'_, Registers>,
    running: &mut Running,
) -> Vec<u32> {
    model.trace.borrow_mut().clear();
    design
        .switch(hw, running, &mac.plan(), Heads::default())
        .unwrap();
    messages(model)
}

#[test]
fn a_refused_long_term_average_is_given_up() {
    on_model(1, |mac, design, model, hw| {
        let mut running = start(design, mac, hw).unwrap();
        let enable = Message::EnableLongTermAverage as u32;
        let disable = Message::DisableLongTermAverage as u32;
        model.refuse.set(Some(enable));
        let first = switch_messages(mac, design, model, hw, &mut running);
        assert!(first.contains(&enable));
        model.refuse.set(None);
        let second = switch_messages(mac, design, model, hw, &mut running);
        assert!(!second.contains(&enable) && !second.contains(&disable));
        assert!(second.contains(&(Message::DisableActivityAccounting as u32)));
    });
}

#[test]
fn refused_disables_pass_and_a_refused_enable_stops_the_switch() {
    on_model(1, |mac, design, model, hw| {
        let mut running = start(design, mac, hw).unwrap();
        switch_messages(mac, design, model, hw, &mut running);
        for refused in [
            Message::DisableThermalEstimation,
            Message::DisableActivityAccounting,
            Message::DisableLongTermAverage,
        ] {
            model.refuse.set(Some(refused as u32));
            switch_messages(mac, design, model, hw, &mut running);
        }
        // Accounting went on before the estimate was refused, so the next
        // switch turns it off.
        let estimate = Message::EnableThermalEstimation;
        model.refuse.set(Some(estimate as u32));
        assert_eq!(
            design.switch(hw, &mut running, &mac.plan(), Heads::default()),
            Err(Error::Controller(smc::Error::Refused(estimate, FAILED)))
        );
        model.refuse.set(None);
        let next = switch_messages(mac, design, model, hw, &mut running);
        assert!(next.contains(&(Message::DisableActivityAccounting as u32)));
    });
}

#[test]
fn levels_are_allowed_all_or_the_lowest() {
    on_model(1, |mac, design, model, hw| {
        let mut running = start(design, mac, hw).unwrap();
        switch_messages(mac, design, model, hw, &mut running);
        let levels = u32::try_from(mac.plan().levels.len()).unwrap();
        for (low_only, enabled) in [(false, levels), (true, 1)] {
            model.trace.borrow_mut().clear();
            design.allow(hw, &running, low_only).unwrap();
            let last = *model.trace.borrow().last().unwrap();
            assert_eq!(
                last,
                Event::Message(Message::SetEnabledLevels as u32, enabled)
            );
        }
        assert_eq!(model.read32(reg::RESPONSE), 1);
    });
}
