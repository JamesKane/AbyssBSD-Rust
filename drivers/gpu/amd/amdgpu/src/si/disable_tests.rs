// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! Shutting power management down, against the controller model. No capture
//! covers it: the expected order is read from `si_dpm_disable` and what it
//! calls, and `radeon`'s copy of that function makes the same calls in the
//! same order. The two messages it adds (`StopFanControl`, `ResetToDefaults`)
//! have their numbers from `ppsmc.h` alone. These tests need the Mac Pro's
//! ROM and the controller's firmware, as `si::dpm_tests` do.

use core::cell::{Cell, RefCell};

use std::vec::Vec;

use super::dpm::{Error, Hardware, Heads, Running};
use super::dpm_tests::{Mac, Registers, model, on_model, start};
use super::smc::{self, CLOCK_DISABLE, IN_RESET, Message, indirect, reg};
use super::smc_tests::{Event, Model};
use crate::regs::Window;

/// Dword indices.
const GENERAL_POWER: u32 = 0x1e0;
const VOLTAGE_RESPONSE: u32 = 0x1ef;
const FAN_DUTY: usize = 0x1d6;
const FAN_CONTROL: u32 = 0x1d7;
const PLL_SPREAD: u32 = 0x188;
const BURST_TIME: u32 = 0xa02;
const ARBITER_CONFIG: u32 = 0x96f;
const ARBITER_REQUEST: u32 = 0x9fa;
/// Each arbiter set: its name, its two timing registers, and its burst
/// time's shift.
const SETS: [(u8, [u32; 2], u32); 4] = [
    (0x0a, [0x9dd, 0x9de], 0),
    (0x0b, [0x9fc, 0x9ff], 5),
    (0x0c, [0x9fd, 0xa00], 10),
    (0x0d, [0x9fe, 0xa01], 15),
];

/// What shutting down does, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// A register's dword index, written.
    Write(u32),
    Message(u32),
    /// The controller put into reset, and its clock stopped.
    Reset,
    ClockOff,
}

/// The model, keeping what is written to its ordinary registers and the
/// messages it is sent.
struct Recorder<'a> {
    model: &'a Model,
    /// The indirect pair's address.
    index: Cell<u32>,
    steps: RefCell<Vec<Step>>,
}

impl Window for Recorder<'_> {
    fn read32(&self, offset: usize) -> u32 {
        self.model.read32(offset)
    }

    fn write32(&self, offset: usize, value: u32) {
        if offset == reg::INDEX {
            self.index.set(value);
        }
        if offset == reg::DATA {
            let step = match self.index.get() {
                indirect::RESET_CNTL => (value & IN_RESET != 0).then_some(Step::Reset),
                indirect::CLOCK_CNTL => (value & CLOCK_DISABLE != 0).then_some(Step::ClockOff),
                _ => None,
            };
            self.steps.borrow_mut().extend(step);
        }
        if offset == reg::MESSAGE {
            self.steps.borrow_mut().push(Step::Message(value));
        } else if ![reg::INDEX, reg::DATA, reg::ACCESS_CNTL].contains(&offset) {
            let register = u32::try_from(offset / 4).unwrap();
            self.steps.borrow_mut().push(Step::Write(register));
        }
        self.model.write32(offset, value);
    }
}

fn running_on(model: &Model, hw: &Hardware<'_, Registers>) -> bool {
    smc::Controller::new(model, hw.delay_us).is_running()
}

/// Where the controller keeps the arbiter table.
fn arbiter_table(model: &Model, hw: &Hardware<'_, Registers>) -> u32 {
    smc::Controller::new(model, hw.delay_us)
        .tables()
        .unwrap()
        .memory_arbitration
}

/// Starts power management with a fan to take over, and makes one switch, so
/// that activity accounting is on.
fn started(
    mac: &Mac,
    design: &super::dpm::Design<'_>,
    model: &Model,
    hw: &Hardware<'_, Registers>,
) -> Running {
    model.write32(FAN_DUTY * 4, 0xff);
    // The fan's own mode and minimum before the controller takes it.
    model.write32(FAN_CONTROL as usize * 4, (3 << 11) | 0x42);
    let mut running = start(design, mac, hw).unwrap();
    design
        .displays_changed(hw, &mut running, Heads::default())
        .unwrap();
    model.trace.borrow_mut().clear();
    running
}

