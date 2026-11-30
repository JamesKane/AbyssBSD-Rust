// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! This code against the Mac Pro itself: a trace of every register access of
//! the fork's power management as it started on both D700s (2026-11-29, the
//! fork's `drm-kmod` `e90c912900` with a logging patch), and the machine's
//! `VFCT` table. The trace's writes through the index and data pair, replayed,
//! are what it put in each GPU's controller.
//!
//! Neither is in the repository (their bytes come from the GPUs' video
//! BIOSes). These tests run when `AMDGPU_SI_CAPTURE_DIR` names the capture's
//! directory (`si-smclog-load.txt`, `acpi/VFCT.dat`) and
//! `AMDGPU_SI_VBIOS_DIR` the two ROM dumps.

use std::collections::BTreeMap;
use std::string::String;
use std::vec::Vec;

use super::arbitration;
use super::clocks::{self, ClockRegisters, Clocks, MemorySettings};
use super::early_tests;
use super::estimation;
use super::firmware_info::BootDefaults;
use super::golden;
use super::memory_registers::{self, MemoryRegisters};
use super::policy::{self, Displays, Heat, VoltageSteps};
use super::powerplay::PowerPlay;
use super::smc::{indirect, reg};
use super::state::{self, Board, Builder};
use super::survey;
use super::tables::{self, PowerLimits, StateTable, VoltageTables, layout};
use super::voltage::{LeakageVoltages, Millivolts};
use super::voltage_objects::VoltageObjects;
use crate::atom;
use crate::vbios::{self, Image};

/// The state table's address, as the firmware's header names it.
const STATE_TABLE: u32 = 0x1_ecf8;
/// The two GPUs: bus, ROM dump.
const GPUS: [(u8, &str); 2] = [(2, "vbios-gpu0.rom"), (6, "vbios-gpu1.rom")];

/// One line of the trace.
#[derive(Debug)]
enum Access {
    Mark(String),
    Read(u32, u32),
    Write(u32, u32),
    /// A PCI Express port register read.
    Port(u32, u32),
}

/// One GPU's lines, in order.
struct Trace(Vec<Access>);

impl Trace {
    /// The lines for `bus`: `SMCLOG <seq> <bus> <kind> <register> <value>`,
    /// kinds `r` and `w` (the register window) and `mark`. Controller-indirect
    /// and PCI Express reads, and the counts of folded repeats, are not used.
    fn read(dir: &str, bus: u8) -> Self {
        let text = std::fs::read_to_string(std::format!("{dir}/si-smclog-load.txt")).unwrap();
        let mut lines: Vec<(u32, Vec<&str>)> = text
            .lines()
            .filter_map(|line| {
                let at = line.find("SMCLOG ")?;
                let words: Vec<&str> = line[at..].split_whitespace().collect();
                Some((words[1].parse().unwrap(), words))
            })
            .collect();
        // The sequence numbers give the order: a few lines reached the log out
        // of it. A gap would be a lost access, and every replay after it wrong.
        lines.sort_by_key(|l| l.0);
        for (expected, line) in (1..).zip(&lines) {
            assert_eq!(line.0, expected, "{:?}", line.1);
        }
        let mut out = Vec::new();
        for (_, words) in lines {
            if words[2].parse::<u8>() != Ok(bus) {
                continue;
            }
            let hex = |i: usize| u32::from_str_radix(words[i], 16).unwrap();
            out.push(match words[3] {
                "mark" => Access::Mark(words[4..].join(" ")),
                "r" => Access::Read(hex(4), hex(5)),
                "w" => Access::Write(hex(4), hex(5)),
                "p" => Access::Port(hex(4), hex(5)),
                _ => continue,
            });
        }
        assert!(!out.is_empty(), "no lines for bus {bus}");
        Self(out)
    }

    /// What the register at dword `index` read at the snapshot, before power
    /// management touched the GPU.
    fn snapshot(&self, index: u32) -> u32 {
        self.0
            .iter()
            .skip_while(|a| !matches!(a, Access::Mark(m) if m == "snapshot"))
            .take_while(|a| !matches!(a, Access::Mark(m) if m == "enable begin"))
            .find_map(|a| match a {
                Access::Read(r, v) if *r == index => Some(*v),
                _ => None,
            })
            .unwrap()
    }

    /// What the register at dword `index` read the first time.
    fn first(&self, index: u32) -> Option<u32> {
        self.0.iter().find_map(|a| match a {
            Access::Read(r, v) if *r == index => Some(*v),
            _ => None,
        })
    }

