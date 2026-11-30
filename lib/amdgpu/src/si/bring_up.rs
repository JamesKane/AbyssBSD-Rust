// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! Starting power management on a GPU, on request: the checks, then each
//! step in order, in one place, so a caller cannot misplace one
//! (docs/GRAPHICS.md section 18.27).
//!
//! [`Power`] is the GPU's lifecycle. Its checks refuse before anything is
//! written (but for the controller's index register, which asking whether the
//! controller runs takes). One run that writes is allowed: [`Power`] refuses
//! another, and after a warm reboot, which forgets it, the checks refuse a
//! GPU that is not as it was at power on. So after a failure, a stop partway
//! or a shutdown, only a power cycle starts again.
//!
//! While power management runs, [`Power::supervise`] is to be called every
//! so often, and when the Mac's power limit changes.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::clocks::{ClockRegisters, Clocks};
use super::display;
use super::dpm::{self, Design, Hardware, Heads, RegisterIo, Running};
use super::firmware;
use super::firmware_info::BootDefaults;
use super::golden;
use super::leakage_access::{self, LeakageOnly};
use super::memory_engine;
use super::powerplay::PowerPlay;
use super::smc::Controller;
use super::state::{self, Board};
use super::survey::{self, Engines};
use super::tables::VoltageTables;
use super::thermal::{Look, Watch};
use super::voltage::{LeakageVoltages, Millivolts};
use super::voltage_objects::VoltageObjects;
use super::{Presence, is_gddr5, pcie_speed_from_status};
use crate::atom;
use crate::regs::Window;
use crate::vbios::Image;

/// Dword indices the checks read.
mod reg {
    pub(super) const MEMORY_MISC: u32 = 0xa80;
    /// `IH_CNTL`, whose bit 0 lets the GPU raise interrupts.
    pub(super) const INTERRUPT_CONTROL: u32 = 0xf86;
}

/// The link speed the machine's tables were made at: 8 GT/s.
const LINK_8_GT: u8 = 2;

/// A step that writes, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    /// The golden settings.
    Golden,
    /// The memory engine's firmware and training.
    MemoryEngine,
    /// The clock registers read, static power management on.
    SetUp,
    /// Power management started.
    Enable,
    /// The first switch, with no display, the thermal range again, then the
    /// displays there are.
    FirstSwitch,
}

impl Step {
    /// In order.
    pub const ALL: [Self; 5] = [
        Self::Golden,
        Self::MemoryEngine,
        Self::SetUp,
        Self::Enable,
        Self::FirstSwitch,
    ];

    /// Counting from 1.
    #[must_use]
    pub fn from_number(n: i32) -> Option<Self> {
        let at = usize::try_from(n).ok()?.checked_sub(1)?;
        Self::ALL.get(at).copied()
    }
}

/// Why a GPU was left alone. Nothing but the controller's index register was
/// written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A run that wrote has been made since this kernel started.
    AlreadyRun,
    /// Not as the firmware leaves it at power on: the memory engine or the
    /// run list controller runs, so some driver, this one before a warm
    /// reboot included, has been at the GPU.
    NotCold {
        memory_engine: bool,
        run_list: bool,
    },
    /// A register the checks need reads all ones.
    Silent,
    /// The firmware did not initialise it.
    NotPosted,
    /// The link's speed, as the power tables number it: not 8 GT/s.
    Link(Option<u8>),
    NotGddr5,
    /// The interrupt ring or the GPU's interrupts are on, and nothing here
    /// handles one.
    InterruptsOn,
    /// Display controllers are on, a bit each, and runs on a GPU with a
    /// picture were not allowed: nothing has shown that training the memory
    /// leaves the picture alone.
    DisplaysOn(u32),
    MemoryEngine(memory_engine::Error),
    /// Someone else's power management runs.
    ControllerRunning,
    /// The leakage table tried an access it may not make.
    LeakageAccess(leakage_access::Refused),
    /// A part of the video BIOS could not be read: which.
    VideoBios(&'static str),
    /// A firmware file could not be read: which.
    Firmware(&'static str),
    /// What is prepared before the first write could not be.
    Prepare(dpm::Error),
}

/// The files a run needs: the GPU's video BIOS image, and the controller's
/// and memory engine's firmware.
#[derive(Debug)]
pub struct Files {
    pub rom: Vec<u8>,
    pub controller: Vec<u8>,
    pub memory: Vec<u8>,
}

/// Whether a run may be made on a GPU that is scanning out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pictures {
    /// Refuse one.
    #[default]
    Refused,
    /// Run on it: asked for, since the memory is trained under the picture.
    Allowed,
}