/// Shuts down through a recorder, and gives what was done.
fn disable(
    design: &super::dpm::Design<'_>,
    model: &Model,
    hw: &Hardware<'_, Registers>,
    running: Option<Running>,
) -> (Result<(), Vec<Error>>, Vec<Step>) {
    let recorder = Recorder {
        model,
        index: Cell::new(0),
        steps: RefCell::default(),
    };
    let recorded = Hardware {
        registers: &recorder,
        bios: hw.bios,
        delay_us: hw.delay_us,
    };
    let outcome = design.disable(&recorded, running);
    let steps = recorder.steps.take();
    (outcome, steps)
}

/// The messages among `steps`.
fn sent(steps: &[Step]) -> Vec<u32> {
    steps
        .iter()
        .filter_map(|s| match s {
            Step::Message(m) => Some(*m),
            Step::Write(_) | Step::Reset | Step::ClockOff => None,
        })
        .collect()
}

#[test]
fn shutting_down_is_the_references_steps_in_order() {
    on_model(1, |mac, design, model, hw| {
        let running = started(mac, design, model, hw);
        let (outcome, steps) = disable(design, model, hw, Some(running));
        assert_eq!(outcome, Ok(()));
        let w = Step::Write;
        let m = |message: Message| Step::Message(message as u32);
        assert_eq!(
            steps,
            [
                // The fan: its mode, its minimum, then the controller lets go.
                w(FAN_CONTROL),
                w(FAN_CONTROL),
                m(Message::StopFanControl),
                w(VOLTAGE_RESPONSE),
                // Thermal protection off.
                w(GENERAL_POWER),
                m(Message::PowerClampingInactive),
                m(Message::DisableThermalEstimation),
                m(Message::DisableActivityAccounting),
                m(Message::DisableLongTermAverage),
                // Spread spectrum, the protection bit again, power
                // management's own bit.
                w(PLL_SPREAD),
                w(GENERAL_POWER),
                w(GENERAL_POWER),
                w(GENERAL_POWER),
                m(Message::ResetToDefaults),
                // The reset's four reads come first (they write nothing);
                // only then the arbiter, from the second set to the first.
                Step::Reset,
                Step::ClockOff,
                w(SETS[0].1[0]),
                w(SETS[0].1[1]),
                w(BURST_TIME),
                w(ARBITER_CONFIG),
                w(ARBITER_REQUEST),
            ]
        );
        // The stop: reset, then the clock off, after the last message.
        let trace = model.trace.borrow();
        assert_eq!(
            trace[trace.len() - 2..],
            [Event::Reset(true), Event::Clock(false)]
        );
        assert!(!running_on(model, hw));
        let fan = model.read32(FAN_CONTROL as usize * 4);
        assert_eq!(((fan >> 11) & 7, fan & 0xff), (3, 0x42));
        assert_eq!(model.read32(ARBITER_REQUEST as usize * 4) & 0xff, 0x0a);
    });
}

/// What each register shutting down changes is left holding, from values in
/// which a wrong bit, or a bit set for cleared, shows.
#[test]
fn each_change_is_to_its_own_bits() {
    on_model(1, |mac, design, model, hw| {
        let running = started(mac, design, model, hw);
        let set = |register: u32, value| model.write32(register as usize * 4, value);
        let get = |register: u32| model.read32(register as usize * 4);
        set(VOLTAGE_RESPONSE, 0xffff_ffff);
        set(PLL_SPREAD, 0xffff_ffff);
        // Every bit on but thermal protection's, which is to be set.
        set(GENERAL_POWER, !(1 << 2));
        // The fan in its static mode, with other bits all on.
        set(FAN_CONTROL, !0x38ff | (1 << 11));
        assert_eq!(design.disable(hw, Some(running)), Ok(()));
        assert_eq!(get(VOLTAGE_RESPONSE), 0);
        // The engine's spread spectrum off.
        assert_eq!(get(PLL_SPREAD), !1);
        // Thermal protection's bit set; power management's own and spread
        // spectrum's cleared.
        assert_eq!(get(GENERAL_POWER), !(1 | (1 << 23)));
        // The mode (3) and minimum (0x42) as before the start.
        assert_eq!(get(FAN_CONTROL), !0x38ff | (3 << 11) | 0x42);
    });
}

#[test]
fn power_management_can_start_again_after_it() {
    on_model(1, |mac, design, model, hw| {
        let running = started(mac, design, model, hw);
        assert_eq!(design.disable(hw, Some(running)), Ok(()));
        let mut again = start(design, mac, hw).unwrap();
        design
            .displays_changed(hw, &mut again, Heads::default())
            .unwrap();
    });
}