    /// The registers as a window for [`ClockRegisters::read`] and
    /// [`MemorySettings::read`]: each register's first value; one never read
    /// reads zero.
    fn window(&self) -> FirstValues<'_> {
        FirstValues(self)
    }

    /// The first read of PCI Express port register `index`.
    fn port(&self, index: u32) -> Option<u32> {
        self.0.iter().find_map(|a| match a {
            Access::Port(r, v) if *r == index => Some(*v),
            _ => None,
        })
    }

    /// The controller's memory at the `nth` (from 0) mark `mark`: every word
    /// written through the index and data pair by then.
    fn memory_at(&self, mark: &str, nth: usize) -> BTreeMap<u32, u32> {
        let byte = |dword: u32| u32::try_from(reg::INDEX).unwrap() / 4 + dword;
        let (index_reg, data_reg) = (byte(0), byte(1));
        let access_reg = u32::try_from(reg::ACCESS_CNTL / 4).unwrap();
        let (mut index, mut advance, mut seen) = (0u32, false, 0);
        let mut memory = BTreeMap::new();
        for access in &self.0 {
            match access {
                Access::Mark(m) if m == mark => {
                    if seen == nth {
                        return memory;
                    }
                    seen += 1;
                }
                Access::Write(r, v) if *r == index_reg => index = *v,
                Access::Write(r, v) if *r == access_reg => advance = v & 1 != 0,
                Access::Write(r, v) if *r == data_reg && index < indirect::RESET_CNTL => {
                    memory.insert(index, *v);
                    if advance {
                        index += 4;
                    }
                }
                _ => {}
            }
        }
        panic!("no mark {mark} number {nth}");
    }
}

struct FirstValues<'a>(&'a Trace);

impl crate::regs::Window for FirstValues<'_> {
    fn read32(&self, offset: usize) -> u32 {
        let index = u32::try_from(offset / 4).unwrap();
        self.0.first(index).unwrap_or(0)
    }
    fn write32(&self, offset: usize, _: u32) {
        panic!("a snapshot wrote {offset:#x}");
    }
}

/// Big-endian bytes of `words`.
fn big_endian(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_be_bytes()).collect()
}

/// `length` bytes of the controller's memory from `at`, as it holds them
/// (big-endian words), all of them written.
fn bytes(memory: &BTreeMap<u32, u32>, at: u32, length: usize) -> Vec<u8> {
    (0..length)
        .map(|i| {
            let address = at + u32::try_from(i).unwrap();
            let word = memory
                .get(&(address & !3))
                .unwrap_or_else(|| panic!("{address:#x} was not written"));
            word.to_be_bytes()[(address & 3) as usize]
        })
        .collect()
}

/// The machine's registers, as far as `SetVoltage` reads them.
struct Leakage(u32);

impl atom::Io for Leakage {
    fn read(&self, index: u32) -> u32 {
        assert_eq!(index, 0x5d, "SetVoltage reads one register");
        self.0
    }
    fn write(&self, _: u32, _: u32) {
        panic!("SetVoltage writes nothing");
    }
    fn delay_us(&self, _: u64) {}
}

struct Gpu {
    bus: u8,
    trace: Trace,
    image: Image,
    power: PowerPlay<Millivolts>,
    voltages: VoltageTables,
}

/// Both GPUs, if the capture and the ROMs are here.
fn gpus() -> Option<Vec<Gpu>> {
    let capture = std::env::var("AMDGPU_SI_CAPTURE_DIR").ok()?;
    let roms = std::env::var("AMDGPU_SI_VBIOS_DIR").ok()?;
    let gpus = GPUS.map(|(bus, rom)| {
        let trace = Trace::read(&capture, bus);
        let bytes = std::fs::read(std::format!("{roms}/{rom}")).unwrap();
        let image = Image::parse(bytes).unwrap();
        // The leakage register as the machine read it.
        let bins = LeakageVoltages::read(&image, &Leakage(trace.snapshot(0x5d))).unwrap();
        let boot = BootDefaults::read(&image).unwrap();
        let power = PowerPlay::parse(&image)
            .unwrap()
            .resolve(&bins, &boot)
            .unwrap();
        let voltages = VoltageTables::read(&VoltageObjects::new(&image).unwrap()).unwrap();
        Gpu {
            bus,
            trace,
            image,
            power,
            voltages,
        }
    });
    Some(gpus.into_iter().collect())
}

#[test]
fn vfct_gives_each_gpu_the_rom_dumped_from_it() {
    let (Ok(capture), Some(gpus)) = (std::env::var("AMDGPU_SI_CAPTURE_DIR"), gpus()) else {
        return;
    };
    // The second capture has no ACPI dump.
    let path = std::format!("{capture}/acpi/VFCT.dat");
    if !std::path::Path::new(&path).exists() {
        std::println!("no {path}: not checked");
        return;
    }
    let table = std::fs::read(path).unwrap();
    for gpu in gpus {
        let target = vbios::Function {
            vendor: 0x1002,
            device: 0x6798,
            bus: u32::from(gpu.bus),
            dev: 0,
            func: 0,
        };
        let image = vbios::vfct_image(&table, target).unwrap();
        assert_eq!(image, gpu.image.bytes, "bus {}", gpu.bus);
    }
}

