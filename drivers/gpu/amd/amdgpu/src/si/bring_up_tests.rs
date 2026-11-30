// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! The start on request: against the controller model, every refusal writes
//! nothing but the controller's index register and each step's failure
//! leaves the controller stopped; against the Mac's logs, the function's
//! steps are the machine's accesses in order. Both need the Mac Pro's ROM
//! and firmware; the second the third capture too.

use core::cell::{Cell, RefCell};

use std::boxed::Box;
use std::vec::Vec;

use super::bring_up::{Event, Failure, Files, Machine, Pictures, Power, Refusal, Step, StepError};
use super::dpm::{self, Heads};
use super::dpm_tests::{Mac, Registers};
use super::early_tests::{self, Line};
use super::firmware;
use super::memory_engine;
use super::replay_tests;
use super::smc::{self, Message, reg};
use super::smc_tests::Model;
use crate::regs::Window;

/// What is done to a good model GPU.
type Break = Box<dyn Fn(&Model)>;
/// An 8 GT/s link's status.
const LINK: u16 = 0x1103;

fn files() -> Option<Files> {
    let roms = std::env::var("AMDGPU_SI_VBIOS_DIR").ok()?;
    let firmware_dir = std::env::var("AMDGPU_SI_FIRMWARE_DIR").ok()?;
    let read = |path| std::fs::read(path).unwrap();
    Some(Files {
        rom: read(std::format!("{roms}/vbios-gpu0.rom")),
        controller: read(std::format!("{firmware_dir}/{}", firmware::file::SMC)),
        memory: read(std::format!("{firmware_dir}/{}", firmware::file::MC)),
    })
}

/// A model GPU as the Mac's firmware leaves one with no display, but that
/// its memory engine, once loaded, reports its training done at once.
fn gpu() -> Model {
    let model = Model::new();
    for (register, value) in [
        (0x150a, 0x1800),
        (0xa80, 0x5000_66aa),
        (0x5cd, 0x0002_0000),
        (0x1559, 0x1006_7981),
        (0x5d, 0x2ad2),
        (0xa3a, 0xc000_00e0),
        (0xf86, 0x0108_0000),
        (0x1b9c, 0x0040_0110),
    ] {
        model.write32(register * 4, value);
    }
    model
}

/// The model, noting what is written to it.
struct Watched<'a> {
    model: &'a Model,
    /// Offsets written, but for the indirect pair's address.
    writes: RefCell<Vec<usize>>,
}

impl Window for Watched<'_> {
    fn read32(&self, offset: usize) -> u32 {
        self.model.read32(offset)
    }
    fn write32(&self, offset: usize, value: u32) {
        if offset != reg::INDEX {
            self.writes.borrow_mut().push(offset);
        }
        self.model.write32(offset, value);
    }
}

struct Bench<'a> {
    watched: Watched<'a>,
    bios: Registers,
    link: Cell<Option<u16>>,
    events: RefCell<Vec<Event>>,
    /// Advances only as it is waited on.
    now: Cell<u64>,
    pictures: Cell<Pictures>,
    /// What each start that was not refused said of watching.
    to_watch: RefCell<Vec<bool>>,
}

impl<'a> Bench<'a> {
    fn new(model: &'a Model) -> Self {
        Self {
            watched: Watched {
                model,
                writes: RefCell::default(),
            },
            bios: Registers::default(),
            link: Cell::new(Some(LINK)),
            events: RefCell::default(),
            now: Cell::new(0),
            pictures: Cell::new(Pictures::Refused),
            to_watch: RefCell::default(),
        }
    }

