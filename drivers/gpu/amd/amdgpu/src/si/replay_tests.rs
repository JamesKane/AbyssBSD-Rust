// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! Power management run against the whole of the machine's trace, from its
//! start to the last display update (and, where the capture has it, the power
//! limit put on and taken off), in lockstep (needs `AMDGPU_SI_CAPTURE_DIR`, `AMDGPU_SI_VBIOS_DIR` and
//! `AMDGPU_SI_FIRMWARE_DIR`): every register access must be the trace's next
//! line. A read is answered with what the machine read; a write must be what
//! the machine wrote.
//!
//! The exceptions, all of them:
//! - the first five lines of each GPU's trace, the reference's probe of the
//!   memory before power management, which this code does not make: four
//!   reads and one write, of `MC_SEQ_IO_DEBUG_INDEX`;
//! - what the test is told and the trace does not decide: the chip's
//!   revision, and the timer clock, whose two clock pin registers the trace
//!   did not log (the test reads both as 0);
//! - what changed at each step (the displays, the power limit): whether a
//!   switch follows is the library's decision, and is checked;
//! - each GPU's last read, whose repeat count the logger never wrote;
//! - on the second boot, one message's second read of the answer, missing
//!   where the sensor reads interrupted it;
//! - the logging patch's own snapshot;
//! - the firmware's words, which the trace left out: they must be the file's;
//! - two reads by another thread, of sensors (see [`SENSOR_READS`]), and the
//!   temperature the watching reads at the limit's changes, answered cool
//!   without a line;
//! - the video BIOS timing table's own accesses, which are not in the trace:
//!   they run on a register file seeded with the GPU's values and changed by
//!   every traced write, and what is then read back must be what the machine
//!   read. The running controller also changes the burst time, so before
//!   each later switch the file takes the value the machine then read; that
//!   switch's first read-back of it is therefore not a check.
//!
//! On the GPU at bus 2, the second switch is to the video decoder's state.
//! Its levels are made here ([`video_plan`]): planning for video is stage S5.

use core::cell::{Cell, RefCell};

use std::collections::BTreeMap;
use std::string::String;
use std::vec::Vec;

use super::clocks::Clocks;
use super::dpm::{self, Change, Design, Hardware, Heads, Running};
use super::firmware;
use super::firmware_info::BootDefaults;
use super::policy::Plan;
use super::powerplay::PowerPlay;
use super::smc::reg;
use super::state::Board;
use super::survey;
use super::tables::VoltageTables;
use super::thermal::Watch;
use super::voltage::{LeakageVoltages, Millivolts};
use super::voltage_objects::VoltageObjects;
use crate::atom;
use crate::regs::Window;
use crate::vbios::Image;

#[derive(Clone, Debug, PartialEq)]
enum Line {
    Mark(String),
    /// A register window read or write: dword index, value.
    Read(u32, u32),
    Write(u32, u32),
    /// A controller-indirect read or write.
    IndirectRead(u32, u32),
    IndirectWrite(u32, u32),
    Port(u32, u32),
}

/// The current power level and temperature, which the trace's other thread
/// (a sensor query) read: the whole trace reads each only there. No write is
/// ever passed over.
const SENSOR_READS: [u32; 2] = [0x1e6, 0x1c5];

/// A state's class: for the video decoder
/// (`ATOM_PPLIB_CLASSIFICATION_UVDSTATE`).
const CLASS_VIDEO_DECODE: u16 = 0x0400;

/// The temperature register's answer to the watching: 55 degrees, as the
/// Mac's GPUs read about the limit's test.
const COOL: u32 = 55 << 9;

/// The memory's burst time, which the running controller changes too.
const BURST_TIME: u32 = 0xa02;

/// The registers the BIOS timing table uses.
const TABLE_REGISTERS: [u32; 4] = [0x5cd, 0x9dd, 0x9de, 0xa02];

/// One GPU's trace, consumed in order.
pub(super) struct Replay {
    lines: Vec<(u32, Line)>,
    at: Cell<usize>,
    indirect: Cell<Option<u32>>,
    uploading: Cell<bool>,
    /// The one read the log never got: see [`Replay::unlogged_last`].
    last_read_given: Cell<bool>,
    firmware_words: RefCell<Vec<u32>>,
    table_registers: RefCell<BTreeMap<u32, u32>>,
}