#[test]
fn the_machines_registers_say_what_was_predicted_of_them() {
    let Some(gpus) = gpus() else {
        return;
    };
    for (gpu, (register, value, bins)) in gpus
        .iter()
        .zip([(0x2ad2, 685, [893, 1062]), (0x2d12, 721, [881, 1043])])
    {
        assert_eq!(gpu.trace.snapshot(0x5d), register);
        assert_eq!(super::leakage_value(register), value);
        // 6144 MiB: firmware initialised both.
        assert_eq!(gpu.trace.snapshot(0x150a), 6144);
        // The voltages the fork measured, from the register as read.
        let performance = &gpu.power.states[1];
        let got = [performance.levels[2].vddc.0, performance.levels[3].vddc.0];
        assert_eq!(got, bins, "bus {}", gpu.bus);
    }
}

#[test]
fn the_state_tables_start_is_what_this_code_writes() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let memory = gpu.trace.memory_at("enable end", 0);
        let mut ours = StateTable::default();
        gpu.voltages
            .write(&mut ours, gpu.power.max_level_vddc.unwrap());
        PowerLimits::read(&gpu.power).unwrap().write(&mut ours);
        let theirs =
            |at: usize, length| bytes(&memory, STATE_TABLE + u32::try_from(at).unwrap(), length);
        for (at, length) in [
            (layout::MAX_VDDC_INDEX, 1),
            // The pin rows, the voltage masks and the phase masks.
            (layout::LOW_PINS, layout::POWER_LIMITS - layout::LOW_PINS),
            // The three power limits.
            (layout::POWER_LIMITS, 12),
        ] {
            assert_eq!(
                theirs(at, length),
                ours.0[at..at + length],
                "bus {}, offset {at}",
                gpu.bus
            );
        }
    }
}

/// The first state each GPU was switched to. The GPU at bus 6 drives the
/// monitor: its sixth display controller was on, 2720 by 1481 with 41 blank
/// lines, which at the 241.5 MHz pixel clock macOS gives is 461 µs of
/// vertical blank, long enough to change the memory clock in. The one at bus 2
/// drove nothing.
#[test]
fn the_first_switchs_levels_are_what_this_code_plans_and_writes() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let displays = if gpu.bus == 6 {
            let crtc = |r: u32| gpu.trace.snapshot(r + 0x2f00);
            let (across, down) = (crtc(0x1b80) + 1, crtc(0x1b87) + 1);
            let (start, end) = (crtc(0x1b8d) & 0xffff, crtc(0x1b8d) >> 16);
            assert_eq!(crtc(0x1b9c) & 1, 1, "its sixth controller is on");
            let lines = down - (start - end);
            assert_eq!((across, down, lines), (2720, 1481, 41));
            Displays::On {
                count: 1,
                blank_us: lines * across * 1000 / 241_500,
            }
        } else {
            Displays::Off
        };
        let pins = |t: &super::voltage_objects::PinTable| {
            t.settings.iter().map(|s| s.level).collect::<Vec<_>>()
        };
        let (core, interface) = (pins(&gpu.voltages.core), pins(&gpu.voltages.interface));
        let steps = VoltageSteps {
            core: &core,
            interface: &interface,
        };
        let plan = policy::plan(&gpu.power, steps, displays, Heat::default()).unwrap();
        let contained = tables::containment(&gpu.voltages, &gpu.power, &plan.levels).unwrap();
        let memory = gpu.trace.memory_at("set power state end", 0);
        let driver = STATE_TABLE + u32::try_from(layout::DRIVER_STATE).unwrap();
        assert_eq!(
            usize::from(bytes(&memory, driver + 1, 1)[0]),
            plan.levels.len(),
            "bus {}",
            gpu.bus
        );
        for (i, (level, containment)) in plan.levels.iter().zip(&contained).enumerate() {
            let at =
                STATE_TABLE + u32::try_from(layout::DRIVER_LEVELS + layout::LEVEL * i).unwrap();
            let theirs = bytes(&memory, at, layout::LEVEL);
            let mut ours = [0u8; layout::LEVEL];
            let voltages = gpu.voltages.level(&gpu.power, level).unwrap();
            tables::write_level(&mut ours, &voltages, containment);
            // The four voltages, and the containment part.
            for range in [layout::LEVEL_VDDC..100, layout::LEVEL_DPM2..layout::LEVEL] {
                assert_eq!(
                    theirs[range.clone()],
                    ours[range.clone()],
                    "bus {}, level {i}, {range:?}",
                    gpu.bus
                );
            }
            // The clocks, as the last words of the level's engine and memory
            // clock parts.
            let word = |o: usize| u32::from_be_bytes(theirs[o..o + 4].try_into().unwrap());
            assert_eq!(
                (word(40), word(80)),
                (level.engine.0, level.memory.0),
                "bus {}, level {i}",
                gpu.bus
            );
        }
    }
}

/// The engine clock table, as each GPU's controller was given it.
const ENGINE_TABLE: u32 = 0x1_df94;

#[test]
fn the_clock_registers_were_all_read_before_anything_changed() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        for index in ClockRegisters::INDICES {
            assert!(gpu.trace.first(*index).is_some(), "{index:#x}");
        }
    }
}