    fn with<T>(&self, run: impl FnOnce(&Machine<'_, Registers>) -> T) -> T {
        let delay = |us| self.now.set(self.now.get() + us);
        let now = || self.now.get();
        let report = |e| self.events.borrow_mut().push(e);
        run(&Machine {
            registers: &self.watched,
            bios: &self.bios,
            link_status: self.link.get(),
            delay_us: &delay,
            now_us: &now,
            report: &report,
        })
    }

    fn start(&self, power: &mut Power, files: Files, last: Option<Step>) -> Result<(), Refusal> {
        let pictures = self.pictures.get();
        let watched = self.with(|m| power.start(m, files, last, pictures))?;
        self.to_watch.borrow_mut().push(watched);
        Ok(())
    }

    fn running(&self) -> bool {
        let delay = |_| {};
        smc::Controller::new(self.watched.model, &delay).is_running()
    }
}

#[test]
fn every_refusal_comes_before_any_write() {
    let Some(_) = files() else {
        return;
    };
    let set = |register: usize, value: u32| move |m: &Model| m.write32(register * 4, value);
    let cases: Vec<(Break, Refusal)> = std::vec![
        (Box::new(set(0x150a, u32::MAX)), Refusal::Silent),
        (Box::new(set(0x150a, 0)), Refusal::NotPosted),
        (Box::new(set(0xa80, u32::MAX)), Refusal::Silent),
        (Box::new(set(0xa80, 0x3000_0000)), Refusal::NotGddr5),
        (Box::new(set(0xf80, 1)), Refusal::InterruptsOn),
        (Box::new(set(0xf86, 0x0108_0001)), Refusal::InterruptsOn),
        (Box::new(set(0xf86, u32::MAX)), Refusal::Silent),
        (Box::new(set(0x1b9c, 1)), Refusal::DisplaysOn(1)),
        // The sixth, saying only that it is scanning out.
        (
            Box::new(set(0x1b9c + 0x2f00, 1 << 16)),
            Refusal::DisplaysOn(1 << 5)
        ),
        (Box::new(set(0x1b9c + 0x300, u32::MAX)), Refusal::Silent),
        (
            Box::new(set(0xa80, 0x5800_0000)),
            Refusal::MemoryEngine(memory_engine::Error::OtherMemory)
        ),
        // A memory engine left running, trained or not, or a running run list
        // controller: some driver has been here since power on.
        (
            Box::new(set(0xa32, 1)),
            Refusal::NotCold {
                memory_engine: true,
                run_list: false
            }
        ),
        (
            Box::new(set(0x30c0, 1)),
            Refusal::NotCold {
                memory_engine: false,
                run_list: true
            }
        ),
        (Box::new(set(0x1559, u32::MAX)), Refusal::Silent),
    ];
    for (break_it, expected) in cases {
        let model = gpu();
        break_it(&model);
        let bench = Bench::new(&model);
        let mut power = Power::default();
        let refused = bench.start(&mut power, files().unwrap(), Some(Step::FirstSwitch));
        assert_eq!(refused, Err(expected.clone()));
        assert_eq!(*bench.watched.writes.borrow(), [], "{expected:?}");
        assert!(matches!(power, Power::Untouched));
        // A refusal for a picture says first what the picture is; its frames
        // do not advance on the model, so its blank is not measured.
        let said = match expected {
            Refusal::DisplaysOn(controllers) => std::vec![Event::Displays(Heads {
                controllers,
                blank_us: 0,
            })],
            _ => Vec::new(),
        };
        assert_eq!(*bench.events.borrow(), said);
    }
}

#[test]
fn the_link_a_running_controller_and_bad_files_are_refused() {
    let Some(_) = files() else {
        return;
    };
    let refused = |model: &Model, link, files: Files| {
        let bench = Bench::new(model);
        bench.link.set(link);
        let mut power = Power::default();
        let outcome = bench.start(&mut power, files, Some(Step::FirstSwitch));
        assert_eq!(*bench.watched.writes.borrow(), [], "{outcome:?}");
        outcome.unwrap_err()
    };
    let model = gpu();
    let bad = |change: fn(&mut Files)| {
        let mut f = files().unwrap();
        change(&mut f);
        f
    };
    assert_eq!(refused(&model, None, files().unwrap()), Refusal::Link(None));
    assert_eq!(
        refused(&model, Some(0x1101), files().unwrap()),
        Refusal::Link(Some(0))
    );
    assert_eq!(
        refused(&model, Some(LINK), bad(|f| f.rom.truncate(100))),
        Refusal::VideoBios("image")
    );
    assert_eq!(
        refused(&model, Some(LINK), bad(|f| f.controller.truncate(100))),
        Refusal::Firmware(firmware::file::SMC)
    );
    assert_eq!(
        refused(&model, Some(LINK), bad(|f| f.memory.truncate(100))),
        Refusal::Firmware(firmware::file::MC)
    );
    let delay = |_| {};
    smc::Controller::new(&model, &delay).start().unwrap();
    assert_eq!(
        refused(&model, Some(LINK), files().unwrap()),
        Refusal::ControllerRunning
    );
}

#[test]
fn the_checks_alone_write_nothing_and_may_be_made_again() {
    let Some(_) = files() else {
        return;
    };
    let model = gpu();
    let bench = Bench::new(&model);
    let mut power = Power::default();
    for _ in 0..2 {
        assert_eq!(bench.start(&mut power, files().unwrap(), None), Ok(()));
    }
    assert!(matches!(power, Power::Untouched));
    assert_eq!(*bench.watched.writes.borrow(), []);
    assert_eq!(*bench.events.borrow(), [Event::Checked, Event::Checked]);
    assert_eq!(*bench.to_watch.borrow(), [false, false]);
}

#[test]
fn a_whole_run_is_each_step_in_order_and_there_is_only_one() {
    let Some(_) = files() else {
        return;
    };
    let model = gpu();
    let bench = Bench::new(&model);
    let mut power = Power::default();
    let all = Some(Step::FirstSwitch);
    assert_eq!(bench.start(&mut power, files().unwrap(), all), Ok(()));
    assert!(matches!(power, Power::Running(_)), "{power:?}");
    assert!(bench.running());
    let mut expected = std::vec![Event::Checked];
    expected.extend(Step::ALL.map(Event::Before));
    assert_eq!(*bench.events.borrow(), expected);
    // To be watched, and said once: the next call is refused.
    assert_eq!(*bench.to_watch.borrow(), [true]);
    assert_eq!(
        bench.start(&mut power, files().unwrap(), None),
        Err(Refusal::AlreadyRun)
    );
    bench.with(|m| power.shut_down(m));
    assert!(matches!(power, Power::ShutDown(Ok(()))), "{power:?}");
    assert!(!bench.running());
    assert_eq!(
        bench.start(&mut power, files().unwrap(), all),
        Err(Refusal::AlreadyRun)
    );
}

#[test]
fn a_run_stops_where_it_is_told_to() {
    let Some(_) = files() else {
        return;
    };
    for last in [Step::Golden, Step::MemoryEngine, Step::SetUp, Step::Enable] {
        let model = gpu();
        let bench = Bench::new(&model);
        let mut power = Power::default();
        assert_eq!(
            bench.start(&mut power, files().unwrap(), Some(last)),
            Ok(())
        );
        // Short of the first switch there is nothing to watch.
        assert_eq!(*bench.to_watch.borrow(), [false], "{last:?}");
        let made = Step::ALL.iter().filter(|s| **s <= last).count();
        assert_eq!(bench.events.borrow().len(), 1 + made, "{last:?}");
        if last == Step::Enable {
            // Started: it runs, and shutting down stops it.
            assert!(matches!(power, Power::Running(_)));
            assert!(bench.running());
            bench.with(|m| power.shut_down(m));
            assert!(matches!(power, Power::ShutDown(Ok(()))));
        } else {
            assert!(matches!(power, Power::Stopped(s) if s == last), "{power:?}");
            // Nothing to shut down: shutting down writes nothing.
            bench.watched.writes.borrow_mut().clear();
            bench.with(|m| power.shut_down(m));
            assert!(matches!(power, Power::Stopped(_)));
            assert_eq!(*bench.watched.writes.borrow(), []);
        }
        assert!(!bench.running());
        assert_eq!(
            bench.start(&mut power, files().unwrap(), None),
            Err(Refusal::AlreadyRun)
        );
    }
}

#[test]
fn a_step_that_fails_leaves_the_controller_stopped() {
    let Some(_) = files() else {
        return;
    };
    let fails = |prepare: fn(&Model)| {
        let model = gpu();
        prepare(&model);
        let bench = Bench::new(&model);
        let mut power = Power::default();
        let all = Some(Step::FirstSwitch);
        assert_eq!(bench.start(&mut power, files().unwrap(), all), Ok(()));
        assert_eq!(*bench.to_watch.borrow(), [false]);
        assert!(!bench.running());
        let Power::Failed(failure) = &power else {
            panic!("{power:?}");
        };
        let failure = failure.clone();
        bench.watched.writes.borrow_mut().clear();
        bench.with(|m| power.shut_down(m));
        assert_eq!(*bench.watched.writes.borrow(), []);
        failure
    };
    assert_eq!(
        fails(|m| m.write32(0xa3a * 4, 0xe0)),
        Failure {
            step: Step::MemoryEngine,
            error: StepError::MemoryEngine(memory_engine::Error::Training(0xe0)),
            shutdown: Ok(()),
        }
    );
    for (step, message) in [
        (Step::Enable, Message::EnableThermalInterrupt),
        (Step::FirstSwitch, Message::SwitchToSoftwareState),
    ] {
        // Refused once the step reaches it.
        let failure = match step {
            Step::Enable => fails(|m| {
                m.refuse.set(Some(Message::EnableThermalInterrupt as u32));
            }),
            _ => fails(|m| {
                m.refuse.set(Some(Message::SwitchToSoftwareState as u32));
            }),
        };
        assert_eq!(failure.step, step);
        assert_eq!(
            failure.error,
            StepError::PowerManagement(dpm::Error::Controller(smc::Error::Refused(message, 0xff)))
        );
        assert_eq!(failure.shutdown, Ok(()));
    }
}

/// The GPU at bus 6 as the checks see it, then the machine's logs, changing
/// source as the function announces each step.
struct Logged<'a> {
    step: Cell<Option<Step>>,
    checks: Model,
    golden: early_tests::Replay<'a>,
    loader: early_tests::Loader<'a>,
    power: &'a replay_tests::Replay,
}