impl Replay {
    pub(super) fn read_file(path: &str, bus: u8) -> Self {
        let text = std::fs::read_to_string(path).unwrap();
        let mut all: Vec<(u32, Vec<&str>)> = text
            .lines()
            .filter_map(|l| {
                let words: Vec<&str> = l[l.find("SMCLOG ")?..].split_whitespace().collect();
                Some((words[1].parse().unwrap(), words))
            })
            .collect();
        all.sort_by_key(|l| l.0);
        let mut lines: Vec<(u32, Line)> = Vec::new();
        for (seq, words) in all {
            if words[2].parse::<u8>() != Ok(bus) {
                continue;
            }
            let hex = |i: usize| u32::from_str_radix(words[i], 16).unwrap();
            let line = match words[3] {
                "mark" => Line::Mark(words[4..].join(" ")),
                "r" => Line::Read(hex(4), hex(5)),
                "w" => Line::Write(hex(4), hex(5)),
                "s" => Line::IndirectRead(hex(4), hex(5)),
                "S" => Line::IndirectWrite(hex(4), hex(5)),
                "p" => Line::Port(hex(4), hex(5)),
                "x" => {
                    let repeats: usize = words[4].parse().unwrap();
                    // A marker may have come between the access and its
                    // count of repeats.
                    let last = lines
                        .iter()
                        .rev()
                        .find(|(_, l)| !matches!(l, Line::Mark(_)))
                        .unwrap()
                        .1
                        .clone();
                    lines.extend(core::iter::repeat_n((seq, last), repeats));
                    continue;
                }
                other => panic!("kind {other}"),
            };
            lines.push((seq, line));
        }
        let table = TABLE_REGISTERS.map(|r| {
            let value = lines.iter().find_map(|(_, l)| match l {
                Line::Read(at, v) if *at == r => Some(*v),
                _ => None,
            });
            (r, value.unwrap())
        });
        Self {
            lines,
            at: Cell::new(0),
            indirect: Cell::new(None),
            uploading: Cell::new(false),
            last_read_given: Cell::new(false),
            firmware_words: RefCell::default(),
            table_registers: RefCell::new(table.into_iter().collect()),
        }
    }

    /// Past the reference's probe of the memory: this GPU's first five
    /// lines, after which it reads the clock registers.
    pub(super) fn start_after_the_probe(&self) {
        assert!(matches!(self.lines[5].1, Line::Read(0x180, _)));
        self.at.set(5);
    }

    /// Each register's first read.
    pub(super) fn first_values(&self) -> BTreeMap<u32, u32> {
        let mut first = BTreeMap::new();
        for (_, line) in &self.lines {
            if let Line::Read(register, value) = line {
                first.entry(*register).or_insert(*value);
            }
        }
        first
    }

    /// Whether the next access is a read of `register`.
    pub(super) fn next_reads(&self, register: u32) -> bool {
        matches!(self.peek(), Some((_, Line::Read(r, _))) if *r == register)
    }

    fn port(&self, register: u32) -> u32 {
        self.lines
            .iter()
            .find_map(|(_, l)| match l {
                Line::Port(r, v) if *r == register => Some(*v),
                _ => None,
            })
            .unwrap()
    }