#[test]
fn every_levels_clocks_and_memory_mode_are_what_the_machine_wrote() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let clocks = Clocks::new(&gpu.image).unwrap();
        let registers = ClockRegisters::read(&gpu.trace.window());
        let settings = MemorySettings::read(&gpu.trace.window());
        let displays = u32::from(gpu.bus == 6);
        let memory = gpu.trace.memory_at("set power state end", 0);
        let count = usize::from(bytes(&memory, STATE_TABLE + 641, 1)[0]);
        for i in 0..count {
            let at =
                STATE_TABLE + u32::try_from(layout::DRIVER_LEVELS + layout::LEVEL * i).unwrap();
            let theirs = bytes(&memory, at, layout::LEVEL);
            let word = |o: usize| u32::from_be_bytes(theirs[o..o + 4].try_into().unwrap());
            let (engine_clock, memory_clock) = (word(40), word(80));
            let what = std::format!("bus {}, level {i}", gpu.bus);

            let engine = clocks.engine(&registers, engine_clock).unwrap();
            assert_eq!(theirs[16..44], big_endian(&engine.0), "{what} engine");
            let mode = clocks::memory_mode(&settings, memory_clock, displays);
            // The strobe byte and the memory flags.
            assert_eq!(theirs[5..7], [mode.strobe, mode.flags], "{what} mode");
            let memory_words = clocks.memory(&registers, memory_clock, mode).unwrap();
            assert_eq!(theirs[44..84], big_endian(&memory_words.0), "{what} memory");
        }
    }
}

#[test]
fn the_engine_clock_table_is_what_the_machine_wrote() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let clocks = Clocks::new(&gpu.image).unwrap();
        let registers = ClockRegisters::read(&gpu.trace.window());
        let ours = clocks.engine_table(&registers).unwrap();
        assert_eq!(ours.len(), 2048);
        let memory = gpu.trace.memory_at("enable end", 0);
        let theirs = bytes(&memory, ENGINE_TABLE, ours.len());
        let wrong = ours.iter().zip(&theirs).position(|(a, b)| a != b);
        assert_eq!(wrong, None, "bus {}: first difference", gpu.bus);
    }
}

/// The controller's soft registers, as the firmware's header names them.
const SOFT_REGISTERS: u32 = 0x1_de50;

/// What the running GPU said: its clock registers and link speed from the
/// trace. The clock pins are read by code the trace does not cover; the
/// machine's own sample registers (0x6978, from a 27 MHz clock) say they leave
/// the reference as it is, and a test of the timers pins that.
fn board(gpu: &Gpu, clocks: &Clocks<'_>) -> Board {
    let speed = gpu.trace.port(super::PCIE_SPEED_CONTROL).unwrap();
    Board {
        clocks: ClockRegisters::read(&gpu.trace.window()),
        timer_clock: clocks.reference.core,
        pcie_speed: super::pcie_speed(speed),
    }
}

#[test]
fn both_gpus_memory_is_gddr5_and_their_links_at_8_gt_per_s() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let kind = gpu
            .trace
            .first(u32::try_from(super::MEMORY_TYPE / 4).unwrap());
        assert!(super::is_gddr5(kind.unwrap()), "bus {}", gpu.bus);
        let speed = gpu.trace.port(super::PCIE_SPEED_CONTROL).unwrap();
        assert_eq!(super::pcie_speed(speed), 2, "bus {}", gpu.bus);
    }
}

/// The first place `ours` differs from `theirs`, with both words there.
fn first_difference(ours: &[u8], theirs: &[u8]) -> Option<(usize, u8, u8)> {
    assert_eq!(ours.len(), theirs.len());
    (0..ours.len())
        .find(|i| ours[*i] != theirs[*i])
        .map(|i| (i, ours[i], theirs[i]))
}

#[test]
fn the_whole_state_table_at_the_start_is_what_the_machine_wrote() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let clocks = Clocks::new(&gpu.image).unwrap();
        let builder = Builder {
            power: &gpu.power,
            voltages: &gpu.voltages,
            clocks: &clocks,
            board: board(&gpu, &clocks),
            boot: BootDefaults::read(&gpu.image).unwrap(),
            memory_tables: false,
        };
        // As it stands at the end of the start: the upload, then the limits.
        let mut ours = builder.initial_table().unwrap();
        PowerLimits::read(&gpu.power).unwrap().write(&mut ours);
        let memory = gpu.trace.memory_at("enable end", 0);
        let theirs = bytes(&memory, STATE_TABLE, layout::STATE_TABLE);
        assert_eq!(
            first_difference(&ours.0, &theirs),
            None,
            "bus {}: (offset, ours, theirs)",
            gpu.bus
        );
        // The regulator-hot pin, in its soft register.
        let pin = bytes(&memory, SOFT_REGISTERS + state::SOFT_REGULATOR_HOT_PIN, 4);
        assert_eq!(
            pin,
            builder.regulator_hot_pin().unwrap().to_be_bytes(),
            "bus {}",
            gpu.bus
        );
    }
}