impl Window for Logged<'_> {
    fn read32(&self, offset: usize) -> u32 {
        match self.step.get() {
            None => self.checks.read32(offset),
            Some(Step::Golden) => self.golden.read32(offset),
            Some(Step::MemoryEngine) => self.loader.read32(offset),
            Some(_) => self.power.read32(offset),
        }
    }
    fn write32(&self, offset: usize, value: u32) {
        match self.step.get() {
            None => {
                assert_eq!(offset, reg::INDEX, "a check wrote");
                self.checks.write32(offset, value);
            }
            Some(Step::Golden) => self.golden.write32(offset, value),
            Some(Step::MemoryEngine) => self.loader.write32(offset, value),
            Some(_) => self.power.write32(offset, value),
        }
    }
}

/// The bus 6 GPU through the one function: the golden settings, the memory
/// engine's loading, then power management's start, first switch and thermal
/// range are the machine's accesses, in that order. (That GPU's trace has
/// the range set again right after the first switch; the other's does it
/// later. Its display, which was on, is presented to the checks as off.)
#[test]
fn the_function_makes_the_machines_accesses_in_order() {
    let (Ok(capture), Some(mut files), Some(mac)) =
        (std::env::var("AMDGPU_SI_CAPTURE_DIR"), files(), Mac::read())
    else {
        return;
    };
    let (Some(early), firmware_state) = (early_tests::early(6), early_tests::firmware_state(6))
    else {
        return;
    };
    let roms = std::env::var("AMDGPU_SI_VBIOS_DIR").unwrap();
    files.rom = std::fs::read(std::format!("{roms}/vbios-gpu1.rom")).unwrap();
    drop(mac);

    let power = replay_tests::Replay::read_file(&std::format!("{capture}/si-smclog-load.txt"), 6);
    power.start_after_the_probe();
    // What the checks read: what the firmware left, then what the reference
    // first read, with the display off, `IH_CNTL` as its interrupt setup
    // found it, and this GPU's leakage.
    let checks = Model::new();
    for (register, value) in power.first_values() {
        checks.write32(register as usize * 4, value);
    }
    for (register, value) in &firmware_state {
        checks.write32(*register as usize * 4, *value);
    }
    for (register, value) in [(0x5d, 0x2d12), (0xf86, 0x0108_0000), (0x4a9c, 0x0040_0310)] {
        checks.write32(register * 4, value);
    }
    let logged = Logged {
        step: Cell::new(None),
        checks,
        golden: early_tests::Replay::after(&early, "common hw init"),
        loader: early_tests::Loader::at_the_load(&early, firmware_state[&0xa80]),
        power: &power,
    };
    let table = replay_tests::Table(&power);
    let delay = |_| {};
    let report = |e| {
        if let Event::Before(step) = e {
            logged.step.set(Some(step));
        }
        assert_ne!(e, Event::ClocksChanged);
    };
    let now = || 0;
    let machine = Machine {
        registers: &logged,
        bios: &table,
        link_status: Some(LINK),
        delay_us: &delay,
        now_us: &now,
        report: &report,
    };
    let mut state = Power::default();
    let watched = state.start(&machine, files, Some(Step::FirstSwitch), Pictures::Refused);
    assert_eq!(watched, Ok(true));
    assert!(matches!(state, Power::Running(_)), "{state:?}");
    // Each step used its part of the logs to the end: what follows the
    // golden settings is the memory block reading the memory's kind, what
    // follows the load is its address translation, and what follows the
    // first switch's thermal range is the next display update.
    assert!(matches!(logged.golden.peek(), Line::Read(0xa80, _)));
    assert!(matches!(logged.loader.peek(), Line::Write(0x819, _)));
    assert!(power.next_reads(0x20a));
}