#[test]
fn a_controller_that_refuses_or_is_silent_is_stopped_all_the_same() {
    let messages = [
        Message::StopFanControl,
        Message::PowerClampingInactive,
        Message::DisableThermalEstimation,
        Message::DisableActivityAccounting,
        Message::DisableLongTermAverage,
        Message::ResetToDefaults,
    ];
    for refused in messages {
        on_model(1, |mac, design, model, hw| {
            let running = started(mac, design, model, hw);
            model.refuse.set(Some(refused as u32));
            let (outcome, steps) = disable(design, model, hw, Some(running));
            let failure = Error::Controller(smc::Error::Refused(refused, 0xff));
            assert_eq!(outcome, Err(std::vec![failure]), "{refused:?}");
            assert_eq!(sent(&steps), messages.map(|m| m as u32));
            assert!(!running_on(model, hw));
            assert_eq!(steps.last(), Some(&Step::Write(ARBITER_REQUEST)));
        });
    }
    on_model(1, |mac, design, model, hw| {
        let running = started(mac, design, model, hw);
        model.answer.set(0);
        let (outcome, steps) = disable(design, model, hw, Some(running));
        assert_eq!(
            outcome,
            Err(messages
                .map(|m| Error::Controller(smc::Error::Timeout(m)))
                .to_vec())
        );
        assert!(!running_on(model, hw));
        assert_eq!(steps.last(), Some(&Step::Write(ARBITER_REQUEST)));
    });
}

#[test]
fn after_a_start_that_failed_there_is_nothing_saved_to_use() {
    on_model(1, |mac, design, model, hw| {
        // The start fails at its last message, the controller running.
        model.write32(FAN_DUTY * 4, 0xff);
        let prepared = design.prepare(&mac.firmware).unwrap();
        model
            .refuse
            .set(Some(Message::EnableThermalInterrupt as u32));
        assert!(design.enable(hw, &prepared).is_err());
        assert!(running_on(model, hw));
        model.refuse.set(None);
        let (outcome, steps) = disable(design, model, hw, None);
        assert_eq!(outcome, Ok(()));
        assert!(!running_on(model, hw));
        assert_eq!(steps[0], Step::Message(Message::StopFanControl as u32));
        assert_eq!(
            sent(&steps),
            [
                Message::StopFanControl,
                Message::PowerClampingInactive,
                Message::ResetToDefaults
            ]
            .map(|m| m as u32)
        );
        assert!(!steps.contains(&Step::Write(FAN_CONTROL)));
        // The arbiter table was uploaded, naming the second set.
        assert_eq!(steps.last(), Some(&Step::Write(ARBITER_REQUEST)));
    });
}

#[test]
fn a_controller_that_does_not_run_is_left_alone() {
    on_model(1, |_, design, model, hw| {
        let (outcome, steps) = disable(design, model, hw, None);
        assert_eq!((outcome, steps), (Ok(()), Vec::new()));
        assert_eq!(*model.trace.borrow(), []);
    });
}

#[test]
fn the_arbiter_goes_back_from_whichever_set_the_controller_names() {
    for (name, from, shift) in SETS {
        on_model(1, |mac, design, model, hw| {
            let running = started(mac, design, model, hw);
            let table = arbiter_table(model, hw);
            let word = model.word(table);
            model.set_word(table, (word & 0x00ff_ffff) | u32::from(name) << 24);
            // Each set holds its own timings and burst time.
            let mut bursts = 0;
            for (other, timings, at) in SETS {
                for (i, register) in timings.into_iter().enumerate() {
                    let value = u32::from(other) << 8 | u32::try_from(i).unwrap();
                    model.write32(register as usize * 4, value);
                }
                bursts |= u32::from(other) << at;
            }
            model.write32(BURST_TIME as usize * 4, bursts);
            let (outcome, steps) = disable(design, model, hw, Some(running));
            assert_eq!(outcome, Ok(()));
            if name == 0x0a {
                // Already there: nothing of the arbiter's is written.
                assert!(!steps.contains(&Step::Write(ARBITER_REQUEST)));
                return;
            }
            let [first, first_2] = SETS[0].1.map(|r| model.read32(r as usize * 4));
            let [from_1, from_2] = from.map(|r| model.read32(r as usize * 4));
            assert_eq!((first, first_2), (from_1, from_2), "{name:#x}");
            assert_eq!(first, u32::from(name) << 8);
            // Its burst time to the first's place, the others kept.
            let burst = model.read32(BURST_TIME as usize * 4);
            let expected = (bursts & !0x1f) | ((bursts >> shift) & 0x1f);
            assert_eq!(burst, expected, "{name:#x}");
            assert_eq!(model.read32(ARBITER_REQUEST as usize * 4) & 0xff, 0x0a);
        });
    }
}