/// What a run goes through, for the caller's log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// What the displays were found to be, with any on (a blank of 0 could
    /// not be measured). Said before the checks after it can refuse.
    Displays(Heads),
    /// Every check passed.
    Checked,
    /// A step is about to be made.
    Before(Step),
    /// The clock registers read at [`Step::SetUp`] are not those the checks
    /// read; the later ones are used.
    ClocksChanged,
}

/// The GPU as a run reaches it.
pub struct Machine<'a, B: atom::Io> {
    /// The register window.
    pub registers: &'a dyn Window,
    /// The registers as the video BIOS's tables see them: on a GPU,
    /// [`RegisterIo`] over the same window.
    pub bios: &'a B,
    /// The PCI Express capability's link status register.
    pub link_status: Option<u16>,
    pub delay_us: &'a dyn Fn(u64),
    /// A clock that only goes forward, in microseconds.
    pub now_us: &'a dyn Fn() -> u64,
    pub report: &'a dyn Fn(Event),
}

impl<B: atom::Io> core::fmt::Debug for Machine<'_, B> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Machine").finish_non_exhaustive()
    }
}

impl<'a, B: atom::Io> Machine<'a, B> {
    fn hardware(&self) -> Hardware<'a, B> {
        Hardware {
            registers: self.registers,
            bios: self.bios,
            delay_us: self.delay_us,
        }
    }

    fn read(&self, register: u32) -> u32 {
        self.registers.read32(register as usize * 4)
    }

    /// A register a check needs: all ones is no answer.
    fn answer(&self, register: u32) -> Result<u32, Refusal> {
        match self.read(register) {
            u32::MAX => Err(Refusal::Silent),
            value => Ok(value),
        }
    }
}

/// What the video BIOS and the GPU said, kept for as long as power
/// management runs.
#[derive(Debug)]
struct Facts {
    image: Image,
    power: PowerPlay<Millivolts>,
    voltages: VoltageTables,
    boot: BootDefaults,
    board: Board,
    memory_module: u8,
    revision: u8,
    /// The displays the checks found.
    heads: Heads,
}

impl Facts {
    fn design<'a>(&'a self, clocks: &'a Clocks<'a>) -> Design<'a> {
        Design {
            image: &self.image,
            power: &self.power,
            voltages: &self.voltages,
            clocks,
            board: self.board,
            boot: self.boot,
            memory_module: self.memory_module,
            revision: self.revision,
        }
    }
}

/// Where a run that did not finish stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub step: Step,
    pub error: StepError,
    /// How shutting the controller down again went, for a failure after
    /// power management had begun to start.
    pub shutdown: Result<(), Vec<dpm::Error>>,
}

/// What a step failed with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepError {
    MemoryEngine(memory_engine::Error),
    PowerManagement(dpm::Error),
    VideoBios,
}

/// Running power management and what it runs on.
#[derive(Debug)]
pub struct Controlled {
    facts: Facts,
    running: Running,
    /// What [`Power::supervise`] has said, once the first switch is made.
    watch: Option<Watch>,
}