/// If the clock registers are not what the checks read by the time `set_up`
/// reads them, the run says so and uses the later ones.
#[test]
fn clocks_that_change_before_set_up_are_said_and_used() {
    /// The engine clock's function register.
    const ENGINE_PLL_CONTROL: usize = 0x180;
    /// Writes to the memory engine's program port change it.
    struct Changing<'a>(Watched<'a>);
    impl Window for Changing<'_> {
        fn read32(&self, offset: usize) -> u32 {
            self.0.read32(offset)
        }
        fn write32(&self, offset: usize, value: u32) {
            if offset == 0xa33 * 4 {
                self.0.model.write32(ENGINE_PLL_CONTROL * 4, 0x4000_0000);
            }
            self.0.write32(offset, value);
        }
    }
    let Some(_) = files() else {
        return;
    };
    let run = |changes: bool| {
        let model = gpu();
        let watched = Watched {
            model: &model,
            writes: RefCell::default(),
        };
        let changing = Changing(watched);
        let bios = Registers::default();
        let delay = |_| {};
        let events = RefCell::new(Vec::new());
        let report = |e| events.borrow_mut().push(e);
        let now = || 0;
        let registers: &dyn Window = if changes { &changing } else { &changing.0 };
        let machine = Machine {
            registers,
            bios: &bios,
            link_status: Some(LINK),
            delay_us: &delay,
            now_us: &now,
            report: &report,
        };
        let mut power = Power::default();
        let all = Some(Step::FirstSwitch);
        power
            .start(&machine, files().unwrap(), all, Pictures::Refused)
            .unwrap();
        assert!(matches!(power, Power::Running(_)), "{power:?}");
        // The state table the controller was given, whose levels carry the
        // clock registers.
        let table = smc::Controller::new(&model, &delay).tables().unwrap().state;
        let words: Vec<u32> = (0..753).map(|i| model.word(table + 4 * i)).collect();
        (events.into_inner(), words)
    };
    let (quiet, unchanged) = run(false);
    let (events, changed) = run(true);
    assert!(!quiet.contains(&Event::ClocksChanged));
    let at = events
        .iter()
        .position(|e| *e == Event::ClocksChanged)
        .unwrap();
    assert_eq!(events[at - 1], Event::Before(Step::SetUp));
    assert_ne!(changed, unchanged);
}