    /// Passes the lines the exceptions cover and the marks, and gives the
    /// next access.
    fn next(&self, doing: &str) -> (u32, Line) {
        loop {
            let at = self.at.get();
            let Some((seq, line)) = self.lines.get(at) else {
                panic!("the trace ended while {doing}");
            };
            self.at.set(at + 1);
            if let Line::Mark(m) = line {
                match m.as_str() {
                    "firmware upload begin" => self.uploading.set(true),
                    "firmware upload end" => self.uploading.set(false),
                    "snapshot" => {
                        while !matches!(&self.lines[self.at.get()].1,
                                        Line::Mark(m) if m == "enable begin")
                        {
                            self.at.set(self.at.get() + 1);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            // Another thread's sensor read, which came between this one's
            // accesses.
            if let Line::Read(register, _) = line
                && SENSOR_READS.contains(register)
            {
                continue;
            }
            return (*seq, line.clone());
        }
    }

    fn expect(&self, ours: Line, doing: &str) {
        let (seq, theirs) = self.next(doing);
        assert_eq!(ours, theirs, "at trace line {seq}: {doing}");
    }

    /// The logger writes a repeat's count only when another access follows,
    /// so each GPU's last one is missing: the answer read once more after
    /// its last message. Gives it, once.
    fn unlogged_last(&self, offset: usize) -> Option<u32> {
        if self.at.get() < self.lines.len() || offset != reg::RESPONSE {
            return None;
        }
        match self.lines.last()? {
            (_, Line::Read(r, v)) if *r as usize * 4 == offset => {
                (!self.last_read_given.replace(true)).then_some(*v)
            }
            _ => None,
        }
    }

    /// A message's second read of the answer, which the log lost where the
    /// sensor thread's reads came in the middle of it: the answer already
    /// read, if only those reads are next and what follows them is no read of
    /// the answer. Passes them, so it is given once.
    fn lost_to_the_sensors(&self, offset: usize) -> Option<u32> {
        if offset != reg::RESPONSE {
            return None;
        }
        let at = self.at.get();
        let is_sensor = |l: &Line| matches!(l, Line::Read(r, _) if SENSOR_READS.contains(r));
        let sensors = self.lines[at..]
            .iter()
            .take_while(|l| is_sensor(&l.1))
            .count();
        let is_answer = |l: &Line| matches!(l, Line::Read(r, _) if *r as usize * 4 == offset);
        if sensors == 0 || is_answer(&self.lines.get(at + sensors)?.1) {
            return None;
        }
        match self.lines[..at].last()? {
            (_, Line::Read(r, v)) if *r as usize * 4 == offset && *v != 0 => {
                self.at.set(at + sensors);
                Some(*v)
            }
            _ => None,
        }
    }

    /// Gives the BIOS timing table's `register` the value the machine next
    /// reads there.
    fn reseed(&self, register: u32) {
        let value = self.lines[self.at.get()..]
            .iter()
            .find_map(|(_, l)| match l {
                Line::Read(r, v) if *r == register => Some(*v),
                _ => None,
            })
            .unwrap();
        self.table_registers.borrow_mut().insert(register, value);
    }

    /// The next access's sequence number and the line itself, not consumed.
    fn peek(&self) -> Option<&(u32, Line)> {
        self.lines[self.at.get()..].iter().find(|(_, l)| match l {
            Line::Mark(_) => false,
            Line::Read(register, _) => !SENSOR_READS.contains(register),
            _ => true,
        })
    }

    fn is_indirect(value: u32) -> bool {
        (0x8000_0000..0x8000_0100).contains(&value) || (0xc003_0000..0xc004_0000).contains(&value)
    }
}

impl Window for Replay {
    fn read32(&self, offset: usize) -> u32 {
        let index = u32::try_from(offset / 4).unwrap();
        if offset == reg::DATA
            && let Some(at) = self.indirect.get()
        {
            let (seq, line) = self.next("an indirect read");
            match line {
                Line::IndirectRead(r, v) if r == at => return v,
                other => panic!("at trace line {seq}: read indirect {at:#x}, not {other:x?}"),
            }
        }
        // A sensor the watching reads itself: the trace has such reads from
        // another thread only. It is answered cool, and takes no line.
        if index == survey::TEMPERATURE {
            return COOL;
        }
        if let Some(value) = self
            .unlogged_last(offset)
            .or_else(|| self.lost_to_the_sensors(offset))
        {
            return value;
        }
        let (seq, line) = self.next("a read");
        match line {
            Line::Read(r, v) if r == index => {
                if let Some(table) = self.table_registers.borrow().get(&r) {
                    assert_eq!(*table, v, "the BIOS table's {r:#x} before line {seq}");
                }
                v
            }
            other => panic!("at trace line {seq}: read {index:#x}, not {other:x?}"),
        }
    }

    fn write32(&self, offset: usize, value: u32) {
        let index = u32::try_from(offset / 4).unwrap();
        if offset == reg::INDEX {
            let indirect = Self::is_indirect(value);
            self.indirect.set(indirect.then_some(value));
            if indirect {
                return;
            }
        }
        if offset == reg::DATA {
            if let Some(at) = self.indirect.get() {
                self.expect(Line::IndirectWrite(at, value), "an indirect write");
                return;
            }
            if self.uploading.get() {
                self.firmware_words.borrow_mut().push(value);
                return;
            }
        }
        self.expect(Line::Write(index, value), "a write");
        if let Some(slot) = self.table_registers.borrow_mut().get_mut(&index) {
            *slot = value;
        }
    }
}

/// The registers as the BIOS timing table sees them.
pub(super) struct Table<'a>(pub(super) &'a Replay);

impl atom::Io for Table<'_> {
    fn read(&self, index: u32) -> u32 {
        *self
            .0
            .table_registers
            .borrow()
            .get(&index)
            .unwrap_or_else(|| panic!("the timing table read {index:#x}"))
    }
    fn write(&self, index: u32, value: u32) {
        let mut registers = self.0.table_registers.borrow_mut();
        let slot = registers
            .get_mut(&index)
            .unwrap_or_else(|| panic!("the timing table wrote {index:#x}"));
        *slot = value;
    }
    fn delay_us(&self, _: u64) {}
}

/// One GPU's power management, told of changes.
struct Gpu<'a, 'd> {
    bus: u8,
    design: &'a Design<'d>,
    hardware: &'a Hardware<'a, Table<'a>>,
    running: Running,
}

impl Gpu<'_, '_> {
    fn displays(&mut self, heads: Heads) -> Change {
        self.design
            .displays_changed(self.hardware, &mut self.running, heads)
            .unwrap()
    }

    /// The Mac's limit now `on`, said by the watching: the change it led to.
    fn limit(&mut self, watch: &mut Watch, on: bool) -> Change {
        let look = watch
            .look(self.design, self.hardware, &mut self.running, on)
            .unwrap();
        assert_eq!(look.gpu_heat, None, "bus {}: cool", self.bus);
        let (said, change) = look.platform_limit.unwrap();
        assert_eq!(said, on);
        change
    }

    /// A change that must switch: whether to the lowest level only.
    fn switched(&self, change: Change) -> bool {
        match change {
            Change::Switched { low_only, .. } => low_only,
            Change::Unchanged => panic!("bus {}: no switch", self.bus),
        }
    }

    /// `times` display changes that must not switch.
    fn stays(&mut self, heads: Heads, times: usize) {
        for i in 0..times {
            let change = self.displays(heads);
            assert_eq!(change, Change::Unchanged, "bus {}: update {i}", self.bus);
        }
    }
}

/// The video decoder's state as the reference adjusts it: with video clocks
/// to hold, neither the engine's nor the memory's clock may change between
/// levels, so every level runs as the top one. (This board's other
/// adjustments leave these levels as they are.)
fn video_plan(power: &PowerPlay<Millivolts>) -> Plan {
    let (state, video) = power
        .states
        .iter()
        .enumerate()
        .find(|(_, s)| s.class & CLASS_VIDEO_DECODE != 0)
        .unwrap();
    let top = *video.levels.last().unwrap();
    Plan {
        state,
        levels: std::vec![top; video.levels.len()],
        low_only: false,
    }
}

/// The clock pin registers, which the trace did not log.
struct ClockPins;

impl Window for ClockPins {
    fn read32(&self, _: usize) -> u32 {
        0
    }
    fn write32(&self, offset: usize, _: u32) {
        panic!("a write to {offset:#x} while reading the timer clock");
    }
}

struct Leakage(u32);

impl atom::Io for Leakage {
    fn read(&self, _: u32) -> u32 {
        self.0
    }
    fn write(&self, _: u32, _: u32) {}
    fn delay_us(&self, _: u64) {}
}

#[test]
fn power_management_replays_the_machines_trace() {
    let (Ok(capture), Ok(roms), Ok(files)) = (
        std::env::var("AMDGPU_SI_CAPTURE_DIR"),
        std::env::var("AMDGPU_SI_VBIOS_DIR"),
        std::env::var("AMDGPU_SI_FIRMWARE_DIR"),
    ) else {
        return;
    };
    let file = std::fs::read(std::format!("{files}/{}", firmware::file::SMC)).unwrap();
    // Each GPU: bus, ROM, leakage register.
    for (bus, rom, fuse) in [
        (2u8, "vbios-gpu0.rom", 0x2ad2),
        (6, "vbios-gpu1.rom", 0x2d12),
    ] {
        // Where the capture has the power limit's test, its file: the load,
        // then the limit put on and taken off.
        let limit_file = std::format!("{capture}/si-smclog-limit.txt");
        let with_limit = std::path::Path::new(&limit_file).exists();
        let file_name = if with_limit {
            limit_file
        } else {
            std::format!("{capture}/si-smclog-load.txt")
        };
        let replay = Replay::read_file(&file_name, bus);
        let image = Image::parse(std::fs::read(std::format!("{roms}/{rom}")).unwrap()).unwrap();
        let bins = LeakageVoltages::read(&image, &Leakage(fuse)).unwrap();
        let boot = BootDefaults::read(&image).unwrap();
        let power = PowerPlay::parse(&image)
            .unwrap()
            .resolve(&bins, &boot)
            .unwrap();
        let voltages = VoltageTables::read(&VoltageObjects::new(&image).unwrap()).unwrap();
        let clocks = Clocks::new(&image).unwrap();
        let table = Table(&replay);
        let delay = |_| {};
        let hardware = Hardware {
            registers: &replay,
            bios: &table,
            delay_us: &delay,
        };

        // Past the reference's probe of the memory (an exception): this
        // GPU's first five lines, after which it reads the clock registers.
        replay.start_after_the_probe();
        let clock_registers = dpm::set_up(&hardware);
        let design = Design {
            image: &image,
            power: &power,
            voltages: &voltages,
            clocks: &clocks,
            board: Board {
                clocks: clock_registers,
                timer_clock: super::state::timer_clock(&ClockPins, clocks.reference.core),
                pcie_speed: super::pcie_speed(replay.port(super::PCIE_SPEED_CONTROL)),
            },
            boot,
            memory_module: 2,
            // Not the first revision: the machine's deep sleep divider says so.
            revision: 1,
        };
        let prepared = design.prepare(&file).unwrap();
        let running = design.enable(&hardware, &prepared).unwrap();

        // The firmware's words, which the trace left out.
        let words: Vec<u32> = firmware::Smc::parse(&file).unwrap().words().collect();
        assert_eq!(*replay.firmware_words.borrow(), words, "bus {bus}");

        // From here the test says only what changed, and the library decides
        // whether to switch: a switch made or left out wrongly is not the
        // machine's next line.
        let none = Heads::default();
        // The GPU at bus 6's monitor: on controller 0 (a later switch with
        // it on names it), with a blank long enough to change the memory
        // clock in.
        let monitor = Heads {
            controllers: 1,
            blank_us: 461,
        };
        let mut gpu = Gpu {
            bus,
            design: &design,
            hardware: &hardware,
            running,
        };

        // The first, no display yet set up.
        let first = gpu.displays(none);
        assert!(!gpu.switched(first));

        // Then, to the end of the trace: the display updates, the thermal
        // range's one renewal, and on the GPU at bus 2 two more switches,
        // with the activity accounting already on. The GPU at bus 6 had no
        // display until its ninth update after the switch, then its monitor.
        if bus == 2 {
            // The driver's test of the video decoder. Its state is not
            // planned here, so what `update` does is done by hand.
            replay.reseed(BURST_TIME);
            design.tell_displays(&hardware, none).unwrap();
            let video = video_plan(&power);
            let change = design.apply(&hardware, &mut gpu.running, &video, none);
            assert!(matches!(change, Ok(Change::Switched { .. })));
            design.renew_thermal_range(&hardware).unwrap();
            // Back to the first state.
            replay.reseed(BURST_TIME);
            let back = gpu.displays(none);
            assert!(!gpu.switched(back));
            gpu.stays(none, 43);
        } else {
            design.renew_thermal_range(&hardware).unwrap();
            gpu.stays(none, 8);
            gpu.stays(monitor, 131);
        }
        if with_limit {
            // The limit alone changes: the displays are as last said, and
            // each switch names bus 6's monitor.
            let mut watch = Watch::default();
            for on in [true, false] {
                replay.reseed(BURST_TIME);
                let change = gpu.limit(&mut watch, on);
                assert_eq!(gpu.switched(change), on, "bus {bus}");
            }
        }
        assert_eq!(replay.peek(), None, "bus {bus}: left over");
    }
}