/// The whole of each GPU's first driver state: every byte of its header and
/// levels.
#[test]
fn the_whole_first_driver_state_is_what_the_machine_wrote() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let clocks = Clocks::new(&gpu.image).unwrap();
        let builder = Builder {
            power: &gpu.power,
            voltages: &gpu.voltages,
            clocks: &clocks,
            board: board(&gpu, &clocks),
            boot: BootDefaults::read(&gpu.image).unwrap(),
            memory_tables: false,
        };
        let displays = if gpu.bus == 6 {
            Displays::On {
                count: 1,
                blank_us: 461,
            }
        } else {
            Displays::Off
        };
        let pins = |t: &super::voltage_objects::PinTable| {
            t.settings.iter().map(|s| s.level).collect::<Vec<_>>()
        };
        let (core, interface) = (pins(&gpu.voltages.core), pins(&gpu.voltages.interface));
        let steps = VoltageSteps {
            core: &core,
            interface: &interface,
        };
        let plan = policy::plan(&gpu.power, steps, displays, Heat::default()).unwrap();
        let window = gpu.trace.window();
        let on = u32::from(gpu.bus == 6);
        // Not until the memory tables are declared to be in place.
        assert_eq!(
            builder.driver_state(&window, &plan.levels, on),
            Err(state::Error::NoMemoryTables)
        );
        // The machine's were (this code does not build them yet).
        let builder = Builder {
            memory_tables: true,
            ..builder
        };
        let (ours, threshold) = builder.driver_state(&window, &plan.levels, on).unwrap();
        let memory = gpu.trace.memory_at("set power state end", 0);
        let at = STATE_TABLE + u32::try_from(layout::DRIVER_STATE).unwrap();
        let theirs = bytes(&memory, at, ours.len());
        assert_eq!(
            first_difference(&ours, &theirs),
            None,
            "bus {}: (offset, ours, theirs)",
            gpu.bus
        );
        let watermark = bytes(&memory, SOFT_REGISTERS + state::SOFT_WATERMARK_THRESHOLD, 4);
        assert_eq!(
            watermark,
            (threshold / 512).to_be_bytes(),
            "bus {}",
            gpu.bus
        );
    }
}

/// The memory arbiter's timing table, as the firmware's header names it.
const TIMING_TABLE: u32 = 0x1_dd64;

/// A register file for the timing sets: seeded as the GPU was, changed by the
/// trace's own writes as they come and by the BIOS table's, which the trace
/// does not hold.
#[derive(Default)]
struct Registers {
    values: core::cell::RefCell<BTreeMap<u32, u32>>,
    writes: core::cell::RefCell<Vec<(u32, u32)>>,
}

impl atom::Io for Registers {
    fn read(&self, index: u32) -> u32 {
        *self
            .values
            .borrow()
            .get(&index)
            .unwrap_or_else(|| panic!("register {index:#x} was never seeded"))
    }
    fn write(&self, index: u32, value: u32) {
        self.values.borrow_mut().insert(index, value);
        self.writes.borrow_mut().push((index, value));
    }
    fn delay_us(&self, _: u64) {}
}

/// The same register file as the driver's window.
struct Mirror<'a>(&'a Registers);

impl crate::regs::Window for Mirror<'_> {
    fn read32(&self, offset: usize) -> u32 {
        atom::Io::read(self.0, u32::try_from(offset / 4).unwrap())
    }
    fn write32(&self, offset: usize, value: u32) {
        atom::Io::write(self.0, u32::try_from(offset / 4).unwrap(), value);
    }
}

#[test]
fn moving_the_arbiter_to_its_second_registers_is_the_machines_writes() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let registers = Registers::default();
        for index in [
            arbitration::reg::TIMING,
            arbitration::reg::TIMING_2,
            arbitration::reg::BURST_TIME,
            arbitration::reg::CLOCK_GATING_CONFIG,
            arbitration::reg::CLOCK_GATING_REQUEST,
        ] {
            let value = gpu.trace.first(index).unwrap();
            registers.values.borrow_mut().insert(index, value);
        }
        arbitration::switch_to_second_registers(&registers);
        // What the trace wrote to those registers, from the start of the
        // enable to the first timing set's reads.
        let ours = registers.writes.borrow().clone();
        let theirs: Vec<(u32, u32)> = gpu
            .trace
            .0
            .iter()
            .skip_while(|a| !matches!(a, Access::Mark(m) if m == "enable begin"))
            .filter_map(|a| match a {
                Access::Write(r, v) if ours.iter().any(|(o, _)| o == r) => Some((*r, *v)),
                _ => None,
            })
            .take(ours.len())
            .collect();
        assert_eq!(ours, theirs, "bus {}", gpu.bus);
    }
}