/// One GPU's power management since power on.
#[derive(Debug, Default)]
pub enum Power {
    /// Nothing has been written.
    #[default]
    Untouched,
    /// Stopped after a step short of the end, as asked. Power management
    /// does not run.
    Stopped(Step),
    Running(Box<Controlled>),
    Failed(Failure),
    /// Shut down: how it went.
    ShutDown(Result<(), Vec<dpm::Error>>),
    /// A switch the watching asked for failed, and power management was shut
    /// down: the failure, and how the shutting down went.
    Abandoned {
        error: dpm::Error,
        shutdown: Result<(), Vec<dpm::Error>>,
    },
}

impl Power {
    /// Checks the GPU and, if `last` names a step, makes the steps up to it.
    /// With `None` only the checks are made, which may be done again.
    ///
    /// The answer is whether this call started power management that is to
    /// be watched ([`Power::supervise`]): true once at most, after the first
    /// switch.
    ///
    /// # Errors
    ///
    /// [`Refusal`]: nothing was written. A step that fails is not one: it is
    /// [`Power::Failed`], with the controller shut down again if it had
    /// been started.
    pub fn start<B: atom::Io>(
        &mut self,
        machine: &Machine<'_, B>,
        files: Files,
        last: Option<Step>,
        pictures: Pictures,
    ) -> Result<bool, Refusal> {
        if !matches!(self, Self::Untouched) {
            return Err(Refusal::AlreadyRun);
        }
        let (facts, smc, mc) = check(machine, files, pictures)?;
        (machine.report)(Event::Checked);
        if let Some(last) = last {
            *self = run(machine, facts, &smc, &mc, last);
        }
        // A refused call returned above: whatever this finds, it began.
        let watched = matches!(self, Self::Running(controlled) if controlled.watch.is_some());
        Ok(watched)
    }

    /// Looks at the GPU's temperature and tells power management of what has
    /// changed in it or in the Mac's limit, `platform_limit` being the limit
    /// now. `None`, and nothing read, unless power management runs and has
    /// made its first switch. So a limit already on is applied at the first
    /// look after it, as the reference does at the start.
    ///
    /// If a switch fails, the controller may be left halted, so power
    /// management is shut down: [`Power::Abandoned`].
    pub fn supervise<B: atom::Io>(
        &mut self,
        machine: &Machine<'_, B>,
        platform_limit: bool,
    ) -> Option<Result<Look, dpm::Error>> {
        let Self::Running(controlled) = self else {
            return None;
        };
        let Controlled {
            facts,
            running,
            watch,
        } = controlled.as_mut();
        let watch = watch.as_mut()?;
        let looked = match Clocks::new(&facts.image) {
            Ok(clocks) => watch.look(
                &facts.design(&clocks),
                &machine.hardware(),
                running,
                platform_limit,
            ),
            Err(e) => Err(dpm::Error::Clocks(e)),
        };
        if let Err(error) = looked {
            self.shut_down(machine);
            if let Self::ShutDown(shutdown) = core::mem::take(self) {
                *self = Self::Abandoned { error, shutdown };
            }
        }
        Some(looked)
    }

    /// Shuts power management down if it runs; any other state is left as
    /// it is. This never touches a controller a run here did not start.
    pub fn shut_down<B: atom::Io>(&mut self, machine: &Machine<'_, B>) {
        if let Self::Running(_) = self
            && let Self::Running(controlled) = core::mem::take(self)
        {
            let Controlled { facts, running, .. } = *controlled;
            let outcome = match Clocks::new(&facts.image) {
                Ok(clocks) => facts
                    .design(&clocks)
                    .disable(&machine.hardware(), Some(running)),
                Err(e) => Err(alloc::vec![dpm::Error::Clocks(e)]),
            };
            *self = Self::ShutDown(outcome);
        }
    }
}