#[test]
fn a_set_the_table_cannot_name_is_reported_after_the_stop() {
    on_model(1, |mac, design, model, hw| {
        let running = started(mac, design, model, hw);
        let table = arbiter_table(model, hw);
        model.set_word(table, 0x0700_0000);
        let (outcome, steps) = disable(design, model, hw, Some(running));
        assert_eq!(outcome, Err(std::vec![Error::UnknownRegisterSet(7)]));
        assert!(!running_on(model, hw));
        assert!(!steps.contains(&Step::Write(ARBITER_REQUEST)));
    });
}

#[test]
fn the_fans_steps_go_with_the_fan() {
    // A fan of no maximum duty was never taken over: nothing to restore,
    // and the controller is told to stop all the same.
    on_model(1, |mac, design, model, hw| {
        let running = start(design, mac, hw).unwrap();
        let (outcome, steps) = disable(design, model, hw, Some(running));
        assert_eq!(outcome, Ok(()));
        assert!(!steps.contains(&Step::Write(FAN_CONTROL)));
        assert_eq!(steps[0], Step::Message(Message::StopFanControl as u32));
    });
    // No fan at all: nothing of it.
    let Some(mut mac) = Mac::read() else {
        return;
    };
    assert!(!mac.power.no_fan, "the Mac's board has a fan");
    mac.power.no_fan = true;
    let clocks = super::clocks::Clocks::new(&mac.image).unwrap();
    let design = mac.design(&clocks, 1);
    let model = model();
    let bios = Registers::default();
    let delay = |_| {};
    let hw = Hardware {
        registers: &model,
        bios: &bios,
        delay_us: &delay,
    };
    model.write32(FAN_DUTY * 4, 0xff);
    let running = start(&design, &mac, &hw).unwrap();
    let (outcome, steps) = disable(&design, &model, &hw, Some(running));
    assert_eq!(outcome, Ok(()));
    assert!(!steps.contains(&Step::Write(FAN_CONTROL)));
    assert!(!sent(&steps).contains(&(Message::StopFanControl as u32)));
}

/// What shutting down does not put back: the ordinary registers that hold
/// something else after a start, a switch and a shutdown than before the
/// start. (The model keeps no register the sequences only read.) Listed in
/// docs/GRAPHICS.md section 18.26.
#[test]
fn what_a_shutdown_leaves_changed() {
    on_model(1, |mac, design, model, hw| {
        model.write32(FAN_DUTY * 4, 0xff);
        let before = model.registers();
        let mut running = start(design, mac, hw).unwrap();
        design
            .displays_changed(hw, &mut running, Heads::default())
            .unwrap();
        assert_eq!(design.disable(hw, Some(running)), Ok(()));
        let after = model.registers();
        let left: Vec<u32> = after
            .iter()
            .filter(|(at, value)| before.get(at).copied().unwrap_or(0) != **value)
            .map(|(at, _)| *at)
            // Ordinary registers: not the indirect space.
            .filter(|at| *at < indirect::RESET_CNTL as usize)
            .map(|at| u32::try_from(at / 4).unwrap())
            .collect();
        std::println!("left changed: {left:x?}");
        assert_eq!(left, LEFT_CHANGED);
    });
}

#[rustfmt::skip]
const LEFT_CHANGED: [u32; 31] = [
    // The deep sleep clock: the autoscaler and its divider.
    0x18b, 0x19c,
    // The thermal controller: the event source and trip point, the
    // interrupt's range and masks.
    0x1c0, 0x1c2,
    // The fan's tachometer settings (its mode and minimum are put back).
    0x1d7, 0x1dc,
    // Power management's control (static power management and voltage
    // control stay on) and the activity and trend timers.
    0x1e0, 0x1e1,
    0x1f0, 0x1f1, 0x1f2, 0x1f3, 0x1f4, 0x1f5, 0x1f6, 0x1f7,
    0x1f8, 0x1f9, 0x1fa, 0x1fb, 0x1fc, 0x1fd, 0x1fe,
    0x1ff, 0x201, 0x203,
    // The display gaps, the last message's argument and the estimate's
    // window.
    0x20a, 0x221, 0x22e,
    // The arbiter's clock gating and its request, naming the first set.
    0x96f, 0x9fa,
];