/// The boot level's set (set 0) at the start, and the first switch's four
/// (sets 3 to 6), built by running the BIOS's table: what each read back, and
/// the bytes uploaded.
#[test]
fn the_memory_timing_sets_are_what_the_machine_wrote() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let displays = if gpu.bus == 6 {
            Displays::On {
                count: 1,
                blank_us: 461,
            }
        } else {
            Displays::Off
        };
        let pins = |t: &super::voltage_objects::PinTable| {
            t.settings.iter().map(|s| s.level).collect::<Vec<_>>()
        };
        let (core, interface) = (pins(&gpu.voltages.core), pins(&gpu.voltages.interface));
        let steps = VoltageSteps {
            core: &core,
            interface: &interface,
        };
        let plan = policy::plan(&gpu.power, steps, displays, Heat::default()).unwrap();
        let boot = gpu
            .power
            .states
            .iter()
            .find(|s| s.class & super::powerplay::CLASS_BOOT != 0)
            .unwrap()
            .levels[0];
        let mut wanted = std::vec![(0u32, boot, "enable end")];
        for (i, level) in plan.levels.iter().enumerate() {
            wanted.push((3 + u32::try_from(i).unwrap(), *level, "set power state end"));
        }

        let registers = Registers::default();
        for index in [
            arbitration::reg::RAM_CONFIGURATION,
            arbitration::reg::SEQUENCER_MISC0,
            arbitration::reg::TIMING,
            arbitration::reg::TIMING_2,
            arbitration::reg::BURST_TIME,
            // BIOS_SCRATCH_4, the memory module index, which the table reads.
            0x5cd,
        ] {
            let value = gpu.trace.first(index).unwrap();
            registers.values.borrow_mut().insert(index, value);
        }
        // Walk the trace: apply its writes to the registers the table uses,
        // and at each set's first read (the memory configuration) build it,
        // then compare the three registers it reads back.
        let mut wanted_sets = wanted.iter();
        // Between a set's table and its last read-back.
        let mut reading_back = false;
        let mut built = Vec::new();
        let mut enabled = false;
        for access in &gpu.trace.0 {
            match access {
                Access::Mark(m) if m == "enable begin" => enabled = true,
                Access::Write(r, v) if registers.values.borrow().contains_key(r) => {
                    registers.values.borrow_mut().insert(*r, *v);
                }
                Access::Read(r, _) if enabled && *r == arbitration::reg::RAM_CONFIGURATION => {
                    let Some((set, level, mark)) = wanted_sets.next() else {
                        break;
                    };
                    let bytes = arbitration::timing_set(
                        &gpu.image,
                        &Mirror(&registers),
                        &registers,
                        level.engine.0,
                        level.memory.0,
                    )
                    .unwrap();
                    built.push((*set, bytes, *mark));
                    reading_back = true;
                }
                // The reference reads the three back after the table.
                Access::Read(r, v)
                    if reading_back
                        && [
                            arbitration::reg::TIMING,
                            arbitration::reg::TIMING_2,
                            arbitration::reg::BURST_TIME,
                        ]
                        .contains(r) =>
                {
                    assert_eq!(
                        registers.values.borrow()[r],
                        *v,
                        "bus {}, set {}, register {r:#x}",
                        gpu.bus,
                        built.last().unwrap().0
                    );
                    reading_back = *r != arbitration::reg::BURST_TIME;
                }
                _ => {}
            }
        }
        assert_eq!(built.len(), wanted.len(), "bus {}", gpu.bus);
        for (set, ours, mark) in built {
            let memory = gpu.trace.memory_at(mark, 0);
            let at = TIMING_TABLE
                + u32::try_from(arbitration::FIRST_SET + arbitration::SET * set as usize).unwrap();
            assert_eq!(
                bytes(&memory, at, arbitration::SET),
                ours,
                "bus {}, set {set}",
                gpu.bus
            );
        }
        // The controller is told it runs from the second registers.
        let memory = gpu.trace.memory_at("enable end", 0);
        assert_eq!(
            bytes(&memory, TIMING_TABLE, 1),
            [arbitration::SECOND_REGISTERS]
        );
    }
}

/// The memory register table, as the firmware's header names it.
const REGISTER_TABLE: u32 = 0x1_e7b4;

/// A window over the trace's first values that records writes.
struct Recording<'a> {
    trace: &'a Trace,
    writes: core::cell::RefCell<Vec<(u32, u32)>>,
}

impl crate::regs::Window for Recording<'_> {
    fn read32(&self, offset: usize) -> u32 {
        let index = u32::try_from(offset / 4).unwrap();
        self.trace
            .first(index)
            .unwrap_or_else(|| panic!("register {index:#x} was never read"))
    }
    fn write32(&self, offset: usize, value: u32) {
        let index = u32::try_from(offset / 4).unwrap();
        self.writes.borrow_mut().push((index, value));
    }
}

fn module_of(trace: &Trace) -> u8 {
    // BIOS_SCRATCH_4, bits 16 to 23.
    (trace.snapshot(0x5cd) >> 16).to_le_bytes()[0]
}

#[test]
fn copying_the_memory_timings_to_their_shadows_is_the_machines_writes() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let window = Recording {
            trace: &gpu.trace,
            writes: Default::default(),
        };
        memory_registers::copy_to_shadows(&window);
        let ours = window.writes.into_inner();
        // The trace's writes to the same registers, in order.
        let theirs: Vec<(u32, u32)> = gpu
            .trace
            .0
            .iter()
            .filter_map(|a| match a {
                Access::Write(r, v) if ours.iter().any(|(o, _)| o == r) => Some((*r, *v)),
                _ => None,
            })
            .take(ours.len())
            .collect();
        assert_eq!(ours, theirs, "bus {}", gpu.bus);
    }
}