/// Everything that can refuse, before the first write.
fn check<B: atom::Io>(
    machine: &Machine<'_, B>,
    files: Files,
    pictures: Pictures,
) -> Result<(Facts, Vec<u8>, Vec<u8>), Refusal> {
    match super::presence(machine.registers) {
        Presence::Silent => return Err(Refusal::Silent),
        Presence::NotPosted => return Err(Refusal::NotPosted),
        Presence::Posted { .. } => {}
    }
    let speed = machine.link_status.and_then(pcie_speed_from_status);
    if speed != Some(LINK_8_GT) {
        return Err(Refusal::Link(speed));
    }
    if !is_gddr5(machine.answer(reg::MEMORY_MISC)?) {
        return Err(Refusal::NotGddr5);
    }
    let engines = Engines::from_registers(
        machine.read(survey::MEMORY_ENGINE),
        machine.read(survey::MEMORY_TRAINING),
        machine.read(survey::RUN_LIST_CONTROL),
        machine.read(survey::INTERRUPT_RING_CONTROL),
    )
    .ok_or(Refusal::Silent)?;
    if engines.memory || engines.run_list {
        return Err(Refusal::NotCold {
            memory_engine: engines.memory,
            run_list: engines.run_list,
        });
    }
    if engines.interrupt_ring || machine.answer(reg::INTERRUPT_CONTROL)? & 1 != 0 {
        return Err(Refusal::InterruptsOn);
    }
    let heads = display::probe(machine.registers, machine.delay_us, machine.now_us)
        .map_err(|display::Silent| Refusal::Silent)?;
    if heads.controllers != 0 {
        (machine.report)(Event::Displays(heads));
        if pictures == Pictures::Refused {
            return Err(Refusal::DisplaysOn(heads.controllers));
        }
    }
    memory_engine::check(machine.registers).map_err(Refusal::MemoryEngine)?;
    if Controller::new(machine.registers, machine.delay_us).is_running() {
        return Err(Refusal::ControllerRunning);
    }

    let bios = |what| move |_| Refusal::VideoBios(what);
    let image = Image::parse(files.rom).map_err(bios("image"))?;
    let leakage = LeakageOnly::new(machine.registers);
    let bins = LeakageVoltages::read(&image, &leakage);
    if let Some(refused) = leakage.refused() {
        return Err(Refusal::LeakageAccess(refused));
    }
    let bins = bins.map_err(|_| Refusal::VideoBios("leakage voltages"))?;
    let boot = BootDefaults::read(&image).map_err(|_| Refusal::VideoBios("boot clocks"))?;
    let power = PowerPlay::parse(&image)
        .map_err(|_| Refusal::VideoBios("power tables"))?
        .resolve(&bins, &boot)
        .map_err(|_| Refusal::VideoBios("power tables' voltages"))?;
    let tables = |()| Refusal::VideoBios("voltage tables");
    let objects = VoltageObjects::new(&image).map_err(|_| tables(()))?;
    let voltages = VoltageTables::read(&objects).map_err(|_| tables(()))?;
    let revision = survey::revision(machine.answer(survey::REVISION_STRAP)?);
    let memory_module = survey::memory_module(machine.answer(survey::BIOS_SCRATCH_4)?);

    firmware::Smc::parse(&files.controller).map_err(|_| Refusal::Firmware(firmware::file::SMC))?;
    firmware::MemoryController::parse(&files.memory)
        .map_err(|_| Refusal::Firmware(firmware::file::MC))?;

    // A first reading of the clocks, so that everything can be prepared
    // once before anything is written. Nothing before `set_up` changes
    // them; it reads them again.
    let facts = {
        let clocks = Clocks::new(&image).map_err(|_| Refusal::VideoBios("clock tables"))?;
        let board = Board {
            clocks: ClockRegisters::read(machine.registers),
            timer_clock: state::timer_clock(machine.registers, clocks.reference.core),
            pcie_speed: LINK_8_GT,
        };
        Facts {
            image,
            power,
            voltages,
            boot,
            board,
            memory_module,
            revision,
            heads,
        }
    };
    let clocks = Clocks::new(&facts.image).map_err(|_| Refusal::VideoBios("clock tables"))?;
    facts
        .design(&clocks)
        .prepare(&files.controller)
        .map_err(Refusal::Prepare)?;
    Ok((facts, files.controller, files.memory))
}