/// Where the controller model keeps the temperature register.
const TEMPERATURE: usize = 0x1c5 * 4;

/// The messages sent since the last call.
fn sent(model: &Model) -> Vec<u32> {
    model
        .trace
        .borrow_mut()
        .drain(..)
        .filter_map(|e| match e {
            super::smc_tests::Event::Message(m, _) => Some(m),
            _ => None,
        })
        .collect()
}

#[test]
fn a_picture_is_run_on_only_when_asked_and_is_said_after_the_first_switch() {
    let Some(_) = files() else {
        return;
    };
    let model = gpu();
    model.write32(0x1b9c * 4, 1);
    let bench = Bench::new(&model);
    bench.pictures.set(Pictures::Allowed);
    let mut power = Power::default();
    let all = Some(Step::FirstSwitch);
    assert_eq!(bench.start(&mut power, files().unwrap(), all), Ok(()));
    assert!(matches!(power, Power::Running(_)), "{power:?}");
    let found = Heads {
        controllers: 1,
        blank_us: 0,
    };
    assert_eq!(bench.events.borrow()[0], Event::Displays(found));
    // No display at the first switch, then the one there is; its blank is
    // unknown, so the levels change with it.
    let notices: Vec<u32> = sent(&model)
        .into_iter()
        .filter(|m| [Message::NoDisplay as u32, Message::HasDisplay as u32].contains(m))
        .collect();
    assert_eq!(
        notices,
        [
            Message::NoDisplay as u32,
            Message::NoDisplay as u32,
            Message::HasDisplay as u32
        ]
    );
}