#[test]
fn the_memory_register_table_is_what_the_machine_wrote() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let module = module_of(&gpu.trace);
        assert_eq!(module, 2);
        let table = MemoryRegisters::read(&gpu.image, module, &gpu.trace.window()).unwrap();
        let boot = gpu
            .power
            .states
            .iter()
            .find(|s| s.class & super::powerplay::CLASS_BOOT != 0)
            .unwrap()
            .levels[0];
        let ours = table.initial_table(boot.memory.0);
        let memory = gpu.trace.memory_at("enable end", 0);
        let theirs = bytes(&memory, REGISTER_TABLE, memory_registers::TABLE);
        assert_eq!(
            first_difference(&ours, &theirs),
            None,
            "bus {}: (offset, ours, theirs)",
            gpu.bus
        );
        let sequence = bytes(
            &memory,
            SOFT_REGISTERS + memory_registers::SOFT_SEQUENCE_INDEX,
            4,
        );
        assert_eq!(sequence, 1u32.to_be_bytes(), "bus {}", gpu.bus);

        // The first switch's four sets.
        let displays = if gpu.bus == 6 {
            Displays::On {
                count: 1,
                blank_us: 461,
            }
        } else {
            Displays::Off
        };
        let pins = |t: &super::voltage_objects::PinTable| {
            t.settings.iter().map(|s| s.level).collect::<Vec<_>>()
        };
        let (core, interface) = (pins(&gpu.voltages.core), pins(&gpu.voltages.interface));
        let steps = VoltageSteps {
            core: &core,
            interface: &interface,
        };
        let plan = policy::plan(&gpu.power, steps, displays, Heat::default()).unwrap();
        let clocks: Vec<u32> = plan.levels.iter().map(|l| l.memory.0).collect();
        let ours = table.driver_sets(&clocks);
        let memory = gpu.trace.memory_at("set power state end", 0);
        let at = REGISTER_TABLE
            + u32::try_from(
                memory_registers::FIRST_SET + memory_registers::SET * memory_registers::DRIVER_SET,
            )
            .unwrap();
        let theirs = bytes(&memory, at, ours.len());
        assert_eq!(
            first_difference(&ours, &theirs),
            None,
            "bus {}: first switch (offset, ours, theirs)",
            gpu.bus
        );
    }
}

/// The thermal estimation and power estimate tables, as the firmware's header
/// names them.
const THERMAL_TABLE: u32 = 0x1_dab8;
const ESTIMATE_TABLE: u32 = 0x1_d178;

#[test]
fn the_thermal_estimation_table_is_what_the_machine_wrote() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let ours = estimation::thermal_table();
        let memory = gpu.trace.memory_at("enable end", 0);
        let theirs = bytes(&memory, THERMAL_TABLE, ours.len());
        assert_eq!(
            first_difference(&ours, &theirs),
            None,
            "bus {}: (offset, ours, theirs)",
            gpu.bus
        );
    }
}

/// A window whose one register keeps what is written to it.
struct Kept(core::cell::Cell<u32>, usize);

impl crate::regs::Window for Kept {
    fn read32(&self, offset: usize) -> u32 {
        assert_eq!(offset, self.1);
        self.0.get()
    }
    fn write32(&self, offset: usize, value: u32) {
        assert_eq!(offset, self.1);
        self.0.set(value);
    }
}

#[test]
fn the_power_estimates_table_and_leakage_lookup_are_what_the_machine_wrote() {
    let Some(gpus) = gpus() else {
        return;
    };
    for gpu in gpus {
        let clocks = Clocks::new(&gpu.image).unwrap();
        let before = gpu.trace.first(0x22e).unwrap();
        let window = Kept(core::cell::Cell::new(before), 0x22e * 4);
        let window_us = estimation::set_window(&window, clocks.reference.core).unwrap();
        // The value the trace writes to the window register.
        assert!(gpu.trace.0.iter().any(|a| matches!(
            a,
            Access::Write(0x22e, v) if *v == window.0.get()
        )));
        let ours = estimation::configuration_table(&gpu.power, window_us).unwrap();
        let memory = gpu.trace.memory_at("enable end", 0);
        let theirs = bytes(&memory, ESTIMATE_TABLE, ours.len());
        assert_eq!(
            first_difference(&ours, &theirs),
            None,
            "bus {}: (offset, ours, theirs)",
            gpu.bus
        );
        let ticks = bytes(&memory, SOFT_REGISTERS + estimation::SOFT_TICKS_PER_US, 4);
        assert_eq!(ticks, (clocks.reference.core / 100).to_be_bytes());
    }
}