/// The steps, up to `last`.
fn run<B: atom::Io>(
    machine: &Machine<'_, B>,
    mut facts: Facts,
    controller: &[u8],
    memory: &[u8],
    last: Step,
) -> Power {
    let failed = |step, error| {
        Power::Failed(Failure {
            step,
            error,
            shutdown: Ok(()),
        })
    };
    let before = |step| (machine.report)(Event::Before(step));
    let hw = machine.hardware();

    before(Step::Golden);
    golden::apply(machine.registers, golden::tahiti());
    if last == Step::Golden {
        return Power::Stopped(last);
    }

    before(Step::MemoryEngine);
    let loaded = firmware::MemoryController::parse(memory)
        .map_err(|_| StepError::VideoBios)
        .and_then(|f| {
            memory_engine::load(machine.registers, machine.delay_us, &f)
                .map_err(StepError::MemoryEngine)
        });
    if let Err(e) = loaded {
        return failed(Step::MemoryEngine, e);
    }
    if last == Step::MemoryEngine {
        return Power::Stopped(last);
    }

    before(Step::SetUp);
    let read = dpm::set_up(&hw);
    if read != facts.board.clocks {
        (machine.report)(Event::ClocksChanged);
        facts.board.clocks = read;
    }
    if last == Step::SetUp {
        return Power::Stopped(last);
    }

    before(Step::Enable);
    let started = {
        let Ok(clocks) = Clocks::new(&facts.image) else {
            return failed(Step::Enable, StepError::VideoBios);
        };
        let design = facts.design(&clocks);
        design
            .prepare(controller)
            .and_then(|prepared| design.enable(&hw, &prepared))
            // A start that failed may leave the controller running.
            .map_err(|e| (e, design.disable(&hw, None)))
    };
    let mut running = match started {
        Ok(running) => running,
        Err((error, shutdown)) => {
            return Power::Failed(Failure {
                step: Step::Enable,
                error: StepError::PowerManagement(error),
                shutdown,
            });
        }
    };
    if last == Step::Enable {
        // Started and not switched: it is running, and to be shut down.
        return Power::Running(Box::new(Controlled {
            facts,
            running,
            watch: None,
        }));
    }

    before(Step::FirstSwitch);
    let switched = {
        let Ok(clocks) = Clocks::new(&facts.image) else {
            return failed(Step::FirstSwitch, StepError::VideoBios);
        };
        let design = facts.design(&clocks);
        // As the reference does it: the first switch with no display yet
        // said, the thermal range again, and the displays after.
        let heads = facts.heads;
        let switched = design
            .displays_changed(&hw, &mut running, Heads::default())
            .and_then(|_| design.renew_thermal_range(&hw))
            .and_then(|()| {
                if heads.controllers == 0 {
                    return Ok(());
                }
                design
                    .displays_changed(&hw, &mut running, heads)
                    .map(|_| ())
            });
        match switched {
            Ok(()) => Ok(running),
            Err(e) => Err((e, design.disable(&hw, Some(running)))),
        }
    };
    match switched {
        Ok(running) => Power::Running(Box::new(Controlled {
            facts,
            running,
            watch: Some(Watch::default()),
        })),
        Err((error, shutdown)) => Power::Failed(Failure {
            step: Step::FirstSwitch,
            error: StepError::PowerManagement(error),
            shutdown,
        }),
    }
}

/// The register window as the video BIOS's tables' kind of access, for
/// [`Machine::bios`] on a GPU.
#[must_use]
pub fn bios_registers<'a>(registers: &'a dyn Window, delay_us: &'a dyn Fn(u64)) -> RegisterIo<'a> {
    RegisterIo {
        registers,
        delay_us,
    }
}