#[test]
fn watching_says_only_what_changes() {
    let Some(_) = files() else {
        return;
    };
    let model = gpu();
    model.write32(TEMPERATURE, 0x7a3d);
    let bench = Bench::new(&model);
    let mut power = Power::default();
    // Nothing to watch before a run.
    assert_eq!(bench.with(|m| power.supervise(m, true)), None);
    let all = Some(Step::FirstSwitch);
    assert_eq!(bench.start(&mut power, files().unwrap(), all), Ok(()));
    sent(&model);
    let mut look = |limit| {
        let look = bench.with(|m| power.supervise(m, limit)).unwrap().unwrap();
        let said = (look.gpu_heat.map(|c| c.0), look.platform_limit.map(|c| c.0));
        (said, sent(&model))
    };
    let set = |degrees: u32| model.write32(TEMPERATURE, degrees << 9);
    // Cool, no limit: nothing is sent, look after look.
    for _ in 0..3 {
        assert_eq!(look(false), ((None, None), Vec::new()));
    }
    // The limit comes on while cool: only the limit is said.
    assert_eq!(look(true).0, (None, Some(true)));
    assert_eq!(look(true), ((None, None), Vec::new()));
    // And goes while warm: the GPU is taken to be hot, so nothing rises.
    set(95);
    let (said, messages) = look(false);
    assert_eq!(said, (Some(true), Some(false)));
    assert!(!messages.contains(&(Message::SwitchToSoftwareState as u32)));
    // It stays held back until below the low point.
    set(90);
    assert_eq!(look(false), ((None, None), Vec::new()));
    set(89);
    let (said, messages) = look(false);
    assert_eq!(said, (Some(false), None));
    assert!(messages.contains(&(Message::SwitchToSoftwareState as u32)));
    // Hot of itself only at the high point.
    set(119);
    assert_eq!(look(false), ((None, None), Vec::new()));
    set(120);
    assert_eq!(look(false).0, (Some(true), None));
    // No reading keeps it held back.
    model.write32(TEMPERATURE, u32::MAX);
    assert_eq!(look(false), ((None, None), Vec::new()));
}

#[test]
fn a_switch_that_fails_while_watching_shuts_down() {
    let Some(_) = files() else {
        return;
    };
    let model = gpu();
    let bench = Bench::new(&model);
    let mut power = Power::default();
    let all = Some(Step::FirstSwitch);
    assert_eq!(bench.start(&mut power, files().unwrap(), all), Ok(()));
    let refused = Message::SwitchToSoftwareState;
    model.refuse.set(Some(refused as u32));
    let looked = bench.with(|m| power.supervise(m, true));
    let error = dpm::Error::Controller(smc::Error::Refused(refused, 0xff));
    assert_eq!(looked, Some(Err(error)));
    assert!(
        matches!(&power, Power::Abandoned { error: e, shutdown: Ok(()) } if *e == error),
        "{power:?}"
    );
    assert!(!bench.running());
    // Nothing more is watched.
    assert_eq!(bench.with(|m| power.supervise(m, false)), None);
}

#[test]
fn a_run_stopped_before_the_first_switch_is_not_watched() {
    let Some(_) = files() else {
        return;
    };
    let model = gpu();
    let bench = Bench::new(&model);
    let mut power = Power::default();
    let last = Some(Step::Enable);
    assert_eq!(bench.start(&mut power, files().unwrap(), last), Ok(()));
    sent(&model);
    assert_eq!(bench.with(|m| power.supervise(m, true)), None);
    assert_eq!(sent(&model), []);
}