#[test]
fn the_survey_covers_what_the_machine_read_first() {
    let Ok(dir) = std::env::var("AMDGPU_SI_CAPTURE_DIR") else {
        return;
    };
    // Reached only through an index write: see the survey's description.
    const INDEXED: u32 = 0xa92;
    for (bus, _) in GPUS {
        let trace = Trace::read(&dir, bus);
        let surveyed: Vec<u32> = survey::registers().collect();
        let early = trace
            .0
            .iter()
            .take_while(|a| !matches!(a, Access::Mark(m) if m == "enable begin"));
        for access in early {
            if let Access::Read(register, _) = access {
                assert!(
                    *register == INDEXED || surveyed.contains(register),
                    "bus {bus}: the machine read {register:#x}"
                );
            }
        }
    }
}

/// Compares a survey `drmn` logged on the Mac Pro (`AMDGPU_SI_SURVEY_LOG`, a
/// file holding the kernel's messages) with what the firmware left, where the
/// capture read that (the third one), and else with the reference's first
/// read of each register. A difference is for a person to judge, so it fails
/// and lists them all. Registers the capture never read are only listed.
#[test]
fn a_logged_survey_matches_the_machines_first_reads() {
    let (Ok(dir), Ok(log)) = (
        std::env::var("AMDGPU_SI_CAPTURE_DIR"),
        std::env::var("AMDGPU_SI_SURVEY_LOG"),
    ) else {
        return;
    };
    let log = std::fs::read_to_string(log).unwrap();
    let mut differences = Vec::new();
    for (bus, _) in GPUS {
        let trace = Trace::read(&dir, bus);
        // The first survey and golden preview the log holds for this GPU:
        // attach's. A run logs both again at its end, with what it changed.
        let first_report = first_report(&log, bus);
        let ours: BTreeMap<u32, u32> = first_report
            .iter()
            .filter_map(|l| survey::parse_line(l))
            .flat_map(|(_, values)| values)
            .collect();
        let firmware = early_tests::firmware_state(bus);
        for register in survey::registers() {
            let Some(value) = ours.get(&register) else {
                differences.push(std::format!("bus {bus}: {register:x} not logged"));
                continue;
            };
            let expected = firmware.get(&register).copied();
            match expected.or_else(|| trace.first(register)) {
                Some(theirs) if theirs != *value => differences.push(std::format!(
                    "bus {bus}: {register:x} is {value:08x}, was {theirs:08x}"
                )),
                Some(_) => {}
                None => std::println!("bus {bus}: {register:x} = {value:08x} (not traced)"),
            }
        }
    }
    // The golden settings' preview, line for line, where the capture can say.
    for (bus, _) in GPUS {
        let Some(expected) = early_tests::golden_preview(bus) else {
            continue;
        };
        let ours: Vec<golden::Difference> = first_report(&log, bus)
            .iter()
            .filter_map(|l| golden::parse_line(l))
            .map(|(_, d)| d)
            .collect();
        for d in ours.iter().filter(|d| !expected.contains(d)) {
            differences.push(std::format!("bus {bus}: golden preview has {d:x?}"));
        }
        for d in expected.iter().filter(|d| !ours.contains(d)) {
            differences.push(std::format!("bus {bus}: golden preview lacks {d:x?}"));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
fn the_one_golden_register_the_machine_read_held_its_setting() {
    let Ok(dir) = std::env::var("AMDGPU_SI_CAPTURE_DIR") else {
        return;
    };
    for (bus, _) in GPUS {
        let trace = Trace::read(&dir, bus);
        // Of the golden tables' registers, the trace touches just one: the
        // reference had set it before power management read it.
        let read: Vec<(u32, u32)> = golden::tahiti()
            .filter_map(|e| trace.first(e.register).map(|v| (e.register, v)))
            .collect();
        let entry = golden::tahiti().find(|e| e.register == 0x2698).unwrap();
        assert_eq!(read, [(0x2698, entry.set)], "bus {bus}");
        assert_eq!(entry.clear, u32::MAX);
    }
}

/// The survey and golden lines of the first report `log` holds for the GPU
/// on `bus`: up to where its survey starts over.
fn first_report(log: &str, bus: u8) -> Vec<&str> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for line in log.lines() {
        if let Some((b, values)) = survey::parse_line(line) {
            if b != bus {
                continue;
            }
            if values.iter().any(|(r, _)| seen.contains(r)) {
                break;
            }
            seen.extend(values.iter().map(|v| v.0));
            out.push(line);
        } else if golden::parse_line(line).is_some_and(|(b, _)| b == bus) {
            out.push(line);
        }
    }
    out
}

#[test]
fn only_the_first_report_of_a_log_is_compared() {
    let log = "\
x: si survey 2: 180=00000001\n\
x: si survey 6: 180=00000006\n\
x: si survey 2: 181=00000002\n\
x: si golden 2: 17bc 00000001 00000011\n\
x: power: Before(Golden)\n\
x: si survey 2: 180=00000099\n\
x: si golden 2: 2684 00000000 00000001\n";
    let first = first_report(log, 2);
    assert_eq!(first.len(), 3, "{first:?}");
    assert!(
        first
            .iter()
            .all(|l| !l.contains("99") && !l.contains("2684"))
    );
    assert_eq!(first_report(log, 6).len(), 1);
}
